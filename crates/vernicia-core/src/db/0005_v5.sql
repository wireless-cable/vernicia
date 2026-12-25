-- Schema version 5: the journal and the clean list of the locked pictures (VLT-003, VLT-030). The migration changes no
-- row of an item.

-- One row for each item that a lock or an unlock for good moves now. The row goes at the end of the work.
CREATE TABLE vault_op (
    id INTEGER PRIMARY KEY,
    direction TEXT NOT NULL CHECK (direction IN ('lock', 'unlock')),
    -- The item in the library. Null: an unlock that did not write the rows of the item yet. No foreign key: the recovery
    -- checks the id.
    item_id INTEGER,
    -- The random id of the item in the store.
    store_id BLOB NOT NULL UNIQUE CHECK (length(store_id) = 16),
    -- The last step that completed.
    step TEXT NOT NULL,
    CHECK (CASE direction
        WHEN 'lock' THEN step IN ('planned', 'verified') AND item_id IS NOT NULL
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

-- The hash of each file whose rows the backups can still have. It is empty after the clean of the backups.
CREATE TABLE vault_clean (
    sha256 BLOB PRIMARY KEY CHECK (length(sha256) = 32)
) STRICT, WITHOUT ROWID;
