//! The look into the trash of the desktop: the trash folders of the freedesktop.org trash specification 1.0, their info
//! files and the list of the pictures and videos in them. The file manager and each other program of the user write there,
//! and a drive can come from another person. Thus each name, each info file and each folder is hostile.
//!
//! The caller gives the data folder, the user id and the drives. This module reads no environment variable and does not
//! look for a mount table, so a test never finds the trash of the user.
//!
//! Each call of [`Trashes`] reads the disk: run it on a worker thread. [`drives`] leaves out each file system that can wait for a
//! network or for another program, so a dead server that is in the mount table does not stop [`Trashes::find`]. A dead mount
//! that comes after the read of the table can stop it.

use std::cmp::Reverse;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use rustix::fs::{AtFlags, FileType, Stat, statat};
use rustix::io::Errno;

use crate::db::{Error, Kind};
use crate::import::{self, MediaKind};
use crate::pinned::mtime_ns;

/// The largest info file. An escaped path of [`import::DB_PATH_MAX`] bytes has at most three times this length.
const INFO_MAX: u64 = 16 * 1024;

/// The most memory for the entries of all trash folders ([`cost`]). A trash of a user needs far less.
const LIST_MAX: usize = 256 << 20;

/// The file systems on a local block device. Another type, for example `nfs4`, `cifs` or `fuse.sshfs`, can wait for a server
/// or a program with no end. A type that is not here has no trash for vernicia: a new network file system is then no risk.
const LOCAL: [&[u8]; 20] = [
    b"apfs",
    b"bcachefs",
    b"btrfs",
    b"exfat",
    b"ext2",
    b"ext3",
    b"ext4",
    b"f2fs",
    b"fuseblk",
    b"hfs",
    b"hfsplus",
    b"jfs",
    b"msdos",
    b"nilfs2",
    b"ntfs",
    b"ntfs3",
    b"reiserfs",
    b"vfat",
    b"xfs",
    b"zfs",
];

/// File systems of the system. They have no trash for vernicia, and a path to a drive can cross them with no wait. `autofs`
/// waits only when nothing is mounted on it, and [`drives`] gives a mounted drive. In the place of a trash, `autofs` counts as
/// a mount that can wait.
const SYSTEM: [&[u8]; 26] = [
    b"autofs",
    b"binfmt_misc",
    b"bpf",
    b"cgroup",
    b"cgroup2",
    b"configfs",
    b"debugfs",
    b"devpts",
    b"devtmpfs",
    b"efivarfs",
    b"erofs",
    b"fusectl",
    b"hugetlbfs",
    b"iso9660",
    b"mqueue",
    b"nsfs",
    b"overlay",
    b"proc",
    b"pstore",
    b"ramfs",
    b"securityfs",
    b"selinuxfs",
    b"squashfs",
    b"sysfs",
    b"tmpfs",
    b"tracefs",
];

/// A mounted file system that can have a trash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Drive {
    /// The id of the mount. It finds most changes of the drive at the mount point, but not each one: the kernel can give the
    /// id of an old mount to a new one.
    pub(crate) id: u64,
    pub(crate) point: PathBuf,
}

/// The result of [`drives`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Drives {
    pub list: Vec<Drive>,
    /// Each mount where vernicia does not look for a trash, with the reason. The file systems of the system are not here. The
    /// texts are hostile: see [`Trashes::refused`].
    pub left_out: Vec<(PathBuf, String)>,
}

