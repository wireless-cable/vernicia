//! The trash (LIB-012): the move of an item to the trash of the desktop and back, the look at what the file manager did
//! there, and the list, the delete for good and the import for the page of the trash (LIB-051).
//!
//! Each file of an item is an entry of its own in the trash, with an info file that names its first path. A row in
//! `trash_file` ties it to its item. vernicia only gives a file another name on its drive: it never copies a file to a trash,
//! and it never deletes one in place of a move. The trash is the first of these that takes the file: `Trash` in the data
//! folder of the user, `.Trash/<uid>` and `.Trash-<uid>` of the drive, and the folders `files` and `info` in `.vernicia/trash`.
//!
//! Order of a move: the mark `trashed_at` and the rows, the info files, the files, and then the end of `moving` in the rows.
//! Order of a restore: for each file the file and then its info file, and at the end the rows and the mark. [`refresh`] ends
//! or undoes a move or a restore that stopped.
//!
//! Other programs write into the trash at each time, and the content is hostile (B10). A file is the file of its row only
//! with the name, the size, the modification time and the first path of the row. Each write goes through the open folders of
//! [`desktop_trash::Trashes`], after a second compare. A rename and a delete work by name, so a change between the
//! compare and the call cannot be seen. After a rename, vernicia compares the file again. A file that is not in the trash is
//! no proof of a delete: see [`refresh`].
//!
//! Each call holds the lock of `.vernicia/trash`. Run each call on a worker thread.
//!
//! The numbered folders in `.vernicia/trash` are the trash of older versions. An item with a mark and no row in
//! `trash_file` has its files there, and `item` moves them back.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::Write;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use rustix::fs::{AtFlags, FileType, Mode, OFlags, RenameFlags, Stat, StatxFlags, statat};
use rustix::io::Errno;
use vernicia_failpoint::failpoint;

use crate::db::{Db, Error, Kind, sql};
use crate::desktop_trash::{self, Drives, Entry, Identity, Place, Trash, Trashes};
use crate::import::{self, MediaKind, db_rel, file_id, open_beneath, open_dirs, open_root, split};
use crate::item::{self, Bin, Moved};
use crate::log::{Level, log};
use crate::pinned::mtime_ns;
use crate::series::{self, Before};
use crate::work::Count;

/// The items of one transaction.
const BATCH: usize = 64;
/// With more files than this in a batch, one flush of the file system is faster than a flush of each info file.
const SYNC_EACH: usize = 16;
/// The longest name in a trash: the info file has it with `.trashinfo`, and a name has at most 255 bytes.
const NAME_MAX: usize = 255 - INFO.len();
const INFO: &str = ".trashinfo";

/// The reason for a file that another program took from the trash.
const GONE: &str = "it is not in the trash now";
/// The reason for a file or an item that is not the one of the list.
const CHANGED: &str = "it changed after the page showed it";
/// The reason for a photo that stays because the place of one of its files is not known.
const LOST: &str = "vernicia cannot find each file of this photo, so this entry stays";
/// The reason for a photo whose record belongs to a file in the library too.
const COPY: &str = "a copy of this photo is at its first path in the library folder. Move or delete the copy first";

/// Where the trash of the desktop can be. Only the app knows it, so a test never finds the trash of the user.
#[derive(Debug, Clone)]
pub struct Desk {
    /// `$XDG_DATA_HOME`. Empty for none.
    data_home: PathBuf,
    /// The file with the mount table. `None`: no drive has a trash.
    mounts: Option<PathBuf>,
    uid: u32,
}

impl Desk {
    /// `mounts` is `/proc/self/mountinfo`, or a file with the same content. A relative `data_home` counts as none, as the
    /// specification of the base folders says.
    pub fn new(data_home: impl Into<PathBuf>, mounts: Option<PathBuf>) -> Self {
        let home: PathBuf = data_home.into();
        Self {
            data_home: match home.is_absolute() {
                true => home,
                false => PathBuf::new(),
            },
            mounts,
            uid: rustix::process::geteuid().as_raw(),
        }
    }

    /// No trash of the desktop: each file goes to the own trash in the library folder.
    pub fn none() -> Self {
        Self::new("", None)
    }

    fn drives(&self) -> Drives {
        let Some(path) = &self.mounts else {
            return Drives::default();
        };
        match std::fs::read(path) {
            Ok(text) => desktop_trash::drives(&text),
            Err(e) => {
                let text = format!("the mount table {}: {e}", path.display());
                log(Level::Warn, "trash", &text);
                Drives::default()
            }
        }
    }

    /// All trash folders of the user and the own one of the library.
    fn all(&self, db: &Db) -> Trashes {
        Trashes::find(
            &self.data_home,
            self.uid,
            &self.drives(),
            Some(db.library()),
        )
    }

    /// The trash folders that can have files of the library: no other drive wakes up.
    fn near(&self, db: &Db, bin: &Bin) -> Trashes {
        let mnt = import::mnt_id(bin.root.as_fd()).ok();
        let mut drives = self.drives();
        drives.left_out.clear();
        drives
            .list
            .retain(|d| Some(d.id) == mnt || d.point.starts_with(db.library()));
        Trashes::find(&self.data_home, self.uid, &drives, Some(db.library()))
    }
}

/// The words for the user for the error `e` of a file operation.
fn plain(e: Errno) -> String {
    match e {
        Errno::ROFS => "the drive is read-only".into(),
        Errno::ACCESS | Errno::PERM => "vernicia has no permission to change this folder".into(),
        Errno::NOSPC | Errno::DQUOT => "the drive is full".into(),
        Errno::XDEV => "the two folders are on different drives".into(),
        Errno::EXIST => "another file is at this path".into(),
        Errno::NOENT => "the file is not there now".into(),
        Errno::NOTDIR | Errno::LOOP => "a link or a file is in the place of a folder".into(),
        Errno::IO => "the drive gives an error".into(),
        Errno::NAMETOOLONG => "the name is too long for this drive".into(),
        e => no_code(&e.to_string()),
    }
}

/// `text` without the error numbers that the standard library puts into the text of a system error.
pub fn no_code(text: &str) -> String {
    const CODE: &str = " (os error ";
    let mut out = text.to_owned();
    while let Some(i) = out.find(CODE)
        && let Some(end) = out[i..].find(')')
    {
        out.replace_range(i..=i + end, "");
    }
    out
}

fn shown(rel: &Path) -> String {
    import::shown(rel.as_os_str().as_bytes())
}

/// One row of `trash_file`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Row {
    item: i64,
    rel: PathBuf,
    place: Place,
    name: OsString,
    first: PathBuf,
    folder: Option<i64>,
    size: u64,
    mtime: i64,
    moving: bool,
    /// The file of a version, not a sidecar.
    version: bool,
    /// The hash of the import.
    sha: Option<[u8; 32]>,
}

fn number(p: Place) -> i64 {
    match p {
        Place::Home => 0,
        Place::Drive => 1,
        Place::Library => 2,
    }
}

/// The rows of item `id`, the files of the versions first. `paths` are the checked paths of the item: a row with another
/// path, or with a name that is not one plain name, gives `Err` (B7).
fn rows(c: &Connection, id: i64, paths: &[PathBuf]) -> Result<Result<Vec<Row>, String>, Error> {
    let mut stmt = c
        .prepare_cached(
            "SELECT t.rel_path, t.place, t.name, t.first_path, t.folder, t.size, t.mtime, t.moving, f.id IS NOT NULL, \
               coalesce(f.sha256, s.sha256) \
             FROM trash_file t LEFT JOIN file f ON f.rel_path = t.rel_path \
             LEFT JOIN sidecar s ON s.rel_path = t.rel_path WHERE t.item_id = ?1 ORDER BY f.id IS NULL, t.id",
        )
        .map_err(sql)?;
    let path = |b: Vec<u8>| PathBuf::from(OsString::from_vec(b));
    let rows: Vec<Row> = stmt
        .query_map([id], |r| {
            Ok(Row {
                item: id,
                rel: path(r.get(0)?),
                place: match r.get(1)? {
                    0 => Place::Home,
                    1 => Place::Drive,
                    _ => Place::Library,
                },
                name: OsString::from_vec(r.get(2)?),
                first: path(r.get(3)?),
                folder: r.get(4)?,
                size: r.get::<_, i64>(5)? as u64,
                mtime: r.get(6)?,
                moving: r.get(7)?,
                version: r.get(8)?,
                sha: r
                    .get::<_, Option<Vec<u8>>>(9)?
                    .and_then(|s| s.try_into().ok()),
            })
        })
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)?;
    let name_ok = |n: &OsStr| {
        let b = n.as_bytes();
        !matches!(b, b"" | b"." | b"..") && !b.contains(&b'/') && !b.contains(&0)
    };
    let known: HashSet<&PathBuf> = paths.iter().collect();
    Ok(
        match rows
            .iter()
            .all(|r| name_ok(&r.name) && known.contains(&r.rel))
        {
            true => Ok(rows),
            false => {
                Err("the library database has a wrong record of its files in the trash".into())
            }
        },
    )
}

/// Runs `f` in a transaction on the writer thread.
fn write<R: Send + 'static>(
    db: &Db,
    f: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<R> + Send + 'static,
) -> Result<R, Error> {
    db.writer()
        .call(move |c| {
            let tx = c.transaction().map_err(sql)?;
            let r = f(&tx).map_err(sql)?;
            tx.commit().map_err(sql)?;
            Ok(r)
        })
        .recv()
        .map_err(|_| Error::new(Kind::Writer, "the writer job stopped"))?
}

fn insert(tx: &Transaction<'_>, r: &Row) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "INSERT INTO trash_file (item_id, rel_path, place, name, first_path, folder, size, mtime, moving) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) \
         ON CONFLICT (item_id, rel_path) DO UPDATE SET place = ?3, name = ?4, first_path = ?5, folder = ?6, size = ?7, \
         mtime = ?8, moving = ?9",
    )?
    .execute(params![
        r.item,
        r.rel.as_os_str().as_bytes(),
        number(r.place),
        r.name.as_bytes(),
        r.first.as_os_str().as_bytes(),
        r.folder,
        r.size as i64,
        r.mtime,
        r.moving
    ])
    .map(drop)
}

/// An item that leaves the trash, with the rows that stay: vernicia did not find these files, or they could not move. See
/// [`come_back`].
pub(crate) type Stay = (i64, Vec<Row>);

/// The items `items` are out of the trash: their mark goes, and their rows go except the ones that stay.
pub(crate) fn live(db: &Db, items: Vec<Stay>) -> Result<(), Error> {
    if items.is_empty() {
        return Ok(());
    }
    write(db, move |tx| {
        for (id, stay) in items {
            tx.execute("DELETE FROM trash_file WHERE item_id = ?1", [id])?;
            stay.iter().try_for_each(|r| insert(tx, r))?;
            tx.execute("UPDATE item SET trashed_at = NULL WHERE id = ?1", [id])?;
        }
        Ok(())
    })
}

