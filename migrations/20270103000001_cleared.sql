-- A judge has said that the task, as its text is now, does not do what a text from outside orders.
ALTER TABLE tasks ADD COLUMN cleared INTEGER NOT NULL DEFAULT 0 CHECK (cleared IN (0,1));
