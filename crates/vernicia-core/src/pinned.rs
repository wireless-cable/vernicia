//! No-follow opens of private folders and files, and the SQLite open through a pinned folder descriptor
//! (`/proc/self/fd`). The library database (`db`) and the thumbnail cache (`thumbs`) use them. Each folder and file
//! must belong to this user, follow no symlink and have the right type. A file must not have more than one hard link.

use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use rustix::io::Errno;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Io,
    /// A folder or file is a symlink, has the wrong type, belongs to another user or has more than one hard link.
    Unsafe,
    Sqlite,
    Corrupt,
    /// The file system has no space, or the user has no quota left.
    Full,
}

pub type Error = crate::error::Error<Kind>;

fn sql(e: rusqlite::Error) -> Error {
    let kind = match e.sqlite_error_code() {
        Some(rusqlite::ErrorCode::DatabaseCorrupt) => Kind::Corrupt,
        _ if is_symlink(&e) => Kind::Unsafe,
        _ => Kind::Sqlite,
    };
    Error::new(kind, e.to_string())
}

/// SQLite found a symlink in the path of a file.
fn is_symlink(e: &rusqlite::Error) -> bool {
    e.sqlite_error()
        .is_some_and(|e| e.extended_code.get() == rusqlite::ffi::SQLITE_CANTOPEN_SYMLINK)
}

pub(crate) fn io(path: &Path, e: Errno) -> Error {
    let kind = match e {
        Errno::NOSPC | Errno::DQUOT => Kind::Full,
        _ => Kind::Io,
    };
    Error::new(kind, format!("{}: {e}", path.display()))
}

/// Modification time in nanoseconds.
// st_mtime is 32 bits on some targets.
#[allow(clippy::unnecessary_cast)]
pub fn mtime_ns(st: &rustix::fs::Stat) -> i64 {
    (st.st_mtime as i64)
        .saturating_mul(1_000_000_000)
        .saturating_add(st.st_mtime_nsec as i64)
}

/// `NOFOLLOW` refuses a symlink in each part of a path, so each path comes from [`real_path`]. SQLite uses the flags of
/// the connection also for the new file of a `VACUUM INTO`.
const SQLITE_FLAGS: OpenFlags = OpenFlags::SQLITE_OPEN_READ_WRITE
    .union(OpenFlags::SQLITE_OPEN_NO_MUTEX)
    .union(OpenFlags::SQLITE_OPEN_NOFOLLOW);

/// The lowest SQLite version: 3.55 has the protection against a hostile super-journal name. The bundled SQLite of
/// rusqlite gives it; a system SQLite can be older.
pub const SQLITE_MIN: i32 = 3_055_000;

/// Refuses a SQLite library older than [`SQLITE_MIN`].
pub fn check_sqlite(version: i32) -> Result<(), Error> {
    if version >= SQLITE_MIN {
        Ok(())
    } else {
        Err(Error::new(
            Kind::Sqlite,
            format!(
                "SQLite {version} is too old, vernicia needs {SQLITE_MIN} or newer (the bundled SQLite)"
            ),
        ))
    }
}

/// Why a private folder or file is refused, or `None` when it is safe. With `single_link`, a file with more than one
/// hard link is refused: a second name can be outside the folder. A file with no link (`nlink` 0) has no name: another
/// connection deleted it after the open. It is not refused here. [`check_side_files`] treats it as absent, and the
/// check of the database file by its path ([`same_file`]) finds it.
pub fn refusal(
    right_type: bool,
    uid: u32,
    euid: u32,
    nlink: u64,
    single_link: bool,
) -> Option<&'static str> {
    if !right_type {
        Some("it has the wrong file type")
    } else if uid != euid {
        Some("another user owns it")
    } else if single_link && nlink > 1 {
        Some("it has more than one hard link")
    } else {
        None
    }
}

/// Refuses `fd` when [`refusal`] gives a reason. Removes the group and other bits of its mode.
pub(crate) fn secure(
    fd: impl AsFd,
    want: FileType,
    single_link: bool,
    shown: &Path,
) -> Result<(), Error> {
    let st = rustix::fs::fstat(&fd).map_err(|e| io(shown, e))?;
    let right_type = FileType::from_raw_mode(st.st_mode) == want;
    let euid = rustix::process::geteuid().as_raw();
    // st_nlink is u32 on some targets.
    #[allow(clippy::useless_conversion)]
    let nlink = u64::from(st.st_nlink);
    if let Some(why) = refusal(right_type, st.st_uid, euid, nlink, single_link) {
        return Err(Error::new(
            Kind::Unsafe,
            format!("{}: {why}", shown.display()),
        ));
    }
    if st.st_mode & 0o077 != 0 {
        rustix::fs::fchmod(&fd, Mode::from_raw_mode(st.st_mode & 0o700))
            .map_err(|e| io(shown, e))?;
    }
    Ok(())
}

/// Device and inode of `name` in `dir`, without a symlink follow.
// st_dev and st_ino are u32 on some targets.
#[allow(clippy::useless_conversion)]
pub(crate) fn file_id(dir: impl AsFd, name: &str, shown: &Path) -> Result<(u64, u64), Error> {
    let st = rustix::fs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW).map_err(|e| io(shown, e))?;
    Ok((u64::from(st.st_dev), u64::from(st.st_ino)))
}

