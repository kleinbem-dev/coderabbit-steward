-- Track proactive synthetic PR opening intents and step-by-step cleanup state so
-- in-flight openings can be recovered without duplicates and PR close / branch deletion
-- retry individually without repeating succeeded steps.
ALTER TABLE review_runs ADD COLUMN state TEXT NOT NULL DEFAULT 'open';
ALTER TABLE review_runs ADD COLUMN base_branch TEXT;
ALTER TABLE review_runs ADD COLUMN head_branch TEXT;
ALTER TABLE review_runs ADD COLUMN queue_id INTEGER;
ALTER TABLE review_runs ADD COLUMN cleanup_json TEXT;
