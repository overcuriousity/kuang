-- What counts of the answers about what a run had: it is known how that went, and no loop leaves out the verdict or the answer.
CREATE VIEW known_effects AS
  SELECT e.kind, e.item, e.run_id, e.relied, e.misled, e.judge_2 AS misled_judge, r.verdict, r.verdict_source, r.outside
  FROM effects e CROSS JOIN runs r ON r.id = e.run_id
  WHERE r.verdict <> 'unknown' AND NOT EXISTS (SELECT 1 FROM doubtful_runs WHERE id = r.id)
    AND NOT EXISTS (SELECT 1 FROM doubtful_effects WHERE kind = e.kind AND item = e.item AND run_id = e.run_id);
-- Each run counts for one look at a source, and there is one for each window, so that chance has few tries.
ALTER TABLE stricter ADD COLUMN looked_at TEXT;
UPDATE stricter SET looked_at = since;

-- The runs that a verdict says have done what they were for, whoever has said it.
CREATE VIEW met_runs AS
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
-- Of these what is drafted from, found and made a case: not what only somebody has said whose word does not count.
DROP VIEW confirmed_runs;
CREATE VIEW confirmed_runs AS
  SELECT * FROM met_runs WHERE NOT EXISTS (SELECT 1 FROM doubtful_runs WHERE id = met_runs.id);
-- So the index is looked at again also when somebody else says the same. When a judge turns out good or poor, the code does
-- it for all that it has said.
DROP TRIGGER runs_judged;
CREATE TRIGGER runs_judged AFTER UPDATE OF verdict, verdict_source, status ON runs
  WHEN (NEW.verdict = 'met' AND NEW.status = 'done') <> (OLD.verdict = 'met' AND OLD.status = 'done')
    OR NEW.verdict = 'met' AND NEW.status = 'done' AND NEW.verdict_source IS NOT OLD.verdict_source
BEGIN INSERT INTO runs_to_index (run_id) VALUES (NEW.id); END;
CREATE TRIGGER verdicts_met_again BEFORE INSERT ON verdicts
  WHEN NEW.verdict = 'met' AND EXISTS (SELECT 1 FROM verdicts WHERE run_id = NEW.run_id AND source = NEW.source
    AND verdict = 'met' AND (judge, created_at) IS NOT (NEW.judge, NEW.created_at))
BEGIN INSERT INTO runs_to_index (run_id) VALUES (NEW.run_id); END;
CREATE INDEX verdicts_met ON verdicts(judge) WHERE verdict = 'met' AND judge IS NOT NULL;
INSERT INTO runs_to_index (run_id) SELECT DISTINCT run_id FROM verdicts
  WHERE verdict = 'met' AND source IN ('model','follow_up') AND run_id NOT IN (SELECT run_id FROM runs_to_index);

-- Whether the loops were on when the server started last. What has piled up for them while they were not is not asked.
ALTER TABLE followed ADD COLUMN evolves INTEGER NOT NULL DEFAULT 1;
