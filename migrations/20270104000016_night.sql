-- What is no longer kept. The rows of runs stay, because verdicts, effects and counts refer to them.
-- When the steps of the run were deleted, with what a judge was shown of it and, of a worker, its conversation.
ALTER TABLE runs ADD COLUMN emptied_at TEXT;
-- Its checks were deleted too.
ALTER TABLE runs ADD COLUMN unchecked INTEGER NOT NULL DEFAULT 0;
CREATE INDEX runs_full ON runs(julianday(ended_at)) WHERE ended_at IS NOT NULL AND emptied_at IS NULL;
CREATE INDEX runs_emptied ON runs(julianday(ended_at)) WHERE emptied_at IS NOT NULL AND NOT unchecked;
-- Of what was deleted for good the row stays without its text. SQLite would give the number of the last row again, and what
-- the log, the runs and the counts say of it would then be said of something else.
ALTER TABLE memories ADD COLUMN purged_at TEXT;
ALTER TABLE skills ADD COLUMN purged_at TEXT;
ALTER TABLE tasks ADD COLUMN purged_at TEXT;
CREATE INDEX tasks_deleted ON tasks(julianday(deleted_at)) WHERE status = 'deleted' AND purged_at IS NULL;
CREATE INDEX memories_replaced ON memories(replaced_by) WHERE replaced_by IS NOT NULL;
-- By the time as a number, because two texts of the same second do not always compare as their times do.
CREATE INDEX received_old ON received(julianday(created_at)) WHERE state <> 'new';
CREATE INDEX received_newest ON received(chat_id, julianday(sent_at));
CREATE INDEX outbox_old ON outbox(julianday(COALESCE(ended_at, created_at))) WHERE state IN ('sent','failed','discarded');
CREATE INDEX files_old ON files(julianday(created_at));
CREATE INDEX files_content ON files(sha256);
CREATE INDEX files_in_workspace ON files(workspace_path) WHERE workspace_path IS NOT NULL;
-- Each row that goes is looked for in the tables that refer to it.
CREATE INDEX evidence_step ON evidence(step_id);
CREATE INDEX checks_evidence ON checks(evidence_id);
CREATE INDEX sent_parts_outbox ON sent_parts(outbox_id);
