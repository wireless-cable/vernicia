//! HEIC and AVIF files (MED-020, MED-001) through `HelperProc` and the real helper in its sandbox: the files of
//! `fixtures::heif_files`, and the samples in the folder of `VERNICIA_SAMPLES_HEIF`.
#![cfg(feature = "heic")]

use image::{RgbImage, RgbaImage};
use std::fs::File;
use std::os::fd::AsFd;
use std::path::Path;
use std::time::{Duration, Instant};
use vernicia_platform::helper::{HelperProc, MAX_THREADS};
use vernicia_proto::{ProbeInfo, Role, Size};
use vernicia_testkit::fixtures::{Fixtures, heif, heif_files, samples_heif, samsung_trailer};

/// The long runs give each lane its own seed, with the variables of `formats.rs`.
fn number(var: &str, default: u64) -> u64 {
    std::env::var(var).map_or(default, |n| n.parse().expect("a number"))
}

fn slot() -> HelperProc {
    let sink = Box::new(|| Box::new(|_: &[u8]| {}) as Box<dyn FnMut(&[u8]) + Send>);
    let bin = Path::new(env!("CARGO_BIN_EXE_vernicia-helper"));
    HelperProc::new(bin, &[], Role::Image, sink).unwrap()
}

fn open(fx: &Fixtures, name: &str, bytes: &[u8]) -> File {
    File::open(fx.write(name, bytes).unwrap()).unwrap()
}

fn probe(p: &mut HelperProc, f: &File) -> ProbeInfo {
    p.probe(f.as_fd()).unwrap().unwrap()
}

fn full(p: &mut HelperProc, f: &File) -> RgbaImage {
    let size = probe(p, f).size;
    let (size, px) = p.full(f.as_fd(), size).unwrap().unwrap();
    RgbaImage::from_raw(size.width, size.height, px).unwrap()
}

fn thumb(p: &mut HelperProc, f: &File, edge: u32) -> RgbImage {
    let (jpeg, _) = p.thumb(f.as_fd(), edge).unwrap().unwrap();
    image::load_from_memory(&jpeg).unwrap().into_rgb8()
}

const RED: [u8; 3] = [200, 40, 40];
const GREEN: [u8; 3] = [40, 160, 40];
const BLUE: [u8; 3] = [40, 40, 200];
const YELLOW: [u8; 3] = [200, 200, 40];

/// The middle of each quadrant (top left, top right, bottom left, bottom right) has the colour of `want`, with an error of
/// `most` for each channel.
fn has_quadrants(
    size: (u32, u32),
    at: impl Fn(u32, u32) -> [u8; 3],
    want: [[u8; 3]; 4],
    most: u8,
    what: &str,
) {
    let (w, h) = size;
    let points = [(1, 1), (3, 1), (1, 3), (3, 3)];
    for ((x, y), want) in points.into_iter().zip(want) {
        let got = at(w * x / 4, h * y / 4);
        let far = (0..3).any(|i| got[i].abs_diff(want[i]) > most);
        assert!(!far, "{what}: {got:?} and not {want:?} at {x}, {y}");
    }
}

