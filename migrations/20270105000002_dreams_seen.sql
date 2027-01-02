-- What a dream was shown beside that: `is_source` if the dream was made from it, or if it may say what a page wants.
ALTER TABLE dreamt_from ADD COLUMN is_source INTEGER NOT NULL DEFAULT 1;
-- It failed because no model was there, so the phase has still to have its turn.
ALTER TABLE dreams ADD COLUMN is_away INTEGER NOT NULL DEFAULT 0;
-- JSON: the recipes that had no material in this night. They are not drawn again.
ALTER TABLE dream_nights ADD COLUMN idle TEXT NOT NULL DEFAULT '[]';
-- Nothing looks for dreams by the night alone.
DROP INDEX dreams_night;
-- What each memory was merged from, also if that was undone since. In this order of the joins, or all changes are read.
CREATE VIEW merged_from AS
  SELECT made.item AS memory, part.item AS part FROM changed made
  CROSS JOIN changes c ON c.id = made.change_id AND c.what = 'merged'
  CROSS JOIN changed part ON part.change_id = c.id AND part.kind = 'memory' AND part.item <> made.item
  WHERE made.kind = 'memory' AND made.before IS NULL;
