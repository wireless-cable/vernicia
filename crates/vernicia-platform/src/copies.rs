//! Plain copies of locked pictures for another program (VLT-025, B11): a folder in memory below `$XDG_RUNTIME_DIR`. Only this
//! user can open it. The folder has a lock while its owner lives, so the next start finds the folder of a crash.
//!
//! Other programs of the same user can write there. Each name opens below an open folder with no symlink follow, so a delete
//! touches nothing outside.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use rustix::fs::{
    AtFlags, Dir, FlockOperation, Mode, OFlags, flock, fstat, fstatfs, fstatvfs, mkdirat, openat,
    unlinkat,
};
use rustix::io::Errno;

/// The start of the name of each folder.
const PREFIX: &str = "vernicia-copy-";
const FOLDER: OFlags = OFlags::DIRECTORY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
/// The file systems that keep their files only in memory: tmpfs and ramfs.
const IN_MEMORY: [u32; 2] = [0x0102_1994, 0x8584_58f6];
/// The deepest folder that a delete opens. vernicia makes one level.
const DEEP: u32 = 16;

/// Opens the runtime folder of the user. It must belong to this user, and no other user can open it.
fn runtime(dir: &Path) -> io::Result<OwnedFd> {
    if !dir.is_absolute() {
        return Err(io::ErrorKind::NotFound.into());
    }
    let flags = OFlags::DIRECTORY | OFlags::CLOEXEC;
    let fd = rustix::fs::open(dir, flags, Mode::empty())?;
    private(fd.as_fd())?;
    Ok(fd)
}

fn private(dir: BorrowedFd<'_>) -> io::Result<()> {
    let st = fstat(dir)?;
    let own = st.st_uid == rustix::process::geteuid().as_raw();
    match own && st.st_mode & 0o077 == 0 {
        true => Ok(()),
        false => Err(io::ErrorKind::PermissionDenied.into()),
    }
}

/// Deletes all in `dir`. A name that stays gives an error, and the others still go.
fn clear(dir: BorrowedFd<'_>, deep: u32) -> io::Result<()> {
    let mut all = Ok(());
    for e in Dir::read_from(dir)? {
        let e = e?;
        let name = e.file_name();
        if [&b"."[..], b".."].contains(&name.to_bytes()) {
            continue;
        }
        let gone = match unlinkat(dir, name, AtFlags::empty()) {
            Err(Errno::ISDIR | Errno::PERM) if deep > 0 => (|| {
                let sub = openat(dir, name, FOLDER, Mode::empty())?;
                clear(sub.as_fd(), deep - 1)?;
                unlinkat(dir, name, AtFlags::REMOVEDIR)?;
                Ok(())
            })(),
            Ok(()) | Err(Errno::NOENT) => Ok(()),
            Err(e) => Err(e.into()),
        };
        all = all.and(gone);
    }
    all
}

/// Deletes the folders that a program left when it crashed. The one of a program that lives has a lock and stays.
pub fn clean(runtime_dir: &Path) -> io::Result<()> {
    let root = runtime(runtime_dir)?;
    let mut all = Ok(());
    for e in Dir::read_from(&root)? {
        let e = e?;
        let name = e.file_name();
        if !name.to_bytes().starts_with(PREFIX.as_bytes()) {
            continue;
        }
        // Another file with this name is not of vernicia.
        let Ok(dir) = openat(&root, name, FOLDER, Mode::empty()) else {
            continue;
        };
        if private(dir.as_fd()).is_err()
            || flock(&dir, FlockOperation::NonBlockingLockExclusive).is_err()
        {
            continue;
        }
        let gone =
            clear(dir.as_fd(), DEEP).and_then(|()| Ok(unlinkat(&root, name, AtFlags::REMOVEDIR)?));
        all = all.and(gone);
    }
    all
}

/// The folder of one open locked view. A drop deletes it.
#[derive(Debug)]
pub struct Copies {
    root: OwnedFd,
    dir: OwnedFd,
    name: String,
    /// The path that the kernel gives for `dir`.
    path: PathBuf,
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    /// The number of the last copy.
    last: u64,
    /// What all rooms have.
    given: Used,
    /// The part of `given` whose copy is complete. The file system and the memory count it as used.
    full: Used,
    /// No new copy can start.
    closed: bool,
    /// The folder is deleted. After a failed delete, `closed` is true and this is false.
    gone: bool,
}

#[derive(Debug, Default, Clone, Copy)]
struct Used {
    /// In full blocks.
    bytes: u64,
    files: u64,
}

