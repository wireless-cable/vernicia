//! The read queries of the grid (VIEW-001, VIEW-003, LIB-046). [`entries`] gives the grid order from the index
//! `item_grid` alone. [`rows`] gives the cell data of some items: the grid loads it one page at a time around the
//! view. Each call runs on a worker thread with a [`crate::db::Reader`], never on the UI thread.

use std::path::PathBuf;

use rusqlite::{Connection, OptionalExtension};

use crate::db::{Error, sql};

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

/// The items of the grid that nobody looked at yet, in the grid order. No index has the mark `unseen`. One read of the full
/// table takes less time than a jump into the table for each entry of `item_grid`.
const UNSEEN_SQL: &str = "SELECT id, capture_ts FROM item NOT INDEXED \
     WHERE unseen = 1 AND trashed_at IS NULL AND hidden = 0 AND burst_frame = 0 ORDER BY capture_ts DESC, id";

/// The grid order: newest first, then by id. 16 bytes for each item: 8 MB at 500,000 items.
pub fn entries(conn: &Connection) -> Result<Vec<Entry>, Error> {
    read(conn, ENTRIES_SQL)
}

/// VIEW-017: the entries of [`entries`] whose cell has the orange dot. For a burst set, this is the dot of the cover.
pub fn unseen(conn: &Connection) -> Result<Vec<Entry>, Error> {
    read(conn, UNSEEN_SQL)
}

fn read(conn: &Connection, text: &str) -> Result<Vec<Entry>, Error> {
    let mut stmt = conn.prepare(text).map_err(sql)?;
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

/// One import with the pictures that it added (EVT-030).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Import {
    pub id: i64,
    /// The start of the import in milliseconds. B7: it can have any value.
    pub started_ts: i64,
    /// The count of its pictures that show. Each frame of a burst is one.
    pub pictures: u64,
    /// The first items of [`import_entries`], at most [`IMPORT_FIRST`].
    pub first: Vec<i64>,
}

/// The most pictures that an object shows (EVT-031).
pub const IMPORT_FIRST: usize = 5;

/// The pictures `i` of the import `?1` that show, each with its cell `c` of the grid: for a frame of a burst, the cover. The
/// joins have their order here, so that no statistic of the database makes SQLite read all items.
const IMPORT_ITEMS: &str = "FROM import_group_item g CROSS JOIN item i ON i.id = g.item_id \
     LEFT JOIN burst b ON b.id = i.burst_id CROSS JOIN item c ON c.id = coalesce(b.cover_id, i.id) \
     WHERE g.group_id = ?1 AND i.trashed_at IS NULL AND i.hidden = 0 \
     AND c.trashed_at IS NULL AND c.hidden = 0 AND c.burst_frame = 0";

/// The last imports with a picture that shows, newest first (EVT-030).
pub fn imports(conn: &Connection) -> Result<Vec<Import>, Error> {
    let mut groups = conn
        .prepare("SELECT id, started_ts FROM import_group ORDER BY id DESC LIMIT ?1")
        .map_err(sql)?;
    let groups: Vec<(i64, i64)> = groups
        .query_map([crate::import::GROUPS_MAX as i64], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)?;
    let mut count = conn
        .prepare(&format!("SELECT count(*) {IMPORT_ITEMS}"))
        .map_err(sql)?;
    let mut out = Vec::new();
    for (id, started_ts) in groups {
        let pictures: i64 = count.query_row([id], |r| r.get(0)).map_err(sql)?;
        if pictures > 0 {
            let first = import_items(conn, id, IMPORT_FIRST as i64)?;
            out.push(Import {
                id,
                started_ts,
                pictures: pictures as u64,
                first: first.iter().map(|e| e.id).collect(),
            });
        }
    }
    Ok(out)
}

/// The cells of the import `id` in the grid order.
pub fn import_entries(conn: &Connection, id: i64) -> Result<Vec<Entry>, Error> {
    import_items(conn, id, -1)
}

