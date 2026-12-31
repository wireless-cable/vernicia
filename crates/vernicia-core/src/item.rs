//! One library item: the details of the viewer (VIEW-022), the open of its file for the viewer decode, and the files of an
//! item in the trash of the older versions (LIB-012). Each call runs on a worker thread, never on the UI thread.
//!
//! An older version moved each file of an item (each version and each sidecar) to `.vernicia/trash/<item id>/<path>` and set
//! `item.trashed_at`. [`crate::trash`] does not do this now, but it calls this module for an item with such files. Each path
//! comes from the database and gets the check of the import (B7). Each move uses the safe placement of the import
//! (`place_file`): each folder opens below the library folder with no symlink follow, and a move never replaces a file.
//!
//! The restore moves the files and then clears `trashed_at`. Each file move accepts a file that is already at its target. Thus
//! a crash between two steps leaves an item that the next restore puts right, and no file is lost. [`finish_old`]
//! undoes a stopped trash and ends a stopped restore: the files of an item with files at both places go back. It
//! clears the mark of an item with no file in the trash.

use std::fs::File;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension};
use rustix::fs::{AtFlags, FileType};
use rustix::io::Errno;
use vernicia_failpoint::failpoint;

use crate::db::{Db, Error, Kind, sql};
use crate::grid::FileRef;
use crate::import::{
    RAW, db_rel, delete_source, file_id, open_dirs, open_dotv, open_file, place_file, shown, split,
    stat_beneath,
};
use crate::log::{Level, log};
use crate::pinned::real_path;
use crate::series::Before;
use crate::work::Count;

/// One version of an item: its number (0 is the original), its file name, and true for a RAW file.
#[derive(Debug, Clone, PartialEq)]
pub struct Version {
    pub seq: i64,
    pub name: String,
    pub raw: bool,
}

/// A picture that the viewer shows (VIEW-032): the item `item` with its current file, or with the file of `version`, the row
/// id of another version of this item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Pic {
    pub item: i64,
    pub version: Option<i64>,
}

impl From<i64> for Pic {
    fn from(item: i64) -> Self {
        Self {
            item,
            version: None,
        }
    }
}

/// One picture of a series or one version of a photo.
#[derive(Debug, Clone, PartialEq)]
pub struct Part {
    pub pic: Pic,
    /// From the database, as [`Details::name`].
    pub name: String,
    /// `None` when the path fails the check (B7).
    pub file: Option<FileRef>,
}

/// The values of the metadata panel (VIEW-022). Text values come from the database: the view model shows them only
/// after [`screen_text`]. Each number outside the range of the probe check of `vernicia-proto` is `None`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Details {
    pub id: i64,
    /// The version that the caller asked for. `None`: the current one.
    pub version: Option<i64>,
    pub video: bool,
    /// The length of a video in seconds, cut to a full second. `None` when it is not known.
    pub seconds: Option<u32>,
    /// The file of the current version, else of the original. `None` when the path fails the check (B7).
    pub file: Option<FileRef>,
    /// `file` is a RAW file.
    pub raw: bool,
    pub name: String,
    /// The wall-clock time of the camera in seconds. `None` outside the capture time range of the probe check.
    pub capture_ts: Option<i64>,
    pub date_known: bool,
    pub camera: Option<String>,
    pub lens: Option<String>,
    /// Seconds.
    pub exposure_time: Option<f64>,
    pub f_number: Option<f64>,
    pub iso: Option<i64>,
    /// Millimetres.
    pub focal_length: Option<f64>,
    /// Stored pixels: 1 to `u32::MAX`, else `None`.
    pub width: Option<i64>,
    pub height: Option<i64>,
    /// The file size: not negative, else `None`.
    pub bytes: Option<i64>,
    /// Latitude and longitude.
    pub position: Option<(f64, f64)>,
    pub versions: Vec<Version>,
    /// The pictures of the burst series of the item in the order of their capture, from [`sets`].
    pub series: Vec<Part>,
    /// The versions of the item with no RAW file, the original first, from [`sets`].
    pub edits: Vec<Part>,
}

/// A text of the database is loaded only up to this many bytes. Each length is in bytes (`CAST AS BLOB`): `length`
/// of a text stops at its first NUL.
const TEXT_MAX: i64 = 1024;

