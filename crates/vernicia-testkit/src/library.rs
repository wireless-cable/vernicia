//! A fixture library made by the import of core. The files are JPEG files of [`crate::fixtures::scene`]. The probe
//! values come from a table, because the helper does not give the burst values of LIB-046 yet. The thumbnails come
//! later from the real helper.

use std::collections::HashMap;
use std::fs::File;
use std::num::NonZero;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;

use vernicia_core::db::Db;
use vernicia_core::import::{self, Media, MediaKind, Mode, Probe, ProbeError, Report, Request};
use vernicia_core::pool::Pool;
use vernicia_proto::{CaptureTime, Motion, ProbeInfo, Size};

use crate::fixtures::{Exif, jpeg_of, scene};

/// The pixel size of each fixture photo.
pub const SIZE: (u32, u32) = (640, 480);

/// One file of the fixture source.
#[derive(Debug, Clone)]
pub struct Shot {
    /// The file name in the source folder. `X_modified.jpg` is a version of `X.jpg` (IMP-018). The probe calls a `.dng` file a RAW
    /// file.
    pub name: &'static str,
    /// The wall-clock capture time of the camera, in seconds.
    pub capture: i64,
    /// The scene of the picture: 0 or 1 (`scene`). Each shot also gets its own brightness, so no two files have the
    /// same bytes.
    pub seed: u32,
    /// The burst identifier of the camera (LIB-046).
    pub burst: Option<&'static str>,
}

/// The probe values of each source file, by device and inode.
struct Table(HashMap<(u64, u64), Probe>);

/// A media with no answer, for a lock of files that did not change.
pub struct NoMedia;

impl Media for NoMedia {
    fn probe(&self, _: &File) -> Result<Probe, ProbeError> {
        Err(ProbeError::NotDone("no helper in this test".into()))
    }
}

impl Media for Table {
    fn probe(&self, file: &File) -> Result<Probe, ProbeError> {
        let m = file
            .metadata()
            .map_err(|e| ProbeError::Damaged(e.to_string()))?;
        self.0
            .get(&(m.dev(), m.ino()))
            .cloned()
            .ok_or(ProbeError::Unsupported)
    }
}

fn probe(s: &Shot) -> Probe {
    let raw = s.name.ends_with(".dng");
    Probe {
        kind: MediaKind::Photo,
        format: if raw { "raw" } else { "jpeg" }.into(),
        info: ProbeInfo {
            size: Size {
                width: SIZE.0,
                height: SIZE.1,
            },
            orientation: 1,
            capture_time: Some(CaptureTime {
                local: s.capture,
                offset: None,
            }),
            gps: None,
            make: Some("Fixture".into()),
            model: Some("Cam".into()),
            lens: None,
            exposure_time: None,
            f_number: None,
            focal_length: None,
            iso: None,
            embedded_preview: None,
            raw,
            subsec_ms: None,
            burst_id: None,
            seq_no: None,
            single_shot: false,
            body_serial: None,
            video: None,
        },
        // No perceptual hash: two fixture photos of one scene are never near duplicates (LIB-015).
        phash: None,
        subsec_ms: None,
        burst_id: s.burst.map(str::to_owned),
        seq_no: None,
        motion: Motion::None,
    }
}

/// Writes `shots` into `source` and imports them in copy mode into the library folder `library`. `state` is the
/// state folder of the integrity check mark. The database closes before the return.
pub fn make(library: &Path, source: &Path, state: &Path, shots: &[Shot]) -> Report {
    std::fs::create_dir_all(library).expect("library folder");
    std::fs::create_dir_all(source).expect("source folder");
    let mut table = HashMap::new();
    for (i, s) in shots.iter().enumerate() {
        let mut img = scene(SIZE.0, SIZE.1, s.seed);
        let dim = (i * 7 % 120) as u8;
        img.pixels_mut()
            .for_each(|p| p.0 = p.0.map(|c| c.saturating_sub(dim)));
        let path = source.join(s.name);
        std::fs::write(&path, jpeg_of(&img, 85, &Exif::default())).expect("fixture file");
        let m = std::fs::metadata(&path).expect("fixture file");
        table.insert((m.dev(), m.ino()), probe(s));
    }
    let db = Arc::new(Db::open_at(library, state).expect("fixture library"));
    let pool = Arc::new(Pool::new(NonZero::new(2).expect("2")).expect("pool"));
    let run = import::start(
        Arc::clone(&db),
        pool,
        Arc::new(Table(table)),
        Request::new(source, import::folder_id(source), Mode::Copy),
        None,
    )
    .expect("import start");
    let report = run.wait();
    drop(db);
    report
}
