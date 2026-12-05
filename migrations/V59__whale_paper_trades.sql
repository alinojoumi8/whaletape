-- Phase 5.3: Shadow Paper-Trade R-Multiple Tracker for System-1 consensus signals.

CREATE TABLE IF NOT EXISTS whale_paper_trade (
    id BIGSERIAL PRIMARY KEY,
    opened_at BIGINT NOT NULL,
    coin TEXT NOT NULL,
    side TEXT NOT NULL,
    source TEXT NOT NULL,
    entry_price DOUBLE PRECISION NOT NULL,
    stop_price DOUBLE PRECISION NOT NULL,
    target_2r DOUBLE PRECISION NOT NULL,
    target_3r DOUBLE PRECISION NOT NULL,
    risk_pct DOUBLE PRECISION NOT NULL,
    stop_reason TEXT NOT NULL,
    archetype TEXT,
    alert_p DOUBLE PRECISION,
    models_agreed BOOLEAN,
    status TEXT NOT NULL DEFAULT 'open',
    high_price DOUBLE PRECISION NOT NULL,
    low_price DOUBLE PRECISION NOT NULL,
    exit_price DOUBLE PRECISION,
    exit_at BIGINT,
    realized_r DOUBLE PRECISION,
    pnl_pct DOUBLE PRECISION
);

CREATE INDEX IF NOT EXISTS whale_paper_trade_status_idx ON whale_paper_trade (status, opened_at DESC);
CREATE INDEX IF NOT EXISTS whale_paper_trade_coin_idx ON whale_paper_trade (coin, opened_at DESC);
