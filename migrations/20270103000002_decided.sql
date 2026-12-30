-- What a judge has said is looked for by what it was about, again and again.
CREATE INDEX decisions_about ON decisions (about, item, question);
-- There was no room to show the judge every text from outside, so its "no" to `planted` clears nothing.
ALTER TABLE decisions ADD COLUMN left_out INTEGER NOT NULL DEFAULT 0 CHECK (left_out IN (0,1));

-- About these a judge was asked by the librarian and has said nothing that can be used.
CREATE TABLE unanswered (
  about TEXT NOT NULL CHECK (about IN ('memory','skill','task')), item INTEGER NOT NULL,
  again_at TEXT NOT NULL, PRIMARY KEY (about, item)) WITHOUT ROWID;

-- A judge takes back what a text from outside has ordered, and the log says so.
CREATE TABLE new_changes (
  id INTEGER PRIMARY KEY,
  what TEXT NOT NULL CHECK (what IN ('added','edited','merged','approved','rejected','deleted','restored','chosen','undone')),
  by TEXT NOT NULL CHECK (by IN ('owner','chat','worker','harvest','merge','draft','dream','import','update','judge')),
  run_id INTEGER REFERENCES runs(id), undoes INTEGER UNIQUE REFERENCES new_changes(id), created_at TEXT NOT NULL);
CREATE TABLE new_changed (       -- what one change did; the values are JSON
  change_id INTEGER NOT NULL REFERENCES new_changes(id),
  kind TEXT NOT NULL CHECK (kind IN ('memory','skill','version')), item INTEGER NOT NULL,
  before TEXT, after TEXT NOT NULL, PRIMARY KEY (change_id, kind, item)) WITHOUT ROWID;

INSERT INTO new_changes (id, what, by, run_id, undoes, created_at)
  SELECT id, what, by, run_id, undoes, created_at FROM changes ORDER BY id;
INSERT INTO new_changed (change_id, kind, item, before, after)
  SELECT change_id, kind, item, before, after FROM changed;

DROP TABLE changed;
DROP TABLE changes;
ALTER TABLE new_changes RENAME TO changes;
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
