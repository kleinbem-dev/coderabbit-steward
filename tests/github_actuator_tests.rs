use axum::Router;
use axum::extract::{Path, Query};
use axum::http::HeaderMap;
use axum::routing::{get, post};
use coderabbit_steward::actuator::github::GitHubActuator;
use coderabbit_steward::config::Config;
use coderabbit_steward::coverage::FileCoverageState;
use coderabbit_steward::parse::check_run::CheckRunOutcome;
use coderabbit_steward::synthetic::ProactiveBatch;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

#[tokio::test]
async fn github_actuator_encodes_tree_ref_and_paginates_check_runs() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let base_for_link = base.clone();

    let router = Router::new()
        .route(
            "/repos/o/r/git/trees/{*ref_path}",
            get(
                |Path(ref_path): Path<String>, Query(q): Query<HashMap<String, String>>| async move {
                    assert_eq!(ref_path, "release/main#v2");
                    assert_eq!(q.get("recursive").map(String::as_str), Some("1"));
                    axum::Json(json!({
                        "truncated": false,
                        "tree": [{ "path": "src/lib.rs", "type": "blob", "sha": "abc123" }]
                    }))
                },
            ),
        )
        .route(
            "/repos/o/r/commits/deadbeef/check-runs",
            get(move |Query(q): Query<HashMap<String, String>>| {
                let base_for_link = base_for_link.clone();
                async move {
                    let page = q.get("page").map(String::as_str).unwrap_or("1");
                    let mut headers = HeaderMap::new();
                    if page == "1" {
                        headers.insert(
                            "link",
                            format!("<{base_for_link}/repos/o/r/commits/deadbeef/check-runs?per_page=100&page=2>; rel=\"next\"")
                                .parse()
                                .unwrap(),
                        );
                        (
                            headers,
                            axum::Json(json!({
                                "check_runs": [{ "name": "ci", "status": "completed", "conclusion": "success" }]
                            })),
                        )
                    } else {
                        (
                            headers,
                            axum::Json(json!({
                                "check_runs": [{
                                    "name": "CodeRabbit",
                                    "status": "completed",
                                    "conclusion": "success",
                                    "started_at": "2026-11-22T10:00:00Z",
                                    "completed_at": "2026-11-22T10:01:00Z",
                                    "output": { "title": "Finished" },
                                    "app": { "slug": "coderabbitai" }
                                }]
                            })),
                        )
                    }
                }
            }),
        );
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let cfg = Config {
        github_api_base: base,
        github_token: Some("ghp_test".into()),
        ..Config::default()
    };
    let mut act = GitHubActuator::new(cfg).unwrap();

    let blobs = act.fetch_tree_blobs("o/r", "release/main#v2").await.unwrap();
    assert_eq!(blobs.get("src/lib.rs").map(String::as_str), Some("abc123"));

    let outcome = act.pr_coderabbit_outcome("o/r", "deadbeef").await.unwrap();
    assert!(matches!(outcome, Some(CheckRunOutcome::Reviewed { .. })));
}

