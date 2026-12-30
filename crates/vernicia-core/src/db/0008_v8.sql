-- Schema version 8: the files of the items in the trash of the desktop (LIB-012). It changes no row. An item with a trash
-- mark and no row here has its files in the numbered folders of the older versions.

-- One row for each file that vernicia moved to a trash. The row comes before the move, and it goes with the mark of the item.
-- An item out of the trash has a row only for a file that did not come back.
CREATE TABLE trash_file (
    id INTEGER PRIMARY KEY,
    item_id INTEGER NOT NULL REFERENCES item (id) ON DELETE CASCADE,
    -- The path below the library folder: the path of a file or a sidecar of the item.
    rel_path BLOB NOT NULL CHECK (length(rel_path) BETWEEN 1 AND 4096),
    -- 0 the trash in the data folder of the user, 1 the trash of the drive, 2 the own trash in the library folder.
    place INTEGER NOT NULL CHECK (place IN (0, 1, 2)),
    -- The name in the trash.
    name BLOB NOT NULL CHECK (length(name) BETWEEN 1 AND 255),
    -- The first path as the info file has it.
    first_path BLOB NOT NULL CHECK (length(first_path) BETWEEN 1 AND 4096),
    -- The birth time of the folder `files` of the trash in nanoseconds. Null when the file system has none.
    folder INTEGER,
    -- The size and the modification time (nanoseconds) of the file at the move.
    size INTEGER NOT NULL CHECK (size >= 0),
    mtime INTEGER NOT NULL,
    -- 1 until all files of the item are in the trash.
    moving INTEGER NOT NULL CHECK (moving IN (0, 1)),
    UNIQUE (item_id, rel_path)
) STRICT;
