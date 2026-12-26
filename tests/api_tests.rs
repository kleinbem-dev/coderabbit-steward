use axum::body::Body;
use axum::http::{Request, StatusCode};
use coderabbit_steward::api::{AppState, build_router};
use coderabbit_steward::db::Db;
use serde_json::Value;
use tower::ServiceExt;

#[tokio::test]
async fn health_budget_queue_and_auth() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.db");
    let db_url = format!("sqlite://{}?mode=rwc", db_path.display());
    let db = Db::connect(&db_url).await.unwrap();
    db.upsert_repo("kleinbem", "nix-config", "public", 1, "main")
        .await
        .unwrap();

    let router = build_router(
        AppState {
            db: db.clone(),
            api_token: Some("secret-token".to_string()),
            trust_authentik_header: false,
            webhook_secret: None,
            ntfy: None,
            revue: None,
        },
        None,
    );

    // Health is unauthenticated
    let resp = router
        .clone()
        .oneshot(Request::get("/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Protected endpoint rejects missing token
    let resp = router
        .clone()
        .oneshot(Request::get("/api/v1/budget").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Protected endpoint accepts valid bearer token
    let resp = router
        .clone()
        .oneshot(
            Request::get("/api/v1/budget")
                .header("Authorization", "Bearer secret-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let items: Vec<Value> = serde_json::from_slice(&body).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["repo"], "kleinbem/nix-config");
    assert_eq!(items[0]["free"], true);

    // Queue POST + GET
    let resp = router
        .clone()
        .oneshot(
            Request::post("/api/v1/reviews")
                .header("Authorization", "Bearer secret-token")
                .header("Content-Type", "application/json")
                .body(Body::from(r#"{"repo":"kleinbem/nix-config","pr":42}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    // Repeating the same PR request is idempotent (no duplicate queue row)
    let resp = router
        .clone()
        .oneshot(
            Request::post("/api/v1/reviews")
                .header("Authorization", "Bearer secret-token")
                .header("Content-Type", "application/json")
                .body(Body::from(r#"{"repo":"kleinbem/nix-config","pr":42}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = router
        .oneshot(
            Request::get("/api/v1/queue")
                .header("Authorization", "Bearer secret-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let q: Vec<Value> = serde_json::from_slice(&body).unwrap();
    assert_eq!(q.len(), 1);
    assert_eq!(q[0]["pr_number"], 42);

    // X-Authentik-Username rejected when trust_authentik_header = false
    let resp = build_router(
        AppState {
            db: db.clone(),
            api_token: Some("secret-token".to_string()),
            trust_authentik_header: false,
            webhook_secret: None,
            ntfy: None,
            revue: None,
        },
        None,
    )
    .oneshot(
        Request::get("/api/v1/budget")
            .header("X-Authentik-Username", "martin")
            .body(Body::empty())
            .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // X-Authentik-Username accepted when trust_authentik_header = true
    let resp = build_router(
        AppState {
            db,
            api_token: Some("secret-token".to_string()),
            trust_authentik_header: true,
            webhook_secret: None,
            ntfy: None,
            revue: None,
        },
        None,
    )
    .oneshot(
        Request::get("/api/v1/budget")
            .header("X-Authentik-Username", "martin")
            .body(Body::empty())
            .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn review_requests_reject_empty_full_and_ambiguous_inputs_and_protect_triggered_queue() {
    let dir = tempfile::tempdir().unwrap();
    let db_url = format!("sqlite://{}?mode=rwc", dir.path().join("api2.db").display());
    let db = Db::connect(&db_url).await.unwrap();
    db.upsert_repo("kleinbem", "demo", "public", 1, "main")
        .await
        .unwrap();

    let router = build_router(
        AppState {
            db: db.clone(),
            api_token: None,
            trust_authentik_header: false,
            webhook_secret: None,
            ntfy: None,
            revue: None,
        },
        None,
    );

    // Full review with no reviewable coverage files is rejected (422) instead of creating an empty row.
    let resp = router
        .clone()
        .oneshot(
            Request::post("/api/v1/reviews")
                .header("Content-Type", "application/json")
                .body(Body::from(r#"{"repo":"kleinbem/demo","full":true}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(db.list_queue(Some("kleinbem/demo")).await.unwrap().is_empty());

    // Setting both pr and paths is rejected (400).
    let resp = router
        .clone()
        .oneshot(
            Request::post("/api/v1/reviews")
                .header("Content-Type", "application/json")
                .body(Body::from(
                    r#"{"repo":"kleinbem/demo","pr":42,"paths":["src/lib.rs"]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // Triggered queue row cannot be deleted (409 Conflict).
    let row = db
        .enqueue_pr_if_absent("kleinbem/demo", 7, None)
        .await
        .unwrap()
        .unwrap();
    assert!(db.mark_queue_triggered_if_waiting(row.id).await.unwrap());
    let resp = router
        .clone()
        .oneshot(
            Request::delete(format!("/api/v1/queue/{}", row.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    assert_eq!(db.list_active_queue("kleinbem/demo").await.unwrap().len(), 1);

    // PATCH repo updates both toggles atomically.
    let resp = router
        .oneshot(
            Request::patch("/api/v1/repo/kleinbem/demo")
                .header("Content-Type", "application/json")
                .body(Body::from(
                    r#"{"proactive_enabled":false,"shepherd_enabled":false}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let r = &db.list_repos().await.unwrap()[0];
    assert_eq!((r.proactive_enabled, r.shepherd_enabled), (0, 0));
}
