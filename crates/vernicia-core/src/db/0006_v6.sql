-- Schema version 6: the journal of the locked pictures gets the step 'deleting' (VLT-003). SQLite cannot change a CHECK, so
-- the two tables are made again. No released version wrote rows into them. With a row, the migration stops, and the
-- database stays as it is.

CREATE TABLE vault_stop (n INTEGER CONSTRAINT "a lock of pictures did not end" CHECK (n = 0)) STRICT;
INSERT INTO vault_stop SELECT count(*) FROM vault_op;
INSERT INTO vault_stop SELECT count(*) FROM vault_op_file;
DROP TABLE vault_stop;
DROP TABLE vault_op_file;
DROP TABLE vault_op;

-- One row for each item that a lock or an unlock for good moves now. The row goes at the end of the work.
CREATE TABLE vault_op (
    id INTEGER PRIMARY KEY,
    direction TEXT NOT NULL CHECK (direction IN ('lock', 'unlock')),
    -- The item in the library. Null: an unlock that did not write the rows of the item yet. No foreign key: the recovery
    -- checks the id.
    item_id INTEGER,
    -- The random id of the item in the store.
    store_id BLOB NOT NULL UNIQUE CHECK (length(store_id) = 16),
    -- The last step that completed. At 'planned' and 'verified', vernicia deleted no plain file. Only at 'deleting' can a
    -- plain file be gone because of the lock.
    step TEXT NOT NULL,
    -- One hash of the names and the bytes of all slot files together: at 'deleting' for a lock, from the start for an
    -- unlock. The recovery deletes a plain file only while it is the same. Null for an unlock: a slot file was not readable.
    slots_sha256 BLOB CHECK (length(slots_sha256) = 32),
    CHECK (direction = 'unlock' OR (slots_sha256 IS NOT NULL) = (step = 'deleting')),
    CHECK (CASE direction
        WHEN 'lock' THEN step IN ('planned', 'verified', 'deleting') AND item_id IS NOT NULL
        ELSE step IN ('planned', 'recorded') AND (step = 'recorded') = (item_id IS NOT NULL)
    END)
) STRICT;

-- One row for each store file of the item.
CREATE TABLE vault_op_file (
    op_id INTEGER NOT NULL REFERENCES vault_op (id) ON DELETE CASCADE,
    -- The end of the name of the store file: m is the metadata, t the thumbnail, a number a file of the item.
    part TEXT NOT NULL CHECK (part IN ('m', 't') OR part = CAST(CAST(part AS INTEGER) AS TEXT) AND part NOT GLOB '-*'),
    -- The path below the library folder, and the plain file. Null for the metadata and the thumbnail.
    rel_path BLOB CHECK (length(rel_path) BETWEEN 1 AND 4096),
    size INTEGER CHECK (size >= 0),
    sha256 BLOB CHECK (length(sha256) = 32),
    -- The encrypted file. Null until its size and its hash are known.
    store_size INTEGER CHECK (store_size > 0),
    store_sha256 BLOB CHECK (length(store_sha256) = 32),
    PRIMARY KEY (op_id, part),
    CHECK ((rel_path IS NULL) = (part IN ('m', 't'))),
    CHECK ((size IS NULL) = (rel_path IS NULL) AND (sha256 IS NULL) = (rel_path IS NULL)),
    CHECK ((store_size IS NULL) = (store_sha256 IS NULL))
) STRICT, WITHOUT ROWID;
