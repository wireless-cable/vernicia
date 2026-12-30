//! RAW files through `HelperProc` and the real helper in its sandbox: synthetic fixtures, and the RAW samples of the
//! owner when `VERNICIA_SAMPLES_RAW` is set. The output names no sample file, only its number.

use image::{DynamicImage, RgbImage, RgbaImage};
use std::fs::File;
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use vernicia_platform::helper::{HelperProc, viewer_threads};
use vernicia_proto::{ErrKind, ProbeInfo, Role, Size};
use vernicia_testkit::fixtures::{Exif, Fixtures, jpeg_of, quadrants, samples_raw};
use vernicia_testkit::raw::{Data, Dng, JXL_SIZE, Tag, gain_map, gain_table, long, mef};

const SIZE: (u32, u32) = (64, 48);

fn slot(args: &[&str]) -> HelperProc {
    let sink = Box::new(|| Box::new(|_: &[u8]| {}) as Box<dyn FnMut(&[u8]) + Send>);
    let bin = Path::new(env!("CARGO_BIN_EXE_vernicia-helper"));
    HelperProc::new(bin, args, Role::Image, sink).unwrap()
}

/// The picture of the raw data: the top left quadrant is red.
fn picture(size: (u32, u32)) -> RgbImage {
    let mut img = quadrants(size.0, size.1);
    // Not the full range: the gains must not make a colour white.
    img.iter_mut().for_each(|c| *c = *c / 2 + 30);
    img
}

/// A preview of another size than the raw data. The top left quadrant is green, so a test sees which one it got.
fn preview() -> Vec<u8> {
    let img = image::imageops::flip_horizontal(&quadrants(160, 120));
    jpeg_of(&img, 90, &Exif::default())
}

fn dng(data: Data, preview: Option<&[u8]>, orientation: u16) -> (Vec<u8>, std::ops::Range<usize>) {
    let size = if data == Data::Jxl { JXL_SIZE } else { SIZE };
    let mut tags = vec![];
    if data != Data::Cfa {
        tags.push(Tag(0xc741, 7, gain_map(size.0, size.1, (2, 2), &[1.5; 4])));
        tags.push(Tag(0xcd2d, 7, gain_table((2, 2), 3, &[1.2; 12])));
    }
    Dng {
        img: &picture(size),
        data,
        preview,
        orientation,
        date: Some("2024:05:01 12:30:00"),
        tags,
    }
    .build()
}

fn open(fx: &Fixtures, name: &str, bytes: &[u8]) -> File {
    File::open(fx.write(name, bytes).unwrap()).unwrap()
}

fn upright(size: Size, orientation: u8) -> Size {
    match orientation {
        5..=8 => Size {
            width: size.height,
            height: size.width,
        },
        _ => size,
    }
}

fn probe(p: &mut HelperProc, f: &File) -> ProbeInfo {
    p.probe(f.as_fd()).unwrap().unwrap()
}

fn rgb((size, px): (Size, Vec<u8>)) -> RgbImage {
    let img = RgbaImage::from_raw(size.width, size.height, px).unwrap();
    DynamicImage::ImageRgba8(img).into_rgb8()
}

/// The number of the strongest colour (red, green, blue) at the middle of the top left quadrant.
fn top_left(img: &RgbImage) -> usize {
    let p = img.get_pixel(img.width() / 4, img.height() / 4).0;
    let i = (0..3).max_by_key(|&i| p[i]).unwrap();
    assert!((0..3).all(|k| k == i || p[k] + 40 < p[i]), "{p:?}");
    i
}

const RED: usize = 0;
const GREEN: usize = 1;

