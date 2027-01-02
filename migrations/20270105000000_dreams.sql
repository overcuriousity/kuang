-- How Kuang dreams: each recipe is one way to do it, and what became of its dreams decides how often it is used.
CREATE TABLE recipes (
  id INTEGER PRIMARY KEY, phase TEXT NOT NULL CHECK (phase IN ('association','schema','prediction','what_if')),
  settings TEXT NOT NULL,        -- JSON
  prompt TEXT NOT NULL,          -- what stands in place of the task in the prompt of the phase; empty if nothing does
  parent INTEGER REFERENCES recipes(id),
  state TEXT NOT NULL CHECK (state IN ('active','replaced')), why TEXT NOT NULL, created_at TEXT NOT NULL);
-- Each has had its request.
CREATE TABLE dreams (
  id INTEGER PRIMARY KEY, recipe_id INTEGER NOT NULL REFERENCES recipes(id), night TEXT NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('done','nothing','failed')), backend TEXT,
  tokens INTEGER NOT NULL DEFAULT 0, created_at TEXT NOT NULL);
CREATE INDEX dreams_recipe ON dreams(recipe_id, night);
CREATE INDEX dreams_night ON dreams(night);
-- What a dream has written, and whether that was of use. NULL while nobody knows.
CREATE TABLE dreamt (
  dream_id INTEGER NOT NULL REFERENCES dreams(id), kind TEXT NOT NULL CHECK (kind IN ('memory','forecast','experiment')),
  item INTEGER NOT NULL, useful INTEGER, judged_at TEXT, PRIMARY KEY (kind, item)) WITHOUT ROWID;
CREATE INDEX dreamt_dream ON dreamt(dream_id);
CREATE TABLE dreamt_from (dream_id INTEGER NOT NULL REFERENCES dreams(id), memory_id INTEGER NOT NULL REFERENCES memories(id),
  PRIMARY KEY (memory_id, dream_id)) WITHOUT ROWID;
CREATE TABLE forecasts (
  id INTEGER PRIMARY KEY, form TEXT NOT NULL, text TEXT NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('checking','kept','dropped')), created_at TEXT NOT NULL);
CREATE TABLE forecast_days (
  forecast_id INTEGER NOT NULL REFERENCES forecasts(id), day TEXT NOT NULL, hit INTEGER NOT NULL,
  others_hit INTEGER NOT NULL, others INTEGER NOT NULL, PRIMARY KEY (forecast_id, day)) WITHOUT ROWID;
-- How far the dreaming of a night has come, so that a restart neither draws nor asks more than the night has.
CREATE TABLE dream_nights (
  night TEXT PRIMARY KEY,
  drawn TEXT,                    -- JSON: the recipes in their order; NULL if they are still to be drawn
  place INTEGER NOT NULL DEFAULT 0,        -- of the next one
  asked INTEGER NOT NULL DEFAULT 0,        -- it was asked already, and nothing is known of what came of that
  requests INTEGER NOT NULL DEFAULT 0,     -- also those that failed or were given up
  away INTEGER NOT NULL DEFAULT 0,         -- how often in a row nobody was there who could have answered
  why TEXT);                     -- why there were fewer dreams than there could have been

-- The log takes what this stage and the next one change by themselves. SQLite can only widen a check by making the table
-- anew. Each act names its change, which has to be there for as long as it does.
CREATE TABLE new_acts_changes (act INTEGER PRIMARY KEY, change_id INTEGER NOT NULL);
INSERT INTO new_acts_changes (act, change_id) SELECT id, change_id FROM acts WHERE change_id IS NOT NULL;
UPDATE acts SET change_id = NULL WHERE change_id IS NOT NULL;
DROP VIEW uncleared_versions;
DROP VIEW cleared_memories;
CREATE TABLE new_changes (
  id INTEGER PRIMARY KEY,
  what TEXT NOT NULL CHECK (what IN ('added','edited','merged','approved','rejected','deleted','restored','chosen','undone')),
  by TEXT NOT NULL CHECK (by IN ('owner','chat','worker','harvest','merge','draft','dream','import','update','judge','regulator')),
  run_id INTEGER REFERENCES runs(id), undoes INTEGER UNIQUE REFERENCES new_changes(id), created_at TEXT NOT NULL,
  contradiction INTEGER NOT NULL DEFAULT 0);
CREATE TABLE new_changed (       -- what one change did; the values are JSON
  change_id INTEGER NOT NULL REFERENCES new_changes(id),
  kind TEXT NOT NULL CHECK (kind IN ('memory','skill','version','task','source','threshold','recipe','forecast','goal','rule','setting','experiment')),
  item INTEGER NOT NULL, before TEXT, after TEXT NOT NULL, PRIMARY KEY (change_id, kind, item)) WITHOUT ROWID;
INSERT INTO new_changes (id, what, by, run_id, undoes, created_at, contradiction)
  SELECT id, what, by, run_id, undoes, created_at, contradiction FROM changes ORDER BY id;
INSERT INTO new_changed (change_id, kind, item, before, after) SELECT change_id, kind, item, before, after FROM changed;
DROP TABLE changed;
DROP TABLE changes;
ALTER TABLE new_changes RENAME TO changes;
ALTER TABLE new_changed RENAME TO changed;
CREATE INDEX changed_item ON changed(kind, item, change_id);
UPDATE acts SET change_id = (SELECT change_id FROM new_acts_changes WHERE act = acts.id)
  WHERE id IN (SELECT act FROM new_acts_changes);
DROP TABLE new_acts_changes;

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
