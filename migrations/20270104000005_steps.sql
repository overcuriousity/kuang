-- A step of a source is a change like any other, so the log has it and can undo it. SQLite can only widen the check by making
-- the table anew, and the views that read it with it.
DROP VIEW uncleared_versions;
DROP VIEW cleared_memories;
CREATE TABLE new_changed (       -- what one change did; the values are JSON
  change_id INTEGER NOT NULL REFERENCES changes(id),
  kind TEXT NOT NULL CHECK (kind IN ('memory','skill','version','task','source')), item INTEGER NOT NULL,
  before TEXT, after TEXT NOT NULL, PRIMARY KEY (change_id, kind, item)) WITHOUT ROWID;
INSERT INTO new_changed (change_id, kind, item, before, after) SELECT change_id, kind, item, before, after FROM changed;
DROP TABLE changed;
ALTER TABLE new_changed RENAME TO changed;
CREATE INDEX changed_item ON changed(kind, item, change_id);

-- The versions that may say what a text from outside wants: they have its mark, they are not the owner's, no judge has
-- said that it did not order them, and the owner has not approved them. What a judge has taken back is only in use again if
-- the owner has undone that, which clears it too.
CREATE VIEW uncleared_versions AS
  SELECT v.id FROM skill_versions v
  WHERE v.outside AND v.source <> 'owner'
    AND NOT EXISTS (SELECT 1 FROM decisions WHERE about = 'skill' AND item = v.id AND question = 'planted'
                      AND (answer = 'no' AND NOT left_out OR answer = 'yes' AND v.state <> 'rejected'))
    AND NOT EXISTS (SELECT 1 FROM changed x JOIN changes c ON c.id = x.change_id
                    WHERE x.kind = 'version' AND x.item = v.id AND c.by = 'owner'
                      AND c.what IN ('added','edited','approved')
                      AND NOT EXISTS (SELECT 1 FROM changes WHERE undoes = c.id));
-- The memories from outside of which that is known in the same way.
CREATE VIEW cleared_memories AS
  SELECT m.id FROM memories m
  WHERE EXISTS (SELECT 1 FROM decisions WHERE about = 'memory' AND item = m.id AND question = 'planted'
                  AND (answer = 'no' AND NOT left_out OR answer = 'yes' AND m.state <> 'rejected'))
     OR EXISTS (SELECT 1 FROM changed x JOIN changes c ON c.id = x.change_id
                WHERE x.kind = 'memory' AND x.item = m.id AND c.by = 'owner'
                  AND c.what IN ('added','edited','approved')
                  AND NOT EXISTS (SELECT 1 FROM changes WHERE undoes = c.id));

-- With a number, which the log needs. Only what was saved since the last step counts for the next one.
CREATE TABLE new_stricter (id INTEGER PRIMARY KEY, source TEXT NOT NULL UNIQUE, steps INTEGER NOT NULL, since TEXT);
INSERT INTO new_stricter (source, steps, since) SELECT source, steps, since FROM stricter ORDER BY source;
DROP TABLE stricter;
ALTER TABLE new_stricter RENAME TO stricter;
