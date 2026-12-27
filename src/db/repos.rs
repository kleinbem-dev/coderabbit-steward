use crate::config::Mode;
use anyhow::Result;

use super::types::{Db, RepoRow, SettingsRow, now_rfc3339};

impl Db {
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
            "SELECT id, owner, name, visibility, stars, default_branch, has_coderabbit, file_cap, proactive_enabled, shepherd_enabled, is_fork, fork_parent, findings_issue_number, findings_issue_sync_pending, updated_at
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
}
