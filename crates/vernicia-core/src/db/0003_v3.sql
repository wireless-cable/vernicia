-- Schema version 3: two indexes for bursts (LIB-046). The migration changes no row.

-- The import finds the library frames of an item by its camera and its capture second. The index replaces
-- `item_camera`: its first column serves the foreign key of `camera_id` as before.
DROP INDEX item_camera;
CREATE INDEX item_camera_time ON item (camera_id, capture_ts);
-- The repair of the burst marks at the start reads the items with the mark 1 through this index, not through a scan
-- of each item.
CREATE INDEX item_burst_frame ON item (burst_id) WHERE burst_frame = 1;
