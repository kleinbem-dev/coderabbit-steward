-- Track explicit retry-deadline and clearance freshness separately from check-run throttle
-- watermarks so a rate-limited check run never suppresses its accompanying comment deadline.
ALTER TABLE budget_state ADD COLUMN deadline_observed_at TEXT;