#[tokio::test]
async fn open_proactive_pr_handles_truncated_trees_and_preserves_reviewed_modes() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");

    let captured_create_tree: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let visited_subtrees: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_for_route = Arc::clone(&captured_create_tree);
    let visited_for_route = Arc::clone(&visited_subtrees);

    let router = Router::new()
        .route(
            "/repos/o/r/git/ref/heads/main",
            get(|| async { axum::Json(json!({ "object": { "sha": "head_commit_sha" } })) }),
        )
        .route(
            "/repos/o/r/git/commits/head_commit_sha",
            get(|| async { axum::Json(json!({ "tree": { "sha": "head_tree_sha" } })) }),
        )
        .route(
            "/repos/o/r/git/trees/{*ref_path}",
            get(move |Path(ref_path): Path<String>, Query(q): Query<HashMap<String, String>>| {
                let visited_for_route = Arc::clone(&visited_for_route);
                async move {
                    let recursive = q.get("recursive").map(String::as_str) == Some("1");
                    match (ref_path.as_str(), recursive) {
                        ("head_tree_sha", true) => axum::Json(json!({
                            "truncated": true,
                            "tree": [{ "path": "unrelated.txt", "mode": "100644", "type": "blob", "sha": "x" }]
                        })),
                        ("head_tree_sha", false) => {
                            visited_for_route.lock().unwrap().push("head_tree_sha".into());
                            axum::Json(json!({
                                "truncated": false,
                                "tree": [
                                    { "path": "src", "mode": "040000", "type": "tree", "sha": "src_tree_sha" },
                                    { "path": "huge_unvisited", "mode": "040000", "type": "tree", "sha": "huge_tree_sha" }
                                ]
                            }))
                        }
                        ("src_tree_sha", false) => {
                            visited_for_route.lock().unwrap().push("src_tree_sha".into());
                            axum::Json(json!({
                                "truncated": false,
                                "tree": [
                                    { "path": "run.sh", "mode": "100755", "type": "blob", "sha": "blob_run" },
                                    { "path": "link", "mode": "120000", "type": "blob", "sha": "blob_link" },
                                    { "path": "new.rs", "mode": "100644", "type": "blob", "sha": "blob_new" }
                                ]
                            }))
                        }
                        ("reviewed_c1", true) => axum::Json(json!({
                            "truncated": true,
                            "tree": []
                        })),
                        ("reviewed_c1", false) => axum::Json(json!({
                            "truncated": false,
                            "tree": [
                                { "path": "src", "mode": "040000", "type": "tree", "sha": "rev_src_tree" }
                            ]
                        })),
                        ("rev_src_tree", false) => axum::Json(json!({
                            "truncated": false,
                            "tree": [
                                { "path": "run.sh", "mode": "100644", "type": "blob", "sha": "blob_run" },
                                { "path": "link", "mode": "100644", "type": "blob", "sha": "blob_link" }
                            ]
                        })),
                        other => panic!("unexpected tree lookup: {other:?}"),
                    }
                }
            }),
        )
        .route(
            "/repos/o/r/git/trees",
            post(move |axum::Json(body): axum::Json<Value>| {
                let captured_for_route = Arc::clone(&captured_for_route);
                async move {
                    *captured_for_route.lock().unwrap() = Some(body);
                    axum::Json(json!({ "sha": "base_tree_sha" }))
                }
            }),
        )
        .route(
            "/repos/o/r/git/commits",
            post(|axum::Json(body): axum::Json<Value>| async move {
                let sha = if body.get("parents").is_some() {
                    "synth_head_commit"
                } else {
                    "synth_base_commit"
                };
                axum::Json(json!({ "sha": sha }))
            }),
        )
        .route(
            "/repos/o/r/git/refs",
            post(|| async { axum::Json(json!({ "ref": "refs/heads/review/ok" })) }),
        )
        .route(
            "/repos/o/r/pulls",
            post(|| async { axum::Json(json!({ "number": 77 })) }),
        )
        .route(
            "/repos/o/r/issues/77/labels",
            post(|| async { axum::Json(json!([])) }),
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
        total_lines: 30,
        files: vec![
            FileCoverageState {
                path: "src/run.sh".into(),
                reviewed_blob: Some("blob_run".into()),
                current_blob: Some("blob_run".into()),
                reviewed_commit: Some("reviewed_c1".into()),
                by: Some("pr".into()),
                unreviewed_lines: 1,
                unreviewed_since: None,
                excluded: false,
            },
            FileCoverageState {
                path: "src/link".into(),
                reviewed_blob: Some("blob_link".into()),
                current_blob: Some("blob_link".into()),
                reviewed_commit: Some("reviewed_c1".into()),
                by: Some("pr".into()),
                unreviewed_lines: 1,
                unreviewed_since: None,
                excluded: false,
            },
            FileCoverageState {
                path: "src/new.rs".into(),
                reviewed_blob: None,
                current_blob: Some("blob_new".into()),
                reviewed_commit: None,
                by: None,
                unreviewed_lines: 28,
                unreviewed_since: None,
                excluded: false,
            },
        ],
    };

    let opened = act.open_proactive_pr("o/r", "main", &batch).await.unwrap();
    assert_eq!(opened.pr_number, 77);
    assert_eq!(opened.head_sha, "synth_head_commit");

    let visited = visited_subtrees.lock().unwrap().clone();
    assert_eq!(visited, vec!["head_tree_sha", "src_tree_sha"]);

    let tree_req = captured_create_tree
        .lock()
        .unwrap()
        .clone()
        .expect("create tree should have been called");
    assert_eq!(tree_req["base_tree"], "head_tree_sha");
    let entries = tree_req["tree"].as_array().unwrap();
    assert_eq!(entries.len(), 3);
    assert_eq!(
        entries[0],
        json!({ "path": "src/run.sh", "mode": "100644", "type": "blob", "sha": "blob_run" })
    );
    assert_eq!(
        entries[1],
        json!({ "path": "src/link", "mode": "100644", "type": "blob", "sha": "blob_link" })
    );
    assert_eq!(
        entries[2],
        json!({ "path": "src/new.rs", "mode": "100644", "type": "blob", "sha": null })
    );
}

#[tokio::test]
async fn open_proactive_pr_refuses_truncated_non_recursive_subtree() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");

    let router = Router::new()
        .route(
            "/repos/o/r/git/ref/heads/main",
            get(|| async { axum::Json(json!({ "object": { "sha": "head_commit_sha" } })) }),
        )
        .route(
            "/repos/o/r/git/commits/head_commit_sha",
            get(|| async { axum::Json(json!({ "tree": { "sha": "head_tree_sha" } })) }),
        )
        .route(
            "/repos/o/r/git/trees/head_tree_sha",
            get(|| async {
                axum::Json(json!({
                    "truncated": true,
                    "tree": []
                }))
            }),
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
            path: "src/a.rs".into(),
            reviewed_blob: None,
            current_blob: Some("b1".into()),
            reviewed_commit: None,
            by: None,
            unreviewed_lines: 10,
            unreviewed_since: None,
            excluded: false,
        }],
    };

    let err = act.open_proactive_pr("o/r", "main", &batch).await.unwrap_err();
    assert!(
        err.to_string().contains("truncated"),
        "expected truncated error, got {err:#}"
    );
}
