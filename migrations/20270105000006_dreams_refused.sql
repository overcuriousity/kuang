-- An answer with nothing in it is a fair one: there is often nothing to find. One of which no part could be used is not.
ALTER TABLE dreams ADD COLUMN is_refused INTEGER NOT NULL DEFAULT 0;
-- The run by which a memory was of use. When that is taken back, nobody knows any more.
ALTER TABLE dreamt ADD COLUMN run_id INTEGER REFERENCES runs(id);
CREATE INDEX dreamt_proved ON dreamt(run_id) WHERE run_id IS NOT NULL;
-- They can still turn out to be of use, once the owner has brought them back.
CREATE INDEX dreamt_useless ON dreamt(kind, item) WHERE judged_at IS NOT NULL AND useful IS NOT 1;
-- What two dreams were merged into also counts for nothing once that is undone: then the two count again.
CREATE VIEW unmerged AS
  SELECT m.id AS memory FROM memories m WHERE m.state = 'deleted' AND EXISTS (SELECT 1 FROM merged_from WHERE memory = m.id)
    AND (SELECT what FROM changes WHERE id = (
      SELECT MAX(change_id) FROM changed WHERE kind = 'memory' AND item = m.id)) = 'undone';
DROP VIEW judged_dreamt;
CREATE VIEW judged_dreamt AS
  SELECT w.dream_id, w.useful, w.judged_at FROM dreamt w
  WHERE w.useful IS NOT NULL AND (w.kind <> 'memory' OR NOT EXISTS (
    SELECT 1 FROM merged_from f LEFT JOIN dreamt p ON p.kind = 'memory' AND p.item = f.part
    WHERE f.memory = w.item AND (p.useful IS NOT NULL OR EXISTS (SELECT 1 FROM unmerged WHERE memory = f.memory))));
