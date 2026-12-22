-- Schema version 4: the video part of a motion photo (LIB-047). The migration changes no row.
-- The first byte of the video in the file. Null: the file has no video part.
ALTER TABLE file ADD COLUMN motion_offset INTEGER CHECK (motion_offset > 0);
-- The byte count of the video. It is set together with motion_offset, and the range is inside the file.
ALTER TABLE file ADD COLUMN motion_len INTEGER CHECK (
    (motion_len IS NULL) = (motion_offset IS NULL)
    AND motion_len >= 16 AND motion_len <= size - motion_offset);
-- The time of the still image in the video, in microseconds. Null: the file records none.
ALTER TABLE file ADD COLUMN motion_still_us INTEGER CHECK (
    motion_still_us BETWEEN 0 AND 600000000
    AND (motion_still_us IS NULL OR motion_offset IS NOT NULL));
