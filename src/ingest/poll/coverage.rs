use super::{AUTHORIZATION, GhCheckRunsResp, GitHubPoller, USER_AGENT};
use crate::coverage::{
    CommitFileChange, CommitVerdict, FileCoverageState, apply_commit_changes, is_excluded_path,
};
use crate::parse::check_run::{CheckRunOutcome, parse_check_run};
use anyhow::{Context, Result};
use jiff::Timestamp;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use tracing::info;

impl GitHubPoller {
    async fn fetch_commit_with_all_files(
        &self,
        repo: &str,
        sha: &str,
        token: &str,
    ) -> Result<(Timestamp, Vec<Value>)> {
        let mut next = Some(format!(
            "{}/repos/{repo}/commits/{sha}?per_page=100",
            self.config.github_api_base
        ));
        let mut commit_ts: Option<Timestamp> = None;
        let mut files = Vec::new();

        while let Some(url) = next {
            let resp = self
                .client
                .get(&url)
                .header(AUTHORIZATION, format!("Bearer {token}"))
                .header(USER_AGENT, "coderabbit-steward/0.1")
                .header("Accept", "application/vnd.github+json")
                .send()
                .await?
                .error_for_status()?;
            next = Self::parse_next_link(resp.headers());
            let val: Value = resp.json().await?;
            if commit_ts.is_none() {
                commit_ts = val
                    .get("commit")
                    .and_then(|c| c.get("committer"))
                    .and_then(|c| c.get("date"))
                    .and_then(Value::as_str)
                    .and_then(|s| s.parse::<Timestamp>().ok());
            }
            if let Some(arr) = val.get("files").and_then(Value::as_array) {
                files.extend(arr.iter().cloned());
            }
        }
        Ok((commit_ts.unwrap_or_else(Timestamp::now), files))
    }

    /// Fetch the full default-branch blob map (`path -> blob_sha`), falling back to iterative
    /// subtree traversal if GitHub truncates the recursive tree response.
    async fn fetch_full_tree_blobs(
        &self,
        repo: &str,
        default_branch: &str,
        token: &str,
    ) -> Result<HashMap<String, String>> {
        let tree_url = format!(
            "{}/repos/{repo}/git/trees/{default_branch}?recursive=1",
            self.config.github_api_base
        );
        let tree_val = self.get_json(&tree_url, token).await?;
        let truncated = tree_val
            .get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if !truncated {
            let entries = tree_val
                .get("tree")
                .and_then(Value::as_array)
                .context("tree response missing tree array")?;
            let mut blobs = HashMap::new();
            for entry in entries {
                if entry.get("type").and_then(Value::as_str) == Some("blob")
                    && let (Some(path), Some(sha)) = (
                        entry.get("path").and_then(Value::as_str),
                        entry.get("sha").and_then(Value::as_str),
                    )
                {
                    blobs.insert(path.to_string(), sha.to_string());
                }
            }
            return Ok(blobs);
        }

        // Fallback for truncated trees: walk subtrees iteratively without recursion.
        let mut blobs = HashMap::new();
        let mut stack: Vec<(String, String)> = vec![(String::new(), default_branch.to_string())];
        while let Some((prefix, tree_ref)) = stack.pop() {
            let url = format!(
                "{}/repos/{repo}/git/trees/{tree_ref}",
                self.config.github_api_base
            );
            let val = self.get_json(&url, token).await?;
            let entries = val
                .get("tree")
                .and_then(Value::as_array)
                .context("subtree response missing tree array")?;
            for entry in entries {
                let Some(name) = entry.get("path").and_then(Value::as_str) else {
                    continue;
                };
                let Some(sha) = entry.get("sha").and_then(Value::as_str) else {
                    continue;
                };
                let full_path = if prefix.is_empty() {
                    name.to_string()
                } else {
                    format!("{prefix}/{name}")
                };
                match entry.get("type").and_then(Value::as_str) {
                    Some("blob") => {
                        blobs.insert(full_path, sha.to_string());
                    }
                    Some("tree") => {
                        stack.push((full_path, sha.to_string()));
                    }
                    _ => {}
                }
            }
        }
        Ok(blobs)
    }

