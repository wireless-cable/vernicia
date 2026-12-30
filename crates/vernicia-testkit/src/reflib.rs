//! The reference library of the performance tests (REQ-TST-012): photos from synthetic data with a full thumbnail
//! cache. The import of core adopts the files in place, and the cache of core stores the thumbnails. Thus the rows,
//! the schema and the cache keys are the ones of the application.
//!
//! The folder of the caller gets three folders:
//!
//! - `library`: the library folder.
//! - `cache`: for `XDG_CACHE_HOME`. `cache/vernicia` has the thumbnail cache.
//! - `state`: for `XDG_STATE_HOME`. It has the mark of the integrity check.
//!
//! The same count gives the same file names, bytes, modification times and item ids. The import times and the random
//! library id, which is a part of each cache key, differ. The cache keys also have the library path: a library that
//! moves gets new thumbnails.

use std::collections::HashMap;
use std::error::Error;
use std::fs::File;
use std::io::Write;
use std::os::fd::BorrowedFd;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant, SystemTime};

use image::RgbImage;
use image::imageops::{FilterType, resize};
use sha2::{Digest, Sha256};
use vernicia_core::db::Db;
use vernicia_core::import::{self, Media, MediaKind, Mode, Probe, ProbeError, Request, civil};
use vernicia_core::pool::{Class, Pool, system_cpus};
use vernicia_core::thumbs::{self, GenError, Generator, Source, THUMB_EDGE, Thumb, Thumbs};
use vernicia_core::{grid, settings::Settings};
use vernicia_proto::{CaptureTime, Gps, Motion, ProbeInfo, Ratio, Size};

use crate::fixtures::{Exif, exif_tiff, jpeg_of, scene};

/// The result of each step.
pub type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

/// The count of photos of the reference library.
pub const COUNT: u32 = 500_000;
/// The count of different pictures. Each file has its own bytes, because it has its own metadata.
const PICTURES: u64 = 64;
/// The sides of a large photo in sides of its thumbnail: 6144 x 4608 pixels, 28 megapixels.
const LARGE: u32 = 12;
/// The count of different large pictures: a divisor of [`PICTURES`], and a multiple of 4 (see [`size`]).
const LARGE_PICTURES: u64 = 8;
/// 2005-01-01 as a day number since 1970-01-01, and the count of days up to 2024-12-31.
const FIRST_DAY: i64 = 12_784;
const DAYS: i64 = 7_305;
/// Make, model, lens, f-number in tenths, focal length in tenths of a millimetre.
const CAMERAS: [(&str, &str, &str, u32, u32); 5] = [
    ("Canon", "Canon EOS 350D DIGITAL", "EF-S18-55mm", 56, 350),
    ("NIKON CORPORATION", "NIKON D7000", "35.0 mm f/1.8", 28, 350),
    ("SONY", "ILCE-7M3", "FE 24-105mm F4 G OSS", 40, 500),
    ("Apple", "iPhone 12", "iPhone 12 back camera", 16, 42),
    ("samsung", "SM-S918B", "Galaxy S23 Ultra Rear", 17, 63),
];
/// Latitude and longitude in thousandths of an arc second: the resolution of the EXIF position of the fixtures.
const PLACES: [(i32, i32); 6] = [
    (90_119_000, 437_636_000),   // Taipei
    (81_490_000, 432_981_000),   // Kaohsiung
    (128_432_000, 502_891_000),  // Tokyo
    (189_072_000, 48_258_000),   // Berlin
    (146_567_000, -266_422_000), // New York
    (-121_927_000, 544_352_000), // Sydney
];

/// One file of the library.
#[derive(Debug, Clone, Copy)]
struct Shot {
    /// The number of the photo.
    n: u32,
    /// The edited version of the photo before it (IMP-018).
    edited: bool,
    /// The wall-clock capture time in seconds.
    ts: i64,
    subsec: u16,
    camera: usize,
    /// Thousandths of an arc second.
    place: Option<(i32, i32)>,
}

/// SplitMix64: the same numbers on each machine.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        mix(self.0) % n
    }
}