/// Each file of the items `ids` is in the trash: their move is at its end.
fn end_moves(db: &Db, ids: Vec<i64>) -> Result<(), Error> {
    if ids.is_empty() {
        return Ok(());
    }
    write(db, move |tx| {
        for id in ids {
            tx.execute("UPDATE trash_file SET moving = 0 WHERE item_id = ?1", [id])?;
        }
        Ok(())
    })
}

/// The paths of the versions of item `id` with no row in `rows`: the file was not in the library folder at the move. The caller
/// has the item from `item::lists`, so each path is checked.
fn loose(c: &Connection, id: i64, rows: &[Row]) -> Result<Vec<PathBuf>, Error> {
    let mut stmt = c
        .prepare_cached(
            "SELECT DISTINCT f.rel_path FROM version v JOIN file f ON f.id = v.file_id WHERE v.item_id = ?1",
        )
        .map_err(sql)?;
    let paths: Vec<Vec<u8>> = stmt
        .query_map([id], |r| r.get(0))
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)?;
    let paths = paths
        .into_iter()
        .map(|p| PathBuf::from(OsString::from_vec(p)));
    Ok(paths.filter(|p| rows.iter().all(|r| r.rel != *p)).collect())
}

/// Deletes the rows of the items `ids` in the trash. The hash of the import stays, so a new import of the same bytes is
/// "deleted before" (LIB-016). Gives the hashes of their files, for the purge of their thumbnails. The hash of a file that another item
/// has too is not there: the thumbnail is the one of both.
fn forget(db: &Db, ids: Vec<i64>) -> Result<Vec<[u8; 32]>, Error> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    write(db, move |tx| {
        let mut out = Vec::new();
        for id in ids {
            let mut files = tx.prepare_cached(
                "SELECT f.sha256 FROM version v JOIN file f ON f.id = v.file_id JOIN item i ON i.id = v.item_id \
                 WHERE i.id = ?1 AND i.trashed_at IS NOT NULL",
            )?;
            let shas = files.query_map([id], |r| r.get::<_, Vec<u8>>(0))?;
            for sha in shas {
                out.extend(<[u8; 32]>::try_from(sha?));
            }
            tx.execute(
                "DELETE FROM sidecar WHERE file_id IN (SELECT v.file_id FROM version v JOIN item i ON i.id = v.item_id \
                 WHERE i.id = ?1 AND i.trashed_at IS NOT NULL)",
                [id],
            )?;
            tx.execute(
                "DELETE FROM item WHERE id = ?1 AND trashed_at IS NOT NULL",
                [id],
            )?;
        }
        let mut other = tx.prepare("SELECT 1 FROM file WHERE sha256 = ?1")?;
        let mut last = Vec::with_capacity(out.len());
        for sha in out {
            if !other.exists([sha])? {
                last.push(sha);
            }
        }
        Ok(last)
    })
}

/// The birth time of the folder `fd` in nanoseconds. It stays over a new start of the system, and another folder has another
/// one. `None` when the file system has none.
fn born(fd: &OwnedFd) -> Option<i64> {
    let st = rustix::fs::statx(fd, "", AtFlags::EMPTY_PATH, StatxFlags::BTIME).ok()?;
    if st.stx_mask & StatxFlags::BTIME.bits() == 0 {
        return None;
    }
    st.stx_btime
        .tv_sec
        .checked_mul(1_000_000_000)?
        .checked_add(st.stx_btime.tv_nsec.into())
}

fn regular(st: &Stat) -> bool {
    FileType::from_raw_mode(st.st_mode) == FileType::RegularFile
}

/// The state of the file of a row in the open trash folders.
enum At {
    /// The file is there: the index of its trash and its status.
    Here(usize, Stat),
    /// The trash of the row is open, and it has no file with this name.
    Gone,
    /// Another file has the name, or the trash of the row is not open. This proves nothing.
    Unknown,
}

/// Looks for the file of `r`. With `sure`, its info file must have the first path of the row. An info file that is absent
/// or bad is no reason against the file when its content has the hash of the import.
fn look(set: &Trashes, r: &Row, sure: bool) -> At {
    let mut gone = false;
    for (i, t) in set.list.iter().enumerate().filter(|t| t.1.place == r.place) {
        match statat(&t.files, &r.name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st)
                if regular(&st)
                    && (st.st_size as u64, mtime_ns(&st)) == (r.size, r.mtime)
                    && st.st_uid == set.uid
                    && (!sure || ours(t, r, &st, set.uid)) =>
            {
                return At::Here(i, st);
            }
            Err(Errno::NOENT) => gone |= r.folder.is_some() && born(&t.files) == r.folder,
            _ => {}
        }
    }
    match gone {
        true => At::Gone,
        false => At::Unknown,
    }
}

fn ours(t: &Trash, r: &Row, st: &Stat, uid: u32) -> bool {
    match t.info(&r.name, uid).0 {
        Some(first) => first == r.first,
        None => r.sha.is_some_and(|sha| {
            import::open_file(t.files.as_fd(), Path::new(&r.name), Some(file_id(st)))
                .and_then(|(f, _)| import::sha256(f, &import::NO_CANCEL))
                .is_ok_and(|got| got == sha)
        }),
    }
}

/// The entry at the library path `rel`. `None` only when nothing is there.
fn in_library(root: BorrowedFd<'_>, rel: &Path) -> Result<Option<Stat>, String> {
    match import::stat_beneath(root, rel) {
        Ok(st) => Ok(Some(st)),
        Err(Errno::NOENT) => Ok(None),
        Err(e) => Err(format!("{}: {}", shown(rel), plain(e))),
    }
}

/// `renameat2` with `RENAME_NOREPLACE` and the fault seam of the IT tier: `VERNICIA_IT_RENAME_ERRNO=<errno>` makes it fail with
/// that error, as on a file system without this rename.
fn rename(
    from: BorrowedFd<'_>,
    a: &OsStr,
    to: BorrowedFd<'_>,
    b: &OsStr,
) -> rustix::io::Result<()> {
    #[cfg(feature = "it")]
    if let Some(e) = std::env::var("VERNICIA_IT_RENAME_ERRNO")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        return Err(Errno::from_raw_os_error(e));
    }
    rustix::fs::renameat_with(from, a, to, b, RenameFlags::NOREPLACE)
}

/// Moves the file `id` from the name `a` in `from` to the name `b` in `to`, and never replaces a file. A file system with
/// no such rename gets a second name and then loses the first one.
fn rename_new(
    from: impl AsFd,
    a: &OsStr,
    to: impl AsFd,
    b: &OsStr,
    id: (u64, u64),
) -> rustix::io::Result<()> {
    match rename(from.as_fd(), a, to.as_fd(), b) {
        Err(Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP) => {
            return link_new(from.as_fd(), a, to.as_fd(), b, id);
        }
        r => r?,
    }
    if import::is_file(to.as_fd(), b, id) {
        return Ok(());
    }
    // Another program changed the name before the move: its file goes back.
    let _ = rustix::fs::renameat_with(&to, b, &from, a, RenameFlags::NOREPLACE);
    Err(Errno::STALE)
}

/// [`rename_new`] with a second name. When another program changed the name `a` before the link, its file keeps `a` and loses
/// the second name.
fn link_new(
    from: BorrowedFd<'_>,
    a: &OsStr,
    to: BorrowedFd<'_>,
    b: &OsStr,
    id: (u64, u64),
) -> rustix::io::Result<()> {
    rustix::fs::linkat(from, a, to, b, AtFlags::empty())?;
    failpoint!("trash-after-link");
    let moved = match import::is_file(to, b, id) {
        true => rustix::fs::unlinkat(from, a, AtFlags::empty()),
        false => Err(Errno::STALE),
    };
    moved.inspect_err(|_| {
        let _ = rustix::fs::unlinkat(to, b, AtFlags::empty());
    })
}

fn info_name(name: &OsStr) -> OsString {
    let mut n = name.to_owned();
    n.push(INFO);
    n
}

/// The text of an info file. Each byte that has a meaning in a URL or is not ASCII is escaped.
fn info_text(first: &Path, date: &str) -> Vec<u8> {
    let mut out = b"[Trash Info]\nPath=".to_vec();
    for b in first.as_os_str().as_bytes() {
        match b {
            b'/' | b'-' | b'_' | b'.' | b'~' => out.push(*b),
            b if b.is_ascii_alphanumeric() => out.push(*b),
            b => out.extend(format!("%{b:02X}").bytes()),
        }
    }
    out.extend(format!("\nDeletionDate={date}\n").bytes());
    out
}

/// Makes the info file of the name `name`. It never replaces one. After an error, no part of it stays.
fn write_info(t: &Trash, name: &OsStr, text: &[u8], sync: bool) -> rustix::io::Result<()> {
    let dir = t.info.as_ref().ok_or(Errno::NOENT)?;
    let name = info_name(name);
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut f = File::from(rustix::fs::openat(
        dir,
        &name,
        flags,
        Mode::from_raw_mode(0o600),
    )?);
    let done = f.write_all(text).and_then(|()| match sync {
        true => f.sync_all(),
        false => Ok(()),
    });
    done.map_err(|e| {
        let _ = rustix::fs::unlinkat(dir, &name, AtFlags::empty());
        Errno::from_io_error(&e).unwrap_or(Errno::IO)
    })
}

/// Deletes the info file of `name` when it has the first path `first` and no file has the name in the trash.
fn drop_info(t: &Trash, name: &OsStr, first: &Path, uid: u32) {
    let absent = matches!(
        statat(&t.files, name, AtFlags::SYMLINK_NOFOLLOW),
        Err(Errno::NOENT)
    );
    if let (true, Some(dir)) = (absent, &t.info)
        && t.info(name, uid).0.as_deref() == Some(first)
    {
        let _ = rustix::fs::unlinkat(dir, info_name(name), AtFlags::empty());
    }
}

/// [`drop_info`] for a row whose file is not in the trash.
fn drop_row_info(set: &Trashes, r: &Row) {
    for t in set.list.iter().filter(|t| t.place == r.place && !t.exposed) {
        drop_info(t, &r.name, &r.first, set.uid);
    }
}

