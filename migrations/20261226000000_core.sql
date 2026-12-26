CREATE TABLE threads (
  id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL REFERENCES oc_users(id),
  name TEXT NOT NULL, origin TEXT NOT NULL CHECK (origin IN ('web','terminal')),
  created_at TEXT NOT NULL, updated_at TEXT NOT NULL, UNIQUE (user_id, name));
CREATE TABLE runs (
  id INTEGER PRIMARY KEY, thread_id INTEGER NOT NULL REFERENCES threads(id),
  kind TEXT NOT NULL CHECK (kind IN ('chat')),
  status TEXT NOT NULL CHECK (status IN ('queued','running','waiting','done','failed','cancelled')),
  verdict TEXT NOT NULL DEFAULT 'unknown' CHECK (verdict IN ('met','not_met','blocked','unknown')),
  error TEXT, outside INTEGER NOT NULL DEFAULT 0,
  rounds INTEGER NOT NULL DEFAULT 0, tokens INTEGER NOT NULL DEFAULT 0, active_ms INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL, ended_at TEXT);
CREATE INDEX runs_open ON runs(thread_id, id) WHERE status IN ('queued','running','waiting');
CREATE TABLE steps (
  id INTEGER PRIMARY KEY, run_id INTEGER NOT NULL REFERENCES runs(id), seq INTEGER NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('model','tool','check','compaction')),
  status TEXT NOT NULL CHECK (status IN ('waiting','approved','started','done','failed','unknown')),
  name TEXT NOT NULL, call_id TEXT, input TEXT NOT NULL, output TEXT, backend TEXT,
  tokens_in INTEGER NOT NULL DEFAULT 0, tokens_out INTEGER NOT NULL DEFAULT 0,
  outside INTEGER NOT NULL DEFAULT 0, started_at TEXT NOT NULL, ended_at TEXT, UNIQUE (run_id, seq));
CREATE TABLE messages (
  id INTEGER PRIMARY KEY, thread_id INTEGER NOT NULL REFERENCES threads(id),
  run_id INTEGER NOT NULL REFERENCES runs(id),
  role TEXT NOT NULL CHECK (role IN ('user','assistant','tool')), content TEXT NOT NULL,
  tool_calls TEXT, call_id TEXT, hidden INTEGER NOT NULL DEFAULT 0, outside INTEGER NOT NULL DEFAULT 0,
  archived_at TEXT, created_at TEXT NOT NULL);
CREATE INDEX messages_active ON messages(thread_id, run_id, id) WHERE archived_at IS NULL;
CREATE TABLE summaries (
  id INTEGER PRIMARY KEY, thread_id INTEGER NOT NULL REFERENCES threads(id), content TEXT NOT NULL,
  outside INTEGER NOT NULL, active INTEGER NOT NULL DEFAULT 1, created_at TEXT NOT NULL);
CREATE TABLE clean_files (path TEXT PRIMARY KEY, sha256 TEXT NOT NULL);
