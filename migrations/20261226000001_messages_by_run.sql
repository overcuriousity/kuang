-- Pages show archived messages too, which the index of the active ones does not hold.
CREATE INDEX messages_run ON messages(run_id, id);
