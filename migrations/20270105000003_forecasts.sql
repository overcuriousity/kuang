-- When a user has written, by the time as a number, because two texts of the same second do not always compare as their times
-- do.
CREATE INDEX messages_said ON messages(julianday(created_at)) WHERE role = 'user' AND NOT hidden;
-- The tasks that the owner has added on a page or through the API.
CREATE INDEX tasks_by_hand ON tasks(julianday(created_at)) WHERE asked_run IS NULL;
-- The last day that was looked at for it, also if that does not count. NULL before the first.
ALTER TABLE forecasts ADD COLUMN checked_until TEXT;
-- NULL while it is not dropped.
ALTER TABLE forecasts ADD COLUMN dropped_at TEXT;
CREATE INDEX forecasts_open ON forecasts(id) WHERE state <> 'dropped';
CREATE INDEX forecasts_dropped ON forecasts(julianday(dropped_at)) WHERE dropped_at IS NOT NULL;
-- What the prompt of a run expected, with the day on which its time begins.
CREATE TABLE expected (
  run_id INTEGER NOT NULL REFERENCES runs(id), forecast_id INTEGER NOT NULL REFERENCES forecasts(id),
  place INTEGER NOT NULL, day TEXT NOT NULL, PRIMARY KEY (run_id, place)) WITHOUT ROWID;
