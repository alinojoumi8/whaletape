-- Alerts on a rule over the built-in indicators (crates/core/src/rules.rs), kept
-- beside price alerts: condition 'rule', price 0, the rule as it is keyed, the
-- timeframe it is weighed on at each bar's close, whether it keeps running
-- after it fires (once per bar close) and the bar it last fired on, so two
-- watchers telling the same bar make one trigger.
ALTER TABLE alert DROP CONSTRAINT alert_condition_check;
ALTER TABLE alert ADD CONSTRAINT alert_condition_check CHECK (condition IN ('crossing', 'crossing_up', 'crossing_down', 'greater', 'less', 'rule'));
ALTER TABLE alert ADD COLUMN rule TEXT;
ALTER TABLE alert ADD COLUMN timeframe TEXT;
ALTER TABLE alert ADD COLUMN repeat BOOLEAN NOT NULL DEFAULT FALSE;
ALTER TABLE alert ADD COLUMN last_bar BIGINT;
ALTER TABLE alert_log ADD COLUMN rule TEXT;
ALTER TABLE alert_log ADD COLUMN timeframe TEXT;
