-- A model has failed with the pair before, so it is asked first whether it is there at all: the two may be what ends it.
ALTER TABLE asked_pairs ADD COLUMN failed INTEGER NOT NULL DEFAULT 0;
-- The last night in which that counted as a try. In the same one it is not asked about again.
ALTER TABLE asked_pairs ADD COLUMN failed_in TEXT;
-- Since when Kuang deletes what is too old. The first night is only made up some days after that.
CREATE TABLE cleaning (since TEXT NOT NULL);
INSERT INTO cleaning (since) VALUES (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'));