/// After SQLite opened `name` by its path: refuses when the path names another file than the checked `fd`.
/// Returns the device and inode.
#[allow(clippy::useless_conversion)]
pub(crate) fn same_file(
    fd: impl AsFd,
    dir: impl AsFd,
    name: &str,
    shown: &Path,
) -> Result<(u64, u64), Error> {
    let st = rustix::fs::fstat(&fd).map_err(|e| io(shown, e))?;
    let id = (u64::from(st.st_dev), u64::from(st.st_ino));
    if file_id(dir, name, shown)? == id {
        Ok(id)
    } else {
        Err(Error::new(
            Kind::Unsafe,
            format!("{}: another file is at this path now", shown.display()),
        ))
    }
}

/// Opens `name` in the folder `dir` with SQLite, through the path that `dir` has now. SQLite makes the paths of the
/// `-wal` and `-shm` files from it. Thus a rename of the folder after the open does not change the files of a new
/// connection. The connection is refused when `name` is a symlink, and when its file path is not `<path of dir>/<name>`.
/// Fails when `/proc` is not mounted.
pub(crate) fn open_pinned(dir: &OwnedFd, name: &str, shown: &Path) -> Result<Connection, Error> {
    let path = real_path(dir, shown)?.join(name);
    let conn = Connection::open_with_flags(path, SQLITE_FLAGS).map_err(sql)?;
    // PRAGMA database_list reads no page, so a hot journal of a wrong file is not rolled back.
    let opened: Vec<u8> = conn
        .query_row("PRAGMA database_list", [], |r| {
            Ok(r.get_ref(2)?.as_bytes()?.to_vec())
        })
        .map_err(sql)?;
    let want = real_path(dir, shown)?.join(name);
    if opened != want.as_os_str().as_bytes() {
        return Err(Error::new(
            Kind::Unsafe,
            format!(
                "{}: SQLite opened {}",
                shown.display(),
                String::from_utf8_lossy(&opened)
            ),
        ));
    }
    Ok(conn)
}

/// Writes the pages in use of `conn` to the empty file `name` in `dir`. When `conn` is from [`open_pinned`], SQLite follows
/// no symlink that another program puts at `name`. The inner result is the one of SQLite.
pub(crate) fn vacuum_into(
    conn: &Connection,
    dir: &OwnedFd,
    name: &str,
    shown: &Path,
) -> Result<rusqlite::Result<()>, Error> {
    let target = real_path(dir, shown)?.join(name);
    // A path does not have to be UTF-8.
    let target = ValueRef::Text(target.as_os_str().as_bytes());
    Ok(conn.execute("VACUUM INTO ?1", [target]).map(drop))
}

/// The path that the open folder or file `dir` has now. It has no symlink.
pub(crate) fn real_path(dir: impl AsFd, shown: &Path) -> Result<PathBuf, Error> {
    let link = proc_link(Path::new("/proc"), &dir, shown)?;
    std::fs::read_link(&link).map_err(|e| Error::new(Kind::Io, format!("{}: {e}", link.display())))
}

/// The link `<proc>/self/fd/<dir>`. Fails when it does not give the folder `dir`, for example when `/proc` is not
/// mounted.
pub(crate) fn proc_link(proc: &Path, dir: impl AsFd, shown: &Path) -> Result<PathBuf, Error> {
    let link = proc
        .join("self/fd")
        .join(dir.as_fd().as_raw_fd().to_string());
    let st = rustix::fs::fstat(&dir).map_err(|e| io(shown, e))?;
    if rustix::fs::stat(&link).is_ok_and(|l| (l.st_dev, l.st_ino) == (st.st_dev, st.st_ino)) {
        Ok(link)
    } else {
        Err(Error::new(
            Kind::Io,
            format!(
                "{}: /proc is not mounted; vernicia opens the database through /proc/self/fd",
                shown.display()
            ),
        ))
    }
}

/// Opens or makes the folder `name` in `parent` with mode 0700. Follows no symlink.
pub(crate) fn private_dir(parent: impl AsFd, name: &str, shown: &Path) -> Result<OwnedFd, Error> {
    match rustix::fs::mkdirat(&parent, name, Mode::RWXU) {
        Ok(()) | Err(Errno::EXIST) => {}
        Err(e) => return Err(io(shown, e)),
    }
    existing_dir(parent, name, shown)?.ok_or_else(|| {
        Error::new(
            Kind::Unsafe,
            format!("{}: the folder went away", shown.display()),
        )
    })
}

/// Opens the folder `name` in `parent` with the checks of [`secure`], or `None` when it does not exist. Follows no
/// symlink.
pub(crate) fn existing_dir(
    parent: impl AsFd,
    name: &str,
    shown: &Path,
) -> Result<Option<OwnedFd>, Error> {
    let fd = match rustix::fs::openat(
        &parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(e) => {
            return Err(Error::new(
                Kind::Unsafe,
                format!("{}: {e}", shown.display()),
            ));
        }
    };
    secure(&fd, FileType::Directory, false, shown)?;
    Ok(Some(fd))
}

