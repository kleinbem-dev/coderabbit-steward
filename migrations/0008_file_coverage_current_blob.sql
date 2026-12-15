-- Track the latest observed default-branch blob SHA separately from reviewed_blob so
-- out-of-band proactive reviews do not wipe out newer unreviewed changes.
ALTER TABLE file_coverage ADD COLUMN current_blob TEXT;