/// The local drives of `mountinfo`, the text of `/proc/self/mountinfo`. It opens nothing. A mount that can wait with no end
/// is left out, and also a drive whose path goes through such a mount, or that has such a mount in the place of its trash.
pub fn drives(mountinfo: &[u8]) -> Drives {
    let mounts = import::Mounts::parse(mountinfo);
    let slow = |fs: &[u8]| !LOCAL.contains(&fs) && !SYSTEM.contains(&fs);
    let slow_points: Vec<&Path> = mounts.iter().filter(|m| slow(m.2)).map(|m| m.1).collect();
    let mut out = Drives::default();
    let waits: Vec<&Path> = (mounts.iter().filter(|m| slow(m.2) || m.2 == b"autofs"))
        .map(|m| m.1)
        .collect();
    for (id, point, fs) in mounts.iter() {
        let in_trash = |s: &&Path| {
            let below = s.strip_prefix(point).ok().and_then(|r| r.iter().next());
            below.is_some_and(|n| n.as_bytes().starts_with(b".Trash"))
        };
        let why = if slow(fs) {
            let fs = String::from_utf8_lossy(fs);
            format!(
                "a file system of the type “{fs}” can wait for a server or a program with no end"
            )
        } else if !LOCAL.contains(&fs) {
            continue;
        } else if slow_points.iter().any(|s| point.starts_with(s)) || waits.iter().any(in_trash) {
            "its path or its trash is on a mount that can wait with no end".into()
        } else {
            let point = point.to_owned();
            out.list.push(Drive { id, point });
            continue;
        };
        out.left_out.push((point.to_owned(), why));
    }
    out
}

/// Where a trash folder is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// `Trash` in the data folder of the user. Its info files have absolute paths.
    Home,
    /// The trash of a drive. Its info files have paths below the mount point.
    Drive,
    /// The own trash of vernicia, `.vernicia/trash` in the library. The file manager does not show it. Its info files have
    /// paths below the library folder, so they stay right when the folder gets another path.
    Library,
}

/// One trash folder. Its folders are open, so a later change of the path has no effect.
#[derive(Debug)]
pub struct Trash {
    pub place: Place,
    /// The data folder, the mount point or the library folder. Joined with [`Entry::first`], it gives the full first path.
    pub top: PathBuf,
    /// The path of the trash folder, for a message.
    pub path: PathBuf,
    /// True when another user can change the names in the trash folder, in `files` or in `info`: group or other can write
    /// there, or another user owns the `.Trash` of the drive. It does not cover the top folder of the drive: a user who can
    /// write there can put another folder in the place of the trash, but the open folders here stay the same. A read stays
    /// safe, but no code must write into such a trash or delete a name in it.
    pub exposed: bool,
    pub(crate) files: OwnedFd,
    /// `None` when the folder is absent. The files then have no first path.
    pub(crate) info: Option<OwnedFd>,
    /// The device and inode of `files`.
    pub(crate) id: (u64, u64),
}

/// The trash folders of one user.
#[derive(Debug)]
pub struct Trashes {
    /// The home trash first. A drive with two mount points is here one time.
    pub list: Vec<Trash>,
    /// Each place where vernicia did not look, with the reason: a trash that fails a check, a drive that does not open, and
    /// [`Drives::left_out`]. These places are not here: an absent data folder, the file systems of the system, a drive that is
    /// not mounted, and a folder in the trash. Thus no list and no empty `refused` proves the delete of a file. The paths and
    /// the reasons can have hostile names: show them with [`crate::item::screen_text`].
    pub refused: Vec<(PathBuf, String)>,
    pub(crate) uid: u32,
}

/// The file at a name in the trash when the list saw it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Identity {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_ns: i64,
    /// No program can set this time back. A new name or a new mode of the file changes it too.
    pub ctime_ns: i64,
}

impl Identity {
    pub(crate) fn of(st: &Stat) -> Self {
        let (dev, ino) = import::file_id(st);
        Self {
            dev,
            ino,
            size: st.st_size as u64,
            mtime_ns: mtime_ns(st),
            ctime_ns: import::ctime_ns(st),
        }
    }
}

/// A picture or a video in the trash. The names are hostile text: show them with [`crate::item::screen_text`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The index in [`Trashes::list`].
    pub trash: usize,
    name: OsString,
    /// The path before the delete: absolute in the home trash, below [`Trash::top`] in each other trash. `None` when the
    /// info file is absent or bad. It has no `..`, but a folder of it can be a link or can be hidden.
    pub first: Option<PathBuf>,
    /// The time of the delete in seconds, as a clock at the place showed it (as `item.capture_ts`).
    pub deleted: Option<i64>,
    pub id: Identity,
    pub kind: MediaKind,
}

impl Entry {
    /// The name in the trash. It can differ from the name of the first path.
    pub fn name(&self) -> &OsStr {
        &self.name
    }
}

