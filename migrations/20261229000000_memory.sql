CREATE TABLE memories (
  id INTEGER PRIMARY KEY, content TEXT NOT NULL,
  sameness TEXT NOT NULL,                -- the content as valid.rs compares it: SQLite knows no lower case but that of English
  state TEXT NOT NULL CHECK (state IN ('waiting','active','replaced','rejected','deleted')),
  source TEXT NOT NULL CHECK (source IN ('owner','chat','worker','harvest','merge','dream','import')),
  stated INTEGER NOT NULL DEFAULT 0,     -- the owner said or wrote it
  outside INTEGER NOT NULL DEFAULT 0,    -- written with outside content in view
  replaced_by INTEGER REFERENCES memories(id),
  run_id INTEGER REFERENCES runs(id), asked_message INTEGER, asked_call TEXT, quote TEXT,
  compared INTEGER NOT NULL DEFAULT 0,   -- looked at for near duplicates
  tries INTEGER NOT NULL DEFAULT 0,      -- how often a model could not say how it and the nearest one relate
  again_at TEXT,                         -- of one that a model has failed with: not compared before
  created_at TEXT NOT NULL, UNIQUE (run_id, asked_message, asked_call));
CREATE INDEX memories_state ON memories(state, id);
CREATE INDEX memories_same ON memories(sameness, id);

CREATE TABLE skills (
  id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE COLLATE NOCASE,
  state TEXT NOT NULL CHECK (state IN ('active','deleted')),
  version_id INTEGER REFERENCES skill_versions(id),   -- the one in use; NULL while the first one waits
  created_at TEXT NOT NULL);
CREATE TABLE skill_versions (
  id INTEGER PRIMARY KEY, skill_id INTEGER NOT NULL REFERENCES skills(id), version INTEGER NOT NULL,
  summary TEXT NOT NULL, documentation TEXT NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('waiting','approved','rejected')),
  source TEXT NOT NULL CHECK (source IN ('owner','chat','worker','draft','import')),
  outside INTEGER NOT NULL DEFAULT 0,
  run_id INTEGER REFERENCES runs(id), asked_message INTEGER, asked_call TEXT,
  created_at TEXT NOT NULL, UNIQUE (skill_id, version), UNIQUE (run_id, asked_message, asked_call));
CREATE TABLE skill_reads (
  run_id INTEGER NOT NULL REFERENCES runs(id), version_id INTEGER NOT NULL REFERENCES skill_versions(id),
  PRIMARY KEY (version_id, run_id)) WITHOUT ROWID;
CREATE INDEX skill_reads_run ON skill_reads(run_id);

CREATE TABLE changes (
  id INTEGER PRIMARY KEY,
  what TEXT NOT NULL CHECK (what IN ('added','edited','merged','approved','rejected','deleted','restored','chosen','undone')),
  by TEXT NOT NULL CHECK (by IN ('owner','chat','worker','harvest','merge','draft','dream','import')),
  run_id INTEGER REFERENCES runs(id), undoes INTEGER UNIQUE REFERENCES changes(id), created_at TEXT NOT NULL);
CREATE TABLE changed (           -- what one change did; the values are JSON
  change_id INTEGER NOT NULL REFERENCES changes(id),
  kind TEXT NOT NULL CHECK (kind IN ('memory','skill','version')), item INTEGER NOT NULL,
  before TEXT, after TEXT NOT NULL, PRIMARY KEY (change_id, kind, item)) WITHOUT ROWID;
CREATE INDEX changed_item ON changed(kind, item, change_id);

CREATE TABLE shown (             -- what the prompt of a run was given
  run_id INTEGER NOT NULL REFERENCES runs(id), kind TEXT NOT NULL CHECK (kind IN ('memory','skill')),
  item INTEGER NOT NULL, place INTEGER NOT NULL,
  version_id INTEGER REFERENCES skill_versions(id), met INTEGER, not_met INTEGER,   -- of a skill, as they were then
  PRIMARY KEY (run_id, kind, item)) WITHOUT ROWID;
ALTER TABLE runs ADD COLUMN looked_up INTEGER NOT NULL DEFAULT 0;
CREATE INDEX runs_looked_up ON runs(thread_id, id) WHERE looked_up;

-- One for each kind, so that a word weighs what it weighs among its own. rowid = item. The text is what words.rs makes of it.
-- Marks are part of a word, because in Thai or Hindi they are its vowels.
CREATE VIRTUAL TABLE words_memories USING fts5(text, content='', contentless_delete=1,
  tokenize="unicode61 remove_diacritics 2 categories 'L* N* Co M*'");
CREATE VIRTUAL TABLE words_skills USING fts5(text, content='', contentless_delete=1,
  tokenize="unicode61 remove_diacritics 2 categories 'L* N* Co M*'");
CREATE VIRTUAL TABLE words_messages USING fts5(text, content='', contentless_delete=1,
  tokenize="unicode61 remove_diacritics 2 categories 'L* N* Co M*'");
CREATE VIRTUAL TABLE words_runs USING fts5(text, content='', contentless_delete=1,
  tokenize="unicode61 remove_diacritics 2 categories 'L* N* Co M*'");
