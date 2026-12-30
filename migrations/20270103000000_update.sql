-- What waited for the owner's approval is put in use once, and the log says that the update did it.
CREATE TABLE new_changes (
  id INTEGER PRIMARY KEY,
  what TEXT NOT NULL CHECK (what IN ('added','edited','merged','approved','rejected','deleted','restored','chosen','undone')),
  by TEXT NOT NULL CHECK (by IN ('owner','chat','worker','harvest','merge','draft','dream','import','update')),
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