/// MED-010, MED-011, MED-012, VIEW-012: each kind of raw data in the real sandbox. The probe gives the size of the raw
/// data, the size of the preview, the orientation and the capture time. The thumbnail comes from the preview and the
/// full picture from the raw data. The code before this change answered `Unsupported`.
#[test]
fn it_med_010_raw_fixtures() {
    let fx = Fixtures::new().unwrap();
    let mut p = slot(&[]);
    let jpeg = preview();
    for (name, bytes, (w, h), orientation) in [
        ("pattern", dng(Data::Cfa, Some(&jpeg), 1).0, SIZE, 1),
        ("lossless", dng(Data::Linear, Some(&jpeg), 1).0, SIZE, 1),
        ("restarts", dng(Data::Restarts, Some(&jpeg), 1).0, SIZE, 1),
        ("turned", dng(Data::Linear, Some(&jpeg), 2).0, SIZE, 2),
        ("jpeg-xl", dng(Data::Jxl, Some(&jpeg), 1).0, JXL_SIZE, 1),
        ("mamiya", mef(&picture(SIZE), &jpeg), SIZE, 1),
    ] {
        let f = open(&fx, name, &bytes);
        let info = probe(&mut p, &f);
        assert_eq!((info.size.width, info.size.height), (w, h), "{name}");
        assert_eq!(u16::from(info.orientation), orientation, "{name}");
        let small = info.embedded_preview.unwrap();
        assert_eq!((small.width, small.height), (160, 120), "{name}");
        assert!(info.raw, "{name}");
        assert_eq!(info.capture_time.is_some(), name != "mamiya", "{name}");
        // A picture that is turned over has the other colour on the left.
        let (raw_colour, preview_colour) = match orientation {
            2 => (GREEN, RED),
            _ => (RED, GREEN),
        };
        let (jpeg, _) = p.thumb(f.as_fd(), 100).unwrap().unwrap();
        let thumb = image::load_from_memory(&jpeg).unwrap().into_rgb8();
        assert_eq!(thumb.dimensions(), (100, 75), "{name}");
        assert_eq!(top_left(&thumb), preview_colour, "{name}");
        let full = rgb(p.full(f.as_fd(), info.size).unwrap().unwrap());
        assert_eq!(top_left(&full), raw_colour, "{name}");
        let got = rgb(p.preview(f.as_fd(), small).unwrap().unwrap());
        assert_eq!(top_left(&got), preview_colour, "{name}");
    }
    // An orientation that swaps the sides.
    let f = open(&fx, "6", &dng(Data::Linear, Some(&jpeg), 6).0);
    let info = probe(&mut p, &f);
    let want = upright(info.size, info.orientation);
    assert_eq!((want.width, want.height), (SIZE.1, SIZE.0));
    assert_eq!(p.full(f.as_fd(), want).unwrap().unwrap().0, want);
    // A buffer of another size is refused before the decode.
    let e = p.full(
        f.as_fd(),
        Size {
            width: 1,
            height: 1,
        },
    );
    assert_eq!(e.unwrap().unwrap_err().kind, ErrKind::TooLarge);
}

/// MED-014: the full picture has the brightness of the preview, so the photo keeps its brightness when the full view
/// loads. Without the tone curve it is darker by more than 10 percent. A preview that is damaged after its header changes
/// nothing and gives no error.
#[test]
fn it_med_014_the_full_view_has_the_brightness_of_the_preview() {
    let fx = Fixtures::new().unwrap();
    let mut p = slot(&[]);
    let scene = |w: u32, h: u32, power: f64| {
        RgbImage::from_fn(w, h, |x, y| {
            let v = 0.1 + 0.8 * f64::from(x + y) / f64::from(w + h);
            image::Rgb([(v.powf(power) * 255.0).round() as u8; 3])
        })
    };
    let img = scene(200, 150, 1.0);
    let bright = scene(320, 240, 0.6);
    let jpeg = jpeg_of(&bright, 90, &Exif::default());
    let mut broken = jpeg.clone();
    let at = broken.windows(2).position(|w| w == [0xff, 0xda]).unwrap();
    broken.truncate(at);
    for data in [Data::Cfa, Data::Linear, Data::Restarts] {
        let mut full = |preview: Option<&[u8]>| {
            let file = Dng {
                img: &img,
                data,
                preview,
                orientation: 1,
                date: None,
                tags: vec![],
            };
            let f = open(&fx, "a", &file.build().0);
            let size = probe(&mut p, &f).size;
            rgb(p.full(f.as_fd(), size).unwrap().unwrap())
        };
        let plain = full(None);
        assert!(luminance(&plain) / luminance(&bright) < 0.9, "{data:?}");
        let ratio = luminance(&full(Some(&jpeg))) / luminance(&bright);
        assert!((ratio - 1.0).abs() < 0.03, "{data:?}: {ratio}");
        assert_eq!(full(Some(&broken)), plain, "{data:?}");
    }
}

