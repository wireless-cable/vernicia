-- Schema version 2: the kind of an import journal row, the frame values of LIB-015, and burst sets (LIB-046).
-- Version 1 stays as it is. Each new column has a default, so a version 1 row is valid after the change.

-- IMP-011: the kind of a journal row and its parent. The recovery reads them from these columns, never from the temp
-- name. A sidecar names the journal row of its file in the same job. A version names the item of its stack (IMP-018).
-- No foreign key: the recovery checks each parent itself and refuses a row whose parent is not there.
ALTER TABLE import_op ADD COLUMN kind TEXT NOT NULL DEFAULT 'file' CHECK (kind IN ('file', 'sidecar', 'version'));
ALTER TABLE import_op ADD COLUMN file_op INTEGER CHECK ((file_op IS NOT NULL) = (kind = 'sidecar'));
ALTER TABLE import_op ADD COLUMN stack_item INTEGER CHECK ((stack_item IS NOT NULL) = (kind = 'version'));
-- The size of the file in bytes. The recovery refuses a file of another size before it reads it. Null in a row of
-- version 1.
ALTER TABLE import_op ADD COLUMN size INTEGER CHECK (size >= 0);

-- LIB-015 rule 3 compares these values: a recompressed copy keeps them, two frames of a burst do not share them.
-- The milliseconds of the capture time.
ALTER TABLE item ADD COLUMN subsec_ms INTEGER CHECK (subsec_ms BETWEEN 0 AND 999);
-- The sequence number of the camera.
ALTER TABLE item ADD COLUMN seq_no INTEGER CHECK (seq_no BETWEEN 0 AND 4294967295);
-- The burst identifier of the camera, for example the Apple BurstUUID. At most 64 bytes.
ALTER TABLE item ADD COLUMN camera_burst TEXT CHECK (length(CAST(camera_burst AS BLOB)) BETWEEN 1 AND 64);

-- LIB-046: the frames of one burst are one set. The grid shows the cover only. A change of the cover is one UPDATE
-- of `cover_id`: the trigger `burst_cover_change` sets `item.burst_frame` of each frame.
CREATE TABLE burst (
    id INTEGER PRIMARY KEY,
    cover_id INTEGER NOT NULL REFERENCES item (id)
) STRICT;
-- The foreign key check of an item delete looks up the burst by this column.
CREATE INDEX burst_cover ON burst (cover_id);
ALTER TABLE item ADD COLUMN burst_id INTEGER REFERENCES burst (id) ON DELETE SET NULL;
-- 1 for a frame of a burst that is not its cover: the grid does not show it. The triggers below set it. It is not
-- `hidden`, which is the hide mark of the owner.
ALTER TABLE item ADD COLUMN burst_frame INTEGER NOT NULL DEFAULT 0 CHECK (burst_frame IN (0, 1));
CREATE INDEX item_burst ON item (burst_id);

-- The grid: `WHERE trashed_at IS NULL AND hidden = 0 AND burst_frame = 0 ORDER BY capture_ts DESC, id`. One item for
-- each burst: its cover.
DROP INDEX item_grid;
CREATE INDEX item_grid ON item (capture_ts DESC, id) WHERE trashed_at IS NULL AND hidden = 0 AND burst_frame = 0;

-- The capture order of the frames of a set: `capture_ts`, the milliseconds, the sequence number and the id. The
-- import code has the same order (`group::Shot::order`); a change of one needs the same change of the other.
-- The frames of each set out of the trash in capture order: the count and the cover move below read this index, so
-- a trash or a delete of a frame is a constant amount of work, also for a statement that trashes a whole set.
CREATE INDEX item_burst_order ON item (burst_id, capture_ts, coalesce(subsec_ms, 0), coalesce(seq_no, 0), id)
WHERE trashed_at IS NULL AND burst_id IS NOT NULL;
-- The import finds the library frames with the same burst identifier of the camera.
CREATE INDEX item_camera_burst ON item (camera_burst) WHERE camera_burst IS NOT NULL;

-- The cover of a set is always a frame of it out of the trash. A new set gets a cover in no set: the import then
-- adds it and the other frames.
CREATE TRIGGER burst_insert_check BEFORE INSERT ON burst
WHEN NOT EXISTS (SELECT 1 FROM item WHERE id = new.cover_id AND burst_id IS NULL AND trashed_at IS NULL)
BEGIN
    SELECT RAISE(ABORT, 'the cover of a new burst must be an item in no burst and out of the trash');