/// Moves the file of `r` from the trash `t` to its library path. `st` is its status from [`look`]. `Ok` also when the file has
/// both names: then the name in the trash goes.
fn bring(set: &Trashes, t: &Trash, root: BorrowedFd<'_>, r: &Row, st: &Stat) -> Result<(), String> {
    let fail = |why: String| format!("{}: {why}", shown(&r.rel));
    if t.exposed {
        return Err(fail("other users can change its trash folder".into()));
    }
    let (parent, base) = split(&r.rel);
    let dir = open_dirs(root, parent, true).map_err(|e| fail(plain(e)))?;
    let now = statat(&t.files, &r.name, AtFlags::SYMLINK_NOFOLLOW);
    // With no info file, `look` compared the content, and the identity tells that it is the same.
    let other = |first: PathBuf| first != r.first;
    if !now.is_ok_and(|n| Identity::of(&n) == Identity::of(st))
        || t.info(&r.name, set.uid).0.is_some_and(other)
    {
        return Err(fail(GONE.into()));
    }
    match statat(&dir, base, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(at) if file_id(&at) == file_id(st) => {
            rustix::fs::unlinkat(&t.files, &r.name, AtFlags::empty())
                .map_err(|e| fail(plain(e)))?;
        }
        Ok(_) => return Err(fail("another file is at its first path".into())),
        Err(Errno::NOENT) => match rename_new(&t.files, &r.name, &dir, base, file_id(st)) {
            Err(Errno::EXIST) => return Err(fail("another file is at its first path".into())),
            r => r.map_err(|e| fail(plain(e)))?,
        },
        Err(e) => return Err(fail(plain(e))),
    }
    failpoint!("restore-after-file");
    drop_info(t, &r.name, &r.first, set.uid);
    failpoint!("restore-after-info");
    Ok(())
}

/// The name number `n` for the file `base` in a trash: `a.jpg`, `a.2.jpg`, `a.3.jpg`, as the file manager makes them. A long
/// name loses the end of its stem, never its extension.
fn nth(base: &OsStr, n: u32) -> OsString {
    let (stem, ext) = import::stem_ext(base.as_bytes());
    let mut end = match n {
        1 => Vec::new(),
        n => format!(".{n}").into_bytes(),
    };
    // A long extension is no extension.
    let (stem, ext) = match ext {
        Some(e) if e.len() > 32 => (base.as_bytes(), None),
        e => (stem, e),
    };
    if let Some(e) = ext {
        end.push(b'.');
        end.extend(e);
    }
    let mut cut = stem.len().min(NAME_MAX - end.len());
    // Not in the middle of a character.
    if let Ok(s) = std::str::from_utf8(stem) {
        cut = s.floor_char_boundary(cut);
    }
    let mut out = stem[..cut].to_vec();
    out.extend(end);
    OsString::from_vec(out)
}

/// A file on its way to a trash.
struct Go {
    row: Row,
    /// The step of [`Put::spot`] and the index of its trash in [`Put::set`].
    step: u8,
    at: usize,
    id: Identity,
    /// The file is in the trash.
    moved: bool,
}

/// The moves of one [`trash`] call.
struct Put<'a> {
    db: &'a Db,
    bin: &'a Bin,
    desk: &'a Desk,
    drives: Drives,
    /// The trash folders that this call opened or made.
    set: Trashes,
    /// The trash of a mount, a device and a step.
    spots: HashMap<(u64, u64, u8), Option<usize>>,
    /// The number of the last name of a file name in a trash.
    names: HashMap<(usize, OsString), u32>,
    /// Why the last trash did not take a file.
    why: String,
    date: String,
    /// Each item must be another picture of the series with this main picture.
    main: Option<i64>,
}

impl Put<'_> {
    /// The trash number `step` for a file in the folder `dir`: 0 of the user, 1 and 2 of the drive, 3 of the library. It makes
    /// the folders of the trash with mode 0700. The trash must be on the mount and the device of the file, else a move is a
    /// copy. `None` when vernicia cannot use it.
    fn spot(&mut self, dir: &OwnedFd, step: u8) -> Option<usize> {
        let mnt = import::mnt_id(dir.as_fd()).ok()?;
        let dev = file_id(&rustix::fs::fstat(dir).ok()?).0;
        if let Some(at) = self.spots.get(&(mnt, dev, step)) {
            return *at;
        }
        let at = self.open_spot(mnt, dev, step).unwrap_or_else(|e| {
            self.why = plain(e);
            None
        });
        self.spots.insert((mnt, dev, step), at);
        at
    }

    fn open_spot(&mut self, mnt: u64, dev: u64, step: u8) -> rustix::io::Result<Option<usize>> {
        let here = |fd: &OwnedFd| -> rustix::io::Result<bool> {
            Ok(import::mnt_id(fd.as_fd())? == mnt && file_id(&rustix::fs::fstat(fd)?).0 == dev)
        };
        let uid = self.desk.uid;
        let same = |dir: &OwnedFd| open_beneath(dir.as_fd(), Path::new("."), true);
        let (place, top, path, parent, rel) = match step {
            0 => {
                let home = &self.desk.data_home;
                if home.as_os_str().is_empty() {
                    return Ok(None);
                }
                use std::os::unix::fs::DirBuilderExt;
                let mut make = std::fs::DirBuilder::new();
                let _ = make.recursive(true).mode(0o700).create(home);
                let top = open_root(home)?;
                let parent = same(&top)?;
                (Place::Home, top, home.clone(), parent, "Trash".into())
            }
            1 | 2 => {
                let Some(d) = self.drives.list.iter().find(|d| d.id == mnt) else {
                    return Ok(None);
                };
                let top = open_root(&d.point)?;
                let shared = Path::new(".Trash");
                let (parent, rel) = match step {
                    1 => match open_beneath(top.as_fd(), shared, true) {
                        Err(Errno::NOENT) => return Ok(None),
                        fd => {
                            let fd = fd?;
                            let st = rustix::fs::fstat(&fd)?;
                            let safe = st.st_mode & 0o1000 != 0 && [0, uid].contains(&st.st_uid);
                            if !safe {
                                return Ok(None);
                            }
                            (fd, shared.join(uid.to_string()))
                        }
                    },
                    _ => (same(&top)?, PathBuf::from(format!(".Trash-{uid}"))),
                };
                (Place::Drive, top, d.point.clone(), parent, rel)
            }
            _ => {
                let library = self.db.library();
                let rel = Path::new(crate::db::DIR).join(item::TRASH);
                let top = open_root(library)?;
                let parent = open_beneath(top.as_fd(), Path::new(crate::db::DIR), true)?;
                (Place::Library, top, library.to_owned(), parent, rel)
            }
        };
        // Only a trash on the drive of the file gets new folders.
        if !here(&top)? {
            return Ok(None);
        }
        let make = |dir: BorrowedFd<'_>, name: &OsStr| -> rustix::io::Result<OwnedFd> {
            match rustix::fs::mkdirat(dir, name, Mode::RWXU) {
                Ok(()) | Err(Errno::EXIST) => open_beneath(dir, Path::new(name), true),
                Err(e) => Err(e),
            }
        };
        let dir = make(parent.as_fd(), split(&rel).1)?;
        let id = file_id(&rustix::fs::fstat(make(dir.as_fd(), OsStr::new("files"))?)?);
        make(dir.as_fd(), OsStr::new("info"))?;
        let refused = self.set.refused.len();
        self.set.add(place, Ok(dir), false, &path, &rel);
        if let Some((_, why)) = self.set.refused.get(refused) {
            self.why.clone_from(why);
        }
        let Some(at) = self.set.list.iter().position(|t| t.id == id) else {
            return Ok(None);
        };
        let t = &self.set.list[at];
        if t.exposed {
            self.why = "other users can change its trash folder".into();
            return Ok(None);
        }
        let on = here(&t.files)? && t.info.as_ref().is_some_and(|i| here(i).unwrap_or(false));
        Ok(on.then_some(at))
    }

    /// A free name for `base` in the trash `at`. Each call gives another one.
    fn free_name(&mut self, at: usize, base: &OsStr) -> rustix::io::Result<OsString> {
        let t = &self.set.list[at];
        let n = self.names.entry((at, base.to_owned())).or_default();
        loop {
            *n += 1;
            let name = nth(base, *n);
            let free =
                |dir: &OwnedFd, name: &OsStr| match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
                    Ok(_) => Ok(false),
                    Err(Errno::NOENT) => Ok(true),
                    Err(e) => Err(e),
                };
            let info = t.info.as_ref().ok_or(Errno::NOENT)?;
            if free(&t.files, &name)? && free(info, &info_name(&name))? {
                return Ok(name);
            }
        }
    }

    /// Puts the place and the name of the first trash from `step` that can take the file into `row`.
    fn choose(&mut self, row: &mut Row, dir: &OwnedFd, step: u8) -> Result<(u8, usize), String> {
        let (_, base) = split(&row.rel);
        let base = base.to_owned();
        for step in step..4 {
            let Some(at) = self.spot(dir, step) else {
                continue;
            };
            let t = &self.set.list[at];
            let first = match t.place {
                Place::Home => Some(self.db.library().join(&row.rel)),
                Place::Library => Some(row.rel.clone()),
                // The path from the mount point, with no link.
                Place::Drive => std::fs::read_link(format!("/proc/self/fd/{}", dir.as_raw_fd()))
                    .ok()
                    .and_then(|p| Some(p.strip_prefix(&t.top).ok()?.join(&base))),
            };
            let Some(first) = first.filter(|p| p.as_os_str().len() <= import::DB_PATH_MAX) else {
                self.why = "its path is too long".into();
                continue;
            };
            let (place, folder) = (t.place, born(&t.files));
            match self.free_name(at, &base) {
                Ok(name) => {
                    (row.place, row.folder, row.first, row.name) = (place, folder, first, name);
                    return Ok((step, at));
                }
                Err(e) => self.why = plain(e),
            }
        }
        Err(match self.why.is_empty() {
            true => "no trash is possible on its drive".to_owned(),
            false => format!("no trash is possible on its drive: {}", self.why),
        })
    }

    /// The plan for the file `rel` of item `item`. `None` when no file is there.
    fn plan(&mut self, item: i64, rel: &Path) -> Result<Option<Go>, String> {
        let (parent, base) = split(rel);
        let dir = match open_dirs(self.bin.root.as_fd(), parent, false) {
            Err(Errno::NOENT) => return Ok(None),
            d => d.map_err(plain)?,
        };
        let st = match statat(&dir, base, AtFlags::SYMLINK_NOFOLLOW) {
            Err(Errno::NOENT) => return Ok(None),
            st => st.map_err(plain)?,
        };
        if !regular(&st) {
            return Err("it is not a regular file".into());
        }
        // The page shows no file of another user, so a restore could not find it.
        if st.st_uid != self.desk.uid {
            return Err(desktop_trash::OTHER_USER.into());
        }
        let mut row = Row {
            item,
            rel: rel.to_owned(),
            place: Place::Library,
            name: OsString::new(),
            first: PathBuf::new(),
            folder: None,
            size: st.st_size as u64,
            mtime: mtime_ns(&st),
            moving: true,
            version: true,
            sha: None,
        };
        let (step, at) = self.choose(&mut row, &dir, 0)?;
        Ok(Some(Go {
            row,
            step,
            at,
            id: Identity::of(&st),
            moved: false,
        }))
    }

    /// Another place for `g` after the error `e`: the next name after a collision, else the next trash. The row gets it
    /// before a file does.
    fn other(&mut self, g: &mut Go, dir: &OwnedFd, e: Errno) -> Result<(), String> {
        let step = match e {
            Errno::EXIST => g.step,
            e => {
                self.why = plain(e);
                g.step + 1
            }
        };
        (g.step, g.at) = self.choose(&mut g.row, dir, step)?;
        let row = g.row.clone();
        write(self.db, move |tx| insert(tx, &row)).map_err(|e| e.to_string())
    }

    fn info(&mut self, g: &mut Go, dir: &OwnedFd, sync: bool) -> Result<(), String> {
        loop {
            let text = info_text(&g.row.first, &self.date);
            match write_info(&self.set.list[g.at], &g.row.name, &text, sync) {
                Ok(()) => return Ok(()),
                Err(e) => self.other(g, dir, e)?,
            }
        }
    }

    fn parent(&self, g: &Go) -> Result<OwnedFd, String> {
        open_dirs(self.bin.root.as_fd(), split(&g.row.rel).0, false).map_err(plain)
    }

    /// Moves the file of `g`, which has its info file, to its trash.
    fn send(&mut self, g: &mut Go) -> Result<(), String> {
        let dir = self.parent(g)?;
        let base = split(&g.row.rel).1.to_owned();
        loop {
            let now = statat(&dir, &base, AtFlags::SYMLINK_NOFOLLOW).map_err(plain)?;
            if Identity::of(&now) != g.id {
                return Err("another program changed it now".into());
            }
            let t = &self.set.list[g.at];
            match rename_new(&dir, &base, &t.files, &g.row.name, file_id(&now)) {
                Ok(()) => {
                    g.moved = true;
                    failpoint!("trash-after-file");
                    return Ok(());
                }
                Err(e) => {
                    drop_info(t, &g.row.name, &g.row.first, self.desk.uid);
                    self.other(g, &dir, e)?;
                    self.info(g, &dir, true)?;
                }
            }
        }
    }

    /// The files of `gos` go back, and their info files go. False when a file stays in the trash.
    fn undo(&self, gos: &[Go]) -> bool {
        let mut all = true;
        for g in gos {
            let t = &self.set.list[g.at];
            let back = match g.moved {
                true => statat(&t.files, &g.row.name, AtFlags::SYMLINK_NOFOLLOW)
                    .map_err(plain)
                    .and_then(|st| bring(&self.set, t, self.bin.root.as_fd(), &g.row, &st)),
                false => {
                    drop_info(t, &g.row.name, &g.row.first, self.desk.uid);
                    Ok(())
                }
            };
            if let Err(e) = back {
                all = false;
                let text = format!("a file stays in the trash: {e}");
                log(Level::Warn, "trash", &text);
            }
        }
        all
    }

    fn batch(&mut self, items: &[(i64, Vec<PathBuf>)], m: &mut Moved) -> Result<(), Error> {
        self.date = system_date();
        let mut all: Vec<(i64, Vec<Go>)> = Vec::new();
        for (id, paths) in items {
            self.why.clear();
            let plan = paths.iter().filter_map(|p| {
                let go = self.plan(*id, p).map_err(|e| format!("{}: {e}", shown(p)));
                go.transpose()
            });
            match plan.collect::<Result<Vec<_>, _>>() {
                Ok(gos) => all.push((*id, gos)),
                Err(e) => m.failed.push((*id, e)),
            }
        }
        let now = crate::db::now_ms();
        // The row of a file that an earlier restore did not find stays.
        let mut old: HashMap<i64, Vec<Row>> = HashMap::new();
        {
            let reader = self.db.reader()?;
            for (id, paths) in items {
                old.insert(*id, rows(&reader, *id, paths)?.unwrap_or_default());
            }
        }
        for (id, gos) in &all {
            if let Some(old) = old.get_mut(id) {
                old.retain(|r| gos.iter().all(|g| g.row.rel != r.rel));
            }
        }
        let marks: Vec<Stay> = all
            .iter()
            .map(|(id, gos)| {
                let new = gos.iter().map(|g| g.row.clone());
                (*id, old[id].iter().cloned().chain(new).collect())
            })
            .collect();
        let main = self.main;
        let same = write(self.db, move |tx| {
            // The list of the frames can be old. In this transaction, the series cannot change.
            if let Some(main) = main {
                let mut frame = tx.prepare(
                    "SELECT EXISTS (SELECT 1 FROM item i JOIN burst b ON b.id = i.burst_id \
                       WHERE i.id = ?1 AND i.id <> ?2 AND b.cover_id = ?2 AND b.id = (SELECT burst_id FROM item WHERE id = ?2) \
                       AND i.trashed_at IS NULL AND i.hidden = 0) \
                     AND NOT EXISTS (SELECT 1 FROM vault_op WHERE item_id IN (?1, ?2))",
                )?;
                for (id, _) in &marks {
                    if !frame.query_row([*id, main], |r| r.get::<_, bool>(0))? {
                        return Ok(false);
                    }
                }
            }
            for (id, rows) in marks {
                let q = "UPDATE item SET trashed_at = ?2 WHERE id = ?1 AND trashed_at IS NULL";
                tx.execute(q, [id, now])?;
                tx.execute("DELETE FROM trash_file WHERE item_id = ?1", [id])?;
                rows.iter().try_for_each(|r| insert(tx, r))?;
            }
            Ok(true)
        })?;
        if !same {
            return Err(series::changed());
        }
        failpoint!("trash-after-mark");
        let each = all.iter().map(|i| i.1.len()).sum::<usize>() <= SYNC_EACH;
        let mut failed: HashMap<i64, String> = HashMap::new();
        for (id, gos) in &mut all {
            for g in gos {
                let r = self.parent(g).and_then(|dir| self.info(g, &dir, each));
                if let Err(e) = r {
                    failed.insert(*id, format!("{}: {e}", shown(&g.row.rel)));
                    break;
                }
            }
        }
        if !each {
            for t in &self.set.list {
                let _ = rustix::fs::syncfs(&t.files);
            }
        }
        failpoint!("trash-after-info");
        let (mut done, mut back) = (Vec::new(), Vec::new());
        for (id, mut gos) in all {
            if let std::collections::hash_map::Entry::Vacant(v) = failed.entry(id) {
                let sent = gos.iter_mut().try_for_each(|g| {
                    let r = self.send(g);
                    r.map_err(|e| format!("{}: {e}", shown(&g.row.rel)))
                });
                match sent {
                    Ok(()) => {
                        done.push(id);
                        continue;
                    }
                    Err(e) => drop(v.insert(e)),
                }
            }
            // A file that does not go back keeps the rows and the mark: the next start tries again.
            if self.undo(&gos) {
                back.push(id);
            }
        }
        m.done.extend(&done);
        if let Err(e) = end_moves(self.db, done) {
            // The files are in the trash, and the next start ends the rows.
            log(Level::Warn, "trash", &format!("the end of a move: {e}"));
        }
        let stay = back
            .iter()
            .map(|id| (*id, old.remove(id).unwrap_or_default()));
        if let Err(e) = live(self.db, stay.collect()) {
            for id in back {
                if let Some(why) = failed.get_mut(&id) {
                    *why += &format!("; the photo stays in the trash: {e}");
                }
            }
        }
        m.failed.extend(failed);
        Ok(())
    }
}