/// The content of all trash folders.
#[derive(Debug, Default)]
pub struct Listing {
    /// The newest delete first. An entry with no date is after the others.
    pub entries: Vec<Entry>,
    /// What each trash gave beside its entries, in the order of [`Trashes::list`].
    pub parts: Vec<Part>,
    /// Each folder in a trash: the index of its trash, and its first path as in [`Entry::first`]. No code looks into it.
    pub(crate) folders: Vec<(usize, Option<PathBuf>)>,
    /// The sidecars, in the order of the entries. [`Part::others`] counts them too.
    pub(crate) sidecars: Vec<Entry>,
}

/// The counts of one trash.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Part {
    /// Files of other kinds, and links and devices.
    pub others: u64,
    /// Files that vernicia does not use: another user owns them, they are on another drive, or the disk
    /// gives an error for them.
    pub refused: u64,
    /// Pictures, videos, sidecars and folders with no entry, because there are too many ([`LIST_MAX`]).
    pub left_out: u64,
    /// Why the list of this trash is not complete.
    pub failed: Option<String>,
}

impl Trashes {
    /// No trash folder.
    pub(crate) fn new(uid: u32) -> Self {
        Self {
            list: Vec::new(),
            refused: Vec::new(),
            uid,
        }
    }

    /// Finds the trash folders of the user `uid`: `Trash` in `data_home` (`$XDG_DATA_HOME`), and on each drive
    /// `.Trash/<uid>` and `.Trash-<uid>`. With `library`, the own trash in this folder comes last. It makes no folder. A
    /// trash that is absent is no error. Each other reason not to use a place is in [`Trashes::refused`].
    pub fn find(data_home: &Path, uid: u32, drives: &Drives, library: Option<&Path>) -> Self {
        let mut t = Self::new(uid);
        t.refused.clone_from(&drives.left_out);
        match import::open_root(data_home) {
            Ok(top) => {
                // The user can have a mount for the home trash.
                let dir = import::open_beneath(top.as_fd(), Path::new("Trash"), false);
                t.add(Place::Home, dir, false, data_home, Path::new("Trash"));
            }
            Err(Errno::NOENT) => {}
            Err(e) => t.refused.push((data_home.to_owned(), refusal(e))),
        }
        for Drive { id, point } in &drives.list {
            match import::open_root(point).and_then(|d| Ok((import::mnt_id(d.as_fd())?, d))) {
                Ok((mnt, top)) if mnt == *id => t.add_drive(top.as_fd(), point),
                Ok(_) => t
                    .refused
                    .push((point.clone(), "another drive is there now".into())),
                Err(e) => t.refused.push((point.clone(), refusal(e))),
            }
        }
        if let Some(library) = library {
            match import::open_root(library) {
                Ok(top) => {
                    let rel = Path::new(crate::db::DIR).join(crate::item::TRASH);
                    // A library with only the numbered folders of the old layout has no `files`, and thus no own trash.
                    let dir = import::open_beneath(top.as_fd(), &rel, true).and_then(|d| {
                        import::open_beneath(d.as_fd(), Path::new("files"), true).map(|_| d)
                    });
                    t.add(Place::Library, dir, false, library, &rel);
                }
                Err(e) => t.refused.push((library.to_owned(), refusal(e))),
            }
        }
        t
    }

    /// Adds the two trash folders of the drive with the top folder `top`.
    fn add_drive(&mut self, top: BorrowedFd<'_>, point: &Path) {
        let shared = Path::new(".Trash");
        match import::open_beneath(top, shared, true).and_then(|d| Ok((rustix::fs::fstat(&d)?, d)))
        {
            // The names in a folder with no sticky bit belong to each user who can write there.
            Ok((st, _)) if st.st_mode & 0o1000 == 0 => {
                let why = "it has no sticky bit".to_owned();
                self.refused.push((point.join(shared), why));
            }
            Ok((st, dir)) => {
                #[cfg(test)]
                tests::hook("sticky");
                let name = self.uid.to_string();
                let exposed = owner_is_other(st.st_uid, self.uid);
                let own = import::open_beneath(dir.as_fd(), Path::new(&name), true);
                self.add(Place::Drive, own, exposed, point, &shared.join(&name));
            }
            Err(Errno::NOENT) => {}
            Err(e) => self.refused.push((point.join(shared), refusal(e))),
        }
        let rel = PathBuf::from(format!(".Trash-{}", self.uid));
        let dir = import::open_beneath(top, &rel, true);
        self.add(Place::Drive, dir, false, point, &rel);
    }