fn mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// The files of `count` photos in order of capture time. More than half of the days have no photo, some have a few,
/// and one in ten has many. The later years have more. About 5 % of the photos are frames of bursts, 2 % have an
/// edited version, and the photos of 60 % of the days have a position.
fn plan(count: u32) -> Vec<Shot> {
    let mut rng = Rng(0);
    let weights: Vec<u64> = (0..DAYS as u64)
        .map(|day| {
            let photos = match rng.below(100) {
                0..55 => 0,
                55..90 => 1 + rng.below(10),
                _ => 20 + rng.below(100),
            };
            photos * (DAYS as u64 + day)
        })
        .collect();
    let total: u64 = weights.iter().sum();
    let (mut sum, mut n) = (0, 0);
    let mut out = Vec::new();
    for (day, weight) in weights.into_iter().enumerate() {
        sum += weight;
        let end = (u128::from(count) * u128::from(sum) / u128::from(total)) as u32;
        // From 08:00 to 22:00.
        let start = (FIRST_DAY + day as i64) * 86_400 + 8 * 3_600;
        let step = (14 * 3_600 / u64::from(end - n).max(1)).max(1);
        // The first cameras are the older ones.
        let camera =
            (day * CAMERAS.len() / DAYS as usize + rng.below(2) as usize).min(CAMERAS.len() - 1);
        let place = (rng.below(10) < 6).then(|| PLACES[rng.below(PLACES.len() as u64) as usize]);
        let first = n;
        while n < end {
            let ts = start + (u64::from(n - first) * step + rng.below((step / 2).max(1))) as i64;
            // A burst has 3 to 8 frames, 100 ms apart: the import finds it by the capture times (LIB-046).
            let frames = match rng.below(100) {
                0 => (3 + rng.below(6) as u32).min(end - n),
                _ => 1,
            };
            let subsec = rng.below(100) as u16;
            let near = |p: i32, r: u64| p + r as i32 - 180_000;
            let place = place
                .map(|(lat, lon)| (near(lat, rng.below(360_000)), near(lon, rng.below(360_000))));
            for frame in 0..frames {
                out.push(Shot {
                    n,
                    edited: false,
                    ts,
                    subsec: subsec + 100 * frame as u16,
                    camera,
                    place,
                });
                n += 1;
            }
            if frames == 1 && rng.below(50) == 0 {
                let original = out[out.len() - 1];
                out.push(Shot {
                    edited: true,
                    ..original
                });
            }
        }
    }
    out
}

impl Shot {
    /// The path in the library folder: the layout of LIB-002.
    fn rel(&self) -> PathBuf {
        let (y, m, d) = civil(self.ts.div_euclid(86_400));
        let edited = if self.edited { "_modified" } else { "" };
        format!("{y:04}/{m:02}/{d:02}/IMG_{:07}{edited}.jpg", self.n).into()
    }

    /// A number of this file only.
    fn id(&self) -> u64 {
        u64::from(self.n) * 2 + u64::from(self.edited)
    }

    fn picture(&self) -> u64 {
        mix(self.id()) % PICTURES
    }

    fn iso(&self) -> u16 {
        100 << (self.id() % 6)
    }

    fn exposure(&self) -> (u32, u32) {
        (1, 30 << (self.id() % 7))
    }

    fn gps(&self) -> Option<(f64, f64)> {
        let deg = |v: i32| f64::from(v) / 3_600_000.0;
        self.place.map(|(lat, lon)| (deg(lat), deg(lon)))
    }

    fn exif(&self) -> Exif {
        let (make, model, lens, f, focal) = CAMERAS[self.camera];
        let (y, m, d) = civil(self.ts.div_euclid(86_400));
        let s = self.ts.rem_euclid(86_400);
        Exif {
            date: Some(format!(
                "{y:04}:{m:02}:{d:02} {:02}:{:02}:{:02}",
                s / 3_600,
                s / 60 % 60,
                s % 60
            )),
            subsec: Some(format!("{:03}", self.subsec)),
            gps: self.gps(),
            make: Some(make.into()),
            model: Some(model.into()),
            lens: Some(lens.into()),
            f_number: Some((f, 10)),
            focal_length: Some((focal, 10)),
            exposure_time: Some(self.exposure()),
            iso: Some(self.iso()),
            ..Exif::default()
        }
    }

    /// The values that the helper reads from the file.
    fn probe(&self, scale: u32) -> Probe {
        let (make, model, lens, f, focal) = CAMERAS[self.camera];
        let (width, height) = size(self.picture());
        let (width, height) = (width * scale, height * scale);
        let ratio = |(num, den)| Some(Ratio { num, den });
        Probe {
            kind: MediaKind::Photo,
            format: "jpeg".into(),
            info: ProbeInfo {
                size: Size { width, height },
                orientation: 1,
                capture_time: Some(CaptureTime {
                    local: self.ts,
                    offset: None,
                }),
                gps: self.gps().map(|(lat, lon)| Gps { lat, lon }),
                make: Some(make.into()),
                model: Some(model.into()),
                lens: Some(lens.into()),
                exposure_time: ratio(self.exposure()),
                f_number: ratio((f, 10)),
                focal_length: ratio((focal, 10)),
                iso: Some(self.iso().into()),
                embedded_preview: None,
                raw: false,
                subsec_ms: Some(self.subsec),
                burst_id: None,
                seq_no: None,
                single_shot: false,
                body_serial: None,
                video: None,
            },
            phash: Some(self.phash()),
            subsec_ms: Some(self.subsec),
            burst_id: None,
            seq_no: None,
            motion: Motion::None,
        }
    }

