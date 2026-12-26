use crate::actuator::ntfy::NtfyClient;
use crate::actuator::revue::RevueClient;
use crate::budget::BudgetSnapshot;
use crate::config::Mode;
use crate::coverage::{self, CoverageSummary};
use crate::db::{Db, DeleteQueueOutcome, FindingRow, QueueRow, SpendRow};
use crate::findings::{FINDING_STATUSES, is_open_status};
use crate::ingest::webhook::{handle_webhook_event, verify_signature};
use crate::synthetic::split_full_repo_batches;
use axum::body::Bytes;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use subtle::ConstantTimeEq;
use tower_http::cors::CorsLayer;
use tower_http::services::{ServeDir, ServeFile};

#[derive(Clone)]
pub struct AppState {
    pub db: Db,
    pub api_token: Option<String>,
    pub trust_authentik_header: bool,
    pub webhook_secret: Option<String>,
    pub ntfy: Option<NtfyClient>,
    pub revue: Option<RevueClient>,
}

#[derive(Debug, Serialize)]
pub struct FleetRepoBudget {
    pub repo: String,
    pub owner: String,
    pub name: String,
    pub stars: i64,
    pub free: bool,
    pub remaining: u32,
    pub limit: u32,
    pub refill_minutes: u32,
    pub next_free_at: Option<String>,
    pub confidence: String,
    pub queue_length: usize,
    pub coverage_pct: f64,
    pub open_findings: usize,
    pub proactive_enabled: bool,
    pub shepherd_enabled: bool,
    pub is_fork: bool,
    pub fork_parent: Option<String>,
}

/// Open findings of one repo, by status.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FindingCounts {
    pub new: i64,
    pub real: i64,
    pub needs_martin: i64,
}

/// One tracked repo with its toggles, without the budget and coverage that
/// `/api/v1/budget` computes per repo. For scripts that only pick repos.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoSummary {
    pub repo: String,
    pub owner: String,
    pub name: String,
    pub default_branch: String,
    pub stars: i64,
    pub proactive_enabled: bool,
    pub shepherd_enabled: bool,
    pub is_fork: bool,
    pub fork_parent: Option<String>,
    pub findings: FindingCounts,
}

#[derive(Debug, Serialize)]
pub struct RepoDetailResponse {
    pub repo: String,
    pub stars: i64,
    pub proactive_enabled: bool,
    pub shepherd_enabled: bool,
    pub is_fork: bool,
    pub fork_parent: Option<String>,
    pub budget: BudgetSnapshot,
    pub coverage: CoverageSummary,
    pub spends: Vec<SpendRow>,
    pub queue: Vec<QueueRow>,
    pub findings: Vec<FindingRow>,
}

