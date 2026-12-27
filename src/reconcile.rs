use crate::actuator::github::{GitHubActuator, OpenedProactivePr};
use crate::db::{Db, ProactiveCleanupState, ReviewRunRow};
use crate::findings::render_findings_issue_body;
use crate::synthetic::ProactiveBatch;
use anyhow::{Context, Result};
use jiff::{SignedDuration, Timestamp};
use tracing::{info, warn};

/// Returns `true` when an HTTP dispatch error indicates a permanent failure (404/410/422) rather
/// than a transient error worth backing off and retrying.
pub fn is_permanent_dispatch_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause.downcast_ref::<reqwest::Error>().is_some_and(|e| {
            matches!(
                e.status(),
                Some(
                    reqwest::StatusCode::NOT_FOUND
                        | reqwest::StatusCode::GONE
                        | reqwest::StatusCode::UNPROCESSABLE_ENTITY
                )
            )
        })
    })
}

/// Synchronise a repository's rolling `CodeRabbit findings` (`cr-findings`) issue when a pending
/// sync is recorded. Leaves the pending flag set on any DB or GitHub failure so a subsequent
/// scheduler tick retries independently of review-run completion.
///
/// Returns `Ok(true)` if a pending sync was performed and cleared, or `Ok(false)` if nothing was
/// pending.
pub async fn sync_repo_findings_issue(
    db: &Db,
    actuator: &mut GitHubActuator,
    repo: &str,
) -> Result<bool> {
    let pending_gen = db.get_findings_issue_sync_pending(repo).await?;
    if pending_gen <= 0 {
        return Ok(false);
    }

    let all_findings = db.list_findings(Some(repo), None).await?;
    let existing_issue = db.get_findings_issue_number(repo).await?;
    let open_findings: Vec<_> = all_findings
        .into_iter()
        .filter(|f| matches!(f.status.as_str(), "new" | "real" | "needs-martin"))
        .collect();
    let issue_body = render_findings_issue_body(repo, &open_findings);
    let synced_issue = actuator
        .sync_findings_issue(repo, existing_issue, &issue_body, !open_findings.is_empty())
        .await?;
    db.complete_findings_issue_sync(repo, pending_gen, synced_issue)
        .await?;
    Ok(true)
}

/// Persist a proactive run's cleanup state and attempt one cleanup pass right away.
/// Returns `Ok(true)` once all cleanup steps are confirmed complete and the run is finished,
/// or `Ok(false)` if one or more steps failed and remain queued for retry on a later tick.
pub async fn begin_and_run_proactive_cleanup(
    db: &Db,
    actuator: &mut GitHubActuator,
    run: &ReviewRunRow,
    target_outcome: &str,
    pr_already_closed: bool,
    cleanup_comment: Option<String>,
    now: Timestamp,
) -> Result<bool> {
    let pr_closed = pr_already_closed || run.pr_number <= 0;
    let cleanup = ProactiveCleanupState {
        target_outcome: target_outcome.to_string(),
        pr_closed,
        comment_posted: pr_closed || cleanup_comment.is_none(),
        cleanup_comment,
        remaining_branches: run.owned_branches(),
    };
    db.begin_proactive_cleanup(run.id, None, &cleanup).await?;
    let mut updated = run.clone();
    updated.state = "cleanup".to_string();
    updated.cleanup_json = Some(serde_json::to_string(&cleanup)?);
    run_proactive_cleanup(db, actuator, &updated, now).await
}