CREATE TABLE vectors (
  kind TEXT NOT NULL CHECK (kind IN ('memory','skill','run')), item INTEGER NOT NULL,
  model TEXT NOT NULL, vector BLOB NOT NULL,   -- f32, little endian, of length 1
  PRIMARY KEY (kind, item)) WITHOUT ROWID;
CREATE INDEX vectors_of ON vectors(kind, model, item);   -- without it, looking for one that is missing reads all of them
CREATE TABLE index_state (
  one INTEGER PRIMARY KEY CHECK (one = 1), last_message INTEGER NOT NULL DEFAULT 0,
  owner TEXT);                             -- whose messages and runs are indexed; NULL before the first time
INSERT INTO index_state (one) VALUES (1);
-- The runs that may have to go into the index or out of it. A row for each change and not one for each run, so that a
-- change is not lost that comes while an earlier one is dealt with.
CREATE TABLE runs_to_index (id INTEGER PRIMARY KEY, run_id INTEGER NOT NULL REFERENCES runs(id));
-- A trigger, because a verdict is changed in many places. Whoever makes the table `runs` anew has to make it anew too.
CREATE TRIGGER runs_judged AFTER UPDATE OF verdict, status ON runs
  WHEN (NEW.verdict = 'met' AND NEW.status = 'done') <> (OLD.verdict = 'met' AND OLD.status = 'done')
BEGIN INSERT INTO runs_to_index (run_id) VALUES (NEW.id); END;

-- The stretches of a thread that were read, in the order of its runs and in each of its messages: a message queued behind
-- a run has a lower number than the answer of that run.
CREATE TABLE harvests (
  id INTEGER PRIMARY KEY, thread_id INTEGER NOT NULL REFERENCES threads(id),
  first_message INTEGER NOT NULL, last_message INTEGER NOT NULL,
  chars_read INTEGER,                      -- of the last message, when the rest of it is for the next stretch
  status TEXT NOT NULL CHECK (status IN ('trying','done','failed')),   -- one at most is `trying`, the newest
  tries INTEGER NOT NULL DEFAULT 0,        -- how often it was the fault of the stretch
  again_at TEXT,                           -- of one that is `trying`: not asked about before
  found INTEGER NOT NULL, saved INTEGER NOT NULL,
  error TEXT, backend TEXT, tokens INTEGER NOT NULL DEFAULT 0, created_at TEXT NOT NULL);
CREATE INDEX harvests_thread ON harvests(thread_id);
CREATE INDEX messages_spoken ON messages(thread_id, run_id, id) WHERE NOT hidden AND role <> 'tool';
-- The runs that a verdict says have done what they were for, with that: the objective of a worker, or the message that a
-- chat was sent. One that has only an attachment says nothing about it. Of a task it is what the task said then, without
-- what `objective` in firing.rs adds: how often it has run, and its last result, which can be from outside.
CREATE VIEW confirmed_runs AS
  SELECT id, username, ended_at, task_id,
         CASE WHEN task_id IS NULL OR instr(aim, char(10, 10) || 'This task has run ') = 0 THEN aim
              ELSE substr(aim, 1, instr(aim, char(10, 10) || 'This task has run ') - 1) END AS aim
  FROM (
    SELECT r.id, u.username, r.ended_at, CASE WHEN w.parent_run IS NULL THEN f.task_id END AS task_id,
           COALESCE(w.objective, (SELECT content FROM messages m WHERE m.run_id = r.id AND m.role = 'user' AND NOT m.hidden
                                  ORDER BY m.id LIMIT 1)) AS aim
    FROM runs r JOIN threads t ON t.id = r.thread_id JOIN oc_users u ON u.id = t.user_id
    LEFT JOIN workers w ON w.run_id = r.id LEFT JOIN workflows f ON f.id = w.workflow_id
    WHERE r.verdict = 'met' AND r.status = 'done' AND r.kind IN ('chat','worker'))
  WHERE aim IS NOT NULL AND ltrim(aim, char(10) || ' ') NOT LIKE '<outside source="attachment">%';
-- By the time as a number, because two texts of the same second do not always compare as their times do.
CREATE INDEX runs_confirmed ON runs(julianday(ended_at)) WHERE verdict = 'met' AND status = 'done';

-- What was made of several runs that were alike.
CREATE TABLE drafts (
  id INTEGER PRIMARY KEY, status TEXT NOT NULL CHECK (status IN ('trying','done','nothing','failed')),
  version_id INTEGER REFERENCES skill_versions(id), backend TEXT, tokens INTEGER NOT NULL DEFAULT 0,
  tries INTEGER NOT NULL DEFAULT 0,        -- how often it was the fault of the runs
  again_at TEXT,                           -- of one that is `trying`: not asked about before
  created_at TEXT NOT NULL);
-- Each run is in one at most, so that nothing is made of it twice.
CREATE TABLE draft_runs (run_id INTEGER PRIMARY KEY REFERENCES runs(id), draft_id INTEGER NOT NULL REFERENCES drafts(id));
CREATE INDEX draft_runs_draft ON draft_runs(draft_id);
