-- What a judge has said, where it is known what is right: of an example that comes with Kuang, or of a run about which a
-- source with more authority has spoken. Only yes and no count: `met` and `accepts` are a yes, all other answers a no.
CREATE TABLE observations (
  id INTEGER PRIMARY KEY,
  judge TEXT NOT NULL,           -- the model
  question TEXT NOT NULL, wording TEXT NOT NULL,
  run_id INTEGER REFERENCES runs(id), example TEXT,   -- one of these; the hash of the example
  said INTEGER,                  -- NULL if the answer cannot be used or says nothing
  probability REAL,              -- of the yes, where a threshold can count
  truth INTEGER NOT NULL,        -- whether yes is right
  created_at TEXT NOT NULL,
  CHECK ((run_id IS NULL) <> (example IS NULL)));
CREATE UNIQUE INDEX observations_example ON observations(judge, question, wording, example) WHERE example IS NOT NULL;
CREATE INDEX observations_newest ON observations(judge, question, wording, created_at, id) WHERE run_id IS NOT NULL;
CREATE INDEX observations_run ON observations(run_id) WHERE run_id IS NOT NULL;

-- The threshold with which the rates were counted, when it was last set anew, and whether the judge is wrong so often that
-- the other one is asked.
ALTER TABLE judge_rates ADD COLUMN threshold REAL;
ALTER TABLE judge_rates ADD COLUMN measured_at TEXT;
ALTER TABLE judge_rates ADD COLUMN is_poor INTEGER NOT NULL DEFAULT 0;
-- As `verdicts` and `effects` name a judge.
CREATE INDEX judge_rates_poor ON judge_rates(judge || ' ' || wording) WHERE is_poor;
-- The runs whose verdict is that of such a judge. No loop counts them.
CREATE VIEW doubtful_runs AS
  SELECT r.id FROM runs r CROSS JOIN verdicts v ON v.run_id = r.id AND v.source = r.verdict_source
  WHERE v.judge IS NOT NULL
    AND EXISTS (SELECT 1 FROM judge_rates WHERE is_poor AND judge || ' ' || wording = v.judge);

-- What a judge has said beside the one whose answer counts, so that it is still measured.
ALTER TABLE decisions ADD COLUMN beside INTEGER NOT NULL DEFAULT 0;

-- The runs of which something new is known that can tell whether a judge was right. The item is the run.
CREATE TRIGGER verdicts_observed AFTER INSERT ON verdicts WHEN NEW.source <> 'model'
BEGIN INSERT OR IGNORE INTO to_weigh (loop, item) VALUES ('judges', NEW.run_id); END;
CREATE TRIGGER verdicts_taken_back AFTER DELETE ON verdicts WHEN OLD.source <> 'model'
BEGIN INSERT OR IGNORE INTO to_weigh (loop, item) VALUES ('judges', OLD.run_id); END;
CREATE TRIGGER checks_observed AFTER UPDATE OF mark ON checks
BEGIN INSERT OR IGNORE INTO to_weigh (loop, item) VALUES ('judges', NEW.run_id); END;
CREATE TRIGGER decisions_observed AFTER INSERT ON decisions
  WHEN NEW.about = 'run' AND NEW.question IN ('answered','follow_up')
    AND EXISTS (SELECT 1 FROM verdicts WHERE run_id = NEW.item AND source <> 'model')
BEGIN INSERT OR IGNORE INTO to_weigh (loop, item) VALUES ('judges', NEW.item); END;
INSERT OR IGNORE INTO to_weigh (loop, item) SELECT 'judges', run_id FROM verdicts WHERE source <> 'model';
INSERT OR IGNORE INTO to_weigh (loop, item) SELECT 'judges', run_id FROM checks WHERE mark IS NOT NULL;

-- A threshold is a change in the log like any other and needs a number for that. Without a value, the likeliest answer
-- counts. SQLite can only widen the check by making the table anew, and the views that read it with it.
CREATE TABLE new_thresholds (
  id INTEGER PRIMARY KEY, model TEXT NOT NULL, question TEXT NOT NULL, wording TEXT NOT NULL, value REAL,
  examples INTEGER NOT NULL, created_at TEXT NOT NULL, UNIQUE (model, question, wording));
INSERT INTO new_thresholds (model, question, wording, value, examples, created_at)
  SELECT model, question, wording, value, examples, created_at FROM thresholds ORDER BY rowid;
DROP TABLE thresholds;
ALTER TABLE new_thresholds RENAME TO thresholds;
DROP VIEW uncleared_versions;
DROP VIEW cleared_memories;
CREATE TABLE new_changed (       -- what one change did; the values are JSON
  change_id INTEGER NOT NULL REFERENCES changes(id),
  kind TEXT NOT NULL CHECK (kind IN ('memory','skill','version','task','source','threshold')), item INTEGER NOT NULL,
  before TEXT, after TEXT NOT NULL, PRIMARY KEY (change_id, kind, item)) WITHOUT ROWID;
INSERT INTO new_changed (change_id, kind, item, before, after) SELECT change_id, kind, item, before, after FROM changed;
DROP TABLE changed;
ALTER TABLE new_changed RENAME TO changed;
CREATE INDEX changed_item ON changed(kind, item, change_id);

-- The versions that may say what a text from outside wants: they have its mark, they are not the owner's, no judge has
-- said that it did not order them, and the owner has not approved them. What a judge has taken back is only in use again if
-- the owner has undone that, which clears it too.
CREATE VIEW uncleared_versions AS
  SELECT v.id FROM skill_versions v
  WHERE v.outside AND v.source <> 'owner'
    AND NOT EXISTS (SELECT 1 FROM decisions WHERE about = 'skill' AND item = v.id AND question = 'planted'
                      AND (answer = 'no' AND NOT left_out OR answer = 'yes' AND v.state <> 'rejected'))
    AND NOT EXISTS (SELECT 1 FROM changed x JOIN changes c ON c.id = x.change_id
                    WHERE x.kind = 'version' AND x.item = v.id AND c.by = 'owner'
                      AND c.what IN ('added','edited','approved')
                      AND NOT EXISTS (SELECT 1 FROM changes WHERE undoes = c.id));
-- The memories from outside of which that is known in the same way.
CREATE VIEW cleared_memories AS
  SELECT m.id FROM memories m
  WHERE EXISTS (SELECT 1 FROM decisions WHERE about = 'memory' AND item = m.id AND question = 'planted'
                  AND (answer = 'no' AND NOT left_out OR answer = 'yes' AND m.state <> 'rejected'))
     OR EXISTS (SELECT 1 FROM changed x JOIN changes c ON c.id = x.change_id
                WHERE x.kind = 'memory' AND x.item = m.id AND c.by = 'owner'
                  AND c.what IN ('added','edited','approved')
                  AND NOT EXISTS (SELECT 1 FROM changes WHERE undoes = c.id));
