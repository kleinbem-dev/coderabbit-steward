use axum::Router;
use axum::http::StatusCode;
use axum::routing::{get, patch};
use coderabbit_steward::actuator::github::GitHubActuator;
use coderabbit_steward::config::Config;
use coderabbit_steward::db::Db;
use coderabbit_steward::findings::ParsedFinding;
use coderabbit_steward::reconcile::sync_repo_findings_issue;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

async fn test_db() -> (tempfile::TempDir, Db) {
    let dir = tempfile::tempdir().unwrap();
    let db_url = format!(
        "sqlite://{}?mode=rwc",
        dir.path().join("reconcile.db").display()
    );
    let db = Db::connect(&db_url).await.unwrap();
    (dir, db)
}

fn sample_finding(title: &str) -> ParsedFinding {
    ParsedFinding {
        path: "src/main.rs".into(),
        line: Some(42),
        severity: "major".into(),
        category: "general".into(),
        title: title.into(),
        body: "Finding body".into(),
        code_quote: "let x = 1;".into(),
    }
}

#[tokio::test]
async fn findings_issue_sync_retries_after_github_failure_independently_of_review_runs() {
    let (_dir, db) = test_db().await;
    db.upsert_repo("o", "r", "public", 1, "main").await.unwrap();
    db.upsert_finding("o/r", &sample_finding("Needs retry"), Some("sha1"), None)
        .await
        .unwrap();
    db.set_findings_issue_number("o/r", 14).await.unwrap();
    db.mark_findings_issue_sync_pending("o/r").await.unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");

    let fail_patch = Arc::new(AtomicBool::new(true));
    let patch_calls = Arc::new(AtomicUsize::new(0));
    let fail_for_route = Arc::clone(&fail_patch);
    let calls_for_route = Arc::clone(&patch_calls);

    let router = Router::new().route(
        "/repos/o/r/issues/14",
        patch(move || {
            let fail_for_route = Arc::clone(&fail_for_route);
            let calls_for_route = Arc::clone(&calls_for_route);
            async move {
                calls_for_route.fetch_add(1, Ordering::SeqCst);
                if fail_for_route.load(Ordering::SeqCst) {
                    (StatusCode::BAD_GATEWAY, axum::Json(json!({ "message": "upstream error" })))
                } else {
                    (StatusCode::OK, axum::Json(json!({ "number": 14 })))
                }
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let cfg = Config {
        github_api_base: base,
        ..Config::default()
    };
    let mut act = GitHubActuator::new(cfg).unwrap();
    act.cache_installation_token("o", "ghs_app".into());

    // First tick fails: pending flag must remain set.
    assert!(sync_repo_findings_issue(&db, &mut act, "o/r").await.is_err());
    assert!(db.get_findings_issue_sync_pending("o/r").await.unwrap() > 0);
    assert_eq!(patch_calls.load(Ordering::SeqCst), 1);

    // Next tick succeeds and clears pending flag.
    fail_patch.store(false, Ordering::SeqCst);
    assert!(sync_repo_findings_issue(&db, &mut act, "o/r").await.unwrap());
    assert_eq!(db.get_findings_issue_sync_pending("o/r").await.unwrap(), 0);
    assert_eq!(patch_calls.load(Ordering::SeqCst), 2);

    // Subsequent tick is a no-op without contacting GitHub.
    assert!(!sync_repo_findings_issue(&db, &mut act, "o/r").await.unwrap());
    assert_eq!(patch_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn findings_issue_sync_recovers_existing_issue_without_creating_duplicate() {
    let (_dir, db) = test_db().await;
    db.upsert_repo("o", "r", "public", 1, "main").await.unwrap();
    db.upsert_finding("o/r", &sample_finding("Recover issue"), Some("sha2"), None)
        .await
        .unwrap();
    db.mark_findings_issue_sync_pending("o/r").await.unwrap();
    assert_eq!(db.get_findings_issue_number("o/r").await.unwrap(), None);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");

    let post_calls = Arc::new(AtomicUsize::new(0));
    let patched_body: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let post_for_route = Arc::clone(&post_calls);
    let patched_for_route = Arc::clone(&patched_body);

    let router = Router::new()
        .route(
            "/repos/o/r/issues",
            get(|| async {
                axum::Json(json!([
                    {
                        "number": 99,
                        "title": "CodeRabbit findings",
                        "state": "open",
                        "pull_request": { "url": "https://api.github.com/repos/o/r/pulls/99" }
                    },
                    {
                        "number": 14,
                        "title": "CodeRabbit findings",
                        "state": "open"
                    }
                ]))
            })
            .post(move || {
                let post_for_route = Arc::clone(&post_for_route);
                async move {
                    post_for_route.fetch_add(1, Ordering::SeqCst);
                    axum::Json(json!({ "number": 15 }))
                }
            }),
        )
        .route(
            "/repos/o/r/issues/14",
            patch(move |axum::Json(body): axum::Json<Value>| {
                let patched_for_route = Arc::clone(&patched_for_route);
                async move {
                    *patched_for_route.lock().unwrap() = Some(body);
                    axum::Json(json!({ "number": 14 }))
                }
            }),
        );
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let cfg = Config {
        github_api_base: base,
        ..Config::default()
    };
    let mut act = GitHubActuator::new(cfg).unwrap();
    act.cache_installation_token("o", "ghs_app".into());

    assert!(sync_repo_findings_issue(&db, &mut act, "o/r").await.unwrap());
    assert_eq!(post_calls.load(Ordering::SeqCst), 0, "must not create a duplicate issue");
    let patch_payload = patched_body.lock().unwrap().clone().expect("issue 14 should be patched");
    assert_eq!(patch_payload["state"], "open");
    assert_eq!(db.get_findings_issue_number("o/r").await.unwrap(), Some(14));
    assert_eq!(db.get_findings_issue_sync_pending("o/r").await.unwrap(), 0);
    let rows = db.list_findings(Some("o/r"), None).await.unwrap();
    assert_eq!(rows[0].issue_number, Some(14));
}

#[tokio::test]
async fn complete_findings_issue_sync_preserves_newer_pending_generation() {
    let (_dir, db) = test_db().await;
    db.upsert_repo("o", "r", "public", 1, "main").await.unwrap();

    let gen1 = db.mark_findings_issue_sync_pending("o/r").await.unwrap();
    let gen2 = db.mark_findings_issue_sync_pending("o/r").await.unwrap();
    assert_eq!(gen1, 1);
    assert_eq!(gen2, 2);

    // Completing gen1 saves the recovered issue number but keeps gen2 pending.
    db.complete_findings_issue_sync("o/r", gen1, Some(14))
        .await
        .unwrap();
    assert_eq!(db.get_findings_issue_number("o/r").await.unwrap(), Some(14));
    assert_eq!(db.get_findings_issue_sync_pending("o/r").await.unwrap(), 2);

    db.complete_findings_issue_sync("o/r", gen2, Some(14))
        .await
        .unwrap();
    assert_eq!(db.get_findings_issue_sync_pending("o/r").await.unwrap(), 0);
}