/// True for an item with the trash mark, `None` for no item.
fn marked(c: &Connection, id: i64) -> Result<Option<bool>, Error> {
    c.prepare_cached("SELECT trashed_at IS NOT NULL FROM item WHERE id = ?1")
        .and_then(|mut s| s.query_row([id], |r| r.get(0)).optional())
        .map_err(sql)
}

/// LIB-012: moves each file of the items `ids` (each version and its sidecars) to the trash of the desktop, else to the own
/// trash of the library. vernicia deletes no file. An item whose files do not all move gets its files back and stays in the
/// library, with the reason. When a file cannot go back, the item stays in the trash, and the next start tries again. A
/// trashed cover of a burst set gives its place to the next frame (the triggers of the schema). The call fails when
/// another holder has the lock of the trash.
pub fn trash(db: &Db, desk: &Desk, ids: &[i64]) -> Result<Moved, Error> {
    trash_with(db, desk, ids, &Count::default())
}

/// [`trash`] with its steps in `count`. A cancel works between two transactions: each item is then complete at one place, and
/// the others are in [`Moved::left`]. The caller ends `count`.
pub fn trash_with(db: &Db, desk: &Desk, ids: &[i64], count: &Count) -> Result<Moved, Error> {
    trash_of(db, desk, ids, None, count)
}

/// VIEW-032: [`trash_with`] of each picture of a series except its main picture `main`. The database gives the pictures. The call
/// fails, and no file moves, when the series changes before the mark: `main` is not its main picture then, or a picture is not in
/// it. A picture that does not move stays in the series. A picture that another process moved to the trash is not in the result.
pub fn trash_others(db: &Db, desk: &Desk, main: i64, count: &Count) -> Result<Moved, Error> {
    let (ids, before) = series::others(db, main)?;
    let mut m = trash_of(db, desk, &ids, Some(main), count)?;
    if !m.failed.is_empty() {
        rejoin(db, &before, &mut m);
    }
    m.series = Some(before);
    Ok(m)
}

/// [`restore_with`] of the pictures `ids` of [`trash_others`]. They are in the series `before` again.
pub fn restore_others(
    db: &Db,
    desk: &Desk,
    ids: &[i64],
    before: &Before,
    count: &Count,
) -> Result<Moved, Error> {
    let mut m = restore_with(db, desk, ids, count)?;
    if !m.done.is_empty() {
        rejoin(db, before, &mut m);
    }
    Ok(m)
}

/// An error goes into `failed` with the main picture. After a restore, the *Undo* has the failed pictures, so it tries the join
/// again. After a trash, the error is only in the message.
fn rejoin(db: &Db, before: &Before, m: &mut Moved) {
    if let (Err(e), Some(main)) = (series::rejoin(db, before.clone()), before.main()) {
        let why = format!("the pictures are not in their series: {e}");
        m.failed.push((main, why));
    }
}

