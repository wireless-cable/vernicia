//! The files of the library that another program changed (VIEW-016). [`check`] looks at the current file of one item, and
//! [`scan`] at the one of each item of the grid. The size and the modification time tell that a file can have other bytes.
//! Then its sha256 decides. The row gets the values of the new bytes, and the item gets the mark `changed`. The date of the
//! item and its place in the library stay. Nothing here writes to a file of the library.
//!
//! The file is hostile (B7): it opens below the library folder with no symlink follow, and only a regular file. The hash and
//! the size come from the same descriptor, and the probe runs in a helper (B1). A file that changes during the work keeps
//! its old row, and a later check takes it. A program that sets the old size and the old time back is not found.
//!
//! The log gets no name of a file: its picture can be locked in the meantime (VLT-023).

use std::os::fd::BorrowedFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rustix::fs::{FileType, Stat};

use crate::db::{self, Db, Error};
use crate::grid::{self, FileRef};
use crate::import::{
    Found, Media, ctime_ns, file_id, open_file, probe, refresh, sha256_max, split, stat_beneath,
};
use crate::pinned::mtime_ns;
use crate::work::Count;

/// The scan reads the rows of this many items at a time. After them, it waits for [`PAUSE`].
const CHUNK: usize = 256;
const PAUSE: Duration = Duration::from_millis(10);
/// A shorter work on a file gets no wait.
const MIN_WORK: Duration = Duration::from_millis(1);
/// A probe that took longer runs only one time.
const PROBE_TIME: Duration = Duration::from_secs(10);

/// The row of an item has new values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct New {
    pub item: i64,
    /// The current file with its new values.
    pub file: FileRef,
    /// The old sha256, when no file of the library has it now: its thumbnail and its stored preview can go.
    pub gone: Option<[u8; 32]>,
}

/// The size and the times of a file: another value tells that a program changed it.
fn key(st: &Stat) -> (i64, i64, i64) {
    (st.st_size, mtime_ns(st), ctime_ns(st))
}

/// Looks at `file`, the current file of `item`, below the library folder `root`. `None`: its row did not change. This is also
/// the answer for a file that is missing, empty, no regular file or not readable, for a file that another program writes now,
/// and when no helper gives an answer: a later check tries again. True in `stop` ends it. It can read the full file: call it on
/// a worker thread.
pub fn check(
    db: &Db,
    root: BorrowedFd<'_>,
    media: &dyn Media,
    item: i64,
    file: &FileRef,
    stop: &AtomicBool,
) -> Result<Option<New>, Error> {
    take(db, root, media, item, file, None, stop)
}

/// How a lock takes a file.
pub(crate) struct ForLock<'a> {
    /// Also the same size and time do not end the check before the hash.
    pub read: bool,
    /// Gets the old and the new values of each file about which no helper gave an answer. The row has the new hash then, and
    /// what the last probe found. When the lock does not go on, [`crate::import::unread`] sets the old values back.
    pub unread: &'a mut Vec<(FileRef, FileRef)>,
}

/// [`check`] of the file of any version of `item`. A lock does not wait for the answer of a helper.
pub(crate) fn take(
    db: &Db,
    root: BorrowedFd<'_>,
    media: &dyn Media,
    item: i64,
    file: &FileRef,
    lock: Option<ForLock<'_>>,
    stop: &AtomicBool,
) -> Result<Option<New>, Error> {
    let Ok(st) = stat_beneath(root, &file.rel_path) else {
        return Ok(None);
    };
    let read = lock.as_ref().is_some_and(|l| l.read);
    let same = !read && st.st_size as u64 == file.size && mtime_ns(&st) == file.mtime_ns;
    // Some programs make a file empty before they write it.
    let empty = st.st_size == 0 && file.size > 0;
    if same || empty || FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
        return Ok(None);
    }
    let Ok((f, before)) = open_file(root, &file.rel_path, Some(file_id(&st))) else {
        return Ok(None);
    };
    let Ok((sha, size)) = sha256_max(&f, before.st_size as u64, stop) else {
        return Ok(None);
    };
    let bytes = match sha == file.sha256 {
        true => Found::Same,
        false => match probe(media, &f, split(&file.rel_path).1, PROBE_TIME) {
            Ok(p) => Found::New(p),
            Err(Some(_)) if lock.is_some() => Found::Unread,
            Err(_) => return Ok(None),
        },
    };
    let quiet = rustix::fs::fstat(&f).is_ok_and(|st| key(&st) == key(&before));
    if !quiet || size != before.st_size as u64 || stop.load(Ordering::Relaxed) {
        return Ok(None);
    }
    let now = FileRef {
        rel_path: file.rel_path.clone(),
        sha256: sha,
        size,
        mtime_ns: mtime_ns(&before),
    };
    let unread = matches!(bytes, Found::Unread);
    let r =
        refresh(db, item, file, &now, bytes).map_err(|e| Error::new(db::Kind::Sqlite, e.text))?;
    if let (true, Some(_), Some(l)) = (unread, r, lock) {
        l.unread.push((file.clone(), now.clone()));
    }
    Ok(r.map(|gone| New {
        item,
        file: now,
        gone: gone.then_some(file.sha256),
    }))
}

/// Waits as long as the work on a file took: a scan that reads files takes about half the time of the disk. The look at the
/// state of a file is too short for a wait.
fn rest(work: Duration, stop: &AtomicBool) {
    let start = Instant::now();
    while work > MIN_WORK && start.elapsed() < work && !stop.load(Ordering::Relaxed) {
        std::thread::sleep(PAUSE.min(work.saturating_sub(start.elapsed())));
    }
}

/// Ends the work of a count at its drop.
struct End<'a>(&'a Count);

impl Drop for End<'_> {
    fn drop(&mut self) {
        self.0.set(None);
    }
}

/// [`check`] of each item of the grid, the newest first. `found` gets the items with new values after each part. Without a
/// change, it reads no file, only the state of each one. True in `stop` ends it in a short time. `count` ends with it, also after a panic.
pub fn scan(
    db: &Db,
    root: BorrowedFd<'_>,
    media: &dyn Media,
    stop: &AtomicBool,
    count: &Count,
    mut found: impl FnMut(Vec<New>),
) -> Result<(), Error> {
    let _end = End(count);
    let reader = db.reader()?;
    let ids: Vec<i64> = grid::entries(&reader)?.iter().map(|e| e.id).collect();
    let all = Some(ids.len() as u64);
    for (i, ids) in ids.chunks(CHUNK).enumerate() {
        count.set(Some(((i * CHUNK) as u64, all)));
        let rows = grid::rows(&reader, ids)?;
        let mut new = Vec::new();
        for r in &rows {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            if let Some(file) = &r.file {
                let start = Instant::now();
                new.extend(check(db, root, media, r.id, file, stop)?);
                rest(start.elapsed(), stop);
            }
        }
        if !new.is_empty() {
            found(new);
        }
        if stop.load(Ordering::Relaxed) {
            break;
        }
        std::thread::sleep(PAUSE);
    }
    Ok(())
}