/// A progressive CMYK JPEG of 20,000 x 20,000 pixels in some bytes. Its decoder needs more memory than the helper has.
fn huge_cmyk() -> Vec<u8> {
    let mut b = vec![0xff, 0xd8, 0xff, 0xc4, 0, 20, 0, 1];
    b.extend([0; 16]);
    b.extend([0xff, 0xc2, 0, 20, 8]);
    b.extend([20_000u16.to_be_bytes(); 2].concat());
    b.extend([4, 1, 0x11, 0, 2, 0x11, 0, 3, 0x11, 0, 4, 0x11, 0]);
    // The first scan: only the mean of each block.
    b.extend([0xff, 0xda, 0, 14, 4, 1, 0, 2, 0, 3, 0, 4, 0, 0, 0, 0]);
    b.extend([0; 64]);
    b.extend([0xff, 0xd9]);
    b
}

/// A preview above the limit gives no curve, and the full view opens as with no preview. Its decode ends the helper.
#[test]
fn a_huge_preview_does_not_stop_the_full_view() {
    let fx = Fixtures::new().unwrap();
    let mut p = slot(&[]);
    let mut full = |preview: Option<&[u8]>| {
        let f = open(&fx, "a", &dng(Data::Linear, preview, 1).0);
        let info = probe(&mut p, &f);
        (
            info.embedded_preview,
            rgb(p.full(f.as_fd(), info.size).unwrap().unwrap()),
        )
    };
    let (none, plain) = full(None);
    let (size, img) = full(Some(&huge_cmyk()));
    assert_eq!(none, None);
    assert_eq!(size.map(|s| (s.width, s.height)), Some((20_000, 20_000)));
    assert!(img == plain);
}

/// The thumbnail of a file with a damaged preview and damaged raw data gives the error of the raw data: the helper does
/// not decode the same preview again.
#[test]
fn a_damaged_preview_is_read_one_time() {
    let fx = Fixtures::new().unwrap();
    let mut p = slot(&[]);
    let mut broken = preview();
    let at = broken.windows(2).position(|w| w == [0xff, 0xda]).unwrap();
    broken.truncate(at);
    let (mut bytes, strip) = dng(Data::Linear, Some(&broken), 1);
    bytes[strip].fill(0);
    let f = open(&fx, "a", &bytes);
    let size = probe(&mut p, &f).size;
    let raw = p.full(f.as_fd(), size).unwrap().unwrap_err();
    let thumb = p.thumb(f.as_fd(), 32).unwrap().unwrap_err();
    assert_eq!(thumb.text, raw.text);
}

/// VIEW-012: a file with no preview, with a preview smaller than the thumbnail or with a damaged preview gets its
/// thumbnail from the raw data. When the raw data is damaged too, a small preview is better than none.
#[test]
fn a_raw_file_with_no_good_preview_has_a_thumbnail() {
    let fx = Fixtures::new().unwrap();
    let mut p = slot(&[]);
    let jpeg = preview();
    // The decoder takes a JPEG that ends early, so the damage is in the tables before the pixels.
    let mut broken = jpeg.clone();
    let at = broken.windows(2).position(|w| w == [0xff, 0xda]).unwrap();
    broken.truncate(at);
    let (mut bad_raw, strip) = dng(Data::Linear, Some(&jpeg), 1);
    bad_raw[strip].fill(0);
    for (name, bytes, edge, colour) in [
        ("none", dng(Data::Linear, None, 1).0, 32, RED),
        ("small", dng(Data::Linear, Some(&jpeg), 1).0, 200, RED),
        ("broken", dng(Data::Linear, Some(&broken), 1).0, 32, RED),
        ("bad raw", bad_raw, 200, GREEN),
    ] {
        let f = open(&fx, name, &bytes);
        let (jpeg, _) = p.thumb(f.as_fd(), edge).unwrap().unwrap();
        let thumb = image::load_from_memory(&jpeg).unwrap().into_rgb8();
        assert_eq!(top_left(&thumb), colour, "{name}");
    }
}

