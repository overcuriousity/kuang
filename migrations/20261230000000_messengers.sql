CREATE TABLE chats (
  id INTEGER PRIMARY KEY,
  channel TEXT NOT NULL CHECK (channel IN ('matrix','signal')),
  address TEXT NOT NULL,                 -- a room, 'user:<aci or number>' or 'group:<id>'
  kind TEXT NOT NULL CHECK (kind IN ('owner','guest','group')),
  thread_id INTEGER NOT NULL UNIQUE REFERENCES threads(id),
  told_message INTEGER NOT NULL DEFAULT 0,   -- up to here outbox has what is to be told
  told_run INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL, UNIQUE (channel, address, kind));
CREATE TABLE received (
  id INTEGER PRIMARY KEY, channel TEXT NOT NULL, event TEXT NOT NULL,   -- the messenger's own id
  chat_id INTEGER NOT NULL REFERENCES chats(id), sender TEXT NOT NULL,
  content TEXT NOT NULL,                 -- JSON of Arrived
  state TEXT NOT NULL CHECK (state IN ('new','done','declined')),
  tries INTEGER NOT NULL DEFAULT 0, next_at TEXT,
  heard TEXT,                            -- JSON of the texts of its recordings, until something is done with it
  message_id INTEGER REFERENCES messages(id), sent_at TEXT NOT NULL, created_at TEXT NOT NULL,
  UNIQUE (channel, event));
CREATE INDEX received_new ON received(chat_id, id) WHERE state = 'new';
-- For who has written last in a chat.
CREATE INDEX received_chat ON received(chat_id);
CREATE INDEX received_message ON received(message_id) WHERE message_id IS NOT NULL;
CREATE TABLE outbox (
  id INTEGER PRIMARY KEY, chat_id INTEGER NOT NULL REFERENCES chats(id),
  kind TEXT NOT NULL CHECK (kind IN ('answer','correction','doubt','approval','failure','reply','file')),
  item INTEGER,                          -- the message, step, run or file; NULL for the reply to a command
  content TEXT NOT NULL,                 -- JSON of Parcel, so that a retry sends the same
  state TEXT NOT NULL CHECK (state IN ('waiting','sending','sent','failed','discarded')),
  part INTEGER NOT NULL DEFAULT 0,       -- how many parts have gone
  tries INTEGER NOT NULL DEFAULT 0, next_at TEXT, error TEXT,
  created_at TEXT NOT NULL, ended_at TEXT, UNIQUE (chat_id, kind, item));
CREATE INDEX outbox_open ON outbox(chat_id, id) WHERE state IN ('waiting','sending');
CREATE INDEX outbox_failed ON outbox(id) WHERE state = 'failed';
CREATE TABLE channel_state (
  channel TEXT PRIMARY KEY, position TEXT,   -- Matrix: the sync token of what is saved
  verified TEXT NOT NULL DEFAULT '[]');      -- JSON of the owners who were ever verified there
CREATE TABLE files (
  id INTEGER PRIMARY KEY, thread_id INTEGER NOT NULL REFERENCES threads(id),
  message_id INTEGER REFERENCES messages(id), step_id INTEGER UNIQUE REFERENCES steps(id),
  name TEXT NOT NULL, mime TEXT NOT NULL, bytes INTEGER NOT NULL, sha256 TEXT NOT NULL,
  workspace_path TEXT, created_at TEXT NOT NULL);
CREATE INDEX files_message ON files(message_id);
ALTER TABLE threads ADD COLUMN alone INTEGER NOT NULL DEFAULT 0;   -- each run sees only its own messages
-- To find what has ended in a chat without reading the runs of all threads. Only those that have ended, or SQLite would
-- take it in the place of `runs_open` too, and look for the open run among all.
CREATE INDEX runs_ended ON runs(thread_id, id) WHERE ended_at IS NOT NULL;