const DETAILS: &str = "SELECT i.kind = 'video', i.capture_ts, i.date_known, \
     CASE WHEN length(CAST(c.make AS BLOB)) + length(CAST(c.model AS BLOB)) <= 1024 \
       THEN trim(c.make || ' ' || c.model) END, \
     CASE WHEN length(CAST(l.make AS BLOB)) + length(CAST(l.model AS BLOB)) <= 1024 \
       THEN trim(l.make || ' ' || l.model) END, \
     i.exposure_time, i.f_number, i.iso, i.focal_length, i.width, i.height, i.lat, i.lon, \
     CASE WHEN length(CAST(f.rel_path AS BLOB)) <= 4096 THEN f.rel_path END, \
     CASE WHEN length(CAST(f.sha256 AS BLOB)) = 32 THEN f.sha256 END, f.size, f.mtime, \
     CASE WHEN length(CAST(f.name AS BLOB)) <= 1024 THEN f.name END, \
     CASE WHEN i.kind = 'video' THEN CAST(i.duration AS INTEGER) END, f.format = ?2 \
     FROM item i \
     LEFT JOIN camera c ON c.id = i.camera_id \
     LEFT JOIN lens l ON l.id = i.lens_id \
     LEFT JOIN version v ON v.id = coalesce(?3, i.current_version_id, \
       (SELECT id FROM version WHERE item_id = i.id AND seq = 0)) AND (?3 IS NULL OR v.item_id = i.id) \
     LEFT JOIN file f ON f.id = v.file_id \
     WHERE i.id = ?1";

/// `r` as a number, for the range checks of the probe.
fn ratio(r: vernicia_proto::Ratio) -> f64 {
    f64::from(r.num) / f64::from(r.den)
}

/// `v` when it is in the range `(lo, hi)` of the probe check, else `None`. A NaN is out of range.
fn within(v: Option<f64>, (lo, hi): (vernicia_proto::Ratio, vernicia_proto::Ratio)) -> Option<f64> {
    v.filter(|v| (ratio(lo)..=ratio(hi)).contains(v))
}

/// The file of a row with its path, sha256, size and modification time in the columns from `at`.
fn file_ref(r: &rusqlite::Row<'_>, at: usize) -> rusqlite::Result<Option<FileRef>> {
    let path: Option<Vec<u8>> = r.get(at)?;
    let sha: Option<Vec<u8>> = r.get(at + 1)?;
    let size: Option<i64> = r.get(at + 2)?;
    let mtime: Option<i64> = r.get(at + 3)?;
    Ok((|| {
        Some(FileRef {
            rel_path: db_rel(path.as_deref()?)?.to_owned(),
            sha256: sha?.try_into().ok()?,
            size: u64::try_from(size?).ok()?,
            mtime_ns: mtime?,
        })
    })())
}

/// The most pictures of a series or of the versions of one photo that [`sets`] gives.
const PARTS_MAX: usize = 1000;

/// Fills the series and the versions of `d` (VIEW-032). A set with one picture stays empty.
pub fn sets(conn: &Connection, d: &mut Details) -> Result<(), Error> {
    const FILE: &str = "CASE WHEN length(CAST(f.name AS BLOB)) <= 1024 THEN f.name END, \
         CASE WHEN length(CAST(f.rel_path AS BLOB)) <= 4096 THEN f.rel_path END, \
         CASE WHEN length(CAST(f.sha256 AS BLOB)) = 32 THEN f.sha256 END, f.size, f.mtime";
    let read = |query: String| {
        let mut stmt = conn.prepare(&query).map_err(sql)?;
        let parts = stmt
            .query_map([d.id], |r| {
                Ok(Part {
                    pic: Pic {
                        item: r.get(0)?,
                        version: r.get(1)?,
                    },
                    name: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    file: file_ref(r, 3)?,
                })
            })
            .map_err(sql)?;
        let parts = parts.collect::<Result<Vec<_>, _>>().map_err(sql)?;
        Ok::<_, Error>(if parts.len() > 1 { parts } else { Vec::new() })
    };
    let series = read(format!(
        "SELECT i.id, NULL, {FILE} FROM item i \
         LEFT JOIN version v ON v.id = coalesce(i.current_version_id, \
           (SELECT id FROM version WHERE item_id = i.id AND seq = 0)) \
         LEFT JOIN file f ON f.id = v.file_id \
         WHERE i.burst_id = (SELECT burst_id FROM item WHERE id = ?1) AND i.trashed_at IS NULL AND i.hidden = 0 \
         ORDER BY i.capture_ts, coalesce(i.subsec_ms, 0), coalesce(i.seq_no, 0), i.id LIMIT {PARTS_MAX}"
    ))?;
    // The current version is the item itself.
    let edits = read(format!(
        "SELECT v.item_id, nullif(v.id, coalesce(i.current_version_id, \
           (SELECT id FROM version WHERE item_id = i.id AND seq = 0))), {FILE} \
         FROM item i JOIN version v ON v.item_id = i.id JOIN file f ON f.id = v.file_id \
         WHERE i.id = ?1 AND f.format IS NOT '{RAW}' ORDER BY v.seq LIMIT {PARTS_MAX}"
    ))?;
    (d.series, d.edits) = (series, edits);
    Ok(())
}