/// MED-013: raw data that does not decode ends the request with an error, and the next request gives the preview, from a
/// new helper. A file with no preview, and a file that is not RAW, refuse the request for a preview.
#[test]
fn it_med_013_the_preview_after_damaged_raw_data() {
    let fx = Fixtures::new().unwrap();
    let mut p = slot(&[]);
    let jpeg = preview();
    for data in [Data::Cfa, Data::Linear, Data::Restarts, Data::Jxl] {
        let (mut bytes, strip) = dng(data, Some(&jpeg), 1);
        bytes[strip].fill(0);
        let f = open(&fx, "damaged", &bytes);
        let info = probe(&mut p, &f);
        assert!(
            !matches!(p.full(f.as_fd(), info.size), Ok(Ok(_))),
            "{data:?}"
        );
        let small = info.embedded_preview.unwrap();
        let got = rgb(p.preview(f.as_fd(), small).unwrap().unwrap());
        assert_eq!(top_left(&got), GREEN, "{data:?}");
    }
    let size = Size {
        width: SIZE.0,
        height: SIZE.1,
    };
    let png = vernicia_testkit::fixtures::png_bytes(SIZE.0, SIZE.1);
    for (name, bytes) in [("no preview", dng(Data::Linear, None, 1).0), ("png", png)] {
        let f = open(&fx, name, &bytes);
        let e = p.preview(f.as_fd(), size).unwrap().unwrap_err();
        assert_eq!(e.kind, ErrKind::Unsupported, "{name}");
    }
}

/// MED-013: raw data that crashes the helper. The slot counts a crash, and the preview comes from a new helper.
#[test]
#[cfg(feature = "it")]
fn it_med_013_the_preview_after_a_crash() {
    let fx = Fixtures::new().unwrap();
    let mut p = slot(&["--it-raw", "abort"]);
    let f = open(&fx, "a", &dng(Data::Linear, Some(&preview()), 1).0);
    let info = probe(&mut p, &f);
    for _ in 0..2 {
        let got = p.full(f.as_fd(), info.size);
        assert!(
            matches!(got, Err(vernicia_platform::helper::ProcError::Channel(_))),
            "{got:?}"
        );
        let small = info.embedded_preview.unwrap();
        p.preview(f.as_fd(), small).unwrap().unwrap();
    }
}

/// The helper makes its thread pool before the first request, so rawler and jxl-oxide start no thread in the sandbox.
/// Control: with no pool, the seccomp filter ends the helper with SIGSYS (31) on the same files.
#[test]
#[cfg(feature = "it")]
fn a_raw_decode_starts_no_thread() {
    use std::os::unix::process::ExitStatusExt;
    use vernicia_platform::channel::Helper;
    use vernicia_platform::helper::DEADLINE;
    use vernicia_platform::outbuf::OutBuf;
    use vernicia_proto::{FdSlot, Op, Reply, Request, decode, encode, jpeg_buf_len};
    let fx = Fixtures::new().unwrap();
    let bin = Path::new(env!("CARGO_BIN_EXE_vernicia-helper"));
    for data in [Data::Cfa, Data::Jxl] {
        // With no preview, the thumbnail comes from the raw data.
        let f = open(&fx, "a", &dng(data, None, 1).0);
        let run = |args: &[&str]| {
            let mut h = Helper::spawn(bin, args, &[]).unwrap();
            h.reply(DEADLINE, &|| false).unwrap();
            let out = OutBuf::new(jpeg_buf_len(32)).unwrap();
            let op = Op::Thumb {
                file: FdSlot(0),
                edge: 32,
                out: FdSlot(1),
            };
            let req = encode(&Request { seq: 1, op }).unwrap();
            h.send(&req, &[f.as_fd(), out.as_fd()]).unwrap();
            let ok = (h.reply(DEADLINE, &|| false))
                .is_ok_and(|r| decode::<Reply>(&r).unwrap().result.is_ok());
            h.kill();
            (ok, h.try_wait().unwrap().and_then(|s| s.signal()))
        };
        const SIGSYS: i32 = 31;
        const SIGKILL: i32 = 9;
        assert_eq!(run(&[]), (true, Some(SIGKILL)), "{data:?}");
        assert_eq!(run(&["--it-no-pool"]), (false, Some(SIGSYS)), "{data:?}");
    }
}

