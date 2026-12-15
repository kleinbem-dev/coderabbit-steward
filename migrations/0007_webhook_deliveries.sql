-- Track GitHub webhook delivery IDs so completed redeliveries cannot reopen finished queue items
-- while failed deliveries that only saved an observation can still be retried.
CREATE TABLE IF NOT EXISTS webhook_deliveries (
    delivery_id TEXT PRIMARY KEY,
    event TEXT NOT NULL,
    repo TEXT NOT NULL,
    status TEXT NOT NULL, -- 'started' | 'completed'
    created_at TEXT NOT NULL,
    completed_at TEXT
);
