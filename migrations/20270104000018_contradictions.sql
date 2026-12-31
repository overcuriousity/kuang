-- One memory has taken the place of another because the two cannot both be true, and not because it says all of it. Such a
-- change is a merge like any other.
ALTER TABLE changes ADD COLUMN contradiction INTEGER NOT NULL DEFAULT 0;
