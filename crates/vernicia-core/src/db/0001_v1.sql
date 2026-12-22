-- Schema version 1. A later migration adds tables, columns, indexes and triggers. It never rewrites this file.
--
-- Units: each `*_ts` column is Unix time in milliseconds, except `item.capture_ts`. `item.capture_ts` is in
-- seconds: the capture wall clock read as UTC. `item.day` is the day number of `capture_ts` since 1970-01-01.
-- A bool column holds 0 or 1. A sha256 is 32 bytes. A path is the raw bytes of the name relative to the library
-- folder (L10N-004).
--
-- Each enum column of a closed set has a CHECK. SQLite cannot change a CHECK in place, so an open set (history
-- field and origin, AI task) has no CHECK.
--
-- A `> 0` CHECK refuses 0. The import writes NULL for a value of 0 (for example an EXIF ISO of 0).

-- 'VERN'. The open refuses a database with another value.
PRAGMA application_id = 1447383630;

CREATE TABLE camera (
    id INTEGER PRIMARY KEY,
    make TEXT NOT NULL DEFAULT '',
    model TEXT NOT NULL,
    UNIQUE (make, model)
) STRICT;

CREATE TABLE lens (
    id INTEGER PRIMARY KEY,
    make TEXT NOT NULL DEFAULT '',
    model TEXT NOT NULL,
    UNIQUE (make, model)
) STRICT;

CREATE TABLE trip (
    id INTEGER PRIMARY KEY,
    name TEXT,
    source TEXT NOT NULL CHECK (source IN ('auto', 'shotwell', 'owner')),
    locked INTEGER NOT NULL DEFAULT 0 CHECK (locked IN (0, 1)),
    start_ts INTEGER,
    end_ts INTEGER,
    centre_lat REAL CHECK (centre_lat BETWEEN -90 AND 90),
    centre_lon REAL CHECK (centre_lon BETWEEN -180 AND 180)
) STRICT;

CREATE TABLE event (
    id INTEGER PRIMARY KEY,
    name TEXT,
    source TEXT NOT NULL CHECK (source IN ('auto', 'shotwell', 'owner')),
    locked INTEGER NOT NULL DEFAULT 0 CHECK (locked IN (0, 1)),
    start_ts INTEGER,
    end_ts INTEGER,
    centre_lat REAL CHECK (centre_lat BETWEEN -90 AND 90),
    centre_lon REAL CHECK (centre_lon BETWEEN -180 AND 180),
    trip_id INTEGER REFERENCES trip (id) ON DELETE SET NULL
) STRICT;
CREATE INDEX event_trip ON event (trip_id);

