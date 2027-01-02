-- What nobody knows yet of what dreams have written. `judged_at` without `useful`: it says nothing about the recipe.
CREATE INDEX dreamt_open ON dreamt(kind, item) WHERE judged_at IS NULL;
CREATE INDEX dreamt_judged ON dreamt(julianday(judged_at)) WHERE useful IS NOT NULL;
CREATE INDEX dreams_answered ON dreams(recipe_id, id) WHERE NOT is_away;
-- What counts of it. What two dreams were merged into does not once one of these has been counted.
CREATE VIEW judged_dreamt AS
  SELECT w.dream_id, w.useful, w.judged_at FROM dreamt w
  WHERE w.useful IS NOT NULL AND (w.kind <> 'memory' OR NOT EXISTS (
    SELECT 1 FROM merged_from f CROSS JOIN dreamt p ON p.kind = 'memory' AND p.item = f.part
    WHERE f.memory = w.item AND p.useful IS NOT NULL));
-- The runs that went well and relied on a memory, as far as loops count that.
CREATE VIEW good_uses AS
  SELECT e.item AS memory, r.id AS run_id, r.ended_at FROM known_effects e CROSS JOIN runs r ON r.id = e.run_id
  WHERE e.kind = 'memory' AND e.relied AND NOT e.misled AND e.verdict = 'met' AND r.ended_at IS NOT NULL
    AND NOT EXISTS (SELECT 1 FROM unlearned_runs WHERE run_id = r.id);