/// A RAW file whose structure is not valid: a DNG is damaged, and a file that no decoder knows is not supported. A size
/// above the caps never reaches the decoder.
#[test]
fn a_raw_file_with_no_picture_is_refused() {
    let fx = Fixtures::new().unwrap();
    let mut p = slot(&[]);
    let huge = Dng {
        img: &picture(SIZE),
        data: Data::Linear,
        preview: None,
        orientation: 1,
        date: None,
        tags: vec![long(0x100, &[60_000]), long(0x101, &[60_000])],
    };
    let f = open(&fx, "huge", &huge.build().0);
    let e = p.probe(f.as_fd()).unwrap().unwrap_err();
    assert_eq!(e.kind, ErrKind::Corrupt);
    let mut other = mef(&picture(SIZE), b"no JPEG");
    let at = other.windows(9).position(|w| w == b"MAMIYA ZD").unwrap();
    other[at] = b'X';
    let f = open(&fx, "other", &other);
    let e = p.probe(f.as_fd()).unwrap().unwrap_err();
    assert_eq!(e.kind, ErrKind::Unsupported);
}

struct Sample {
    path: PathBuf,
    /// The TIFF compression of IFD0: 7 or 52546.
    compression: u16,
}

/// The DNG files in the folders of `VERNICIA_SAMPLES_RAW`, sorted by name.
fn samples(compression: u16) -> Vec<Sample> {
    fn walk(dir: &Path, out: &mut Vec<Sample>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let path = e.unwrap().path();
            if path.is_dir() {
                walk(&path, out);
            } else if path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("dng"))
            {
                let b = std::fs::read(&path).unwrap();
                let at = u32::from_le_bytes(b[4..8].try_into().unwrap()) as usize;
                let entries = b[at + 2..].as_chunks::<12>().0;
                let e = entries.iter().find(|e| e[..2] == 259u16.to_le_bytes());
                let e = e.expect("a DNG with the raw data in IFD0");
                let compression = u16::from_le_bytes([e[8], e[9]]);
                out.push(Sample { path, compression });
            }
        }
    }
    let Some(dirs) = samples_raw() else {
        return vec![];
    };
    let mut out = vec![];
    std::env::split_paths(&dirs).for_each(|d| walk(&d, &mut out));
    out.retain(|s| s.compression == compression);
    out.sort_by(|a, b| a.path.file_name().cmp(&b.path.file_name()));
    if out.is_empty() {
        eprintln!("SKIP: no sample with compression {compression}.");
    }
    out
}

/// The mean of the encoded luminance (0 to 1) at 512 pixels on the long side.
fn luminance(img: &RgbImage) -> f64 {
    let s = 512.0 / f64::from(img.width().max(img.height()));
    let side = |v: u32| (f64::from(v) * s).round() as u32;
    let filter = image::imageops::FilterType::Triangle;
    let small = image::imageops::resize(img, side(img.width()), side(img.height()), filter);
    let sum: f64 = (small.pixels())
        .map(|p| {
            0.2126 * f64::from(p.0[0]) + 0.7152 * f64::from(p.0[1]) + 0.0722 * f64::from(p.0[2])
        })
        .sum();
    sum / 255.0 / f64::from(small.width() * small.height())
}

/// The full picture of a sample from the real helper, with the time of the request.
fn full(p: &mut HelperProc, s: &Sample) -> (RgbImage, Duration) {
    let f = File::open(&s.path).unwrap();
    let info = probe(p, &f);
    assert!(info.capture_time.is_some() && info.make.is_some());
    let start = Instant::now();
    let got = p.full(f.as_fd(), upright(info.size, info.orientation));
    let took = start.elapsed();
    (rgb(got.unwrap().unwrap()), took)
}

