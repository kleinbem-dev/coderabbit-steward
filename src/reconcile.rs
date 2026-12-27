use crate::actuator::github::GitHubActuator;
use crate::db::Db;
use crate::findings::render_findings_issue_body;
use anyhow::Result;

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