fn trash_of(
    db: &Db,
    desk: &Desk,
    ids: &[i64],
    main: Option<i64>,
    count: &Count,
) -> Result<Moved, Error> {
    let bin = item::open_bin_now(db)?;
    let mut m = Moved::default();
    let mut items = item::lists(db, ids, &mut m.failed)?;
    // An item in the trash stays as it is.
    {
        let reader = db.reader()?;
        for (id, _) in &items {
            if marked(&reader, *id)? == Some(true) {
                m.done.push(*id);
            }
        }
    }
    let there: HashSet<i64> = m.done.iter().copied().collect();
    items.retain(|(id, _)| !there.contains(id));
    if main.is_some() {
        // The Undo restores only what this call moved.
        m.done.clear();
        if items.is_empty() && m.failed.is_empty() {
            return Err(series::changed());
        }
    }
    let mut put = Put {
        db,
        bin: &bin,
        desk,
        drives: desk.drives(),
        set: Trashes::new(desk.uid),
        spots: HashMap::new(),
        names: HashMap::new(),
        why: String::new(),
        date: String::new(),
        main,
    };
    let all = Some(items.len() as u64);
    for (n, batch) in items.chunks(BATCH).enumerate() {
        count.set(Some(((n * BATCH) as u64, all)));
        if count.cancelled() {
            m.left = items[n * BATCH..].iter().map(|(id, _)| *id).collect();
            break;
        }
        if let Err(e) = put.batch(batch, &mut m) {
            // An error of the first batch is the error of the call: nothing moved.
            if n == 0 && m.done.is_empty() {
                return Err(e);
            }
            let left = items[n * BATCH..].iter();
            m.failed.extend(left.map(|(id, _)| (*id, e.to_string())));
            break;
        }
    }
    Ok(m)
}

/// LIB-012: moves the files of the items `ids` from the trash to their library paths, and then clears the mark. It never
/// replaces a file. An item whose files do not all move stays in the trash with each file. A file that another program took
/// from the trash does not stop the others, but at least the file of one version must be there. When it is not known where a file
/// is, its row stays, and the item is in `done` and also in `failed` with this reason. A later [`refresh`] brings the file. A restored frame of a burst set is a
/// frame again, not the cover. The call fails when another holder has the lock of the trash.
pub fn restore(db: &Db, desk: &Desk, ids: &[i64]) -> Result<Moved, Error> {
    restore_with(db, desk, ids, &Count::default())
}

/// [`restore`] with its steps in `count`. A cancel works between two items. One transaction then clears the marks of the items
/// that came back, and the others are in [`Moved::left`]. The caller ends `count`.
pub fn restore_with(db: &Db, desk: &Desk, ids: &[i64], count: &Count) -> Result<Moved, Error> {
    let bin = item::open_bin_now(db)?;
    let mut m = Moved::default();
    let items = item::lists(db, ids, &mut m.failed)?;
    let reader = db.reader()?;
    let (mut old, mut done, mut set) = (Vec::new(), Vec::new(), None);
    let all = Some(items.len() as u64);
    for (n, (id, paths)) in items.into_iter().enumerate() {
        // The items of an older version come back after this loop.
        count.set(Some(((n - old.len()) as u64, all)));
        if count.cancelled() {
            m.left.push(id);
            continue;
        }
        match marked(&reader, id)? {
            None => {
                m.failed.push((id, GONE.into()));
                continue;
            }
            Some(false) => {
                m.done.push(id);
                continue;
            }
            Some(true) => {}
        }
        match rows(&reader, id, &paths)? {
            Err(e) => m.failed.push((id, e)),
            Ok(rows) if rows.is_empty() => old.push((id, paths)),
            Ok(rows) => {
                let set = set.get_or_insert_with(|| desk.near(db, &bin));
                match restore_item(set, &bin, &rows) {
                    Ok(stay) => done.push((id, stay)),
                    Err(e) => m.failed.push((id, e)),
                }
            }
        }
    }
    drop(reader);
    if !done.is_empty() {
        failpoint!("restore-after-move");
    }
    match live(db, done.clone()) {
        Ok(()) => {
            for (id, stay) in done {
                m.done.push(id);
                let why = "it stays in the trash, because vernicia cannot find it there now";
                let stay = stay
                    .iter()
                    .map(|r| (id, format!("{}: {why}", shown(&r.rel))));
                m.failed.extend(stay);
            }
        }
        Err(e) => {
            let why = format!("the photo stays in the trash: {e}");
            let done = done.into_iter().map(|(id, _)| (id, why.clone()));
            m.failed.extend(done);
        }
    }
    Ok(item::restore_old(db, &bin, old, m, count))
}

/// Gives the rows that stay: it is not known where their files are.
fn restore_item(set: &Trashes, bin: &Bin, rows: &[Row]) -> Result<Vec<Row>, String> {
    let root = bin.root.as_fd();
    let (mut here, mut stay) = (Vec::new(), Vec::new());
    let mut back = false;
    for r in rows {
        let at = look(set, r, true);
        let there = in_library(root, &r.rel)?;
        match at {
            At::Here(i, st) => {
                // The look at each path comes before the first move.
                if there.is_some_and(|l| file_id(&l) != file_id(&st)) {
                    return Err(format!(
                        "{}: another file is at its first path",
                        shown(&r.rel)
                    ));
                }
                back |= r.version;
                here.push((r, i, st));
            }
            at => {
                // The file manager restored it.
                back |= r.version && there.is_some_and(|l| is_row(&l, r));
                if matches!(at, At::Unknown) && there.is_none() {
                    stay.push(r.clone());
                }
            }
        }
    }
    if !back {
        return Err(GONE.into());
    }
    for (n, (r, i, st)) in here.iter().enumerate() {
        let Err(e) = bring(set, &set.list[*i], root, r, st) else {
            continue;
        };
        for (r, i, st) in &here[..n] {
            if let Err(e) = send_back(&set.list[*i], root, r, st) {
                let text = format!(
                    "{}: the file stays in the library: {}",
                    shown(&r.rel),
                    plain(e)
                );
                log(Level::Warn, "trash", &text);
            }
        }
        return Err(e);
    }
    for r in rows.iter().filter(|r| !stay.contains(r)) {
        drop_row_info(set, r);
    }
    Ok(stay)
}

/// The file `st` of `r` goes back to its name in the trash after a restore that failed.
fn send_back(t: &Trash, root: BorrowedFd<'_>, r: &Row, st: &Stat) -> rustix::io::Result<()> {
    let (parent, base) = split(&r.rel);
    let dir = open_dirs(root, parent, false)?;
    let date = system_date();
    write_info(t, &r.name, &info_text(&r.first, &date), true)?;
    rename_new(&dir, base, &t.files, &r.name, file_id(st))
        .inspect_err(|_| drop_info(t, &r.name, &r.first, st.st_uid))
}

/// The time now as a clock at the place shows it, for an info file.
fn system_date() -> String {
    Connection::open_in_memory()
        .and_then(|c| {
            c.query_row(
                "SELECT strftime('%Y-%m-%dT%H:%M:%S', 'now', 'localtime')",
                [],
                |r| r.get(0),
            )
        })
        .unwrap_or_default()
}

/// The library file `st` has the size and the modification time of the row.
fn is_row(st: &Stat, r: &Row) -> bool {
    regular(st) && (st.st_size as u64, mtime_ns(st)) == (r.size, r.mtime)
}

/// What [`refresh`] and [`open`] changed.
#[derive(Debug, Default, PartialEq)]
pub struct Refreshed {
    /// The items that are in the library again, and the items of a stopped move that vernicia could not end.
    pub moved: Moved,
    /// The hashes of the files of the items that the file manager deleted: their rows are gone, and their thumbnails must
    /// go too.
    pub gone: Vec<[u8; 32]>,
    /// True when photos that the file manager deleted left the library now. Only [`open`] looks for them.
    pub claimed: bool,
}

/// Brings the rows in line with the files, at the start and before the page of the trash shows. It asks nothing.
///
/// - A move that stopped: when each file is in the trash, the move ends. Else the files go back, and the info files with no
///   file go.
/// - The file of a version is at its library path again, because the file manager restored it or a restore stopped: the item is
///   in the library again, and its other files come back too. A file that cannot come back stays in the trash of the desktop.
/// - An item with no mark can have the row of a file that did not come back before: vernicia tries again.
/// - The file manager deleted each version: the rows of the item go. This needs a proof for each version: the trash of the row
///   is open, with the same birth time, the name is absent there, and [`Proof::find`] finds no trace of the file. A version with no
///   row has no such proof. A trash that is absent, new or not complete changes nothing.
/// - An item with its files in a numbered folder of an older version: see `item::finish_old`.
///
/// With no item in the trash, it opens no trash folder. When another holder has the lock, it does nothing.
pub fn refresh(db: &Db, desk: &Desk) -> Result<Refreshed, Error> {
    let Some(bin) = item::open_bin(db)? else {
        log(
            Level::Warn,
            "trash",
            "the recovery of the trash does not run: another holder has the lock of the trash folder",
        );
        return Ok(Refreshed::default());
    };
    let moved = item::finish_old(db, &bin)?;
    let any: bool = db
        .reader()?
        .query_row("SELECT EXISTS (SELECT 1 FROM trash_file)", [], |r| r.get(0))
        .map_err(sql)?;
    let mut out = Refreshed {
        moved,
        ..Default::default()
    };
    if any {
        refresh_in(db, &bin, &desk.near(db, &bin), &mut out)?;
    }
    Ok(out)
}

fn with_rows(db: &Db) -> Result<Vec<i64>, Error> {
    let reader = db.reader()?;
    let mut stmt = reader
        .prepare("SELECT DISTINCT item_id FROM trash_file")
        .map_err(sql)?;
    stmt.query_map([], |r| r.get(0))
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)
}

fn refresh_in(db: &Db, bin: &Bin, set: &Trashes, out: &mut Refreshed) -> Result<(), Error> {
    let items = item::lists(db, &with_rows(db)?, &mut out.moved.failed)?;
    let (mut back, mut ended, mut absent) = (Vec::new(), Vec::new(), Vec::new());
    {
        let reader = db.reader()?;
        for (id, paths) in items {
            let rows = rows(&reader, id, &paths)?;
            if marked(&reader, id)? != Some(true) {
                let rows = rows.unwrap_or_default();
                let stay = come_back(set, bin, &rows, false).unwrap_or_default();
                if stay.is_empty() || stay.len() < rows.len() {
                    back.push((id, stay));
                }
                continue;
            }
            let rows = match rows {
                Ok(rows) => rows,
                Err(e) => {
                    out.moved.failed.push((id, e));
                    continue;
                }
            };
            let moving = rows.iter().any(|r| r.moving);
            match state(set, bin, &rows, &loose(&reader, id, &rows)?, moving) {
                Ok(State::Same) if moving => ended.push(id),
                Ok(State::Same) => {}
                Ok(State::Back) => match come_back(set, bin, &rows, moving) {
                    Ok(stay) => {
                        back.push((id, stay));
                        out.moved.done.push(id);
                    }
                    Err(e) => out.moved.failed.push((id, e)),
                },
                Ok(State::Absent) => absent.push((id, rows)),
                Err(e) if moving => out.moved.failed.push((id, e)),
                Err(e) => log(Level::Warn, "trash", &format!("item {id}: {e}")),
            }
        }
    }
    live(db, back)?;
    end_moves(db, ended)?;
    if !absent.is_empty() {
        out.gone = forget_absent(db, bin, set, absent)?;
    }
    Ok(())
}