#[derive(Debug, Deserialize)]
pub struct QueueQuery {
    pub repo: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct FindingsQuery {
    pub repo: Option<String>,
    pub status: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CreateReviewRequest {
    pub repo: String,
    pub pr: Option<i64>,
    pub paths: Option<Vec<String>>,
    pub full: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct PatchFindingRequest {
    pub status: String,
}

#[derive(Debug, Deserialize)]
pub struct PatchSettingsRequest {
    pub mode: Option<String>,
    pub repo_daily_cap: Option<i64>,
    pub fleet_daily_cap: Option<i64>,
    pub quiet_minutes: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct PatchRepoRequest {
    pub proactive_enabled: Option<bool>,
    pub shepherd_enabled: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct RevueCoverageFile {
    pub path: String,
    pub blob_sha: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct RevueCoverageReport {
    pub commit_sha: String,
    pub paths: Vec<RevueCoverageFile>,
}

pub fn build_router(state: AppState, web_dir: Option<PathBuf>) -> Router {
    let protected = Router::new()
        .route("/api/v1/budget", get(get_fleet_budget))
        .route("/api/v1/budget/{owner}/{repo}", get(get_repo_budget))
        .route("/api/v1/repos", get(get_repos))
        .route(
            "/api/v1/repo/{owner}/{repo}",
            get(get_repo_detail).patch(patch_repo),
        )
        .route(
            "/api/v1/repo/{owner}/{repo}/queue",
            axum::routing::delete(clear_repo_queue),
        )
        .route("/api/v1/reviews", post(post_review_request))
        .route("/api/v1/queue", get(get_queue))
        .route(
            "/api/v1/queue/{id}",
            axum::routing::delete(delete_queue_item),
        )
        .route("/api/v1/coverage/{owner}/{repo}", get(get_coverage))
        .route(
            "/api/v1/coverage/{owner}/{repo}/revue",
            post(post_revue_coverage),
        )
        .route("/api/v1/findings", get(get_findings))
        .route("/api/v1/findings/{id}", patch(patch_finding))
        .route("/api/v1/settings", get(get_settings).patch(patch_settings))
        .layer(middleware::from_fn_with_state(state.clone(), require_auth));

    let mut router = Router::new()
        .route("/health", get(health))
        .route("/metrics", get(metrics))
        .route("/webhook", post(post_webhook))
        .merge(protected)
        .layer(CorsLayer::permissive())
        .with_state(state);

    if let Some(dir) = web_dir {
        let index = if dir.join("index.html").is_file() {
            dir.join("index.html")
        } else {
            dir.join("200.html")
        };
        let service = ServeDir::new(&dir).fallback(ServeFile::new(index));
        router = router.fallback_service(service);
    }

    router
}

async fn require_auth(
    State(state): State<AppState>,
    headers: HeaderMap,
    req: Request,
    next: Next,
) -> Response {
    let Some(expected) = state.api_token.as_deref() else {
        return next.run(req).await;
    };
    let provided = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));

    let bearer_ok = provided
        .is_some_and(|tok| tok.as_bytes().ct_eq(expected.as_bytes()).into());
    let authentik_ok = state.trust_authentik_header
        && headers
            .get("x-authentik-username")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| !v.trim().is_empty());

    if bearer_ok || authentik_ok {
        next.run(req).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": "unauthorized" })),
        )
            .into_response()
    }
}

async fn health() -> impl IntoResponse {
    Json(serde_json::json!({
        "status": "healthy",
        "service": "coderabbit-steward"
    }))
}

async fn post_webhook(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(secret) = state.webhook_secret.as_deref().filter(|s| !s.is_empty()) else {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": "webhook secret not configured" })),
        ));
    };

    let sig = headers
        .get("x-hub-signature-256")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !verify_signature(secret, sig, &body) {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": "invalid webhook signature" })),
        ));
    }

    let event = headers
        .get("x-github-event")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("unknown");
    let delivery_id = headers
        .get("x-github-delivery")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let outcome = handle_webhook_event(
        &state.db,
        state.ntfy.as_ref(),
        state.revue.as_ref(),
        event,
        delivery_id,
        &body,
    )
    .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": e.to_string() })),
            )
        })?;

    Ok(Json(serde_json::json!({
        "ok": true,
        "ignored": outcome.ignored,
        "message": outcome.message,
    })))
}

async fn metrics(State(state): State<AppState>) -> impl IntoResponse {
    let now = Timestamp::now();
    let repos = state.db.list_repos().await.unwrap_or_default();
    let mut free_count = 0usize;
    for r in &repos {
        let full = format!("{}/{}", r.owner, r.name);
        if let Ok(ledger) = state.db.load_budget_ledger(&full).await
            && ledger.snapshot(now).free
        {
            free_count += 1;
        }
    }
    let body = format!(
        "# HELP cr_steward_repos_total Tracked repositories\n\
         # TYPE cr_steward_repos_total gauge\n\
         cr_steward_repos_total {}\n\
         # HELP cr_steward_repos_free Repositories with free review budget\n\
         # TYPE cr_steward_repos_free gauge\n\
         cr_steward_repos_free {}\n",
        repos.len(),
        free_count
    );
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; version=0.0.4")],
        body,
    )
}

