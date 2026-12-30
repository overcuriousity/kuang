-- Each source keeps its own verdict on a run, and `runs.verdict` is that of the highest one.
CREATE TABLE verdicts (
  run_id INTEGER NOT NULL REFERENCES runs(id),
  source TEXT NOT NULL CHECK (source IN ('owner','code','follow_up','model')),
  verdict TEXT NOT NULL CHECK (verdict IN ('met','not_met','blocked')),
  judge TEXT,                    -- model and hash of the wording; NULL for owner and code
  message_id INTEGER REFERENCES messages(id),   -- the follow-up
  created_at TEXT NOT NULL, PRIMARY KEY (run_id, source)) WITHOUT ROWID;
CREATE INDEX verdicts_message ON verdicts(message_id) WHERE message_id IS NOT NULL;
ALTER TABLE runs ADD COLUMN verdict_source TEXT;
-- The one behind `backend` then. Nobody knows it of the checks from before.
ALTER TABLE checks ADD COLUMN model TEXT;

-- What the last check of the objective said, and what the owner said of that. One verdict can have both.
INSERT INTO verdicts (run_id, source, verdict, judge, created_at)
  SELECT r.id, 'model', c.answer,
         CASE c.judge WHEN 'decision' THEN c.decision_model || ' ' || c.wording END, c.created_at
  FROM runs r JOIN checks c ON c.id = (SELECT c.id FROM steps s JOIN checks c ON c.step_id = s.id
                                       WHERE s.run_id = r.id AND c.question = 'objective' ORDER BY s.seq DESC LIMIT 1)
  WHERE r.verdict = COALESCE(c.mark, c.answer) AND c.answer IN ('met','not_met','blocked');
INSERT INTO verdicts (run_id, source, verdict, created_at)
  SELECT r.id, 'owner', c.mark, COALESCE(c.marked_at, c.created_at)
  FROM runs r JOIN checks c ON c.id = (SELECT c.id FROM steps s JOIN checks c ON c.step_id = s.id
                                       WHERE s.run_id = r.id AND c.question = 'objective' ORDER BY s.seq DESC LIMIT 1)
  WHERE r.verdict = c.mark;
-- No judge was asked about anything but the objective of a worker, so all others are from the owner.
INSERT INTO verdicts (run_id, source, verdict, created_at)
  SELECT id, CASE kind WHEN 'worker' THEN 'model' ELSE 'owner' END, verdict, COALESCE(ended_at, created_at)
  FROM runs WHERE verdict <> 'unknown' AND id NOT IN (SELECT run_id FROM verdicts);
UPDATE runs SET verdict_source = CASE WHEN EXISTS (SELECT 1 FROM verdicts WHERE run_id = runs.id AND source = 'owner')
                                      THEN 'owner' ELSE 'model' END
  WHERE verdict <> 'unknown';

-- The reason of the judge belongs to its own verdict. Without any verdict it is the one why there is none.
DROP VIEW worker_reasons;
CREATE VIEW worker_reasons AS
  SELECT w.run_id, CASE WHEN r.verdict_source IS NULL
                          OR r.verdict = (SELECT verdict FROM verdicts WHERE run_id = w.run_id AND source = 'model')
                        THEN w.reason END AS reason
  FROM workers w JOIN runs r ON r.id = w.run_id;

ALTER TABLE shown ADD COLUMN withheld INTEGER NOT NULL DEFAULT 0;
CREATE TABLE effects (           -- what a run did with what it was shown
  run_id INTEGER NOT NULL REFERENCES runs(id), kind TEXT NOT NULL CHECK (kind IN ('memory','skill')),
  item INTEGER NOT NULL, relied INTEGER NOT NULL, misled INTEGER NOT NULL, judge TEXT NOT NULL,
  PRIMARY KEY (kind, item, run_id)) WITHOUT ROWID;
CREATE TABLE asked_runs (        -- so that nothing is asked twice, also when the answer was unusable
  run_id INTEGER NOT NULL REFERENCES runs(id), topic TEXT NOT NULL, tries INTEGER NOT NULL DEFAULT 0,
  done INTEGER NOT NULL DEFAULT 0, again_at TEXT,
  message_id INTEGER REFERENCES messages(id),   -- the follow-up that it is about
  asked_on TEXT,                 -- the UTC day on which the librarian last asked
  failed INTEGER NOT NULL DEFAULT 0,   -- a request about it has failed, so the judge is first asked whether it is there
  PRIMARY KEY (topic, run_id)) WITHOUT ROWID;
-- What is still to be asked, and how much was asked on a day, without reading what is done.
CREATE INDEX asked_runs_open ON asked_runs(topic, run_id) WHERE NOT done;
CREATE INDEX asked_runs_day ON asked_runs(topic, asked_on) WHERE asked_on IS NOT NULL;
CREATE INDEX asked_runs_message ON asked_runs(message_id) WHERE message_id IS NOT NULL;
-- Up to which message it is known what it follows. Those from before are not looked at. While `is_on` is not set, nobody is
-- to be asked, neither then nor later about what was then.
CREATE TABLE followed (last_message INTEGER NOT NULL, is_on INTEGER NOT NULL DEFAULT 1);
INSERT INTO followed (last_message) SELECT COALESCE(MAX(id), 0) FROM messages;
-- Those up to there that follow an answer whose run has not ended.
CREATE TABLE follows_open_run (message_id INTEGER PRIMARY KEY REFERENCES messages(id));
-- A chat run that has ended well waits to be asked whether its answer does what was asked for. One that was asked in its
-- check is there already.
CREATE TRIGGER runs_answered AFTER UPDATE OF status ON runs
  WHEN NEW.status = 'done' AND OLD.status <> 'done' AND NEW.kind = 'chat' AND (SELECT is_on FROM followed)
