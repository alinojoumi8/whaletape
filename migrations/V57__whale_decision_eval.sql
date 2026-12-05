-- System-1 Decision API shadow calibration ledger (Jev vs OpenAI Decisions API vs Consensus).

CREATE TABLE IF NOT EXISTS whale_decision_eval (
    id BIGSERIAL PRIMARY KEY,
    at BIGINT NOT NULL,
    coin TEXT NOT NULL,
    source TEXT NOT NULL,
    price_t0 DOUBLE PRECISION NOT NULL,
    det_bias TEXT NOT NULL,
    det_score INT NOT NULL,
    det_anomalies INT NOT NULL,
    -- Jev (TypeSafe AI)
    jev_ok BOOLEAN NOT NULL DEFAULT FALSE,
    jev_model TEXT,
    jev_ms INT,
    jev_alert_p DOUBLE PRECISION,
    jev_archetype TEXT,
    jev_archetype_p DOUBLE PRECISION,
    jev_bias TEXT,
    jev_bull_p DOUBLE PRECISION,
    jev_bear_p DOUBLE PRECISION,
    jev_wait_p DOUBLE PRECISION,
    jev_conviction DOUBLE PRECISION,
    jev_trap_p DOUBLE PRECISION,
    -- OpenAI Decisions API (gpt-6-luna)
    oai_ok BOOLEAN NOT NULL DEFAULT FALSE,
    oai_model TEXT,
    oai_ms INT,
    oai_alert_p DOUBLE PRECISION,
    oai_archetype TEXT,
    oai_archetype_p DOUBLE PRECISION,
    oai_bias TEXT,
    oai_bull_p DOUBLE PRECISION,
    oai_bear_p DOUBLE PRECISION,
    oai_wait_p DOUBLE PRECISION,
    oai_conviction DOUBLE PRECISION,
    oai_trap_p DOUBLE PRECISION,
    -- Ensemble / Gate outcome
    consensus_alert_p DOUBLE PRECISION,
    consensus_archetype TEXT,
    consensus_bias TEXT,
    consensus_bull_p DOUBLE PRECISION,
    consensus_bear_p DOUBLE PRECISION,
    consensus_wait_p DOUBLE PRECISION,
    consensus_conviction DOUBLE PRECISION,
    consensus_trap_p DOUBLE PRECISION,
    models_agreed BOOLEAN,
    gate_mode TEXT NOT NULL,
    gate_passed BOOLEAN NOT NULL DEFAULT TRUE,
    -- Realized outcomes backfilled by background grader
    price_15m DOUBLE PRECISION,
    ret_15m_pct DOUBLE PRECISION,
    graded_15m_at BIGINT,
    price_1h DOUBLE PRECISION,
    ret_1h_pct DOUBLE PRECISION,
    graded_1h_at BIGINT,
    price_4h DOUBLE PRECISION,
    ret_4h_pct DOUBLE PRECISION,
    graded_4h_at BIGINT
);

CREATE INDEX IF NOT EXISTS whale_decision_eval_at_idx ON whale_decision_eval (at DESC);
CREATE INDEX IF NOT EXISTS whale_decision_eval_coin_at_idx ON whale_decision_eval (coin, at DESC);
CREATE INDEX IF NOT EXISTS whale_decision_eval_ungraded_idx ON whale_decision_eval (at)
    WHERE graded_15m_at IS NULL OR graded_1h_at IS NULL OR graded_4h_at IS NULL;
