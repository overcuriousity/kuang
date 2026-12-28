-- The checks and references of a table cannot be changed in place. The new tables refer to each other from the start:
-- if they referred to the old ones, those could not be dropped. The renames at the end carry the references along.
CREATE TABLE new_threads (
  id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL REFERENCES oc_users(id),
  name TEXT NOT NULL, origin TEXT NOT NULL CHECK (origin IN ('web','terminal','worker','matrix','signal')),
  seen_message INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
CREATE TABLE new_runs (
  id INTEGER PRIMARY KEY, thread_id INTEGER NOT NULL REFERENCES new_threads(id),
  kind TEXT NOT NULL CHECK (kind IN ('chat','worker','notice','nightly')),
  status TEXT NOT NULL
    CHECK (status IN ('held','queued','running','waiting','done','failed','cancelled','skipped')),
  verdict TEXT NOT NULL DEFAULT 'unknown' CHECK (verdict IN ('met','not_met','blocked','unknown')),
  error TEXT, outside INTEGER NOT NULL DEFAULT 0, hops INTEGER NOT NULL DEFAULT 0,
  rounds INTEGER NOT NULL DEFAULT 0, tokens INTEGER NOT NULL DEFAULT 0, active_ms INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL, ended_at TEXT);
CREATE TABLE new_steps (
  id INTEGER PRIMARY KEY, run_id INTEGER NOT NULL REFERENCES new_runs(id), seq INTEGER NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('model','tool','check','compaction','translation')),
  status TEXT NOT NULL CHECK (status IN ('waiting','approved','started','done','failed','unknown')),
  name TEXT NOT NULL, call_id TEXT, input TEXT NOT NULL, output TEXT, backend TEXT,
  tokens_in INTEGER NOT NULL DEFAULT 0, tokens_out INTEGER NOT NULL DEFAULT 0,
  outside INTEGER NOT NULL DEFAULT 0, started_at TEXT NOT NULL, ended_at TEXT,
  -- Whether it has ended without having been started.
  refused INTEGER NOT NULL DEFAULT 0,
  -- Why the owner was asked about the call although the settings allow it.
  why TEXT, UNIQUE (run_id, seq));
CREATE TABLE new_messages (
  id INTEGER PRIMARY KEY, thread_id INTEGER NOT NULL REFERENCES new_threads(id),
  run_id INTEGER NOT NULL REFERENCES new_runs(id),
  role TEXT NOT NULL CHECK (role IN ('user','assistant','tool')), content TEXT NOT NULL,
  tool_calls TEXT, call_id TEXT, hidden INTEGER NOT NULL DEFAULT 0, outside INTEGER NOT NULL DEFAULT 0,
  archived_at TEXT, created_at TEXT NOT NULL);
CREATE TABLE new_summaries (
  id INTEGER PRIMARY KEY, thread_id INTEGER NOT NULL REFERENCES new_threads(id), content TEXT NOT NULL,
  outside INTEGER NOT NULL, active INTEGER NOT NULL DEFAULT 1, created_at TEXT NOT NULL);

INSERT INTO new_threads (id, user_id, name, origin, seen_message, created_at, updated_at)
  SELECT id, user_id, name, origin,
         (SELECT COALESCE(MAX(m.id), 0) FROM messages m WHERE m.thread_id = threads.id), created_at, updated_at
  FROM threads;
INSERT INTO new_runs (id, thread_id, kind, status, verdict, error, outside, rounds, tokens, active_ms, created_at,
                      ended_at)
  SELECT id, thread_id, kind, status, verdict, error, outside, rounds, tokens, active_ms, created_at, ended_at
  FROM runs;
INSERT INTO new_steps (id, run_id, seq, kind, status, name, call_id, input, output, backend, tokens_in, tokens_out,
                       outside, started_at, ended_at)
  SELECT id, run_id, seq, kind, status, name, call_id, input, output, backend, tokens_in, tokens_out, outside,
         started_at, ended_at
  FROM steps;
INSERT INTO new_messages (id, thread_id, run_id, role, content, tool_calls, call_id, hidden, outside, archived_at,
                          created_at)
  SELECT id, thread_id, run_id, role, content, tool_calls, call_id, hidden, outside, archived_at, created_at
  FROM messages;
INSERT INTO new_summaries (id, thread_id, content, outside, active, created_at)
  SELECT id, thread_id, content, outside, active, created_at FROM summaries;

