-- To find the later runs of a conversation, and which of them began a new one. Only for queries that leave the notices out:
-- an index of all runs would be taken in place of the smaller ones.
CREATE INDEX runs_thread ON runs(thread_id, id) WHERE kind <> 'notice';
