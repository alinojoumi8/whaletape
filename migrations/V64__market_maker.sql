-- Paper market-making fills. A bot's position and cash are the sum of its fills.
-- mo_* are markouts in basis points: how far the middle price moved for (+) or
-- against (-) the fill 1 s, 10 s and 60 s later.

CREATE TABLE IF NOT EXISTS mm_fill (
    id TEXT PRIMARY KEY,
    at BIGINT NOT NULL,
    strategy TEXT NOT NULL,
    symbol TEXT NOT NULL,
    side TEXT NOT NULL,
    price DOUBLE PRECISION NOT NULL,
    qty DOUBLE PRECISION NOT NULL,
    fee DOUBLE PRECISION NOT NULL,
    mid DOUBLE PRECISION NOT NULL,
    edge DOUBLE PRECISION NOT NULL,
    pos_after DOUBLE PRECISION NOT NULL,
    mo_1s DOUBLE PRECISION,
    mo_10s DOUBLE PRECISION,
    mo_60s DOUBLE PRECISION
);

CREATE INDEX IF NOT EXISTS mm_fill_at_idx ON mm_fill (at DESC);
CREATE INDEX IF NOT EXISTS mm_fill_bot_idx ON mm_fill (strategy, symbol, at DESC);