/// VIEW-032: the picture `item` becomes the main picture (the cover) of its series in the place of `cover`. The triggers of the
/// schema change the marks of the two. No file changes. The call fails, and nothing changes, when the two are not in one series
/// with this cover, when the new one is hidden or in the trash, and while a lock moves a picture of the series.
pub fn set_cover(db: &Db, item: i64, cover: i64) -> Result<(), Error> {
    let n = db
        .writer()
        .call(move |c| {
            c.execute(
                "UPDATE burst SET cover_id = ?1 WHERE cover_id = ?2 AND cover_id <> ?1 \
                 AND id = (SELECT burst_id FROM item WHERE id = ?1 AND trashed_at IS NULL AND hidden = 0) \
                 AND NOT EXISTS (SELECT 1 FROM item i JOIN vault_op o ON o.item_id = i.id WHERE i.burst_id = burst.id)",
                [item, cover],
            )
            .map_err(sql)
        })
        .recv()
        .map_err(|_| Error::new(Kind::Writer, "the writer job stopped"))??;
    match n {
        1 => Ok(()),
        _ => Err(Error::new(Kind::NoItem, "the series changed")),
    }
}

/// The details of the item of `pic`, `None` when it does not exist. For another version than the current one, the file is
/// the one of this version, and the pixel size is not known: the database has the size of the current one.
pub fn details(conn: &Connection, pic: impl Into<Pic>) -> Result<Option<Details>, Error> {
    let pic = pic.into();
    let id = pic.item;
    let d = conn
        .query_row(DETAILS, rusqlite::params![id, RAW, pic.version], |r| {
            let file = file_ref(r, 13)?;
            let size: Option<i64> = r.get(15)?;
            let (lat, lon): (Option<f64>, Option<f64>) = (r.get(11)?, r.get(12)?);
            let iso: Option<i64> = r.get(7)?;
            let ts: i64 = r.get(1)?;
            let time = vernicia_proto::MIN_CAPTURE_TIME..=vernicia_proto::MAX_CAPTURE_TIME;
            Ok(Details {
                id,
                version: pic.version,
                video: r.get::<_, Option<bool>>(0)? == Some(true),
                file,
                seconds: crate::grid::seconds(r.get(18)?),
                raw: r.get::<_, Option<bool>>(19)? == Some(true),
                name: r.get::<_, Option<String>>(17)?.unwrap_or_default(),
                capture_ts: time.contains(&ts).then_some(ts),
                date_known: r.get::<_, i64>(2)? == 1,
                camera: r.get::<_, Option<String>>(3)?.filter(|s| !s.is_empty()),
                lens: r.get::<_, Option<String>>(4)?.filter(|s| !s.is_empty()),
                exposure_time: within(r.get(5)?, vernicia_proto::EXPOSURE_RANGE),
                f_number: within(r.get(6)?, vernicia_proto::F_NUMBER_RANGE),
                iso: iso.filter(|i| {
                    u32::try_from(*i).is_ok_and(|i| vernicia_proto::ISO_RANGE.contains(&i))
                }),
                focal_length: within(r.get(8)?, vernicia_proto::FOCAL_LENGTH_RANGE),
                width: r
                    .get::<_, Option<i64>>(9)?
                    .filter(|_| pic.version.is_none())
                    .filter(|w| u32::try_from(*w).is_ok_and(|w| w > 0)),
                height: r
                    .get::<_, Option<i64>>(10)?
                    .filter(|_| pic.version.is_none())
                    .filter(|h| u32::try_from(*h).is_ok_and(|h| h > 0)),
                bytes: size.filter(|b| *b >= 0),
                position: lat.zip(lon).filter(|(lat, lon)| {
                    (-90.0..=90.0).contains(lat) && (-180.0..=180.0).contains(lon)
                }),
                versions: Vec::new(),
                series: Vec::new(),
                edits: Vec::new(),
            })
        })
        .optional()
        .map_err(sql)?;
    let Some(mut d) = d else { return Ok(None) };
    let mut stmt = conn
        .prepare(&format!(
            "SELECT v.seq, CASE WHEN length(CAST(f.name AS BLOB)) <= {TEXT_MAX} THEN f.name END, \
             f.format = '{RAW}' FROM version v JOIN file f ON f.id = v.file_id WHERE v.item_id = ?1 \
             ORDER BY v.seq LIMIT 100"
        ))
        .map_err(sql)?;
    d.versions = stmt
        .query_map([id], |r| {
            Ok(Version {
                seq: r.get(0)?,
                name: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                raw: r.get(2)?,
            })
        })
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)?;
    Ok(Some(d))
}

