-- When the owner has last said it. A conversation can be read long after that. Nothing if that was when it was saved.
ALTER TABLE memories ADD COLUMN said_at TEXT;
UPDATE memories SET said_at = (SELECT created_at FROM runs WHERE id = run_id) WHERE run_id IS NOT NULL;
-- What a merge has made was said when the last of its parts was. With a table and in this order of the joins, or each memory
-- would go through all that the others are made of.
CREATE TABLE said_from (memory INTEGER NOT NULL, item INTEGER NOT NULL, PRIMARY KEY (memory, item)) WITHOUT ROWID;
WITH RECURSIVE origin(memory, item) AS (
  SELECT id, id FROM memories WHERE source = 'merge'
  UNION
  SELECT o.memory, part.item FROM origin o
  CROSS JOIN changed made ON made.kind = 'memory' AND made.item = o.item AND made.before IS NULL
  CROSS JOIN changes c ON c.id = made.change_id AND c.what = 'merged'
  CROSS JOIN changed part ON part.change_id = c.id AND part.kind = 'memory' AND part.item <> o.item)
INSERT INTO said_from (memory, item) SELECT memory, item FROM origin;
UPDATE memories SET said_at = (
  SELECT COALESCE(p.said_at, p.created_at) FROM said_from o JOIN memories p ON p.id = o.item
  WHERE o.memory = memories.id AND p.source <> 'merge' ORDER BY julianday(COALESCE(p.said_at, p.created_at)) DESC LIMIT 1)
WHERE source = 'merge';
DROP TABLE said_from;
-- In how many nights nobody has answered about the pair, although a judge was asked, and the last one of them.
ALTER TABLE asked_pairs ADD COLUMN unanswered INTEGER NOT NULL DEFAULT 0;
ALTER TABLE asked_pairs ADD COLUMN unanswered_in TEXT;
