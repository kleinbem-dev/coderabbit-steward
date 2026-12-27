use crate::config::Config;
use crate::coverage::CommitFileChange;
use crate::findings::{ParsedFinding, parse_outside_diff_findings, parse_review_comment};
use crate::parse::check_run::{CheckRunOutcome, parse_check_run};
use crate::parse::is_coderabbit_login;
use crate::synthetic::{ProactiveBatch, build_base_tree_patch_entries};
use anyhow::{Context, Result};
use jiff::Timestamp;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use reqwest::header::{AUTHORIZATION, USER_AGENT};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};
use tracing::warn;

#[derive(Debug, Clone)]
pub struct OpenedProactivePr {
    pub pr_number: u64,
    pub head_sha: String,
    pub base_branch: String,
    pub head_branch: String,
}

#[derive(Debug)]
pub struct OpenProactivePrError {
    pub error: anyhow::Error,
    /// True once the request reached ref/PR creation on GitHub, so recovery must probe remote
    /// state before releasing the opening intent.
    pub remote_touched: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSyntheticPr {
    pub pr_number: u64,
    pub head_sha: String,
    pub is_closed: bool,
    pub labels: Vec<String>,
}

#[derive(Debug, Serialize)]
struct AppClaims {
    iat: i64,
    exp: i64,
    iss: String,
}

#[derive(Debug, Deserialize)]
struct RepoInstallation {
    id: u64,
}

#[derive(Debug, Deserialize)]
struct InstallationTokenResp {
    token: String,
}

struct CachedToken {
    token: String,
    fetched_at: Instant,
}

pub struct GitHubActuator {
    client: reqwest::Client,
    config: Config,
    installation_tokens: HashMap<String, CachedToken>,
}

fn build_repo_ref_url(base: &str, repo: &str, tail: &[&str], git_ref: &str) -> Result<reqwest::Url> {
    let (owner, name) = repo
        .split_once('/')
        .with_context(|| format!("invalid repo name: {repo}"))?;
    let mut url = reqwest::Url::parse(base).with_context(|| format!("invalid GitHub API base: {base}"))?;
    {
        let mut segs = url
            .path_segments_mut()
            .map_err(|()| anyhow::anyhow!("GitHub API base cannot be a base: {base}"))?;
        segs.pop_if_empty();
        segs.extend(["repos", owner, name]);
        segs.extend(tail);
        segs.extend(git_ref.split('/'));
    }
    Ok(url)
}

impl GitHubActuator {
    pub fn new(config: Config) -> Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()?;
        Ok(Self {
            client,
            config,
            installation_tokens: HashMap::new(),
        })
    }

    /// Pre-populate the installation token cache for an owner (useful for tests and externally
    /// minted installation tokens).
    pub fn cache_installation_token(&mut self, owner: &str, token: String) {
        self.installation_tokens.insert(
            owner.to_string(),
            CachedToken {
                token,
                fetched_at: Instant::now(),
            },
        );
    }