-- AUTOINCREMENT: an id is never used again, so the history of a deleted item never points to a new item.
CREATE TABLE item (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    kind TEXT NOT NULL CHECK (kind IN ('photo', 'video')),
    -- Never null: an item with no known capture time gets the file time and date_known 0, so the grid can place it.
    capture_ts INTEGER NOT NULL,
    date_known INTEGER NOT NULL CHECK (date_known IN (0, 1)),
    day INTEGER NOT NULL,
    current_version_id INTEGER REFERENCES version (id) ON DELETE SET NULL DEFERRABLE INITIALLY DEFERRED,
    title TEXT,
    description TEXT,
    rating INTEGER NOT NULL DEFAULT 0 CHECK (rating BETWEEN 0 AND 5),
    favourite INTEGER NOT NULL DEFAULT 0 CHECK (favourite IN (0, 1)),
    hidden INTEGER NOT NULL DEFAULT 0 CHECK (hidden IN (0, 1)),
    trashed_at INTEGER,
    event_id INTEGER REFERENCES event (id) ON DELETE SET NULL,
    lat REAL CHECK (lat BETWEEN -90 AND 90),
    lon REAL CHECK (lon BETWEEN -180 AND 180),
    class TEXT CHECK (class IN ('camera_photo', 'screenshot', 'graphic', 'document', 'messenger', 'other')),
    class_conf REAL CHECK (class_conf BETWEEN 0 AND 1),
    class_source TEXT CHECK (class_source IN ('rule', 'model', 'owner')),
    width INTEGER CHECK (width > 0),
    height INTEGER CHECK (height > 0),
    -- Seconds, for a video.
    duration REAL CHECK (duration >= 0),
    camera_id INTEGER REFERENCES camera (id) ON DELETE SET NULL,
    lens_id INTEGER REFERENCES lens (id) ON DELETE SET NULL,
    -- Seconds.
    exposure_time REAL CHECK (exposure_time > 0),
    f_number REAL CHECK (f_number > 0),
    iso INTEGER CHECK (iso > 0),
    -- Millimetres.
    focal_length REAL CHECK (focal_length > 0),
    CHECK ((lat IS NULL) = (lon IS NULL)),
    CHECK ((class IS NULL) = (class_source IS NULL))
) STRICT;
-- The duplicate check of LIB-015, over all items.
CREATE INDEX item_capture ON item (capture_ts DESC, id);
-- The grid: `WHERE trashed_at IS NULL AND hidden = 0 ORDER BY capture_ts DESC, id`.
CREATE INDEX item_grid ON item (capture_ts DESC, id) WHERE trashed_at IS NULL AND hidden = 0;
CREATE INDEX item_trashed ON item (trashed_at) WHERE trashed_at IS NOT NULL;
CREATE INDEX item_camera ON item (camera_id);
CREATE INDEX item_lens ON item (lens_id);
CREATE INDEX item_day ON item (day);
CREATE INDEX item_event ON item (event_id, capture_ts);
CREATE INDEX item_rating ON item (rating) WHERE rating > 0;
CREATE INDEX item_class ON item (class) WHERE class IS NOT NULL;
-- The foreign key action of a version delete looks up the item by this column.
CREATE INDEX item_current_version ON item (current_version_id);

CREATE TABLE file (
    id INTEGER PRIMARY KEY,
    rel_path BLOB NOT NULL UNIQUE,
    -- The file name as lossy UTF-8, for search.
    name TEXT NOT NULL,
    size INTEGER NOT NULL CHECK (size >= 0),
    -- Nanoseconds.
    mtime INTEGER NOT NULL,
    sha256 BLOB NOT NULL CHECK (length(sha256) = 32),
    -- The decoder name, for example jpeg, heif or dng. An open set, so no CHECK.
    format TEXT NOT NULL,
    state TEXT NOT NULL DEFAULT 'ok' CHECK (state IN ('ok', 'missing', 'failed', 'preview_only')),
    fail_reason TEXT CHECK (fail_reason IS NULL OR state = 'failed'),
    -- The 64-bit perceptual hash as a signed integer. Null when the helper gave none.
    phash INTEGER
) STRICT;
CREATE INDEX file_sha256 ON file (sha256);

CREATE TABLE version (
    id INTEGER PRIMARY KEY,
    item_id INTEGER NOT NULL REFERENCES item (id) ON DELETE CASCADE,
    -- 0 is the original.
    seq INTEGER NOT NULL CHECK (seq >= 0),
    file_id INTEGER NOT NULL REFERENCES file (id),
    created_ts INTEGER NOT NULL,
    UNIQUE (item_id, seq)
) STRICT;
CREATE INDEX version_file ON version (file_id);

-- A file that no version uses goes with its last version. Then only imported_hash keeps its hash, and a new import
-- of the same bytes is "deleted before" (LIB-016). A sidecar of the file becomes an orphan (file_id null).
CREATE TRIGGER version_file_cleanup AFTER DELETE ON version
WHEN NOT EXISTS (SELECT 1 FROM version WHERE file_id = old.file_id)
BEGIN
    DELETE FROM file WHERE id = old.file_id;
END;
-- The same when a version gets another file. INSERT OR REPLACE fires the delete trigger with recursive_triggers=ON,
-- which each connection sets.
CREATE TRIGGER version_file_change AFTER UPDATE OF file_id ON version
WHEN old.file_id IS NOT new.file_id AND NOT EXISTS (SELECT 1 FROM version WHERE file_id = old.file_id)
BEGIN
    DELETE FROM file WHERE id = old.file_id;
