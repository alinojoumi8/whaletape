-- Step 1: Honest Net-of-Cost R, partial-TP state, story dedup, and cross-track risk sizing.
-- Strictly additive and idempotent; never drops or truncates historical rows.

ALTER TABLE whale_paper_trade ADD COLUMN IF NOT EXISTS gross_r DOUBLE PRECISION;
ALTER TABLE whale_paper_trade ADD COLUMN IF NOT EXISTS net_r DOUBLE PRECISION;
ALTER TABLE whale_paper_trade ADD COLUMN IF NOT EXISTS fee_r DOUBLE PRECISION;
ALTER TABLE whale_paper_trade ADD COLUMN IF NOT EXISTS slippage_r DOUBLE PRECISION;
ALTER TABLE whale_paper_trade ADD COLUMN IF NOT EXISTS funding_r DOUBLE PRECISION;
ALTER TABLE whale_paper_trade ADD COLUMN IF NOT EXISTS risk_mult DOUBLE PRECISION NOT NULL DEFAULT 1.0;
ALTER TABLE whale_paper_trade ADD COLUMN IF NOT EXISTS risk_note TEXT;
ALTER TABLE whale_paper_trade ADD COLUMN IF NOT EXISTS partial_tp_hit BOOLEAN NOT NULL DEFAULT FALSE;
ALTER TABLE whale_paper_trade ADD COLUMN IF NOT EXISTS partial_tp_price DOUBLE PRECISION;
ALTER TABLE whale_paper_trade ADD COLUMN IF NOT EXISTS partial_tp_at BIGINT;
ALTER TABLE whale_paper_trade ADD COLUMN IF NOT EXISTS partial_tp_frac DOUBLE PRECISION NOT NULL DEFAULT 0.0;
ALTER TABLE whale_paper_trade ADD COLUMN IF NOT EXISTS partial_tp_r DOUBLE PRECISION;
ALTER TABLE whale_paper_trade ADD COLUMN IF NOT EXISTS story_id BIGINT;

CREATE INDEX IF NOT EXISTS whale_paper_trade_source_exit_idx
    ON whale_paper_trade (source, exit_at DESC);
CREATE INDEX IF NOT EXISTS whale_paper_trade_story_idx
    ON whale_paper_trade (story_id)
    WHERE story_id IS NOT NULL;

-- Mark historical `news_only` rows as shadow-only so they never enter live risk budgets.
UPDATE whale_paper_trade
SET risk_mult = 0.0,
    risk_note = COALESCE(risk_note, 'shadow_do_not_deploy')
WHERE source = 'news_only'
  AND (risk_mult <> 0.0 OR risk_note IS NULL);

-- Idempotently backfill honest Binance VIP-0 net-of-cost R on closed historical trades.
-- Guarded by `gross_r IS NULL` so re-execution never double-deducts costs.
WITH costs AS (
    SELECT
        id,
        realized_r AS orig_gross_r,
        CASE
            WHEN risk_pct > 0 THEN
                (0.05 + CASE WHEN status IN ('tp2', 'tp3') THEN 0.02 ELSE 0.05 END) / risk_pct
            ELSE 0.0
        END AS calc_fee_r,
        CASE
            WHEN risk_pct > 0 THEN
                ((CASE WHEN source = 'news_only' THEN 0.05 ELSE 0.02 END)
                 + (CASE WHEN status IN ('tp2', 'tp3') THEN 0.0 ELSE 0.02 END)) / risk_pct
            ELSE 0.0
        END AS calc_slip_r,
        CASE
            WHEN risk_pct > 0 THEN
                (0.01 * GREATEST(0, (COALESCE(exit_at, opened_at) / 28800000) - (opened_at / 28800000))) / risk_pct
            ELSE 0.0
        END AS calc_fund_r
    FROM whale_paper_trade
    WHERE status <> 'open'
      AND gross_r IS NULL
      AND realized_r IS NOT NULL
)
UPDATE whale_paper_trade t
SET gross_r    = c.orig_gross_r,
    fee_r      = c.calc_fee_r,
    slippage_r = c.calc_slip_r,
    funding_r  = c.calc_fund_r,
    net_r      = c.orig_gross_r - (c.calc_fee_r + c.calc_slip_r + c.calc_fund_r),
    realized_r = c.orig_gross_r - (c.calc_fee_r + c.calc_slip_r + c.calc_fund_r)
FROM costs c
WHERE t.id = c.id;