async fn get_fleet_budget(
    State(state): State<AppState>,
) -> Result<Json<Vec<FleetRepoBudget>>, (StatusCode, String)> {
    let now = Timestamp::now();
    let repos = state
        .db
        .list_repos()
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let queue = state
        .db
        .list_queue(None)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let findings = state
        .db
        .list_findings(None, None)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let mut out = Vec::with_capacity(repos.len());
    for r in repos {
        let full = format!("{}/{}", r.owner, r.name);
        let ledger = state
            .db
            .load_budget_ledger(&full)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let snap = ledger.snapshot(now);
        let q_len = queue
            .iter()
            .filter(|q| q.repo == full && (q.state == "waiting" || q.state == "triggered"))
            .count();
        let open_f = findings
            .iter()
            .filter(|f| f.repo == full && is_open_status(&f.status))
            .count();
        let cov_files = state
            .db
            .list_file_coverage(&full)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let cov_pct = coverage::summarize(&full, &cov_files, now).percentage;

        out.push(FleetRepoBudget {
            repo: full,
            owner: r.owner,
            name: r.name,
            stars: r.stars,
            free: snap.free,
            remaining: snap.remaining,
            limit: snap.limit,
            refill_minutes: snap.refill_minutes,
            next_free_at: snap.next_free_at.map(|t| t.to_string()),
            confidence: snap.confidence.as_str().to_string(),
            queue_length: q_len,
            coverage_pct: cov_pct,
            open_findings: open_f,
            proactive_enabled: r.proactive_enabled != 0,
            shepherd_enabled: r.shepherd_enabled != 0,
            is_fork: r.is_fork != 0,
            fork_parent: r.fork_parent.clone(),
        });
    }

    out.sort_by(|a, b| b.free.cmp(&a.free).then_with(|| a.repo.cmp(&b.repo)));
    Ok(Json(out))
}

async fn get_repos(
    State(state): State<AppState>,
) -> Result<Json<Vec<RepoSummary>>, (StatusCode, String)> {
    let internal = |e: anyhow::Error| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    let repos = state.db.list_repos().await.map_err(internal)?;
    let mut counts: HashMap<String, FindingCounts> = HashMap::new();
    for (repo, status, n) in state.db.count_findings_by_status().await.map_err(internal)? {
        let entry = counts.entry(repo).or_default();
        match status.as_str() {
            "new" => entry.new = n,
            "real" => entry.real = n,
            "needs-martin" => entry.needs_martin = n,
            _ => {}
        }
    }
    let out = repos
        .into_iter()
        .map(|r| {
            let repo = format!("{}/{}", r.owner, r.name);
            RepoSummary {
                findings: counts.get(&repo).copied().unwrap_or_default(),
                repo,
                owner: r.owner,
                name: r.name,
                default_branch: r.default_branch,
                stars: r.stars,
                proactive_enabled: r.proactive_enabled != 0,
                shepherd_enabled: r.shepherd_enabled != 0,
                is_fork: r.is_fork != 0,
                fork_parent: r.fork_parent,
            }
        })
        .collect();
    Ok(Json(out))
}

async fn get_repo_budget(
    State(state): State<AppState>,
    Path((owner, repo)): Path<(String, String)>,
) -> Result<Json<BudgetSnapshot>, (StatusCode, String)> {
    let full = format!("{owner}/{repo}");
    let ledger = state
        .db
        .load_budget_ledger(&full)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(ledger.snapshot(Timestamp::now())))
}

async fn get_repo_detail(
    State(state): State<AppState>,
    Path((owner, repo)): Path<(String, String)>,
) -> Result<Json<RepoDetailResponse>, (StatusCode, String)> {
    let full = format!("{owner}/{repo}");
    let repos = state
        .db
        .list_repos()
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let repo_row = repos.into_iter().find(|r| r.owner == owner && r.name == repo);
    let stars = repo_row.as_ref().map_or(0, |r| r.stars);
    let proactive_enabled = repo_row.as_ref().is_none_or(|r| r.proactive_enabled != 0);
    let shepherd_enabled = repo_row.as_ref().is_none_or(|r| r.shepherd_enabled != 0);
    let is_fork = repo_row.as_ref().is_some_and(|r| r.is_fork != 0);
    let fork_parent = repo_row.as_ref().and_then(|r| r.fork_parent.clone());
    let ledger = state
        .db
        .load_budget_ledger(&full)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let spends = state
        .db
        .list_spends(&full, 20)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let queue = state
        .db
        .list_queue(Some(&full))
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let findings = state
        .db
        .list_findings(Some(&full), None)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let cov_files = state
        .db
        .list_file_coverage(&full)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let now = Timestamp::now();

    Ok(Json(RepoDetailResponse {
        repo: full.clone(),
        stars,
        proactive_enabled,
        shepherd_enabled,
        is_fork,
        fork_parent,
        budget: ledger.snapshot(now),
        coverage: coverage::summarize(&full, &cov_files, now),
        spends,
        queue,
        findings,
    }))
}

