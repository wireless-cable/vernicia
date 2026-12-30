//! The file operations of the import: the walk of a source folder, opens that follow no symlink, the copy into the
//! library and the check of a library path that comes from the database (B6, B7).

use std::collections::BTreeMap;
use std::ffi::{CString, OsStr};
use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use rustix::fs::{AtFlags, FileType, Mode, OFlags, Stat, Timestamps};
use rustix::io::Errno;
use sha2::{Digest, Sha256};
use vernicia_failpoint::failpoint;

use super::Skip;
pub use crate::pinned::mtime_ns;

const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
/// An O_PATH open reads no data and opens no device: the type check with `fstat` comes before the real open.
const PATH_FLAGS: OFlags = OFlags::PATH.union(OFlags::NOFOLLOW).union(OFlags::CLOEXEC);
/// The open of a regular file through its O_PATH descriptor. O_NONBLOCK and O_NOCTTY are a second guard.
const FILE_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::NONBLOCK)
    .union(OFlags::NOCTTY)
    .union(OFlags::CLOEXEC);

/// The temp folder of the import, below `.vernicia`.
pub const TMP: &str = "tmp";

/// The prefix of each temp path in the journal: `.vernicia/tmp/`.
pub fn tmp_prefix() -> Vec<u8> {
    format!("{}/{TMP}/", crate::db::DIR).into_bytes()
}

/// The read and write unit of the hash and the copy. A cancel stops a file at the next unit.
const CHUNK: usize = 256 * 1024;

/// The error of a hash or a copy that a cancel stopped (IMP-013).
#[derive(Debug)]
struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cancelled")
    }
}

impl std::error::Error for Cancelled {}

pub fn is_cancelled(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|e| e.is::<Cancelled>())
}

/// A cancel flag that is never set, for the recovery.
pub static NO_CANCEL: AtomicBool = AtomicBool::new(false);

/// The walk stops at this folder depth. A deeper folder is in the report.
const DEPTH_MAX: usize = 64;

/// A regular file that the walk found: its path below the source folder and its identity.
#[derive(Debug, Clone)]
pub struct Found {
    pub rel: PathBuf,
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
}

#[derive(Default)]
pub struct Walk {
    pub files: Vec<Found>,
    pub skipped: Vec<(PathBuf, Skip)>,
}

/// Opens the folder at `path`. The path can contain a symlink: the owner chose it.
pub fn open_root(path: &Path) -> rustix::io::Result<OwnedFd> {
    rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
}

/// Opens the folders of `rel` below `root`, one component at a time, with O_NOFOLLOW. Thus the result is below
/// `root` and no symlink is on the way. Each component must be a plain name. With `create`, a missing folder is made.
pub fn open_dirs(root: BorrowedFd<'_>, rel: &Path, create: bool) -> rustix::io::Result<OwnedFd> {
    let mut fd = rustix::fs::openat(root, ".", DIR_FLAGS, Mode::empty())?;
    for c in rel.components() {
        let Component::Normal(name) = c else {
            return Err(Errno::INVAL);
        };
        if create {
            match rustix::fs::mkdirat(&fd, name, Mode::from_raw_mode(0o777)) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(e) => return Err(e),
            }
        }
        fd = rustix::fs::openat(&fd, name, DIR_FLAGS, Mode::empty())?;
    }
    Ok(fd)
}

/// The status of the name `rel` below `root`, with no symlink follow at each step.
pub fn stat_beneath(root: BorrowedFd<'_>, rel: &Path) -> rustix::io::Result<Stat> {
    let (parent, name) = split(rel);
    rustix::fs::statat(
        open_dirs(root, parent, false)?,
        name,
        AtFlags::SYMLINK_NOFOLLOW,
    )
}

/// Opens the folder `rel` below `root` with no symlink on the way. With `same_mount`, the kernel stops before it enters
/// another mount (`EXDEV`): a dead server that is mounted there cannot stop the call.
pub fn open_beneath(
    root: BorrowedFd<'_>,
    rel: &Path,
    same_mount: bool,
) -> rustix::io::Result<OwnedFd> {
    use rustix::fs::ResolveFlags;
    let mut how = ResolveFlags::NO_SYMLINKS | ResolveFlags::BENEATH;
    how.set(ResolveFlags::NO_XDEV, same_mount);
    rustix::fs::openat2(root, rel, DIR_FLAGS, Mode::empty(), how)
}

/// True when the folder `dir` or a folder above it has the device and inode of one of `ids`. The walk goes up through
/// `..`, so it finds a folder also through a bind mount or a path that another program changed. The O_PATH opens
/// need only the search permission of each folder, not the read permission.
pub fn under(dir: BorrowedFd<'_>, ids: &[(u64, u64)]) -> rustix::io::Result<bool> {
    let flags = PATH_FLAGS | OFlags::DIRECTORY;
    let mut fd = rustix::fs::openat(dir, ".", flags, Mode::empty())?;
    let mut id = file_id(&rustix::fs::fstat(&fd)?);
    // The bound only guards against a loop: a real path has far fewer folders.
    for _ in 0..4096 {
        if ids.contains(&id) {
            return Ok(true);
        }
        let up = rustix::fs::openat(&fd, "..", flags, Mode::empty())?;
        let up_id = file_id(&rustix::fs::fstat(&up)?);
        if up_id == id {
            return Ok(false);
        }
        (fd, id) = (up, up_id);
    }
    Err(Errno::LOOP)
}

