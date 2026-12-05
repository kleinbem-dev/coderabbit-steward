-- Persist dated refill window samples so the 7-day rolling maximum survives save/load.
ALTER TABLE budget_state ADD COLUMN refill_samples_json TEXT NOT NULL DEFAULT '[]';