/// Opens `file` below the library folder `root` with no symlink follow (B7). Each folder of the path and its last
/// name must be no symlink, the path must have only plain names, and the file must be a regular file with the size and
/// the modification time of the database. Else the error is `Unsafe`. A missing file is `Io`.
///
/// The size and the modification time find a file that changed by mistake, for example an edit in another program.
/// They do not stop an attacker who can write the library folder: such a program can set the modification time back
/// (`utimensat`) and keep the size. The helper treats each file as hostile (B1).
pub fn open(root: BorrowedFd<'_>, file: &FileRef) -> Result<File, Error> {
    let (f, st) = open_plain(root, &file.rel_path)?;
    if st.st_size as u64 != file.size || crate::pinned::mtime_ns(&st) != file.mtime_ns {
        return Err(Error::new(
            Kind::Unsafe,
            format!(
                "{}: the file changed outside vernicia",
                file.rel_path.display()
            ),
        ));
    }
    Ok(f)
}

/// [`open`] of the path `rel` with no check of the size and the modification time.
fn open_plain(root: BorrowedFd<'_>, rel: &Path) -> Result<(File, rustix::fs::Stat), Error> {
    open_file(root, rel, None).map_err(|e| {
        let kind = if e.kind() == std::io::ErrorKind::NotFound {
            Kind::Io
        } else {
            Kind::Unsafe
        };
        Error::new(kind, format!("{}: {e}", rel.display()))
    })
}

/// The absolute path of `file` for another program (B7), after the checks of the path as in [`open`]. A file that changed
/// after the import has its location too. The path comes from the kernel and not from the text of the database. A file that
/// is not at its place below `root` any more is `Unsafe`.
pub fn location(root: BorrowedFd<'_>, file: &FileRef) -> Result<PathBuf, Error> {
    located(root, file).map(|(_, path)| path)
}

/// [`location`] with the open file. A second open by the path can get another file, or wait for good at a FIFO.
pub fn located(root: BorrowedFd<'_>, file: &FileRef) -> Result<(File, PathBuf), Error> {
    let rel = &file.rel_path;
    let (f, _) = open_plain(root, rel)?;
    let path = place(root, &f, rel)?;
    Ok((f, path))
}

/// The path of the open file `file`, which must be `rel` below `root` now. Another program can move a folder of the path
/// away from `root` after the open. The kernel adds a mark to the path of a deleted file, so it is refused too.
pub(crate) fn place(root: BorrowedFd<'_>, file: &File, rel: &Path) -> Result<PathBuf, Error> {
    let path = real_path(file, rel)?;
    match path == real_path(root, rel)?.join(rel) {
        true => Ok(path),
        false => Err(Error::new(
            Kind::Unsafe,
            format!("{}: the file moved", rel.display()),
        )),
    }
}

/// A text from the database for the screen (B7), at most `max_chars` characters: the text rule of the reply check of
/// `vernicia-proto` (`text_ok`). Each character that the rule refuses becomes U+FFFD: control, format, bidirectional,
/// blank and private use characters. `None` when the text still fails the rule: a run of more than
/// `MAX_COMBINING_RUN` combining marks.
pub fn screen_text(s: &str, max_chars: usize) -> Option<String> {
    let mut buf = [0; 4];
    let s: String = s
        .chars()
        .take(max_chars)
        .map(|c| {
            if vernicia_proto::text_ok(c.encode_utf8(&mut buf), 4) {
                c
            } else {
                '\u{FFFD}'
            }
        })
        .collect();
    vernicia_proto::text_ok(&s, s.len()).then_some(s)
}

/// The trash folder below `.vernicia` (LIB-012).
pub const TRASH: &str = "trash";

/// The start of each error text for a library with a long path in its rows ([`Db::long_paths`]), here and in the
/// import. The UI finds it and gives its own help.
pub const LONG_PATH: &str = "the library database has a file path longer than 4096 bytes";

/// An item with more files than this is not moved: a list from the database is hostile (B7).
const FILES_MAX: usize = 1000;

