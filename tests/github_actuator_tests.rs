use axum::Router;
use axum::extract::{Path, Query};
use axum::http::HeaderMap;
use axum::routing::get;
use coderabbit_steward::actuator::github::GitHubActuator;
use coderabbit_steward::config::Config;
use coderabbit_steward::parse::check_run::CheckRunOutcome;
use serde_json::json;
use std::collections::HashMap;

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
