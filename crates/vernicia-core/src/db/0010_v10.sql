-- Schema version 10: the pictures of the last imports as groups (EVT-030). Imports from before this version get no group.

-- One row for each import that added a picture. The import keeps the newest rows (`journal::GROUPS_MAX`).
CREATE TABLE import_group (
    -- The order of the groups: the clock can be wrong.
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    -- The start of the import in milliseconds.
    started_ts INTEGER NOT NULL
) STRICT;

-- A picture is in the group of the import that added it. No row tells about a picture that left: a lock and a delete take
-- the row, and an unlock gives a new item.
CREATE TABLE import_group_item (
    item_id INTEGER PRIMARY KEY REFERENCES item (id) ON DELETE CASCADE,
    group_id INTEGER NOT NULL REFERENCES import_group (id) ON DELETE CASCADE
) STRICT;
CREATE INDEX import_group_item_group ON import_group_item (group_id);

-- The last picture takes the group with it, so the time of the import goes too.
CREATE TRIGGER import_group_empty AFTER DELETE ON import_group_item
WHEN NOT EXISTS (SELECT 1 FROM import_group_item WHERE group_id = old.group_id)
BEGIN
    DELETE FROM import_group WHERE id = old.group_id;
END;

-- For the recovery of an import (IMP-011): the time of its group, null when it makes none, and the group, null before the
-- first picture. The group can be gone, so nothing trusts the id without the time.
ALTER TABLE import_job ADD COLUMN group_ts INTEGER;
ALTER TABLE import_job ADD COLUMN group_id INTEGER;
CREATE TRIGGER import_group_gone AFTER DELETE ON import_group
BEGIN
    UPDATE import_job SET group_id = NULL WHERE group_id = old.id;
END;

-- From this version, the end of an import deletes its job: nothing reads an ended one, and it has the time of the import.
DELETE FROM import_job WHERE ended_ts IS NOT NULL;
