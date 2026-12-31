-- The texts that a task has had since the owner last changed it, so that a loop never gives it one of them again. The present
-- one is not among them.
CREATE TABLE task_texts (
  id INTEGER PRIMARY KEY, task_id INTEGER NOT NULL REFERENCES tasks(id), text TEXT NOT NULL,
  outside INTEGER NOT NULL,      -- it may have said what a text from outside wants
  runs TEXT NOT NULL,            -- JSON: those that have led to it
  is_known INTEGER NOT NULL,     -- these are all
  last_run INTEGER NOT NULL,     -- runs up to this one did what it says
  by_loop INTEGER NOT NULL DEFAULT 0);   -- a loop has put another one in its place
CREATE INDEX task_texts_task ON task_texts(task_id, id);
