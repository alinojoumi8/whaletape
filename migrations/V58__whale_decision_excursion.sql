-- Add +24h horizon and rolling 24h MFE/MAE price excursion tracking to whale_decision_eval.

ALTER TABLE whale_decision_eval
    ADD COLUMN IF NOT EXISTS price_24h DOUBLE PRECISION,
    ADD COLUMN IF NOT EXISTS ret_24h_pct DOUBLE PRECISION,
    ADD COLUMN IF NOT EXISTS graded_24h_at BIGINT,
    ADD COLUMN IF NOT EXISTS max_price_24h DOUBLE PRECISION,
    ADD COLUMN IF NOT EXISTS min_price_24h DOUBLE PRECISION;

CREATE INDEX IF NOT EXISTS whale_decision_eval_ungraded_24h_idx ON whale_decision_eval (at)
    WHERE graded_24h_at IS NULL;
