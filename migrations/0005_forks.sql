-- Forks are tracked too, flagged and with their upstream repo. Discovery turns
-- proactive reviews and pr-shepherd off the first time it marks a repo a fork.
ALTER TABLE repos ADD COLUMN is_fork INTEGER NOT NULL DEFAULT 0;
ALTER TABLE repos ADD COLUMN fork_parent TEXT;