/// Execute only the unfinished cleanup steps (optional comment, PR close, and deleting each owned
/// `review/**` branch) for a proactive run in `cleanup` state. Progress is persisted after each
/// confirmed step so retries never repeat steps that already succeeded.
///
/// Returns `Ok(true)` when all cleanup steps are confirmed and the run is marked finished.
pub async fn run_proactive_cleanup(
    db: &Db,
    actuator: &mut GitHubActuator,
    run: &ReviewRunRow,
    now: Timestamp,
) -> Result<bool> {
    let mut cleanup = run.cleanup_state().unwrap_or_else(|| {
        let pr_closed = run.pr_number <= 0;
        ProactiveCleanupState {
            target_outcome: "closed".to_string(),
            pr_closed,
            comment_posted: pr_closed,
            cleanup_comment: None,
            remaining_branches: run.owned_branches(),
        }
    });
    let pr_u64 = u64::try_from(run.pr_number).unwrap_or(0);

    if !cleanup.pr_closed {
        if pr_u64 == 0 {
            cleanup.pr_closed = true;
            cleanup.comment_posted = true;
            db.update_proactive_cleanup(run.id, &cleanup).await?;
        } else {
            if !cleanup.comment_posted {
                if let Some(comment) = cleanup.cleanup_comment.as_deref() {
                    match actuator.post_pr_comment(&run.repo, pr_u64, comment).await {
                        Ok(()) => {
                            cleanup.comment_posted = true;
                            db.update_proactive_cleanup(run.id, &cleanup).await?;
                        }
                        Err(err) => {
                            warn!(
                                repo = %run.repo,
                                pr = pr_u64,
                                error = %err,
                                "failed to post proactive cleanup comment"
                            );
                        }
                    }
                } else {
                    cleanup.comment_posted = true;
                }
            }

            match actuator.close_pr(&run.repo, pr_u64).await {
                Ok(()) => {
                    cleanup.pr_closed = true;
                    cleanup.comment_posted = true;
                    db.update_proactive_cleanup(run.id, &cleanup).await?;
                }
                Err(err) => {
                    warn!(
                        repo = %run.repo,
                        pr = pr_u64,
                        error = %err,
                        "failed to close proactive PR; keeping run in cleanup for retry"
                    );
                    return Ok(false);
                }
            }
        }
    }

    cleanup
        .remaining_branches
        .retain(|b| b.starts_with("review/"));
    let pending_branches = cleanup.remaining_branches.clone();
    for branch in pending_branches {
        match actuator.delete_git_ref(&run.repo, &branch).await {
            Ok(()) => {
                cleanup.remaining_branches.retain(|b| b != &branch);
                db.update_proactive_cleanup(run.id, &cleanup).await?;
            }
            Err(err) => {
                warn!(
                    repo = %run.repo,
                    branch = %branch,
                    error = %err,
                    "failed to delete proactive review branch; will retry on next tick"
                );
            }
        }
    }

    if cleanup.pr_closed && cleanup.remaining_branches.is_empty() {
        if cleanup.target_outcome == "open_failed" {
            let retry_at = (now + SignedDuration::from_mins(10)).to_string();
            db.finish_failed_opening_run(
                run.id,
                "open_failed",
                run.queue_id,
                "waiting",
                Some(&retry_at),
            )
            .await?;
        } else {
            db.finish_review_run(run.id, &cleanup.target_outcome).await?;
        }
        return Ok(true);
    }

    Ok(false)
}