/// MED-011: the samples with JPEG XL raw data decode at the full size of the sensor.
///
/// MED-014: the mean encoded luminance against the camera JPEG next to the sample. The limit is a difference of 10 percent.
/// The tone curve of the embedded preview keeps each sample inside it.
#[test]
fn it_med_014_samples_against_the_camera_jpeg() {
    let mut p = slot(&[]);
    for (i, s) in samples(52546).iter().enumerate() {
        let (img, took) = full(&mut p, s);
        let (w, h) = img.dimensions();
        assert_eq!(w.max(h) * w.min(h), 4000 * 3000, "sample {}", i + 1);
        let camera = ["jpg", "JPG", "jpeg"].map(|e| s.path.with_extension(e));
        let camera = camera.iter().find(|p| p.is_file()).expect("a camera JPEG");
        let camera = image::ImageReader::open(camera).unwrap().decode().unwrap();
        let ratio = luminance(&img) / luminance(&camera.into_rgb8());
        eprintln!("sample {}: ratio {ratio:.4}, full view {took:.2?}", i + 1);
        assert!((ratio - 1.0).abs() < 0.1, "sample {}: {ratio}", i + 1);
    }
}

/// The correlation of the encoded luminance of two pictures at 64 x 64: 1 is the same picture, 0 is noise. `None` when a
/// picture is one flat tone.
fn correlation(a: &RgbImage, b: &RgbImage) -> Option<f64> {
    let small = |i: &RgbImage| {
        let i = image::imageops::resize(i, 64, 64, image::imageops::FilterType::Triangle);
        let v: Vec<f64> = (i.pixels())
            .map(|p| p.0.iter().map(|&c| f64::from(c)).sum())
            .collect();
        let mean = v.iter().sum::<f64>() / v.len() as f64;
        v.iter().map(|v| v - mean).collect::<Vec<_>>()
    };
    let (a, b) = (small(a), small(b));
    let dot = |a: &[f64], b: &[f64]| a.iter().zip(b).map(|(a, b)| a * b).sum::<f64>();
    let power = (dot(&a, &a) * dot(&b, &b)).sqrt();
    (power > 0.0).then(|| dot(&a, &b) / power)
}

/// MED-012: the samples with lossless JPEG raw data decode to a full picture, and it is the picture of the embedded
/// preview. The strips have restart intervals, which rawler decodes to noise with no error: the correlation is then near
/// 0.
#[test]
fn it_med_012_samples_with_lossless_jpeg() {
    let mut p = slot(&[]);
    for (i, s) in samples(7).iter().enumerate() {
        let (img, took) = full(&mut p, s);
        let (w, h) = img.dimensions();
        assert_eq!((w.max(h), w.min(h)), (4000, 2252), "sample {}", i + 1);
        let f = File::open(&s.path).unwrap();
        let info = probe(&mut p, &f);
        let small = upright(info.embedded_preview.unwrap(), info.orientation);
        let preview = rgb(p.preview(f.as_fd(), small).unwrap().unwrap());
        let same = correlation(&img, &preview);
        eprintln!(
            "sample {}: {:?}, correlation {same:.3?}, {took:.2?}",
            i + 1,
            img.dimensions()
        );
        let ok = match same {
            Some(c) => c > 0.95,
            None => (luminance(&img) - luminance(&preview)).abs() < 0.02,
        };
        assert!(ok, "sample {}: {same:?}", i + 1);
    }
}

/// VIEW-012: the thumbnail of each sample in less than 100 ms, with the probe that `thumb` sends first. The median of five
/// counts, and all five are in the output. Only an optimised build has the limit.
#[test]
fn it_view_012_thumbnail_time_of_the_samples() {
    let mut p = slot(&[]);
    for (i, s) in (samples(52546).iter().chain(&samples(7))).enumerate() {
        let f = File::open(&s.path).unwrap();
        let mut times = [(); 5].map(|()| {
            let start = Instant::now();
            p.thumb(f.as_fd(), 512).unwrap().unwrap();
            start.elapsed()
        });
        eprintln!("sample {}: thumbnail {times:.1?}", i + 1);
        times.sort();
        let limit = Duration::from_millis(100);
        assert!(cfg!(debug_assertions) || times[2] < limit, "{times:?}");
    }
}

