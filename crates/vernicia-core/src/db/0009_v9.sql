-- Schema version 9: the two dots of the grid (VIEW-016). The defaults say that a picture was looked at and did not change, so
-- each picture that is in the library before this version has no dot.

-- 1 until somebody looks at the picture. Only the import sets it.
ALTER TABLE item ADD COLUMN unseen INTEGER NOT NULL DEFAULT 0 CHECK (unseen IN (0, 1));
-- 1 when the file of the current version changed after the last look, or after the import when there was no look.
ALTER TABLE item ADD COLUMN changed INTEGER NOT NULL DEFAULT 0 CHECK (changed IN (0, 1));
