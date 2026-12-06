-- Each model also answers "if you had to pick, up or down?" (no skip), so it gives
-- real odds for each side even when it skips the trade. Stored as P(long), 0..1.

ALTER TABLE ai_trade_decision ADD COLUMN IF NOT EXISTS jev_lean_p DOUBLE PRECISION;
ALTER TABLE ai_trade_decision ADD COLUMN IF NOT EXISTS oai_lean_p DOUBLE PRECISION;