async fn post_review_request(
    State(state): State<AppState>,
    Json(req): Json<CreateReviewRequest>,
) -> Result<(StatusCode, Json<QueueRow>), (StatusCode, String)> {
    let is_full = req.full.unwrap_or(false);
    let has_pr = req.pr.is_some();
    let has_paths = req.paths.is_some();
    let mode_count = usize::from(is_full) + usize::from(has_pr) + usize::from(has_paths);
    if mode_count != 1 {
        return Err((
            StatusCode::BAD_REQUEST,
            "specify exactly one of `full: true`, `pr`, or `paths`".to_string(),
        ));
    }
    if let Some(ref paths) = req.paths
        && paths.is_empty()
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "`paths` must not be empty".to_string(),
        ));
    }

    if is_full {
        let Some(tracked_repo) = state
            .db
            .list_repos()
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .into_iter()
            .find(|r| format!("{}/{}", r.owner, r.name) == req.repo)
        else {
            return Err((StatusCode::NOT_FOUND, "repository not tracked".to_string()));
        };
        let file_cap = usize::try_from(tracked_repo.file_cap.max(1)).unwrap_or(50);
        let cov_files = state
            .db
            .list_file_coverage(&req.repo)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

        let batches = split_full_repo_batches(&cov_files, file_cap);
        if batches.is_empty() {
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                "no reviewable files in coverage for full repo review".to_string(),
            ));
        }
        let batches_json: Vec<String> = batches
            .into_iter()
            .map(|b| {
                let paths: Vec<String> = b.files.into_iter().map(|f| f.path).collect();
                serde_json::to_string(&paths).unwrap_or_default()
            })
            .collect();
        let row = state
            .db
            .enqueue_review_batches(&req.repo, "full", &batches_json)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        return Ok((StatusCode::CREATED, Json(row)));
    }

    if let (Some(pr_number), None) = (req.pr, &req.paths) {
        if let Some(existing) = state
            .db
            .find_active_pr_queue(&req.repo, pr_number)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        {
            return Ok((StatusCode::OK, Json(existing)));
        }
        let ledger = state
            .db
            .load_budget_ledger(&req.repo)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let snap = ledger.snapshot(Timestamp::now());
        let not_before = if snap.free {
            None
        } else {
            snap.next_free_at.map(|t| t.to_string())
        };
        if let Some(row) = state
            .db
            .enqueue_pr_if_absent(&req.repo, pr_number, not_before.as_deref())
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        {
            return Ok((StatusCode::CREATED, Json(row)));
        }
        if let Some(existing) = state
            .db
            .find_active_pr_queue(&req.repo, pr_number)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        {
            return Ok((StatusCode::OK, Json(existing)));
        }
    }

    let (kind, paths_json) = if let Some(paths) = req.paths {
        ("proactive", Some(serde_json::to_string(&paths).unwrap_or_default()))
    } else {
        ("on-demand", None)
    };
    let row = state
        .db
        .enqueue_review(&req.repo, kind, req.pr, paths_json.as_deref())
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok((StatusCode::CREATED, Json(row)))
}

async fn get_queue(
    State(state): State<AppState>,
    Query(q): Query<QueueQuery>,
) -> Result<Json<Vec<QueueRow>>, (StatusCode, String)> {
    let rows = state
        .db
        .list_queue(q.repo.as_deref())
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(rows))
}

async fn get_coverage(
    State(state): State<AppState>,
    Path((owner, repo)): Path<(String, String)>,
) -> Result<Json<CoverageSummary>, (StatusCode, String)> {
    let full = format!("{owner}/{repo}");
    let files = state
        .db
        .list_file_coverage(&full)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(coverage::summarize(&full, &files, Timestamp::now())))
}

