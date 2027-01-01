-- The pairs of memories that a judge was asked about, the lower number first. The text of a memory never changes, so none
-- of them is asked about again.
CREATE TABLE asked_pairs (
  one INTEGER NOT NULL, other INTEGER NOT NULL,
  night TEXT,                    -- the last one in which it was asked about; nothing if that was by day
  tries INTEGER NOT NULL DEFAULT 0,
  done INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (one, other)) WITHOUT ROWID;
INSERT OR IGNORE INTO asked_pairs (one, other, done)
SELECT MIN(item, other), MAX(item, other), 1 FROM decisions WHERE about = 'pair' AND item IS NOT NULL AND other IS NOT NULL;
CREATE INDEX asked_pairs_night ON asked_pairs(night) WHERE night IS NOT NULL;
-- When a run has last found it by looking for it. Nobody has noted that until now, so for all of them it is now.
ALTER TABLE memories ADD COLUMN recalled_at TEXT;
UPDATE memories SET recalled_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now');
CREATE INDEX runs_by_end ON runs(julianday(ended_at)) WHERE ended_at IS NOT NULL;
CREATE INDEX tasks_thread ON tasks(thread_id);