    /// Adds the trash with the folder `dir`, at `rel` below `top`.
    pub(crate) fn add(
        &mut self,
        place: Place,
        dir: rustix::io::Result<OwnedFd>,
        exposed: bool,
        top: &Path,
        rel: &Path,
    ) {
        let dir = match dir {
            Err(Errno::NOENT) => return,
            dir => dir.map_err(refusal),
        };
        match dir.and_then(|d| self.check(&d)) {
            Ok((_, _, id, _)) if self.list.iter().any(|t| t.id == id) => {}
            Ok((files, info, id, open)) => self.list.push(Trash {
                place,
                top: top.to_owned(),
                path: top.join(rel),
                exposed: exposed || open,
                files,
                info,
                id,
            }),
            Err(why) => self.refused.push((top.join(rel), why)),
        }
    }

    /// Opens the folders of the trash `dir`. It and its two folders must belong to the user and must be on one mount. The last
    /// value is true when group or other can write into one of them.
    fn check(&self, dir: &OwnedFd) -> Result<Opened, String> {
        let own = |fd: &OwnedFd| {
            let st = rustix::fs::fstat(fd).map_err(refusal)?;
            match st.st_uid == self.uid {
                true => Ok((import::file_id(&st), st.st_mode & 0o022 != 0)),
                false => Err(OTHER_USER.to_owned()),
            }
        };
        let (_, mut exposed) = own(dir)?;
        let files = match import::open_beneath(dir.as_fd(), Path::new("files"), true) {
            Err(Errno::NOENT) => return Err("it has no folder “files”".into()),
            fd => fd.map_err(refusal)?,
        };
        let (id, open) = own(&files)?;
        exposed |= open;
        let info = match import::open_beneath(dir.as_fd(), Path::new("info"), true) {
            Err(Errno::NOENT) => None,
            fd => Some(fd.map_err(refusal)?),
        };
        if let Some(info) = &info {
            exposed |= own(info)?.1;
        }
        Ok((files, info, id, exposed))
    }

    /// Lists the pictures and videos. It reads the folders as a stream, and it reads no content of a file. `None` after a
    /// cancel. A cancel does not stop the sort at the end: [`LIST_MAX`] bounds its time.
    pub fn list(&self, cancel: &AtomicBool) -> Option<Listing> {
        self.list_max(cancel, LIST_MAX)
    }

    fn list_max(&self, cancel: &AtomicBool, mut max: usize) -> Option<Listing> {
        let mut out = Listing::default();
        for (i, t) in self.list.iter().enumerate() {
            let mut part = Part::default();
            if let Err(e) = t.read(i, self.uid, &mut max, cancel, &mut out, &mut part) {
                part.failed = Some(e.to_string());
            }
            out.parts.push(part);
        }
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        out.entries.sort_unstable_by(|a, b| key(a).cmp(&key(b)));
        out.sidecars.sort_unstable_by(|a, b| key(a).cmp(&key(b)));
        Some(out)
    }

    /// Opens the file of `e` for a read. It must still be the file of the list: a regular file of this user with the same
    /// identity, and no link. The caller gives the descriptor to the helper, which treats each file as hostile (B1).
    pub fn open(&self, e: &Entry) -> Result<File, Error> {
        let fail = |kind, why: String| {
            Error::new(kind, format!("{}: {why}", import::shown(e.name.as_bytes())))
        };
        let Some(t) = self.list.get(e.trash) else {
            return Err(fail(Kind::Io, "its trash folder is not there now".into()));
        };
        let (f, st) =
            import::open_file(t.files.as_fd(), Path::new(&e.name), None).map_err(|err| {
                let gone = err.kind() == std::io::ErrorKind::NotFound;
                fail(if gone { Kind::Io } else { Kind::Unsafe }, err.to_string())
            })?;
        if st.st_uid != self.uid {
            return Err(fail(Kind::Unsafe, OTHER_USER.into()));
        }
        if Identity::of(&st) != e.id {
            return Err(fail(Kind::Unsafe, "the file changed in the trash".into()));
        }
        Ok(f)
    }
}

