-- One-second bars of the markets the footprint recorder follows, built from
-- the same prints. One row a minute a market, its seconds packed into one blob
-- (bins/server/src/seconds.rs); the minute still filling is rewritten at each
-- flush. A week is kept.
CREATE TABLE second_bars (
    market TEXT NOT NULL,
    minute BIGINT NOT NULL,
    bars   BYTEA NOT NULL,
    PRIMARY KEY (market, minute)
);
CREATE INDEX second_bars_time_idx ON second_bars (minute);