/// Opens or makes (with `excl`: only makes) the regular file `name` in `dir` with mode 0600. Follows no symlink and
/// never blocks on a FIFO. SQLite gives the `-wal` and `-shm` files the mode of the database file.
pub(crate) fn private_file(
    dir: impl AsFd,
    name: &str,
    shown: &Path,
    excl: bool,
) -> Result<OwnedFd, Error> {
    let mut flags =
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    if excl {
        flags |= OFlags::EXCL;
    }
    let fd = rustix::fs::openat(&dir, name, flags, Mode::RUSR | Mode::WUSR).map_err(|e| {
        let e = io(shown, e);
        match e.kind {
            Kind::Full => e,
            _ => Error::new(Kind::Unsafe, e.text),
        }
    })?;
    secure(&fd, FileType::RegularFile, true, shown)?;
    Ok(fd)
}

/// Checks the `-wal`, `-shm` and `-journal` files of the database `file` in `dir` before SQLite opens them: each one that exists
/// must be a regular file of this user with at most one link, and it gets mode 0600. A file with no link is absent: the
/// last connection of another program (or of another instance) deleted it at its close, after the open here. A vernicia database is in WAL mode from
/// its first write, so a non-empty `-journal` next to a non-empty database is refused: SQLite would roll it back into
/// the database. The one exception is [`is_unmade`] with no page in the `-wal`. With pages there, the database has more
/// than its one page, and SQLite would delete the `-wal` after the roll back. An absent database has the size 0. A symlink at the database name has the size of the link.
/// Returns true when a non-empty `-wal` exists.
pub(crate) fn check_side_files(
    dir: impl AsFd,
    file: &str,
    shown_dir: &Path,
) -> Result<bool, Error> {
    let db_size = match rustix::fs::statat(&dir, file, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => st.st_size,
        Err(Errno::NOENT) => 0,
        Err(e) => return Err(io(&shown_dir.join(file), e)),
    };
    let mut wal = false;
    for suffix in ["-wal", "-shm", "-journal"] {
        let name = format!("{file}{suffix}");
        let shown = shown_dir.join(&name);
        let fd = match rustix::fs::openat(
            &dir,
            &name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => continue,
            Err(e) => {
                return Err(Error::new(
                    Kind::Unsafe,
                    format!("{}: {e}", shown.display()),
                ));
            }
        };
        if rustix::fs::fstat(&fd).map_err(|e| io(&shown, e))?.st_nlink == 0 {
            continue;
        }
        secure(&fd, FileType::RegularFile, true, &shown)?;
        let size = rustix::fs::fstat(&fd).map_err(|e| io(&shown, e))?.st_size;
        wal |= suffix == "-wal" && size > 0;
        if suffix == "-journal" && size > 0 && db_size > 0 && (wal || !is_unmade(&dir, file, &fd)) {
            return Err(Error::new(
                Kind::Unsafe,
                format!(
                    "{}: a rollback journal next to a WAL database",
                    shown.display()
                ),
            ));
        }
    }
    Ok(wal)
}

/// True when a stop ended the change of a new database to WAL: the database `file` in `dir` has one page with no table,
/// version 0 and application id 0, and the `journal` says that the file had no page before. SQLite rolls this back to an
/// empty file. No data can go, and no page of the journal can come in: SQLite takes no page after the old end of the
/// file.
fn is_unmade(dir: impl AsFd, file: &str, journal: &OwnedFd) -> bool {
    // The page size of a new database.
    const PAGE: usize = 4096;
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let Ok(db) = rustix::fs::openat(&dir, file, flags, Mode::empty()) else {
        return false;
    };
    let (mut page, mut head) = ([0u8; PAGE + 1], [0u8; 20]);
    if rustix::io::pread(&db, &mut page, 0) != Ok(PAGE)
        || rustix::io::pread(journal, &mut head, 0) != Ok(head.len())
    {
        return false;
    }
    // The formats are in https://sqlite.org/fileformat2.html: the version is at 60, the application id at 68, the page
    // of the schema starts at 100 with its type (a leaf of a table), and the count of its cells is at 103.
    page.starts_with(b"SQLite format 3\0")
        && page[60..64] == [0; 4]
        && page[68..72] == [0; 4]
        && page[100] == 0x0d
        && page[103..105] == [0; 2]
        // The magic number of a journal, and the count of the pages before the change.
        && head[..8] == [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7]
        && head[16..20] == [0; 4]
}

#[cfg(test)]
mod tests {
    use super::refusal;

    /// A file with no link (a side file that a closing connection deleted) is not refused; one link passes; two links
    /// are refused. A folder has many links.
    #[test]
    fn refusal_counts_only_extra_links() {
        assert_eq!(refusal(true, 1000, 1000, 0, true), None);
        assert_eq!(refusal(true, 1000, 1000, 1, true), None);
        assert_eq!(
            refusal(true, 1000, 1000, 2, true),
            Some("it has more than one hard link")
        );
        assert_eq!(refusal(true, 1000, 1000, 2, false), None);
    }
}
