-- Schema version 11: pictures that no import puts in a burst or takes to another one (LIB-046).

-- 1: the camera tells that the picture is a single shot, or the user split its series or made it. The grouping of an import does
-- not read such an item, so the choice of the user stays.
ALTER TABLE item ADD COLUMN burst_fixed INTEGER NOT NULL DEFAULT 0 CHECK (burst_fixed IN (0, 1));

-- The rule by time was too wide before this version: single shots became a burst, also together with a real one. `part` has the
-- parts of each such series: a gap of half a second starts a new part. A series with a burst tag of the camera, with a number
-- in each frame or with a cover that the user chose stays as it is. A Canon camera tells that a picture is a single shot, but
-- no older import read it. A hand is slower than 150 ms, so this is the limit for its series.
CREATE TEMP TABLE part AS
WITH frame AS (
    SELECT i.id, i.burst_id AS set_id, i.camera_burst, i.seq_no, row_number() OVER w AS place,
        row_number() OVER w = 1 AND i.burst_frame = 1 AS chosen,
        i.capture_ts * 1000 + coalesce(i.subsec_ms, 0)
            - lag(i.capture_ts * 1000 + coalesce(i.subsec_ms, 0)) OVER w
            >= CASE WHEN c.make LIKE 'Canon%' THEN 150 ELSE 500 END AS slow
    FROM item i LEFT JOIN camera c ON c.id = i.camera_id
    WHERE i.burst_id IS NOT NULL AND i.trashed_at IS NULL
    WINDOW w AS (PARTITION BY i.burst_id ORDER BY i.capture_ts, coalesce(i.subsec_ms, 0), coalesce(i.seq_no, 0), i.id)
), numbered AS (
    SELECT id, set_id, place, sum(coalesce(slow, 0)) OVER (PARTITION BY set_id ORDER BY place) AS part FROM frame
    WHERE set_id IN (SELECT set_id FROM frame GROUP BY set_id
        HAVING count(camera_burst) = 0 AND count(seq_no) < count(*) AND max(chosen) = 0)
)
SELECT id, set_id, first_value(id) OVER p AS cover, count(*) OVER (PARTITION BY set_id, part) AS frames,
    count(*) OVER (PARTITION BY set_id) AS all_frames
FROM numbered WINDOW p AS (PARTITION BY set_id, part ORDER BY place);
-- A series of one part with 3 frames or more is right.
DELETE FROM part WHERE frames = all_frames AND frames > 2;
CREATE INDEX temp.part_id ON part (id);

UPDATE item SET burst_fixed = 1 WHERE burst_id IN (SELECT set_id FROM part)
    AND id NOT IN (SELECT id FROM part WHERE frames > 2);
-- The delete of a series takes each frame out of it. Then each part with 3 frames or more is a series.
DELETE FROM burst WHERE id IN (SELECT set_id FROM part);
INSERT INTO burst (cover_id) SELECT DISTINCT cover FROM part WHERE frames > 2;
UPDATE item SET burst_id = (SELECT b.id FROM part p JOIN burst b ON b.cover_id = p.cover WHERE p.id = item.id)
    WHERE id IN (SELECT id FROM part WHERE frames > 2);
DROP TABLE part;
