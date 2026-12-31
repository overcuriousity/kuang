-- A loop has written this version in place of one that failed.
ALTER TABLE skill_versions ADD COLUMN revised INTEGER NOT NULL DEFAULT 0;
-- Skills that a loop has taken out of use, each with what it had counted. Any version that comes into use ends that.
CREATE VIEW suspended_skills AS
  SELECT a.item AS id, MAX(a.id) AS act, a.created_at AS since, a.measured
  FROM acts a JOIN skills s ON s.id = a.item
  WHERE a.loop = 'skills' AND a.act = 'suspend' AND s.state = 'active' AND s.version_id IS NULL GROUP BY a.item;

-- When it is known how a run went that has read a skill, the skill is looked at again. If the run failed, or had to be
-- corrected, a judge is asked first whether the skill was the reason. That is asked once, whatever is said of the run later.
CREATE TRIGGER runs_with_skills AFTER UPDATE OF status, verdict, verdict_source ON runs
  WHEN NEW.status = 'done' AND NEW.kind <> 'nightly'
    AND (OLD.status <> 'done' OR NEW.verdict <> OLD.verdict OR NEW.verdict_source IS NOT OLD.verdict_source)
    AND EXISTS (SELECT 1 FROM skill_reads WHERE run_id = NEW.id)
BEGIN
  INSERT OR IGNORE INTO asked_runs (run_id, topic) SELECT NEW.id, 'caused'
    WHERE NEW.verdict = 'not_met'
       OR NEW.verdict = 'met' AND EXISTS (SELECT 1 FROM steps WHERE run_id = NEW.id AND corrected);
  INSERT OR IGNORE INTO to_weigh (loop, item)
    SELECT 'skills', v.skill_id FROM skill_reads x JOIN skill_versions v ON v.id = x.version_id WHERE x.run_id = NEW.id;
END;
CREATE TRIGGER causes_asked AFTER UPDATE OF done ON asked_runs WHEN NEW.topic = 'caused' AND NEW.done AND NOT OLD.done
BEGIN INSERT OR IGNORE INTO to_weigh (loop, item)
  SELECT 'skills', v.skill_id FROM skill_reads x JOIN skill_versions v ON v.id = x.version_id WHERE x.run_id = NEW.run_id; END;
