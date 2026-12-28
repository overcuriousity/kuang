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
CREATE INDEX checks_question ON checks(question, id);
CREATE TABLE thresholds (
  model TEXT NOT NULL, question TEXT NOT NULL, wording TEXT NOT NULL, value REAL NOT NULL,
  examples INTEGER NOT NULL, created_at TEXT NOT NULL, PRIMARY KEY (model, question, wording));
-- Why the judge gave the verdict of the run.
ALTER TABLE workers ADD COLUMN reason TEXT;
