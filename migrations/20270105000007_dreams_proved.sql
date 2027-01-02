-- How many dreams of a night have failed in a row, for whatever reason.
ALTER TABLE dream_nights ADD COLUMN failed INTEGER NOT NULL DEFAULT 0;
-- The later run that has proved a memory together with `run_id`: one answer of a judge can be wrong.
ALTER TABLE dreamt ADD COLUMN other_run_id INTEGER REFERENCES runs(id);
CREATE INDEX dreamt_proved_too ON dreamt(other_run_id) WHERE other_run_id IS NOT NULL;
-- By the merge itself, because the last change of its text can undo something else. An undoing can be undone too, so it is
-- after an odd number of them that the merge is.
DROP VIEW unmerged;
CREATE VIEW unmerged AS
  SELECT m.id AS memory FROM memories m WHERE m.state = 'deleted' AND EXISTS (
    SELECT 1 FROM changed w CROSS JOIN changes c ON c.id = w.change_id AND c.what = 'merged'
    WHERE w.kind = 'memory' AND w.item = m.id AND w.before IS NULL AND (
      WITH RECURSIVE later(id) AS (
        SELECT id FROM changes WHERE undoes = c.id
        UNION ALL SELECT n.id FROM later l CROSS JOIN changes n ON n.undoes = l.id)
      SELECT COUNT(*) % 2 FROM later));