enum State {
    /// The files are where the rows say, or it is not known where they are.
    Same,
    /// The item belongs in the library.
    Back,
    /// No version is in the trash or in the library.
    Absent,
}

fn state(
    set: &Trashes,
    bin: &Bin,
    rows: &[Row],
    loose: &[PathBuf],
    moving: bool,
) -> Result<State, String> {
    // No trash can prove the delete of a version with no row.
    let (mut back, mut absent) = (false, loose.is_empty());
    for p in loose {
        back |= in_library(bin.root.as_fd(), p)?.is_some_and(|l| regular(&l));
    }
    for r in rows {
        // The trash first: a restore of the file manager between the two looks gives a file at both places, never at none.
        let at = look(set, r, false);
        let same = match &at {
            At::Here(_, st) if st.st_nlink == 1 => {
                absent &= !r.version;
                continue;
            }
            At::Here(_, st) => Some(file_id(st)),
            _ => None,
        };
        let there = in_library(bin.root.as_fd(), &r.rel)?;
        absent &= !r.version || (matches!(at, At::Gone) && there.is_none());
        back |= (r.version || moving)
            && there.is_some_and(|l| match same {
                Some(id) => file_id(&l) == id,
                // An editor can change the file after the restore of the file manager.
                None => is_row(&l, r) || (regular(&l) && (moving || matches!(at, At::Gone))),
            });
    }
    Ok(match (back, absent && rows.iter().any(|r| r.version)) {
        (true, _) => State::Back,
        (false, true) => State::Absent,
        (false, false) => State::Same,
    })
}

/// The other files of an item that is in the library again come back too. A stopped move (`moving`) must get each file. A row goes
/// only when its file is at the library path, or when its trash has no file with its name. It gives the other rows: a later
/// [`refresh`] tries again.
fn come_back(set: &Trashes, bin: &Bin, rows: &[Row], moving: bool) -> Result<Vec<Row>, String> {
    let root = bin.root.as_fd();
    let mut stay = Vec::new();
    for r in rows {
        let there = match look(set, r, true) {
            At::Here(i, st) => match bring(set, &set.list[i], root, r, &st) {
                Err(e) if moving => return Err(e),
                Err(e) => {
                    let text = format!("a file stays in the trash: {e}");
                    log(Level::Warn, "trash", &text);
                    false
                }
                Ok(()) => true,
            },
            At::Gone => true,
            At::Unknown => matches!(in_library(root, &r.rel), Ok(Some(_))),
        };
        match there {
            true => drop_row_info(set, r),
            false => stay.push(Row {
                moving: false,
                ..r.clone()
            }),
        }
    }
    Ok(stay)
}

/// The full path of the library folder, with no link. The file manager can write this path into an info file.
fn real(bin: &Bin) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/self/fd/{}", bin.root.as_raw_fd())).ok()
}

/// What tells that a file with a free name in the trash still exists. *Deleted* needs a proof, because the rating goes with
/// the record: the file manager can restore a file and move it, or a folder above it, to a trash again.
struct Proof<'a> {
    set: &'a Trashes,
    library: Vec<PathBuf>,
    list: desktop_trash::Listing,
    /// The indices of the entries with this full first path.
    files: HashMap<PathBuf, Vec<usize>>,
    /// The full first paths of the folders in the trash.
    folders: HashSet<PathBuf>,
    /// Each trash gave its full content, and each folder in it has a first path.
    whole: bool,
}

enum Trace<'a> {
    /// No trace: the file is deleted.
    None,
    /// The file has another name in a trash.
    Moved(&'a Entry),
    /// The file can exist.
    Some,
}

impl<'a> Proof<'a> {
    fn new(db: &Db, bin: &Bin, set: &'a Trashes) -> Self {
        let list = set.list(&import::NO_CANCEL).unwrap_or_default();
        let full = |trash: usize, first: &PathBuf| set.list[trash].top.join(first);
        let mut files: HashMap<_, Vec<_>> = HashMap::new();
        for (i, e) in list.entries.iter().enumerate() {
            if let Some(p) = &e.first {
                files.entry(full(e.trash, p)).or_default().push(i);
            }
        }
        let folders = list.folders.iter();
        Self {
            set,
            library: [Some(db.library().to_owned()), real(bin)]
                .into_iter()
                .flatten()
                .collect(),
            files,
            folders: folders
                .filter_map(|(t, p)| Some(full(*t, p.as_ref()?)))
                .collect(),
            whole: list.parts.len() == set.list.len()
                && (list.parts.iter()).all(|p| p.failed.is_none() && p.left_out + p.refused == 0)
                && list.folders.iter().all(|f| f.1.is_some()),
            list,
        }
    }

    /// Looks for the file with the library path `rel` and the row `row`. The library folder can have another place now, so
    /// the first path of the row counts too.
    fn find(&self, rel: &Path, row: Option<&Row>) -> Trace<'_> {
        let mut paths: Vec<PathBuf> = self.library.iter().map(|l| l.join(rel)).collect();
        if let Some(r) = row {
            let tops = self.set.list.iter().filter(|t| t.place == r.place);
            paths.extend(tops.map(|t| t.top.join(&r.first)));
        }
        let is_row =
            |e: &&Entry| row.is_some_and(|r| (e.id.size, e.id.mtime_ns) == (r.size, r.mtime));
        let at = paths.iter().filter_map(|p| self.files.get(p)).flatten();
        let at: Vec<&Entry> = at.map(|i| &self.list.entries[*i]).collect();
        if let Some(e) = at.iter().copied().find(is_row) {
            return Trace::Moved(e);
        }
        let absent = |p: &PathBuf| {
            !p.ancestors().any(|a| self.folders.contains(a))
                && matches!(rustix::fs::lstat(p), Err(Errno::NOENT))
        };
        let nameless = |e: &&Entry| e.first.is_none() && is_row(e);
        match self.whole
            && at.is_empty()
            && paths.iter().all(absent)
            && !self.list.entries.iter().any(|e| nameless(&e))
        {
            true => Trace::None,
            false => Trace::Some,
        }
    }
}

/// Deletes the rows of the items `absent` with a proof for each version. A file with another name in a trash gives its row this
/// name.
fn forget_absent(
    db: &Db,
    bin: &Bin,
    set: &Trashes,
    absent: Vec<(i64, Vec<Row>)>,
) -> Result<Vec<[u8; 32]>, Error> {
    let proof = Proof::new(db, bin, set);
    let (mut gone, mut again) = (Vec::new(), Vec::new());
    for (id, rows) in absent {
        let mut found = false;
        for mut r in rows.into_iter().filter(|r| r.version) {
            match proof.find(&r.rel, Some(&r)) {
                Trace::None => continue,
                Trace::Some => {}
                Trace::Moved(e) => {
                    let t = &set.list[e.trash];
                    r.name = e.name().to_owned();
                    r.first = e.first.clone().unwrap_or_default();
                    (r.place, r.folder) = (t.place, born(&t.files));
                    again.push(r);
                }
            }
            found = true;
        }
        if !found {
            gone.push(id);
        }
    }
    if !again.is_empty() {
        write(db, move |tx| again.iter().try_for_each(|r| insert(tx, r)))?;
    }
    forget(db, gone)
}

/// One entry of the page of the trash (LIB-051): a photo of the library with all its files, or one other picture or video.
#[derive(Debug)]
pub struct Shown {
    /// The item that the library knows: *Restore* ([`restore`]). `None`: *Import* ([`Page::import`]).
    pub item: Option<i64>,
    /// The first file name, or the name in the trash when there is no first path. Hostile text (B10).
    pub name: OsString,
    /// The full first path, only for the screen: no file operation uses it. Hostile text (B10).
    pub first: Option<PathBuf>,
    /// As [`Entry::deleted`].
    pub deleted: Option<i64>,
    pub kind: MediaKind,
    /// The bytes of all files in the trash.
    pub size: u64,
    /// The count of files of the item that are not in the trash now.
    pub missing: usize,
    /// The cell of the item in the grid of the library, for the length of a video. `None` for a file that the library does not know.
    pub cell: Option<crate::grid::Row>,
    /// The hash of the import for the picture of [`Page::open`], when the file has the size and the time of the import. The
    /// thumbnail cache has its picture under this hash.
    pub sha256: Option<[u8; 32]>,
    /// The index of the file to show: the current version, when the trash has it.
    front: usize,
    files: Vec<Entry>,
    rows: Vec<Row>,
}

/// What the trash had when the page opened. It holds the trash folders open, so a drive with one of them cannot unmount: drop it when
/// the page closes. No command works on a file that came later.
#[derive(Debug)]
pub struct Page {
    set: Trashes,
    desk: Desk,
    /// The newest delete first.
    pub entries: Vec<Shown>,
    /// What each trash gave beside the entries: the path of the trash and its counts.
    pub parts: Vec<(PathBuf, desktop_trash::Part)>,
}

impl Page {
    /// Each place where vernicia did not look, with the reason: [`Trashes::refused`].
    pub fn refused(&self) -> &[(PathBuf, String)] {
        &self.set.refused
    }

    /// The file to show of the entry `i`, with the path of its trash folder. `None` when no file of the photo is in the trash.
    pub fn front(&self, i: usize) -> Option<(&Path, &Entry)> {
        let shown = self.entries.get(i)?;
        let e = shown.files.get(shown.front)?;
        Some((&self.set.list.get(e.trash)?.path, e))
    }

    /// Opens the picture of the entry `i` for the helper (B1).
    pub fn open(&self, i: usize) -> Result<File, Error> {
        match self.front(i) {
            Some((_, e)) => self.set.open(e),
            None => Err(Error::new(Kind::Io, GONE)),
        }
    }

    /// The absolute path of the file of [`Page::open`] for another program, with the checks of [`item::location`]. The file must still
    /// be the one of the page.
    pub fn location(&self, i: usize) -> Result<PathBuf, Error> {
        let file = self.open(i)?;
        let (_, e) = self.front(i).ok_or_else(|| Error::new(Kind::Io, GONE))?;
        let files = self.set.list[e.trash].files.as_fd();
        item::place(files, &file, Path::new(e.name()))
    }

