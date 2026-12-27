-- Persist per-repo findings-issue number and a pending sync generation counter so failed
-- findings-issue updates retry independently of review_runs completion without duplicating issues.
ALTER TABLE repos ADD COLUMN findings_issue_number INTEGER;
ALTER TABLE repos ADD COLUMN findings_issue_sync_pending INTEGER NOT NULL DEFAULT 0;

UPDATE repos
SET findings_issue_number = (
    SELECT f.issue_number
    FROM findings f
    WHERE f.repo = repos.owner || '/' || repos.name
      AND f.issue_number IS NOT NULL
    ORDER BY f.id DESC
    LIMIT 1
)
WHERE findings_issue_number IS NULL;