/// The result of [`crate::trash::trash`] or [`crate::trash::restore`]: the items that moved, and a reason for each item that did not.
#[derive(Debug, Default, PartialEq)]
pub struct Moved {
    pub done: Vec<i64>,
    pub failed: Vec<(i64, String)>,
    /// The items that did not get their turn before a cancel.
    pub left: Vec<i64>,
    /// The series before [`crate::trash::trash_others`], for [`crate::trash::restore_others`].
    pub series: Option<Before>,
}

/// The paths of the files of item `id`: the file of each version and each sidecar of these files. `Err` when a path
/// fails the check of the import (B7: absolute, `..`, a hidden name, longer than 4096 bytes), when the item has more
/// than [`FILES_MAX`], or when a file is not only of this item: a version of another item uses it, or its path is
/// also the path of a sidecar row (for a file) or of a file row (for a sidecar). The query loads no path longer than
/// 4096 bytes: `length` of a BLOB column reads only the record header.
pub(crate) fn files(conn: &Connection, id: i64) -> Result<Result<Vec<PathBuf>, String>, Error> {
    let mut stmt = conn
        .prepare_cached(&format!(
            "SELECT CASE WHEN length(f.rel_path) <= 4096 THEN f.rel_path END, \
               CASE WHEN length(f.rel_path) <= 4096 THEN \
                 EXISTS (SELECT 1 FROM version o WHERE o.file_id = f.id AND o.item_id != ?1) \
                 OR EXISTS (SELECT 1 FROM sidecar o WHERE o.rel_path = f.rel_path) END \
             FROM version v JOIN file f ON f.id = v.file_id WHERE v.item_id = ?1 \
             UNION ALL \
             SELECT CASE WHEN length(s.rel_path) <= 4096 THEN s.rel_path END, \
               CASE WHEN length(s.rel_path) <= 4096 THEN \
                 EXISTS (SELECT 1 FROM file o WHERE o.rel_path = s.rel_path) END \
             FROM sidecar s JOIN version v ON v.file_id = s.file_id WHERE v.item_id = ?1 \
             LIMIT {}",
            FILES_MAX + 1
        ))
        .map_err(sql)?;
    let raw: Vec<(Option<Vec<u8>>, Option<bool>)> = stmt
        .query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)?;
    if raw.len() > FILES_MAX {
        return Ok(Err(format!("more than {FILES_MAX} files")));
    }
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(raw.len());
    for (p, shared) in &raw {
        let Some(p) = p else {
            return Ok(Err("a path is longer than 4096 bytes".into()));
        };
        let Some(rel) = db_rel(p) else {
            return Ok(Err(format!("the path {} fails the check", shown(p))));
        };
        if *shared == Some(true) {
            return Ok(Err(format!("{} is also a file of another item", shown(p))));
        }
        // The same file in two versions of the item, or a sidecar of it, comes twice.
        if seen.insert(rel) {
            out.push(rel.to_owned());
        }
    }
    Ok(Ok(out))
}

/// The wait of the calls of [`crate::trash`] for the lock of `.vernicia/trash`.
const TRASH_LOCK_WAIT: Duration = Duration::from_secs(1);

/// The library folder and `.vernicia/trash` (mode 0700) of `db`, with no symlink follow, and the lock of the trash
/// folder: `flock(LOCK_EX)` on a new descriptor of it. `.vernicia` must be the folder that `db` has open. One holder at
/// a time, also between two processes: thus a recovery never reads an item while another call moves its files.
/// `Ok(None)` when another holder keeps the lock for more than [`TRASH_LOCK_WAIT`]. A library with a path longer than
/// 4096 bytes in its rows ([`Db::long_paths`]) is refused: each check of a shared path is an index search, and an
/// index search loads each long key on its way.
pub(crate) struct Bin {
    pub(crate) root: OwnedFd,
    trash: OwnedFd,
    _lock: OwnedFd,
}

pub(crate) fn open_bin(db: &Db) -> Result<Option<Bin>, Error> {
    if db.long_paths() {
        return Err(Error::new(
            Kind::BadValue,
            format!(
                "{LONG_PATH}: vernicia does not move files to or from the trash in this library"
            ),
        ));
    }
    let root = db
        .library_fd()
        .map_err(|e| Error::new(Kind::Io, format!("the library folder: {e}")))?;
    let dotv = open_dotv(root.as_fd(), db)?;
    let shown = db.library().join(crate::db::DIR).join(TRASH);
    let trash = crate::pinned::private_dir(&dotv, TRASH, &shown)?;
    match crate::db::dir_lock(&trash, TRASH_LOCK_WAIT) {
        Ok(lock) => Ok(Some(Bin {
            root,
            trash,
            _lock: lock,
        })),
        Err(Errno::WOULDBLOCK) => Ok(None),
        Err(e) => Err(Error::new(
            Kind::Io,
            format!("the lock of {}: {e}", shown.display()),
        )),
    }
}

