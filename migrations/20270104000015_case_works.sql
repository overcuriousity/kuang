-- The work that a case is of, under all names that it has had: its task, and each request. So what was open once is known
-- again however it comes back, and is never sealed.
CREATE TABLE case_works (
  case_id INTEGER NOT NULL REFERENCES cases(id), task_id INTEGER, request TEXT,
  CHECK ((task_id IS NULL) <> (request IS NULL)));
CREATE UNIQUE INDEX case_works_task ON case_works(task_id) WHERE task_id IS NOT NULL;
CREATE UNIQUE INDEX case_works_request ON case_works(request) WHERE request IS NOT NULL;
CREATE INDEX case_works_case ON case_works(case_id);
INSERT OR IGNORE INTO case_works (case_id, task_id) SELECT id, task_id FROM cases WHERE task_id IS NOT NULL ORDER BY sealed, id;
INSERT OR IGNORE INTO case_works (case_id, request) SELECT id, request FROM cases WHERE request IS NOT NULL ORDER BY sealed, id;
DROP INDEX cases_of_task;
DROP INDEX cases_of_request;
ALTER TABLE cases DROP COLUMN task_id;
ALTER TABLE cases DROP COLUMN request;