/// The parent folder and the last name of `rel`.
pub fn split(rel: &Path) -> (&Path, &OsStr) {
    (
        rel.parent().unwrap_or(Path::new("")),
        rel.file_name().unwrap_or_default(),
    )
}

/// Opens the regular file `rel` below `root` with no symlink follow. With `id`, the file must still be that device and
/// inode. The entry is opened with O_PATH first: a FIFO or a device that another program put at the name is never
/// opened for a read.
pub fn open_file(
    root: BorrowedFd<'_>,
    rel: &Path,
    id: Option<(u64, u64)>,
) -> io::Result<(File, rustix::fs::Stat)> {
    let (parent, name) = split(rel);
    let dir = open_dirs(root, parent, false)?;
    let path = rustix::fs::openat(&dir, name, PATH_FLAGS, Mode::empty())?;
    let st = rustix::fs::fstat(&path)?;
    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
        return Err(io::Error::other("not a regular file"));
    }
    if id.is_some_and(|id| id != file_id(&st)) {
        return Err(io::Error::other("the file changed after the walk"));
    }
    Ok((File::from(reopen(&path)?), st))
}

/// Opens the inode of the O_PATH descriptor `path` for a read. The magic link in `/proc/self/fd` gives that inode, not
/// the entry that has its name now.
fn reopen(path: &OwnedFd) -> io::Result<OwnedFd> {
    let link = format!("/proc/self/fd/{}", path.as_raw_fd());
    Ok(rustix::fs::open(link.as_str(), FILE_FLAGS, Mode::empty())?)
}

// st_dev and st_ino are u32 on some targets.
#[allow(clippy::useless_conversion)]
pub fn file_id(st: &rustix::fs::Stat) -> (u64, u64) {
    (u64::from(st.st_dev), u64::from(st.st_ino))
}

/// Status change time in nanoseconds. A write or a `futimens` changes it, and no program can set it back.
// st_ctime is 32 bits on some targets.
#[allow(clippy::unnecessary_cast)]
pub fn ctime_ns(st: &rustix::fs::Stat) -> i64 {
    (st.st_ctime as i64)
        .saturating_mul(1_000_000_000)
        .saturating_add(st.st_ctime_nsec as i64)
}

/// The walk of a source folder (IMP-002, B6). It follows no symlink. It opens each entry with O_PATH and O_NOFOLLOW,
/// reads its type with `fstat`, and opens only a folder. Only regular files are found. A hidden entry, an empty file, a
/// symlink and each other file type go into `skipped` (IMP-016). Names are bytes, also when they are not UTF-8
/// (IMP-019). The files are in the order of their path bytes. A folder with the device and inode of one of `refused`
/// (the library folder and its `.vernicia`) is skipped: a bind mount can put it below the source. A folder on another
/// mount than its parent is skipped when its [`Place`] is in the library: a bind mount of a folder in the library.
///
/// With `only` (folder below `root`, name prefixes), the walk reads only the entries of these folders whose names start
/// with one of the prefixes. It opens each folder with no symlink follow and goes into no folder below it. A folder of
/// `only` in the library (by `refused` up through `..`, or by its place) gives no entry. A set `cancel` stops the walk
/// at the next entry (IMP-013).
pub fn walk(
    root: BorrowedFd<'_>,
    only: Option<&BTreeMap<PathBuf, Vec<Vec<u8>>>>,
    refused: &[(u64, u64)],
    guard: &Guard,
    cancel: &AtomicBool,
) -> Walk {
    let mut out = Walk::default();
    let mnt = mnt_id(root).unwrap_or(0);
    let ctx = |keep| Ctx {
        refused,
        guard,
        cancel,
        keep,
    };
    match only {
        None => walk_dir(root, &PathBuf::new(), 0, mnt, &ctx(None), &mut out),
        Some(only) => {
            for (rel, keep) in only {
                let dir = open_dirs(root, rel, false)
                    .map_err(io::Error::from)
                    .and_then(
                        |d| match under(d.as_fd(), refused)? || guard.holds(d.as_fd())? {
                            true => Err(io::Error::other("the folder is in the library")),
                            false => Ok(d),
                        },
                    );
                match dir {
                    Ok(d) => walk_dir(d.as_fd(), rel, 0, mnt, &ctx(Some(keep)), &mut out),
                    Err(e) => out
                        .skipped
                        .push((rel.clone(), Skip::Unreadable(e.to_string()))),
                }
            }
        }
    }
    out.files.sort_by(|a, b| {
        a.rel
            .as_os_str()
            .as_bytes()
            .cmp(b.rel.as_os_str().as_bytes())
    });
    out
}

