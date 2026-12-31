-- Up to this run nobody was asked whether a skill was the reason for a failure, so none of them says how good a version is.
CREATE TABLE skill_runs_after (run INTEGER NOT NULL);
INSERT INTO skill_runs_after (run) SELECT COALESCE(MAX(id), 0) FROM runs;