DROP TABLE steps;
DROP TABLE messages;
DROP TABLE summaries;
DROP TABLE runs;
DROP TABLE threads;
ALTER TABLE new_threads RENAME TO threads;
ALTER TABLE new_runs RENAME TO runs;
ALTER TABLE new_steps RENAME TO steps;
ALTER TABLE new_messages RENAME TO messages;
ALTER TABLE new_summaries RENAME TO summaries;

-- Threads of workers are hidden, so their names must not get in the way of those that a user gives.
CREATE UNIQUE INDEX threads_name ON threads(user_id, name) WHERE origin <> 'worker';
CREATE INDEX runs_open ON runs(thread_id, id) WHERE status IN ('queued','running','waiting');
CREATE INDEX runs_held ON runs(id) WHERE status = 'held';
CREATE INDEX messages_active ON messages(thread_id, run_id, id) WHERE archived_at IS NULL;
-- Pages show archived messages too, which the index of the active ones does not hold.
CREATE INDEX messages_run ON messages(run_id, id);
CREATE INDEX messages_told ON messages(thread_id, id) WHERE role = 'assistant' AND NOT hidden;

CREATE TABLE tasks (
  id INTEGER PRIMARY KEY, thread_id INTEGER NOT NULL REFERENCES threads(id),
  content TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active','paused','completed','deleted')),
  schedule TEXT,                 -- JSON of Schedule; NULL for a goal without a time
  mode TEXT NOT NULL CHECK (mode IN ('reminder','autonomous_notify','autonomous_silent')),
  prompt TEXT, profile TEXT,
  outside INTEGER NOT NULL DEFAULT 0,         -- of what it says
  result_outside INTEGER NOT NULL DEFAULT 0,  -- of last_result and reason
  next_at TEXT, fired INTEGER NOT NULL DEFAULT 0,
  failures INTEGER NOT NULL DEFAULT 0,  -- in a row, of autonomous runs
  last_fired_at TEXT, last_result TEXT, reason TEXT,
  asked_run INTEGER REFERENCES runs(id), asked_message INTEGER, asked_call TEXT,
  created_at TEXT NOT NULL, ended_at TEXT,
  deleted_from TEXT,             -- the status that it had before it was deleted
  deleted_at TEXT,
  UNIQUE (asked_run, asked_message, asked_call));
CREATE INDEX tasks_due ON tasks(next_at) WHERE status = 'active' AND next_at IS NOT NULL;
CREATE INDEX tasks_active ON tasks(thread_id) WHERE status = 'active';
CREATE INDEX tasks_completed ON tasks(thread_id) WHERE status = 'completed';
CREATE TABLE workflows (
  id INTEGER PRIMARY KEY, thread_id INTEGER NOT NULL REFERENCES threads(id),  -- the chat thread it belongs to
  parent_run INTEGER REFERENCES runs(id),   -- NULL when a task started it
  task_id INTEGER REFERENCES tasks(id),
  status TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open','ended')),
  report_run INTEGER REFERENCES runs(id),   -- the run that was given the report
  dropped INTEGER NOT NULL DEFAULT 0,       -- its conversation was started over: no report, and nobody may name its workers
  created_at TEXT NOT NULL, ended_at TEXT);
CREATE INDEX workflows_open ON workflows(thread_id) WHERE status = 'open';
CREATE INDEX workflows_thread ON workflows(thread_id);
CREATE INDEX workflows_parent ON workflows(parent_run);
CREATE TABLE workers (
  run_id INTEGER PRIMARY KEY REFERENCES runs(id), workflow_id INTEGER NOT NULL REFERENCES workflows(id),
  parent_run INTEGER REFERENCES runs(id), asked_message INTEGER, asked_call TEXT,
  depth INTEGER NOT NULL CHECK (depth IN (1,2)), profile TEXT NOT NULL,
  objective TEXT NOT NULL, context TEXT, seconds INTEGER NOT NULL, extensions INTEGER NOT NULL DEFAULT 0,
  not_before TEXT, run_if_failed INTEGER NOT NULL DEFAULT 0, ready INTEGER NOT NULL DEFAULT 0,
  cancel INTEGER NOT NULL DEFAULT 0,   -- somebody asked for its end; the keeper carries it out
  UNIQUE (parent_run, asked_message, asked_call));
CREATE INDEX workers_workflow ON workers(workflow_id);
CREATE TABLE worker_needs (
  run_id INTEGER NOT NULL REFERENCES workers(run_id), needs INTEGER NOT NULL REFERENCES workers(run_id),
  PRIMARY KEY (run_id, needs));
CREATE TABLE thread_settings (
  thread_id INTEGER PRIMARY KEY REFERENCES threads(id), backend TEXT, language TEXT,
  lite INTEGER, inline_rounds INTEGER, plain_calls INTEGER);