/// The walk of one file of a trash: the entry `name` of the folder `root`.
pub fn one(root: BorrowedFd<'_>, name: &Path) -> Walk {
    let mut out = Walk::default();
    match rustix::fs::statat(root, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile => {
            out.skipped.push((name.to_owned(), Skip::NotRegular));
        }
        Ok(st) if st.st_size == 0 => out.skipped.push((name.to_owned(), Skip::Empty)),
        Ok(st) => {
            let (dev, ino) = file_id(&st);
            out.files.push(Found {
                rel: name.to_owned(),
                dev,
                ino,
                size: st.st_size as u64,
            });
        }
        Err(e) => out
            .skipped
            .push((name.to_owned(), Skip::Unreadable(e.to_string()))),
    }
    out
}

/// What each folder of one walk reads. `keep`: only the names with one of these prefixes, and no folder.
struct Ctx<'a> {
    refused: &'a [(u64, u64)],
    guard: &'a Guard,
    cancel: &'a AtomicBool,
    keep: Option<&'a [Vec<u8>]>,
}

fn walk_dir(
    dir: BorrowedFd<'_>,
    rel: &Path,
    depth: usize,
    mnt: u64,
    ctx: &Ctx<'_>,
    out: &mut Walk,
) {
    if ctx.cancel.load(Ordering::Relaxed) {
        return;
    }
    let entries = match rustix::fs::Dir::read_from(dir) {
        Ok(d) => d,
        Err(e) => {
            out.skipped
                .push((rel.to_owned(), Skip::Unreadable(e.to_string())));
            return;
        }
    };
    let mut names: Vec<(CString, FileType)> = Vec::new();
    for e in entries {
        match e {
            Ok(e) if matches!(e.file_name().to_bytes(), b"." | b"..") => {}
            Ok(e) => names.push((e.file_name().to_owned(), e.file_type())),
            Err(e) => {
                out.skipped
                    .push((rel.to_owned(), Skip::Unreadable(e.to_string())));
                return;
            }
        }
    }
    names.sort_by(|a, b| a.0.cmp(&b.0));
    if let Some(keep) = ctx.keep {
        names.retain(|(n, ty)| {
            *ty != FileType::Directory && keep.iter().any(|p| n.to_bytes().starts_with(p))
        });
    }
    for (name, ty) in names {
        if ctx.cancel.load(Ordering::Relaxed) {
            return;
        }
        let path = rel.join(OsStr::from_bytes(name.to_bytes()));
        if name.to_bytes().starts_with(b".") {
            out.skipped.push((path, Skip::Hidden));
            continue;
        }
        // The type of the folder entry saves the open of a device. The fstat below is the check.
        match ty {
            FileType::Symlink => {
                out.skipped.push((path, Skip::Symlink));
                continue;
            }
            FileType::Fifo
            | FileType::CharacterDevice
            | FileType::BlockDevice
            | FileType::Socket => {
                out.skipped.push((path, Skip::NotRegular));
                continue;
            }
            _ => {}
        }
        let st = rustix::fs::openat(dir, name.as_c_str(), PATH_FLAGS, Mode::empty())
            .and_then(|fd| Ok((rustix::fs::fstat(&fd)?, fd)));
        let (st, fd) = match st {
            Ok(st) => st,
            Err(e) => {
                out.skipped.push((path, Skip::Unreadable(e.to_string())));
                continue;
            }
        };
        let ty = FileType::from_raw_mode(st.st_mode);
        // A folder on another mount: its place in its file system tells if it is in the library.
        let child_mnt = match ty {
            FileType::Directory => mnt_id(fd.as_fd()).unwrap_or(0),
            _ => mnt,
        };
        let mount = match child_mnt != mnt {
            true => ctx.guard.holds(fd.as_fd()),
            false => Ok(false),
        };
        match ty {
            FileType::Directory if ctx.keep.is_some() => {}
            FileType::Directory
                if ctx.refused.contains(&file_id(&st)) || matches!(mount, Ok(true)) =>
            {
                out.skipped.push((path, Skip::LibraryFolder))
            }
            FileType::Directory if let Err(e) = mount => out
                .skipped
                .push((path, Skip::Unreadable(format!("the mount: {e}")))),
            FileType::Directory if depth + 1 >= DEPTH_MAX => {
                out.skipped.push((path, Skip::TooDeep))
            }
            FileType::Directory => match rustix::fs::openat(&fd, ".", DIR_FLAGS, Mode::empty()) {
                Ok(d) => walk_dir(d.as_fd(), &path, depth + 1, child_mnt, ctx, out),
                Err(e) => out.skipped.push((path, Skip::Unreadable(e.to_string()))),
            },
            FileType::Symlink => out.skipped.push((path, Skip::Symlink)),
            FileType::RegularFile if st.st_size == 0 => out.skipped.push((path, Skip::Empty)),
            FileType::RegularFile => {
                let (dev, ino) = file_id(&st);
                out.files.push(Found {
                    rel: path,
                    dev,
                    ino,
                    size: st.st_size as u64,
                });
            }
            _ => out.skipped.push((path, Skip::NotRegular)),
        }
    }
}

