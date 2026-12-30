-- Schema version 7: a table for a message of the locked pictures (VLT-003). It changes no row.

-- One row for each file that another program changed while vernicia moved its picture into a lock. The file stays readable
-- in the library folder. The row comes in the transaction that ends the row in vault_op, and it goes when the user saw the
-- message. It has nothing else of the picture.
CREATE TABLE vault_stay (
    id INTEGER PRIMARY KEY,
    -- The path below the library folder.
    rel_path BLOB NOT NULL CHECK (length(rel_path) BETWEEN 1 AND 4096)
) STRICT;
