-- Alerts on a Frost Script's alert(…) calls: condition 'script', the script's
-- text and settings as they were when the alert was made (an edit of the
-- script does not change an alert someone relies on), its name for the title.
-- `error` is why the server stopped one: an error, or its step limit. The log
-- keeps the text its alert(…) gave on the bar it fired on.
ALTER TABLE alert DROP CONSTRAINT alert_condition_check;
ALTER TABLE alert ADD CONSTRAINT alert_condition_check CHECK (condition IN ('crossing', 'crossing_up', 'crossing_down', 'greater', 'less', 'rule', 'script'));
ALTER TABLE alert ADD COLUMN script_name TEXT;
ALTER TABLE alert ADD COLUMN source TEXT;
ALTER TABLE alert ADD COLUMN inputs DOUBLE PRECISION[];
ALTER TABLE alert ADD COLUMN error TEXT;
ALTER TABLE alert_log ADD COLUMN text TEXT;