/// Reads `r` to its end in units of [`CHUNK`] and gives each unit to `f`. After the first unit, a set `cancel` stops
/// the read with an error that [`is_cancelled`] knows. Thus a file that fits in one unit always ends.
fn chunks(
    mut r: impl Read,
    cancel: &AtomicBool,
    mut f: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let mut buf = vec![0u8; CHUNK];
    let mut first = true;
    loop {
        match r.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(_) if !first && cancel.load(Ordering::Relaxed) => {
                return Err(io::Error::other(Cancelled));
            }
            Ok(n) => {
                first = false;
                f(&buf[..n])?;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// The sha256 of the rest of `r`. A set `cancel` stops it (IMP-013).
pub fn sha256(r: impl Read, cancel: &AtomicBool) -> io::Result<[u8; 32]> {
    sha256_max(r, u64::MAX, cancel).map(|(h, _)| h)
}

/// [`sha256`] of a rest of at most `max` bytes. It reads at most `max + 1` bytes, and a longer rest fails: a file can
/// grow after the check of its size (B7).
pub fn sha256_max(r: impl Read, max: u64, cancel: &AtomicBool) -> io::Result<([u8; 32], u64)> {
    let mut h = Sha256::new();
    let mut n = 0u64;
    chunks(r.take(max.saturating_add(1)), cancel, |b| {
        n += b.len() as u64;
        if n > max {
            return Err(too_large(max));
        }
        h.update(b);
        Ok(())
    })?;
    Ok((h.finalize().into(), n))
}

fn too_large(max: u64) -> io::Error {
    io::Error::other(format!("it is larger than {max} bytes"))
}

/// Opens or makes `.vernicia/tmp` (mode 0700) below the library folder, with no symlink follow. The `.vernicia` in
/// `library` must be the folder that `db` has open: else another program put a folder at the name, or `library` is
/// not the library of `db`.
pub fn tmp_dir(library: BorrowedFd<'_>, db: &crate::db::Db) -> Result<OwnedFd, crate::db::Error> {
    let dir = open_dotv(library, db)?;
    Ok(crate::pinned::private_dir(
        &dir,
        TMP,
        &db.library().join(crate::db::DIR).join(TMP),
    )?)
}

/// The mount id of the folder `fd` (`statx`, `STATX_MNT_ID`): the id of `/proc/self/mountinfo`.
pub fn mnt_id(fd: BorrowedFd<'_>) -> rustix::io::Result<u64> {
    let st = rustix::fs::statx(fd, "", AtFlags::EMPTY_PATH, rustix::fs::StatxFlags::MNT_ID)?;
    if st.stx_mask & rustix::fs::StatxFlags::MNT_ID.bits() == 0 {
        return Err(Errno::NOSYS);
    }
    Ok(st.stx_mnt_id)
}

/// The place of a folder in its file system: the device of the file system (`major:minor` of
/// `/proc/self/mountinfo`) and the path of the folder from the root of the file system. A bind mount gives a folder
/// another path in the namespace, but not another place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    dev: Vec<u8>,
    path: Vec<u8>,
}

impl Place {
    /// True when `self` is `other` or a folder below it.
    pub fn within(&self, other: &Place) -> bool {
        self.dev == other.dev
            && (other.path == b"/"
                || self.path == other.path
                || self
                    .path
                    .strip_prefix(&other.path[..])
                    .is_some_and(|r| r.starts_with(b"/")))
    }
}

/// One mount of `/proc/self/mountinfo`: the id, the device, the root of the mount in its file system, the mount point and
/// the type of the file system (empty when the line has none).
type Mount = (u64, Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>);

/// The mounts of `/proc/self/mountinfo`.
pub struct Mounts(Vec<Mount>);

/// A field of mountinfo with each octal escape (`\040` for a space) as its byte.
fn unescape(field: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(field.len());
    let mut i = 0;
    while i < field.len() {
        let oct = field
            .get(i + 1..i + 4)
            .filter(|d| field[i] == b'\\' && d.iter().all(|c| (b'0'..=b'7').contains(c)));
        match oct {
            Some(d) => {
                out.push(d.iter().fold(0u8, |a, c| a.wrapping_mul(8) + (c - b'0')));
                i += 4;
            }
            None => {
                out.push(field[i]);
                i += 1;
            }
        }
    }
    out
}

impl Mounts {
    pub fn read() -> io::Result<Self> {
        Ok(Self::parse(&std::fs::read("/proc/self/mountinfo")?))
    }

    /// The id, the mount point and the type of the file system of each mount.
    pub fn iter(&self) -> impl Iterator<Item = (u64, &Path, &[u8])> {
        self.0
            .iter()
            .map(|m| (m.0, Path::new(OsStr::from_bytes(&m.3)), &m.4[..]))
    }

    pub fn parse(text: &[u8]) -> Self {
        let mounts = text
            .split(|b| *b == b'\n')
            .filter_map(|line| {
                let f: Vec<&[u8]> = line.split(|b| *b == b' ').collect();
                let id = std::str::from_utf8(f.first()?).ok()?.parse().ok()?;
                Some((
                    id,
                    f.get(2)?.to_vec(),
                    unescape(f.get(3)?),
                    unescape(f.get(4)?),
                    // Optional fields with no fixed number are before the hyphen.
                    f.iter()
                        .skip(6)
                        .skip_while(|x| **x != b"-")
                        .nth(1)
                        .map(|x| x.to_vec())
                        .unwrap_or_default(),
                ))
            })
            .collect();
        Self(mounts)
    }

    /// The place of the folder `fd`. Its path comes from `/proc/self/fd`, with the mount point of its mount replaced
    /// by the root of that mount.
    pub fn place(&self, fd: BorrowedFd<'_>) -> io::Result<Place> {
        let id = mnt_id(fd)?;
        let (_, dev, root, point, _) = self
            .0
            .iter()
            .find(|m| m.0 == id)
            .ok_or_else(|| io::Error::other("the mount is not in /proc/self/mountinfo"))?;
        let path = std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd()))?;
        let path = path.as_os_str().as_bytes();
        let rest = match &point[..] {
            b"/" => path,
            p => path
                .strip_prefix(p)
                .filter(|r| r.is_empty() || r.starts_with(b"/"))
                .ok_or_else(|| io::Error::other("the folder is not below its mount point"))?,
        };
        let mut full = if root == b"/" {
            Vec::new()
        } else {
            root.clone()
        };
        full.extend_from_slice(rest);
        if full.is_empty() {
            full.push(b'/');
        }
        Ok(Place {
            dev: dev.clone(),
            path: full,
        })
    }
}