impl Used {
    fn plus(self, o: Self) -> Option<Self> {
        Some(Self {
            bytes: self.bytes.checked_add(o.bytes)?,
            files: self.files.checked_add(o.files)?,
        })
    }

    fn minus(self, o: Self) -> Self {
        Self {
            bytes: self.bytes.saturating_sub(o.bytes),
            files: self.files.saturating_sub(o.files),
        }
    }
}

impl Copies {
    /// Makes a new folder. [`io::ErrorKind::Unsupported`]: the runtime folder is not in memory, so nothing is written.
    pub fn new(runtime_dir: &Path) -> io::Result<Self> {
        let root = runtime(runtime_dir)?;
        if !IN_MEMORY.contains(&(fstatfs(&root)?.f_type as u32)) {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let mut random = [0; 16];
        File::open("/dev/urandom")?.read_exact(&mut random)?;
        let random: String = random.iter().map(|b| format!("{b:02x}")).collect();
        let name = format!("{PREFIX}{random}");
        mkdirat(&root, &name, Mode::RWXU)?;
        let open = || {
            let dir = openat(&root, &name, FOLDER, Mode::empty())?;
            private(dir.as_fd())?;
            // A start of another vernicia can delete the folder before the lock. Then each copy fails.
            flock(&dir, FlockOperation::NonBlockingLockExclusive)?;
            let path = std::fs::read_link(format!("/proc/self/fd/{}", dir.as_raw_fd()))?;
            Ok((dir, path))
        };
        match open() {
            Ok((dir, path)) => Ok(Self {
                root,
                dir,
                name,
                path,
                state: Mutex::default(),
            }),
            Err(e) => {
                let _ = unlinkat(&root, &name, AtFlags::REMOVEDIR);
                Err(e)
            }
        }
    }

    /// Room for copies with the sizes `sizes`, all or none. All rooms together have at most half of the space, of the files of
    /// the file system and of the memory that are free without them, because the other programs of the session need them too.
    /// `memory` gives the free memory. [`io::ErrorKind::StorageFull`]: there is not so much room.
    ///
    /// The check and the reservation have one lock, so two commands cannot get the same room. A copy that is not complete can
    /// use space already, and it does not count as free. Then the limit is too low, never too high.
    pub fn reserve(
        self: &Arc<Self>,
        sizes: &[u64],
        memory: impl FnOnce() -> Option<u64>,
    ) -> io::Result<Vec<Room>> {
        let mut state = self.lock();
        if state.closed {
            return Err(io::ErrorKind::NotFound.into());
        }
        let fs = fstatvfs(&self.dir)?;
        let of = |size: &u64| {
            Some(Used {
                bytes: size.checked_next_multiple_of(fs.f_frsize.max(1))?,
                // The file and the folder of a copy with a name.
                files: 2,
            })
        };
        // A file system with no limit gives the total 0.
        let free = |total, free| if total == 0 { u64::MAX } else { free };
        let space = free(fs.f_blocks, fs.f_bavail.saturating_mul(fs.f_frsize));
        let files = free(fs.f_files, fs.f_favail);
        let given = || {
            let each: Vec<_> = sizes.iter().map(of).collect::<Option<_>>()?;
            let all = each.iter().try_fold(state.given, |a, u| a.plus(*u))?;
            let half = |free: u64, full| free.saturating_add(full) / 2;
            let fits = all.bytes <= half(space.min(memory()?), state.full.bytes)
                && all.files <= half(files, state.full.files);
            fits.then_some((each, all))
        };
        let (each, all) = given().ok_or(io::ErrorKind::StorageFull)?;
        state.given = all;
        let room = |used| Room {
            copies: Arc::clone(self),
            used,
            full: false,
            stays: false,
        };
        Ok(each.into_iter().map(room).collect())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Deletes the folder with all copies. No new copy can start after it. A second call does nothing.
    pub fn delete(&self) -> io::Result<()> {
        let mut state = self.lock();
        // Before the delete, which can fail: a command that runs must make no new copy.
        state.closed = true;
        if state.gone {
            return Ok(());
        }
        clear(self.dir.as_fd(), DEEP)?;
        unlinkat(&self.root, &self.name, AtFlags::REMOVEDIR)?;
        state.gone = true;
        Ok(())
    }
}

impl Drop for Copies {
    fn drop(&mut self) {
        let _ = self.delete();
    }
}

/// The room of one copy. A drop gives it back.
#[derive(Debug)]
pub struct Room {
    copies: Arc<Copies>,
    used: Used,
    full: bool,
    stays: bool,
}

impl Room {
    /// A new file for exactly `len` bytes. Its name is a number with `ending`.
    pub fn numbered(self, ending: &str, len: u64) -> io::Result<Copy> {
        self.make(len, |n| {
            let name = match ending.is_empty() {
                true => n.to_string(),
                false => format!("{n}.{ending}"),
            };
            (None, name.into())
        })
    }

    /// A new file for exactly `len` bytes with the name `name`, in a folder of its own: two pictures can have one name.
    pub fn named(self, name: &OsStr, len: u64) -> io::Result<Copy> {
        if Path::new(name).file_name() != Some(name) || name.as_bytes().contains(&b'/') {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.make(len, |n| (Some(n.to_string()), name.to_owned()))
    }

    fn make(
        self,
        len: u64,
        place: impl FnOnce(u64) -> (Option<String>, OsString),
    ) -> io::Result<Copy> {
        if len > self.used.bytes {
            return Err(io::ErrorKind::StorageFull.into());
        }
        let dir = &self.copies.dir;
        let mode = Mode::RUSR | Mode::WUSR;
        let flags =
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut state = self.copies.lock();
        if state.closed {
            return Err(io::ErrorKind::NotFound.into());
        }
        state.last += 1;
        let (folder, name) = place(state.last);
        let file = match &folder {
            None => openat(dir, &name, flags, mode),
            Some(f) => mkdirat(dir, f, Mode::RWXU)
                .and_then(|()| openat(dir, f, FOLDER, Mode::empty()))
                .and_then(|sub| openat(&sub, &name, flags, mode)),
        };
        // A drop of the place or of the room needs the lock.
        drop(state);
        let place = Place {
            room: self,
            folder,
            name,
            keep: false,
        };
        Ok(Copy {
            file: file?.into(),
            rest: len,
            place,
        })
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        if self.stays {
            return;
        }
        let mut state = self.copies.lock();
        state.given = state.given.minus(self.used);
        if self.full {
            state.full = state.full.minus(self.used);
        }
    }
}

/// The place of a copy. The drop deletes the copy, but not after [`Place::keep`].
#[derive(Debug)]
pub struct Place {
    room: Room,
    /// The folder of a copy with a name.
    folder: Option<String>,
    name: OsString,
    keep: bool,
}

impl Place {
    /// The path for the other program. The copy stays until [`Copies::delete`].
    pub fn keep(mut self) -> PathBuf {
        self.keep = true;
        self.room.stays = true;
        let mut path = self.room.copies.path.clone();
        path.extend(&self.folder);
        path.join(&self.name)
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let state = self.room.copies.lock();
        if self.keep || state.gone {
            return;
        }
        let dir = &self.room.copies.dir;
        let Some(f) = &self.folder else {
            let _ = unlinkat(dir, &self.name, AtFlags::empty());
            return;
        };
        if let Ok(sub) = openat(dir, f, FOLDER, Mode::empty()) {
            let _ = unlinkat(&sub, &self.name, AtFlags::empty());
        }
        let _ = unlinkat(dir, f, AtFlags::REMOVEDIR);
    }
}

/// A copy that gets its bytes. A drop deletes it.
#[derive(Debug)]
pub struct Copy {
    file: File,
    rest: u64,
    place: Place,
}

impl Copy {
    pub fn starts_with(&self, start: &[u8]) -> bool {
        let mut b = vec![0; start.len()];
        self.file.read_exact_at(&mut b, 0).is_ok() && b == start
    }

    /// Closes the file. An error when bytes are missing.
    pub fn end(mut self) -> io::Result<Place> {
        if self.rest != 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let room = &mut self.place.room;
        room.full = true;
        let mut state = room.copies.lock();
        state.full = state.full.plus(room.used).unwrap_or(state.full);
        drop(state);
        Ok(self.place)
    }
}

impl vernicia_proto::PrivateSink for Copy {}

impl Write for Copy {
    /// A write above the length is an error.
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() as u64 > self.rest {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let n = self.file.write(buf)?;
        self.rest -= n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    /// A runtime folder in memory. `/tmp` can be on a disk, but not in the test environment, which has no `/dev/shm`.
    struct Run(PathBuf);

    impl Run {
        fn new(name: &str) -> Self {
            let memory = ["/dev/shm", "/tmp"]
                .into_iter()
                .find(|d| Path::new(d).exists());
            let dir = format!("{}/vernicia-{name}-{}", memory.unwrap(), std::process::id());
            fs::create_dir(&dir).unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
            Self(dir.into())
        }

        fn names(&self) -> Vec<OsString> {
            let all = fs::read_dir(&self.0).unwrap();
            all.map(|e| e.unwrap().file_name()).collect()
        }
    }

    impl Drop for Run {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn mode(p: &Path) -> u32 {
        fs::symlink_metadata(p).unwrap().permissions().mode() & 0o7777
    }

    fn room(c: &Arc<Copies>, len: u64) -> io::Result<Room> {
        Ok(c.reserve(&[len], || Some(u64::MAX))?.remove(0))
    }

    fn numbered(c: &Arc<Copies>, ending: &str, len: u64) -> io::Result<Copy> {
        room(c, len)?.numbered(ending, len)
    }

    fn named(c: &Arc<Copies>, name: &OsStr, len: u64) -> io::Result<Copy> {
        room(c, len)?.named(name, len)
    }

    fn full(mut c: Copy, bytes: &[u8]) -> Place {
        c.write_all(bytes).unwrap();
        c.end().unwrap()
    }

    #[test]
    fn a_copy_is_private_and_goes_with_the_folder() {
        let run = Run::new("copies");
        let c = Arc::new(Copies::new(&run.0).unwrap());
        let one = full(numbered(&c, "jpg", 2).unwrap(), b"ab").keep();
        let names = ["x y\n.jpg", "-r"].map(OsStr::new);
        let two = names.map(|n| full(named(&c, n, 1).unwrap(), b"c").keep());
        let again = full(named(&c, names[0], 1).unwrap(), b"d").keep();
        assert_eq!(fs::read(&one).unwrap(), b"ab");
        assert_eq!(one.file_name().unwrap(), "1.jpg");
        assert_eq!(fs::read(&again).unwrap(), b"d");
        let folder = one.parent().unwrap();
        for (file, name) in two.iter().zip(names) {
            assert_eq!(file.file_name(), Some(name));
            assert_eq!(mode(file.parent().unwrap()), 0o700);
            assert_eq!(
                (mode(file), mode(&one), mode(folder)),
                (0o600, 0o600, 0o700)
            );
        }
        for bad in ["", ".", "..", "a/b", "/a", "a/"] {
            assert!(named(&c, bad.as_ref(), 1).is_err(), "{bad:?}");
        }
        // The delete follows no link, and it finds what another program put there.
        let out = run.0.join("out");
        fs::create_dir(&out).unwrap();
        fs::write(out.join("stays"), "").unwrap();
        symlink(&out, folder.join("link")).unwrap();
        symlink(out.join("stays"), folder.join("file")).unwrap();
        fs::create_dir_all(folder.join("a/b/c")).unwrap();
        let waits = numbered(&c, "", 1).unwrap();
        c.delete().unwrap();
        assert!(!folder.exists() && out.join("stays").exists());
        assert_eq!(run.names(), ["out"]);
        assert!(numbered(&c, "", 1).is_err() && named(&c, "a".as_ref(), 1).is_err());
        drop(waits);
        assert_eq!(run.names(), ["out"]);
    }

    /// All copies together have at most half of what is free without them, also when no byte of the first one is there yet, and
    /// also command after command.
    #[test]
    fn the_copies_leave_half_of_the_room() {
        const BLOCK: u64 = 1 << 20;
        let run = Run::new("half");
        let c = Arc::new(Copies::new(&run.0).unwrap());
        let ask = |sizes: &[u64], free: u64| c.reserve(sizes, || Some(free * BLOCK));
        let kind = |r: io::Result<Vec<Room>>| r.map(drop).map_err(|e| e.kind());
        let no = Err(io::ErrorKind::StorageFull);
        assert_eq!(kind(ask(&[4 * BLOCK, BLOCK + 1], 10)), no);
        let first = ask(&[4 * BLOCK, BLOCK], 10).unwrap();
        assert_eq!(kind(ask(&[1], 10)), no, "at the same time");
        drop(first);
        let bytes = vec![0; BLOCK as usize];
        let copy = |free| {
            let room = ask(&[BLOCK], free)?.remove(0);
            Ok::<_, io::Error>(full(room.numbered("", BLOCK)?, &bytes).keep())
        };
        for n in 0..5 {
            copy(10 - n).unwrap();
        }
        assert_eq!(copy(5).unwrap_err().kind(), io::ErrorKind::StorageFull);
        // A copy that nobody takes gives its room back.
        let room = ask(&[BLOCK], 7).unwrap().remove(0);
        drop(full(room.numbered("", BLOCK).unwrap(), &bytes));
        assert_eq!(kind(ask(&[BLOCK], 7)), Ok(()));
        assert_eq!(kind(c.reserve(&[1], || None)), no, "unknown memory");
        assert_eq!(kind(c.reserve(&[u64::MAX, 1], || Some(u64::MAX))), no);

        // Empty files use no block.
        let fs = fstatvfs(&c.dir).unwrap();
        let many = vec![0; (fs.f_favail / 3 + 1) as usize];
        let r = c.reserve(&many, || Some(u64::MAX)).map(drop);
        assert_eq!(r.is_err(), fs.f_files != 0);
        assert!(c.reserve(&[0; 10], || Some(u64::MAX)).is_ok(), "control");
    }

    /// After a delete that failed, no new copy starts, and the next delete tries again.
    #[test]
    fn a_failed_delete_stops_new_copies() {
        let run = Run::new("failed");
        let c = Arc::new(Copies::new(&run.0).unwrap());
        let waits = room(&c, 1).unwrap();
        let (ours, moved) = (c.path.clone(), run.0.join("moved"));
        fs::rename(&ours, &moved).unwrap();
        fs::create_dir(&ours).unwrap();
        fs::write(ours.join("foreign"), "").unwrap();
        assert!(c.delete().is_err());
        assert!(ours.join("foreign").exists());
        assert!(waits.numbered("", 1).is_err() && room(&c, 1).is_err());
        assert_eq!(fs::read_dir(&moved).unwrap().count(), 0);
        fs::remove_dir_all(&ours).unwrap();
        fs::rename(&moved, &ours).unwrap();
        c.delete().unwrap();
        assert!(run.names().is_empty());
    }

    /// A copy that did not get all its bytes, or that nobody took, does not stay.
    #[test]
    fn a_bad_copy_goes() {
        let run = Run::new("bad");
        let c = Arc::new(Copies::new(&run.0).unwrap());
        let count = || fs::read_dir(&c.path).unwrap().count();
        let mut short = named(&c, "a".as_ref(), 2).unwrap();
        short.write_all(b"a").unwrap();
        assert_eq!(count(), 1, "control");
        assert!(short.end().is_err());
        let mut long = numbered(&c, "jpg", 1).unwrap();
        assert!(long.write_all(b"ab").is_err());
        drop(long);
        drop(full(named(&c, "a".as_ref(), 1).unwrap(), b"a"));
        assert_eq!(count(), 0);
        drop(c);
        assert!(run.names().is_empty());
    }

    /// The next start deletes the folder of a crash, and not the one of a program that lives.
    #[test]
    fn a_start_deletes_the_folder_of_a_crash() {
        let run = Run::new("crash");
        let lives = Arc::new(Copies::new(&run.0).unwrap());
        let file = full(numbered(&lives, "", 1).unwrap(), b"a").keep();
        let old = run.0.join(format!("{PREFIX}0"));
        fs::create_dir_all(old.join("2")).unwrap();
        fs::write(old.join("2/a.jpg"), "a").unwrap();
        fs::set_permissions(&old, fs::Permissions::from_mode(0o700)).unwrap();
        let out = run.0.join("out");
        fs::create_dir(&out).unwrap();
        fs::write(out.join("stays"), "").unwrap();
        symlink(&out, run.0.join(format!("{PREFIX}link"))).unwrap();
        clean(&run.0).unwrap();
        assert!(!old.exists() && file.exists() && out.join("stays").exists());
    }

    #[test]
    fn a_folder_that_is_not_in_memory_or_not_private_is_refused() {
        let run = Run::new("refused");
        fs::set_permissions(&run.0, fs::Permissions::from_mode(0o755)).unwrap();
        let e = Copies::new(&run.0).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        assert!(Copies::new("run".as_ref()).is_err() && Copies::new("".as_ref()).is_err());
        // The folder of the build.
        let disk = std::env::current_exe()
            .unwrap()
            .with_file_name(format!("run-{}", std::process::id()));
        fs::create_dir(&disk).unwrap();
        fs::set_permissions(&disk, fs::Permissions::from_mode(0o700)).unwrap();
        let on_disk = !IN_MEMORY.contains(&(rustix::fs::statfs(&disk).unwrap().f_type as u32));
        let r = Copies::new(&disk);
        assert_eq!(r.is_err(), on_disk, "{r:?}");
        if let Err(e) = r {
            assert_eq!(e.kind(), io::ErrorKind::Unsupported);
        }
        assert_eq!(fs::read_dir(&disk).unwrap().count(), 0);
        fs::remove_dir(&disk).unwrap();
    }
}