fn import_items(conn: &Connection, id: i64, max: i64) -> Result<Vec<Entry>, Error> {
    let mut stmt = conn
        .prepare_cached(&format!(
            "SELECT DISTINCT c.id, c.capture_ts {IMPORT_ITEMS} ORDER BY c.capture_ts DESC, c.id LIMIT ?2"
        ))
        .map_err(sql)?;
    stmt.query_map([id, max], |r| {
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

/// Somebody looked at an item (VIEW-016): its id and the sha256 of the file that showed. `None` stands for each file.
pub type Look = (i64, Option<[u8; 32]>);

/// VIEW-016: takes the marks `unseen` and `changed` from the items of `looks`, in one transaction. The cover of a burst set stands
/// for all its frames. `changed` stays when the item has another file than the one that showed. An item on its way into or
/// out of a lock does not change.
pub fn look(c: &mut Connection, looks: &[Look]) -> Result<(), Error> {
    const ITEMS: &str = "(id = ?1 OR burst_id = (SELECT burst_id FROM item WHERE id = ?1)) \
         AND NOT EXISTS (SELECT 1 FROM vault_op WHERE item_id = item.id)";
    let tx = c.transaction().map_err(sql)?;
    {
        let mut unseen = tx
            .prepare(&format!(
                "UPDATE item SET unseen = 0 WHERE unseen = 1 AND {ITEMS}"
            ))
            .map_err(sql)?;
        let mut changed = tx
            .prepare(&format!(
                "UPDATE item SET changed = 0 WHERE changed = 1 AND {ITEMS} AND (?2 IS NULL OR ?2 = \
                 (SELECT f.sha256 FROM item i JOIN version v ON v.id = coalesce(i.current_version_id, \
                 (SELECT id FROM version WHERE item_id = i.id AND seq = 0)) JOIN file f ON f.id = v.file_id \
                 WHERE i.id = ?1))"
            ))
            .map_err(sql)?;
        for (id, sha) in looks {
            unseen.execute([id]).map_err(sql)?;
            let sha = sha.as_ref().map(|s| &s[..]);
            changed.execute(rusqlite::params![id, sha]).map_err(sql)?;
        }
    }
    tx.commit().map_err(sql)
}

/// True when one of the items `ids` has the mark `unseen` or `changed`.
pub fn has_dot(c: &Connection, ids: &[i64]) -> Result<bool, Error> {
    let mut s = c
        .prepare("SELECT 1 FROM item WHERE id = ?1 AND (unseen = 1 OR changed = 1)")
        .map_err(sql)?;
    for id in ids {
        if s.exists([id]).map_err(sql)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The data of one grid cell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub id: i64,
    pub video: bool,
    /// The length of a video in seconds, cut to a full second. `None` when it is not known.
    pub seconds: Option<u32>,
    /// The count of versions of the item with no RAW file, the original included. More than 1 gives the green indicator
    /// (VIEW-003).
    pub versions: u32,
    /// The count of frames out of the trash of the burst set of the item, 0 when it is in no set (LIB-046).
    pub frames: u32,
    /// Nobody looked at the picture yet (VIEW-016).
    pub unseen: bool,
    /// The file changed after the last look, or after the import (VIEW-016).
    pub changed: bool,
    /// The item has a RAW file (VIEW-016).
    pub raw: bool,
    /// `None` when the item has no file or when the path in the database fails the check (B7).
    pub file: Option<FileRef>,
}

/// The data of one item. The current version, else the original (seq 0). A path longer than 4096 bytes and a sha256
/// of another length than 32 bytes are not loaded. Each length is in bytes (`CAST AS BLOB`): `length` of a text
/// stops at its first NUL. The kind is compared in SQL, so no text of any length loads for it. The frame count reads
/// the index `item_burst_order`.
const ROW: &str = "SELECT i.kind = 'video', \
     (SELECT count(*) FROM version o JOIN file g ON g.id = o.file_id WHERE o.item_id = i.id AND g.format IS NOT 'raw'), \
     CASE WHEN i.burst_id IS NULL THEN 0 ELSE \
       (SELECT count(*) FROM item b WHERE b.burst_id = i.burst_id AND b.trashed_at IS NULL) END, \
     CASE WHEN length(CAST(f.rel_path AS BLOB)) <= 4096 THEN f.rel_path END, \
     CASE WHEN length(CAST(f.sha256 AS BLOB)) = 32 THEN f.sha256 END, f.size, f.mtime, \
     CASE WHEN i.kind = 'video' THEN CAST(i.duration AS INTEGER) END, i.unseen = 1, i.changed = 1, \
     EXISTS (SELECT 1 FROM version o JOIN file g ON g.id = o.file_id WHERE o.item_id = i.id AND g.format = 'raw') \
     FROM item i \
     LEFT JOIN version v ON v.id = coalesce(i.current_version_id, \
       (SELECT id FROM version WHERE item_id = i.id AND seq = 0)) \
     LEFT JOIN file f ON f.id = v.file_id \
     WHERE i.id = ?1";

/// A length of the database in seconds (B7), `None` outside the range of the reply check.
pub(crate) fn seconds(s: Option<i64>) -> Option<u32> {
    let max = (vernicia_proto::MAX_DURATION_MS / 1000) as u32;
    s.and_then(|s| u32::try_from(s).ok()).filter(|s| *s <= max)
}

/// The file of the columns `at` to `at + 3`: the path, the sha256, the size and the modification time. `None` when one of
/// them is missing or not valid (B7).
fn file_ref(r: &rusqlite::Row<'_>, at: usize) -> rusqlite::Result<Option<FileRef>> {
    let path: Option<Vec<u8>> = r.get(at)?;
    let sha: Option<Vec<u8>> = r.get(at + 1)?;
    let size: Option<i64> = r.get(at + 2)?;
    let mtime: Option<i64> = r.get(at + 3)?;
    Ok((|| {
        let rel = crate::import::db_rel(path.as_deref()?)?;
        Some(FileRef {
            rel_path: rel.to_owned(),
            sha256: sha?.try_into().ok()?,
            size: u64::try_from(size?).ok()?,
            mtime_ns: mtime?,
        })
    })())
}

/// The photos of the grid that are expensive to decode, in the grid order (VIEW-014).
const EXPENSIVE: &str = "SELECT \
     CASE WHEN length(CAST(f.rel_path AS BLOB)) <= 4096 THEN f.rel_path END, \
     CASE WHEN length(CAST(f.sha256 AS BLOB)) = 32 THEN f.sha256 END, f.size, f.mtime, \
     f.format = 'raw', i.width, i.height \
     FROM item i \
     JOIN version v ON v.id = coalesce(i.current_version_id, \
       (SELECT id FROM version WHERE item_id = i.id AND seq = 0)) \
     JOIN file f ON f.id = v.file_id \
     WHERE i.trashed_at IS NULL AND i.hidden = 0 AND i.burst_frame = 0 AND i.kind = 'photo' \
     ORDER BY i.capture_ts DESC, i.id";

/// The files that get a stored preview, newest first (VIEW-014).
pub fn expensive(conn: &Connection) -> Result<Vec<FileRef>, Error> {
    let mut stmt = conn.prepare(EXPENSIVE).map_err(sql)?;
    let rows = stmt
        .query_map([], |r| {
            let raw = r.get::<_, Option<bool>>(4)? == Some(true);
            let side = |i| {
                r.get::<_, Option<i64>>(i)
                    .map(|v| v.unwrap_or(0).max(0) as u64)
            };
            let pixels = side(5)?.saturating_mul(side(6)?);
            Ok(file_ref(r, 0)?.filter(|f| raw || is_expensive(&f.rel_path, pixels)))
        })
        .map_err(sql)?;
    rows.filter_map(Result::transpose)
        .collect::<Result<_, _>>()
        .map_err(sql)
}

/// True when the full decode of a file that is not RAW takes long: by its kind, or by its count of pixels. The kind comes
/// from the name ending. A file with a wrong name ending can miss its preview, and then it opens as a small photo does.
fn is_expensive(rel: &std::path::Path, pixels: u64) -> bool {
    let end = rel.extension().unwrap_or_default().to_ascii_lowercase();
    match end.to_str() {
        Some("heic" | "heif" | "hif" | "avif" | "tif" | "tiff") => true,
        Some("png" | "webp") => pixels > SLOW_PIXELS,
        _ => pixels > MANY_PIXELS,
    }
}

/// A JPEG with more pixels needs more than 100 milliseconds.
const MANY_PIXELS: u64 = 16_000_000;
/// As [`MANY_PIXELS`], for PNG and WebP, which decode slower.
const SLOW_PIXELS: u64 = 8_000_000;

/// The rows of `ids` in the order of `ids`. An id with no item, for example an item that a delete took after
/// [`entries`], is left out.
pub fn rows(conn: &Connection, ids: &[i64]) -> Result<Vec<Row>, Error> {
    let mut stmt = conn.prepare_cached(ROW).map_err(sql)?;
    let mut out = Vec::with_capacity(ids.len());
    for &id in ids {
        let row = stmt
            .query_row([id], |r| {
                let file = file_ref(r, 3)?;
                Ok(Row {
                    id,
                    video: r.get::<_, Option<bool>>(0)? == Some(true),
                    seconds: seconds(r.get(7)?),
                    versions: r.get(1)?,
                    frames: r.get(2)?,
                    unseen: r.get(8)?,
                    changed: r.get(9)?,
                    raw: r.get(10)?,
                    file,
                })
            })
            .optional()
            .map_err(sql)?;
        out.extend(row);
    }
    Ok(out)
}
