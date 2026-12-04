-- The most on screen at once in each five minutes, for the status page's
-- graph: a count only, never who. Kept for a week.
CREATE TABLE presence_sample (
  at     BIGINT PRIMARY KEY,
  online INTEGER NOT NULL
);