    /// Not the hash of the picture: many files share one picture, and a real library has few near hashes.
    fn phash(&self) -> u64 {
        mix(!self.id())
    }
}

/// The pixel size of a picture: one in four is upright. The long side is the edge of a thumbnail, so the thumbnail of
/// the helper has the same size.
fn size(picture: u64) -> (u32, u32) {
    let (long, short) = (THUMB_EDGE, THUMB_EDGE / 4 * 3);
    if picture.is_multiple_of(4) {
        (short, long)
    } else {
        (long, short)
    }
}

/// A picture as the JPEG of the library file, whose sides are `scale` times the ones of the thumbnail, and the JPEG of the
/// thumbnail.
fn picture(k: u64, scale: u32) -> (Vec<u8>, Vec<u8>) {
    let (w, h) = size(k);
    // The noise of the small scene becomes a soft texture. The texture and the qualities set the size on the disk: a
    // file has at most two blocks of 4 KiB.
    let small = scene(w / 24, h / 24, (k % 2) as u32);
    let mut img: RgbImage = resize(&small, w, h, FilterType::CatmullRom);
    let gain: [u32; 3] = std::array::from_fn(|c| 96 + (mix(k) >> (8 * c)) as u32 % 160);
    for p in img.pixels_mut() {
        p.0 = std::array::from_fn(|c| (u32::from(p.0[c]) * gain[c] / 256) as u8);
    }
    // 80 is the quality of the helper.
    let jpeg = |img: &RgbImage, quality| jpeg_of(img, quality, &Exif::default());
    let file = match scale {
        1 => jpeg(&img, 12),
        _ => jpeg(
            &resize(&img, w * scale, h * scale, FilterType::Triangle),
            80,
        ),
    };
    (file, jpeg(&img, 80))
}

/// `jpeg` with the metadata of `shot`, and a comment that no other file has.
fn file_bytes(jpeg: &[u8], shot: &Shot) -> Vec<u8> {
    let mut out = jpeg[..2].to_vec();
    let mut segment = |marker: u8, head: &[u8], data: &[u8]| {
        out.extend([0xff, marker]);
        out.extend(((2 + head.len() + data.len()) as u16).to_be_bytes());
        out.extend(head);
        out.extend(data);
    };
    segment(0xe1, b"Exif\0\0", &exif_tiff(&shot.exif()));
    segment(0xfe, b"", format!("mkreflib {}", shot.id()).as_bytes());
    out.extend(&jpeg[2..]);
    out
}

/// The answers of the helper for the files of the library, by inode.
struct Helper {
    shots: Vec<Shot>,
    by_inode: HashMap<u64, u32>,
    pictures: Vec<(Vec<u8>, Vec<u8>)>,
    /// The sides of a photo in sides of its thumbnail.
    scale: u32,
}

impl Helper {
    fn shot(&self, inode: std::io::Result<u64>) -> std::result::Result<&Shot, String> {
        let inode = inode.map_err(|e| e.to_string())?;
        let i = self.by_inode.get(&inode).ok_or("not a file of the plan")?;
        Ok(&self.shots[*i as usize])
    }

    fn picture(&self, shot: &Shot) -> &(Vec<u8>, Vec<u8>) {
        &self.pictures[shot.picture() as usize % self.pictures.len()]
    }
}

impl Media for Helper {
    fn probe(&self, file: &File) -> std::result::Result<Probe, ProbeError> {
        self.shot(file.metadata().map(|m| m.ino()))
            .map(|s| s.probe(self.scale))
            .map_err(ProbeError::Damaged)
    }
}

/// Gives the thumbnails of the pictures. `None` gives none: then only the cache can answer.
struct Thumbnails(Option<Arc<Helper>>);

impl Generator for Thumbnails {
    fn thumb(&mut self, file: BorrowedFd<'_>, _: u32) -> std::result::Result<Thumb, GenError> {
        let Some(helper) = &self.0 else {
            return Err(GenError::Unavailable("not in the cache".into()));
        };
        let inode = file
            .try_clone_to_owned()
            .and_then(|fd| File::from(fd).metadata())
            .map(|m| m.ino());
        let shot = helper.shot(inode).map_err(GenError::File)?;
        Ok(Thumb {
            jpeg: helper.picture(shot).1.clone(),
            phash: shot.phash().to_be_bytes(),
        })
    }
}

