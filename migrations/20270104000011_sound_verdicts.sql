-- Whether the judges are measured. As long as they are not, what is assumed of them counts.
ALTER TABLE followed ADD COLUMN measures INTEGER NOT NULL DEFAULT 0;
-- Since when a judge decides by the threshold in the row. What it said before was said by another one.
ALTER TABLE judge_rates ADD COLUMN counts_from TEXT;
UPDATE judge_rates SET counts_from = (
  SELECT created_at FROM thresholds t WHERE t.model = judge_rates.judge AND t.question = judge_rates.question
    AND t.wording = judge_rates.wording);
-- Whether the page showed a yes when the owner marked it. NULL if the owner has not marked it there.
ALTER TABLE observations ADD COLUMN shown INTEGER;
INSERT OR IGNORE INTO to_weigh (loop, item) SELECT 'judges', run_id FROM checks WHERE mark IS NOT NULL;

DROP VIEW doubtful_runs;
DROP INDEX judge_rates_poor;
-- As `verdicts` and `effects` name a judge.
CREATE INDEX judge_rates_named ON judge_rates(judge || ' ' || wording);
CREATE INDEX judge_rates_poor ON judge_rates(judge || ' ' || wording) WHERE is_poor;
-- What a judge has said that no loop counts: nobody knows which one it was, it is wrong too often or was not measured yet,
-- or another threshold counted then. The + is so that the index is used.
CREATE VIEW doubtful_verdicts AS
  SELECT v.run_id, v.source FROM verdicts v
  WHERE v.source IN ('model','follow_up') AND (v.judge IS NULL OR COALESCE(
    (SELECT MAX(j.is_poor OR COALESCE(julianday(v.created_at) < julianday(j.counts_from), 0))
     FROM judge_rates j WHERE j.judge || ' ' || j.wording = +v.judge),
    (SELECT measures FROM followed)));
CREATE VIEW doubtful_runs AS
  SELECT r.id FROM runs r CROSS JOIN doubtful_verdicts d ON d.run_id = r.id AND d.source = r.verdict_source;
-- What a judge has said of a memory or a skill that no loop counts: one of those that are named is wrong too often, or was
-- not measured yet. The + is so that the index is used.
CREATE VIEW doubtful_effects AS
  SELECT * FROM (
    SELECT e.run_id, e.kind, e.item,
           EXISTS (SELECT 1 FROM judge_rates j
                   WHERE j.is_poor AND instr(', ' || e.judge || ',', ', ' || j.judge || ' ' || j.wording || ',')) AS is_poor,
           (SELECT measures FROM followed) AND EXISTS (
             SELECT 1 FROM json_each('[' || replace(json_quote(e.judge), ', ', '","') || ']') named
             WHERE NOT EXISTS (SELECT 1 FROM judge_rates j WHERE j.judge || ' ' || j.wording = +named.value)) AS is_new
    FROM effects e)
  WHERE is_poor OR is_new;

-- Those that are looked at again when it turns out how good a judge of follow-ups is.
CREATE INDEX verdicts_followed ON verdicts(judge) WHERE source = 'follow_up';
-- How often each answer was given, and whether a model has ever given one.
CREATE INDEX checks_given ON checks(question, wording, created_at, answer, user_id, model, decision_model);
CREATE INDEX checks_model ON checks(model, question, wording) WHERE model IS NOT NULL;
CREATE INDEX decisions_judge ON decisions(judge, question, wording);