/// [`open_bin`] for a call of the user: a busy trash is an error.
pub(crate) fn open_bin_now(db: &Db) -> Result<Bin, Error> {
    open_bin(db)?.ok_or_else(|| {
        Error::new(
            Kind::Io,
            "another vernicia window or process moves files of the trash now. Try again.",
        )
    })
}

/// Moves the regular file `from_rel` below `from` to `to_rel` below `to`. The two paths have the same last name. The
/// move is the safe placement of the import (`place_file`): a hard link, else a rename with `RENAME_NOREPLACE`. It
/// never replaces a file. The folders of `to_rel` are made only when the file is at the source. After the link, the
/// old name goes only while it is still the same file. `Ok` also when the file is already at the target and not at the
/// source, or at both names as one file (a crash after the link), or at neither name: no step can lose a file. The flag
/// is true when the file was at the source.
fn move_file(
    from: BorrowedFd<'_>,
    from_rel: &Path,
    to: BorrowedFd<'_>,
    to_rel: &Path,
) -> Result<bool, String> {
    let (src_parent, name) = split(from_rel);
    let dst_parent = split(to_rel).0;
    let stat = |d: &OwnedFd| rustix::fs::statat(d, name, AtFlags::SYMLINK_NOFOLLOW);
    let src_dir = match open_dirs(from, src_parent, false) {
        Ok(d) => Some(d),
        Err(Errno::NOENT) => None,
        Err(e) => return Err(e.to_string()),
    };
    let src = match src_dir.as_ref().map(stat) {
        None | Some(Err(Errno::NOENT)) => None,
        Some(Ok(st)) if FileType::from_raw_mode(st.st_mode) == FileType::RegularFile => Some(st),
        Some(Ok(_)) => return Err("not a regular file".into()),
        Some(Err(e)) => return Err(e.to_string()),
    };
    let (Some(src_dir), Some(src)) = (src_dir, src) else {
        // Not at the source: at the target, or at neither name.
        return match open_dirs(to, dst_parent, false).and_then(|d| stat(&d)) {
            Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::RegularFile => Ok(false),
            Ok(_) => Err("not a regular file at the target".into()),
            Err(Errno::NOENT) => Ok(false),
            Err(e) => Err(e.to_string()),
        };
    };
    let dst_dir = open_dirs(to, dst_parent, true).map_err(|e| e.to_string())?;
    let id = file_id(&src);
    match stat(&dst_dir) {
        Ok(st) if file_id(&st) == id => {}
        Ok(_) => return Err("another file is at the target path".into()),
        Err(Errno::NOENT) => match place_file(src_dir.as_fd(), name, dst_dir.as_fd(), name, id) {
            Ok(true) => {}
            Ok(false) => return Err("the file changed during the move".into()),
            Err(e) => return Err(e.to_string()),
        },
        Err(e) => return Err(e.to_string()),
    }
    failpoint!("trash-after-link");
    // A rename moved the name: no old name stays.
    let now = match stat(&src_dir) {
        Err(Errno::NOENT) => return Ok(true),
        r => r.map_err(|e| e.to_string())?,
    };
    if file_id(&now) != id {
        return Err("another file is at the source path now".into());
    }
    delete_source(from, from_rel, &now).map_err(|e| {
        // The new name goes again while both names are still the one file: the file stays at its source only.
        let same = |d: &OwnedFd| stat(d).is_ok_and(|st| file_id(&st) == id);
        if same(&src_dir) && same(&dst_dir) {
            let _ = rustix::fs::unlinkat(&dst_dir, name, AtFlags::empty());
        }
        format!("the old name: {e}")
    })?;
    failpoint!("trash-after-file");
    Ok(true)
}

/// The trash path of the file `rel` of item `id`, below `.vernicia/trash`: `<id>/<rel>`. An item id is never used
/// again (`AUTOINCREMENT`), so two items never share a trash path, also when one has the old path of the other.
fn binned(id: i64, rel: &Path) -> PathBuf {
    Path::new(&id.to_string()).join(rel)
}

