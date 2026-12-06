-- News Radar shock-detection upgrades (Pillar 4 + eval/paper ablation + AI trader edge predicate).
-- Idempotent column additions; rebuild tradoor-recorder alongside tradoor-server after applying.

ALTER TABLE news_story ADD COLUMN IF NOT EXISTS bypass_prefilter BOOLEAN NOT NULL DEFAULT FALSE;
ALTER TABLE news_story ADD COLUMN IF NOT EXISTS reclass_count INT NOT NULL DEFAULT 0;
ALTER TABLE news_story ADD COLUMN IF NOT EXISTS meta_json JSONB;

ALTER TABLE news_event_eval ADD COLUMN IF NOT EXISTS primary_coin BOOLEAN NOT NULL DEFAULT TRUE;

ALTER TABLE whale_paper_trade ADD COLUMN IF NOT EXISTS expires_at BIGINT;

ALTER TABLE ai_trade_decision ADD COLUMN IF NOT EXISTS jev_edge_p DOUBLE PRECISION;
ALTER TABLE ai_trade_decision ADD COLUMN IF NOT EXISTS oai_edge_p DOUBLE PRECISION;