/// Reconcile a persisted `opening` proactive run intent against GitHub before scheduling any
/// replacement synthetic PR:
/// - If an open remote PR matching `head_branch` exists, ensure its labels and promote the run to
///   `open` (consuming its originating queue item).
/// - If the remote PR is already closed or never existed, transition to retryable cleanup to delete
///   any orphan `review/**` branches and release the originating queue item.
///
/// Returns `Ok(true)` if the intent finished (cleaned up), or `Ok(false)` if it was resumed into
/// `open` or still has cleanup pending.
pub async fn reconcile_opening_proactive_run(
    db: &Db,
    actuator: &mut GitHubActuator,
    run: &ReviewRunRow,
    now: Timestamp,
) -> Result<bool> {
    let Some(head_branch) = run.head_branch.as_deref().filter(|b| !b.is_empty()) else {
        let retry_at = (now + SignedDuration::from_mins(10)).to_string();
        db.finish_failed_opening_run(
            run.id,
            "open_failed",
            run.queue_id,
            "waiting",
            Some(&retry_at),
        )
        .await?;
        return Ok(true);
    };

    match actuator
        .find_pr_by_head_branch(&run.repo, head_branch)
        .await?
    {
        Some(pr) if !pr.is_closed => {
            let mut missing_labels: Vec<&str> = Vec::new();
            if !pr.labels.iter().any(|l| l == "cr-review") {
                missing_labels.push("cr-review");
            }
            if !pr.labels.iter().any(|l| l == "cr-proactive") {
                missing_labels.push("cr-proactive");
            }
            if !missing_labels.is_empty() {
                actuator
                    .ensure_proactive_pr_labels(&run.repo, pr.pr_number, &missing_labels)
                    .await?;
            }
            db.activate_proactive_run_and_consume_queue(
                run.id,
                i64::try_from(pr.pr_number).unwrap_or(0),
                &pr.head_sha,
                run.queue_id,
            )
            .await?;
            info!(
                repo = %run.repo,
                pr = pr.pr_number,
                run_id = run.id,
                "resumed in-flight proactive synthetic PR from persisted opening intent"
            );
            Ok(false)
        }
        Some(pr) => {
            let cleanup = ProactiveCleanupState {
                target_outcome: "open_failed".to_string(),
                pr_closed: true,
                comment_posted: true,
                cleanup_comment: None,
                remaining_branches: run.owned_branches(),
            };
            let pr_i64 = i64::try_from(pr.pr_number).unwrap_or(0);
            db.begin_proactive_cleanup(run.id, Some(pr_i64), &cleanup)
                .await?;
            let mut updated = run.clone();
            updated.pr_number = pr_i64;
            updated.state = "cleanup".to_string();
            updated.cleanup_json = Some(serde_json::to_string(&cleanup)?);
            run_proactive_cleanup(db, actuator, &updated, now).await
        }
        None => {
            let cleanup = ProactiveCleanupState {
                target_outcome: "open_failed".to_string(),
                pr_closed: true,
                comment_posted: true,
                cleanup_comment: None,
                remaining_branches: run.owned_branches(),
            };
            db.begin_proactive_cleanup(run.id, None, &cleanup).await?;
            let mut updated = run.clone();
            updated.state = "cleanup".to_string();
            updated.cleanup_json = Some(serde_json::to_string(&cleanup)?);
            run_proactive_cleanup(db, actuator, &updated, now).await
        }
    }
}

/// Persist an opening intent in SQLite, open the synthetic PR on GitHub with the persisted branch
/// identity, and promote the intent to `open` (consuming `queue_id`).
///
/// If GitHub fails before touching refs/PR, the intent is finished immediately and `queue_id` is
/// backed off or failed. If GitHub fails during or after ref/PR creation, or if activating the
/// persisted row fails, the `opening` intent remains in SQLite for recovery on the next tick.
pub async fn dispatch_proactive_pr(
    db: &Db,
    actuator: &mut GitHubActuator,
    repo: &str,
    default_branch: &str,
    batch: &ProactiveBatch,
    queue_id: Option<i64>,
    now: Timestamp,
) -> Result<OpenedProactivePr> {
    let intent = db
        .begin_proactive_run_intent(repo, &batch.area, queue_id)
        .await?;
    let base_branch = intent
        .base_branch
        .as_deref()
        .context("opening intent missing base_branch")?
        .to_string();
    let head_branch = intent
        .head_branch
        .as_deref()
        .context("opening intent missing head_branch")?
        .to_string();

    match actuator
        .open_proactive_pr_with_branches(repo, default_branch, batch, &base_branch, &head_branch)
        .await
    {
        Ok(opened) => {
            db.activate_proactive_run_and_consume_queue(
                intent.id,
                i64::try_from(opened.pr_number).unwrap_or(0),
                &opened.head_sha,
                queue_id,
            )
            .await?;
            Ok(opened)
        }
        Err(open_err) => {
            if !open_err.remote_touched {
                if is_permanent_dispatch_error(&open_err.error) {
                    db.finish_failed_opening_run(intent.id, "open_failed", queue_id, "failed", None)
                        .await?;
                } else {
                    let retry_at = (now + SignedDuration::from_mins(10)).to_string();
                    db.finish_failed_opening_run(
                        intent.id,
                        "open_failed",
                        queue_id,
                        "waiting",
                        Some(&retry_at),
                    )
                    .await?;
                }
            }
            Err(open_err.error)
        }
    }
}
