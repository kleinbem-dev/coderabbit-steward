use coderabbit_steward::api::{AppState, RepoSummary, build_router};
use coderabbit_steward::client::{ApiClient, resolve_api_token};
use coderabbit_steward::db::Db;
use coderabbit_steward::findings::ParsedFinding;
use serde_json::{Value, json};

const TOKEN: &str = "secret-token";

fn finding(path: &str, title: &str) -> ParsedFinding {
    ParsedFinding {
        path: path.to_string(),
        line: Some(1),
        severity: "minor".to_string(),
        category: "general".to_string(),
        title: title.to_string(),
        body: "Details.".to_string(),
        code_quote: String::new(),
    }
}

/// A daemon API on an ephemeral port, with a token required. Returns its base URL.
async fn serve(db: Db) -> String {
    let router = build_router(
        AppState {
            db,
            api_token: Some(TOKEN.to_string()),
            trust_authentik_header: false,
            webhook_secret: None,
            ntfy: None,
            revue: None,
        },
        None,
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}")
}

async fn test_db(dir: &tempfile::TempDir) -> Db {
    let url = format!("sqlite://{}?mode=rwc", dir.path().join("c.db").display());
    Db::connect(&url).await.unwrap()
}

#[tokio::test]
async fn repos_lists_toggles_and_open_finding_counts() {
    let dir = tempfile::tempdir().unwrap();
    let db = test_db(&dir).await;
    for name in ["alpha", "beta", "upstream-fork"] {
        db.upsert_repo("kleinbem", name, "public", 0, "main").await.unwrap();
    }
    db.set_repo_shepherd("kleinbem", "beta", false).await.unwrap();
    db.set_repo_fork("kleinbem", "upstream-fork", Some("someone/upstream"))
        .await
        .unwrap();

    let (real_id, _) = db
        .upsert_finding("kleinbem/alpha", &finding("a.rs", "First"), None, None)
        .await
        .unwrap();
    db.update_finding_status(real_id, "real", "test").await.unwrap();
    db.upsert_finding("kleinbem/alpha", &finding("b.rs", "Second"), None, None)
        .await
        .unwrap();
    let (fixed_id, _) = db
        .upsert_finding("kleinbem/beta", &finding("c.rs", "Third"), None, None)
        .await
        .unwrap();
    db.update_finding_status(fixed_id, "fixed", "test").await.unwrap();

    let api = ApiClient::new(&serve(db).await, Some(TOKEN.to_string())).unwrap();
    let repos: Vec<RepoSummary> = api.get("/api/v1/repos", &[]).await.unwrap();
    let by_name = |n: &str| repos.iter().find(|r| r.name == n).unwrap();

    assert_eq!(repos.len(), 3);
    let alpha = by_name("alpha");
    assert_eq!(alpha.repo, "kleinbem/alpha");
    assert_eq!(alpha.default_branch, "main");
    assert!(alpha.shepherd_enabled && alpha.proactive_enabled && !alpha.is_fork);
    assert_eq!((alpha.findings.new, alpha.findings.real, alpha.findings.needs_martin), (1, 1, 0));

    // A fixed finding is not open, so it is not counted.
    let beta = by_name("beta");
    assert!(!beta.shepherd_enabled);
    assert_eq!((beta.findings.new, beta.findings.real), (0, 0));

    // Discovery switches both toggles off for a fork.
    let fork = by_name("upstream-fork");
    assert!(fork.is_fork && !fork.shepherd_enabled && !fork.proactive_enabled);
    assert_eq!(fork.fork_parent.as_deref(), Some("someone/upstream"));
}

#[tokio::test]
async fn triage_rejects_unknown_status_and_filters_encode_their_values() {
    let dir = tempfile::tempdir().unwrap();
    let db = test_db(&dir).await;
    db.upsert_repo("kleinbem", "alpha", "public", 0, "main").await.unwrap();
    let (id, _) = db
        .upsert_finding("kleinbem/alpha", &finding("a.rs", "First"), None, None)
        .await
        .unwrap();
    let api = ApiClient::new(&serve(db.clone()).await, Some(TOKEN.to_string())).unwrap();
    let path = format!("/api/v1/findings/{id}");

    let err = api.patch(&path, &json!({ "status": "false-positive" })).await.unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("400") && msg.contains("status must be one of"), "{msg}");
    assert_eq!(db.list_findings(None, None).await.unwrap()[0].status, "new");

    api.patch(&path, &json!({ "status": "needs-martin" })).await.unwrap();
    let rows: Vec<Value> = api
        .get("/api/v1/findings", &[("repo", "kleinbem/alpha"), ("status", "needs-martin")])
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);

    // An unknown status filter is an error, not an empty list.
    let err = api
        .get::<Vec<Value>>("/api/v1/findings", &[("status", "open")])
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("400"));

    // A value with query syntax in it stays one value.
    let rows: Vec<Value> = api
        .get("/api/v1/findings", &[("repo", "kleinbem/alpha&status=needs-martin")])
        .await
        .unwrap();
    assert!(rows.is_empty());
}

#[tokio::test]
async fn missing_token_is_reported_with_the_status() {
    let dir = tempfile::tempdir().unwrap();
    let base = serve(test_db(&dir).await).await;
    let err = ApiClient::new(&base, None)
        .unwrap()
        .get::<Vec<RepoSummary>>("/api/v1/repos", &[])
        .await
        .unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("401") && msg.contains("unauthorized"), "{msg}");
}

#[test]
fn api_token_comes_from_the_flag_or_the_file_and_is_never_empty() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("token");
    std::fs::write(&file, "from-file\n").unwrap();

    assert_eq!(resolve_api_token(None, None).unwrap(), None);
    assert_eq!(
        resolve_api_token(None, Some(&file)).unwrap().as_deref(),
        Some("from-file")
    );
    assert_eq!(
        resolve_api_token(Some("from-flag".to_string()), Some(&file)).unwrap().as_deref(),
        Some("from-flag")
    );

    assert!(resolve_api_token(Some("  ".to_string()), None).is_err());
    std::fs::write(&file, "\n").unwrap();
    assert!(resolve_api_token(None, Some(&file)).is_err());
    assert!(resolve_api_token(None, Some(&dir.path().join("missing"))).is_err());
}
