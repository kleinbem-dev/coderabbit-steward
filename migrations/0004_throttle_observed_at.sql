-- Track the observation timestamp of the latest throttle decision so out-of-order probes cannot clear newer rate limits.
ALTER TABLE budget_state ADD COLUMN throttle_observed_at TEXT;