/// MED-020, MED-001: the probe, the thumbnail and the full view of each kind of file show the primary picture upright, with
/// its colours. A turn is in the container and in the EXIF block of `photo.*`: only one of them counts. The code before
/// this change answered `Unsupported`.
#[test]
fn it_med_020_fixtures() {
    let fx = Fixtures::new().unwrap();
    let (mut p, mut viewer) = (slot(), slot().with_threads(MAX_THREADS));
    let upright = [RED, GREEN, BLUE, YELLOW];
    let turned = [BLUE, RED, YELLOW, GREEN];
    let mirrored = [GREEN, RED, YELLOW, BLUE];
    for (name, size, want) in [
        ("photo.heic", (64, 96), turned),
        ("photo.avif", (64, 96), turned),
        ("ten-bit.heic", (96, 64), upright),
        ("alpha.heic", (96, 64), upright),
        ("alpha.avif", (96, 64), upright),
        ("limited.heic", (96, 64), upright),
        ("flipped.heic", (96, 64), mirrored),
        ("two.heic", (96, 64), upright),
    ] {
        let f = open(&fx, name, &heif(name));
        let info = probe(&mut p, &f);
        assert_eq!((info.size.width, info.size.height), size, "{name}");
        assert_eq!((info.orientation, info.raw), (1, false), "{name}");
        assert_eq!(info.embedded_preview, None, "{name}");
        for p in [&mut p, &mut viewer] {
            let img = full(p, &f);
            has_quadrants(size, |x, y| rgb(&img, x, y), want, 6, name);
            let clear = img.get_pixel(size.0 / 4, size.1 * 3 / 4).0[3];
            let alpha = if name.starts_with("alpha") { 128 } else { 255 };
            assert!(clear.abs_diff(alpha) <= 2, "{name}: alpha {clear}");
        }
        let small = thumb(&mut p, &f, 48);
        let edge = if size.0 > size.1 { (48, 32) } else { (32, 48) };
        assert_eq!(small.dimensions(), edge, "{name}");
        has_quadrants(edge, |x, y| small.get_pixel(x, y).0, want, 12, name);
        // A thumbnail is not larger than its photo.
        assert_eq!(thumb(&mut p, &f, 512).dimensions(), size, "{name}");
    }
}

fn rgb(img: &RgbaImage, x: u32, y: u32) -> [u8; 3] {
    let p = img.get_pixel(x, y).0;
    [p[0], p[1], p[2]]
}

/// MED-020: the EXIF block of the container gives the date, the place and the camera, as in a JPEG.
#[test]
fn it_med_020_exif() {
    let fx = Fixtures::new().unwrap();
    let mut p = slot();
    for name in ["photo.heic", "photo.avif"] {
        let info = probe(&mut p, &open(&fx, name, &heif(name)));
        let t = info.capture_time.expect(name);
        assert_eq!((t.local, t.offset), (1_714_566_600, Some(120)), "{name}");
        let gps = info.gps.expect(name);
        assert!((gps.lat - 48.5).abs() < 1e-6 && (gps.lon - 9.25).abs() < 1e-6);
        assert_eq!(info.make.as_deref(), Some("Example"), "{name}");
    }
    let info = probe(&mut p, &open(&fx, "none", &heif("ten-bit.heic")));
    assert_eq!((info.capture_time, info.gps), (None, None));
}

/// MED-020: the ICC profile counts. The file has the primaries of Display P3, so its red is stronger in sRGB than the
/// stored number. Control: the same numbers with sRGB colours give 200, 40, 40.
#[test]
fn it_med_020_icc_profile() {
    let fx = Fixtures::new().unwrap();
    let img = full(&mut slot(), &open(&fx, "p3", &heif("p3.heic")));
    let red = rgb(&img, 24, 16);
    assert!(red[0] > 210 && red[1] < 30, "{red:?}");
}

/// MED-020: the colour box says limited range and the HEVC data says full range, as some Sony cameras write it. The data
/// counts, so the picture is the same as with the right box. Control: the same change of a file with limited data, where
/// the box counts.
#[test]
fn it_med_020_a_wrong_range_in_the_colour_box() {
    let fx = Fixtures::new().unwrap();
    let mut p = slot();
    for name in ["flipped.heic", "grid.heic"] {
        let mut bytes = heif(name);
        let want = full(&mut p, &open(&fx, "right", &bytes));
        let at = bytes.windows(8).position(|w| w == b"colrnclx").unwrap() + 14;
        assert_eq!(bytes[at], 0x80);
        bytes[at] = 0;
        assert!(full(&mut p, &open(&fx, "wrong", &bytes)) == want, "{name}");
    }
    let mut bytes = heif("limited.heic");
    let want = full(&mut p, &open(&fx, "limited", &bytes));
    let at = bytes.windows(8).position(|w| w == b"colrnclx").unwrap() + 14;
    assert_eq!(bytes[at], 0);
    bytes[at] = 0x80;
    assert!(full(&mut p, &open(&fx, "box", &bytes)) != want);
}