    /// Re-trigger a CodeRabbit review on a PR by removing and re-adding `cr-review`.
    /// Requires a human user PAT (`CR_STEWARD_USER_TOKEN`) because CodeRabbit intentionally
    /// ignores label events authored by GitHub Apps to avoid bot loops.
    pub async fn retrigger_cr_review_label(&self, repo: &str, pr_number: u64) -> Result<()> {
        let token = self
            .config
            .github_user_token
            .as_deref()
            .context("CR_STEWARD_USER_TOKEN not configured; cannot re-trigger cr-review label")?;

        let del_url = format!(
            "{}/repos/{repo}/issues/{pr_number}/labels/cr-review",
            self.config.github_api_base
        );
        let del_resp = self
            .client
            .delete(&del_url)
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .header(USER_AGENT, "coderabbit-steward/0.1")
            .header("Accept", "application/vnd.github+json")
            .send()
            .await?;
        if del_resp.status() != reqwest::StatusCode::NOT_FOUND {
            del_resp.error_for_status()?;
        }

        let add_url = format!(
            "{}/repos/{repo}/issues/{pr_number}/labels",
            self.config.github_api_base
        );
        self.client
            .post(&add_url)
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .header(USER_AGENT, "coderabbit-steward/0.1")
            .header("Accept", "application/vnd.github+json")
            .json(&serde_json::json!({ "labels": ["cr-review"] }))
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    /// Create an advisory `cr-steward` check run on a PR head commit via the GitHub App.
    /// Uses an App installation token exclusively (the check-runs endpoint rejects PATs).
    pub async fn post_steward_check_run(
        &mut self,
        repo: &str,
        head_sha: &str,
        title: &str,
        summary: &str,
        status: &str,
        conclusion: Option<&str>,
    ) -> Result<()> {
        let token = self.installation_token_for_repo(repo).await?;
        let url = format!("{}/repos/{repo}/check-runs", self.config.github_api_base);
        let mut body = serde_json::json!({
            "name": "cr-steward",
            "head_sha": head_sha,
            "status": status,
            "output": {
                "title": title,
                "summary": summary,
            }
        });
        if let Some(c) = conclusion {
            body["conclusion"] = serde_json::Value::String(c.to_string());
        }

        self.client
            .post(&url)
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .header(USER_AGENT, "coderabbit-steward/0.1")
            .header("Accept", "application/vnd.github+json")
            .json(&body)
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    pub async fn get_pr_head_sha(&mut self, repo: &str, pr_number: u64) -> Result<Option<String>> {
        let token = self.read_token_for_repo(repo).await?;
        let url = format!("{}/repos/{repo}/pulls/{pr_number}", self.config.github_api_base);
        let resp: serde_json::Value = self
            .client
            .get(&url)
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .header(USER_AGENT, "coderabbit-steward/0.1")
            .header("Accept", "application/vnd.github+json")
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(resp
            .get("head")
            .and_then(|h| h.get("sha"))
            .and_then(serde_json::Value::as_str)
            .map(ToString::to_string))
    }

    /// Build two synthetic `review/<area>-<ts>/{base,all}` branches via the App (Git Data API)
    /// and open a draft PR + apply `cr-review`/`cr-proactive` labels via the user PAT so CodeRabbit
    /// reviews the exact unreviewed diff.
    pub async fn open_proactive_pr(
        &mut self,
        repo: &str,
        default_branch: &str,
        batch: &ProactiveBatch,
    ) -> Result<OpenedProactivePr> {
        let safe_area: String = batch
            .area
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
            .collect();
        let ts = Timestamp::now().as_second();
        let base_branch = format!("review/{safe_area}-{ts}/base");
        let head_branch = format!("review/{safe_area}-{ts}/all");
        self.open_proactive_pr_with_branches(repo, default_branch, batch, &base_branch, &head_branch)
            .await
            .map_err(|err| err.error)
    }

    /// Open a proactive synthetic review PR using caller-supplied (pre-persisted) branch names so
    /// crashes or DB write failures after remote creation can correlate and resume or clean up.
    pub async fn open_proactive_pr_with_branches(
        &mut self,
        repo: &str,
        default_branch: &str,
        batch: &ProactiveBatch,
        base_branch: &str,
        head_branch: &str,
    ) -> std::result::Result<OpenedProactivePr, OpenProactivePrError> {
        let pre_err = |error: anyhow::Error| OpenProactivePrError {
            error,
            remote_touched: false,
        };
        let post_err = |error: anyhow::Error| OpenProactivePrError {
            error,
            remote_touched: true,
        };

        let user_token = self
            .config
            .github_user_token
            .as_deref()
            .context("CR_STEWARD_USER_TOKEN not configured; cannot open proactive PR")
            .map_err(pre_err)?
            .to_string();
        let app_token = self
            .installation_token_for_repo(repo)
            .await
            .map_err(pre_err)?;

        // 1. Resolve current default-branch commit & tree SHA.
        let ref_url = build_repo_ref_url(
            &self.config.github_api_base,
            repo,
            &["git", "ref", "heads"],
            default_branch,
        )
        .map_err(pre_err)?;
        let ref_val: Value = self
            .client
            .get(ref_url)
            .header(AUTHORIZATION, format!("Bearer {app_token}"))
            .header(USER_AGENT, "coderabbit-steward/0.1")
            .header("Accept", "application/vnd.github+json")
            .send()
            .await
            .map_err(|e| pre_err(e.into()))?
            .error_for_status()
            .map_err(|e| pre_err(e.into()))?
            .json()
            .await
            .map_err(|e| pre_err(e.into()))?;
        let default_commit_sha = ref_val
            .get("object")
            .and_then(|o| o.get("sha"))
            .and_then(Value::as_str)
            .context("missing default branch commit sha")
            .map_err(pre_err)?
            .to_string();

        let commit_url = format!(
            "{}/repos/{repo}/git/commits/{default_commit_sha}",
            self.config.github_api_base
        );
        let commit_val: Value = self
            .client
            .get(&commit_url)
            .header(AUTHORIZATION, format!("Bearer {app_token}"))
            .header(USER_AGENT, "coderabbit-steward/0.1")
            .header("Accept", "application/vnd.github+json")
            .send()
            .await
            .map_err(|e| pre_err(e.into()))?
            .error_for_status()
            .map_err(|e| pre_err(e.into()))?
            .json()
            .await
            .map_err(|e| pre_err(e.into()))?;
        let head_tree_sha = commit_val
            .get("tree")
            .and_then(|t| t.get("sha"))
            .and_then(Value::as_str)
            .context("missing default branch tree sha")
            .map_err(pre_err)?
            .to_string();

        // 2. Resolve head blob entries for the batch (falling back to targeted subtree lookups
        //    when GitHub truncates `?recursive=1`) and retrieve reviewed modes from reviewed_commit.
        let wanted_paths: HashSet<&str> = batch.files.iter().map(|f| f.path.as_str()).collect();
        let head_blobs = self
            .resolve_tree_blob_entries(repo, &app_token, &head_tree_sha, &wanted_paths)
            .await
            .map_err(pre_err)?;

        let mut reviewed_modes: HashMap<String, String> = HashMap::new();
        let mut by_reviewed_commit: BTreeMap<&str, Vec<(&str, &str)>> = BTreeMap::new();
        for file in &batch.files {
            if let (Some(reviewed_commit), Some(reviewed_blob)) = (
                file.reviewed_commit.as_deref(),
                file.reviewed_blob.as_deref(),
            ) {
                by_reviewed_commit
                    .entry(reviewed_commit)
                    .or_default()
                    .push((file.path.as_str(), reviewed_blob));
            }
        }
        for (reviewed_commit, files) in by_reviewed_commit {
            let commit_paths: HashSet<&str> = files.iter().map(|(p, _)| *p).collect();
            match self
                .resolve_tree_blob_entries(repo, &app_token, reviewed_commit, &commit_paths)
                .await
            {
                Ok(entries) => {
                    for (path, reviewed_blob) in files {
                        if let Some((mode, sha)) = entries.get(path)
                            && sha == reviewed_blob
                        {
                            reviewed_modes.insert(path.to_string(), mode.clone());
                        }
                    }
                }
                Err(err) => {
                    warn!(
                        repo,
                        reviewed_commit,
                        error = %err,
                        "failed to resolve reviewed file modes; falling back to head mode"
                    );
                }
            }
        }

        let patch_entries =
            build_base_tree_patch_entries(&head_blobs, &batch.files, &reviewed_modes);
        if patch_entries.is_empty() {
            return Err(pre_err(anyhow::anyhow!(
                "no unreviewed changes remain in batch for {repo}"
            )));
        }
        let create_tree_url = format!("{}/repos/{repo}/git/trees", self.config.github_api_base);
        let base_tree_resp: Value = self
            .client
            .post(&create_tree_url)
            .header(AUTHORIZATION, format!("Bearer {app_token}"))
            .header(USER_AGENT, "coderabbit-steward/0.1")
            .header("Accept", "application/vnd.github+json")
            .json(&serde_json::json!({
                "base_tree": head_tree_sha,
                "tree": patch_entries,
            }))
            .send()
            .await
            .map_err(|e| pre_err(e.into()))?
            .error_for_status()
            .map_err(|e| pre_err(e.into()))?
            .json()
            .await
            .map_err(|e| pre_err(e.into()))?;
        let base_tree_sha = base_tree_resp
            .get("sha")
            .and_then(Value::as_str)
            .context("missing created base tree sha")
            .map_err(pre_err)?
            .to_string();

        // 3. Create synthetic base & head commits (unsigned; review/** is outside default branch ruleset).
        let create_commit_url = format!("{}/repos/{repo}/git/commits", self.config.github_api_base);
        let base_commit_resp: Value = self
            .client
            .post(&create_commit_url)
            .header(AUTHORIZATION, format!("Bearer {app_token}"))
            .header(USER_AGENT, "coderabbit-steward/0.1")
            .header("Accept", "application/vnd.github+json")
            .json(&serde_json::json!({
                "message": format!("review({}): base snapshot", batch.area),
                "tree": base_tree_sha,
            }))
            .send()
            .await
            .map_err(|e| pre_err(e.into()))?
            .error_for_status()
            .map_err(|e| pre_err(e.into()))?
            .json()
            .await
            .map_err(|e| pre_err(e.into()))?;
        let base_commit_sha = base_commit_resp
            .get("sha")
            .and_then(Value::as_str)
            .context("missing base commit sha")
            .map_err(pre_err)?
            .to_string();

        let head_commit_resp: Value = self
            .client
            .post(&create_commit_url)
            .header(AUTHORIZATION, format!("Bearer {app_token}"))
            .header(USER_AGENT, "coderabbit-steward/0.1")
            .header("Accept", "application/vnd.github+json")
            .json(&serde_json::json!({
                "message": format!("review({}): unreviewed delta ({} files)", batch.area, batch.files.len()),
                "tree": head_tree_sha,
                "parents": [base_commit_sha],
            }))
            .send()
            .await
            .map_err(|e| pre_err(e.into()))?
            .error_for_status()
            .map_err(|e| pre_err(e.into()))?
            .json()
            .await
            .map_err(|e| pre_err(e.into()))?;
        let head_commit_sha = head_commit_resp
            .get("sha")
            .and_then(Value::as_str)
            .context("missing head commit sha")
            .map_err(pre_err)?
            .to_string();

        // 4. Push the caller-supplied refs/heads/review/** branches, rolling back on partial failure.
        let base_branch = base_branch.to_string();
        let head_branch = head_branch.to_string();
        let refs_url = format!("{}/repos/{repo}/git/refs", self.config.github_api_base);
        let mut created_refs: Vec<String> = Vec::new();
        for (branch, sha) in [(&base_branch, &base_commit_sha), (&head_branch, &head_commit_sha)] {
            let res = self
                .client
                .post(&refs_url)
                .header(AUTHORIZATION, format!("Bearer {app_token}"))
                .header(USER_AGENT, "coderabbit-steward/0.1")
                .header("Accept", "application/vnd.github+json")
                .json(&serde_json::json!({
                    "ref": format!("refs/heads/{branch}"),
                    "sha": sha,
                }))
                .send()
                .await
                .and_then(|r| r.error_for_status());
            match res {
                Ok(_) => created_refs.push(branch.clone()),
                Err(err) => {
                    self.delete_refs_best_effort(repo, &app_token, &created_refs).await;
                    return Err(post_err(err.into()));
                }
            }
        }

        // 5. Open draft PR and apply labels via user PAT, rolling back PR & refs on failure.
        let pr_url = format!("{}/repos/{repo}/pulls", self.config.github_api_base);
        let pr_res = self
            .client
            .post(&pr_url)
            .header(AUTHORIZATION, format!("Bearer {user_token}"))
            .header(USER_AGENT, "coderabbit-steward/0.1")
            .header("Accept", "application/vnd.github+json")
            .json(&serde_json::json!({
                "title": format!("[review only] proactive: {}", batch.area),
                "head": head_branch,
                "base": base_branch,
                "draft": true,
                "body": format!(
                    "Automated proactive review of {} unreviewed file(s) (~{} lines) in `{}`.\n\nWill be closed automatically once CodeRabbit finishes.",
                    batch.files.len(),
                    batch.total_lines,
                    batch.area
                ),
            }))
            .send()
            .await
            .and_then(|r| r.error_for_status());
        let pr_resp: Value = match pr_res {
            Ok(resp) => resp.json().await.map_err(|e| post_err(e.into()))?,
            Err(err) => {
                self.delete_refs_best_effort(repo, &app_token, &created_refs).await;
                return Err(post_err(err.into()));
            }
        };
        let pr_number = pr_resp
            .get("number")
            .and_then(Value::as_u64)
            .context("missing opened PR number")
            .map_err(post_err)?;

        let labels_url = format!(
            "{}/repos/{repo}/issues/{pr_number}/labels",
            self.config.github_api_base
        );
        let label_res = self
            .client
            .post(&labels_url)
            .header(AUTHORIZATION, format!("Bearer {user_token}"))
            .header(USER_AGENT, "coderabbit-steward/0.1")
            .header("Accept", "application/vnd.github+json")
            .json(&serde_json::json!({ "labels": ["cr-review", "cr-proactive"] }))
            .send()
            .await
            .and_then(|r| r.error_for_status());
        if let Err(err) = label_res {
            let close_url = format!("{}/repos/{repo}/pulls/{pr_number}", self.config.github_api_base);
            let _ = self
                .client
                .patch(&close_url)
                .header(AUTHORIZATION, format!("Bearer {app_token}"))
                .header(USER_AGENT, "coderabbit-steward/0.1")
                .header("Accept", "application/vnd.github+json")
                .json(&serde_json::json!({ "state": "closed" }))
                .send()
                .await;
            self.delete_refs_best_effort(repo, &app_token, &created_refs).await;
            return Err(post_err(err.into()));
        }

        Ok(OpenedProactivePr {
            pr_number,
            head_sha: head_commit_sha,
            base_branch,
            head_branch,
        })
    }

    /// Resolve `(mode, sha)` for each requested blob path at `tree_ref`.
    /// Uses `?recursive=1` first; when GitHub truncates the recursive tree, resolves only the
    /// directory prefixes leading to `wanted_paths` via non-recursive subtree lookups so large
    /// repositories never build from a truncated tree or abandon the batch.
    async fn resolve_tree_blob_entries(
        &self,
        repo: &str,
        token: &str,
        tree_ref: &str,
        wanted_paths: &HashSet<&str>,
    ) -> Result<HashMap<String, (String, String)>> {
        if wanted_paths.is_empty() {
            return Ok(HashMap::new());
        }
        let mut tree_url = build_repo_ref_url(
            &self.config.github_api_base,
            repo,
            &["git", "trees"],
            tree_ref,
        )?;
        tree_url.query_pairs_mut().append_pair("recursive", "1");
        let tree_val: Value = self
            .client
            .get(tree_url)
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .header(USER_AGENT, "coderabbit-steward/0.1")
            .header("Accept", "application/vnd.github+json")
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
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
                    && let (Some(path), Some(mode), Some(sha)) = (
                        entry.get("path").and_then(Value::as_str),
                        entry.get("mode").and_then(Value::as_str),
                        entry.get("sha").and_then(Value::as_str),
                    )
                    && wanted_paths.contains(path)
                {
                    blobs.insert(path.to_string(), (mode.to_string(), sha.to_string()));
                }
            }
            return Ok(blobs);
        }

        let mut needed_dirs: HashSet<String> = HashSet::new();
        for path in wanted_paths {
            let mut prefix = *path;
            while let Some((dir, _)) = prefix.rsplit_once('/') {
                if !needed_dirs.insert(dir.to_string()) {
                    break;
                }
                prefix = dir;
            }
        }

        let mut blobs = HashMap::new();
        let mut stack: Vec<(String, String)> = vec![(String::new(), tree_ref.to_string())];
        while let Some((prefix, cur_ref)) = stack.pop() {
            let url = build_repo_ref_url(
                &self.config.github_api_base,
                repo,
                &["git", "trees"],
                &cur_ref,
            )?;
            let val: Value = self
                .client
                .get(url)
                .header(AUTHORIZATION, format!("Bearer {token}"))
                .header(USER_AGENT, "coderabbit-steward/0.1")
                .header("Accept", "application/vnd.github+json")
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            if val
                .get("truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                anyhow::bail!(
                    "subtree {cur_ref} truncated for {repo}; refusing to build partial synthetic base"
                );
            }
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
                    Some("blob") if wanted_paths.contains(full_path.as_str()) => {
                        if let Some(mode) = entry.get("mode").and_then(Value::as_str) {
                            blobs.insert(full_path, (mode.to_string(), sha.to_string()));
                        }
                    }
                    Some("tree") if needed_dirs.contains(&full_path) => {
                        stack.push((full_path, sha.to_string()));
                    }
                    _ => {}
                }
            }
        }
        Ok(blobs)
    }

    async fn delete_refs_best_effort(&self, repo: &str, app_token: &str, branches: &[String]) {
        for branch in branches {
            let ref_url = format!(
                "{}/repos/{repo}/git/refs/heads/{branch}",
                self.config.github_api_base
            );
            let _ = self
                .client
                .delete(&ref_url)
                .header(AUTHORIZATION, format!("Bearer {app_token}"))
                .header(USER_AGENT, "coderabbit-steward/0.1")
                .header("Accept", "application/vnd.github+json")
                .send()
                .await;
        }
    }

    fn parse_next_link(headers: &reqwest::header::HeaderMap) -> Option<String> {
        let link = headers.get("link")?.to_str().ok()?;
        for part in link.split(',') {
            let mut segs = part.trim().split(';');
            let url_part = segs.next()?.trim();
            let is_next = segs.any(|s| s.trim() == r#"rel="next""#);
            if is_next && url_part.starts_with('<') && url_part.ends_with('>') {
                return Some(url_part[1..url_part.len() - 1].to_string());
            }
        }
        None
    }

    async fn get_paginated_array(&self, first_url: &str, token: &str) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        let mut next = Some(first_url.to_string());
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
            let page: Value = resp.json().await?;
            if let Some(arr) = page.as_array() {
                out.extend(arr.iter().cloned());
            }
        }
        Ok(out)
    }

    /// Return whether a PR is already closed on GitHub.
    pub async fn is_pr_closed(&mut self, repo: &str, pr_number: u64) -> Result<bool> {
        let token = self.read_token_for_repo(repo).await?;
        let url = format!("{}/repos/{repo}/pulls/{pr_number}", self.config.github_api_base);
        let resp: Value = self
            .client
            .get(&url)
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .header(USER_AGENT, "coderabbit-steward/0.1")
            .header("Accept", "application/vnd.github+json")
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(resp.get("state").and_then(Value::as_str) == Some("closed"))
    }

    /// Fetch all files covered by a PR (paginated) so coverage can advance after proactive review.
    pub async fn fetch_pr_files(&mut self, repo: &str, pr_number: u64) -> Result<Vec<CommitFileChange>> {
        let token = self.read_token_for_repo(repo).await?;
        let url = format!(
            "{}/repos/{repo}/pulls/{pr_number}/files?per_page=100",
            self.config.github_api_base
        );
        let raw = self.get_paginated_array(&url, &token).await?;
        Ok(raw
            .iter()
            .filter_map(|f| {
                let path = f.get("filename").and_then(Value::as_str)?.to_string();
                let removed = f.get("status").and_then(Value::as_str) == Some("removed");
                Some(CommitFileChange {
                    path,
                    blob_sha: f.get("sha").and_then(Value::as_str).map(ToString::to_string),
                    lines_changed: f.get("changes").and_then(Value::as_u64).unwrap_or(0) as u32,
                    removed,
                })
            })
            .collect())
    }

    /// Fetch every blob path and SHA on a ref/tree (such as the default branch), walking subtrees
    /// iteratively if GitHub truncates the recursive tree response.
    pub async fn fetch_tree_blobs(
        &mut self,
        repo: &str,
        tree_ref: &str,
    ) -> Result<HashMap<String, String>> {
        let token = self.read_token_for_repo(repo).await?;
        let mut tree_url = build_repo_ref_url(
            &self.config.github_api_base,
            repo,
            &["git", "trees"],
            tree_ref,
        )?;
        tree_url.query_pairs_mut().append_pair("recursive", "1");
        let tree_val: Value = self
            .client
            .get(tree_url)
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .header(USER_AGENT, "coderabbit-steward/0.1")
            .header("Accept", "application/vnd.github+json")
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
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

        let mut blobs = HashMap::new();
        let mut stack: Vec<(String, String)> = vec![(String::new(), tree_ref.to_string())];
        while let Some((prefix, cur_ref)) = stack.pop() {
            let url = build_repo_ref_url(
                &self.config.github_api_base,
                repo,
                &["git", "trees"],
                &cur_ref,
            )?;
            let val: Value = self
                .client
                .get(url)
                .header(AUTHORIZATION, format!("Bearer {token}"))
                .header(USER_AGENT, "coderabbit-steward/0.1")
                .header("Accept", "application/vnd.github+json")
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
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

    /// Check whether a PR's head commit has a finished CodeRabbit check run (following pagination).
    pub async fn pr_coderabbit_outcome(
        &mut self,
        repo: &str,
        head_sha: &str,
    ) -> Result<Option<CheckRunOutcome>> {
        let token = self.read_token_for_repo(repo).await?;
        let mut next = Some(format!(
            "{}/repos/{repo}/commits/{head_sha}/check-runs?per_page=100",
            self.config.github_api_base
        ));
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
            let page: Value = resp.json().await?;
            let runs = page.get("check_runs").and_then(Value::as_array);
            for cr in runs.into_iter().flatten() {
                if let Ok(raw) = serde_json::to_string(cr)
                    && let Some(outcome) = parse_check_run(&raw)
                {
                    return Ok(Some(outcome));
                }
            }
        }
        Ok(None)
    }

    /// Collect all paginated inline review comments and CodeRabbit outside-diff findings from a PR.
    pub async fn fetch_pr_findings(&mut self, repo: &str, pr_number: u64) -> Result<Vec<ParsedFinding>> {
        let token = self.read_token_for_repo(repo).await?;
        let mut out = Vec::new();

        let comments_url = format!(
            "{}/repos/{repo}/pulls/{pr_number}/comments?per_page=100",
            self.config.github_api_base
        );
        let comments = self.get_paginated_array(&comments_url, &token).await?;
        for c in &comments {
            if let Some(f) = parse_review_comment(c) {
                out.push(f);
            }
        }

        let reviews_url = format!(
            "{}/repos/{repo}/pulls/{pr_number}/reviews?per_page=100",
            self.config.github_api_base
        );
        let reviews = self.get_paginated_array(&reviews_url, &token).await?;
        for r in &reviews {
            let is_cr = r
                .get("user")
                .and_then(|u| u.get("login"))
                .and_then(Value::as_str)
                .is_some_and(is_coderabbit_login);
            if is_cr && let Some(body) = r.get("body").and_then(Value::as_str) {
                out.extend(parse_outside_diff_findings(body));
            }
        }
        Ok(out)
    }

    /// Locate an existing synthetic PR on GitHub by its unique `review/**` head branch name.
    pub async fn find_pr_by_head_branch(
        &mut self,
        repo: &str,
        head_branch: &str,
    ) -> Result<Option<RemoteSyntheticPr>> {
        let token = self.read_token_for_repo(repo).await?;
        let (owner, name) = repo
            .split_once('/')
            .with_context(|| format!("invalid repo name: {repo}"))?;
        let mut url = reqwest::Url::parse(&self.config.github_api_base)
            .with_context(|| format!("invalid GitHub API base: {}", self.config.github_api_base))?;
        {
            let mut segs = url
                .path_segments_mut()
                .map_err(|()| anyhow::anyhow!("GitHub API base cannot be a base"))?;
            segs.pop_if_empty();
            segs.extend(["repos", owner, name, "pulls"]);
        }
        url.query_pairs_mut()
            .append_pair("state", "all")
            .append_pair("head", &format!("{owner}:{head_branch}"))
            .append_pair("per_page", "10");

        let pulls: Value = self
            .client
            .get(url)
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .header(USER_AGENT, "coderabbit-steward/0.1")
            .header("Accept", "application/vnd.github+json")
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;

        let Some(arr) = pulls.as_array() else {
            return Ok(None);
        };
        for pr in arr {
            let pr_head_ref = pr
                .get("head")
                .and_then(|h| h.get("ref"))
                .and_then(Value::as_str);
            if pr_head_ref != Some(head_branch) {
                continue;
            }
            let Some(pr_number) = pr.get("number").and_then(Value::as_u64) else {
                continue;
            };
            let Some(head_sha) = pr
                .get("head")
                .and_then(|h| h.get("sha"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            let is_closed = pr.get("state").and_then(Value::as_str) == Some("closed");
            let labels = pr
                .get("labels")
                .and_then(Value::as_array)
                .map(|ls| {
                    ls.iter()
                        .filter_map(|l| l.get("name").and_then(Value::as_str).map(ToString::to_string))
                        .collect()
                })
                .unwrap_or_default();
            return Ok(Some(RemoteSyntheticPr {
                pr_number,
                head_sha: head_sha.to_string(),
                is_closed,
                labels,
            }));
        }
        Ok(None)
    }

    /// Apply missing `cr-review` / `cr-proactive` labels via user PAT when resuming a recovered PR.
    pub async fn ensure_proactive_pr_labels(
        &self,
        repo: &str,
        pr_number: u64,
        missing_labels: &[&str],
    ) -> Result<()> {
        if missing_labels.is_empty() {
            return Ok(());
        }
        let user_token = self
            .config
            .github_user_token
            .as_deref()
            .context("CR_STEWARD_USER_TOKEN not configured; cannot apply proactive PR labels")?;
        let labels_url = format!(
            "{}/repos/{repo}/issues/{pr_number}/labels",
            self.config.github_api_base
        );
        self.client
            .post(&labels_url)
            .header(AUTHORIZATION, format!("Bearer {user_token}"))
            .header(USER_AGENT, "coderabbit-steward/0.1")
            .header("Accept", "application/vnd.github+json")
            .json(&serde_json::json!({ "labels": missing_labels }))
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    /// Post a comment on a synthetic PR via the App installation token.
    pub async fn post_pr_comment(&mut self, repo: &str, pr_number: u64, body: &str) -> Result<()> {
        let token = self.installation_token_for_repo(repo).await?;
        let comment_url = format!(
            "{}/repos/{repo}/issues/{pr_number}/comments",
            self.config.github_api_base
        );
        self.client
            .post(&comment_url)
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .header(USER_AGENT, "coderabbit-steward/0.1")
            .header("Accept", "application/vnd.github+json")
            .json(&serde_json::json!({ "body": body }))
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    /// Close a synthetic PR on GitHub, treating 404/410 as already closed and returning an error
    /// on transient/auth failures so cleanup remains retryable.
    pub async fn close_pr(&mut self, repo: &str, pr_number: u64) -> Result<()> {
        let token = self.installation_token_for_repo(repo).await?;
        let pr_url = format!("{}/repos/{repo}/pulls/{pr_number}", self.config.github_api_base);
        let resp = self
            .client
            .patch(&pr_url)
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .header(USER_AGENT, "coderabbit-steward/0.1")
            .header("Accept", "application/vnd.github+json")
            .json(&serde_json::json!({ "state": "closed" }))
            .send()
            .await?;
        if matches!(
            resp.status(),
            reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::GONE
        ) {
            return Ok(());
        }
        resp.error_for_status()?;
        Ok(())
    }

    /// Delete a single `review/**` branch ref on GitHub. Treats 404 and GitHub's 422
    /// `"Reference does not exist"` response as already deleted; returns an error on any other
    /// failure so the caller can retry without losing the branch name.
    pub async fn delete_git_ref(&mut self, repo: &str, branch: &str) -> Result<()> {
        if !branch.starts_with("review/") {
            anyhow::bail!("refusing to delete non-review branch: {branch}");
        }
        let token = self.installation_token_for_repo(repo).await?;
        let ref_url = build_repo_ref_url(
            &self.config.github_api_base,
            repo,
            &["git", "refs", "heads"],
            branch,
        )?;
        let resp = self
            .client
            .delete(ref_url)
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .header(USER_AGENT, "coderabbit-steward/0.1")
            .header("Accept", "application/vnd.github+json")
            .send()
            .await?;
        let status = resp.status();
        if status.is_success() || status == reqwest::StatusCode::NOT_FOUND {
            return Ok(());
        }
        if status == reqwest::StatusCode::UNPROCESSABLE_ENTITY {
            let body = resp.text().await.unwrap_or_default();
            if body.to_ascii_lowercase().contains("reference does not exist") {
                return Ok(());
            }
            anyhow::bail!("failed to delete ref heads/{branch} on {repo}: HTTP 422 {body}");
        }
        resp.error_for_status()?;
        Ok(())
    }

    /// Close a proactive review PR and delete only the exact `review/**` branches created by this run,
    /// propagating any PR-close or branch-deletion errors to the caller.
    pub async fn close_proactive_pr_and_cleanup(
        &mut self,
        repo: &str,
        pr_number: u64,
        summary_comment: &str,
        owned_branches: &[String],
    ) -> Result<()> {
        if let Err(err) = self.post_pr_comment(repo, pr_number, summary_comment).await {
            warn!(repo, pr = pr_number, error = %err, "failed to post proactive summary comment");
        }
        self.close_pr(repo, pr_number).await?;
        for branch in owned_branches.iter().filter(|b| b.starts_with("review/")) {
            self.delete_git_ref(repo, branch).await?;
        }
        Ok(())
    }

    /// Recover an existing `cr-findings` issue number from GitHub (ignoring PRs), preferring an
    /// open `"CodeRabbit findings"` issue, then a closed `"CodeRabbit findings"` issue, then any
    /// issue carrying the `cr-findings` label.
    pub async fn find_findings_issue(&mut self, repo: &str) -> Result<Option<i64>> {
        let token = self.installation_token_for_repo(repo).await?;
        self.find_findings_issue_with_token(repo, &token).await
    }

    async fn find_findings_issue_with_token(
        &self,
        repo: &str,
        token: &str,
    ) -> Result<Option<i64>> {
        let url = format!(
            "{}/repos/{repo}/issues?labels=cr-findings&state=all&sort=created&direction=desc&per_page=100",
            self.config.github_api_base
        );
        let items = self.get_paginated_array(&url, token).await?;
        let mut best: Option<(u8, i64)> = None;
        for item in &items {
            if item.get("pull_request").is_some() {
                continue;
            }
            let Some(num) = item.get("number").and_then(Value::as_i64) else {
                continue;
            };
            let is_open = item.get("state").and_then(Value::as_str) == Some("open");
            let is_canonical_title =
                item.get("title").and_then(Value::as_str) == Some("CodeRabbit findings");
            let rank = match (is_canonical_title, is_open) {
                (true, true) => 4,
                (true, false) => 3,
                (false, true) => 2,
                (false, false) => 1,
            };
            if best.is_none_or(|(best_rank, _)| rank > best_rank) {
                best = Some((rank, num));
            }
        }
        Ok(best.map(|(_, num)| num))
    }

    /// Create, update, or close the rolling `CodeRabbit findings` (`cr-findings`) issue for a repo.
    /// When `existing_issue` is `None`, recovers any existing `cr-findings` issue from GitHub first
    /// so a failed DB save after issue creation cannot produce a duplicate.
    pub async fn sync_findings_issue(
        &mut self,
        repo: &str,
        existing_issue: Option<i64>,
        body: &str,
        has_open_findings: bool,
    ) -> Result<Option<i64>> {
        let token = self.installation_token_for_repo(repo).await?;
        let target_issue = match existing_issue {
            Some(num) => Some(num),
            None => self.find_findings_issue_with_token(repo, &token).await?,
        };
        if let Some(num) = target_issue {
            let url = format!("{}/repos/{repo}/issues/{num}", self.config.github_api_base);
            let state = if has_open_findings { "open" } else { "closed" };
            self.client
                .patch(&url)
                .header(AUTHORIZATION, format!("Bearer {token}"))
                .header(USER_AGENT, "coderabbit-steward/0.1")
                .header("Accept", "application/vnd.github+json")
                .json(&serde_json::json!({ "body": body, "state": state }))
                .send()
                .await?
                .error_for_status()?;
            return Ok(Some(num));
        }

        if !has_open_findings {
            return Ok(None);
        }

        let url = format!("{}/repos/{repo}/issues", self.config.github_api_base);
        let resp: Value = self
            .client
            .post(&url)
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .header(USER_AGENT, "coderabbit-steward/0.1")
            .header("Accept", "application/vnd.github+json")
            .json(&serde_json::json!({
                "title": "CodeRabbit findings",
                "body": body,
                "labels": ["cr-findings"],
            }))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(resp.get("number").and_then(Value::as_i64))
    }

    fn load_private_key_pem(&self) -> Result<String> {
        if let Some(pem) = &self.config.github_private_key_pem {
            return Ok(pem.clone());
        }
        if let Some(path) = &self.config.github_private_key_path {
            return std::fs::read_to_string(path)
                .with_context(|| format!("failed to read app private key from {}", path.display()));
        }
        anyhow::bail!("no GitHub App private key configured")
    }

    fn make_app_jwt(&self) -> Result<String> {
        let app_id = self
            .config
            .github_app_id
            .context("github_app_id not configured")?;
        let pem = self.load_private_key_pem()?;
        let now = Timestamp::now().as_second();
        let claims = AppClaims {
            iat: now - 60,
            exp: now + 540,
            iss: app_id.to_string(),
        };
        let key = EncodingKey::from_rsa_pem(pem.as_bytes())
            .context("invalid RSA private key PEM for GitHub App")?;
        jsonwebtoken::encode(&Header::new(Algorithm::RS256), &claims, &key)
            .context("failed to sign GitHub App JWT")
    }

    async fn read_token_for_repo(&mut self, repo: &str) -> Result<String> {
        if let Some(tok) = &self.config.github_token {
            return Ok(tok.clone());
        }
        self.installation_token_for_repo(repo).await
    }

    async fn installation_token_for_repo(&mut self, repo: &str) -> Result<String> {
        let owner = repo.split('/').next().unwrap_or(repo);
        if let Some(cached) = self.installation_tokens.get(owner)
            && cached.fetched_at.elapsed() < Duration::from_secs(45 * 60)
        {
            return Ok(cached.token.clone());
        }

        let jwt = self.make_app_jwt()?;
        let url = format!("{}/repos/{repo}/installation", self.config.github_api_base);
        let inst: RepoInstallation = self
            .client
            .get(&url)
            .header(AUTHORIZATION, format!("Bearer {jwt}"))
            .header(USER_AGENT, "coderabbit-steward/0.1")
            .header("Accept", "application/vnd.github+json")
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;

        let tok_url = format!(
            "{}/app/installations/{}/access_tokens",
            self.config.github_api_base, inst.id
        );
        let resp: InstallationTokenResp = self
            .client
            .post(&tok_url)
            .header(AUTHORIZATION, format!("Bearer {jwt}"))
            .header(USER_AGENT, "coderabbit-steward/0.1")
            .header("Accept", "application/vnd.github+json")
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;

        self.installation_tokens.insert(
            owner.to_string(),
            CachedToken {
                token: resp.token.clone(),
                fetched_at: Instant::now(),
            },
        );
        Ok(resp.token)
    }
}
