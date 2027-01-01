-- Work that is done to measure something and not for the owner. Such a run has a database of its own, in which every run gets
-- the mark, whoever adds it. Nothing is learned from one, wherever it is found.
ALTER TABLE runs ADD COLUMN for_case INTEGER NOT NULL DEFAULT 0;
CREATE TABLE case_database (id INTEGER PRIMARY KEY CHECK (id = 1));
CREATE INDEX runs_of_cases ON runs(thread_id) WHERE for_case;
CREATE TRIGGER runs_for_case AFTER INSERT ON runs WHEN EXISTS (SELECT 1 FROM case_database)
BEGIN UPDATE runs SET for_case = 1 WHERE id = NEW.id; END;
-- Nobody is asked about one: neither what was written next, nor how it went, what it used and why it failed.
CREATE TRIGGER cases_unasked BEFORE INSERT ON asked_runs WHEN (SELECT for_case FROM runs WHERE id = NEW.run_id)
BEGIN SELECT RAISE(IGNORE); END;
-- And no judge is measured by one. For the other loops the item is no run.
CREATE TRIGGER cases_unweighed BEFORE INSERT ON to_weigh
  WHEN NEW.loop = 'judges' AND (SELECT for_case FROM runs WHERE id = NEW.item)
BEGIN SELECT RAISE(IGNORE); END;

-- What no loop counts, whoever has given the verdict.
DROP VIEW doubtful_runs;
CREATE VIEW doubtful_runs AS
  SELECT r.id FROM runs r
  WHERE r.for_case OR EXISTS (SELECT 1 FROM doubtful_verdicts WHERE run_id = r.id AND source = r.verdict_source);
-- What is drafted from, found and made a case.
DROP VIEW confirmed_runs;
CREATE VIEW confirmed_runs AS
  SELECT id, username, ended_at, task_id,
         CASE WHEN task_id IS NULL OR instr(aim, char(10, 10) || 'This task has run ') = 0 THEN aim
              ELSE substr(aim, 1, instr(aim, char(10, 10) || 'This task has run ') - 1) END AS aim
  FROM (
    SELECT r.id, u.username, r.ended_at, CASE WHEN w.parent_run IS NULL THEN f.task_id END AS task_id,
           COALESCE(w.objective, (SELECT content FROM messages m WHERE m.run_id = r.id AND m.role = 'user' AND NOT m.hidden
                                  ORDER BY m.id LIMIT 1)) AS aim
    FROM runs r JOIN threads t ON t.id = r.thread_id JOIN oc_users u ON u.id = t.user_id
    LEFT JOIN workers w ON w.run_id = r.id LEFT JOIN workflows f ON f.id = w.workflow_id
    WHERE r.verdict = 'met' AND r.status = 'done' AND r.kind IN ('chat','worker') AND NOT r.for_case)
  WHERE aim IS NOT NULL AND ltrim(aim, char(10) || ' ') NOT LIKE '<outside source="attachment">%';

-- A run is looked at once it is confirmed, and its case goes when it no longer is.
CREATE TRIGGER runs_for_cases AFTER UPDATE OF status, verdict ON runs
  WHEN NEW.status = 'done' AND NEW.verdict = 'met' AND (OLD.status <> 'done' OR OLD.verdict <> 'met')
    AND NEW.kind IN ('chat','worker') AND (SELECT is_on FROM followed)
BEGIN INSERT OR IGNORE INTO asked_runs (run_id, topic) VALUES (NEW.id, 'case'); END;
CREATE TRIGGER cases_unconfirmed AFTER UPDATE OF verdict ON runs WHEN OLD.verdict = 'met' AND NEW.verdict <> 'met'
BEGIN UPDATE cases SET state = 'dropped' WHERE run_id = NEW.id; END;
CREATE INDEX cases_active ON cases(run_id) WHERE state = 'active';
-- Those that something goes on with, so that they are kept for as long. Nothing does yet.
CREATE VIEW cases_in_use AS SELECT id FROM cases WHERE 0;
