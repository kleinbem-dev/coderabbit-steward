use anyhow::{Context, Result};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::{FromRow, SqlitePool};
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;
use tokio::sync::Mutex;

pub fn now_rfc3339() -> String {
    Timestamp::now().to_string()
}

#[derive(Clone)]
pub struct Db {
    pub pool: SqlitePool,
    pub(super) ledger_lock: Arc<Mutex<()>>,
    pub(super) coverage_lock: Arc<Mutex<()>>,
    pub(super) delivery_locks: Arc<std::sync::Mutex<HashMap<String, Arc<Mutex<()>>>>>,
}

impl Db {
    pub async fn connect(database_url: &str) -> Result<Self> {
        let opts = SqliteConnectOptions::from_str(database_url)
            .with_context(|| format!("invalid sqlite URL: {database_url}"))?
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(5)
            .connect_with(opts)
            .await
            .context("failed to connect to sqlite")?;
        sqlx::migrate!("./migrations")
            .run(&pool)
            .await
            .context("failed to run migrations")?;
        Ok(Self {
            pool,
            ledger_lock: Arc::new(Mutex::new(())),
            coverage_lock: Arc::new(Mutex::new(())),
            delivery_locks: Arc::new(std::sync::Mutex::new(HashMap::new())),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteQueueOutcome {
    Deleted,
    NotWaiting,
    NotFound,
}

#[derive(Debug, Clone)]
pub enum PollObservation {
    CheckRun {
        github_id: i64,
        pr: u64,
        payload: String,
        outcome: crate::parse::check_run::CheckRunOutcome,
        outcome_json: String,
        is_completed: bool,
        author: String,
    },
    BotMessage {
        kind: &'static str,
        github_id: i64,
        pr: u64,
        payload: String,
        msg: crate::parse::comment::BotMessage,
        outcome_json: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct RepoRow {
    pub id: i64,
    pub owner: String,
    pub name: String,
    pub visibility: String,
    pub stars: i64,
    pub default_branch: String,
    pub has_coderabbit: i64,
    pub file_cap: i64,
    pub proactive_enabled: i64,
    pub shepherd_enabled: i64,
    pub is_fork: i64,
    pub fork_parent: Option<String>,
    #[serde(default)]
    pub findings_issue_number: Option<i64>,
    #[serde(default)]
    pub findings_issue_sync_pending: i64,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct BudgetStateRow {
    pub repo: String,
    pub pool: String,
    pub limit_per_hour: i64,
    pub refill_minutes: i64,
    #[serde(default)]
    pub refill_samples_json: String,
    pub remaining: i64,
    pub next_free_at: Option<String>,
    pub confidence: String,
    pub fleet_cooldown_until: Option<String>,
    pub throttle_observed_at: Option<String>,
    pub deadline_observed_at: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct SpendRow {
    pub id: i64,
    pub repo: String,
    pub identity: String,
    pub at: String,
    pub cause: String,
    pub pr: Option<i64>,
    pub check_run_id: Option<i64>,
    pub state: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct QueueRow {
    pub id: i64,
    pub repo: String,
    pub kind: String,
    pub pr_number: Option<i64>,
    pub paths_json: Option<String>,
    pub priority: i64,
    pub state: String,
    pub not_before: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct FindingRow {
    pub id: i64,
    pub repo: String,
    pub path: String,
    pub line: Option<i64>,
    pub commit_sha: Option<String>,
    pub severity: String,
    pub category: String,
    pub title: String,
    pub body: String,
    pub fingerprint: String,
    pub status: String,
    pub review_run: Option<i64>,
    pub issue_number: Option<i64>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct SettingsRow {
    pub id: i64,
    pub mode: String,
    pub repo_daily_cap: i64,
    pub fleet_daily_cap: i64,
    pub quiet_minutes: i64,
    pub pooled: i64,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProactiveCleanupState {
    pub target_outcome: String,
    pub pr_closed: bool,
    pub comment_posted: bool,
    pub cleanup_comment: Option<String>,
    pub remaining_branches: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ReviewRunRow {
    pub id: i64,
    pub repo: String,
    pub pr_number: i64,
    pub head_sha: String,
    pub kind: String,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub outcome: Option<String>,
    #[serde(default = "default_review_run_state")]
    pub state: String,
    #[serde(default)]
    pub base_branch: Option<String>,
    #[serde(default)]
    pub head_branch: Option<String>,
    #[serde(default)]
    pub queue_id: Option<i64>,
    #[serde(default)]
    pub cleanup_json: Option<String>,
}

fn default_review_run_state() -> String {
    "open".to_string()
}

impl ReviewRunRow {
    /// Return the exact `review/**` branch names owned by this run, preferring structured columns
    /// and falling back to the legacy `branches:base|head` outcome format for pre-migration rows.
    pub fn owned_branches(&self) -> Vec<String> {
        let mut out = Vec::new();
        for branch in [self.base_branch.as_deref(), self.head_branch.as_deref()]
            .into_iter()
            .flatten()
        {
            if branch.starts_with("review/") && !out.iter().any(|b| b == branch) {
                out.push(branch.to_string());
            }
        }
        if !out.is_empty() {
            return out;
        }
        self.outcome
            .as_deref()
            .and_then(|s| s.strip_prefix("branches:"))
            .map(|s| {
                s.split('|')
                    .filter(|b| b.starts_with("review/"))
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn cleanup_state(&self) -> Option<ProactiveCleanupState> {
        self.cleanup_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
    }
}
