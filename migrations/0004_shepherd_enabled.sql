-- Per-repo toggle for pr-shepherd (nixos-nvme): re-running infra-failed PR
-- jobs and answering open review threads. On by default like proactive reviews.
ALTER TABLE repos ADD COLUMN shepherd_enabled INTEGER NOT NULL DEFAULT 1;