/// The places of the library folder and its `.vernicia`, for the checks of a source folder and of the walk.
pub struct Guard {
    pub mounts: Mounts,
    pub lib: Place,
    pub dotv: Place,
}

impl Guard {
    /// True when the folder `fd` is in the library folder or in `.vernicia` by its place. A bind mount of a folder in
    /// the library has no `..` into the library, so the check of the device and inode of each folder up from it does
    /// not find the library.
    pub fn holds(&self, fd: BorrowedFd<'_>) -> io::Result<bool> {
        let p = self.mounts.place(fd)?;
        Ok(p.within(&self.lib) || p.within(&self.dotv))
    }
}

/// Opens `.vernicia` below the library folder with no symlink follow. It must be the folder that `db` has open: else
/// another program put a folder at the name, or `library` is not the library of `db`.
pub fn open_dotv(library: BorrowedFd<'_>, db: &crate::db::Db) -> Result<OwnedFd, crate::db::Error> {
    let shown = db.library().join(crate::db::DIR);
    let unsafe_ = |why: String| {
        crate::db::Error::new(
            crate::db::Kind::Unsafe,
            format!("{}: {why}", shown.display()),
        )
    };
    let dir = rustix::fs::openat(library, crate::db::DIR, DIR_FLAGS, Mode::empty())
        .map_err(|e| unsafe_(e.to_string()))?;
    let id = rustix::fs::fstat(&dir).map_err(|e| unsafe_(e.to_string()))?;
    if Ok(file_id(&id)) != db.dir_id() {
        return Err(unsafe_("it is not the folder of the open database".into()));
    }
    Ok(dir)
}

/// `linkat` with the fault seam of the IT tier: `VERNICIA_IT_LINK_ERRNO=<errno>` makes it fail with that error, as
/// on a file system with no hard links.
fn linkat(
    tmp: BorrowedFd<'_>,
    temp: &OsStr,
    dir: BorrowedFd<'_>,
    name: &OsStr,
) -> rustix::io::Result<()> {
    #[cfg(feature = "it")]
    if let Some(e) = std::env::var("VERNICIA_IT_LINK_ERRNO")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        return Err(Errno::from_raw_os_error(e));
    }
    rustix::fs::linkat(tmp, temp, dir, name, AtFlags::empty())
}

/// Gives the temp file `temp` the new name `name` in `dir`, and never replaces an entry. `linkat` makes a second name.
/// A file system with no hard links (exFAT, FAT: `EPERM`, `EOPNOTSUPP` or `EINVAL`), or with one name at most for a
/// file (`EMLINK`), gets `renameat2` with `RENAME_NOREPLACE`, which moves the temp name. Then the new name must be a
/// regular file with the device and inode `id` of the checked copy, which the caller keeps open. `Ok(false)`: the new
/// name is another file; it stays, the import did not make it.
pub fn place_file(
    tmp: BorrowedFd<'_>,
    temp: &OsStr,
    dir: BorrowedFd<'_>,
    name: &OsStr,
    id: (u64, u64),
) -> rustix::io::Result<bool> {
    place_after(linkat(tmp, temp, dir, name), tmp, temp, dir, name, id)
}

/// [`place_file`] after the `linkat` result `link`.
fn place_after(
    link: rustix::io::Result<()>,
    tmp: BorrowedFd<'_>,
    temp: &OsStr,
    dir: BorrowedFd<'_>,
    name: &OsStr,
    id: (u64, u64),
) -> rustix::io::Result<bool> {
    match link {
        Err(Errno::PERM | Errno::OPNOTSUPP | Errno::INVAL | Errno::MLINK) => {
            rustix::fs::renameat_with(tmp, temp, dir, name, rustix::fs::RenameFlags::NOREPLACE)?
        }
        r => r?,
    }
    Ok(is_file(dir, name, id))
}