END;

-- One row for each content hash that an import added (LIB-016). A delete of the item keeps the row.
CREATE TABLE imported_hash (
    sha256 BLOB PRIMARY KEY CHECK (length(sha256) = 32),
    first_import_ts INTEGER NOT NULL,
    item_id INTEGER REFERENCES item (id) ON DELETE SET NULL
) STRICT, WITHOUT ROWID;
CREATE INDEX imported_hash_item ON imported_hash (item_id);

CREATE TABLE sidecar (
    id INTEGER PRIMARY KEY,
    -- Null for an orphan sidecar.
    file_id INTEGER REFERENCES file (id) ON DELETE SET NULL,
    rel_path BLOB NOT NULL UNIQUE,
    mtime INTEGER,
    sha256 BLOB CHECK (length(sha256) = 32),
    last_written_hash BLOB CHECK (length(last_written_hash) = 32)
) STRICT;
CREATE INDEX sidecar_file ON sidecar (file_id);

-- One row for each item with a pending sidecar write.
CREATE TABLE sidecar_outbox (
    item_id INTEGER PRIMARY KEY REFERENCES item (id) ON DELETE CASCADE,
    queued_ts INTEGER NOT NULL
) STRICT;

-- The journal of IMP-010.
CREATE TABLE import_job (
    id INTEGER PRIMARY KEY,
    source BLOB NOT NULL,
    mode TEXT NOT NULL CHECK (mode IN ('copy', 'move')),
    started_ts INTEGER NOT NULL,
    ended_ts INTEGER
) STRICT;

CREATE TABLE import_op (
    id INTEGER PRIMARY KEY,
    job_id INTEGER NOT NULL REFERENCES import_job (id) ON DELETE CASCADE,
    source_path BLOB NOT NULL,
    temp_path BLOB,
    final_path BLOB,
    sha256 BLOB CHECK (length(sha256) = 32),
    -- The last step that completed, in the order of IMP-010.
    step TEXT NOT NULL CHECK (step IN ('planned', 'copied', 'flushed', 'verified', 'renamed', 'recorded',
                                       'source_deleted'))
) STRICT;
CREATE INDEX import_op_job ON import_op (job_id);

CREATE TABLE tag (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL UNIQUE
) STRICT;

CREATE TABLE item_tag (
    item_id INTEGER NOT NULL REFERENCES item (id) ON DELETE CASCADE,
    tag_id INTEGER NOT NULL REFERENCES tag (id) ON DELETE CASCADE,
    source TEXT NOT NULL CHECK (source IN ('owner', 'model')),
    confidence REAL CHECK (confidence BETWEEN 0 AND 1),
    PRIMARY KEY (item_id, tag_id)
) STRICT, WITHOUT ROWID;
CREATE INDEX item_tag_tag ON item_tag (tag_id, item_id);

CREATE TABLE album (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    created_ts INTEGER NOT NULL
) STRICT;

CREATE TABLE album_item (
    album_id INTEGER NOT NULL REFERENCES album (id) ON DELETE CASCADE,
    item_id INTEGER NOT NULL REFERENCES item (id) ON DELETE CASCADE,
    PRIMARY KEY (album_id, item_id)
) STRICT, WITHOUT ROWID;
CREATE INDEX album_item_item ON album_item (item_id, album_id);

CREATE TABLE person (
    id INTEGER PRIMARY KEY,
    -- Null until the owner names the person.
    name TEXT
) STRICT;

