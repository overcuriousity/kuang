-- How certain it was at the last look that it does better than its base rate. NULL before the first one, and once more when the
-- clock of the owner has become another one.
ALTER TABLE forecasts ADD COLUMN certainty REAL;
-- By whose clock it was checked so far. NULL before the first time.
ALTER TABLE forecasts ADD COLUMN timezone TEXT;
-- Only later days count. NULL if all do.
ALTER TABLE forecasts ADD COLUMN counts_after TEXT;
CREATE INDEX expected_forecast ON expected(forecast_id, day);
-- What Kuang has said by itself: notices, and answers to reports.
CREATE INDEX runs_told ON runs(thread_id, julianday(ended_at)) WHERE kind = 'notice' OR hops > 0;