async fn post_revue_coverage(
    State(state): State<AppState>,
    Path((owner, repo)): Path<(String, String)>,
    Json(report): Json<RevueCoverageReport>,
) -> Result<Json<CoverageSummary>, (StatusCode, String)> {
    let full = format!("{owner}/{repo}");
    let reported: Vec<(String, Option<String>)> = report
        .paths
        .into_iter()
        .map(|p| (p.path, p.blob_sha))
        .collect();
    let updated = state
        .db
        .apply_revue_coverage(&full, &report.commit_sha, &reported)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(coverage::summarize(&full, &updated, Timestamp::now())))
}

fn bad_status() -> (StatusCode, String) {
    (
        StatusCode::BAD_REQUEST,
        format!("status must be one of: {}", FINDING_STATUSES.join(", ")),
    )
}

async fn get_findings(
    State(state): State<AppState>,
    Query(q): Query<FindingsQuery>,
) -> Result<Json<Vec<FindingRow>>, (StatusCode, String)> {
    // A mistyped filter would read as "no findings" to the nightly worker.
    if let Some(status) = q.status.as_deref()
        && !FINDING_STATUSES.contains(&status)
    {
        return Err(bad_status());
    }
    let rows = state
        .db
        .list_findings(q.repo.as_deref(), q.status.as_deref())
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(rows))
}

async fn patch_finding(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(req): Json<PatchFindingRequest>,
) -> Result<StatusCode, (StatusCode, String)> {
    // An unknown status would drop the finding from every list and the issue.
    if !FINDING_STATUSES.contains(&req.status.as_str()) {
        return Err(bad_status());
    }
    let updated = state
        .db
        .update_finding_status(id, &req.status, "api")
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    if updated {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err((StatusCode::NOT_FOUND, "finding not found".to_string()))
    }
}

async fn get_settings(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let s = state
        .db
        .get_settings()
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(serde_json::json!(s)))
}

async fn delete_queue_item(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<StatusCode, (StatusCode, String)> {
    match state
        .db
        .delete_queue_item(id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    {
        DeleteQueueOutcome::Deleted => Ok(StatusCode::NO_CONTENT),
        DeleteQueueOutcome::NotWaiting => Err((
            StatusCode::CONFLICT,
            "cannot delete queue item that is not in waiting state".to_string(),
        )),
        DeleteQueueOutcome::NotFound => Err((StatusCode::NOT_FOUND, "queue item not found".to_string())),
    }
}

async fn clear_repo_queue(
    State(state): State<AppState>,
    Path((owner, repo)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let full = format!("{owner}/{repo}");
    let deleted = state
        .db
        .clear_repo_waiting_queue(&full)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(serde_json::json!({
        "repo": full,
        "deleted": deleted,
    })))
}

async fn patch_repo(
    State(state): State<AppState>,
    Path((owner, repo)): Path<(String, String)>,
    Json(req): Json<PatchRepoRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    if req.proactive_enabled.is_none() && req.shepherd_enabled.is_none() {
        return Err((
            StatusCode::BAD_REQUEST,
            "set proactive_enabled or shepherd_enabled".to_string(),
        ));
    }
    let updated = state
        .db
        .update_repo_toggles(&owner, &repo, req.proactive_enabled, req.shepherd_enabled)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    if !updated {
        return Err((StatusCode::NOT_FOUND, "repository not found".to_string()));
    }
    Ok(Json(serde_json::json!({
        "repo": format!("{owner}/{repo}"),
        "proactive_enabled": req.proactive_enabled,
        "shepherd_enabled": req.shepherd_enabled,
    })))
}

async fn patch_settings(
    State(state): State<AppState>,
    Json(req): Json<PatchSettingsRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let mode = match req.mode {
        Some(m) => Some(Mode::parse(&m).map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?),
        None => None,
    };
    if let Some(cap) = req.repo_daily_cap
        && !(0..=500).contains(&cap)
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "repo_daily_cap must be between 0 and 500".to_string(),
        ));
    }
    if let Some(cap) = req.fleet_daily_cap
        && !(0..=500).contains(&cap)
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "fleet_daily_cap must be between 0 and 500".to_string(),
        ));
    }
    if let Some(qm) = req.quiet_minutes
        && !(0..=1440).contains(&qm)
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "quiet_minutes must be between 0 and 1440".to_string(),
        ));
    }
    let s = state
        .db
        .update_settings(
            mode,
            req.repo_daily_cap,
            req.fleet_daily_cap,
            req.quiet_minutes,
        )
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(serde_json::json!(s)))
}
