//! One library item: the details of the viewer (VIEW-022), the open of its file for the viewer decode, and the trash
//! (LIB-012). Each call runs on a worker thread, never on the UI thread.
//!
//! The trash moves each file of an item (each version and each sidecar) to `.vernicia/trash/<item id>/<path>` and sets
//! `item.trashed_at`. No file is deleted. Each path comes from the database and gets the check of the import (B7).
//! Each move uses the safe placement of the import (`place_file`): each folder opens below the library folder with no
//! symlink follow, and a move never replaces a file.
//!
//! Order: the trash sets `trashed_at` and then moves the files. The restore moves the files and then clears
//! `trashed_at`. Each file move accepts a file that is already at its target. Thus a crash between two steps leaves an
//! item that a restore or a second trash puts right, and no file is lost. At the next start, [`finish_trash`]
//! undoes a stopped trash and ends a stopped restore: the files of an item with files at both places go back. It
//! clears the mark of an item with no file in the trash. Each call holds `flock(LOCK_EX)` on `.vernicia/trash`, so two
//! calls never move the files of one item at the same time.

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
    db_rel, delete_source, file_id, open_dirs, open_dotv, open_file, place_file, shown, split,
};
use crate::log::{Level, log};

/// One version of an item: its number (0 is the original) and its file name.
#[derive(Debug, Clone, PartialEq)]
pub struct Version {
    pub seq: i64,
    pub name: String,
}

/// The values of the metadata panel (VIEW-022). Text values come from the database: the view model shows them only
/// after [`screen_text`]. Each number outside the range of the probe check of `vernicia-proto` is `None`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Details {
    pub id: i64,
    pub video: bool,
    /// The file of the current version, else of the original. `None` when the path fails the check (B7).
    pub file: Option<FileRef>,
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
     CASE WHEN length(CAST(f.name AS BLOB)) <= 1024 THEN f.name END \
     FROM item i \
     LEFT JOIN camera c ON c.id = i.camera_id \
     LEFT JOIN lens l ON l.id = i.lens_id \
     LEFT JOIN version v ON v.id = coalesce(i.current_version_id, \
       (SELECT id FROM version WHERE item_id = i.id AND seq = 0)) \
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

