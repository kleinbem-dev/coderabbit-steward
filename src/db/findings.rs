use crate::coverage::{CommitFileChange, FileCoverageState, apply_proactive_review};
use crate::findings::{ParsedFinding, compute_fingerprint};
use anyhow::Result;
use sqlx::FromRow;
use std::collections::HashMap;

use super::types::{Db, FindingRow, now_rfc3339};

impl Db {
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
                            ex.reviewed_commit
                                .as_deref()
                                .is_some_and(|c| c != commit_sha)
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
        if let Some((owner, name)) = repo.split_once('/') {
            let repo_issue: Option<Option<i64>> = sqlx::query_scalar(
                "SELECT findings_issue_number FROM repos WHERE owner = ?1 AND name = ?2",
            )
            .bind(owner)
            .bind(name)
            .fetch_optional(&self.pool)
            .await?;
            if let Some(Some(num)) = repo_issue {
                return Ok(Some(num));
            }
        }
        let num = sqlx::query_scalar(
            "SELECT issue_number FROM findings WHERE repo = ?1 AND issue_number IS NOT NULL ORDER BY id DESC LIMIT 1",
        )
        .bind(repo)
        .fetch_optional(&self.pool)
        .await?;
        Ok(num)
    }

    pub async fn set_findings_issue_number(&self, repo: &str, issue_number: i64) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        if let Some((owner, name)) = repo.split_once('/') {
            sqlx::query(
                "UPDATE repos SET findings_issue_number = ?1 WHERE owner = ?2 AND name = ?3",
            )
            .bind(issue_number)
            .bind(owner)
            .bind(name)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query("UPDATE findings SET issue_number = ?1 WHERE repo = ?2")
            .bind(issue_number)
            .bind(repo)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Record that the repository's `cr-findings` issue needs to be synchronised, incrementing the
    /// dirty generation counter so concurrent updates cannot clear newer pending work.
    pub async fn mark_findings_issue_sync_pending(&self, repo: &str) -> Result<i64> {
        let Some((owner, name)) = repo.split_once('/') else {
            return Ok(0);
        };
        let generation: Option<i64> = sqlx::query_scalar(
            "UPDATE repos
             SET findings_issue_sync_pending = findings_issue_sync_pending + 1
             WHERE owner = ?1 AND name = ?2
             RETURNING findings_issue_sync_pending",
        )
        .bind(owner)
        .bind(name)
        .fetch_optional(&self.pool)
        .await?;
        Ok(generation.unwrap_or(0))
    }

    pub async fn get_findings_issue_sync_pending(&self, repo: &str) -> Result<i64> {
        let Some((owner, name)) = repo.split_once('/') else {
            return Ok(0);
        };
        let generation: Option<i64> = sqlx::query_scalar(
            "SELECT findings_issue_sync_pending FROM repos WHERE owner = ?1 AND name = ?2",
        )
        .bind(owner)
        .bind(name)
        .fetch_optional(&self.pool)
        .await?;
        Ok(generation.unwrap_or(0))
    }

    /// Persist a synced findings-issue number and clear the pending flag only if no newer sync was
    /// queued while the GitHub request was in flight.
    pub async fn complete_findings_issue_sync(
        &self,
        repo: &str,
        expected_gen: i64,
        issue_number: Option<i64>,
    ) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        if let Some((owner, name)) = repo.split_once('/') {
            sqlx::query(
                "UPDATE repos
                 SET findings_issue_number = COALESCE(?1, findings_issue_number),
                     findings_issue_sync_pending = CASE
                         WHEN findings_issue_sync_pending = ?2 THEN 0
                         ELSE findings_issue_sync_pending
                     END
                 WHERE owner = ?3 AND name = ?4",
            )
            .bind(issue_number)
            .bind(expected_gen)
            .bind(owner)
            .bind(name)
            .execute(&mut *tx)
            .await?;
        }
        if let Some(num) = issue_number {
            sqlx::query(
                "UPDATE findings SET issue_number = ?1
                 WHERE repo = ?2 AND (issue_number IS NULL OR issue_number != ?1)",
            )
            .bind(num)
            .bind(repo)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }
}
