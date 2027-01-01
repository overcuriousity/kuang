-- What runs have read, so that all that came of it can be taken back. Of a page each address on the way to it has a row,
-- because the owner may know any of them. Steps are deleted after some time, and these stay.
CREATE TABLE readings (
  id INTEGER PRIMARY KEY, run_id INTEGER NOT NULL REFERENCES runs(id),
  kind TEXT NOT NULL CHECK (kind IN ('page','file')),
  address TEXT NOT NULL,         -- without secrets; of a file the path in the workspace
  sha256 TEXT,                   -- of what it said; nothing if that is not known
  created_at TEXT NOT NULL, UNIQUE (run_id, kind, address, sha256));
CREATE INDEX readings_address ON readings(kind, address);
INSERT INTO readings (run_id, kind, address, created_at)
  SELECT run_id, 'page', input ->> 'url', MIN(started_at) FROM steps
  WHERE kind = 'tool' AND name = 'fetch_url' AND status = 'done' AND input ->> 'url' IS NOT NULL GROUP BY run_id, input ->> 'url';
INSERT INTO readings (run_id, kind, address, created_at)
  SELECT run_id, 'file', input ->> 'path', MIN(started_at) FROM steps
  WHERE kind = 'tool' AND name = 'read_file' AND status = 'done' AND input ->> 'path' IS NOT NULL GROUP BY run_id, input ->> 'path';
-- What the owner has taken everything back from. A page or file is not learned from again while it says the same.
CREATE TABLE taken_back (
  id INTEGER PRIMARY KEY, kind TEXT NOT NULL CHECK (kind IN ('page','file','run')), address TEXT NOT NULL,
  sha256 TEXT, created_at TEXT NOT NULL, UNIQUE (kind, address, sha256));
-- No skill is drafted from these any more, and where `said`, no memory is found in them either.
CREATE TABLE unlearned_runs (run_id INTEGER PRIMARY KEY REFERENCES runs(id), said INTEGER NOT NULL);
-- The messages that say what the loops have changed, with the last act that each has in view. The first row is for what
-- happened before there were any, which nobody is told about.
CREATE TABLE told_acts (
  id INTEGER PRIMARY KEY, run_id INTEGER UNIQUE REFERENCES runs(id), last_act INTEGER NOT NULL, created_at TEXT NOT NULL);
INSERT INTO told_acts (last_act, created_at)
  SELECT COALESCE(MAX(id), 0), strftime('%Y-%m-%dT%H:%M:%SZ', 'now') FROM acts;
-- JSON: how much was done of each part. Nothing of a night before this was counted.
ALTER TABLE nights ADD COLUMN done TEXT;