/// True when the owner of a sticky `.Trash` is not root and not the user `uid`: the owner can change each name in it.
fn owner_is_other(owner: u32, uid: u32) -> bool {
    owner != 0 && owner != uid
}

pub(crate) const OTHER_USER: &str = "another user owns it";

/// The order of [`Listing::entries`].
fn key(e: &Entry) -> (Reverse<Option<i64>>, usize, &OsStr) {
    (Reverse(e.deleted), e.trash, &e.name)
}

fn refusal(e: Errno) -> String {
    match e {
        Errno::NOTDIR | Errno::LOOP => "it is a link or no folder".into(),
        Errno::XDEV => "another drive is mounted in it".into(),
        e => e.to_string(),
    }
}

/// The folders `files` and `info` of a trash, the device and inode of `files`, and [`Trash::exposed`].
type Opened = (OwnedFd, Option<OwnedFd>, (u64, u64), bool);

impl Trash {
    /// Adds the content of this trash with the index `trash` to `list`, and takes its memory from `max`.
    fn read(
        &self,
        trash: usize,
        uid: u32,
        max: &mut usize,
        cancel: &AtomicBool,
        list: &mut Listing,
        out: &mut Part,
    ) -> rustix::io::Result<()> {
        for e in rustix::fs::Dir::read_from(&self.files)? {
            if cancel.load(Ordering::Relaxed) {
                return Ok(());
            }
            let e = e?;
            let name = OsStr::from_bytes(e.file_name().to_bytes());
            if matches!(name.as_bytes(), b"." | b"..") {
                continue;
            }
            #[cfg(test)]
            tests::hook("entry");
            let st = match statat(&self.files, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(st) => st,
                // Another program restored or deleted it after the read of the folder.
                Err(Errno::NOENT) => continue,
                Err(_) => {
                    out.refused += 1;
                    continue;
                }
            };
            match FileType::from_raw_mode(st.st_mode) {
                FileType::RegularFile => {}
                FileType::Directory => {
                    let first = self.info(name, uid).0;
                    match max.checked_sub(cost_of(size_of_val(&(trash, &first)), &first)) {
                        Some(rest) => {
                            *max = rest;
                            list.folders.push((trash, first));
                        }
                        None => out.left_out += 1,
                    }
                    continue;
                }
                _ => {
                    out.others += 1;
                    continue;
                }
            }
            let (first, deleted) = self.info(name, uid);
            let kind = match &first {
                Some(p) => p.file_name().and_then(import::kind_by_name),
                None => import::kind_by_name(name),
            };
            let sidecar =
                kind.is_none() && import::is_sidecar(first.as_deref().unwrap_or(Path::new(name)));
            if kind.is_none() {
                out.others += 1;
                if !sidecar {
                    continue;
                }
            }
            let id = Identity::of(&st);
            if st.st_uid != uid || id.dev != self.id.0 {
                out.refused += 1;
                continue;
            }
            let e = Entry {
                trash,
                name: name.to_owned(),
                first,
                deleted,
                id,
                kind: kind.unwrap_or(MediaKind::Photo),
            };
            let Some(rest) = max.checked_sub(cost(&e)) else {
                out.left_out += 1;
                continue;
            };
            *max = rest;
            match sidecar {
                true => list.sidecars.push(e),
                false => list.entries.push(e),
            }
        }
        Ok(())
    }

    /// The entry of the file `name` with the identity `id`, with no check of its kind.
    pub(crate) fn entry(&self, trash: usize, name: &OsStr, id: Identity, uid: u32) -> Entry {
        let (first, deleted) = self.info(name, uid);
        Entry {
            trash,
            name: name.to_owned(),
            first,
            deleted,
            id,
            kind: import::kind_by_name(name).unwrap_or(MediaKind::Photo),
        }
    }

    /// The first path and the time of the delete of the file `name`. A bad info file gives none of them.
    pub(crate) fn info(&self, name: &OsStr, uid: u32) -> (Option<PathBuf>, Option<i64>) {
        let read = || {
            let mut rel = name.to_owned();
            rel.push(".trashinfo");
            let dir = self.info.as_ref()?.as_fd();
            let (f, st) = import::open_file(dir, Path::new(&rel), None).ok()?;
            (st.st_uid == uid).then(|| read_info(f))?
        };
        read().map_or((None, None), |t| parse(&t, self.place == Place::Home))
    }
}

