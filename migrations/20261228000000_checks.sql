-- What a judge was shown, once for all questions of a check that were judged by the same text.
CREATE TABLE evidence (
  id INTEGER PRIMARY KEY, step_id INTEGER NOT NULL REFERENCES steps(id), text TEXT NOT NULL);
CREATE TABLE checks (
  id INTEGER PRIMARY KEY,
  user_id INTEGER NOT NULL REFERENCES oc_users(id),   -- whose run it is, and so who may read the evidence
  run_id INTEGER NOT NULL REFERENCES runs(id),
  step_id INTEGER NOT NULL REFERENCES steps(id), message_id INTEGER NOT NULL REFERENCES messages(id),
  question TEXT NOT NULL, wording TEXT NOT NULL,      -- the hash of the wording and of the form of the evidence
  evidence_id INTEGER NOT NULL REFERENCES evidence(id), outside INTEGER NOT NULL,
  answer TEXT NOT NULL CHECK (answer IN ('yes','no','met','not_met','blocked','unknown')),
  judge TEXT CHECK (judge IN ('language','decision')),
  backend TEXT, language_answer TEXT, reason TEXT,
  decision_model TEXT, probabilities TEXT,            -- JSON: {"yes":0.8} or {"met":..,"not_met":..,"blocked":..}
  corrected INTEGER NOT NULL DEFAULT 0,
  mark TEXT, marked_at TEXT, created_at TEXT NOT NULL, UNIQUE (step_id, question));
CREATE INDEX checks_message ON checks(message_id);
-- These have all that is counted and filtered by, and all that a chat asks for, so that no row is read for it.
CREATE INDEX checks_judged
  ON checks(user_id, question, answer, mark, judge, language_answer, probabilities, wording);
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
-- Without the reasons for verdicts that the owner has changed since.
CREATE VIEW worker_reasons AS SELECT w.run_id, CASE
    WHEN r.verdict = (SELECT CASE WHEN c.mark <> c.answer THEN c.mark END
                      FROM steps s JOIN checks c ON c.step_id = s.id
                      WHERE s.run_id = w.run_id AND c.question = 'objective' ORDER BY s.seq DESC LIMIT 1) THEN NULL
    ELSE w.reason END AS reason
  FROM workers w JOIN runs r ON r.id = w.run_id;
-- Whose result the last one is, so that its verdict can be told with it.
ALTER TABLE tasks ADD COLUMN result_worker INTEGER REFERENCES runs(id);
-- Whether the check of this step has led to a correction. That of a repeated answer has no row in `checks`.
ALTER TABLE steps ADD COLUMN corrected INTEGER NOT NULL DEFAULT 0;
-- Whether the message is that correction. Its wording can change with every version.
ALTER TABLE messages ADD COLUMN correction INTEGER NOT NULL DEFAULT 0;