/// MED-020, ARC-011: a grid of tiles decodes in strips in 8 threads, and gives the same bytes as one thread, with each
/// turn. The turned files hold the same tiles, so their pictures are turns of the first one: no strip is at a wrong
/// place. A PQ picture has a tone curve over the full picture, so it has no strips.
#[test]
fn it_med_020_threads_give_the_same_picture() {
    use image::imageops::{flip_vertical, rotate90, rotate180, rotate270};
    let fx = Fixtures::new().unwrap();
    let (mut p, mut viewer) = (slot(), slot().with_threads(MAX_THREADS));
    let first = full(&mut p, &open(&fx, "grid", &heif("grid.heic")));
    for (name, want) in [
        ("grid.heic", Some(first.clone())),
        ("grid-90.heic", Some(rotate90(&first))),
        ("grid-180.heic", Some(rotate180(&first))),
        ("grid-270.heic", Some(rotate270(&first))),
        ("mirror-grid.heic", Some(flip_vertical(&first))),
        ("grid.avif", None),
        ("grid-pq.heic", None),
    ] {
        let f = open(&fx, name, &heif(name));
        let one = full(&mut p, &f);
        assert!(one == full(&mut viewer, &f), "{name}: another picture");
        if let Some(want) = want {
            assert!(one == want, "{name}: not a turn of the first picture");
        }
        // The thumbnail is the same picture, also with a tone curve.
        let small = thumb(&mut p, &f, 100);
        let (w, h) = small.dimensions();
        let far: f64 = (small.enumerate_pixels())
            .map(|(x, y, s)| {
                let b = rgb(
                    &one,
                    (x * 2 + 1) * one.width() / (w * 2),
                    (y * 2 + 1) * one.height() / (h * 2),
                );
                f64::from(s.0[0].abs_diff(b[0])) + f64::from(s.0[1].abs_diff(b[1]))
            })
            .sum();
        let far = far / f64::from(w * h * 2);
        assert!(far < 6.0, "{name}: {far}");
    }
}

/// MED-020: a HEIC file with a video part (an `mpvd` box) and a Samsung trailer decodes, and the burst identifier of the
/// trailer counts, as in a JPEG.
#[test]
fn it_med_020_a_video_part_and_a_trailer() {
    let fx = Fixtures::new().unwrap();
    let mut p = slot();
    let mut bytes = heif("photo.heic");
    bytes.extend(1008u32.to_be_bytes());
    bytes.extend(b"mpvd");
    bytes.extend([7; 1000]);
    let f = open(&fx, "motion", &bytes);
    assert_eq!(probe(&mut p, &f).burst_id, None);
    assert_eq!(
        full(&mut p, &f),
        full(&mut p, &open(&fx, "still", &heif("photo.heic")))
    );
    let burst = b"5b1f3a52-9c1d-4b7e";
    bytes.extend(samsung_trailer(&[(0x09e0, b"Burst_Shot_Info", burst)]));
    let info = probe(&mut p, &open(&fx, "trailer", &bytes));
    assert_eq!(
        info.burst_id.as_deref().map(str::as_bytes),
        Some(&burst[..])
    );
}

