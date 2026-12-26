use crate::budget::{BudgetLedger, Confidence, SpendRecord, SpendState};
use crate::config::Mode;
use crate::coverage::{CommitFileChange, FileCoverageState, apply_proactive_review};
use crate::findings::{ParsedFinding, compute_fingerprint};
use anyhow::{Context, Result};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::{FromRow, SqlitePool};
use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::sync::Arc;
use tokio::sync::{Mutex, OwnedMutexGuard};

pub fn now_rfc3339() -> String {
    Timestamp::now().to_string()
}

#[derive(Clone)]
pub struct Db {
    pub pool: SqlitePool,
    ledger_lock: Arc<Mutex<()>>,
    coverage_lock: Arc<Mutex<()>>,
    delivery_locks: Arc<std::sync::Mutex<HashMap<String, Arc<Mutex<()>>>>>,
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

    pub async fn upsert_repo(
        &self,
        owner: &str,
        name: &str,
        visibility: &str,
        stars: i64,
        default_branch: &str,
    ) -> Result<()> {
        self.upsert_repo_with_fork(owner, name, visibility, stars, default_branch, false)
            .await
    }

    /// Upsert a tracked repository, atomically applying the initial fork opt-out when `is_fork` is
    /// true so a concurrent scheduler tick can never observe a newly discovered fork as enabled.
    pub async fn upsert_repo_with_fork(
        &self,
        owner: &str,
        name: &str,
        visibility: &str,
        stars: i64,
        default_branch: &str,
        is_fork: bool,
    ) -> Result<()> {
        let now = now_rfc3339();
        let fork_flag = if is_fork { 1i64 } else { 0i64 };
        let initial_enabled = if is_fork { 0i64 } else { 1i64 };
        sqlx::query(
            "INSERT INTO repos (owner, name, visibility, stars, default_branch, proactive_enabled, shepherd_enabled, is_fork, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7, ?8)
             ON CONFLICT(owner, name) DO UPDATE SET
               visibility = excluded.visibility,
               stars = excluded.stars,
               default_branch = excluded.default_branch,
               proactive_enabled = CASE WHEN repos.is_fork = 0 AND excluded.is_fork = 1 THEN 0 ELSE repos.proactive_enabled END,
               shepherd_enabled = CASE WHEN repos.is_fork = 0 AND excluded.is_fork = 1 THEN 0 ELSE repos.shepherd_enabled END,
               is_fork = CASE WHEN excluded.is_fork = 1 THEN 1 ELSE repos.is_fork END,
               updated_at = excluded.updated_at",
        )
        .bind(owner)
        .bind(name)
        .bind(visibility)
        .bind(stars)
        .bind(default_branch)
        .bind(initial_enabled)
        .bind(fork_flag)
        .bind(&now)
        .execute(&self.pool)
        .await?;

        let full_name = format!("{owner}/{name}");
        sqlx::query("INSERT OR IGNORE INTO budget_state (repo, updated_at) VALUES (?1, ?2)")
            .bind(&full_name)
            .bind(&now)
            .execute(&self.pool)
            .await?;

        Ok(())
    }

