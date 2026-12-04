-- A rule alert on a watchlist: one rule weighed on each of its markets, fired
-- and stopped market by market. `market` keeps the first of them. A market's
-- firings are kept per bar, so two watchers telling the same bar make one, and
-- a market that fired an alert running once is done with it.
ALTER TABLE alert ADD COLUMN markets TEXT[];

CREATE TABLE alert_fired (
    alert_id BIGINT NOT NULL REFERENCES alert (id) ON DELETE CASCADE,
    market   TEXT NOT NULL,
    bar      BIGINT NOT NULL,
    PRIMARY KEY (alert_id, market, bar)
);