/// Writes the files of `helper.shots` below `library`, each with its capture time as the modification time.
fn write_files(library: &Path, helper: &mut Helper) -> Result<()> {
    let mut last = PathBuf::new();
    for shot in &helper.shots {
        let rel = shot.rel();
        let dir = rel.parent().unwrap_or(&last);
        if dir != last {
            std::fs::create_dir_all(library.join(dir))?;
            last = dir.to_owned();
        }
    }
    let (shots, all) = (&helper.shots, &*helper);
    let threads = system_cpus().get();
    let write = |t: usize| -> Result<Vec<(u64, u32)>> {
        let mut inodes = Vec::new();
        for (i, shot) in shots.iter().enumerate().skip(t).step_by(threads) {
            let path = library.join(shot.rel());
            let mut file = File::create_new(&path)?;
            file.write_all(&file_bytes(&all.picture(shot).0, shot))
                .map_err(|e| format!("{}: {e}", path.display()))?;
            let time =
                Duration::from_secs(shot.ts as u64) + Duration::from_millis(shot.subsec.into());
            file.set_modified(SystemTime::UNIX_EPOCH + time)?;
            inodes.push((file.metadata()?.ino(), i as u32));
        }
        Ok(inodes)
    };
    let write = &write;
    let parts: Vec<_> = std::thread::scope(|s| {
        let jobs: Vec<_> = (0..threads).map(|t| s.spawn(move || write(t))).collect();
        jobs.into_iter()
            .map(|j| j.join().expect("a write thread"))
            .collect()
    });
    for part in parts {
        helper.by_inode.extend(part?);
    }
    Ok(())
}

/// One row of `file`: the path, the sha256, the size and the modification time in nanoseconds.
type FileRow = (Vec<u8>, Vec<u8>, i64, i64);