/// True when the file `rel` of item `id` is a regular file in the trash folder of the library folder `lib`, with no
/// symlink follow. An error means that it is not known.
pub(crate) fn in_trash(lib: BorrowedFd<'_>, id: i64, rel: &Path) -> rustix::io::Result<bool> {
    let p = Path::new(crate::db::DIR).join(TRASH).join(binned(id, rel));
    match stat_beneath(lib, &p) {
        Ok(st) => Ok(FileType::from_raw_mode(st.st_mode) == FileType::RegularFile),
        Err(Errno::NOENT | Errno::NOTDIR) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Moves the files `paths` of item `id` from its trash folder to the library folder. On an error, the files that this call
/// moved go to the trash folder again, and the error names the file. A file that is only at its library path stays there: a
/// crafted row can give the item a live file (B7). A file that was at both names is in the trash folder only after that.
fn move_back(bin: &Bin, id: i64, paths: &[PathBuf]) -> Result<(), String> {
    let (root, trash) = (bin.root.as_fd(), bin.trash.as_fd());
    let mut undo = Vec::new();
    for p in paths {
        match move_file(trash, &binned(id, p), root, p) {
            Ok(true) => undo.push(p),
            Ok(false) => {}
            Err(e) => {
                for done in undo {
                    if let Err(b) = move_file(root, done, trash, &binned(id, done)) {
                        log(
                            Level::Warn,
                            "trash",
                            &format!(
                                "{}: the file stays where it is: {b}",
                                shown(done.as_os_str().as_bytes())
                            ),
                        );
                    }
                }
                return Err(format!("{}: {e}", shown(p.as_os_str().as_bytes())));
            }
        }
    }
    Ok(())
}

/// The file lists of `ids`. An item whose list fails the check goes into `failed`.
pub(crate) fn lists(
    db: &Db,
    ids: &[i64],
    failed: &mut Vec<(i64, String)>,
) -> Result<Vec<(i64, Vec<PathBuf>)>, Error> {
    let reader = db.reader()?;
    let mut out = Vec::new();
    for &id in ids {
        // The caller holds the lock of the trash, and no journal row comes without this lock.
        let moves: bool = reader
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM vault_op WHERE item_id = ?1)",
                [id],
                |r| r.get(0),
            )
            .map_err(sql)?;
        if moves {
            failed.push((id, "This picture is in use. Try again.".into()));
            continue;
        }
        match files(&reader, id)? {
            Ok(paths) => out.push((id, paths)),
            Err(why) => failed.push((id, why)),
        }
    }
    Ok(out)
}

/// Moves the files of the items `items` back from the numbered folders of the older versions to their paths, and then clears
/// `trashed_at`. A file at the path of a restore stays, and its item stays in the trash. The caller holds the lock `bin`.
pub(crate) fn restore_old(
    db: &Db,
    bin: &Bin,
    items: Vec<(i64, Vec<PathBuf>)>,
    mut m: Moved,
    count: &Count,
) -> Moved {
    let mut done = Vec::new();
    for (id, paths) in items {
        if count.cancelled() {
            m.left.push(id);
            continue;
        }
        match move_back(bin, id, &paths) {
            Ok(()) => done.push(id),
            Err(e) => m.failed.push((id, e)),
        }
    }
    failpoint!("restore-after-move");
    // After the moves, an error goes into `failed`. The item stays in the trash, and the next start clears its mark
    // (`finish_old`).
    match crate::trash::live(db, bare(&done)) {
        Ok(()) => m.done.extend(done),
        Err(e) => {
            let why = format!("the item stays in the trash: {e}");
            m.failed
                .extend(done.into_iter().map(|id| (id, why.clone())));
        }
    }
    m
}

/// The items `ids` for [`crate::trash::live`]: they have no row in `trash_file`.
fn bare(ids: &[i64]) -> Vec<crate::trash::Stay> {
    ids.iter().map(|&id| (id, Vec::new())).collect()
}