/// Why a file operation in the library failed.
#[derive(Debug)]
pub enum CopyError {
    /// The library file system is full (`ENOSPC`, `EDQUOT`, `EFBIG`): the import stops (IMP-012).
    Full(String),
    Cancelled,
    Other(String),
}

impl CopyError {
    pub fn from_io(e: io::Error) -> Self {
        match e.raw_os_error() {
            _ if is_cancelled(&e) => Self::Cancelled,
            Some(c)
                if [Errno::NOSPC, Errno::DQUOT, Errno::FBIG]
                    .iter()
                    .any(|n| n.raw_os_error() == c) =>
            {
                Self::Full(e.to_string())
            }
            _ => Self::Other(e.to_string()),
        }
    }

    pub fn from_errno(e: Errno) -> Self {
        Self::from_io(e.into())
    }
}

/// Copies `src` to the new file `name` in the temp folder. The copy gets the permission bits of the source without
/// the execute bits, less the umask (as `cp` does), and the modification time of the source. Gives the open copy:
/// [`verify`] reads it through this descriptor, and the caller compares each later name with its inode. The caller
/// flushes the file system once for the batch (`syncfs`) before [`verify`] (IMP-010). On an error the temp file is
/// removed. A set `cancel` stops the copy (IMP-013). The copy reads at most `max + 1` bytes: a longer source fails.
pub fn copy(
    src: &mut File,
    tmp: BorrowedFd<'_>,
    name: &str,
    st: &rustix::fs::Stat,
    max: u64,
    cancel: &AtomicBool,
) -> Result<File, CopyError> {
    let r = copy_in(src, tmp, name, st, max, cancel);
    if r.is_err() {
        let _ = rustix::fs::unlinkat(tmp, name, AtFlags::empty());
    }
    r
}

// st_mtime is 32 bits on some targets.
#[allow(clippy::unnecessary_cast)]
fn copy_in(
    src: &mut File,
    tmp: BorrowedFd<'_>,
    name: &str,
    st: &rustix::fs::Stat,
    max: u64,
    cancel: &AtomicBool,
) -> Result<File, CopyError> {
    let io = CopyError::from_errno;
    let fd = rustix::fs::openat(
        tmp,
        name,
        OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(st.st_mode as u32 & 0o666),
    )
    .map_err(io)?;
    let mut dst = File::from(fd);
    src.rewind().map_err(CopyError::from_io)?;
    let mut n = 0u64;
    chunks((&*src).take(max.saturating_add(1)), cancel, |b| {
        n += b.len() as u64;
        if n > max {
            return Err(too_large(max));
        }
        dst.write_all(b)
    })
    .map_err(CopyError::from_io)?;
    failpoint!("import-after-copy");
    let when = rustix::fs::Timespec {
        tv_sec: st.st_mtime as i64,
        tv_nsec: st.st_mtime_nsec as _,
    };
    rustix::fs::futimens(
        &dst,
        &Timestamps {
            last_access: when,
            last_modification: when,
        },
    )
    .map_err(io)?;
    Ok(dst)
}

/// After the flush: checks that the copy `file` (the descriptor from [`copy`]) has the sha256 `sha`. The page cache
/// of the file is dropped first, so the check reads the disk. The temp name is not used: another program can change
/// the entry, but not the inode of this descriptor.
pub fn verify(mut file: &File, sha: &[u8; 32], cancel: &AtomicBool) -> Result<(), CopyError> {
    let _ = rustix::fs::fadvise(file, 0, None, rustix::fs::Advice::DontNeed);
    file.rewind().map_err(CopyError::from_io)?;
    let got = sha256(file, cancel).map_err(CopyError::from_io)?;
    (&got == sha).then_some(()).ok_or_else(|| {
        CopyError::Other("the library copy has another sha256 than the source".into())
    })
}

/// The start of the name of a plain file in `.vernicia/tmp` that an unlock of locked pictures makes.
pub const VAULT_TEMP: &str = "vault-";

/// True when the entry `name` in `dir` is a regular file with the device and inode `id`. No symlink follow.
pub fn is_file(dir: BorrowedFd<'_>, name: &OsStr, id: (u64, u64)) -> bool {
    rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW).is_ok_and(|st| {
        FileType::from_raw_mode(st.st_mode) == FileType::RegularFile && file_id(&st) == id
    })
}

/// True when the library file `rel` has the sha256 `sha`.
pub fn same_bytes(lib: BorrowedFd<'_>, rel: &Path, sha: &[u8; 32]) -> bool {
    open_file(lib, rel, None)
        .and_then(|(f, _)| sha256(f, &NO_CANCEL))
        .is_ok_and(|s| &s == sha)
}

