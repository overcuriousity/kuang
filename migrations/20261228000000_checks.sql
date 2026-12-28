CREATE TABLE checks (
  id INTEGER PRIMARY KEY, run_id INTEGER NOT NULL REFERENCES runs(id),
  step_id INTEGER NOT NULL REFERENCES steps(id), message_id INTEGER NOT NULL REFERENCES messages(id),
  question TEXT NOT NULL, wording TEXT NOT NULL,      -- first 16 hex digits of the SHA-256 of the wording
  evidence TEXT NOT NULL, outside INTEGER NOT NULL,
  answer TEXT NOT NULL CHECK (answer IN ('yes','no','met','not_met','blocked','unknown')),
  judge TEXT CHECK (judge IN ('language','decision')),
  backend TEXT, language_answer TEXT, reason TEXT,
  decision_model TEXT, probabilities TEXT,            -- JSON: {"yes":0.8} or {"met":..,"not_met":..,"blocked":..}
  corrected INTEGER NOT NULL DEFAULT 0,
  mark TEXT, marked_at TEXT, created_at TEXT NOT NULL, UNIQUE (step_id, question));
CREATE INDEX checks_message ON checks(message_id);
-- Rows hold the evidence, so these have all that is counted and filtered by, and all that a chat asks for.
CREATE INDEX checks_judged ON checks(question, answer, mark, judge, language_answer, probabilities);
CREATE INDEX checks_yes ON checks(message_id, question, mark) WHERE answer = 'yes';
-- What the decision model said, if it was asked: the answer where it was the judge, otherwise the likelier one.
CREATE VIEW judged_checks AS SELECT *, CASE
    WHEN judge = 'decision' THEN answer
    WHEN question = 'objective'
      THEN (SELECT key FROM json_each(probabilities) ORDER BY value DESC, key LIMIT 1)
    WHEN json_extract(probabilities, '$.yes') >= 0.5 THEN 'yes'
    WHEN json_extract(probabilities, '$.yes') < 0.5 THEN 'no' END AS decision_answer
  FROM checks;
CREATE TABLE thresholds (
  model TEXT NOT NULL, question TEXT NOT NULL, wording TEXT NOT NULL, value REAL NOT NULL,
  examples INTEGER NOT NULL, created_at TEXT NOT NULL, PRIMARY KEY (model, question, wording));
-- Why the judge gave the verdict of the run.
ALTER TABLE workers ADD COLUMN reason TEXT;
-- Whether the check of this step has led to a correction. That of a repeated answer has no row in `checks`.
ALTER TABLE steps ADD COLUMN corrected INTEGER NOT NULL DEFAULT 0;