BEGIN INSERT OR IGNORE INTO asked_runs (run_id, topic) VALUES (NEW.id, 'answered'); END;
-- As what the messenger knows each message that Kuang has sent there, because a reaction names only that.
CREATE TABLE sent_parts (
  chat_id INTEGER NOT NULL REFERENCES chats(id), event TEXT NOT NULL,
  outbox_id INTEGER NOT NULL REFERENCES outbox(id), PRIMARY KEY (chat_id, event)) WITHOUT ROWID;
-- The thumbs of the owner that are there now. The newest one of a run is its verdict, until the owner says something else.
CREATE TABLE thumbs (
  received_id INTEGER PRIMARY KEY REFERENCES received(id), run_id INTEGER NOT NULL REFERENCES runs(id),
  event TEXT NOT NULL,           -- the message that it is at
  up INTEGER NOT NULL);
CREATE INDEX thumbs_run ON thumbs(run_id);
CREATE INDEX thumbs_event ON thumbs(event);
-- What the owner has said with a command or a mark, which counts again when no thumb is left. It deletes those before it.
CREATE TABLE owner_words (
  run_id INTEGER PRIMARY KEY REFERENCES runs(id), verdict TEXT NOT NULL, created_at TEXT NOT NULL);
INSERT INTO owner_words SELECT run_id, verdict, created_at FROM verdicts WHERE source = 'owner';
-- Reactions at what is not in `sent_parts`, while something is on its way to the chat that can turn out to be that.
CREATE TABLE early_reactions (
  received_id INTEGER PRIMARY KEY REFERENCES received(id), chat_id INTEGER NOT NULL REFERENCES chats(id),
  event TEXT NOT NULL, created_at TEXT NOT NULL);
CREATE INDEX early_reactions_chat ON early_reactions(chat_id, event);
CREATE TABLE judge_rates (
  judge TEXT NOT NULL, question TEXT NOT NULL, wording TEXT NOT NULL,
  good_accepted REAL NOT NULL, good REAL NOT NULL, bad_caught REAL NOT NULL, bad REAL NOT NULL,
  updated_at TEXT NOT NULL, PRIMARY KEY (judge, question, wording)) WITHOUT ROWID;
CREATE TABLE cases (
  id INTEGER PRIMARY KEY, run_id INTEGER UNIQUE REFERENCES runs(id), spec TEXT NOT NULL,   -- JSON of eval's Spec
  judged INTEGER NOT NULL,       -- no expectation held, so the judge decides by the objective
  sealed INTEGER NOT NULL, state TEXT NOT NULL CHECK (state IN ('active','dropped')), created_at TEXT NOT NULL);
CREATE TABLE nights (day TEXT PRIMARY KEY, job TEXT NOT NULL, ended_at TEXT);

-- A regulator changes what is learned, and tasks too. The views name both tables, so they are made anew with them.
DROP VIEW uncleared_versions;
DROP VIEW cleared_memories;
CREATE TABLE new_changes (
  id INTEGER PRIMARY KEY,
  what TEXT NOT NULL CHECK (what IN ('added','edited','merged','approved','rejected','deleted','restored','chosen','undone')),
  by TEXT NOT NULL CHECK (by IN ('owner','chat','worker','harvest','merge','draft','dream','import','update','judge','regulator')),
  run_id INTEGER REFERENCES runs(id), undoes INTEGER UNIQUE REFERENCES new_changes(id), created_at TEXT NOT NULL);
CREATE TABLE new_changed (       -- what one change did; the values are JSON
  change_id INTEGER NOT NULL REFERENCES new_changes(id),
  kind TEXT NOT NULL CHECK (kind IN ('memory','skill','version','task')), item INTEGER NOT NULL,
  before TEXT, after TEXT NOT NULL, PRIMARY KEY (change_id, kind, item)) WITHOUT ROWID;

INSERT INTO new_changes (id, what, by, run_id, undoes, created_at)
  SELECT id, what, by, run_id, undoes, created_at FROM changes ORDER BY id;
INSERT INTO new_changed (change_id, kind, item, before, after)
  SELECT change_id, kind, item, before, after FROM changed;

DROP TABLE changed;
DROP TABLE changes;
ALTER TABLE new_changes RENAME TO changes;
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

CREATE TABLE acts (              -- what a loop has done, and why
  id INTEGER PRIMARY KEY, loop TEXT NOT NULL, item INTEGER, act TEXT NOT NULL,
  measured TEXT NOT NULL,        -- JSON: counts, line, certainty
  change_id INTEGER REFERENCES changes(id), created_at TEXT NOT NULL);
CREATE INDEX acts_change ON acts(change_id) WHERE change_id IS NOT NULL;