END;
CREATE TRIGGER burst_cover_check BEFORE UPDATE OF cover_id ON burst
WHEN NOT EXISTS (SELECT 1 FROM item WHERE id = new.cover_id AND burst_id = new.id AND trashed_at IS NULL)
BEGIN
    SELECT RAISE(ABORT, 'the cover of a burst must be a frame of it out of the trash');
END;
-- Only the old and the new cover change their mark.
CREATE TRIGGER burst_cover_change AFTER UPDATE OF cover_id ON burst
BEGIN
    UPDATE item SET burst_frame = (id IS NOT new.cover_id)
    WHERE id IN (old.cover_id, new.cover_id) AND burst_id = new.id;
END;
-- The cover cannot leave its set: a delete of the `burst` row dissolves the set first.
CREATE TRIGGER item_burst_check BEFORE UPDATE OF burst_id ON item
WHEN old.burst_id IS NOT NULL AND new.burst_id IS NOT old.burst_id
    AND EXISTS (SELECT 1 FROM burst WHERE id = old.burst_id AND cover_id = old.id)
BEGIN
    SELECT RAISE(ABORT, 'the cover of a burst cannot leave it');
END;
CREATE TRIGGER item_burst_change AFTER UPDATE OF burst_id ON item
BEGIN
    UPDATE item SET burst_frame = (new.burst_id IS NOT NULL
                                   AND new.id IS NOT (SELECT cover_id FROM burst WHERE id = new.burst_id))
    WHERE id = new.id;
END;
CREATE TRIGGER item_burst_insert AFTER INSERT ON item WHEN new.burst_id IS NOT NULL
BEGIN
    UPDATE item SET burst_frame = (new.id IS NOT (SELECT cover_id FROM burst WHERE id = new.burst_id))
    WHERE id = new.id;
END;

-- A trash or a delete of a frame keeps the set valid. A set with less than two frames out of the trash dissolves:
-- the delete of its `burst` row takes each frame out of it (ON DELETE SET NULL). When the cover goes, the next frame
-- in capture order becomes the cover, else the first. A restored frame is in its set again, and not its cover.
CREATE TRIGGER item_burst_trash AFTER UPDATE OF trashed_at ON item
WHEN new.burst_id IS NOT NULL AND new.trashed_at IS NOT NULL AND old.trashed_at IS NULL
BEGIN
    DELETE FROM burst WHERE id = new.burst_id
        AND (SELECT count(*) FROM (SELECT 1 FROM item INDEXED BY item_burst_order
            WHERE burst_id = new.burst_id AND trashed_at IS NULL LIMIT 2))
            < 2;
    UPDATE burst SET cover_id = coalesce(
        (SELECT id FROM item WHERE burst_id = new.burst_id AND trashed_at IS NULL
             AND (capture_ts, coalesce(subsec_ms, 0), coalesce(seq_no, 0), id)
                 > (new.capture_ts, coalesce(new.subsec_ms, 0), coalesce(new.seq_no, 0), new.id)
             ORDER BY capture_ts, coalesce(subsec_ms, 0), coalesce(seq_no, 0), id LIMIT 1),
        (SELECT id FROM item WHERE burst_id = new.burst_id AND trashed_at IS NULL
             ORDER BY capture_ts, coalesce(subsec_ms, 0), coalesce(seq_no, 0), id LIMIT 1))
    WHERE id = new.burst_id AND cover_id = new.id;
END;
-- A delete also dissolves a set whose cover is the deleted item and that it is not a frame of: only a database that
-- another program wrote has such a set.
CREATE TRIGGER item_burst_delete AFTER DELETE ON item
BEGIN
    DELETE FROM burst WHERE cover_id = old.id AND id IS NOT old.burst_id;
    DELETE FROM burst WHERE id = old.burst_id
        AND (SELECT count(*) FROM (SELECT 1 FROM item INDEXED BY item_burst_order
            WHERE burst_id = old.burst_id AND trashed_at IS NULL LIMIT 2))
            < 2;
    UPDATE burst SET cover_id = coalesce(
        (SELECT id FROM item WHERE burst_id = old.burst_id AND trashed_at IS NULL
             AND (capture_ts, coalesce(subsec_ms, 0), coalesce(seq_no, 0), id)
                 > (old.capture_ts, coalesce(old.subsec_ms, 0), coalesce(old.seq_no, 0), old.id)
             ORDER BY capture_ts, coalesce(subsec_ms, 0), coalesce(seq_no, 0), id LIMIT 1),
        (SELECT id FROM item WHERE burst_id = old.burst_id AND trashed_at IS NULL
             ORDER BY capture_ts, coalesce(subsec_ms, 0), coalesce(seq_no, 0), id LIMIT 1))
    WHERE id = old.burst_id AND cover_id = old.id;
END;