CREATE TABLE face (
    id INTEGER PRIMARY KEY,
    item_id INTEGER NOT NULL REFERENCES item (id) ON DELETE CASCADE,
    -- The box, as fractions of the image width and height.
    box_x REAL NOT NULL CHECK (box_x BETWEEN 0 AND 1),
    box_y REAL NOT NULL CHECK (box_y BETWEEN 0 AND 1),
    box_w REAL NOT NULL CHECK (box_w > 0 AND box_w <= 1),
    box_h REAL NOT NULL CHECK (box_h > 0 AND box_h <= 1),
    confidence REAL NOT NULL CHECK (confidence BETWEEN 0 AND 1),
    person_id INTEGER REFERENCES person (id) ON DELETE SET NULL,
    status TEXT NOT NULL DEFAULT 'proposed' CHECK (status IN ('proposed', 'accepted', 'rejected')),
    embedding BLOB,
    model_id TEXT NOT NULL
) STRICT;
CREATE INDEX face_person ON face (person_id);
CREATE INDEX face_item ON face (item_id);

-- One int8 vector for each item and model (SRC-021).
CREATE TABLE embedding (
    item_id INTEGER NOT NULL REFERENCES item (id) ON DELETE CASCADE,
    model_id TEXT NOT NULL,
    vector BLOB NOT NULL,
    PRIMARY KEY (item_id, model_id)
) STRICT;

CREATE TABLE caption (
    item_id INTEGER NOT NULL REFERENCES item (id) ON DELETE CASCADE,
    model_id TEXT NOT NULL,
    text TEXT NOT NULL,
    PRIMARY KEY (item_id, model_id)
) STRICT;

-- The work state for each item and task (SRC-021).
CREATE TABLE ai_state (
    item_id INTEGER NOT NULL REFERENCES item (id) ON DELETE CASCADE,
    -- class, tags, embedding, faces, caption, and later tasks.
    task TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('pending', 'done', 'failed')),
    model_id TEXT,
    updated_ts INTEGER NOT NULL,
    PRIMARY KEY (item_id, task)
) STRICT, WITHOUT ROWID;

-- Append-only (LIB-044). No foreign key: the history of an item stays after the item is deleted.
CREATE TABLE history (
    id INTEGER PRIMARY KEY,
    ts INTEGER NOT NULL,
    item_id INTEGER NOT NULL,
    -- title, description, rating, favourite, hidden, tags, event, class, people, version, and later fields.
    field TEXT NOT NULL,
    old_value ANY,
    new_value ANY,
    -- owner, sidecar, restore, shotwell, and later origins.
    origin TEXT NOT NULL,
    -- The rows of one owner action share a group_id, for example a rating of many items.
    group_id INTEGER
) STRICT;
CREATE INDEX history_item ON history (item_id, id);
CREATE TRIGGER history_no_update BEFORE UPDATE ON history
BEGIN
    SELECT RAISE(ABORT, 'history is append-only');
END;
CREATE TRIGGER history_no_delete BEFORE DELETE ON history
BEGIN
    SELECT RAISE(ABORT, 'history is append-only');
END;

-- The place filter and the map. The id is the item id. Triggers keep it equal to item.lat and item.lon.
CREATE VIRTUAL TABLE item_geo USING rtree (id, min_lat, max_lat, min_lon, max_lon);
CREATE TRIGGER item_geo_insert AFTER INSERT ON item WHEN new.lat IS NOT NULL
BEGIN
    INSERT INTO item_geo VALUES (new.id, new.lat, new.lat, new.lon, new.lon);
END;
CREATE TRIGGER item_geo_update AFTER UPDATE OF lat, lon ON item
BEGIN
    DELETE FROM item_geo WHERE id = old.id;
    INSERT INTO item_geo SELECT new.id, new.lat, new.lat, new.lon, new.lon WHERE new.lat IS NOT NULL;
END;
CREATE TRIGGER item_geo_delete AFTER DELETE ON item
BEGIN
    DELETE FROM item_geo WHERE id = old.id;
END;

-- The rowid is the item id. `apply_edit` and the import write the row.
CREATE VIRTUAL TABLE item_fts USING fts5 (
    name, title, description, tags, event, camera, people, caption,
    tokenize = 'unicode61 remove_diacritics 2',
    prefix = '2 3'
);
CREATE TRIGGER item_fts_delete AFTER DELETE ON item
BEGIN
    DELETE FROM item_fts WHERE rowid = old.id;
END;
