-- The same work has one case: that of one task, or of one request (as `sameness` in `src/memory/valid.rs` makes it).
ALTER TABLE cases ADD COLUMN task_id INTEGER;
ALTER TABLE cases ADD COLUMN request TEXT;
CREATE INDEX cases_of_task ON cases(task_id) WHERE task_id IS NOT NULL;
CREATE INDEX cases_of_request ON cases(request) WHERE request IS NOT NULL;

-- One that is confirmed once more is looked at once more, because its case went when it no longer was.
DROP TRIGGER runs_for_cases;
CREATE TRIGGER runs_for_cases AFTER UPDATE OF status, verdict ON runs
  WHEN NEW.status = 'done' AND NEW.verdict = 'met' AND (OLD.status <> 'done' OR OLD.verdict <> 'met')
    AND NEW.kind IN ('chat','worker') AND (SELECT is_on FROM followed)
BEGIN
  INSERT INTO asked_runs (run_id, topic) VALUES (NEW.id, 'case')
  ON CONFLICT (topic, run_id) DO UPDATE SET done = 0, tries = 0, again_at = NULL, failed = 0;
END;
