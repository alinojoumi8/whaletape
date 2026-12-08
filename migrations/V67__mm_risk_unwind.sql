-- Step 2: Market-making risk state persistence & fill execution kind
-- (maker vs reduce-only passive / TWAP / emergency IOC unwind).
-- Backwards-compatible: historical mm_fill rows default to kind = 'maker'.

ALTER TABLE mm_fill
    ADD COLUMN IF NOT EXISTS kind TEXT NOT NULL DEFAULT 'maker';

CREATE TABLE IF NOT EXISTS mm_risk_state (
    strategy TEXT PRIMARY KEY,
    hwm_equity DOUBLE PRECISION NOT NULL,
    hwm_killed_at BIGINT,
    updated_at BIGINT NOT NULL
);
