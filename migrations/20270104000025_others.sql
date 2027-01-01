-- What a judge has said of all other memories, the newest first: that shows how often it says yes by error.
CREATE INDEX effects_misled ON effects(judge_2, run_id, item, misled) WHERE kind = 'memory';