/// The details of item `id`, `None` when it does not exist.
pub fn details(conn: &Connection, id: i64) -> Result<Option<Details>, Error> {
    let d = conn
        .query_row(DETAILS, [id], |r| {
            let path: Option<Vec<u8>> = r.get(13)?;
            let sha: Option<Vec<u8>> = r.get(14)?;
            let size: Option<i64> = r.get(15)?;
            let mtime: Option<i64> = r.get(16)?;
            let file = (|| {
                Some(FileRef {
                    rel_path: db_rel(path.as_deref()?)?.to_owned(),
                    sha256: sha?.try_into().ok()?,
                    size: u64::try_from(size?).ok()?,
                    mtime_ns: mtime?,
                })
            })();
            let (lat, lon): (Option<f64>, Option<f64>) = (r.get(11)?, r.get(12)?);
            let iso: Option<i64> = r.get(7)?;
            let ts: i64 = r.get(1)?;
            let time = vernicia_proto::MIN_CAPTURE_TIME..=vernicia_proto::MAX_CAPTURE_TIME;
            Ok(Details {
                id,
                video: r.get::<_, Option<bool>>(0)? == Some(true),
                file,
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
                    .filter(|w| u32::try_from(*w).is_ok_and(|w| w > 0)),
                height: r
                    .get::<_, Option<i64>>(10)?
                    .filter(|h| u32::try_from(*h).is_ok_and(|h| h > 0)),
                bytes: size.filter(|b| *b >= 0),
                position: lat.zip(lon).filter(|(lat, lon)| {
                    (-90.0..=90.0).contains(lat) && (-180.0..=180.0).contains(lon)
                }),
                versions: Vec::new(),
            })
        })
        .optional()
        .map_err(sql)?;
    let Some(mut d) = d else { return Ok(None) };
    let mut stmt = conn
        .prepare(&format!(
            "SELECT v.seq, CASE WHEN length(CAST(f.name AS BLOB)) <= {TEXT_MAX} THEN f.name END \
             FROM version v JOIN file f ON f.id = v.file_id WHERE v.item_id = ?1 ORDER BY v.seq LIMIT 100"
        ))
        .map_err(sql)?;
    d.versions = stmt
        .query_map([id], |r| {
            Ok(Version {
                seq: r.get(0)?,
                name: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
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
    let (f, st) = open_file(root, &file.rel_path, None).map_err(|e| {
        let kind = if e.kind() == std::io::ErrorKind::NotFound {
            Kind::Io
        } else {
            Kind::Unsafe
        };
        Error::new(kind, format!("{}: {e}", file.rel_path.display()))
    })?;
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

/// The result of [`trash`] or [`restore`]: the items that moved, and a reason for each item that did not.
#[derive(Debug, Default, PartialEq)]
pub struct Moved {
    pub done: Vec<i64>,
    pub failed: Vec<(i64, String)>,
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

/// The wait of [`trash`], [`restore`] and [`finish_trash`] for the lock of `.vernicia/trash`.
const TRASH_LOCK_WAIT: Duration = Duration::from_secs(1);

/// The library folder and `.vernicia/trash` (mode 0700) of `db`, with no symlink follow, and the lock of the trash
/// folder: `flock(LOCK_EX)` on a new descriptor of it. `.vernicia` must be the folder that `db` has open. One holder at
/// a time, also between two processes: thus a recovery never reads an item while another call moves its files.
/// `Ok(None)` when another holder keeps the lock for more than [`TRASH_LOCK_WAIT`]. A library with a path longer than
/// 4096 bytes in its rows ([`Db::long_paths`]) is refused: each check of a shared path is an index search, and an
/// index search loads each long key on its way.
struct Bin {
    root: OwnedFd,
    trash: OwnedFd,
    _lock: OwnedFd,
}

fn open_bin(db: &Db) -> Result<Option<Bin>, Error> {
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
fn open_bin_now(db: &Db) -> Result<Bin, Error> {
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
    let (parent, name) = split(&p);
    match open_dirs(lib, parent, false)
        .and_then(|d| rustix::fs::statat(&d, name, AtFlags::SYMLINK_NOFOLLOW))
    {
        Ok(st) => Ok(FileType::from_raw_mode(st.st_mode) == FileType::RegularFile),
        Err(Errno::NOENT | Errno::NOTDIR) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Moves the files `paths` of item `id` from the library folder to its trash folder, or back with `back`. On an error,
/// the files go back, and the error names the file. With `back`, only the files that this call moved go to the trash
/// again: a crafted row can give the item a live file (B7), and a file that is only at its library path must stay. A
/// file that was at both names is in the trash only after that. The flag of the error is false when a file did not go
/// back: then the item has files at both places.
fn move_item(bin: &Bin, id: i64, paths: &[PathBuf], back: bool) -> Result<(), (String, bool)> {
    let step = |p: &PathBuf, back: bool| {
        let (root, trash, t) = (bin.root.as_fd(), bin.trash.as_fd(), binned(id, p));
        match back {
            true => move_file(trash, &t, root, p),
            false => move_file(root, p, trash, &t),
        }
    };
    let mut undo = Vec::new();
    for p in paths {
        let moved = step(p, back);
        if let Err(e) = moved {
            let mut back_all = true;
            for done in undo {
                if let Err(b) = step(done, !back) {
                    back_all = false;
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
            return Err((
                format!("{}: {e}", shown(p.as_os_str().as_bytes())),
                back_all,
            ));
        }
        if !back || moved == Ok(true) {
            undo.push(p);
        }
    }
    Ok(())
}

/// Sets `trashed_at` of each item of `ids` to `at`, in one transaction. An item keeps its first trash time.
fn set_trashed(db: &Db, ids: Vec<i64>, at: Option<i64>) -> Result<(), Error> {
    if ids.is_empty() {
        return Ok(());
    }
    db.writer()
        .call(move |c| {
            let tx = c.transaction().map_err(sql)?;
            {
                let mut stmt = tx
                    .prepare(
                        "UPDATE item SET trashed_at = ?1 WHERE id = ?2 \
                         AND (trashed_at IS NULL) = (?1 IS NOT NULL)",
                    )
                    .map_err(sql)?;
                for id in ids {
                    stmt.execute(rusqlite::params![at, id]).map_err(sql)?;
                }
            }
            tx.commit().map_err(sql)
        })
        .recv()
        .map_err(|_| Error::new(Kind::Writer, "the writer job stopped"))?
}

/// The file lists of `ids`. An item whose list fails the check goes into `failed`.
fn lists(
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

/// LIB-012: moves the items `ids` with each file (each version and its sidecars) to `.vernicia/trash/<id>/<path>`.
/// No file is deleted. The item gets `trashed_at` first, and then its files move. An item whose files do not all move
/// gets its moved files back, and it leaves the trash. When a file does not go back, the item stays in the trash, so
/// that a restore puts all its files back. A trashed cover of a burst set gives its place to the next frame (the
/// triggers of the schema). The call holds the lock of the trash folder, and it fails when another holder keeps the
/// lock. Run it on a worker thread.
pub fn trash(db: &Db, ids: &[i64]) -> Result<Moved, Error> {
    let bin = open_bin_now(db)?;
    let mut m = Moved::default();
    let items = lists(db, ids, &mut m.failed)?;
    set_trashed(
        db,
        items.iter().map(|i| i.0).collect(),
        Some(crate::db::now_ms()),
    )?;
    failpoint!("trash-after-mark");
    let mut back = Vec::new();
    for (id, paths) in items {
        match move_item(&bin, id, &paths, false) {
            Ok(()) => m.done.push(id),
            Err((e, back_all)) => {
                if back_all {
                    back.push(id);
                }
                m.failed.push((id, e));
            }
        }
    }
    // After the mark, an error goes into `failed`: `done` tells the caller what moved.
    if let Err(e) = set_trashed(db, back.clone(), None) {
        for f in m.failed.iter_mut().filter(|f| back.contains(&f.0)) {
            f.1 += &format!("; the item stays in the trash: {e}");
        }
    }
    Ok(m)
}

/// LIB-012: moves the files of the items `ids` back from the trash to their paths, and then clears `trashed_at`. A
/// file at the path of a restore stays, and its item stays in the trash. A restored frame of a burst set is a frame
/// again, not the cover. The call holds the lock of the trash folder, and it fails when another holder keeps the lock.
/// Run it on a worker thread.
pub fn restore(db: &Db, ids: &[i64]) -> Result<Moved, Error> {
    let bin = open_bin_now(db)?;
    let mut m = Moved::default();
    let items = lists(db, ids, &mut m.failed)?;
    Ok(restore_items(db, &bin, items, m))
}

/// The moves of [`restore`] and [`finish_trash`] under the lock `bin`.
fn restore_items(db: &Db, bin: &Bin, items: Vec<(i64, Vec<PathBuf>)>, mut m: Moved) -> Moved {
    for (id, paths) in items {
        match move_item(bin, id, &paths, true) {
            Ok(()) => m.done.push(id),
            Err((e, _)) => m.failed.push((id, e)),
        }
    }
    failpoint!("restore-after-move");
    // After the moves, an error goes into `failed`. The item stays in the trash, and the next start clears its mark
    // (`finish_trash`).
    if let Err(e) = set_trashed(db, m.done.clone(), None) {
        for id in m.done.drain(..) {
            m.failed
                .push((id, format!("the item stays in the trash: {e}")));
        }
    }
    m
}

/// The start recovery of the trash (LIB-012), for each item with `trashed_at`:
///
/// - No file of the item is in its trash folder: a crash or an error stopped the trash before its first move, or the
///   restore after its last move, or another program wrote the mark. The mark goes, the item is in the grid again,
///   and no file moves.
/// - Some files are in the trash folder, and a file is at its library path only, or at both names as one file (a crash
///   after the link): the files in the trash folder go back as in [`restore`], and the mark goes. The recovery never
///   moves a file that is only at its library path: a crafted row can give a live file to an item in the trash (B7).
/// - The files are in the trash folder only: the item does not change. A file at neither place does not count.
/// - A stat fails with another error than "no such file" or "not a folder": it is not known where the files are. The
///   item goes into `failed`, its mark stays, and no file moves.
///
/// Thus a second call changes nothing. No folder is made for an item whose files do not move. The call holds the lock
/// of the trash folder. When another holder keeps the lock, it does nothing: a trash or a restore runs now. Run it on
/// a worker thread, after the open of the database.
pub fn finish_trash(db: &Db) -> Result<Moved, Error> {
    let Some(bin) = open_bin(db)? else {
        log(
            Level::Warn,
            "trash",
            "the recovery of the trash does not run: another holder has the lock of the trash folder",
        );
        return Ok(Moved::default());
    };
    let ids: Vec<i64> = {
        let reader = db.reader()?;
        let mut stmt = reader
            .prepare("SELECT id FROM item WHERE trashed_at IS NOT NULL")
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
    let at = |dir: BorrowedFd<'_>, rel: &Path| {
        let (parent, name) = split(rel);
        match open_dirs(dir, parent, false)
            .and_then(|d| rustix::fs::statat(&d, name, AtFlags::SYMLINK_NOFOLLOW))
        {
            Ok(st) => Ok(
                (FileType::from_raw_mode(st.st_mode) == FileType::RegularFile)
                    .then(|| file_id(&st)),
            ),
            Err(Errno::NOENT | Errno::NOTDIR) => Ok(None),
            Err(e) => Err(format!("{}: {e}", shown(rel.as_os_str().as_bytes()))),
        }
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
    if let Err(e) = set_trashed(db, clear.clone(), None) {
        m.failed.extend(
            clear
                .into_iter()
                .map(|id| (id, format!("the mark stays: {e}"))),
        );
    }
    Ok(restore_items(db, &bin, undo, m))
}