    pub async fn list_repos(&self) -> Result<Vec<RepoRow>> {
        let rows = sqlx::query_as::<_, RepoRow>(
            "SELECT id, owner, name, visibility, stars, default_branch, has_coderabbit, file_cap, proactive_enabled, shepherd_enabled, is_fork, fork_parent, updated_at
             FROM repos ORDER BY owner, name",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    pub async fn update_repo_toggles(
        &self,
        owner: &str,
        name: &str,
        proactive_enabled: Option<bool>,
        shepherd_enabled: Option<bool>,
    ) -> Result<bool> {
        let now = now_rfc3339();
        let res = sqlx::query(
            "UPDATE repos
             SET proactive_enabled = COALESCE(?1, proactive_enabled),
                 shepherd_enabled = COALESCE(?2, shepherd_enabled),
                 updated_at = ?3
             WHERE owner = ?4 AND name = ?5",
        )
        .bind(proactive_enabled.map(|v| if v { 1i64 } else { 0i64 }))
        .bind(shepherd_enabled.map(|v| if v { 1i64 } else { 0i64 }))
        .bind(&now)
        .bind(owner)
        .bind(name)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn set_repo_proactive(&self, owner: &str, name: &str, enabled: bool) -> Result<bool> {
        let now = now_rfc3339();
        let res = sqlx::query(
            "UPDATE repos SET proactive_enabled = ?1, updated_at = ?2 WHERE owner = ?3 AND name = ?4",
        )
        .bind(if enabled { 1i64 } else { 0i64 })
        .bind(&now)
        .bind(owner)
        .bind(name)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn set_repo_shepherd(&self, owner: &str, name: &str, enabled: bool) -> Result<bool> {
        let now = now_rfc3339();
        let res = sqlx::query(
            "UPDATE repos SET shepherd_enabled = ?1, updated_at = ?2 WHERE owner = ?3 AND name = ?4",
        )
        .bind(if enabled { 1i64 } else { 0i64 })
        .bind(&now)
        .bind(owner)
        .bind(name)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() > 0)
    }

    /// Flag a repo as a fork. The first time, proactive reviews and pr-shepherd
    /// are switched off (SQLite evaluates CASE against the pre-update row);
    /// later toggles from the UI are kept.
    pub async fn set_repo_fork(&self, owner: &str, name: &str, parent: Option<&str>) -> Result<()> {
        sqlx::query(
            "UPDATE repos SET
               proactive_enabled = CASE WHEN is_fork = 0 THEN 0 ELSE proactive_enabled END,
               shepherd_enabled = CASE WHEN is_fork = 0 THEN 0 ELSE shepherd_enabled END,
               is_fork = 1,
               fork_parent = COALESCE(?1, fork_parent)
             WHERE owner = ?2 AND name = ?3",
        )
        .bind(parent)
        .bind(owner)
        .bind(name)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Whether a tracked fork still lacks its upstream name.
    pub async fn fork_parent_missing(&self, owner: &str, name: &str) -> Result<bool> {
        let missing: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM repos WHERE owner = ?1 AND name = ?2 AND is_fork = 1 AND fork_parent IS NULL",
        )
        .bind(owner)
        .bind(name)
        .fetch_optional(&self.pool)
        .await?;
        Ok(missing.is_some())
    }

    pub async fn list_repos_with_waiting_full(&self) -> Result<Vec<String>> {
        let repos: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT repo FROM queue
             WHERE kind = 'full' AND state = 'waiting'
               AND paths_json IS NOT NULL AND paths_json != '' AND paths_json != '[]'",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(repos)
    }

    /// Remove a repository and its per-repo tracking state (used when a repo is
    /// discovered to be archived or private).
    pub async fn delete_repo(&self, owner: &str, name: &str) -> Result<bool> {
        let _cov_guard = self.coverage_lock.lock().await;
        let full_name = format!("{owner}/{name}");
        let mut tx = self.pool.begin().await?;
        let res = sqlx::query("DELETE FROM repos WHERE owner = ?1 AND name = ?2")
            .bind(owner)
            .bind(name)
            .execute(&mut *tx)
            .await?;
        let removed = res.rows_affected() > 0;
        if removed {
            for stmt in [
                "DELETE FROM budget_state WHERE repo = ?1",
                "DELETE FROM queue WHERE repo = ?1",
                "DELETE FROM review_runs WHERE repo = ?1",
                "DELETE FROM file_coverage WHERE repo = ?1",
                "DELETE FROM scan_cursor WHERE repo = ?1",
                "DELETE FROM findings WHERE repo = ?1",
                "DELETE FROM demand_hist WHERE repo = ?1",
            ] {
                sqlx::query(stmt).bind(&full_name).execute(&mut *tx).await?;
            }
            let escaped = full_name
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_");
            let etag_prefix = format!("%/repos/{escaped}/%");
            let etag_exact = format!("%/repos/{escaped}");
            sqlx::query(
                "DELETE FROM poll_etags WHERE url LIKE ?1 ESCAPE '\\' OR url LIKE ?2 ESCAPE '\\'",
            )
            .bind(&etag_prefix)
            .bind(&etag_exact)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(removed)
    }

    pub async fn record_observation(
        &self,
        repo: &str,
        kind: &str,
        github_id: i64,
        pr_number: Option<i64>,
        payload: &str,
        parse_outcome: Option<&str>,
    ) -> Result<bool> {
        let now = now_rfc3339();
        let res = sqlx::query(
            "INSERT OR IGNORE INTO observations (repo, kind, github_id, pr_number, payload, seen_at, parsed, parse_outcome)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )
        .bind(repo)
        .bind(kind)
        .bind(github_id)
        .bind(pr_number)
        .bind(payload)
        .bind(&now)
        .bind(if parse_outcome.is_some() { 1 } else { 0 })
        .bind(parse_outcome)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() > 0)
    }

    /// Record a check_run observation, allowing a previously recorded non-terminal (`queued` or
    /// `in_progress`) check_run to transition forward to `in_progress` or a completed outcome so
    /// polling can recover missed completion webhooks without delayed queued payloads overwriting
    /// `in_progress`.
    pub async fn record_check_run_observation(
        &self,
        repo: &str,
        github_id: i64,
        pr_number: Option<i64>,
        payload: &str,
        outcome_json: &str,
        is_completed: bool,
    ) -> Result<bool> {
        let mut tx = self.pool.begin().await?;
        let ok = Self::record_check_run_observation_tx(&mut tx, repo, github_id, pr_number, payload, outcome_json, is_completed).await?;
        tx.commit().await?;
        Ok(ok)
    }

    async fn record_check_run_observation_tx(
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>, repo: &str, github_id: i64,
        pr_number: Option<i64>, payload: &str, outcome_json: &str, is_completed: bool,
    ) -> Result<bool> {
        let now = now_rfc3339();
        let res = sqlx::query(
            "INSERT OR IGNORE INTO observations (repo, kind, github_id, pr_number, payload, seen_at, parsed, parse_outcome)
             VALUES (?1, 'check_run', ?2, ?3, ?4, ?5, 1, ?6)",
        )
        .bind(repo)
        .bind(github_id)
        .bind(pr_number)
        .bind(payload)
        .bind(&now)
        .bind(outcome_json)
        .execute(&mut **tx)
        .await?;
        if res.rows_affected() > 0 {
            return Ok(true);
        }
        let existing: Option<(Option<String>,)> = sqlx::query_as(
            "SELECT parse_outcome FROM observations WHERE repo = ?1 AND kind = 'check_run' AND github_id = ?2",
        )
        .bind(repo)
        .bind(github_id)
        .fetch_optional(&mut **tx)
        .await?;
        let prev = existing
            .and_then(|(po,)| po)
            .and_then(|s| serde_json::from_str::<crate::parse::check_run::CheckRunOutcome>(&s).ok());
        let incoming =
            serde_json::from_str::<crate::parse::check_run::CheckRunOutcome>(outcome_json).ok();
        let can_promote = if is_completed {
            matches!(
                prev,
                Some(
                    crate::parse::check_run::CheckRunOutcome::Queued
                        | crate::parse::check_run::CheckRunOutcome::InProgress { .. }
                )
            )
        } else {
            matches!(prev, Some(crate::parse::check_run::CheckRunOutcome::Queued))
                && matches!(
                    incoming,
                    Some(crate::parse::check_run::CheckRunOutcome::InProgress { .. })
                )
        };
        if !can_promote {
            return Ok(false);
        }
        let updated = sqlx::query(
            "UPDATE observations
             SET payload = ?1, seen_at = ?2, parse_outcome = ?3, pr_number = COALESCE(?4, pr_number)
             WHERE repo = ?5 AND kind = 'check_run' AND github_id = ?6",
        )
        .bind(payload)
        .bind(&now)
        .bind(outcome_json)
        .bind(pr_number)
        .bind(repo)
        .bind(github_id)
        .execute(&mut **tx)
        .await?;
        Ok(updated.rows_affected() > 0)
    }

    /// Acquire an exclusive async lock for a single webhook `delivery_id` so concurrent duplicate
    /// deliveries cannot race each other between `begin_webhook_delivery` and completion.
    pub async fn acquire_delivery_lock(&self, delivery_id: &str) -> OwnedMutexGuard<()> {
        let lock = {
            let mut map = self
                .delivery_locks
                .lock()
                .expect("delivery_locks mutex poisoned");
            map.retain(|_, v| Arc::strong_count(v) > 1);
            Arc::clone(
                map.entry(delivery_id.to_string())
                    .or_insert_with(|| Arc::new(Mutex::new(()))),
            )
        };
        lock.lock_owned().await
    }

    /// Returns `Ok(true)` if the delivery should be processed (new or previously started without
    /// completing), or `Ok(false)` if this delivery ID already completed.
    pub async fn begin_webhook_delivery(
        &self,
        delivery_id: &str,
        event: &str,
        repo: &str,
    ) -> Result<bool> {
        let now = now_rfc3339();
        let res = sqlx::query(
            "INSERT OR IGNORE INTO webhook_deliveries (delivery_id, event, repo, status, created_at)
             VALUES (?1, ?2, ?3, 'started', ?4)",
        )
        .bind(delivery_id)
        .bind(event)
        .bind(repo)
        .bind(&now)
        .execute(&self.pool)
        .await?;
        if res.rows_affected() > 0 {
            return Ok(true);
        }
        let status: Option<(String,)> =
            sqlx::query_as("SELECT status FROM webhook_deliveries WHERE delivery_id = ?1")
                .bind(delivery_id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(status.is_none_or(|(s,)| s != "completed"))
    }

    pub async fn complete_webhook_delivery(&self, delivery_id: &str) -> Result<()> {
        let now = now_rfc3339();
        sqlx::query(
            "UPDATE webhook_deliveries SET status = 'completed', completed_at = ?1 WHERE delivery_id = ?2",
        )
        .bind(&now)
        .bind(delivery_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn load_budget_ledger(&self, repo: &str) -> Result<BudgetLedger> {
        let state = sqlx::query_as::<_, BudgetStateRow>(
            "SELECT repo, pool, limit_per_hour, refill_minutes, refill_samples_json, remaining, next_free_at, confidence, fleet_cooldown_until, throttle_observed_at, deadline_observed_at, updated_at
             FROM budget_state WHERE repo = ?1",
        )
        .bind(repo)
        .fetch_optional(&self.pool)
        .await?;

        let mut ledger = BudgetLedger::default();
        let mut state_updated_at: Option<Timestamp> = None;
        if let Some(s) = state {
            ledger.limit = u32::try_from(s.limit_per_hour.max(1)).unwrap_or(1);
            ledger.refill_minutes = u32::try_from(s.refill_minutes.max(60)).unwrap_or(60);
            ledger.refill_samples =
                serde_json::from_str(&s.refill_samples_json).unwrap_or_default();
            ledger.next_free_at = s.next_free_at.as_deref().and_then(|v| v.parse().ok());
            ledger.fleet_cooldown_until = s
                .fleet_cooldown_until
                .as_deref()
                .and_then(|v| v.parse().ok());
            ledger.throttle_observed_at = s
                .throttle_observed_at
                .as_deref()
                .and_then(|v| v.parse().ok());
            ledger.deadline_observed_at = s
                .deadline_observed_at
                .as_deref()
                .and_then(|v| v.parse().ok());
            ledger.confidence = Confidence::parse(&s.confidence);
            state_updated_at = s.updated_at.parse().ok();
            ledger.last_observed_at = state_updated_at;
        }

        // Load all spends within the active refill/lookback window (plus any provisional rows),
        // with no row cap so repos with limit > 50 never undercount active spends.
        let spends_rows = if let Some(updated_at) = state_updated_at {
            let anchor = updated_at.min(Timestamp::now());
            // Add 1 minute margin so RFC3339 fractional-second ordering never drops a boundary row.
            let lookback_mins = i64::from(ledger.refill_minutes.max(180)) + 1;
            let cutoff = (anchor - SignedDuration::from_mins(lookback_mins)).to_string();
            sqlx::query_as::<_, SpendRow>(
                "SELECT id, repo, identity, at, cause, pr, check_run_id, state, created_at
                 FROM spends
                 WHERE repo = ?1 AND (at >= ?2 OR state = 'provisional')
                 ORDER BY at DESC",
            )
            .bind(repo)
            .bind(&cutoff)
            .fetch_all(&self.pool)
            .await?
        } else {
            sqlx::query_as::<_, SpendRow>(
                "SELECT id, repo, identity, at, cause, pr, check_run_id, state, created_at
                 FROM spends WHERE repo = ?1 ORDER BY at DESC",
            )
            .bind(repo)
            .fetch_all(&self.pool)
            .await?
        };

        for sr in spends_rows {
            if let Ok(at) = sr.at.parse::<Timestamp>() {
                ledger.spends.push(SpendRecord {
                    at,
                    state: if sr.state == "confirmed" {
                        SpendState::Confirmed
                    } else {
                        SpendState::Provisional
                    },
                    cause: sr.cause,
                    identity: sr.identity,
                    pr: sr.pr.and_then(|v| u64::try_from(v).ok()),
                    check_run_id: sr.check_run_id.and_then(|v| u64::try_from(v).ok()),
                });
            }
        }
        Ok(ledger)
    }

    /// Serialise load-modify-save of a repo's budget ledger so concurrent webhook and poll
    /// updates cannot clobber each other's throttle deadlines.
    pub async fn update_budget_ledger<F>(
        &self,
        repo: &str,
        now: Timestamp,
        mutate: F,
    ) -> Result<BudgetLedger>
    where
        F: FnOnce(&mut BudgetLedger),
    {
        let _guard = self.ledger_lock.lock().await;
        let mut ledger = self.load_budget_ledger(repo).await?;
        mutate(&mut ledger);
        self.save_budget_ledger_unlocked(repo, &ledger, now).await?;
        Ok(ledger)
    }

    pub async fn save_budget_ledger(
        &self,
        repo: &str,
        ledger: &BudgetLedger,
        now: Timestamp,
    ) -> Result<()> {
        let _guard = self.ledger_lock.lock().await;
        self.save_budget_ledger_unlocked(repo, ledger, now).await
    }

    /// Atomically record polled observations and commit their budget-ledger updates in one
    /// transaction so a failed ledger save never leaves a terminal observation suppressing retries.
    pub async fn commit_poll_observations_and_ledger(
        &self,
        repo: &str,
        now: Timestamp,
        items: &[PollObservation],
    ) -> Result<usize> {
        if items.is_empty() {
            return Ok(0);
        }
        let _guard = self.ledger_lock.lock().await;
        let mut ledger = self.load_budget_ledger(repo).await?;
        let mut tx = self.pool.begin().await?;
        let mut applied = 0usize;
        let now_str = now_rfc3339();
        for item in items {
            match item {
                PollObservation::CheckRun { github_id, pr, payload, outcome, outcome_json, is_completed, author } => {
                    if Self::record_check_run_observation_tx(&mut tx, repo, *github_id, Some(*pr as i64), payload, outcome_json, *is_completed).await? {
                        ledger.apply_check_run(outcome, Some(*pr), u64::try_from(*github_id).ok(), author, "observed_pr");
                        applied += 1;
                    }
                }
                PollObservation::BotMessage { kind, github_id, pr, payload, msg, outcome_json } => {
                    let res = sqlx::query(
                        "INSERT OR IGNORE INTO observations (repo, kind, github_id, pr_number, payload, seen_at, parsed, parse_outcome)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    )
                    .bind(repo).bind(*kind).bind(*github_id).bind(Some(*pr as i64))
                    .bind(payload).bind(&now_str).bind(if outcome_json.is_some() { 1 } else { 0 }).bind(outcome_json.as_deref())
                    .execute(&mut *tx)
                    .await?;
                    if res.rows_affected() > 0 {
                        ledger.apply_bot_message(msg);
                        applied += 1;
                    }
                }
            }
        }
        if applied > 0 {
            Self::save_budget_ledger_tx(&mut tx, repo, &ledger, now).await?;
        }
        tx.commit().await?;
        Ok(applied)
    }

    async fn save_budget_ledger_unlocked(&self, repo: &str, ledger: &BudgetLedger, now: Timestamp) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        Self::save_budget_ledger_tx(&mut tx, repo, ledger, now).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn save_budget_ledger_tx(
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>, repo: &str, ledger: &BudgetLedger, now: Timestamp,
    ) -> Result<()> {
        let snap = ledger.snapshot(now);
        let now_str = now.to_string();
        let refill_samples_json = serde_json::to_string(&ledger.refill_samples)?;
        sqlx::query(
            "INSERT INTO budget_state (repo, pool, limit_per_hour, refill_minutes, refill_samples_json, remaining, next_free_at, confidence, fleet_cooldown_until, throttle_observed_at, deadline_observed_at, updated_at)
             VALUES (?1, 'pooled', ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT(repo) DO UPDATE SET
               limit_per_hour = excluded.limit_per_hour,
               refill_minutes = excluded.refill_minutes,
               refill_samples_json = excluded.refill_samples_json,
               remaining = excluded.remaining,
               next_free_at = excluded.next_free_at,
               confidence = excluded.confidence,
               fleet_cooldown_until = excluded.fleet_cooldown_until,
               throttle_observed_at = excluded.throttle_observed_at,
               deadline_observed_at = excluded.deadline_observed_at,
               updated_at = excluded.updated_at",
        )
        .bind(repo)
        .bind(i64::from(snap.limit))
        .bind(i64::from(snap.refill_minutes))
        .bind(&refill_samples_json)
        .bind(i64::from(snap.remaining))
        .bind(ledger.next_free_at.map(|t| t.to_string()))
        .bind(snap.confidence.as_str())
        .bind(ledger.fleet_cooldown_until.map(|t| t.to_string()))
        .bind(ledger.throttle_observed_at.map(|t| t.to_string()))
        .bind(ledger.deadline_observed_at.map(|t| t.to_string()))
        .bind(&now_str)
        .execute(&mut **tx)
        .await?;

        let mut active_provisional_at: HashSet<String> = HashSet::new();
        for sp in &ledger.spends {
            let at_str = sp.at.to_string();
            if sp.state == SpendState::Provisional {
                active_provisional_at.insert(at_str.clone());
            }
            let exists: Option<(i64, String)> =
                sqlx::query_as("SELECT id, state FROM spends WHERE repo = ?1 AND at = ?2 LIMIT 1")
                    .bind(repo)
                    .bind(&at_str)
                    .fetch_optional(&mut **tx)
                    .await?;

            match exists {
                Some((id, cur_state)) if cur_state != sp.state.as_str() => {
                    sqlx::query("UPDATE spends SET state = ?1 WHERE id = ?2")
                        .bind(sp.state.as_str())
                        .bind(id)
                        .execute(&mut **tx)
                        .await?;
                }
                None => {
                    sqlx::query(
                        "INSERT INTO spends (repo, identity, at, cause, pr, check_run_id, state, created_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    )
                    .bind(repo)
                    .bind(&sp.identity)
                    .bind(&at_str)
                    .bind(&sp.cause)
                    .bind(sp.pr.and_then(|v| i64::try_from(v).ok()))
                    .bind(sp.check_run_id.and_then(|v| i64::try_from(v).ok()))
                    .bind(sp.state.as_str())
                    .bind(&now_str)
                    .execute(&mut **tx)
                    .await?;
                }
                _ => {}
            }
        }

        // Remove provisional spends dropped from the ledger (e.g. rate-limited check runs)
        // while keeping all confirmed spend history intact.
        let stored_provisional: Vec<(i64, String)> =
            sqlx::query_as("SELECT id, at FROM spends WHERE repo = ?1 AND state = 'provisional'")
                .bind(repo)
                .fetch_all(&mut **tx)
                .await?;
        for (id, at_str) in stored_provisional {
            if !active_provisional_at.contains(&at_str) {
                sqlx::query("DELETE FROM spends WHERE id = ?1")
                    .bind(id)
                    .execute(&mut **tx)
                    .await?;
            }
        }

        Ok(())
    }

    pub async fn list_spends(&self, repo: &str, limit: i64) -> Result<Vec<SpendRow>> {
        let rows = sqlx::query_as::<_, SpendRow>(
            "SELECT id, repo, identity, at, cause, pr, check_run_id, state, created_at
             FROM spends WHERE repo = ?1 ORDER BY at DESC LIMIT ?2",
        )
        .bind(repo)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    pub async fn list_budget_states(&self) -> Result<Vec<BudgetStateRow>> {
        let rows = sqlx::query_as::<_, BudgetStateRow>(
            "SELECT repo, pool, limit_per_hour, refill_minutes, refill_samples_json, remaining, next_free_at, confidence, fleet_cooldown_until, throttle_observed_at, deadline_observed_at, updated_at
             FROM budget_state ORDER BY repo",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    pub async fn get_budget_state(&self, repo: &str) -> Result<Option<BudgetStateRow>> {
        let row = sqlx::query_as::<_, BudgetStateRow>(
            "SELECT repo, pool, limit_per_hour, refill_minutes, refill_samples_json, remaining, next_free_at, confidence, fleet_cooldown_until, throttle_observed_at, deadline_observed_at, updated_at
             FROM budget_state WHERE repo = ?1",
        )
        .bind(repo)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    pub async fn enqueue_review(
        &self,
        repo: &str,
        kind: &str,
        pr_number: Option<i64>,
        paths_json: Option<&str>,
    ) -> Result<QueueRow> {
        let now = now_rfc3339();
        let id = sqlx::query_scalar::<_, i64>(
            "INSERT INTO queue (repo, kind, pr_number, paths_json, state, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, 'waiting', ?5, ?5) RETURNING id",
        )
        .bind(repo)
        .bind(kind)
        .bind(pr_number)
        .bind(paths_json)
        .bind(&now)
        .fetch_one(&self.pool)
        .await?;

        let row = sqlx::query_as::<_, QueueRow>(
            "SELECT id, repo, kind, pr_number, paths_json, priority, state, not_before, created_at, updated_at
             FROM queue WHERE id = ?1",
        )
        .bind(id)
        .fetch_one(&self.pool)
        .await?;
        Ok(row)
    }

    /// Atomically enqueue multiple batch rows (e.g. full-repo area batches) in one transaction.
    pub async fn enqueue_review_batches(
        &self,
        repo: &str,
        kind: &str,
        batches_json: &[String],
    ) -> Result<QueueRow> {
        let now = now_rfc3339();
        let mut tx = self.pool.begin().await?;
        let mut first_id: Option<i64> = None;
        for paths_json in batches_json {
            let id = sqlx::query_scalar::<_, i64>(
                "INSERT INTO queue (repo, kind, pr_number, paths_json, state, created_at, updated_at)
                 VALUES (?1, ?2, NULL, ?3, 'waiting', ?4, ?4) RETURNING id",
            )
            .bind(repo)
            .bind(kind)
            .bind(paths_json)
            .bind(&now)
            .fetch_one(&mut *tx)
            .await?;
            if first_id.is_none() {
                first_id = Some(id);
            }
        }
        let first_id = first_id.context("batches_json must be non-empty")?;
        let row = sqlx::query_as::<_, QueueRow>(
            "SELECT id, repo, kind, pr_number, paths_json, priority, state, not_before, created_at, updated_at
             FROM queue WHERE id = ?1",
        )
        .bind(first_id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    pub async fn list_queue(&self, repo: Option<&str>) -> Result<Vec<QueueRow>> {
        let rows = match repo {
            Some(r) => {
                sqlx::query_as::<_, QueueRow>(
                    "SELECT id, repo, kind, pr_number, paths_json, priority, state, not_before, created_at, updated_at
                     FROM queue WHERE repo = ?1 ORDER BY priority DESC, id ASC",
                )
                .bind(r)
                .fetch_all(&self.pool)
                .await?
            }
            None => {
                sqlx::query_as::<_, QueueRow>(
                    "SELECT id, repo, kind, pr_number, paths_json, priority, state, not_before, created_at, updated_at
                     FROM queue ORDER BY priority DESC, id ASC",
                )
                .fetch_all(&self.pool)
                .await?
            }
        };
        Ok(rows)
    }

    pub async fn delete_queue_item(&self, id: i64) -> Result<DeleteQueueOutcome> {
        let res = sqlx::query("DELETE FROM queue WHERE id = ?1 AND state = 'waiting'")
            .bind(id)
            .execute(&self.pool)
            .await?;
        if res.rows_affected() > 0 {
            return Ok(DeleteQueueOutcome::Deleted);
        }
        let exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM queue WHERE id = ?1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        if exists.is_some() {
            Ok(DeleteQueueOutcome::NotWaiting)
        } else {
            Ok(DeleteQueueOutcome::NotFound)
        }
    }

    pub async fn clear_repo_waiting_queue(&self, repo: &str) -> Result<u64> {
        let res = sqlx::query("DELETE FROM queue WHERE repo = ?1 AND state = 'waiting'")
            .bind(repo)
            .execute(&self.pool)
            .await?;
        Ok(res.rows_affected())
    }

    pub async fn list_active_queue(&self, repo: &str) -> Result<Vec<QueueRow>> {
        let rows = sqlx::query_as::<_, QueueRow>(
            "SELECT id, repo, kind, pr_number, paths_json, priority, state, not_before, created_at, updated_at
             FROM queue
             WHERE repo = ?1 AND state IN ('waiting', 'triggered')
             ORDER BY priority DESC, id ASC",
        )
        .bind(repo)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    pub async fn enqueue_pr_if_absent(
        &self,
        repo: &str,
        pr_number: i64,
        not_before: Option<&str>,
    ) -> Result<Option<QueueRow>> {
        let now = now_rfc3339();
        let inserted_id: Option<i64> = sqlx::query_scalar(
            "INSERT INTO queue (repo, kind, pr_number, state, not_before, created_at, updated_at)
             SELECT ?1, 'on-demand', ?2, 'waiting', ?3, ?4, ?4
             WHERE NOT EXISTS (
                 SELECT 1 FROM queue
                 WHERE repo = ?1 AND pr_number = ?2 AND state IN ('waiting', 'triggered')
             )
             RETURNING id",
        )
        .bind(repo)
        .bind(pr_number)
        .bind(not_before)
        .bind(&now)
        .fetch_optional(&self.pool)
        .await?;

        if let Some(id) = inserted_id {
            let row = sqlx::query_as::<_, QueueRow>(
                "SELECT id, repo, kind, pr_number, paths_json, priority, state, not_before, created_at, updated_at
                 FROM queue WHERE id = ?1",
            )
            .bind(id)
            .fetch_one(&self.pool)
            .await?;
            return Ok(Some(row));
        }

        // Return any rate-limited `triggered` row back to `waiting` so the scheduler retries it.
        sqlx::query(
            "UPDATE queue
             SET state = 'waiting',
                 not_before = COALESCE(?1, not_before),
                 updated_at = ?2
             WHERE repo = ?3 AND pr_number = ?4 AND state IN ('waiting', 'triggered')",
        )
        .bind(not_before)
        .bind(&now)
        .bind(repo)
        .bind(pr_number)
        .execute(&self.pool)
        .await?;
        Ok(None)
    }

    /// Return the active (`waiting` or `triggered`) queue row for a PR, if any.
    pub async fn find_active_pr_queue(
        &self,
        repo: &str,
        pr_number: i64,
    ) -> Result<Option<QueueRow>> {
        let row = sqlx::query_as::<_, QueueRow>(
            "SELECT id, repo, kind, pr_number, paths_json, priority, state, not_before, created_at, updated_at
             FROM queue
             WHERE repo = ?1 AND pr_number = ?2 AND state IN ('waiting', 'triggered')
             ORDER BY id ASC
             LIMIT 1",
        )
        .bind(repo)
        .bind(pr_number)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    pub async fn mark_queue_triggered_if_waiting(&self, id: i64) -> Result<bool> {
        let now = now_rfc3339();
        let res = sqlx::query(
            "UPDATE queue SET state = 'triggered', updated_at = ?1 WHERE id = ?2 AND state = 'waiting'",
        )
        .bind(&now)
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() > 0)
    }

    /// Time out a triggered queue row only if it is still in `triggered` state with the same
    /// `updated_at` timestamp observed by the scheduler tick.
    pub async fn timeout_queue_if_unchanged(
        &self,
        id: i64,
        expected_updated_at: &str,
    ) -> Result<bool> {
        let now = now_rfc3339();
        let res = sqlx::query(
            "UPDATE queue SET state = 'timeout', updated_at = ?1
             WHERE id = ?2 AND state = 'triggered' AND updated_at = ?3",
        )
        .bind(&now)
        .bind(id)
        .bind(expected_updated_at)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn update_queue_state(
        &self,
        id: i64,
        state: &str,
        not_before: Option<&str>,
    ) -> Result<()> {
        let now = now_rfc3339();
        if let Some(nb) = not_before {
            sqlx::query(
                "UPDATE queue SET state = ?1, not_before = ?2, updated_at = ?3 WHERE id = ?4",
            )
            .bind(state)
            .bind(nb)
            .bind(&now)
            .bind(id)
            .execute(&self.pool)
            .await?;
        } else {
            sqlx::query("UPDATE queue SET state = ?1, updated_at = ?2 WHERE id = ?3")
                .bind(state)
                .bind(&now)
                .bind(id)
                .execute(&self.pool)
                .await?;
        }
        Ok(())
    }

    pub async fn complete_queue_for_pr(
        &self,
        repo: &str,
        pr_number: i64,
        state: &str,
    ) -> Result<u64> {
        let now = now_rfc3339();
        let res = sqlx::query(
            "UPDATE queue SET state = ?1, updated_at = ?2
             WHERE repo = ?3 AND pr_number = ?4 AND state IN ('waiting', 'triggered')",
        )
        .bind(state)
        .bind(&now)
        .bind(repo)
        .bind(pr_number)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected())
    }

    pub async fn list_findings(
        &self,
        repo: Option<&str>,
        status: Option<&str>,
    ) -> Result<Vec<FindingRow>> {
        let rows = match (repo, status) {
            (Some(r), Some(s)) => {
                sqlx::query_as::<_, FindingRow>(
                    "SELECT id, repo, path, line, commit_sha, severity, category, title, body, fingerprint, status, review_run, issue_number, created_at
                     FROM findings WHERE repo = ?1 AND status = ?2 ORDER BY id DESC",
                )
                .bind(r)
                .bind(s)
                .fetch_all(&self.pool)
                .await?
            }
            (Some(r), None) => {
                sqlx::query_as::<_, FindingRow>(
                    "SELECT id, repo, path, line, commit_sha, severity, category, title, body, fingerprint, status, review_run, issue_number, created_at
                     FROM findings WHERE repo = ?1 ORDER BY id DESC",
                )
                .bind(r)
                .fetch_all(&self.pool)
                .await?
            }
            (None, Some(s)) => {
                sqlx::query_as::<_, FindingRow>(
                    "SELECT id, repo, path, line, commit_sha, severity, category, title, body, fingerprint, status, review_run, issue_number, created_at
                     FROM findings WHERE status = ?1 ORDER BY id DESC",
                )
                .bind(s)
                .fetch_all(&self.pool)
                .await?
            }
            (None, None) => {
                sqlx::query_as::<_, FindingRow>(
                    "SELECT id, repo, path, line, commit_sha, severity, category, title, body, fingerprint, status, review_run, issue_number, created_at
                     FROM findings ORDER BY id DESC",
                )
                .fetch_all(&self.pool)
                .await?
            }
        };
        Ok(rows)
    }

    /// `(repo, status, count)` for every repo and status that has findings.
    pub async fn count_findings_by_status(&self) -> Result<Vec<(String, String, i64)>> {
        let rows = sqlx::query_as(
            "SELECT repo, status, COUNT(*) FROM findings GROUP BY repo, status ORDER BY repo, status",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    pub async fn update_finding_status(
        &self,
        id: i64,
        new_status: &str,
        actor: &str,
    ) -> Result<bool> {
        let mut tx = self.pool.begin().await?;
        let current: Option<String> =
            sqlx::query_scalar("SELECT status FROM findings WHERE id = ?1")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        let Some(from_status) = current else {
            return Ok(false);
        };
        let now = now_rfc3339();
        let res = sqlx::query("UPDATE findings SET status = ?1 WHERE id = ?2 AND status = ?3")
            .bind(new_status)
            .bind(id)
            .bind(&from_status)
            .execute(&mut *tx)
            .await?;
        if res.rows_affected() == 0 {
            anyhow::bail!("concurrent status update conflict for finding {id}");
        }
        sqlx::query(
            "INSERT INTO finding_events (finding_id, at, from_status, to_status, actor)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )
        .bind(id)
        .bind(&now)
        .bind(&from_status)
        .bind(new_status)
        .bind(actor)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    pub async fn get_settings(&self) -> Result<SettingsRow> {
        let row = sqlx::query_as::<_, SettingsRow>(
            "SELECT id, mode, repo_daily_cap, fleet_daily_cap, quiet_minutes, pooled, updated_at
             FROM settings WHERE id = 1",
        )
        .fetch_one(&self.pool)
        .await?;
        Ok(row)
    }

    pub async fn set_mode(&self, mode: Mode) -> Result<()> {
        let now = now_rfc3339();
        sqlx::query("UPDATE settings SET mode = ?1, updated_at = ?2 WHERE id = 1")
            .bind(mode.as_str())
            .bind(&now)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn update_settings(
        &self,
        mode: Option<Mode>,
        repo_daily_cap: Option<i64>,
        fleet_daily_cap: Option<i64>,
        quiet_minutes: Option<i64>,
    ) -> Result<SettingsRow> {
        let now = now_rfc3339();
        sqlx::query(
            "UPDATE settings
             SET mode = COALESCE(?1, mode),
                 repo_daily_cap = COALESCE(?2, repo_daily_cap),
                 fleet_daily_cap = COALESCE(?3, fleet_daily_cap),
                 quiet_minutes = COALESCE(?4, quiet_minutes),
                 updated_at = ?5
             WHERE id = 1",
        )
        .bind(mode.map(|m| m.as_str().to_string()))
        .bind(repo_daily_cap)
        .bind(fleet_daily_cap)
        .bind(quiet_minutes)
        .bind(&now)
        .execute(&self.pool)
        .await?;
        self.get_settings().await
    }

    pub async fn get_etag(&self, url: &str) -> Result<Option<String>> {
        let etag = sqlx::query_scalar("SELECT etag FROM poll_etags WHERE url = ?1")
            .bind(url)
            .fetch_optional(&self.pool)
            .await?;
        Ok(etag)
    }

    pub async fn set_etag(&self, url: &str, etag: &str) -> Result<()> {
        let now = now_rfc3339();
        sqlx::query(
            "INSERT INTO poll_etags (url, etag, last_polled_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(url) DO UPDATE SET etag = excluded.etag, last_polled_at = excluded.last_polled_at",
        )
        .bind(url)
        .bind(etag)
        .bind(&now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn get_scan_cursor(&self, repo: &str) -> Result<Option<String>> {
        let sha = sqlx::query_scalar("SELECT scanned_through FROM scan_cursor WHERE repo = ?1")
            .bind(repo)
            .fetch_optional(&self.pool)
            .await?;
        Ok(sha)
    }

    pub async fn set_scan_cursor(&self, repo: &str, sha: &str) -> Result<()> {
        let now = now_rfc3339();
        sqlx::query(
            "INSERT INTO scan_cursor (repo, scanned_through, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(repo) DO UPDATE SET scanned_through = excluded.scanned_through, updated_at = excluded.updated_at",
        )
        .bind(repo)
        .bind(sha)
        .bind(&now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn list_file_coverage(&self, repo: &str) -> Result<Vec<FileCoverageState>> {
        #[derive(FromRow)]
        struct RawRow {
            path: String,
            reviewed_blob: Option<String>,
            current_blob: Option<String>,
            reviewed_commit: Option<String>,
            by: Option<String>,
            unreviewed_lines: i64,
            unreviewed_since: Option<String>,
            excluded: i64,
        }
        let rows = sqlx::query_as::<_, RawRow>(
            "SELECT path, reviewed_blob, current_blob, reviewed_commit, by, unreviewed_lines, unreviewed_since, excluded
             FROM file_coverage WHERE repo = ?1 ORDER BY path",
        )
        .bind(repo)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| FileCoverageState {
                path: r.path,
                reviewed_blob: r.reviewed_blob,
                current_blob: r.current_blob,
                reviewed_commit: r.reviewed_commit,
                by: r.by,
                unreviewed_lines: r.unreviewed_lines,
                unreviewed_since: r.unreviewed_since,
                excluded: r.excluded != 0,
            })
            .collect())
    }

    pub async fn upsert_file_coverage(&self, repo: &str, state: &FileCoverageState) -> Result<()> {
        sqlx::query(
            "INSERT INTO file_coverage (repo, path, reviewed_blob, current_blob, reviewed_commit, by, unreviewed_lines, unreviewed_since, excluded)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(repo, path) DO UPDATE SET
               reviewed_blob = excluded.reviewed_blob,
               current_blob = excluded.current_blob,
               reviewed_commit = excluded.reviewed_commit,
               by = excluded.by,
               unreviewed_lines = excluded.unreviewed_lines,
               unreviewed_since = excluded.unreviewed_since,
               excluded = excluded.excluded",
        )
        .bind(repo)
        .bind(&state.path)
        .bind(&state.reviewed_blob)
        .bind(&state.current_blob)
        .bind(&state.reviewed_commit)
        .bind(&state.by)
        .bind(state.unreviewed_lines)
        .bind(&state.unreviewed_since)
        .bind(if state.excluded { 1 } else { 0 })
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn delete_file_coverage(&self, repo: &str, path: &str) -> Result<()> {
        sqlx::query("DELETE FROM file_coverage WHERE repo = ?1 AND path = ?2")
            .bind(repo)
            .bind(path)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Fill missing `current_blob` values on existing rows without touching review fields or
    /// recreating rows deleted while the scan was in flight.
    pub async fn backfill_current_blobs(
        &self,
        repo: &str,
        entries: &[(String, String)],
    ) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let _guard = self.coverage_lock.lock().await;
        let mut tx = self.pool.begin().await?;
        for (path, blob) in entries {
            sqlx::query(
                "UPDATE file_coverage SET current_blob = ?1
                 WHERE repo = ?2 AND path = ?3 AND current_blob IS NULL",
            )
            .bind(blob)
            .bind(repo)
            .bind(path)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Persist coverage deletions, upserts, and scan cursor advancement atomically in one transaction.
    pub async fn commit_coverage_batch(
        &self,
        repo: &str,
        deleted_paths: &[String],
        upserts: &[FileCoverageState],
        new_cursor: Option<&str>,
    ) -> Result<()> {
        let _guard = self.coverage_lock.lock().await;
        let mut tx = self.pool.begin().await?;
        for path in deleted_paths {
            sqlx::query("DELETE FROM file_coverage WHERE repo = ?1 AND path = ?2")
                .bind(repo)
                .bind(path)
                .execute(&mut *tx)
                .await?;
        }
        for state in upserts {
            sqlx::query(
                "INSERT INTO file_coverage (repo, path, reviewed_blob, current_blob, reviewed_commit, by, unreviewed_lines, unreviewed_since, excluded)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(repo, path) DO UPDATE SET
                   reviewed_blob = excluded.reviewed_blob,
                   current_blob = excluded.current_blob,
                   reviewed_commit = excluded.reviewed_commit,
                   by = excluded.by,
                   unreviewed_lines = excluded.unreviewed_lines,
                   unreviewed_since = excluded.unreviewed_since,
                   excluded = excluded.excluded",
            )
            .bind(repo)
            .bind(&state.path)
            .bind(&state.reviewed_blob)
            .bind(&state.current_blob)
            .bind(&state.reviewed_commit)
            .bind(&state.by)
            .bind(state.unreviewed_lines)
            .bind(&state.unreviewed_since)
            .bind(if state.excluded { 1 } else { 0 })
            .execute(&mut *tx)
            .await?;
        }
        if let Some(sha) = new_cursor {
            let now = now_rfc3339();
            sqlx::query(
                "INSERT INTO scan_cursor (repo, scanned_through, updated_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(repo) DO UPDATE SET scanned_through = excluded.scanned_through, updated_at = excluded.updated_at",
            )
            .bind(repo)
            .bind(sha)
            .bind(&now)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Serialised read-modify-write for completed proactive reviews against the live default-branch
    /// tree blobs. Returns `Ok(false)` without writing if `scan_cursor` advanced while the tree
    /// fetch was in flight, signalling the caller to fetch a fresh tree and retry.
    pub async fn apply_proactive_coverage(
        &self,
        repo: &str,
        reviewed_files: &[CommitFileChange],
        commit_sha: &str,
        live_blobs: &HashMap<String, String>,
        expected_cursor: Option<&str>,
    ) -> Result<bool> {
        let _guard = self.coverage_lock.lock().await;
        let mut tx = self.pool.begin().await?;

        let cur_cursor: Option<String> =
            sqlx::query_scalar("SELECT scanned_through FROM scan_cursor WHERE repo = ?1")
                .bind(repo)
                .fetch_optional(&mut *tx)
                .await?;
        if cur_cursor.as_deref() != expected_cursor {
            return Ok(false);
        }

        #[derive(FromRow)]
        struct RawRow {
            path: String,
            reviewed_blob: Option<String>,
            current_blob: Option<String>,
            reviewed_commit: Option<String>,
            by: Option<String>,
            unreviewed_lines: i64,
            unreviewed_since: Option<String>,
            excluded: i64,
        }
        let rows = sqlx::query_as::<_, RawRow>(
            "SELECT path, reviewed_blob, current_blob, reviewed_commit, by, unreviewed_lines, unreviewed_since, excluded
             FROM file_coverage WHERE repo = ?1",
        )
        .bind(repo)
        .fetch_all(&mut *tx)
        .await?;

        let existing_paths: Vec<String> = rows.iter().map(|r| r.path.clone()).collect();
        let mut cov_map: HashMap<String, FileCoverageState> = rows
            .into_iter()
            .map(|r| {
                (
                    r.path.clone(),
                    FileCoverageState {
                        path: r.path,
                        reviewed_blob: r.reviewed_blob,
                        current_blob: r.current_blob,
                        reviewed_commit: r.reviewed_commit,
                        by: r.by,
                        unreviewed_lines: r.unreviewed_lines,
                        unreviewed_since: r.unreviewed_since,
                        excluded: r.excluded != 0,
                    },
                )
            })
            .collect();

        apply_proactive_review(&mut cov_map, reviewed_files, commit_sha, Some(live_blobs));

        for path in existing_paths {
            if !cov_map.contains_key(&path) {
                sqlx::query("DELETE FROM file_coverage WHERE repo = ?1 AND path = ?2")
                    .bind(repo)
                    .bind(&path)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        for state in cov_map.values() {
            sqlx::query(
                "INSERT INTO file_coverage (repo, path, reviewed_blob, current_blob, reviewed_commit, by, unreviewed_lines, unreviewed_since, excluded)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(repo, path) DO UPDATE SET
                   reviewed_blob = excluded.reviewed_blob,
                   current_blob = excluded.current_blob,
                   reviewed_commit = excluded.reviewed_commit,
                   by = excluded.by,
                   unreviewed_lines = excluded.unreviewed_lines,
                   unreviewed_since = excluded.unreviewed_since,
                   excluded = excluded.excluded",
            )
            .bind(repo)
            .bind(&state.path)
            .bind(&state.reviewed_blob)
            .bind(&state.current_blob)
            .bind(&state.reviewed_commit)
            .bind(&state.by)
            .bind(state.unreviewed_lines)
            .bind(&state.unreviewed_since)
            .bind(if state.excluded { 1 } else { 0 })
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    /// Serialised read-modify-write for Revue coverage reports: only touches reported paths and
    /// preserves newer unreviewed changes if the report is for a stale commit/blob.
    pub async fn apply_revue_coverage(
        &self,
        repo: &str,
        commit_sha: &str,
        reported: &[(String, Option<String>)],
    ) -> Result<Vec<FileCoverageState>> {
        let _guard = self.coverage_lock.lock().await;
        let mut tx = self.pool.begin().await?;
        #[derive(FromRow)]
        struct ExistingCoverageRow {
            reviewed_blob: Option<String>,
            current_blob: Option<String>,
            reviewed_commit: Option<String>,
            unreviewed_lines: i64,
        }

        let current_cursor: Option<String> =
            sqlx::query_scalar("SELECT scanned_through FROM scan_cursor WHERE repo = ?1")
                .bind(repo)
                .fetch_optional(&mut *tx)
                .await?;

        for (path, blob_sha) in reported {
            if crate::coverage::is_excluded_path(path) {
                continue;
            }
            let existing = sqlx::query_as::<_, ExistingCoverageRow>(
                "SELECT reviewed_blob, current_blob, reviewed_commit, unreviewed_lines
                 FROM file_coverage WHERE repo = ?1 AND path = ?2",
            )
            .bind(repo)
            .bind(path)
            .fetch_optional(&mut *tx)
            .await?;

            // Preserve pending changes when the incoming report describes an older blob or commit,
            // or omits blob_sha without matching the current default-branch scan cursor.
            if let Some(ref ex) = existing
                && ex.unreviewed_lines > 0
            {
                let is_stale = match blob_sha.as_deref() {
                    Some(incoming_blob) => {
                        if let Some(latest_blob) = ex.current_blob.as_deref() {
                            incoming_blob != latest_blob
                        } else {
                            ex.reviewed_commit.as_deref().is_some_and(|c| c != commit_sha)
                                && ex.reviewed_blob.as_deref() != Some(incoming_blob)
                        }
                    }
                    None => {
                        if current_cursor.as_deref() == Some(commit_sha) {
                            false
                        } else if let Some(latest_blob) = ex.current_blob.as_deref() {
                            ex.reviewed_commit.as_deref() != Some(commit_sha)
                                || ex.reviewed_blob.as_deref() != Some(latest_blob)
                        } else {
                            ex.reviewed_commit.as_deref() != Some(commit_sha)
                        }
                    }
                };
                if is_stale {
                    continue;
                }
            }

            sqlx::query(
                "INSERT INTO file_coverage (repo, path, reviewed_blob, current_blob, reviewed_commit, by, unreviewed_lines, unreviewed_since, excluded)
                 VALUES (?1, ?2, ?3, ?3, ?4, 'revue', 0, NULL, 0)
                 ON CONFLICT(repo, path) DO UPDATE SET
                   reviewed_blob = COALESCE(excluded.reviewed_blob, file_coverage.reviewed_blob),
                   current_blob = COALESCE(excluded.current_blob, file_coverage.current_blob),
                   reviewed_commit = excluded.reviewed_commit,
                   by = 'revue',
                   unreviewed_lines = 0,
                   unreviewed_since = NULL,
                   excluded = 0",
            )
            .bind(repo)
            .bind(path)
            .bind(blob_sha)
            .bind(commit_sha)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        drop(_guard);
        self.list_file_coverage(repo).await
    }

    /// Insert or update a finding deduplicated by `(repo, fingerprint)`, preserving existing status.
    /// Returns `(finding_id, is_new)`.
    pub async fn upsert_finding(
        &self,
        repo: &str,
        finding: &ParsedFinding,
        commit_sha: Option<&str>,
        review_run: Option<i64>,
    ) -> Result<(i64, bool)> {
        let fp = compute_fingerprint(repo, &finding.path, &finding.title, &finding.code_quote);
        let existing: Option<i64> = sqlx::query_scalar(
            "SELECT id FROM findings WHERE repo = ?1 AND fingerprint = ?2 LIMIT 1",
        )
        .bind(repo)
        .bind(&fp)
        .fetch_optional(&self.pool)
        .await?;

        if let Some(id) = existing {
            sqlx::query(
                "UPDATE findings SET line = ?1, commit_sha = COALESCE(?2, commit_sha), body = ?3, review_run = COALESCE(?4, review_run)
                 WHERE id = ?5",
            )
            .bind(finding.line)
            .bind(commit_sha)
            .bind(&finding.body)
            .bind(review_run)
            .bind(id)
            .execute(&self.pool)
            .await?;
            return Ok((id, false));
        }

        let now = now_rfc3339();
        let id = sqlx::query_scalar::<_, i64>(
            "INSERT INTO findings (repo, path, line, commit_sha, severity, category, title, body, fingerprint, status, review_run, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'new', ?10, ?11)
             RETURNING id",
        )
        .bind(repo)
        .bind(&finding.path)
        .bind(finding.line)
        .bind(commit_sha)
        .bind(&finding.severity)
        .bind(&finding.category)
        .bind(&finding.title)
        .bind(&finding.body)
        .bind(&fp)
        .bind(review_run)
        .bind(&now)
        .fetch_one(&self.pool)
        .await?;
        Ok((id, true))
    }

    pub async fn get_findings_issue_number(&self, repo: &str) -> Result<Option<i64>> {
        let num = sqlx::query_scalar(
            "SELECT issue_number FROM findings WHERE repo = ?1 AND issue_number IS NOT NULL ORDER BY id DESC LIMIT 1",
        )
        .bind(repo)
        .fetch_optional(&self.pool)
        .await?;
        Ok(num)
    }

    pub async fn set_findings_issue_number(&self, repo: &str, issue_number: i64) -> Result<()> {
        sqlx::query("UPDATE findings SET issue_number = ?1 WHERE repo = ?2")
            .bind(issue_number)
            .bind(repo)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn record_review_run(
        &self,
        repo: &str,
        pr_number: i64,
        head_sha: &str,
        kind: &str,
        metadata: Option<&str>,
    ) -> Result<i64> {
        self.record_review_run_and_consume_queue(repo, pr_number, head_sha, kind, metadata, None)
            .await
    }

    /// Record an opened review run and mark its originating queue item `done` in one transaction.
    pub async fn record_review_run_and_consume_queue(
        &self,
        repo: &str,
        pr_number: i64,
        head_sha: &str,
        kind: &str,
        metadata: Option<&str>,
        queue_id: Option<i64>,
    ) -> Result<i64> {
        let now = now_rfc3339();
        let mut tx = self.pool.begin().await?;
        let id = sqlx::query_scalar::<_, i64>(
            "INSERT INTO review_runs (repo, pr_number, head_sha, kind, started_at, outcome)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) RETURNING id",
        )
        .bind(repo)
        .bind(pr_number)
        .bind(head_sha)
        .bind(kind)
        .bind(&now)
        .bind(metadata)
        .fetch_one(&mut *tx)
        .await?;
        if let Some(qid) = queue_id {
            sqlx::query("UPDATE queue SET state = 'done', updated_at = ?1 WHERE id = ?2")
                .bind(&now)
                .bind(qid)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(id)
    }

    pub async fn finish_review_run(&self, id: i64, outcome: &str) -> Result<()> {
        let now = now_rfc3339();
        sqlx::query("UPDATE review_runs SET finished_at = ?1, outcome = ?2 WHERE id = ?3")
            .bind(&now)
            .bind(outcome)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn list_open_proactive_runs(&self, repo: &str) -> Result<Vec<ReviewRunRow>> {
        let rows = sqlx::query_as::<_, ReviewRunRow>(
            "SELECT id, repo, pr_number, head_sha, kind, started_at, finished_at, outcome
             FROM review_runs
             WHERE repo = ?1 AND kind = 'proactive' AND finished_at IS NULL
             ORDER BY id ASC",
        )
        .bind(repo)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    pub async fn count_open_proactive_runs_fleet(&self) -> Result<u32> {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM review_runs WHERE kind = 'proactive' AND finished_at IS NULL",
        )
        .fetch_one(&self.pool)
        .await?;
        Ok(u32::try_from(count.max(0)).unwrap_or(0))
    }

    pub async fn count_proactive_today(&self, repo: Option<&str>, now: Timestamp) -> Result<u32> {
        let cutoff = (now - SignedDuration::from_hours(24)).to_string();
        let count: i64 = match repo {
            Some(r) => {
                sqlx::query_scalar(
                    "SELECT COUNT(*) FROM review_runs
                     WHERE repo = ?1 AND kind = 'proactive' AND started_at >= ?2",
                )
                .bind(r)
                .bind(&cutoff)
                .fetch_one(&self.pool)
                .await?
            }
            None => {
                sqlx::query_scalar(
                    "SELECT COUNT(*) FROM review_runs
                     WHERE kind = 'proactive' AND started_at >= ?1",
                )
                .bind(&cutoff)
                .fetch_one(&self.pool)
                .await?
            }
        };
        Ok(u32::try_from(count.max(0)).unwrap_or(0))
    }

    pub async fn quiet_minutes_for_repo(&self, repo: &str, now: Timestamp) -> Result<u32> {
        let latest_obs: Option<String> =
            sqlx::query_scalar("SELECT MAX(seen_at) FROM observations WHERE repo = ?1")
                .bind(repo)
                .fetch_optional(&self.pool)
                .await?
                .flatten();
        let latest_spend: Option<String> =
            sqlx::query_scalar("SELECT MAX(at) FROM spends WHERE repo = ?1")
                .bind(repo)
                .fetch_optional(&self.pool)
                .await?
                .flatten();
        let latest = [latest_obs, latest_spend]
            .into_iter()
            .flatten()
            .filter_map(|s| s.parse::<Timestamp>().ok())
            .max();
        Ok(match latest {
            Some(ts) => {
                let mins = now.duration_since(ts).as_secs().max(0) / 60;
                u32::try_from(mins).unwrap_or(u32::MAX)
            }
            None => 9999,
        })
    }
}
