-- News Radar: fetched articles, the stories they cluster into, and the graded
-- ledger of stories that crossed the impact threshold. All times are epoch ms.

CREATE TABLE IF NOT EXISTS news_story (
    id BIGSERIAL PRIMARY KEY,
    first_seen_at BIGINT NOT NULL,
    last_seen_at BIGINT NOT NULL,
    first_published_at BIGINT,
    headline TEXT NOT NULL,
    norm_title TEXT NOT NULL,
    url TEXT,
    snippet TEXT,
    item_count INT NOT NULL DEFAULT 1,
    source_count INT NOT NULL DEFAULT 1,
    sources TEXT[] NOT NULL DEFAULT '{}',
    fast_lane BOOLEAN NOT NULL DEFAULT FALSE,
    wm_credibility INT,
    category TEXT,
    coins TEXT[] NOT NULL DEFAULT '{}',
    direction TEXT,
    bull_p DOUBLE PRECISION,
    bear_p DOUBLE PRECISION,
    neutral_p DOUBLE PRECISION,
    relevance_p DOUBLE PRECISION,
    magnitude DOUBLE PRECISION,
    novelty TEXT,
    models_agreed BOOLEAN,
    model TEXT,
    classified_at BIGINT,
    classified_sources INT,
    state TEXT NOT NULL DEFAULT 'seen'
);

CREATE INDEX IF NOT EXISTS news_story_last_seen_idx ON news_story (last_seen_at DESC);
CREATE INDEX IF NOT EXISTS news_story_coins_idx ON news_story USING GIN (coins);

CREATE TABLE IF NOT EXISTS news_item (
    id BIGSERIAL PRIMARY KEY,
    story_id BIGINT REFERENCES news_story (id) ON DELETE SET NULL,
    fetched_at BIGINT NOT NULL,
    published_at BIGINT,
    lane TEXT NOT NULL,
    source TEXT NOT NULL,
    title TEXT NOT NULL,
    title_hash TEXT NOT NULL,
    url TEXT,
    snippet TEXT,
    wm_credibility INT,
    wm_corroboration INT,
    wm_phase TEXT,
    wm_threat_level TEXT,
    UNIQUE (source, title_hash)
);

CREATE INDEX IF NOT EXISTS news_item_story_idx ON news_item (story_id);
CREATE INDEX IF NOT EXISTS news_item_fetched_idx ON news_item (fetched_at DESC);

CREATE TABLE IF NOT EXISTS news_event_eval (
    id BIGSERIAL PRIMARY KEY,
    story_id BIGINT NOT NULL REFERENCES news_story (id) ON DELETE CASCADE,
    coin TEXT NOT NULL,
    at BIGINT NOT NULL,
    price_t0 DOUBLE PRECISION NOT NULL,
    direction TEXT NOT NULL,
    magnitude DOUBLE PRECISION,
    relevance_p DOUBLE PRECISION,
    category TEXT,
    fast_lane BOOLEAN NOT NULL DEFAULT FALSE,
    mode TEXT NOT NULL DEFAULT 'shadow',
    state TEXT NOT NULL DEFAULT 'watch',
    tape_confirmed BOOLEAN NOT NULL DEFAULT FALSE,
    confirmed_at BIGINT,
    price_confirm DOUBLE PRECISION,
    tape_json JSONB,
    latency_ms BIGINT,
    alerted BOOLEAN NOT NULL DEFAULT FALSE,
    price_5m DOUBLE PRECISION,
    ret_5m_pct DOUBLE PRECISION,
    graded_5m_at BIGINT,
    price_15m DOUBLE PRECISION,
    ret_15m_pct DOUBLE PRECISION,
    graded_15m_at BIGINT,
    price_1h DOUBLE PRECISION,
    ret_1h_pct DOUBLE PRECISION,
    graded_1h_at BIGINT,
    price_4h DOUBLE PRECISION,
    ret_4h_pct DOUBLE PRECISION,
    graded_4h_at BIGINT,
    price_24h DOUBLE PRECISION,
    ret_24h_pct DOUBLE PRECISION,
    graded_24h_at BIGINT,
    max_price_24h DOUBLE PRECISION,
    min_price_24h DOUBLE PRECISION,
    UNIQUE (story_id, coin)
);

CREATE INDEX IF NOT EXISTS news_event_eval_at_idx ON news_event_eval (at DESC);
CREATE INDEX IF NOT EXISTS news_event_eval_state_idx ON news_event_eval (state, at DESC);