/// The start recovery of the numbered folders of the older versions, for each item with `trashed_at` and no row in
/// `trash_file`:
///
/// - No file of the item is in its trash folder: a crash or an error stopped the trash before its first move, or the
///   restore after its last move, or another program wrote the mark. The mark goes, the item is in the grid again,
///   and no file moves.
/// - Some files are in the trash folder, and a file is at its library path only, or at both names as one file (a crash
///   after the link): the files in the trash folder go back as in [`restore_old`], and the mark goes. The recovery never
///   moves a file that is only at its library path: a crafted row can give a live file to an item in the trash (B7).
/// - The files are in the trash folder only: the item does not change. A file at neither place does not count.
/// - A stat fails with another error than "no such file" or "not a folder": it is not known where the files are. The
///   item goes into `failed`, its mark stays, and no file moves.
///
/// Thus a second call changes nothing. No folder is made for an item whose files do not move. The caller holds the lock
/// `bin`.
pub(crate) fn finish_old(db: &Db, bin: &Bin) -> Result<Moved, Error> {
    let ids: Vec<i64> = {
        let reader = db.reader()?;
        let mut stmt = reader
            .prepare(
                "SELECT id FROM item WHERE trashed_at IS NOT NULL \
                 AND NOT EXISTS (SELECT 1 FROM trash_file WHERE item_id = item.id)",
            )
            .map_err(sql)?;
        stmt.query_map([], |r| r.get(0))
            .map_err(sql)?
            .collect::<Result<_, _>>()
            .map_err(sql)?
    };
    if ids.is_empty() {
        return Ok(Moved::default());
    }
    let mut m = Moved::default();
    let items = lists(db, &ids, &mut m.failed)?;
    // The regular file at `rel`, with no symlink follow. Only these two errors mean that no file is there.
    let at = |dir: BorrowedFd<'_>, rel: &Path| match stat_beneath(dir, rel) {
        Ok(st) => Ok(
            (FileType::from_raw_mode(st.st_mode) == FileType::RegularFile).then(|| file_id(&st)),
        ),
        Err(Errno::NOENT | Errno::NOTDIR) => Ok(None),
        Err(e) => Err(format!("{}: {e}", shown(rel.as_os_str().as_bytes()))),
    };
    let (mut undo, mut clear) = (Vec::new(), Vec::new());
    for (id, paths) in items {
        // Each file: in the trash folder, and at its library path.
        let state: Result<Vec<_>, String> = paths
            .iter()
            .map(|p| {
                Ok((
                    at(bin.trash.as_fd(), &binned(id, p))?,
                    at(bin.root.as_fd(), p)?,
                ))
            })
            .collect();
        match state {
            Err(e) => m.failed.push((id, e)),
            Ok(s) if s.iter().all(|(there, _)| there.is_none()) => clear.push(id),
            Ok(s)
                if s.iter()
                    .any(|(there, here)| here.is_some() && (there.is_none() || there == here)) =>
            {
                undo.push((id, paths));
            }
            Ok(_) => {}
        }
    }
    if let Err(e) = crate::trash::live(db, bare(&clear)) {
        m.failed.extend(
            clear
                .into_iter()
                .map(|id| (id, format!("the mark stays: {e}"))),
        );
    }
    Ok(restore_old(db, bin, undo, m, &Count::default()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// B7: a folder that leaves the library between the open and the read of the path keeps the end of the path, but its
    /// file has no location. The same is true for a deleted file. Control: the place before each change.
    #[test]
    fn a_file_that_leaves_the_library_has_no_location() {
        let dir = std::env::temp_dir().join(format!("vernicia-place-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("lib/2024")).unwrap();
        let dir = dir.canonicalize().unwrap();
        let (lib, rel) = (dir.join("lib"), Path::new("2024/a.jpg"));
        std::fs::write(lib.join(rel), "a").unwrap();
        let root = File::open(&lib).unwrap();
        let file = File::open(lib.join(rel)).unwrap();
        let now = || place(root.as_fd(), &file, rel).map_err(|e| e.kind);
        assert_eq!(now(), Ok(lib.join(rel)));
        std::fs::rename(lib.join("2024"), dir.join("2024")).unwrap();
        assert_eq!(now(), Err(Kind::Unsafe));
        std::fs::rename(dir.join("2024"), lib.join("2024")).unwrap();
        assert_eq!(now(), Ok(lib.join(rel)));
        std::fs::remove_file(lib.join(rel)).unwrap();
        assert_eq!(now(), Err(Kind::Unsafe));

        // The file of the check stays open when a FIFO takes its place. An open of the FIFO would wait for good.
        std::fs::write(lib.join(rel), "BM").unwrap();
        let file = FileRef {
            rel_path: rel.into(),
            sha256: [0; 32],
            size: 0,
            mtime_ns: 0,
        };
        let (open, path) = located(root.as_fd(), &file).unwrap();
        std::fs::remove_file(&path).unwrap();
        let mode = rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR;
        rustix::fs::mknodat(&root, rel, FileType::Fifo, mode, 0).unwrap();
        assert_eq!(std::io::read_to_string(open).unwrap(), "BM");
        assert_eq!(located(root.as_fd(), &file).unwrap_err().kind, Kind::Unsafe);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