/// The full pictures of `files` with one thread, and with each count of a viewer helper: the same bytes. Gives the count
/// of the files that decode.
fn same_with_threads(files: impl Iterator<Item = (String, File)>) -> usize {
    let mut one = slot(&[]);
    let mut more = [2, 4, 8].map(|n| slot(&[]).with_threads(n));
    let mut decoded = 0;
    for (name, f) in files {
        let info = probe(&mut one, &f);
        let size = upright(info.size, info.orientation);
        let want = one.full(f.as_fd(), size).unwrap();
        for p in &mut more {
            let got = p.full(f.as_fd(), size).unwrap();
            match (&want, &got) {
                (Ok(a), Ok(b)) => assert!(a == b, "{name}: another picture"),
                (Err(a), Err(b)) => assert_eq!(a, b, "{name}"),
                _ => panic!("{name}: {:?} and {:?}", want.is_ok(), got.is_ok()),
            }
        }
        decoded += usize::from(want.is_ok());
    }
    decoded
}

/// MED-015: the count of threads changes no byte of the picture. Each kind of raw data, with a tone curve.
#[test]
fn threads_do_not_change_the_picture() {
    let fx = Fixtures::new().unwrap();
    let bright = image::imageops::resize(
        &picture(JXL_SIZE),
        320,
        240,
        image::imageops::FilterType::Triangle,
    );
    let jpeg = jpeg_of(&bright, 90, &Exif::default());
    let mut files = vec![("mamiya".to_owned(), mef(&picture(SIZE), &jpeg))];
    for data in [Data::Cfa, Data::Linear, Data::Restarts, Data::Jxl] {
        files.push((format!("{data:?}"), dng(data, Some(&jpeg), 6).0));
    }
    let files = files.iter().map(|(n, b)| (n.clone(), open(&fx, n, b)));
    assert_eq!(same_with_threads(files), 5);
}

/// MED-015: as `threads_do_not_change_the_picture`, with each RAW sample.
#[test]
fn it_med_015_threads_do_not_change_the_samples() {
    let own = samples(52546).into_iter().chain(samples(7));
    let own = own.enumerate();
    let own: Vec<_> = own
        .map(|(i, s)| (format!("sample {}", i + 1), File::open(s.path).unwrap()))
        .collect();
    let dirs = samples_raw().unwrap_or_default();
    let dirs: Vec<PathBuf> = std::env::split_paths(&dirs).collect();
    let mut there = own.len();
    let free = MAKERS.iter().filter_map(|&(name, _, decodes)| {
        let path = dirs.iter().map(|d| d.join(name)).find(|p| p.is_file())?;
        there += usize::from(decodes);
        Some((name.to_owned(), File::open(path).unwrap()))
    });
    let free: Vec<_> = free.collect();
    let decoded = same_with_threads(own.into_iter().chain(free));
    eprintln!("{decoded} samples decode");
    assert!(decoded >= there, "{decoded} of {there}");
}

/// MED-015: the full view of each JPEG XL and lossless JPEG sample in less than 1 second, with the thread count of the
/// viewer helper. The longest of five counts, and all five are in the output. Only an optimised build has the limit.
/// `VERNICIA_THREADS` sets another count, for a measurement.
#[test]
fn it_med_015_full_view_time_of_the_samples() {
    let n = std::env::var("VERNICIA_THREADS")
        .map_or(viewer_threads(), |n| n.parse().expect("a count of threads"));
    let mut p = slot(&[]).with_threads(n);
    let mut longest = Duration::ZERO;
    for (i, s) in (samples(52546).iter().chain(&samples(7))).enumerate() {
        let times = [(); 5].map(|()| full(&mut p, s).1);
        eprintln!("sample {}: {n} threads, full view {times:.2?}", i + 1);
        longest = longest.max(times.into_iter().max().unwrap());
    }
    let limit = Duration::from_secs(1);
    assert!(cfg!(debug_assertions) || longest < limit, "{longest:?}");
}