    async fn check_run_review_status(
        &self,
        repo: &str,
        sha: &str,
        token: &str,
    ) -> Result<ReviewCheckStatus> {
        let url = format!(
            "{}/repos/{repo}/commits/{sha}/check-runs?per_page=50",
            self.config.github_api_base
        );
        let val = self.get_json(&url, token).await?;
        let resp: GhCheckRunsResp = serde_json::from_value(val)?;
        let mut pending = false;
        for cr in &resp.check_runs {
            if let Ok(raw) = serde_json::to_string(cr)
                && let Some(outcome) = parse_check_run(&raw)
            {
                match outcome {
                    CheckRunOutcome::Reviewed { .. } => return Ok(ReviewCheckStatus::Reviewed),
                    CheckRunOutcome::InProgress { .. } | CheckRunOutcome::Queued => pending = true,
                    _ => {}
                }
            }
        }
        if pending {
            Ok(ReviewCheckStatus::Pending)
        } else {
            Ok(ReviewCheckStatus::NotReviewed)
        }
    }

    /// Walk new default-branch commits (capped at 20 per poll tick) and update `file_coverage`.
    pub(super) async fn scan_repo_coverage(
        &self,
        repo: &str,
        default_branch: &str,
        token: &str,
    ) -> Result<()> {
        let cursor = self.db.get_scan_cursor(repo).await?;
        let existing = self.db.list_file_coverage(repo).await?;
        let mut map: HashMap<String, FileCoverageState> =
            existing.into_iter().map(|f| (f.path.clone(), f)).collect();

        // First scan: require a complete default-branch tree before advancing any cursor.
        let mut backfilled_blobs: Vec<(String, String)> = Vec::new();
        let mut dirty_paths: HashSet<String> = HashSet::new();
        let initial_tree_blobs: Option<HashMap<String, String>> = if cursor.is_none() {
            let blobs = self
                .fetch_full_tree_blobs(repo, default_branch, token)
                .await?;
            let now_str = Timestamp::now().to_string();
            for (path, blob) in &blobs {
                let excluded = is_excluded_path(path);
                let entry = map.entry(path.clone()).or_insert(FileCoverageState {
                    path: path.clone(),
                    reviewed_blob: None,
                    current_blob: Some(blob.clone()),
                    reviewed_commit: None,
                    by: None,
                    unreviewed_lines: if excluded { 0 } else { 1 },
                    unreviewed_since: if excluded {
                        None
                    } else {
                        Some(now_str.clone())
                    },
                    excluded,
                });
                if entry.current_blob.is_none() {
                    entry.current_blob = Some(blob.clone());
                }
                dirty_paths.insert(path.clone());
            }
            Some(blobs)
        } else {
            if let Some(base_sha) = cursor.as_deref()
                && map.values().any(|f| f.current_blob.is_none())
            {
                let cursor_blobs = self.fetch_full_tree_blobs(repo, base_sha, token).await?;
                for (path, entry) in map.iter_mut() {
                    if entry.current_blob.is_none()
                        && let Some(blob) = cursor_blobs.get(path)
                    {
                        entry.current_blob = Some(blob.clone());
                        backfilled_blobs.push((path.clone(), blob.clone()));
                    }
                }
            }
            None
        };

        // Collect commits to process in chronological (oldest-first) order with deferred ETag.
        let (etag_url, pending_etag, commit_shas): (String, Option<String>, Vec<String>) =
            match cursor.as_deref() {
                None => {
                    let commits_url = format!(
                        "{}/repos/{repo}/commits?sha={default_branch}&per_page=20",
                        self.config.github_api_base
                    );
                    let Some((Value::Array(arr), etag)) =
                        self.get_with_deferred_etag(&commits_url, token).await?
                    else {
                        return Ok(());
                    };
                    let shas = arr
                        .into_iter()
                        .rev()
                        .filter_map(|c| {
                            c.get("sha")
                                .and_then(Value::as_str)
                                .map(ToString::to_string)
                        })
                        .collect();
                    (commits_url, etag, shas)
                }
                Some(base_sha) => {
                    let cmp_url = format!(
                        "{}/repos/{repo}/compare/{base_sha}...{default_branch}",
                        self.config.github_api_base
                    );
                    let Some((cmp_val, etag)) =
                        self.get_with_deferred_etag(&cmp_url, token).await?
                    else {
                        self.db
                            .backfill_current_blobs(repo, &backfilled_blobs)
                            .await?;
                        return Ok(());
                    };
                    let shas = cmp_val
                        .get("commits")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .take(20)
                                .filter_map(|c| {
                                    c.get("sha")
                                        .and_then(Value::as_str)
                                        .map(ToString::to_string)
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    (cmp_url, etag, shas)
                }
            };

        if commit_shas.is_empty() && cursor.is_some() {
            self.db
                .backfill_current_blobs(repo, &backfilled_blobs)
                .await?;
            if let Some(etag) = pending_etag {
                self.db.set_etag(&etag_url, &etag).await?;
            }
            return Ok(());
        }

        let mut removed_paths: Vec<String> = Vec::new();
        let mut last_sha: Option<String> = None;
        let mut completed_all = true;

        for sha in &commit_shas {
            let Ok((commit_ts, raw_files)) =
                self.fetch_commit_with_all_files(repo, sha, token).await
            else {
                completed_all = false;
                break;
            };

            let pulls_url = format!(
                "{}/repos/{repo}/commits/{sha}/pulls",
                self.config.github_api_base
            );
            let Ok(Value::Array(prs)) = self.get_json(&pulls_url, token).await else {
                completed_all = false;
                break;
            };

            let mut reviewed = false;
            let mut pending_or_err = false;
            for pr in prs {
                if let Some(head_sha) = pr
                    .get("head")
                    .and_then(|h| h.get("sha"))
                    .and_then(Value::as_str)
                {
                    match self.check_run_review_status(repo, head_sha, token).await {
                        Ok(ReviewCheckStatus::Reviewed) => {
                            reviewed = true;
                            break;
                        }
                        Ok(ReviewCheckStatus::Pending) | Err(_) => {
                            pending_or_err = true;
                        }
                        Ok(ReviewCheckStatus::NotReviewed) => {}
                    }
                }
            }
            // Stop advancing the cursor before a commit whose CodeRabbit check is still in progress
            // or whose verdict could not be fetched, so the next tick reconciles it cleanly.
            if !reviewed && pending_or_err {
                completed_all = false;
                break;
            }

            let mut changes = Vec::new();
            for f in &raw_files {
                let Some(path) = f.get("filename").and_then(Value::as_str) else {
                    continue;
                };
                let status = f.get("status").and_then(Value::as_str).unwrap_or("");
                if status == "renamed"
                    && let Some(prev) = f.get("previous_filename").and_then(Value::as_str)
                {
                    removed_paths.push(prev.to_string());
                    changes.push(CommitFileChange {
                        path: prev.to_string(),
                        blob_sha: None,
                        lines_changed: 0,
                        removed: true,
                    });
                }
                let removed = status == "removed";
                if removed {
                    removed_paths.push(path.to_string());
                }
                let additions = f.get("additions").and_then(Value::as_u64).unwrap_or(0);
                let deletions = f.get("deletions").and_then(Value::as_u64).unwrap_or(0);
                changes.push(CommitFileChange {
                    path: path.to_string(),
                    blob_sha: f
                        .get("sha")
                        .and_then(Value::as_str)
                        .map(ToString::to_string),
                    lines_changed: (additions + deletions) as u32,
                    removed,
                });
            }

            let verdict = if reviewed {
                CommitVerdict::Reviewed {
                    by: "pr".to_string(),
                    commit_sha: sha.clone(),
                }
            } else {
                CommitVerdict::Unreviewed { at: commit_ts }
            };

            for ch in &changes {
                if !ch.removed {
                    dirty_paths.insert(ch.path.clone());
                }
            }
            apply_commit_changes(&mut map, &changes, &verdict);
            last_sha = Some(sha.clone());
        }

        // After replaying initial history, apply `[review only]` baseline PRs only for files
        // currently on the default branch whose blob SHA matches the reviewed baseline blob.
        if let Some(current_blobs) = &initial_tree_blobs
            && last_sha.is_some()
        {
            let closed_url = format!(
                "{}/repos/{repo}/pulls?state=closed&sort=updated&direction=desc&per_page=20",
                self.config.github_api_base
            );
            if let Ok(Value::Array(prs)) = self.get_json(&closed_url, token).await {
                for pr in prs {
                    let title = pr.get("title").and_then(Value::as_str).unwrap_or("");
                    if !title.starts_with("[review only]") {
                        continue;
                    }
                    let Some(pr_num) = pr.get("number").and_then(Value::as_u64) else {
                        continue;
                    };
                    let Some(head_sha) = pr
                        .get("head")
                        .and_then(|h| h.get("sha"))
                        .and_then(Value::as_str)
                    else {
                        continue;
                    };
                    if !matches!(
                        self.check_run_review_status(repo, head_sha, token).await,
                        Ok(ReviewCheckStatus::Reviewed)
                    ) {
                        continue;
                    }
                    let files_url = format!(
                        "{}/repos/{repo}/pulls/{pr_num}/files?per_page=100",
                        self.config.github_api_base
                    );
                    if let Ok(files) = self.get_paginated_array(&files_url, token).await {
                        let matching: Vec<CommitFileChange> = files
                            .iter()
                            .filter_map(|f| {
                                let path = f.get("filename").and_then(Value::as_str)?;
                                let blob = f.get("sha").and_then(Value::as_str)?;
                                if current_blobs.get(path).map(String::as_str) != Some(blob) {
                                    return None;
                                }
                                Some(CommitFileChange {
                                    path: path.to_string(),
                                    blob_sha: Some(blob.to_string()),
                                    lines_changed: 0,
                                    removed: false,
                                })
                            })
                            .collect();
                        for ch in &matching {
                            dirty_paths.insert(ch.path.clone());
                        }
                        apply_commit_changes(
                            &mut map,
                            &matching,
                            &CommitVerdict::Reviewed {
                                by: "full".to_string(),
                                commit_sha: head_sha.to_string(),
                            },
                        );
                    }
                }
            }
        }

        if last_sha.is_none() && initial_tree_blobs.is_none() {
            return Ok(());
        }

        self.db
            .backfill_current_blobs(repo, &backfilled_blobs)
            .await?;
        let deleted: Vec<String> = removed_paths
            .into_iter()
            .filter(|p| !map.contains_key(p))
            .collect();
        let upserts: Vec<FileCoverageState> = map
            .into_values()
            .filter(|f| dirty_paths.contains(&f.path))
            .collect();
        self.db
            .commit_coverage_batch(repo, &deleted, &upserts, last_sha.as_deref())
            .await?;

        if completed_all && let Some(etag) = pending_etag {
            self.db.set_etag(&etag_url, &etag).await?;
        }
        if let Some(sha) = last_sha {
            info!(repo, scanned = commit_shas.len(), cursor = %sha, "updated coverage map");
        }
        Ok(())
    }
}

enum ReviewCheckStatus {
    Reviewed,
    Pending,
    NotReviewed,
}

