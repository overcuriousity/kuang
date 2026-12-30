-- What a judge has said about something that Kuang then did by itself, saved in the transaction that did it.
CREATE TABLE decisions (
  id INTEGER PRIMARY KEY, question TEXT NOT NULL, wording TEXT NOT NULL,
  about TEXT NOT NULL CHECK (about IN ('memory','skill','task','pair','run','none')), item INTEGER, other INTEGER,
  run_id INTEGER REFERENCES runs(id),
  judge TEXT NOT NULL,           -- the model
  kind TEXT NOT NULL CHECK (kind IN ('decision','language')),
  probabilities TEXT,            -- JSON, only of a decision model
  answer TEXT NOT NULL, created_at TEXT NOT NULL);
CREATE INDEX decisions_of ON decisions (question, id);