/// The green cast of `img` against `like` in the dark half of `like`: the mean of green minus the mean of red and blue, in
/// levels of 255.
fn green_in_the_dark(img: &RgbImage, like: &RgbImage) -> f64 {
    let small = |i| image::imageops::resize(i, 256, 256, image::imageops::FilterType::Triangle);
    let (a, b) = (small(img), small(like));
    let sum = |p: &image::Rgb<u8>| p.0.iter().map(|&v| u32::from(v)).sum::<u32>();
    let mut sums: Vec<_> = b.pixels().map(sum).collect();
    sums.sort_unstable();
    let half = sums[sums.len() / 2];
    let green =
        |p: &image::Rgb<u8>| f64::from(p.0[1]) - (f64::from(p.0[0]) + f64::from(p.0[2])) / 2.0;
    let dark: Vec<_> = (a.pixels().zip(b.pixels()))
        .filter(|(_, b)| sum(b) <= half)
        .map(|(a, b)| green(a) - green(b))
        .collect();
    dark.iter().sum::<f64>() / dark.len() as f64
}

/// Free files (CC0) of raw.pixls.us: `<number>.<extension>`, where the number is the one of its download address
/// `getfile.php/<number>/`. The size is the one in the metadata or the manual of the camera.
const MAKERS: &[(&str, (u32, u32), bool)] = &[
    ("6457.cr2", (3888, 2592), true),
    ("4260.cr2", (2448, 1632), true),
    ("5227.nef", (2464, 1632), true),
    ("8849.arw", (4608, 3072), false),
    ("5401.arw", (4592, 3056), true),
    ("4392.pef", (3008, 2008), true),
    ("5247.pef", (3872, 2592), true),
    ("2060.nef", (3008, 2000), true),
];

/// MED-010: RAW files of four makers, from the folders of `VERNICIA_SAMPLES_RAW`. Each has a thumbnail. The full picture
/// has the size of the camera and shows the scene of the camera preview, with less than 10 percent difference of the mean
/// encoded luminance. Its dark parts have no green cast: `4260.cr2` is an sRAW file, whose samples have no black level. A
/// file with `false` has raw data that rawler does not know: the viewer then shows its preview.
#[test]
fn it_med_010_samples_of_four_makers() {
    let dirs = samples_raw().unwrap_or_default();
    let dirs: Vec<PathBuf> = std::env::split_paths(&dirs).collect();
    let mut p = slot(&[]);
    for &(name, size, decodes) in MAKERS {
        let Some(path) = dirs.iter().map(|d| d.join(name)).find(|p| p.is_file()) else {
            eprintln!("SKIP: no sample {name}.");
            continue;
        };
        let f = File::open(path).unwrap();
        let info = probe(&mut p, &f);
        p.thumb(f.as_fd(), 512).unwrap().unwrap();
        let small = info.embedded_preview.map(|s| upright(s, info.orientation));
        let preview = small.map(|s| rgb(p.preview(f.as_fd(), s).unwrap().unwrap()));
        let got = p.full(f.as_fd(), upright(info.size, info.orientation));
        match got.unwrap() {
            Ok(full) => {
                assert!(decodes, "{name} decodes now: change the table");
                let img = rgb(full);
                let (w, h) = img.dimensions();
                assert_eq!((w.max(h), w.min(h)), size, "{name}");
                let same = preview.as_ref().map(|p| correlation(&img, p).unwrap());
                let ratio = preview.as_ref().map(|p| luminance(&img) / luminance(p));
                let green = preview.map(|p| green_in_the_dark(&img, &p));
                eprintln!(
                    "{name}: {w} x {h}, correlation {same:.3?}, ratio {ratio:.3?}, green {green:.1?}"
                );
                assert!(green.is_none_or(|g| g.abs() < 10.0), "{name}: {green:?}");
                assert!(same.is_none_or(|c| c > 0.95), "{name}: {same:?}");
                assert!(
                    ratio.is_none_or(|r| (r - 1.0).abs() < 0.1),
                    "{name}: {ratio:?}"
                );
            }
            Err(e) => {
                assert!(!decodes && preview.is_some(), "{name}: {e:?}");
                assert_eq!(e.kind, ErrKind::Unsupported, "{name}");
            }
        }
    }
}