/// MED-004: cut files, wrong box sizes and changed bytes in the boxes and the picture data. Each request gives a valid
/// reply, and no helper ends: heifer makes an error or `guard` makes one of its panic. Eight threads give the same result as
/// one. After each file, the same slot decodes a good one. `VERNICIA_FUZZ_INPUTS` sets the count for each fixture.
#[test]
fn it_med_004_damaged_heif_files() {
    let count = number("VERNICIA_FUZZ_INPUTS", 24);
    let mut seed = number("VERNICIA_FUZZ_SEED", 0) ^ 0x5eed_4e1f;
    let mut below = move |n: usize| {
        // splitmix64
        seed = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = seed;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) % n as u64) as usize
    };
    let fx = Fixtures::new().unwrap();
    let (mut p, mut viewer) = (slot(), slot().with_threads(MAX_THREADS));
    let good = open(&fx, "good", &heif("photo.heic"));
    let want = full(&mut p, &good);
    let mut counts = std::collections::BTreeMap::new();
    let mut slowest = Duration::ZERO;
    for (name, bytes) in heif_files() {
        // The boxes before the picture data. A change there reaches the parser, and one after it the decoder.
        let head = bytes.windows(4).position(|w| w == b"mdat").expect("mdat");
        let boxes: Vec<usize> = [
            b"meta", b"iloc", b"iprp", b"ipco", b"ispe", b"iinf", b"iref",
        ]
        .iter()
        .filter_map(|t| bytes.windows(4).position(|w| w == *t))
        .collect();
        for i in 0..count {
            let mut b = bytes.clone();
            match below(4) {
                0 => b.truncate(12 + below(b.len() - 12)),
                1 => {
                    // The size of a box, before its type.
                    let at = boxes[below(boxes.len())];
                    let size = [0, 1, 7, below(1 << 16) as u32, u32::MAX][below(5)];
                    b[at - 4..at].copy_from_slice(&size.to_be_bytes());
                }
                n => {
                    for _ in 0..1 + below(8) {
                        let range = if n == 2 { 12..head } else { head + 4..b.len() };
                        let at = range.start + below(range.len());
                        b[at] = [0, 0xff, below(256) as u8][below(3)];
                    }
                }
            }
            let what = format!("{name} change {i}");
            // A file with one name, so that a failed run keeps the last input.
            let f = open(&fx, "damaged", &b);
            let start = Instant::now();
            let thumb = p
                .thumb(f.as_fd(), 64)
                .unwrap_or_else(|e| panic!("{what}: {e:?}"));
            let info = p
                .probe(f.as_fd())
                .unwrap_or_else(|e| panic!("{what}: {e:?}"));
            let kind = |ok: bool, e: Option<vernicia_proto::ErrKind>| format!("{ok} {e:?}");
            *counts
                .entry(("thumb", kind(thumb.is_ok(), thumb.err().map(|e| e.kind))))
                .or_insert(0) += 1;
            // No buffer above 64 MiB here.
            if let Ok(info) = info
                && u64::from(info.size.width) * u64::from(info.size.height) <= 16 << 20
            {
                let one = p.full(f.as_fd(), info.size);
                let more = viewer.full(f.as_fd(), info.size);
                let (one, more) = (one.expect(&what), more.expect(&what));
                match (&one, &more) {
                    (Ok(a), Ok(b)) => assert!(a == b, "{what}: 8 threads give another picture"),
                    (Err(_), Err(_)) => {}
                    _ => panic!("{what}: {:?} and {:?}", one.is_ok(), more.is_ok()),
                }
                *counts
                    .entry(("full", kind(one.is_ok(), one.err().map(|e| e.kind))))
                    .or_insert(0) += 1;
            }
            slowest = slowest.max(start.elapsed());
            assert!(full(&mut p, &good) == want, "{what}: the good file changed");
        }
    }
    eprintln!("damaged files: {counts:?}, slowest {slowest:?}");
    assert!(counts.keys().any(|k| k.1.starts_with("true")));
    assert!(counts.keys().any(|k| k.1.contains("Corrupt")));
}

