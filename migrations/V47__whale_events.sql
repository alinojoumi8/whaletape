-- Server-persisted cross-venue whale events (48h rolling retention) and per-owner Telegram watch settings.

CREATE TABLE IF NOT EXISTS whale_event (
    id           BIGSERIAL PRIMARY KEY,
    event_key    TEXT NOT NULL UNIQUE,
    coin         TEXT NOT NULL,
    market       TEXT NOT NULL,
    venue        TEXT NOT NULL,
    market_kind  TEXT NOT NULL,
    kind         TEXT NOT NULL,
    side         TEXT NOT NULL,
    at           BIGINT NOT NULL,
    price        DOUBLE PRECISION NOT NULL,
    end_price    DOUBLE PRECISION,
    qty          DOUBLE PRECISION NOT NULL,
    usd          DOUBLE PRECISION NOT NULL,
    prints       INTEGER NOT NULL DEFAULT 1,
    label        TEXT,
    meta         JSONB
);

CREATE INDEX IF NOT EXISTS whale_event_at_idx ON whale_event (at DESC, id DESC);
CREATE INDEX IF NOT EXISTS whale_event_coin_at_idx ON whale_event (coin, at DESC, id DESC);
CREATE INDEX IF NOT EXISTS whale_event_market_at_idx ON whale_event (market, at DESC, id DESC);

CREATE TABLE IF NOT EXISTS whale_watch (
    owner          TEXT NOT NULL,
    coin           TEXT NOT NULL,
    threshold_usd  DOUBLE PRECISION NOT NULL,
    notify         BOOLEAN NOT NULL DEFAULT TRUE,
    updated_at     BIGINT NOT NULL,
    PRIMARY KEY (owner, coin)
);
