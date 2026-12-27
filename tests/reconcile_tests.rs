use axum::Router;
use axum::extract::Path;
use axum::http::StatusCode;
use axum::routing::{delete, get, patch, post};
use coderabbit_steward::actuator::github::GitHubActuator;
use coderabbit_steward::config::Config;
use coderabbit_steward::coverage::FileCoverageState;
use coderabbit_steward::db::Db;
use coderabbit_steward::findings::ParsedFinding;
use coderabbit_steward::reconcile::{
    begin_and_run_proactive_cleanup, dispatch_proactive_pr, reconcile_opening_proactive_run,
    run_proactive_cleanup, sync_repo_findings_issue,
};
use coderabbit_steward::synthetic::ProactiveBatch;
use jiff::Timestamp;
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

#[tokio::test]
async fn proactive_cleanup_retries_unfinished_steps_without_repeating_succeeded_ones() {
    let (_dir, db) = test_db().await;
    let now: Timestamp = "2026-12-27T04:00:00Z".parse().unwrap();
    let intent = db
        .begin_proactive_run_intent("o/r", "src", None)
        .await
        .unwrap();
    let base_branch = intent.base_branch.clone().unwrap();
    let head_branch = intent.head_branch.clone().unwrap();
    db.activate_proactive_run_and_consume_queue(intent.id, 42, "head_sha_42", None)
        .await
        .unwrap();
    let open_run = db.list_open_proactive_runs("o/r").await.unwrap().pop().unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");

    let comment_calls = Arc::new(AtomicUsize::new(0));
    let close_calls = Arc::new(AtomicUsize::new(0));
    let fail_close = Arc::new(AtomicBool::new(true));
    let fail_head_delete = Arc::new(AtomicBool::new(true));
    let deleted_refs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let comment_for_route = Arc::clone(&comment_calls);
    let close_for_route = Arc::clone(&close_calls);
    let fail_close_for_route = Arc::clone(&fail_close);
    let fail_head_for_route = Arc::clone(&fail_head_delete);
    let deleted_for_route = Arc::clone(&deleted_refs);
    let head_for_route = head_branch.clone();

    let router = Router::new()
        .route(
            "/repos/o/r/issues/42/comments",
            post(move || {
                let comment_for_route = Arc::clone(&comment_for_route);
                async move {
                    comment_for_route.fetch_add(1, Ordering::SeqCst);
                    (StatusCode::CREATED, axum::Json(json!({ "id": 1 })))
                }
            }),
        )
        .route(
            "/repos/o/r/pulls/42",
            patch(move || {
                let close_for_route = Arc::clone(&close_for_route);
                let fail_close_for_route = Arc::clone(&fail_close_for_route);
                async move {
                    close_for_route.fetch_add(1, Ordering::SeqCst);
                    if fail_close_for_route.load(Ordering::SeqCst) {
                        (StatusCode::BAD_GATEWAY, axum::Json(json!({ "message": "boom" })))
                    } else {
                        (StatusCode::OK, axum::Json(json!({ "state": "closed" })))
                    }
                }
            }),
        )
        .route(
            "/repos/o/r/git/refs/heads/{*branch}",
            delete(move |Path(branch): Path<String>| {
                let fail_head_for_route = Arc::clone(&fail_head_for_route);
                let deleted_for_route = Arc::clone(&deleted_for_route);
                let head_for_route = head_for_route.clone();
                async move {
                    deleted_for_route.lock().unwrap().push(branch.clone());
                    if branch == head_for_route && fail_head_for_route.load(Ordering::SeqCst) {
                        (StatusCode::SERVICE_UNAVAILABLE, "retry later")
                    } else {
                        (StatusCode::NO_CONTENT, "")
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

    // Tick 1: comment succeeds, PR close fails -> run stays in cleanup with comment_posted = true.
    let done1 = begin_and_run_proactive_cleanup(
        &db,
        &mut act,
        &open_run,
        "reviewed",
        false,
        Some("Done reviewing".into()),
        now,
    )
    .await
    .unwrap();
    assert!(!done1);
    assert_eq!(comment_calls.load(Ordering::SeqCst), 1);
    assert_eq!(close_calls.load(Ordering::SeqCst), 1);
    assert!(deleted_refs.lock().unwrap().is_empty());

    let run_after_1 = db.list_open_proactive_runs("o/r").await.unwrap().pop().unwrap();
    assert_eq!(run_after_1.state, "cleanup");
    let st1 = run_after_1.cleanup_state().unwrap();
    assert!(st1.comment_posted);
    assert!(!st1.pr_closed);
    assert_eq!(st1.remaining_branches, vec![base_branch.clone(), head_branch.clone()]);

    // Tick 2: PR close succeeds, base branch deletes, head branch fails -> comment NOT repeated.
    fail_close.store(false, Ordering::SeqCst);
    let done2 = run_proactive_cleanup(&db, &mut act, &run_after_1, now)
        .await
        .unwrap();
    assert!(!done2);
    assert_eq!(comment_calls.load(Ordering::SeqCst), 1, "must not repost comment");
    assert_eq!(close_calls.load(Ordering::SeqCst), 2);

    let run_after_2 = db.list_open_proactive_runs("o/r").await.unwrap().pop().unwrap();
    let st2 = run_after_2.cleanup_state().unwrap();
    assert!(st2.pr_closed);
    assert_eq!(st2.remaining_branches, vec![head_branch.clone()]);

    // Tick 3: head branch deletes -> neither close nor base branch delete is repeated; run finishes.
    fail_head_delete.store(false, Ordering::SeqCst);
    let done3 = run_proactive_cleanup(&db, &mut act, &run_after_2, now)
        .await
        .unwrap();
    assert!(done3);
    assert_eq!(comment_calls.load(Ordering::SeqCst), 1);
    assert_eq!(close_calls.load(Ordering::SeqCst), 2, "must not re-close PR");
    let calls = deleted_refs.lock().unwrap().clone();
    assert_eq!(
        calls.iter().filter(|b| *b == &base_branch).count(),
        1,
        "must not re-delete already deleted base branch"
    );
    assert_eq!(calls.iter().filter(|b| *b == &head_branch).count(), 2);
    assert!(db.list_open_proactive_runs("o/r").await.unwrap().is_empty());

    let outcome: String =
        sqlx::query_scalar("SELECT outcome FROM review_runs WHERE id = ?1")
            .bind(intent.id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(outcome, "reviewed");
}

#[tokio::test]
async fn proactive_cleanup_deletes_branches_when_pr_was_already_closed() {
    let (_dir, db) = test_db().await;
    let now: Timestamp = "2026-12-27T04:00:00Z".parse().unwrap();
    // Legacy row without base_branch/head_branch columns populated.
    let run_id = db
        .record_review_run(
            "o/r",
            51,
            "legacy_sha",
            "proactive",
            Some("branches:review/src-100/base|review/src-100/all"),
        )
        .await
        .unwrap();
    let run = db.list_open_proactive_runs("o/r").await.unwrap().pop().unwrap();
    assert_eq!(run.id, run_id);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");

    let close_calls = Arc::new(AtomicUsize::new(0));
    let deleted_refs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let close_for_route = Arc::clone(&close_calls);
    let deleted_for_route = Arc::clone(&deleted_refs);

    let router = Router::new()
        .route(
            "/repos/o/r/pulls/51",
            patch(move || {
                let close_for_route = Arc::clone(&close_for_route);
                async move {
                    close_for_route.fetch_add(1, Ordering::SeqCst);
                    StatusCode::OK
                }
            }),
        )
        .route(
            "/repos/o/r/git/refs/heads/{*branch}",
            delete(move |Path(branch): Path<String>| {
                let deleted_for_route = Arc::clone(&deleted_for_route);
                async move {
                    deleted_for_route.lock().unwrap().push(branch.clone());
                    if branch.ends_with("/all") {
                        (
                            StatusCode::UNPROCESSABLE_ENTITY,
                            r#"{"message":"Reference does not exist"}"#,
                        )
                    } else {
                        (StatusCode::NO_CONTENT, "")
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

    let done = begin_and_run_proactive_cleanup(&db, &mut act, &run, "closed", true, None, now)
        .await
        .unwrap();
    assert!(done);
    assert_eq!(close_calls.load(Ordering::SeqCst), 0, "must not re-close already-closed PR");
    let deleted = deleted_refs.lock().unwrap().clone();
    assert_eq!(deleted, vec!["review/src-100/base", "review/src-100/all"]);
    assert!(db.list_open_proactive_runs("o/r").await.unwrap().is_empty());
}

#[tokio::test]
async fn opening_intent_resumes_existing_remote_pr_without_duplicate() {
    let (_dir, db) = test_db().await;
    let now: Timestamp = "2026-12-27T04:00:00Z".parse().unwrap();
    let q = db
        .enqueue_review("o/r", "full", None, Some(r#"["src/lib.rs"]"#))
        .await
        .unwrap();
    assert!(db.mark_queue_triggered_if_waiting(q.id).await.unwrap());

    // Persisted opening intent simulates crash/DB failure right after GitHub opened PR #55.
    let intent = db
        .begin_proactive_run_intent("o/r", "src", Some(q.id))
        .await
        .unwrap();
    let head_branch = intent.head_branch.clone().unwrap();
    assert_eq!(intent.state, "opening");
    assert_eq!(db.count_open_proactive_runs_fleet().await.unwrap(), 1);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");

    let applied_labels: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let labels_for_route = Arc::clone(&applied_labels);
    let head_for_route = head_branch.clone();

    let router = Router::new()
        .route(
            "/repos/o/r/pulls",
            get(move || {
                let head_for_route = head_for_route.clone();
                async move {
                    axum::Json(json!([{
                        "number": 55,
                        "state": "open",
                        "head": { "ref": head_for_route, "sha": "synth_head_55" },
                        "labels": [{ "name": "cr-proactive" }]
                    }]))
                }
            }),
        )
        .route(
            "/repos/o/r/issues/55/labels",
            post(move |axum::Json(body): axum::Json<Value>| {
                let labels_for_route = Arc::clone(&labels_for_route);
                async move {
                    *labels_for_route.lock().unwrap() = Some(body);
                    axum::Json(json!([]))
                }
            }),
        );
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let cfg = Config {
        github_api_base: base,
        github_token: Some("ghp_read".into()),
        github_user_token: Some("ghp_user".into()),
        ..Config::default()
    };
    let mut act = GitHubActuator::new(cfg).unwrap();

    let finished = reconcile_opening_proactive_run(&db, &mut act, &intent, now)
        .await
        .unwrap();
    assert!(!finished, "resumed PR stays open for CodeRabbit reconciliation");

    let label_body = applied_labels
        .lock()
        .unwrap()
        .clone()
        .expect("missing cr-review label should be applied");
    assert_eq!(label_body, json!({ "labels": ["cr-review"] }));

    let runs = db.list_open_proactive_runs("o/r").await.unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].state, "open");
    assert_eq!(runs[0].pr_number, 55);
    assert_eq!(runs[0].head_sha, "synth_head_55");

    let queue_rows = db.list_queue(Some("o/r")).await.unwrap();
    assert_eq!(queue_rows[0].state, "done");
}

#[tokio::test]
async fn opening_intent_cleans_up_orphan_branches_and_releases_queue_when_no_pr_exists() {
    let (_dir, db) = test_db().await;
    let now: Timestamp = "2026-12-27T04:00:00Z".parse().unwrap();
    let q = db
        .enqueue_review("o/r", "full", None, Some(r#"["src/lib.rs"]"#))
        .await
        .unwrap();
    assert!(db.mark_queue_triggered_if_waiting(q.id).await.unwrap());

    let intent = db
        .begin_proactive_run_intent("o/r", "src", Some(q.id))
        .await
        .unwrap();
    let base_branch = intent.base_branch.clone().unwrap();
    let head_branch = intent.head_branch.clone().unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");

    let deleted_refs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let deleted_for_route = Arc::clone(&deleted_refs);

    let router = Router::new()
        .route("/repos/o/r/pulls", get(|| async { axum::Json(json!([])) }))
        .route(
            "/repos/o/r/git/refs/heads/{*branch}",
            delete(move |Path(branch): Path<String>| {
                let deleted_for_route = Arc::clone(&deleted_for_route);
                async move {
                    deleted_for_route.lock().unwrap().push(branch.clone());
                    if branch.ends_with("/all") {
                        StatusCode::NOT_FOUND
                    } else {
                        StatusCode::NO_CONTENT
                    }
                }
            }),
        );
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let cfg = Config {
        github_api_base: base,
        github_token: Some("ghp_read".into()),
        ..Config::default()
    };
    let mut act = GitHubActuator::new(cfg).unwrap();
    act.cache_installation_token("o", "ghs_app".into());

    let finished = reconcile_opening_proactive_run(&db, &mut act, &intent, now)
        .await
        .unwrap();
    assert!(finished);
    assert_eq!(
        deleted_refs.lock().unwrap().clone(),
        vec![base_branch, head_branch]
    );
    assert!(db.list_open_proactive_runs("o/r").await.unwrap().is_empty());
    assert_eq!(
        db.count_proactive_today(Some("o/r"), now).await.unwrap(),
        0,
        "failed opening should not consume daily proactive budget"
    );

    let queue_rows = db.list_queue(Some("o/r")).await.unwrap();
    assert_eq!(queue_rows[0].state, "waiting");
    assert!(queue_rows[0].not_before.is_some());
}

#[tokio::test]
async fn dispatch_proactive_pr_releases_intent_immediately_on_pre_ref_failure() {
    let (_dir, db) = test_db().await;
    let now: Timestamp = "2026-12-27T04:00:00Z".parse().unwrap();
    let q = db
        .enqueue_review("o/r", "full", None, Some(r#"["src/lib.rs"]"#))
        .await
        .unwrap();
    assert!(db.mark_queue_triggered_if_waiting(q.id).await.unwrap());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");

    let router = Router::new().route(
        "/repos/o/r/git/ref/heads/main",
        get(|| async { StatusCode::BAD_GATEWAY }),
    );
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let cfg = Config {
        github_api_base: base,
        github_user_token: Some("ghp_user".into()),
        ..Config::default()
    };
    let mut act = GitHubActuator::new(cfg).unwrap();
    act.cache_installation_token("o", "ghs_app".into());

    let batch = ProactiveBatch {
        area: "src".into(),
        total_lines: 10,
        files: vec![FileCoverageState {
            path: "src/lib.rs".into(),
            reviewed_blob: None,
            current_blob: Some("b1".into()),
            reviewed_commit: None,
            by: None,
            unreviewed_lines: 10,
            unreviewed_since: None,
            excluded: false,
        }],
    };

    assert!(
        dispatch_proactive_pr(&db, &mut act, "o/r", "main", &batch, Some(q.id), now)
            .await
            .is_err()
    );
    assert_eq!(db.count_open_proactive_runs_fleet().await.unwrap(), 0);
    let queue_rows = db.list_queue(Some("o/r")).await.unwrap();
    assert_eq!(queue_rows[0].state, "waiting");
    assert!(queue_rows[0].not_before.is_some());
}