/// MED-020, MED-001: each file in the folder of `VERNICIA_SAMPLES_HEIF` against the table that `tools/heif-samples.py`
/// makes with `heif-dec`: the size, and the mean colours of 4 x 4 fields. A picture with other colours than sRGB in its
/// `nclx` box has only its size compared, because `heif-dec` does not convert them. 1 and 8 threads give the same bytes.
/// A file that differs and is not in `KNOWN` fails the test.
#[test]
fn it_med_020_samples() {
    /// The files of the first sample folder that differ from libheif 1.23.7, with the reason.
    const KNOWN: &[(&str, &str)] = &[
        (
            "av1-avif__Mexico_YUV444.avif",
            "no colour box: BT.601, as ffmpeg with this matrix",
        ),
        ("heif_conf__C026.heic", "a sequence with no photo"),
        ("heif_conf__C027.heic", "a sequence with no photo"),
        ("heif_conf__C032.heic", "a sequence with no photo"),
        ("heif_conf__C041.heic", "a sequence with no photo"),
        ("heif_conf__C034.heic", "libheif decodes nothing"),
        (
            "pillow_he__RGBA_12__29x100.heif",
            "steep colours in 29 pixels: another chroma filter",
        ),
        (
            "pillow_he__RGBA_8__29x100.heif",
            "steep colours in 29 pixels: another chroma filter",
        ),
        (
            "pillow_he__alpha.heic",
            "libheif does not scale the alpha of limited range",
        ),
    ];
    let Some(dir) = samples_heif() else { return };
    let table = std::fs::read_to_string(dir.join("heif-dec.tsv")).expect("heif-dec.tsv");
    let (mut p, mut viewer) = (slot(), slot().with_threads(MAX_THREADS));
    // The difference of a file from the table.
    let mut check = |cells: &[&str]| -> Option<String> {
        let f = File::open(dir.join(cells[0])).unwrap();
        let info = match p.probe(f.as_fd()).unwrap() {
            Ok(info) => info,
            Err(e) => return Some(format!("{e:?}")),
        };
        let timed = |p: &mut HelperProc| {
            let start = Instant::now();
            let got = p.full(f.as_fd(), info.size).unwrap();
            (got, start.elapsed().as_millis())
        };
        let ((one, t1), (more, t8)) = (timed(&mut p), timed(&mut viewer));
        let start = Instant::now();
        let small = p.thumb(f.as_fd(), 512).unwrap();
        let small_time = start.elapsed().as_millis();
        let Size { width, height } = info.size;
        eprintln!(
            "{}: {width} x {height}, full {t1} ms, 8 threads {t8} ms, thumbnail {small_time} ms",
            cells[0]
        );
        let ((size, px), more) = match (one, more, small) {
            (Ok(one), Ok(more), Ok(_)) => (one, more),
            (one, more, small) => {
                let kinds = (one.err(), more.err(), small.err());
                return Some(format!("{kinds:?}"));
            }
        };
        assert!(
            (size, &px) == (more.0, &more.1),
            "{}: 8 threads give another picture",
            cells[0]
        );
        if cells[1..3] != [width.to_string(), height.to_string()] {
            return Some(format!("{width} x {height}"));
        }
        let img = RgbaImage::from_raw(width, height, px).unwrap();
        let far = if cells[3] == "same" {
            far(&img, &cells[4..])
        } else {
            0.0
        };
        (far > 4.0).then(|| format!("the colours differ by {far:.1}"))
    };
    let mut wrong = vec![];
    for line in table.lines() {
        let cells: Vec<&str> = line.split('\t').collect();
        if let Some(why) = check(&cells) {
            match KNOWN.iter().find(|k| k.0 == cells[0]) {
                Some(known) => eprintln!("known: {}: {why} ({})", known.0, known.1),
                None => wrong.push(format!("{}: {why}, libheif {:?}", cells[0], &cells[1..3])),
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The largest difference of a field of 4 x 4 in one channel.
fn far(img: &RgbaImage, want: &[&str]) -> f64 {
    let (w, h) = img.dimensions();
    let mut sums = [[0.0; 3]; 16];
    let mut counts = [0.0; 16];
    for (x, y, p) in img.enumerate_pixels() {
        let i = (y * 4 / h * 4 + x * 4 / w) as usize;
        counts[i] += 1.0;
        (0..3).for_each(|c| sums[i][c] += f64::from(p.0[c]));
    }
    let want = want.iter().map(|v| v.parse::<f64>().unwrap());
    (0..48)
        .zip(want)
        .map(|(i, want)| (sums[i / 3][i % 3] / counts[i / 3] - want).abs())
        .fold(0.0, f64::max)
}
