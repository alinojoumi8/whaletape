-- Whale confluence alerts, kept so a restart does not lose them.
-- `record` is the alert as the API shows it (news tag, factors, AI text).

CREATE TABLE IF NOT EXISTS whale_alert (
    id TEXT PRIMARY KEY,
    at BIGINT NOT NULL,
    coin TEXT NOT NULL,
    record JSONB NOT NULL
);

CREATE INDEX IF NOT EXISTS whale_alert_at_idx ON whale_alert (at DESC);
