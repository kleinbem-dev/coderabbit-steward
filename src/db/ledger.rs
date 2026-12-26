use crate::budget::{BudgetLedger, Confidence, SpendRecord, SpendState};
use anyhow::Result;
use jiff::{SignedDuration, Timestamp};
use std::collections::HashSet;
use std::sync::Arc;
use tokio::sync::{Mutex, OwnedMutexGuard};

use super::types::{BudgetStateRow, Db, PollObservation, SpendRow, now_rfc3339};

impl Db {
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
        let ok = Self::record_check_run_observation_tx(
            &mut tx,
            repo,
            github_id,
            pr_number,
            payload,
            outcome_json,
            is_completed,
        )
        .await?;
        tx.commit().await?;
        Ok(ok)
    }

    async fn record_check_run_observation_tx(
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        repo: &str,
        github_id: i64,
        pr_number: Option<i64>,
        payload: &str,
        outcome_json: &str,
        is_completed: bool,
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
        let prev = existing.and_then(|(po,)| po).and_then(|s| {
            serde_json::from_str::<crate::parse::check_run::CheckRunOutcome>(&s).ok()
        });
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
                PollObservation::CheckRun {
                    github_id,
                    pr,
                    payload,
                    outcome,
                    outcome_json,
                    is_completed,
                    author,
                } => {
                    if Self::record_check_run_observation_tx(
                        &mut tx,
                        repo,
                        *github_id,
                        Some(*pr as i64),
                        payload,
                        outcome_json,
                        *is_completed,
                    )
                    .await?
                    {
                        ledger.apply_check_run(
                            outcome,
                            Some(*pr),
                            u64::try_from(*github_id).ok(),
                            author,
                            "observed_pr",
                        );
                        applied += 1;
                    }
                }
                PollObservation::BotMessage {
                    kind,
                    github_id,
                    pr,
                    payload,
                    msg,
                    outcome_json,
                } => {
                    let res = sqlx::query(
                        "INSERT OR IGNORE INTO observations (repo, kind, github_id, pr_number, payload, seen_at, parsed, parse_outcome)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    )
                    .bind(repo)
                    .bind(*kind)
                    .bind(*github_id)
                    .bind(Some(*pr as i64))
                    .bind(payload)
                    .bind(&now_str)
                    .bind(if outcome_json.is_some() { 1 } else { 0 })
                    .bind(outcome_json.as_deref())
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

    async fn save_budget_ledger_unlocked(
        &self,
        repo: &str,
        ledger: &BudgetLedger,
        now: Timestamp,
    ) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        Self::save_budget_ledger_tx(&mut tx, repo, ledger, now).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn save_budget_ledger_tx(
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        repo: &str,
        ledger: &BudgetLedger,
        now: Timestamp,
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
}
