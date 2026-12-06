-- AI paper trader: every check the two decision models made, what they picked,
-- and what the price did after. Trades it opens go to whale_paper_trade with source 'ai'.

CREATE TABLE IF NOT EXISTS ai_trade_decision (
    id BIGSERIAL PRIMARY KEY,
    at BIGINT NOT NULL,
    coin TEXT NOT NULL,
    trigger TEXT NOT NULL,
    price_t0 DOUBLE PRECISION NOT NULL,
    jev_ok BOOLEAN NOT NULL DEFAULT FALSE,
    jev_model TEXT,
    jev_choice TEXT,
    jev_long_p DOUBLE PRECISION,
    jev_short_p DOUBLE PRECISION,
    jev_skip_p DOUBLE PRECISION,
    oai_ok BOOLEAN NOT NULL DEFAULT FALSE,
    oai_model TEXT,
    oai_choice TEXT,
    oai_long_p DOUBLE PRECISION,
    oai_short_p DOUBLE PRECISION,
    oai_skip_p DOUBLE PRECISION,
    agreed BOOLEAN NOT NULL DEFAULT FALSE,
    action TEXT NOT NULL,
    action_p DOUBLE PRECISION,
    why TEXT NOT NULL DEFAULT '',
    paper_trade_id BIGINT,
    sheet TEXT NOT NULL,
    ret_1h_pct DOUBLE PRECISION,
    graded_1h_at BIGINT,
    ret_4h_pct DOUBLE PRECISION,
    graded_4h_at BIGINT
);

CREATE INDEX IF NOT EXISTS ai_trade_decision_at_idx ON ai_trade_decision (at DESC);
CREATE INDEX IF NOT EXISTS ai_trade_decision_coin_at_idx ON ai_trade_decision (coin, at DESC);
CREATE INDEX IF NOT EXISTS ai_trade_decision_ungraded_idx ON ai_trade_decision (at)
    WHERE graded_1h_at IS NULL OR graded_4h_at IS NULL;