/// The most memory that `e` needs in the list. The `Vec` of the entries has room for two times its entries at most, and it
/// needs the old room and the new one at the same time when it grows: three places for each entry. The allocator has its
/// own data for each of the two texts.
fn cost(e: &Entry) -> usize {
    cost_of(size_of::<Entry>(), &e.first) + e.name.capacity()
}

/// [`cost`] for a value of `size` bytes with the first path `first`, with no other text.
fn cost_of(size: usize, first: &Option<PathBuf>) -> usize {
    const ALLOCATOR: usize = 32;
    3 * size + first.as_ref().map_or(0, PathBuf::capacity) + 2 * ALLOCATOR
}

/// The text of an info file. It reads one byte more than [`INFO_MAX`] at most, and a longer file gives `None`.
fn read_info(file: impl Read) -> Option<Vec<u8>> {
    let mut text = Vec::new();
    file.take(INFO_MAX + 1).read_to_end(&mut text).ok()?;
    (text.len() as u64 <= INFO_MAX).then_some(text)
}

/// The first path and the time of an info file. The first line must be `[Trash Info]`. The first line of each key counts, and
/// each other line has no meaning.
fn parse(text: &[u8], home: bool) -> (Option<PathBuf>, Option<i64>) {
    let mut lines = text.split(|b| *b == b'\n');
    if lines.next() != Some(b"[Trash Info]") {
        return (None, None);
    }
    let value = |key: &[u8]| lines.clone().find_map(|l| l.strip_prefix(key));
    (
        value(b"Path=").and_then(|v| first_path(v, home)),
        value(b"DeletionDate=").and_then(date),
    )
}

/// The path of an info file: escaped as in a URL, absolute in the home trash and relative in the trash of a drive. The checks
/// run after the decode, so an escaped `..` does not pass.
fn first_path(value: &[u8], home: bool) -> Option<PathBuf> {
    let path = decode(value)?;
    let rel = match home {
        true => path.strip_prefix(b"/")?,
        false => &path[..],
    };
    let plain = |c: &[u8]| !matches!(c, b"" | b"." | b"..");
    let ok = path.len() <= import::DB_PATH_MAX
        && !path.contains(&0)
        && rel.split(|b| *b == b'/').all(plain);
    ok.then(|| PathBuf::from(OsString::from_vec(path)))
}

/// `value` with each `%XX` as its byte. `None` for a `%` with no two hexadecimal digits.
fn decode(value: &[u8]) -> Option<Vec<u8>> {
    let hex = |b: Option<&u8>| char::from(*b?).to_digit(16);
    let mut out = Vec::with_capacity(value.len());
    let mut i = 0;
    while let Some(b) = value.get(i) {
        if *b == b'%' {
            out.push((hex(value.get(i + 1))? * 16 + hex(value.get(i + 2))?) as u8);
            i += 3;
        } else {
            out.push(*b);
            i += 1;
        }
    }
    // The room is for the escaped text, which can have three times the length.
    out.shrink_to_fit();
    Some(out)
}

/// The seconds of `YYYY-MM-DDThh:mm:ss`, or of `YYYYMMDDThh:mm:ss` as in the example of the specification.
fn date(value: &[u8]) -> Option<i64> {
    let (y, m, d, time) = match *value {
        [_, _, _, _, b'-', _, _, b'-', _, _, b'T', ref t @ ..] => {
            (&value[..4], &value[5..7], &value[8..10], t)
        }
        [_, _, _, _, _, _, _, _, b'T', ref t @ ..] => (&value[..4], &value[4..6], &value[6..8], t),
        _ => return None,
    };
    let [_, _, b':', _, _, b':', _, _] = *time else {
        return None;
    };
    let mut n = [0; 6];
    for (n, digits) in n
        .iter_mut()
        .zip([y, m, d, &time[..2], &time[3..5], &time[6..]])
    {
        if !digits.iter().all(u8::is_ascii_digit) {
            return None;
        }
        *n = digits.iter().fold(0, |n, d| n * 10 + i64::from(d - b'0'));
    }
    import::seconds(n)
}

#[cfg(test)]
mod tests;