/// Deletes the source `rel` when it is still the file that the import hashed: the same device, inode, size,
/// modification time and status change time. The status change time catches a write that set the modification time
/// back. A change after the last `statat` and before the `unlinkat` cannot be seen: Linux has no unlink of an inode.
pub fn delete_source(
    src: BorrowedFd<'_>,
    rel: &Path,
    was: &rustix::fs::Stat,
) -> Result<(), String> {
    let (parent, name) = split(rel);
    let dir = open_dirs(src, parent, false).map_err(|e| e.to_string())?;
    let st =
        rustix::fs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW).map_err(|e| e.to_string())?;
    if file_id(&st) != file_id(was)
        || st.st_size != was.st_size
        || mtime_ns(&st) != mtime_ns(was)
        || ctime_ns(&st) != ctime_ns(was)
    {
        return Err("it changed during the import".into());
    }
    rustix::fs::unlinkat(&dir, name, AtFlags::empty()).map_err(|e| e.to_string())
}

/// The longest path that the recovery accepts from the database.
pub const DB_PATH_MAX: usize = 4096;

/// B7: a library path from the database. It must be relative, and each component must be a plain name that does not
/// start with a dot. Thus `..`, `.`, an empty component, an absolute path and a path into `.vernicia` are refused.
/// The code that uses the path opens it with [`open_dirs`], below the library folder and with no symlink follow.
pub fn db_rel(bytes: &[u8]) -> Option<&Path> {
    let ok = !bytes.is_empty()
        && bytes.len() <= DB_PATH_MAX
        && bytes
            .split(|b| *b == b'/')
            .all(|c| !c.is_empty() && c[0] != b'.' && !c.contains(&0));
    ok.then(|| Path::new(OsStr::from_bytes(bytes)))
}

/// B7: a temp path from the database. It must be `.vernicia/tmp/<name>`, and `<name>` must be one plain name that
/// does not start with a dot. Returns the name.
pub fn db_temp(bytes: &[u8]) -> Option<&OsStr> {
    let name = bytes.strip_prefix(&tmp_prefix()[..])?;
    let ok = bytes.len() <= DB_PATH_MAX
        && !name.is_empty()
        && name[0] != b'.'
        && !name.contains(&b'/')
        && !name.contains(&0);
    ok.then(|| OsStr::from_bytes(name))
}