fn file_rows(db: &Db) -> Result<Vec<FileRow>> {
    let reader = db.reader()?;
    let mut stmt = reader.prepare("SELECT rel_path, sha256, size, mtime FROM file ORDER BY id")?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

/// Requests the thumbnail of each file of `db` from the cache in `root`, as the grid does. `helper` makes the ones
/// that are not in the cache. Gives the count of files. Each request must give a thumbnail.
fn request_thumbs(db: &Db, root: &Path, helper: Option<Arc<Helper>>) -> Result<usize> {
    let cap = u64::from(Settings::default().cache_limit_mib) << 20;
    // One thread: the rows of the cache are in the order of the files.
    let pool = Arc::new(Pool::with_helpers(vec![Thumbnails(helper)])?);
    let cache = Thumbs::open(root, cap, pool)?;
    let namespace = thumbs::namespace(db.library(), &db.library_id()?);
    let folder = Arc::new(db.library_fd()?);
    let files = file_rows(db)?;
    let (tx, rx) = mpsc::channel();
    // The batches limit the memory of the replies that wait.
    for batch in files.chunks(256) {
        for (path, sha, size, mtime_ns) in batch {
            let sha: [u8; 32] = sha[..].try_into()?;
            let source = Source::Below {
                root: Arc::clone(&folder),
                rel: std::ffi::OsString::from_vec(path.clone()).into(),
                size: u64::try_from(*size)?,
                mtime_ns: *mtime_ns,
            };
            let tx = tx.clone();
            let key = thumbs::library_key(&namespace, &sha);
            cache.request(key, source, Class::VisibleThumbnail, move |r| {
                let _ = tx.send(r.map(drop));
            });
        }
        for _ in batch {
            rx.recv()??;
        }
    }
    Ok(files.len())
}

/// The folder `library`, the cache folder of the application and the folder `state` in `folder`.
pub fn folders(folder: &Path) -> (PathBuf, PathBuf, PathBuf) {
    (
        folder.join("library"),
        folder.join("cache/vernicia"),
        folder.join("state"),
    )
}

/// Refuses a folder that is not empty or that is in a git work tree. Gives the absolute path. The parent folder must
/// exist.
fn target(folder: &Path) -> Result<PathBuf> {
    let folder = std::path::absolute(folder)?;
    let show = folder.display();
    let exists = match std::fs::read_dir(&folder).map(|mut entries| entries.next().is_none()) {
        Ok(true) => true,
        Ok(false) => return Err(format!("{show} is not empty").into()),
        // A symlink with no target gives this error too. The create of the folder then fails.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(format!("{show}: {e}").into()),
    };
    let real = match (exists, folder.parent(), folder.file_name()) {
        (false, Some(parent), Some(name)) => parent
            .canonicalize()
            .map_err(|e| format!("{}: {e}", parent.display()))?
            .join(name),
        _ => folder.canonicalize()?,
    };
    if let Some(tree) = real.ancestors().find(|a| a.join(".git").exists()) {
        return Err(format!("{show} is in the git work tree {}", tree.display()).into());
    }
    Ok(real)
}

/// Makes a library of `count` photos and its thumbnail cache in `folder`. After an error, the folder keeps the files
/// that it got. With `large`, each photo has 28 megapixels, for the measurement of the viewer.
pub fn make(folder: &Path, count: u32, large: bool) -> Result<()> {
    let (scale, pictures) = match large {
        true => (LARGE, LARGE_PICTURES),
        false => (1, PICTURES),
    };
    let folder = target(folder)?;
    let (library, cache, state) = folders(&folder);
    for dir in [&library, &cache, &state] {
        std::fs::create_dir_all(dir)?;
    }
    let start = Instant::now();
    let log = |what: &str| eprintln!("{:6.1} s: {what}", start.elapsed().as_secs_f64());

    let mut helper = Helper {
        shots: plan(count),
        by_inode: HashMap::new(),
        pictures: std::thread::scope(|s| {
            let jobs: Vec<_> = (0..pictures)
                .map(|k| s.spawn(move || picture(k, scale)))
                .collect();
            jobs.into_iter()
                .map(|j| j.join().expect("a picture thread"))
                .collect()
        }),
        scale,
    };
    log(&format!("write {} files", helper.shots.len()));
    write_files(&library, &mut helper)?;

    log("import the files");
    let helper = Arc::new(helper);
    let db = Arc::new(Db::open_at(&library, &state)?);
    let report = import::start(
        Arc::clone(&db),
        Arc::new(Pool::new(system_cpus())?),
        Arc::clone(&helper) as Arc<dyn Media>,
        Request::new(&library, import::folder_id(&library), Mode::Adopt),
        None,
    )?
    .wait();
    if report.counts().imported != helper.shots.len()
        || report.stopped.is_some()
        || !report.notes.is_empty()
    {
        return Err(format!(
            "the import is not complete: {:?}, {:?}, {:?}",
            report.counts(),
            report.stopped,
            report.notes.first()
        )
        .into());
    }

    log("fill the thumbnail cache");
    request_thumbs(&db, &cache, Some(helper))?;
    log("the library is complete");
    Ok(())
}

/// What [`check`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Summary {
    pub items: u32,
    /// Each item has one file, and one more for each edited version.
    pub files: usize,
    /// The cells of the grid: a burst has one.
    pub cells: usize,
    pub bursts: u32,
    pub positions: u32,
    /// The files whose bytes were compared with their rows.
    pub hashed: usize,
}

/// Opens the library of [`make`] with core and checks the database, the thumbnail of each file, and the size, the time
/// and the hash of some files.
pub fn check(folder: &Path) -> Result<Summary> {
    let (library, cache, state) = folders(folder);
    let db = Db::open_at(&library, &state)?;
    let reader = db.reader()?;
    let integrity: String = reader.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
    if integrity != "ok" {
        return Err(format!("the integrity check of the library: {integrity}").into());
    }
    let rows = file_rows(&db)?;
    let mut hashed = 0;
    for (path, sha, size, mtime_ns) in rows.iter().step_by(rows.len() / 500 + 1) {
        let path = library.join(PathBuf::from(std::ffi::OsString::from_vec(path.clone())));
        let (bytes, m) = (std::fs::read(&path)?, std::fs::metadata(&path)?);
        let same = bytes.len() as i64 == *size
            && m.mtime() * 1_000_000_000 + m.mtime_nsec() == *mtime_ns
            && Sha256::digest(&bytes)[..] == sha[..];
        if !same {
            return Err(format!("{} is not the file of its row", path.display()).into());
        }
        hashed += 1;
    }
    let count = |sql: &str| reader.query_row(sql, [], |r| r.get::<_, u32>(0));
    Ok(Summary {
        items: count("SELECT count(*) FROM item")?,
        files: request_thumbs(&db, &cache, None)?,
        cells: grid::entries(&reader)?.len(),
        bursts: count("SELECT count(*) FROM burst")?,
        positions: count("SELECT count(*) FROM item WHERE lat IS NOT NULL")?,
        hashed,
    })
}
