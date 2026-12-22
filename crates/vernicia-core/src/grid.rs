//! The read queries of the grid (VIEW-001, VIEW-003, LIB-046). [`entries`] gives the grid order from the index
//! `item_grid` alone. [`rows`] gives the cell data of some items: the grid loads it one page at a time around the
//! view. Each call runs on a worker thread with a [`crate::db::Reader`], never on the UI thread.

use std::path::PathBuf;

use rusqlite::{Connection, OptionalExtension};

use crate::db::{Error, Kind};

fn sql(e: rusqlite::Error) -> Error {
    Error::new(Kind::Sqlite, e.to_string())
}

/// One item of the grid order and its capture time in seconds. The day of the item is
/// `capture_ts.div_euclid(86_400)`, as the import writes `item.day`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub id: i64,
    pub capture_ts: i64,
}

impl Entry {
    /// The day number since 1970-01-01.
    pub fn day(&self) -> i64 {
        self.capture_ts.div_euclid(86_400)
    }
}

/// The SQL of the grid order. The condition is the condition of the partial index `item_grid`, so SQLite reads the
/// index only. The grid shows no trashed item, no hidden item and only the cover of a burst set.
#[doc(hidden)]
pub const ENTRIES_SQL: &str = "SELECT id, capture_ts FROM item \
     WHERE trashed_at IS NULL AND hidden = 0 AND burst_frame = 0 ORDER BY capture_ts DESC, id";

/// The grid order: newest first, then by id. 16 bytes for each item: 8 MB at 500,000 items.
pub fn entries(conn: &Connection) -> Result<Vec<Entry>, Error> {
    let mut stmt = conn.prepare(ENTRIES_SQL).map_err(sql)?;
    stmt.query_map([], |r| {
        Ok(Entry {
            id: r.get(0)?,
            capture_ts: r.get(1)?,
        })
    })
    .map_err(sql)?
    .collect::<Result<_, _>>()
    .map_err(sql)
}

/// The current file of an item: what a thumbnail request needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRef {
    /// Relative to the library folder. [`rows`] checks it with the rule of the import (B7).
    pub rel_path: PathBuf,
    pub sha256: [u8; 32],
    pub size: u64,
    /// Nanoseconds.
    pub mtime_ns: i64,
}

/// The data of one grid cell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub id: i64,
    pub video: bool,
    /// The count of versions of the item, the original included. More than 1 gives the stack mark (VIEW-003).
    pub versions: u32,
    /// The count of frames out of the trash of the burst set of the item, 0 when it is in no set (LIB-046).
    pub frames: u32,
    /// `None` when the item has no file or when the path in the database fails the check (B7).
    pub file: Option<FileRef>,
}

/// The data of one item. The current version, else the original (seq 0). A path longer than 4096 bytes and a sha256
/// of another length than 32 bytes are not loaded. Each length is in bytes (`CAST AS BLOB`): `length` of a text
/// stops at its first NUL. The kind is compared in SQL, so no text of any length loads for it. The frame count reads
/// the index `item_burst_order`.
const ROW: &str = "SELECT i.kind = 'video', \
     (SELECT count(*) FROM version WHERE item_id = i.id), \
     CASE WHEN i.burst_id IS NULL THEN 0 ELSE \
       (SELECT count(*) FROM item b WHERE b.burst_id = i.burst_id AND b.trashed_at IS NULL) END, \
     CASE WHEN length(CAST(f.rel_path AS BLOB)) <= 4096 THEN f.rel_path END, \
     CASE WHEN length(CAST(f.sha256 AS BLOB)) = 32 THEN f.sha256 END, f.size, f.mtime \
     FROM item i \
     LEFT JOIN version v ON v.id = coalesce(i.current_version_id, \
       (SELECT id FROM version WHERE item_id = i.id AND seq = 0)) \
     LEFT JOIN file f ON f.id = v.file_id \
     WHERE i.id = ?1";

/// The rows of `ids` in the order of `ids`. An id with no item, for example an item that a delete took after
/// [`entries`], is left out.
pub fn rows(conn: &Connection, ids: &[i64]) -> Result<Vec<Row>, Error> {
    let mut stmt = conn.prepare_cached(ROW).map_err(sql)?;
    let mut out = Vec::with_capacity(ids.len());
    for &id in ids {
        let row = stmt
            .query_row([id], |r| {
                let path: Option<Vec<u8>> = r.get(3)?;
                let sha: Option<Vec<u8>> = r.get(4)?;
                let size: Option<i64> = r.get(5)?;
                let mtime: Option<i64> = r.get(6)?;
                let file = (|| {
                    let rel = crate::import::db_rel(path.as_deref()?)?;
                    Some(FileRef {
                        rel_path: rel.to_owned(),
                        sha256: sha?.try_into().ok()?,
                        size: u64::try_from(size?).ok()?,
                        mtime_ns: mtime?,
                    })
                })();
                Ok(Row {
                    id,
                    video: r.get::<_, Option<bool>>(0)? == Some(true),
                    versions: r.get(1)?,
                    frames: r.get(2)?,
                    file,
                })
            })
            .optional()
            .map_err(sql)?;
        out.extend(row);
    }
    Ok(out)
}