/// `name` with the number `n` before its extension: `a.jpg` gives `a-1.jpg` (LIB-013).
pub fn numbered(name: &OsStr, n: u32) -> std::ffi::OsString {
    let b = name.as_bytes();
    let (stem, ext) = match b.iter().rposition(|c| *c == b'.') {
        Some(i) if i > 0 => b.split_at(i),
        _ => (b, &b""[..]),
    };
    let mut out = stem.to_vec();
    out.extend_from_slice(format!("-{n}").as_bytes());
    out.extend_from_slice(ext);
    std::ffi::OsString::from(std::ffi::OsStr::from_bytes(&out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn db_paths() {
        assert!(db_rel(b"2024/05/01/a b (1).jpg").is_some());
        assert!(db_rel(b"undated/\xff\xfe.jpg").is_some());
        for bad in [
            &b""[..],
            b"/etc/passwd",
            b"../x.jpg",
            b"2024/../../x.jpg",
            b"2024/./x.jpg",
            b"2024//x.jpg",
            b"2024/x.jpg/",
            b".vernicia/vernicia.db",
            b"a\0b",
        ] {
            assert!(db_rel(bad).is_none(), "{bad:?}");
        }
        assert_eq!(db_temp(b".vernicia/tmp/3-7"), Some(OsStr::new("3-7")));
        for bad in [
            &b".vernicia/tmp/"[..],
            b".vernicia/tmp/../x",
            b".vernicia/tmp/a/b",
            b".vernicia/tmp/..",
            b"/tmp/x",
            b"tmp/x",
            &[b".vernicia/tmp/".as_slice(), &[b'a'; 4096]].concat()[..],
        ] {
            assert!(db_temp(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn mountinfo_places() {
        let m = Mounts::parse(
            b"22 1 0:21 / / rw - ext4 /dev/x rw\n\
              40 22 0:21 /users/u/lib/my\\040dir /mnt/a\\040b rw - ext4 /dev/x rw\n\
              bad line\n",
        );
        assert_eq!(m.0.len(), 2);
        assert_eq!(m.0[1].2, b"/users/u/lib/my dir");
        assert_eq!(m.0[1].3, b"/mnt/a b");
        assert_eq!(m.0[1].4, b"ext4");
        let place = |dev: &[u8], path: &[u8]| Place {
            dev: dev.to_vec(),
            path: path.to_vec(),
        };
        let lib = place(b"0:21", b"/users/u/lib");
        assert!(place(b"0:21", b"/users/u/lib").within(&lib));
        assert!(place(b"0:21", b"/users/u/lib/2024").within(&lib));
        assert!(!place(b"0:21", b"/users/u/library").within(&lib));
        assert!(!place(b"0:22", b"/users/u/lib/2024").within(&lib));
        assert!(!lib.within(&place(b"0:21", b"/users/u/lib/2024")));
        assert!(lib.within(&place(b"0:21", b"/")));
        assert_eq!(unescape(b"a\\134b\\01"), b"a\\b\\01");
    }

    /// The fallback of a file system with no hard links never replaces an entry: the rename with RENAME_NOREPLACE
    /// fails with EEXIST, and both files keep their bytes. The control: with a free name, the rename moves the file.
    #[test]
    fn rename_fallback_never_replaces() {
        // Below the build output: the test binary is in `<target>/<profile>/deps`.
        let exe = std::env::current_exe().unwrap();
        let root = exe.parent().unwrap().join("fsx-unit/rename");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("temp"), b"new").unwrap();
        std::fs::write(root.join("final"), b"old").unwrap();
        let dir = open_root(&root).unwrap();
        let id = file_id(&rustix::fs::stat(root.join("temp")).unwrap());
        let (t, f) = (OsStr::new("temp"), OsStr::new("final"));
        let r = place_after(Err(Errno::PERM), dir.as_fd(), t, dir.as_fd(), f, id);
        assert_eq!(r, Err(Errno::EXIST));
        assert_eq!(std::fs::read(root.join("final")).unwrap(), b"old");
        assert_eq!(std::fs::read(root.join("temp")).unwrap(), b"new");
        let free = OsStr::new("free");
        let r = place_after(Err(Errno::OPNOTSUPP), dir.as_fd(), t, dir.as_fd(), free, id);
        assert_eq!(r, Ok(true));
        assert!(!root.join("temp").exists());
        assert_eq!(std::fs::read(root.join("free")).unwrap(), b"new");
        // EINVAL: the error of some file systems with no hard links.
        std::fs::write(root.join("temp"), b"new2").unwrap();
        let id = file_id(&rustix::fs::stat(root.join("temp")).unwrap());
        let r = place_after(
            Err(Errno::INVAL),
            dir.as_fd(),
            t,
            dir.as_fd(),
            OsStr::new("free2"),
            id,
        );
        assert_eq!(r, Ok(true));
        assert_eq!(std::fs::read(root.join("free2")).unwrap(), b"new2");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A tree below the build output: `x.jpg`, its sidecar, its version, another file, and 40 folders with 50 files
    /// each.
    fn big_tree(name: &str) -> (PathBuf, OwnedFd, Guard) {
        let exe = std::env::current_exe().unwrap();
        let root = exe.parent().unwrap().join("fsx-unit").join(name);
        let _ = std::fs::remove_dir_all(&root);
        for d in 0..40 {
            let dir = root.join(format!("big/{d}"));
            std::fs::create_dir_all(&dir).unwrap();
            for f in 0..50 {
                std::fs::write(dir.join(format!("x{f}.jpg")), b"x").unwrap();
            }
        }
        for f in ["x.jpg", "x.xmp", "x_modified.jpg", "y.jpg"] {
            std::fs::write(root.join(f), b"x").unwrap();
        }
        let fd = open_root(&root).unwrap();
        let mounts = Mounts::read().unwrap();
        let other = |n: &str| {
            let d = root.parent().unwrap().join(format!("{name}-{n}"));
            std::fs::create_dir_all(&d).unwrap();
            mounts.place(open_root(&d).unwrap().as_fd()).unwrap()
        };
        let (lib, dotv) = (other("lib"), other("dotv"));
        (root, fd, Guard { mounts, lib, dotv })
    }

    fn rels(w: &Walk) -> Vec<&str> {
        w.files.iter().map(|f| f.rel.to_str().unwrap()).collect()
    }

    /// IMP-002 with `only`: the walk of one file reads only the entries near it (its sidecar and its version for
    /// `group`), and goes into no folder of the large tree next to it. The control: the walk of the whole folder finds
    /// each file of the tree.
    #[test]
    fn a_walk_of_one_file_reads_no_folder() {
        let (root, fd, guard) = big_tree("only");
        let near = super::super::group::near(&[PathBuf::from("x.jpg")]);
        let w = walk(fd.as_fd(), Some(&near), &[], &guard, &NO_CANCEL);
        assert_eq!(rels(&w), ["x.jpg", "x.xmp", "x_modified.jpg"]);
        assert!(w.skipped.is_empty(), "{:?}", w.skipped);
        let all = walk(fd.as_fd(), None, &[], &guard, &NO_CANCEL);
        assert_eq!(all.files.len(), 2004);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// IMP-013: a set cancel stops the walk at its next entry. The control: the same walk with no cancel finds each
    /// file.
    #[test]
    fn a_cancel_stops_the_walk() {
        let (root, fd, guard) = big_tree("cancel");
        let cancel = AtomicBool::new(true);
        let w = walk(fd.as_fd(), None, &[], &guard, &cancel);
        assert!(
            w.files.is_empty() && w.skipped.is_empty(),
            "{}",
            w.files.len()
        );
        cancel.store(false, Ordering::Relaxed);
        assert_eq!(
            walk(fd.as_fd(), None, &[], &guard, &cancel).files.len(),
            2004
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn numbered_names() {
        assert_eq!(numbered(OsStr::new("a.jpg"), 1), "a-1.jpg");
        assert_eq!(numbered(OsStr::new("a.b.jpg"), 2), "a.b-2.jpg");
        assert_eq!(numbered(OsStr::new("noext"), 3), "noext-3");
    }
}
