-- What a loop is to look at again, because something has changed in how its runs went. So no round reads all runs. The
-- item is a memory for the loop `memories` and a task for the loop `tasks`.
CREATE TABLE to_weigh (loop TEXT NOT NULL, item INTEGER NOT NULL, PRIMARY KEY (loop, item)) WITHOUT ROWID;
CREATE INDEX effects_run ON effects(run_id);
CREATE INDEX acts_item ON acts(loop, item, id);
CREATE TRIGGER effects_weighed AFTER INSERT ON effects WHEN NEW.kind = 'memory'
BEGIN INSERT OR IGNORE INTO to_weigh (loop, item) VALUES ('memories', NEW.item); END;
CREATE TRIGGER runs_weighed AFTER UPDATE OF verdict, verdict_source ON runs
  WHEN NEW.verdict <> OLD.verdict OR NEW.verdict_source IS NOT OLD.verdict_source
BEGIN INSERT OR IGNORE INTO to_weigh (loop, item) SELECT 'memories', item FROM effects WHERE run_id = NEW.id AND kind = 'memory'; END;

-- By how many steps the threshold of the question that decides about saving from this source is stricter than it was
-- measured, and since when. Runs from before that have led to it, and do not count again.
CREATE TABLE stricter (source TEXT PRIMARY KEY, steps INTEGER NOT NULL, since TEXT NOT NULL) WITHOUT ROWID;

-- A task is weighed once a run of it that has ended has missed its aim. A worker that it was split into is none.
CREATE INDEX workflows_task ON workflows(task_id, id) WHERE task_id IS NOT NULL;
CREATE TRIGGER runs_missed AFTER UPDATE OF status, verdict ON runs
  WHEN NEW.kind = 'worker' AND NEW.status = 'done' AND NEW.verdict IN ('not_met','blocked')
    AND (OLD.status <> 'done' OR NEW.verdict <> OLD.verdict)
BEGIN INSERT OR IGNORE INTO to_weigh (loop, item)
  SELECT 'tasks', f.task_id FROM workers w JOIN workflows f ON f.id = w.workflow_id
  WHERE w.run_id = NEW.id AND w.parent_run IS NULL AND f.task_id IS NOT NULL; END;
-- Runs up to this one were counted already, or did what the task said before.
ALTER TABLE tasks ADD COLUMN counted_run INTEGER NOT NULL DEFAULT 0;