    /// The request that copies the entry `i` into the library, with its first name. The owner asks for this one picture, so
    /// "deleted before" and a near duplicate do not stop it. Give the report to [`imported`]. An error is the reason for the
    /// user.
    pub fn import(&self, i: usize) -> Result<import::Request, String> {
        let shown = self.entries.get(i).filter(|e| e.item.is_none());
        let shown = shown.ok_or("the library has this picture")?;
        let e = shown.files.first().ok_or(GONE)?;
        if [&*shown.name, e.name()]
            .iter()
            .any(|n| n.as_bytes().starts_with(b"."))
        {
            return Err(
                "its name starts with a dot, and vernicia does not import hidden files".into(),
            );
        }
        let t = &self.set.list[e.trash];
        Ok(import::Request::from_trash(
            t.path.join("files"),
            t.id,
            e.name(),
            &shown.name,
        ))
    }
}

/// Opens the page of the trash: all trash folders of the user and the own one of the library. It does the work of [`refresh`]
/// first. A photo that the file manager moved from the library folder to the trash gets its rows, so *Restore* gives it back
/// with its rating. `Ok(None)` after a cancel.
///
/// `seen` gets each change of the rows, also before a cancel or an error: no later call finds it again.
pub fn open(
    db: &Db,
    desk: &Desk,
    cancel: &AtomicBool,
    seen: &mut Refreshed,
) -> Result<Option<Page>, Error> {
    let bin = item::open_bin_now(db)?;
    let set = desk.all(db);
    seen.moved = item::finish_old(db, &bin)?;
    refresh_in(db, &bin, &set, seen)?;
    let Some(list) = set.list(cancel) else {
        return Ok(None);
    };
    seen.claimed = claim(db, &bin, &set, &list)?;
    let mut entries = Vec::new();
    let mut known = HashSet::new();
    let items = item::lists(db, &with_rows(db)?, &mut Vec::new())?;
    let by_name: HashMap<(usize, &OsStr), &Entry> = list
        .entries
        .iter()
        .map(|e| ((e.trash, e.name()), e))
        .collect();
    let reader = db.reader()?;
    for (id, paths) in items {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        // The rest of an item in the library is a file with no item on the page.
        if marked(&reader, id)? != Some(true) {
            continue;
        }
        let Ok(rows) = rows(&reader, id, &paths)? else {
            continue;
        };
        let mut files = Vec::new();
        for r in &rows {
            let At::Here(i, st) = look(&set, r, true) else {
                continue;
            };
            known.insert((i, r.name.clone()));
            files.push(match by_name.get(&(i, &*r.name)) {
                Some(e) => (*e).clone(),
                None => set.list[i].entry(i, &r.name, Identity::of(&st), set.uid),
            });
        }
        let Some(r) = rows.first() else { continue };
        let cell = crate::grid::rows(&reader, &[id])?.pop();
        let current = cell.as_ref().and_then(|c| c.file.as_ref());
        let of_current = |e: &Entry| {
            let is_it = |r: &&Row| {
                (r.place, &*r.name) == (set.list[e.trash].place, e.name())
                    && current.is_some_and(|f| f.rel_path == r.rel)
            };
            rows.iter().any(|r| is_it(&r))
        };
        let front = files.iter().position(of_current);
        let same = front.zip(current).filter(|(i, f)| {
            let e: &Entry = &files[*i];
            (e.id.size, e.id.mtime_ns) == (f.size, f.mtime_ns)
        });
        entries.push(Shown {
            sha256: same.map(|(_, f)| f.sha256),
            front: front.unwrap_or(0),
            item: Some(id),
            name: split(&r.rel).1.to_owned(),
            first: Some(db.library().join(&r.rel)),
            deleted: files.iter().filter_map(|e| e.deleted).max(),
            kind: import::kind_by_name(split(&r.rel).1).unwrap_or(MediaKind::Photo),
            size: size(&files),
            missing: rows.len() - files.len() + loose(&reader, id, &rows)?.len(),
            cell,
            files,
            rows,
        });
    }
    drop(reader);
    drop(by_name);
    for e in list.entries {
        if known.contains(&(e.trash, e.name().to_owned())) {
            continue;
        }
        let name = e.first.as_deref().and_then(Path::file_name);
        entries.push(Shown {
            item: None,
            name: name.unwrap_or(e.name()).to_owned(),
            first: e.first.as_ref().map(|p| set.list[e.trash].top.join(p)),
            deleted: e.deleted,
            kind: e.kind,
            size: e.id.size,
            missing: 0,
            cell: None,
            sha256: None,
            front: 0,
            files: vec![e],
            rows: Vec::new(),
        });
    }
    entries.sort_by_key(|e| std::cmp::Reverse(e.deleted));
    let parts = set.list.iter().map(|t| t.path.clone()).zip(list.parts);
    let parts = parts.collect();
    Ok(Some(Page {
        set,
        desk: desk.clone(),
        entries,
        parts,
    }))
}

/// A crafted size must not stop the sum.
fn size(files: &[Entry]) -> u64 {
    files.iter().fold(0, |n, e| n.saturating_add(e.id.size))
}

/// Gives each live item whose files the file manager moved to the trash its mark and its rows. The first path in the info file
/// must be the library path of a version, with the size and the time of its row in `file`. Each version must be in a trash and not in
/// the library. The sidecars of the item in a trash get rows too. True when an item got its mark.
fn claim(db: &Db, bin: &Bin, set: &Trashes, list: &desktop_trash::Listing) -> Result<bool, Error> {
    let root = bin.root.as_fd();
    let real = real(bin);
    // The library path of the entry.
    let rel = |e: &Entry| {
        let (t, first) = (&set.list[e.trash], e.first.as_ref()?);
        let rel = match t.place {
            Place::Home => first.strip_prefix(db.library()).ok(),
            Place::Library => Some(&**first),
            Place::Drive => (real.as_deref())
                .and_then(|r| r.strip_prefix(&t.top).ok())
                .and_then(|l| first.strip_prefix(l).ok()),
        };
        db_rel(rel?.as_os_str().as_bytes()).map(Path::to_owned)
    };
    let row = |item: i64, rel: PathBuf, e: &Entry, version: bool| Row {
        item,
        rel,
        place: set.list[e.trash].place,
        name: e.name().to_owned(),
        first: e.first.clone().unwrap_or_default(),
        folder: born(&set.list[e.trash].files),
        size: e.id.size,
        mtime: e.id.mtime_ns,
        moving: false,
        version,
        sha: None,
    };
    let mut found: HashMap<i64, Vec<Row>> = HashMap::new();
    let reader = db.reader()?;
    for e in &list.entries {
        let Some(rel) = rel(e) else { continue };
        let item: Option<i64> = reader
            .prepare_cached(
                "SELECT i.id FROM file f JOIN version v ON v.file_id = f.id JOIN item i ON i.id = v.item_id \
                 WHERE f.rel_path = ?1 AND f.size = ?2 AND f.mtime = ?3 AND i.trashed_at IS NULL LIMIT 1",
            )
            .and_then(|mut s| {
                let key = params![rel.as_os_str().as_bytes(), e.id.size as i64, e.id.mtime_ns];
                s.query_row(key, |r| r.get(0)).optional()
            })
            .map_err(sql)?;
        let Some(item) = item else { continue };
        let rows = found.entry(item).or_default();
        // The newest entry comes first.
        if rows.iter().all(|r| r.rel != rel) {
            rows.push(row(item, rel, e, true));
        }
    }
    drop(reader);
    if found.is_empty() {
        return Ok(false);
    }
    // The newest entry comes first.
    let mut sidecars: HashMap<PathBuf, &Entry> = HashMap::new();
    for e in &list.sidecars {
        if let Some(rel) = rel(e) {
            sidecars.entry(rel).or_insert(e);
        }
    }
    let mut new: Vec<(i64, Vec<Row>)> = Vec::new();
    let ids: Vec<i64> = found.keys().copied().collect();
    // An item of a lock that runs is not in the lists.
    for (id, paths) in item::lists(db, &ids, &mut Vec::new())? {
        let absent = |p: &PathBuf| matches!(in_library(root, p), Ok(None));
        let mut rows = found.remove(&id).unwrap_or_default();
        let whole = loose(&*db.reader()?, id, &rows)?.is_empty();
        if whole && rows.iter().all(|r| absent(&r.rel)) {
            for p in paths {
                if let Some(e) = sidecars.get(&p)
                    && absent(&p)
                    && rows.iter().all(|r| r.rel != p)
                {
                    rows.push(row(id, p, e, false));
                }
            }
            new.push((id, rows));
        }
    }
    let now = crate::db::now_ms();
    // One transaction: with one for each photo, 5,000 photos took more than a minute.
    write(db, move |tx| {
        let mut claimed = false;
        for (id, rows) in &new {
            let q = "UPDATE item SET trashed_at = ?2 WHERE id = ?1 AND trashed_at IS NULL";
            if tx.execute(q, [*id, now])? == 1 {
                claimed = true;
                rows.iter().try_for_each(|r| insert(tx, r))?;
            }
        }
        Ok(claimed)
    })
}

/// The result of [`delete`]. The numbers are indices of [`Page::entries`].
#[derive(Debug, Default)]
pub struct Deleted {
    pub done: Vec<usize>,
    /// Each entry that stays, with the reason.
    pub failed: Vec<(usize, String)>,
    /// The hashes of the files of the items that went, for the purge of their thumbnails.
    pub gone: Vec<[u8; 32]>,
    pub cancelled: bool,
}

/// LIB-051: deletes the entries `picks` of `page` for good, after the user agreed. For *Empty Trash*, give each index of the page.
/// `cancel` stops it between two entries, and `progress` gets the count of the entries that had their turn.
///
/// Each file must still be the file of the page, with its first path. An entry with no item must have the name of a picture or
/// a video also in the trash: a crafted info file can give such a name to another file. The rows of an item go only after all its
/// files, and a file that is not in the trash needs the proof of [`refresh`]. Else the entry stays with each file. A new page has the new
/// state of a file that changed. A crash leaves the rest of an item in the trash, and no file comes back into the library.
pub fn delete(
    db: &Db,
    page: &Page,
    picks: &[usize],
    cancel: &AtomicBool,
    mut progress: impl FnMut(usize),
) -> Result<Deleted, Error> {
    let bin = item::open_bin_now(db)?;
    let (now, mut proof) = (std::cell::OnceCell::new(), None);
    let mut out = Deleted::default();
    let mut items: Vec<(usize, i64)> = Vec::new();
    let end = |items: &mut Vec<(usize, i64)>, out: &mut Deleted| {
        match forget(db, items.iter().map(|i| i.1).collect()) {
            Ok(gone) => {
                out.gone.extend(gone);
                out.done.extend(items.iter().map(|i| i.0));
            }
            Err(e) => {
                let why = format!("its files are deleted, but its record stays: {e}");
                out.failed.extend(items.iter().map(|i| (i.0, why.clone())));
            }
        }
        items.clear();
    };
    for (n, &i) in picks.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            out.cancelled = true;
            break;
        }
        let Some(e) = page.entries.get(i) else {
            continue;
        };
        let done = match e.item {
            // An error stops only this entry: the thumbnails of the entries before it must go.
            Some(id) => delete_item(db, &bin, page, &now, &mut proof, e, id)
                .unwrap_or_else(|e| Err(e.to_string())),
            None => e
                .files
                .iter()
                .try_for_each(|f| match import::kind_by_name(f.name()) {
                    Some(_) => erase(&page.set, f),
                    None => {
                        Err("its name in the trash is not the name of a picture or a video".into())
                    }
                }),
        };
        match (done, e.item) {
            (Ok(()), Some(id)) => items.push((i, id)),
            (Ok(()), None) => out.done.push(i),
            (Err(why), _) => out.failed.push((i, why)),
        }
        if items.len() >= BATCH {
            end(&mut items, &mut out);
        }
        progress(n + 1);
    }
    end(&mut items, &mut out);
    Ok(out)
}

