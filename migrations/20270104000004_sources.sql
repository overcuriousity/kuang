-- Whether something could have been left out of the prompt by chance, also if it was not. Only runs in which that was
-- possible can be compared. Of those from before nobody knows.
ALTER TABLE shown ADD COLUMN could_be_withheld INTEGER NOT NULL DEFAULT 0;
-- All that could be left out of what came from the same source was, by one draw for the source.
ALTER TABLE shown ADD COLUMN source_withheld INTEGER NOT NULL DEFAULT 0;
-- Things are left out by chance while this run works, so its prompt says that more may be known.
ALTER TABLE runs ADD COLUMN leaves_out INTEGER NOT NULL DEFAULT 0;
