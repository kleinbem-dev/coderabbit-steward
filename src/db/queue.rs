use anyhow::{Context, Result};
use jiff::{SignedDuration, Timestamp};

use super::types::{Db, DeleteQueueOutcome, ProactiveCleanupState, QueueRow, ReviewRunRow, now_rfc3339};

impl Db {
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

    /// Persist an opening intent with deterministic unique `review/**` branch names before calling
    /// GitHub so a crash or DB failure after remote creation can correlate and resume or clean up.
    pub async fn begin_proactive_run_intent(
        &self,
        repo: &str,
        area: &str,
        queue_id: Option<i64>,
    ) -> Result<ReviewRunRow> {
        let now_ts = Timestamp::now();
        let now = now_ts.to_string();
        let safe_area: String = {
            let s: String = area
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                        c
                    } else {
                        '-'
                    }
                })
                .collect();
            if s.is_empty() {
                "root".to_string()
            } else {
                s
            }
        };

        let mut tx = self.pool.begin().await?;
        let id = sqlx::query_scalar::<_, i64>(
            "INSERT INTO review_runs (repo, pr_number, head_sha, kind, started_at, state, queue_id)
             VALUES (?1, 0, '', 'proactive', ?2, 'opening', ?3) RETURNING id",
        )
        .bind(repo)
        .bind(&now)
        .bind(queue_id)
        .fetch_one(&mut *tx)
        .await?;

        let ts = now_ts.as_second();
        let base_branch = format!("review/{safe_area}-{ts}-r{id}/base");
        let head_branch = format!("review/{safe_area}-{ts}-r{id}/all");
        let branch_meta = format!("branches:{base_branch}|{head_branch}");

        sqlx::query(
            "UPDATE review_runs
             SET base_branch = ?1, head_branch = ?2, outcome = ?3
             WHERE id = ?4",
        )
        .bind(&base_branch)
        .bind(&head_branch)
        .bind(&branch_meta)
        .bind(id)
        .execute(&mut *tx)
        .await?;

        let row = sqlx::query_as::<_, ReviewRunRow>(
            "SELECT id, repo, pr_number, head_sha, kind, started_at, finished_at, outcome, state, base_branch, head_branch, queue_id, cleanup_json
             FROM review_runs WHERE id = ?1",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// Promote an `opening` proactive intent to `open` with its GitHub PR number and head SHA,
    /// consuming its originating queue item in the same transaction.
    pub async fn activate_proactive_run_and_consume_queue(
        &self,
        run_id: i64,
        pr_number: i64,
        head_sha: &str,
        queue_id: Option<i64>,
    ) -> Result<()> {
        let now = now_rfc3339();
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "UPDATE review_runs
             SET pr_number = ?1, head_sha = ?2, state = 'open'
             WHERE id = ?3 AND finished_at IS NULL",
        )
        .bind(pr_number)
        .bind(head_sha)
        .bind(run_id)
        .execute(&mut *tx)
        .await?;
        if let Some(qid) = queue_id {
            sqlx::query("UPDATE queue SET state = 'done', updated_at = ?1 WHERE id = ?2")
                .bind(&now)
                .bind(qid)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Transition an open or opening proactive run into retryable cleanup state.
    pub async fn begin_proactive_cleanup(
        &self,
        run_id: i64,
        pr_number: Option<i64>,
        cleanup: &ProactiveCleanupState,
    ) -> Result<()> {
        let json = serde_json::to_string(cleanup)?;
        sqlx::query(
            "UPDATE review_runs
             SET state = 'cleanup',
                 cleanup_json = ?1,
                 pr_number = COALESCE(?2, pr_number)
             WHERE id = ?3 AND finished_at IS NULL",
        )
        .bind(&json)
        .bind(pr_number)
        .bind(run_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Persist intermediate step progress for a proactive run currently in cleanup.
    pub async fn update_proactive_cleanup(
        &self,
        run_id: i64,
        cleanup: &ProactiveCleanupState,
    ) -> Result<()> {
        let json = serde_json::to_string(cleanup)?;
        sqlx::query(
            "UPDATE review_runs SET cleanup_json = ?1 WHERE id = ?2 AND finished_at IS NULL",
        )
        .bind(&json)
        .bind(run_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Finish a failed opening intent and release or fail its originating triggered queue row in
    /// one transaction.
    pub async fn finish_failed_opening_run(
        &self,
        run_id: i64,
        outcome: &str,
        queue_id: Option<i64>,
        queue_state: &str,
        not_before: Option<&str>,
    ) -> Result<()> {
        let now = now_rfc3339();
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "UPDATE review_runs
             SET finished_at = ?1, outcome = ?2, state = 'finished', cleanup_json = NULL
             WHERE id = ?3",
        )
        .bind(&now)
        .bind(outcome)
        .bind(run_id)
        .execute(&mut *tx)
        .await?;
        if let Some(qid) = queue_id {
            if let Some(nb) = not_before {
                sqlx::query(
                    "UPDATE queue SET state = ?1, not_before = ?2, updated_at = ?3
                     WHERE id = ?4 AND state = 'triggered'",
                )
                .bind(queue_state)
                .bind(nb)
                .bind(&now)
                .bind(qid)
                .execute(&mut *tx)
                .await?;
            } else {
                sqlx::query(
                    "UPDATE queue SET state = ?1, updated_at = ?2
                     WHERE id = ?3 AND state = 'triggered'",
                )
                .bind(queue_state)
                .bind(&now)
                .bind(qid)
                .execute(&mut *tx)
                .await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn finish_review_run(&self, id: i64, outcome: &str) -> Result<()> {
        let now = now_rfc3339();
        sqlx::query(
            "UPDATE review_runs
             SET finished_at = ?1, outcome = ?2, state = 'finished', cleanup_json = NULL
             WHERE id = ?3",
        )
        .bind(&now)
        .bind(outcome)
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn list_open_proactive_runs(&self, repo: &str) -> Result<Vec<ReviewRunRow>> {
        let rows = sqlx::query_as::<_, ReviewRunRow>(
            "SELECT id, repo, pr_number, head_sha, kind, started_at, finished_at, outcome, state, base_branch, head_branch, queue_id, cleanup_json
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
                     WHERE repo = ?1 AND kind = 'proactive' AND started_at >= ?2
                       AND COALESCE(outcome, '') != 'open_failed'",
                )
                .bind(r)
                .bind(&cutoff)
                .fetch_one(&self.pool)
                .await?
            }
            None => {
                sqlx::query_scalar(
                    "SELECT COUNT(*) FROM review_runs
                     WHERE kind = 'proactive' AND started_at >= ?1
                       AND COALESCE(outcome, '') != 'open_failed'",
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