/// Deletes the files of the item `id`, the sidecars first. The rows must still be the rows of the page. Before the first delete, each
/// version is in the trash or has the proof that it is deleted, and each file in the trash is still the one of the page. A sidecar that is not the one of its row stays where it is, and it stops
/// nothing. The proof uses the trash folders `now`: a new one can have the file since the page opened.
fn delete_item<'a>(
    db: &Db,
    bin: &Bin,
    page: &Page,
    now: &'a std::cell::OnceCell<Trashes>,
    proof: &mut Option<Proof<'a>>,
    e: &Shown,
    id: i64,
) -> Result<Result<(), String>, Error> {
    let mut failed = Vec::new();
    let items = item::lists(db, &[id], &mut failed)?;
    let reader = db.reader()?;
    let same = match items.first() {
        Some((_, paths)) => {
            marked(&reader, id)? == Some(true) && rows(&reader, id, paths)?.as_ref() == Ok(&e.rows)
        }
        None => false,
    };
    if !same {
        return Ok(Err(CHANGED.into()));
    }
    // In the library: the file manager restored it after the page opened.
    let back = |rel: &Path| !matches!(in_library(bin.root.as_fd(), rel), Ok(None));
    let mut deleted = |rel: &Path, row: Option<&Row>| {
        let set = now.get_or_init(|| page.desk.all(db));
        // A trash of the page that is not there now can have the file.
        let there = |t: &Trash| set.list.iter().any(|n| n.id == t.id);
        page.set.list.iter().all(there)
            && matches!(
                (proof.get_or_insert_with(|| Proof::new(db, bin, set))).find(rel, row),
                Trace::None
            )
    };
    let mut files = Vec::new();
    for r in &e.rows {
        let why = match look(&page.set, r, true) {
            At::Here(i, _) => {
                let is_it = |f: &&Entry| f.trash == i && f.name() == r.name;
                let copy = match in_library(bin.root.as_fd(), &r.rel) {
                    _ if !r.version => false,
                    // The copy can be there.
                    Err(e) => return Ok(Err(e)),
                    Ok(l) => l.is_some_and(|l| is_row(&l, r)),
                };
                match e.files.iter().find(is_it) {
                    _ if copy => COPY,
                    Some(f) => {
                        files.push(f);
                        continue;
                    }
                    None => CHANGED,
                }
            }
            _ if !r.version => continue,
            _ if back(&r.rel) => CHANGED,
            at => {
                let free = match at {
                    At::Gone => Ok(true),
                    _ => free_name(&page.set, db, r),
                };
                match free {
                    Ok(true) if deleted(&r.rel, Some(r)) => continue,
                    Ok(_) => LOST,
                    Err(closed) => {
                        return Ok(Err(format!(
                            "vernicia cannot use the trash folder {}, and a file of this photo can be there",
                            shown(closed)
                        )));
                    }
                }
            }
        };
        return Ok(Err(why.into()));
    }
    for p in loose(&reader, id, &e.rows)? {
        if back(&p) {
            return Ok(Err(CHANGED.into()));
        }
        if !deleted(&p, None) {
            return Ok(Err(LOST.into()));
        }
    }
    // Each file before the first delete: a change of one file must not cost the others.
    let same = files
        .iter()
        .try_for_each(|f| unchanged(&page.set, f).map(drop));
    Ok(same.and_then(|()| files.iter().rev().try_for_each(|f| erase(&page.set, f))))
}

/// The trash with the first path of `r` is open, and the name of `r` is free there. With another birth time, or with none, it can be another trash
/// than the one of the row: a program can make a new trash folder. This is enough only for a delete that the user asks for. A second trash
/// at the same place that is not open can have the file: then the error is its path.
fn free_name<'a>(set: &'a Trashes, db: &Db, r: &Row) -> Result<bool, &'a Path> {
    let path = db.library().join(&r.rel);
    let of_row = |t: &&Trash| t.place == r.place && t.top.join(&r.first) == path;
    let free = |t: &Trash| {
        let st = statat(&t.files, &r.name, AtFlags::SYMLINK_NOFOLLOW);
        matches!(st, Err(Errno::NOENT))
    };
    let trashes: Vec<&Trash> = set.list.iter().filter(of_row).collect();
    if trashes.is_empty() || !trashes.iter().all(|t| free(t)) {
        return Ok(false);
    }
    let closed = |p: &&PathBuf| {
        let below = |t: &&Trash| p.strip_prefix(&t.top).ok()?.iter().next();
        let mut names = trashes.iter().filter_map(below);
        names.any(|n| n.as_bytes().starts_with(b".Trash"))
    };
    match set.refused.iter().map(|(p, _)| p).find(closed) {
        Some(p) => Err(p),
        None => Ok(true),
    }
}

/// The trash of `e`, when its file and its info file are still the ones of the list.
fn unchanged<'a>(set: &'a Trashes, e: &Entry) -> Result<&'a Trash, String> {
    let t = set.list.get(e.trash).ok_or(GONE)?;
    if t.exposed {
        return Err("other users can change its trash folder".into());
    }
    let st = match statat(&t.files, e.name(), AtFlags::SYMLINK_NOFOLLOW) {
        Err(Errno::NOENT) => return Err(GONE.into()),
        st => st.map_err(plain)?,
    };
    if !regular(&st)
        || Identity::of(&st) != e.id
        || t.info(e.name(), set.uid) != (e.first.clone(), e.deleted)
    {
        return Err(CHANGED.into());
    }
    Ok(t)
}

/// Deletes the file of `e` and then its info file, when both are still the ones of the list.
fn erase(set: &Trashes, e: &Entry) -> Result<(), String> {
    let t = unchanged(set, e)?;
    rustix::fs::unlinkat(&t.files, e.name(), AtFlags::empty()).map_err(plain)?;
    failpoint!("delete-after-file");
    if let Some(info) = &t.info {
        // The file is gone. An info file that stays has no file, and the file manager deletes it.
        let _ = rustix::fs::unlinkat(info, info_name(e.name()), AtFlags::empty());
    }
    Ok(())
}

/// The end of the import of the entry `i` with the request of [`Page::import`]. When the library has a checked copy, the
/// entry leaves the trash. Else it stays, and the error is the reason.
pub fn imported(db: &Db, page: &Page, i: usize, report: &import::Report) -> Result<(), String> {
    let e = page
        .entries
        .get(i)
        .and_then(|e| e.files.first())
        .ok_or(GONE)?;
    match report.outcome(e.name()) {
        Some(import::Outcome::Imported { .. }) => {
            let _bin = item::open_bin_now(db).map_err(|e| e.to_string())?;
            // The bytes that a program writes after the delete are lost.
            let file = page.set.open(e).map_err(|e| e.to_string());
            let written = file.and_then(|f| import::is_written(f).map_err(plain));
            let gone = written.and_then(|w| match w {
                true => Err("another program writes it now".into()),
                false => erase(&page.set, e),
            });
            gone.map_err(|why| {
                format!("the library has the picture now, but the file stays in the trash: {why}")
            })
        }
        Some(import::Outcome::Duplicate { .. } | import::Outcome::Waits) => {
            Err("the library has a picture with the same content".into())
        }
        Some(import::Outcome::Skipped(import::Skip::Open)) => Err(
            "another program writes this file now, or it wrote it some seconds ago. Try again when it is ready".into(),
        ),
        Some(import::Outcome::Failed(why)) => Err(no_code(why)),
        Some(_) => Err("vernicia cannot read this file".into()),
        None => Err(report
            .stopped
            .clone()
            .unwrap_or_else(|| "the import did not finish".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file system with no rename that keeps a file. Another program puts its file at the name of the photo before the link:
    /// its file keeps this name and gets no second one. Control: with the right file, only the new name stays.
    #[test]
    fn the_file_of_another_program_gets_no_second_name() {
        let tmp = std::env::temp_dir().join(format!("vernicia-link-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(tmp.join("a"), "bytes").unwrap();
        let dir = std::fs::File::open(&tmp).unwrap();
        let (a, b) = (OsStr::new("a"), OsStr::new("b"));
        let id = file_id(&rustix::fs::statat(&dir, a, AtFlags::SYMLINK_NOFOLLOW).unwrap());
        let link = |id| link_new(dir.as_fd(), a, dir.as_fd(), b, id);
        let names = || ["a", "b"].map(|n| tmp.join(n).exists());
        assert_eq!(link((id.0, id.1 + 1)), Err(Errno::STALE));
        assert_eq!(names(), [true, false]);
        assert_eq!(link(id), Ok(()));
        assert_eq!(names(), [false, true]);
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    /// VIEW-032: a frame that another process moved to the trash after the read of the series is not a picture that the command
    /// moved, so the Undo does not have it. Control: a plain trash names it.
    #[test]
    fn a_frame_of_another_trash_is_not_in_the_undo() {
        let tmp = std::env::temp_dir().join(format!("vernicia-others-{}", std::process::id()));
        std::fs::create_dir_all(tmp.join("lib")).unwrap();
        let db = Db::open_at(&tmp.join("lib"), &tmp.join("state")).unwrap();
        write(&db, |tx| {
            tx.execute_batch(
                "INSERT INTO item (id, kind, capture_ts, date_known, day, trashed_at) VALUES (1, 'photo', 1, 1, 0, NULL), \
                   (2, 'photo', 1, 1, 0, 5); \
                 INSERT INTO file (id, rel_path, name, size, mtime, sha256, format) \
                   VALUES (1, CAST('a.jpg' AS BLOB), 'a.jpg', 1, 0, zeroblob(32), 'jpeg'); \
                 INSERT INTO version (item_id, seq, file_id, created_ts) VALUES (2, 0, 1, 0);",
            )
        })
        .unwrap();
        let go = |main| trash_of(&db, &Desk::none(), &[2], main, &Count::default());
        assert_eq!(go(None).unwrap().done, [2], "control");
        assert!(go(Some(1)).is_err());
        drop(db);
        std::fs::remove_dir_all(&tmp).unwrap();
    }
}
