-- In how many prompts something was, without reading all runs.
CREATE INDEX shown_item ON shown(kind, item, withheld);
-- The runs of the last days that went well or badly. The time is as `withheld_effect` compares it.
CREATE INDEX runs_judged ON runs(julianday(ended_at)) WHERE verdict IN ('met','not_met');
-- A run waits to be asked what it used of its memories once it has ended well and it is known how it went, in whichever
-- order. If the verdict changes later, it is not asked again.
CREATE TRIGGER runs_used AFTER UPDATE OF status, verdict ON runs
  WHEN NEW.status = 'done' AND NEW.verdict <> 'unknown' AND (OLD.status <> 'done' OR OLD.verdict = 'unknown')
    AND NEW.kind <> 'nightly' AND (SELECT is_on FROM followed)
    AND EXISTS (SELECT 1 FROM shown WHERE run_id = NEW.id AND kind = 'memory' AND NOT withheld)
BEGIN INSERT OR IGNORE INTO asked_runs (run_id, topic) VALUES (NEW.id, 'used'); END;
