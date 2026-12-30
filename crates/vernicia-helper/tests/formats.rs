//! The image role through `HelperProc` and the real helper: the formats of MED-001, the orientation of MED-002,
//! the metadata of MED-003, the perceptual hash of LIB-015 and the damaged files of MED-004.

use image::codecs::gif::GifEncoder;
use image::{Frame, ImageFormat, Rgba, RgbaImage};
use std::fs::File;
use std::os::fd::AsFd;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use vernicia_decode::meta::is_tiff_raw;
use vernicia_platform::helper::{DEADLINE, HelperProc, MAX_THREADS, ProcError};
use vernicia_platform::outbuf::OutBuf;
use vernicia_proto::{
    CaptureTime, ErrKind, FdSlot, Gps, HelperError, MAX_NAME, Op, Payload, ProbeInfo, Ratio, Role,
    Size, Video, jpeg_buf_len,
};
use vernicia_testkit::fixtures::{
    Exif, Fixtures, QUADRANT_COLOURS, TiffEntry, VideoSpec, apple_maker_note, damaged, encode,
    exif_tiff, gif_frame_over_screen, heif_files, jpeg_of, png_bytes, png_chunk, png_with_iccp,
    quadrants, samsung_trailer, scene, tiff_1x1, video_bytes, webp_with_exif,
};
use vernicia_testkit::raw::{Data, Dng, JXL_SIZE, Tag, gain_map, gain_table, mef};

const BIN: &str = env!("CARGO_BIN_EXE_vernicia-helper");
const BURST_UUID: &str = "4F2A1C3E-0B7D-4E21-9A35-6C8D2F1E0A47";
const FORMATS: [ImageFormat; 6] = [
    ImageFormat::Jpeg,
    ImageFormat::Png,
    ImageFormat::WebP,
    ImageFormat::Gif,
    ImageFormat::Tiff,
    ImageFormat::Bmp,
];

/// `VERNICIA_FUZZ_SEED` gives each lane of a long run its own inputs.
fn fuzz_seed() -> u64 {
    std::env::var("VERNICIA_FUZZ_SEED")
        .map_or(0, |n| {
            n.parse::<u64>().expect("VERNICIA_FUZZ_SEED is a number")
        })
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

fn slot() -> HelperProc {
    let sink = Box::new(|| Box::new(|_: &[u8]| {}) as Box<dyn FnMut(&[u8]) + Send>);
    HelperProc::new(Path::new(BIN), &[], Role::Image, sink).unwrap()
}

/// `bytes` in a new file of `fx`, opened read-only.
fn file(fx: &Fixtures, bytes: &[u8]) -> File {
    static N: AtomicU32 = AtomicU32::new(0);
    let name = format!("in-{}", N.fetch_add(1, Ordering::Relaxed));
    File::open(fx.write(name, bytes).unwrap()).unwrap()
}

struct Thumb {
    size: Size,
    img: image::RgbImage,
    phash: u64,
}

type Got<T> = Result<Result<T, HelperError>, ProcError>;

fn thumb(p: &mut HelperProc, file: &File, edge: u32) -> Got<Thumb> {
    let out = OutBuf::new(jpeg_buf_len(edge)).unwrap();
    let op = Op::Thumb {
        file: FdSlot(0),
        edge,
        out: FdSlot(1),
    };
    let (checked, sealed) = p.request(op, &[file.as_fd()], vec![out], DEADLINE)?;
    Ok(checked.into_result().map(|payload| {
        let Payload::Thumb { size, len, phash } = payload else {
            panic!("not a Thumb reply: {payload:?}");
        };
        let mut bytes = vec![0; len as usize];
        sealed[0].read_at(0, &mut bytes).unwrap();
        let img = image::load_from_memory_with_format(&bytes, ImageFormat::Jpeg)
            .unwrap()
            .into_rgb8();
        assert_eq!(img.dimensions(), (size.width, size.height));
        Thumb {
            size,
            img,
            phash: u64::from_be_bytes(phash),
        }
    }))
}

fn probe(p: &mut HelperProc, file: &File) -> Got<ProbeInfo> {
    let op = Op::Probe { file: FdSlot(0) };
    let (checked, _) = p.request(op, &[file.as_fd()], vec![], DEADLINE)?;
    Ok(checked.into_result().map(|payload| match payload {
        Payload::Probe(info) => *info,
        other => panic!("not a Probe reply: {other:?}"),
    }))
}

fn ok_thumb(p: &mut HelperProc, file: &File, edge: u32, what: &str) -> Thumb {
    match thumb(p, file, edge) {
        Ok(Ok(t)) => t,
        Ok(Err(e)) => panic!("{what}: {e:?}"),
        Err(e) => panic!("{what}: {e:?}"),
    }
}

/// The size of the full view: the probe size, turned upright.
fn upright(info: &ProbeInfo) -> Size {
    let Size { width, height } = info.size;
    match info.orientation {
        5..=8 => Size {
            width: height,
            height: width,
        },
        _ => info.size,
    }
}

/// The full view of the viewer: the size comes from the probe, as in the app. The pixels are without the alpha.
fn ok_full(p: &mut HelperProc, file: &File, what: &str) -> image::RgbImage {
    let size = upright(&ok_probe(p, file, what));
    match p.full(file.as_fd(), size) {
        Ok(Ok((got, px))) => {
            let img = RgbaImage::from_raw(got.width, got.height, px).expect("width x height x 4");
            image::DynamicImage::ImageRgba8(img).into_rgb8()
        }
        other => panic!("{what}: {:?}", other.map(|r| r.map(|(s, _)| s))),
    }
}

fn ok_probe(p: &mut HelperProc, file: &File, what: &str) -> ProbeInfo {
    match probe(p, file) {
        Ok(Ok(info)) => info,
        Ok(Err(e)) => panic!("{what}: {e:?}"),
        Err(e) => panic!("{what}: {e:?}"),
    }
}

fn err_kind<T>(got: Got<T>) -> ErrKind {
    match got {
        Ok(Err(e)) => e.kind,
        Ok(Ok(_)) => panic!("want an Err reply, got Ok"),
        Err(e) => panic!("want an Err reply, got {e:?}"),
    }
}

/// The index in `QUADRANT_COLOURS` of the colour at the centre of the top-left and the top-right quadrant.
fn top_corners(img: &image::RgbImage) -> [usize; 2] {
    let (w, h) = img.dimensions();
    [(w / 4, h / 4), (3 * w / 4, h / 4)].map(|(x, y)| {
        let p = img.get_pixel(x, y).0;
        let dist = |c: &[u8; 3]| (0..3).map(|i| p[i].abs_diff(c[i]) as u32).sum::<u32>();
        let (i, c) = QUADRANT_COLOURS
            .iter()
            .enumerate()
            .min_by_key(|(_, c)| dist(c))
            .unwrap();
        assert!(dist(c) < 90, "pixel {p:?} is near no quadrant colour");
        i
    })
}

/// MED-001: a 400 x 200 image in each format gives a 100 x 50 thumbnail and a full view of 400 x 200, both with the
/// colours in place. Control: the code before this change answered `Unsupported` for WebP, GIF, TIFF and BMP.
#[test]
fn it_med_001_each_format() {
    let fx = Fixtures::new().unwrap();
    let mut p = slot();
    let img = quadrants(400, 200);
    for format in FORMATS {
        let t = ok_thumb(
            &mut p,
            &file(&fx, &encode(&img, format)),
            100,
            &format!("{format:?}"),
        );
        let want = Size {
            width: 100,
            height: 50,
        };
        assert_eq!(t.size, want, "{format:?}");
        assert_eq!(top_corners(&t.img), [0, 1], "{format:?}");
        let full = ok_full(
            &mut p,
            &file(&fx, &encode(&img, format)),
            &format!("{format:?}"),
        );
        assert_eq!(full.dimensions(), (400, 200), "{format:?}");
        assert_eq!(top_corners(&full), [0, 1], "{format:?}");
    }
}

/// An animated GIF gives its first frame. Control: the file has a second frame of another colour.
#[test]
fn it_med_001_gif_first_frame() {
    use image::AnimationDecoder;
    let fx = Fixtures::new().unwrap();
    let mut gif = Vec::new();
    let frames = [[255, 0, 0, 255], [0, 0, 255, 255]]
        .map(|c| Frame::new(RgbaImage::from_pixel(32, 32, Rgba(c))));
    GifEncoder::new(&mut gif).encode_frames(frames).unwrap();
    let decoded = image::codecs::gif::GifDecoder::new(std::io::Cursor::new(&gif))
        .unwrap()
        .into_frames()
        .collect_frames()
        .unwrap();
    assert_eq!(decoded.len(), 2);
    assert_eq!(decoded[1].buffer().get_pixel(0, 0).0, [0, 0, 255, 255]);
    let t = ok_thumb(&mut slot(), &file(&fx, &gif), 32, "GIF");
    assert_eq!(top_corners(&t.img), [0, 0]);
}

/// A sound in an MP4 container is `Unsupported`. A HEIC or an AVIF file with only its first box is `Corrupt`. A TIFF container with a RAW mark
/// and no picture that rawler or the walk of the IFDs finds never shows the small picture of its IFD0. The marks are a CR2
/// header, DNGVersion, SubIFDs, a reduced-resolution IFD0 and the make. A DNG needs no decoder of its maker, so it is
/// `Corrupt`. An IFD0 with more entries than the walk reads is `Corrupt` too. Controls: a plain TIFF, and a plain TIFF with
/// `CR` in a pad before IFD0, decode.
#[test]
fn it_med_001_other_formats_give_an_error() {
    let fx = Fixtures::new().unwrap();
    let mut p = slot();
    let one = |tag, typ, value| tiff_1x1(&[], &[TiffEntry::inline(tag, typ, 1, value)], &[], &[]);
    let nikon = tiff_1x1(
        &[],
        &[TiffEntry::tail(0x10f, 2, 18, 0)],
        &[],
        b"NIKON CORPORATION\0",
    );
    let many: Vec<_> = (0..1025)
        .map(|_| TiffEntry::inline(0x14a, 4, 1, 100))
        .collect();
    let cases: [(&str, Vec<u8>); 9] = [
        ("HEIC", b"\0\0\0\x18ftypheic\0\0\0\0mif1heic".to_vec()),
        ("AVIF", b"\0\0\0\x1cftypavif\0\0\0\0avifmif1miaf".to_vec()),
        ("sound in MP4", video_sound()),
        ("CR2", tiff_1x1(b"CR\x02\0\0\0\0\0", &[], &[], &[])),
        ("DNG", one(0xc612, 1, 0x0104)),
        ("1025 entries", tiff_1x1(&[], &many, &[], &[])),
        ("SubIFDs", one(0x14a, 4, 100)),
        ("NewSubfileType 1", one(0xfe, 4, 1)),
        ("NIKON", nikon),
    ];
    for (name, bytes) in cases {
        let f = file(&fx, &bytes);
        let want = match name {
            "DNG" | "1025 entries" | "HEIC" | "AVIF" => ErrKind::Corrupt,
            _ => ErrKind::Unsupported,
        };
        assert_eq!(err_kind(thumb(&mut p, &f, 64)), want, "{name}");
        assert_eq!(err_kind(probe(&mut p, &f)), want, "{name}");
    }
    for (name, bytes) in [
        ("plain TIFF", tiff_1x1(&[], &[], &[], &[])),
        ("CR in a pad", tiff_1x1(b"CR\0\0\0\0\0\0", &[], &[], &[])),
        ("NewSubfileType 0", one(0xfe, 4, 0)),
    ] {
        let t = ok_thumb(&mut p, &file(&fx, &bytes), 64, name);
        assert_eq!((t.size.width, t.size.height), (1, 1), "{name}");
    }
}

/// MED-002: the eight EXIF orientations, in the thumbnail and in the full view. The stored image is 64 x 32 with four colour quadrants. The table gives
/// the stored quadrant that shows at the top left and the top right, and whether width and height swap. Control:
/// orientation 1, and the code before this change, which ignored the tag.
#[test]
fn it_med_002_orientations() {
    // Quadrants: 0 top left, 1 top right, 2 bottom left, 3 bottom right.
    let want: [(u16, [usize; 2], bool); 8] = [
        (1, [0, 1], false),
        (2, [1, 0], false),
        (3, [3, 2], false),
        (4, [2, 3], false),
        (5, [0, 2], true),
        (6, [2, 0], true),
        (7, [3, 1], true),
        (8, [1, 3], true),
    ];
    let fx = Fixtures::new().unwrap();
    let mut p = slot();
    let img = quadrants(64, 32);
    for (o, corners, swap) in want {
        let exif = Exif {
            orientation: Some(o),
            ..Exif::default()
        };
        let f = file(&fx, &jpeg_of(&img, 95, &exif));
        let t = ok_thumb(&mut p, &f, 64, "JPEG");
        let size = if swap { (32, 64) } else { (64, 32) };
        assert_eq!((t.size.width, t.size.height), size, "orientation {o}");
        assert_eq!(top_corners(&t.img), corners, "orientation {o}");
        let full = ok_full(&mut p, &f, "JPEG");
        assert_eq!(full.dimensions(), size, "orientation {o}, full view");
        assert_eq!(top_corners(&full), corners, "orientation {o}, full view");
    }
}

/// MED-003: each field of a JPEG with full EXIF, with the burst fields of LIB-046 (SubSecTimeOriginal,
/// BodySerialNumber, Apple BurstUUID). Control: the PNG without EXIF gives no field.
#[test]
fn it_med_003_probe_fields() {
    let fx = Fixtures::new().unwrap();
    let mut p = slot();
    let exif = Exif {
        date: Some("2024:05:01 12:30:00".into()),
        offset: Some("+08:00".into()),
        gps: Some((25.0339, -121.5645)),
        orientation: Some(6),
        make: Some("samsung".into()),
        model: Some("SM-S918B".into()),
        lens: Some("Galaxy S23 Ultra Rear Camera".into()),
        exposure_time: Some((1, 120)),
        f_number: Some((17, 10)),
        focal_length: Some((63, 10)),
        iso: Some(50),
        orientation_long: None,
        subsec: Some("07".into()),
        body_serial: Some("R5CW1234567".into()),
        maker_note: Some(apple_maker_note(BURST_UUID.as_bytes())),
    };
    let mut info = ok_probe(
        &mut p,
        &file(&fx, &jpeg_of(&quadrants(64, 32), 90, &exif)),
        "JPEG",
    );
    let gps = info.gps.take().expect("GPS");
    assert!((gps.lat - 25.0339).abs() < 1e-6, "{gps:?}");
    assert!((gps.lon + 121.5645).abs() < 1e-6, "{gps:?}");
    assert_eq!(
        info,
        ProbeInfo {
            size: Size {
                width: 64,
                height: 32
            },
            orientation: 6,
            capture_time: Some(CaptureTime {
                local: 1_714_566_600,
                offset: Some(480),
            }),
            gps: None,
            make: Some("samsung".into()),
            model: Some("SM-S918B".into()),
            lens: Some("Galaxy S23 Ultra Rear Camera".into()),
            exposure_time: Some(Ratio { num: 1, den: 120 }),
            f_number: Some(Ratio { num: 17, den: 10 }),
            focal_length: Some(Ratio { num: 63, den: 10 }),
            iso: Some(50),
            embedded_preview: None,
            raw: false,
            subsec_ms: Some(70),
            burst_id: Some(BURST_UUID.into()),
            seq_no: None,
            single_shot: false,
            body_serial: Some("R5CW1234567".into()),
            video: None,
        }
    );
    let bare = ok_probe(
        &mut p,
        &file(&fx, &encode(&quadrants(30, 20), ImageFormat::Png)),
        "PNG",
    );
    assert_eq!(
        bare,
        ProbeInfo {
            size: Size {
                width: 30,
                height: 20
            },
            orientation: 1,
            capture_time: None,
            gps: None,
            make: None,
            model: None,
            lens: None,
            exposure_time: None,
            f_number: None,
            focal_length: None,
            iso: None,
            embedded_preview: None,
            raw: false,
            subsec_ms: None,
            burst_id: None,
            seq_no: None,
            single_shot: false,
            body_serial: None,
            video: None,
        }
    );
}

/// MED-003 with hostile values: the helper drops each value that the reply check would reject, and keeps the
/// others. Control: the good values in the same file arrive.
#[test]
fn it_med_003_probe_bad_values_dropped() {
    let fx = Fixtures::new().unwrap();
    let mut p = slot();
    let exif = Exif {
        date: Some("1700:01:01 00:00:00".into()),
        orientation: Some(9),
        make: Some("  Canon\0\0".into()),
        model: Some("EOS\u{202e}R5".into()),
        lens: Some("x".repeat(300)),
        f_number: Some((0, 1)),
        iso: Some(100),
        ..Exif::default()
    };
    let info = ok_probe(
        &mut p,
        &file(&fx, &jpeg_of(&quadrants(8, 8), 90, &exif)),
        "bad",
    );
    assert_eq!(info.capture_time, None);
    assert_eq!(info.orientation, 1);
    assert_eq!(info.make.as_deref(), Some("Canon"));
    assert_eq!(info.model, None);
    assert_eq!(info.lens, Some("x".repeat(MAX_NAME)));
    assert_eq!(info.f_number, None);
    assert_eq!(info.iso, Some(100));
    // A UTC offset out of range: the time stays, the offset goes.
    let exif = Exif {
        date: Some("2024:05:01 12:30:00".into()),
        offset: Some("+20:00".into()),
        gps: Some((95.0, 10.0)),
        ..Exif::default()
    };
    let info = ok_probe(
        &mut p,
        &file(&fx, &jpeg_of(&quadrants(8, 8), 90, &exif)),
        "offset",
    );
    let want = CaptureTime {
        local: 1_714_566_600,
        offset: None,
    };
    assert_eq!(info.capture_time, Some(want));
    assert_eq!(info.gps, None);
}

/// LIB-015: the `Thumb` reply carries the perceptual hash of the upright thumbnail. The distances go to stderr for
/// the threshold spike. No threshold is chosen here: the bounds only show that a copy is near and another scene
/// is far.
#[test]
fn it_lib_015_thumb_phash() {
    let fx = Fixtures::new().unwrap();
    let mut p = slot();
    let a = scene(640, 480, 0);
    let mut hash =
        |bytes: Vec<u8>, what: &str| ok_thumb(&mut p, &file(&fx, &bytes), 256, what).phash;
    let png = hash(encode(&a, ImageFormat::Png), "PNG");
    let same = hash(encode(&a, ImageFormat::Png), "PNG again");
    let q50 = hash(jpeg_of(&a, 50, &Exif::default()), "JPEG q50");
    let half = image::imageops::resize(&a, 320, 240, image::imageops::FilterType::Triangle);
    let half = hash(encode(&half, ImageFormat::Png), "half");
    // Stored turned 90 degrees clockwise, with orientation 8 (turn 90 degrees counter-clockwise to show).
    let turned = Exif {
        orientation: Some(8),
        ..Exif::default()
    };
    let turned = hash(
        jpeg_of(&image::imageops::rotate90(&a), 90, &turned),
        "turned",
    );
    let other = hash(encode(&scene(640, 480, 1), ImageFormat::Png), "other");
    let d = |b: u64| (png ^ b).count_ones();
    eprintln!(
        "thumb phash distance: same file 0 = {}, JPEG q50 {}, resize 50 % {}, turned with orientation 8 {}, \
         other scene {}",
        d(same),
        d(q50),
        d(half),
        d(turned),
        d(other)
    );
    assert_eq!(d(same), 0);
    assert!(d(q50) <= 4 && d(half) <= 4 && d(turned) <= 4);
    assert!(d(other) >= 20);
    // The hash of one file at other thumbnail edges: core compares hashes of one edge, this shows the spread.
    let bytes = encode(&a, ImageFormat::Png);
    let at = |p: &mut HelperProc, edge| ok_thumb(p, &file(&fx, &bytes), edge, "edge").phash;
    let (e128, e512) = (at(&mut p, 128), at(&mut p, 512));
    eprintln!(
        "thumb phash distance to edge 256: edge 128 {}, edge 512 {}",
        d(e128),
        d(e512)
    );
}

/// A JPEG whose SOF0 header states `w` x `h`. The scan data stays the same.
fn jpeg_claiming(jpeg: &[u8], w: u16, h: u16) -> Vec<u8> {
    let mut j = jpeg.to_vec();
    let sof = j.windows(2).position(|m| m == [0xff, 0xc0]).unwrap();
    j[sof + 5..sof + 7].copy_from_slice(&h.to_be_bytes());
    j[sof + 7..sof + 9].copy_from_slice(&w.to_be_bytes());
    j
}

/// A BMP whose header states `w` x `h`.
fn bmp_claiming(bmp: &[u8], w: i32, h: i32) -> Vec<u8> {
    let mut b = bmp.to_vec();
    b[18..22].copy_from_slice(&w.to_le_bytes());
    b[22..26].copy_from_slice(&h.to_le_bytes());
    b
}

/// The outcome of a request with a damaged file. An `Err` reply must be `Corrupt`, `TooLarge` or `Unsupported`
/// (the caller checks that the format mark of the file changed for `Unsupported`). A dead helper
/// (`Channel`) is allowed: the caps or a decoder panic can end it. Each other outcome fails, for example a reply
/// that the reply check rejected.
fn outcome<T>(got: Got<T>, what: &str) -> &'static str {
    match got {
        Ok(Ok(_)) => "ok",
        Ok(Err(e)) if e.kind == ErrKind::Corrupt => "corrupt",
        Ok(Err(e)) if e.kind == ErrKind::TooLarge => "too large",
        Ok(Err(e)) if e.kind == ErrKind::Unsupported => "unsupported",
        Err(ProcError::Channel(_)) => "helper ended",
        other => panic!("{what}: {:?}", other.map(|r| r.map(|_| ()))),
    }
}

/// xorshift64, for a fixed set of mutations.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

/// A RAW file of each kind with the picture `img` and the preview `jpeg`. The JPEG XL file has a picture of its own, and
/// the preview `jxl`.
fn raw_fixtures(img: &image::RgbImage, jpeg: &[u8], jxl: &[u8]) -> Vec<(&'static str, Vec<u8>)> {
    let dng = |img, data, tags| {
        Dng {
            img,
            data,
            preview: Some(if data == Data::Jxl { jxl } else { jpeg }),
            orientation: 1,
            date: Some("2024:05:01 12:30:00"),
            tags,
        }
        .build()
        .0
    };
    let tables = |(w, h)| {
        vec![
            Tag(0xc741, 7, gain_map(w, h, (2, 2), &[1.5; 4])),
            Tag(0xcd2d, 7, gain_table((2, 2), 3, &[1.2; 12])),
        ]
    };
    let small = quadrants(JXL_SIZE.0, JXL_SIZE.1);
    vec![
        ("DNG pattern", dng(img, Data::Cfa, vec![])),
        (
            "DNG linear",
            dng(img, Data::Linear, tables(img.dimensions())),
        ),
        ("DNG restarts", dng(img, Data::Restarts, vec![])),
        ("DNG JPEG XL", dng(&small, Data::Jxl, tables(JXL_SIZE))),
        ("MEF", mef(img, jpeg)),
    ]
}

/// MED-004 for RAW: random changes in the tags, the tables, the preview and the raw data. Each request gives a valid reply or a
/// dead helper, and the same slot then makes a thumbnail of a good file. The probe of a DNG and each preview do not use
/// rawler: no helper dies there. A viewer helper with 8 threads gives the same full picture as a helper with one thread.
/// `VERNICIA_FUZZ_INPUTS` sets the count for each file. Control: each good file gives a
/// thumbnail, a probe and a full picture with the brightness of its preview, so the changes also reach the tone curve.
#[test]
fn it_med_004_damaged_raw_files() {
    let mutations = std::env::var("VERNICIA_FUZZ_INPUTS")
        .map_or(24, |n| n.parse().expect("VERNICIA_FUZZ_INPUTS is a count"));
    let fx = Fixtures::new().unwrap();
    let mut p = slot();
    let mut viewer = slot().with_threads(MAX_THREADS);
    let img = scene(96, 64, 0);
    // The same scenes, darker or brighter, with no black and no white: a power does not change these.
    let fixtures = |power: f32| {
        let previews = [scene(240, 160, 0), quadrants(240, 180)].map(|mut img| {
            img.iter_mut()
                .for_each(|v| *v = ((f32::from(*v / 2 + 60) / 255.0).powf(power) * 255.0) as u8);
            jpeg_of(&img, 80, &Exif::default())
        });
        raw_fixtures(&img, &previews[0], &previews[1])
    };
    let control = file(&fx, &encode(&img, ImageFormat::Png));
    let mut rng = Rng(0x5eed_0d9e_5eed_0d9e ^ fuzz_seed());
    let mut counts = std::collections::BTreeMap::new();
    for ((kind, good), (_, dark)) in fixtures(0.6).into_iter().zip(fixtures(1.5)) {
        ok_thumb(&mut p, &file(&fx, &good), 32, kind);
        let mut mean = |b: &[u8]| {
            let img = ok_full(&mut p, &file(&fx, b), kind);
            img.iter().map(|&v| f64::from(v)).sum::<f64>() / img.len() as f64
        };
        // The colours of the Mamiya are too strong for the scene, and its path is the one of the pattern data.
        let curve = mean(&good) > mean(&dark) + 10.0;
        assert!(curve || kind == "MEF", "{kind}: no tone curve");
        // The tags and the tables are at the end of the file: half of the changes go there.
        let tags = u32::from_le_bytes(good[4..8].try_into().unwrap()) as usize;
        for i in 0..mutations {
            let what = format!("{kind} mutation {i}");
            let mut b = good.clone();
            for _ in 0..1 + rng.below(8) {
                let at = match rng.below(2) {
                    0 => rng.below(b.len()),
                    _ => tags + rng.below(b.len() - tags),
                };
                b[at] = [0, 0xff, rng.below(256) as u8][rng.below(3)];
            }
            if rng.below(8) == 0 {
                b.truncate(rng.below(b.len()) + 1);
            }
            let f = File::open(fx.write("damaged", &b).unwrap()).unwrap();
            let t = outcome(thumb(&mut p, &f, 32), &what);
            *counts.entry(("thumb", t)).or_insert(0) += 1;
            let info = probe(&mut p, &f);
            let good = info.as_ref().ok().and_then(|r| r.as_ref().ok());
            // No buffer above 64 MiB here.
            let fits = |s: &Size| u64::from(s.width) * u64::from(s.height) <= 16 << 20;
            let size = good.map(upright).filter(fits);
            let small = good.and_then(|i| {
                let size = i.embedded_preview?;
                Some(upright(&ProbeInfo { size, ..i.clone() }))
            });
            let m = outcome(info, &what);
            // With DNGVersion in place, the walk of the IFDs gives the probe.
            let dng = b.windows(4).any(|w| w == [0x12, 0xc6, 1, 0]);
            assert!(!dng || m != "helper ended", "{what}");
            *counts.entry(("probe", m)).or_insert(0) += 1;
            if let Some(size) = size {
                let (one, more) = (p.full(f.as_fd(), size), viewer.full(f.as_fd(), size));
                if let (Ok(Ok(a)), Ok(Ok(b))) = (&one, &more) {
                    assert!(a == b, "{what}: {MAX_THREADS} threads give another picture");
                }
                let (v, w) = (outcome(one, &what), outcome(more, &what));
                *counts.entry(("full", v)).or_insert(0) += 1;
                *counts.entry(("full, 8 threads", w)).or_insert(0) += 1;
                if v != w {
                    // Only the address space can make a difference: the threads take a part of it.
                    assert!([v, w].contains(&"helper ended"), "{what}: {v} and {w}");
                    eprintln!("{what}: {v}, with {MAX_THREADS} threads {w}");
                }
            }
            if let Some(size) = small.filter(fits) {
                let v = outcome(p.preview(f.as_fd(), size), &what);
                assert_ne!(v, "helper ended", "{what}");
                *counts.entry(("preview", v)).or_insert(0) += 1;
            }
            ok_thumb(&mut p, &control, 32, &format!("control after {what}"));
        }
    }
    eprintln!("damaged RAW file outcomes: {counts:?}");
}

/// A RAW file that makes rawler panic writes no line to the log of the helper: the panics of about 300 such files in a
/// row spend the log budget of the slot, and the helper then ends at a good file. The reply has the text of the panic.
/// The same is true for a panic in each other thread of the pool. Control: the default output of a panic is two lines or
/// more.
#[test]
fn it_med_004_a_panic_of_rawler_writes_no_log() {
    for threads in [1, MAX_THREADS] {
        panic_with_no_log(threads);
    }
}

fn panic_with_no_log(threads: u8) {
    let (tx, rx) = std::sync::mpsc::channel();
    let sink = Box::new(move || {
        let tx = tx.clone();
        Box::new(move |l: &[u8]| tx.send(l.to_vec()).unwrap()) as Box<dyn FnMut(&[u8]) + Send>
    });
    let mut p = HelperProc::new(
        Path::new(BIN),
        &["--it-ping", "pool-panic"],
        Role::Image,
        sink,
    )
    .unwrap()
    .with_threads(threads);
    let fx = Fixtures::new().unwrap();
    let img = scene(96, 64, 0);
    // No colour has this number.
    let bad = Dng {
        img: &img,
        data: Data::Cfa,
        preview: None,
        orientation: 1,
        date: None,
        tags: vec![Tag(0x828e, 1, vec![99; 4])],
    };
    let f = file(&fx, &bad.build().0);
    let size = probe(&mut p, &f).unwrap().unwrap().size;
    let e = p.full(f.as_fd(), size).unwrap().unwrap_err();
    assert!(e.text.contains("CFA"), "{e:?}");
    if threads > 1 {
        // The error ended the helper. The first RAW file of the next one turns the output of a panic off.
        ok_full(&mut p, &file(&fx, &mef(&img, &[])), "good");
        p.request(Op::Ping, &[], vec![], DEADLINE).unwrap();
    }
    // The end of the slot ends the helper and its log reader.
    drop(p);
    let lines: Vec<_> = rx
        .iter()
        .map(|l| String::from_utf8_lossy(&l).into_owned())
        .collect();
    // The main process writes the line about the `Hello`.
    assert!(lines[0].starts_with("hello: "), "{lines:?}");
    // The log skips the second `Hello`, which is the same.
    assert_eq!(lines[1..], [""; 0]);
}

/// MED-004: damaged files of each format never crash the main process. The thumbnail, the probe and the full view of
/// each give a valid reply, `Corrupt`, `TooLarge`, or a dead helper. After each, the same slot makes a thumbnail of a
/// good file. `VERNICIA_FUZZ_INPUTS` sets the count of mutations for each format, and 100,000 is the run of MED-004. Zero bytes are always
/// `Corrupt`. A header that states a size over the caps is `TooLarge`. Control: the good file of each format gives
/// a thumbnail and its metadata.
#[test]
fn it_med_004_damaged_files() {
    let mutations = std::env::var("VERNICIA_FUZZ_INPUTS")
        .map_or(40, |n| n.parse().expect("VERNICIA_FUZZ_INPUTS is a count"));
    let fx = Fixtures::new().unwrap();
    let mut p = slot();
    let img = scene(96, 64, 0);
    let control = file(&fx, &encode(&img, ImageFormat::Png));
    let mut rng = Rng(0x5eed_f11e_5eed_f11e ^ fuzz_seed());
    let mut counts = std::collections::BTreeMap::new();
    for format in FORMATS {
        let good = encode(&img, format);
        ok_thumb(&mut p, &file(&fx, &good), 32, &format!("good {format:?}"));
        ok_probe(&mut p, &file(&fx, &good), &format!("good {format:?}"));
        let set = damaged(&good).map(|(n, b)| (n.to_owned(), b));
        let mutated = (0..mutations).map(|i| {
            let mut b = good.clone();
            for _ in 0..1 + rng.below(8) {
                let at = rng.below(b.len());
                b[at] = rng.below(256) as u8;
            }
            if rng.below(4) == 0 {
                b.truncate(rng.below(b.len()) + 1);
            }
            (format!("mutation {i}"), b)
        });
        for (name, bytes) in set.into_iter().chain(mutated) {
            let what = format!("{format:?} {name}");
            let path = fx.write("damaged", &bytes).unwrap();
            let f = File::open(&path).unwrap();
            let t = outcome(thumb(&mut p, &f, 32), &what);
            let info = probe(&mut p, &f);
            let size = info.as_ref().ok().and_then(|r| r.as_ref().ok());
            // A damaged header can state a size up to the caps: no buffer above 64 MiB here.
            let size = size
                .map(upright)
                .filter(|s| u64::from(s.width) * u64::from(s.height) <= 16 << 20);
            let m = outcome(info, &what);
            if let Some(size) = size {
                let v = outcome(p.full(f.as_fd(), size), &what);
                *counts.entry(("full", v)).or_insert(0) += 1;
            }
            // The first 12 bytes hold the format mark of each format (and `CR` of a CR2). A change can make a RAW mark in the
            // tags of a TIFF.
            let raw = is_tiff_raw(&mut std::io::Cursor::new(&bytes));
            if bytes.len() >= 12 && bytes[..12] == good[..12] && !raw {
                assert!(t != "unsupported" && m != "unsupported", "{what}");
            }
            if name == "empty" {
                assert_eq!((t, m), ("corrupt", "corrupt"), "{what}");
            }
            *counts.entry(("thumb", t)).or_insert(0) += 1;
            *counts.entry(("probe", m)).or_insert(0) += 1;
            ok_thumb(&mut p, &control, 32, &format!("control after {what}"));
        }
    }
    eprintln!("damaged file outcomes: {counts:?}");
    // The allocation limit and the caps end each request with a reply: no helper dies.
    let ended: usize = counts
        .iter()
        .filter(|((_, o), _)| *o == "helper ended")
        .map(|(_, n)| n)
        .sum();
    assert_eq!(ended, 0, "{counts:?}");
    let jpeg = encode(&img, ImageFormat::Jpeg);
    let bmp = encode(&img, ImageFormat::Bmp);
    let huge = [
        ("JPEG", jpeg_claiming(&jpeg, 65_000, 65_000)),
        ("BMP", bmp_claiming(&bmp, 30_000, 30_000)),
    ];
    for (name, bytes) in huge {
        let f = file(&fx, &bytes);
        assert_eq!(err_kind(thumb(&mut p, &f, 32)), ErrKind::TooLarge, "{name}");
        ok_thumb(&mut p, &control, 32, name);
    }
    // A header that states a size within the caps, over the real data.
    let f = file(&fx, &jpeg_claiming(&jpeg, 4000, 3000));
    let got = outcome(thumb(&mut p, &f, 32), "JPEG 4000 x 3000");
    eprintln!("JPEG that states 4000 x 3000: {got}");
    ok_thumb(&mut p, &control, 32, "after JPEG 4000 x 3000");
}

/// F1: a PNG whose iCCP profile inflates past the byte cap. The helper never inflates the profile: the thumbnail
/// and the probe come fast, and the helper stays alive. Control: the code before this change inflated the profile.
#[test]
fn it_med_004_png_iccp_bomb() {
    let fx = Fixtures::new().unwrap();
    let mut p = slot();
    let f = file(&fx, &png_with_iccp(1700 << 20));
    let start = std::time::Instant::now();
    let t = ok_thumb(&mut p, &f, 32, "iCCP thumb");
    let info = ok_probe(&mut p, &f, "iCCP probe");
    let took = start.elapsed();
    eprintln!("PNG with an iCCP of 1700 MiB: {took:?}");
    assert_eq!((t.size.width, t.size.height), (1, 1));
    assert_eq!(
        info.size,
        Size {
            width: 1,
            height: 1
        }
    );
    assert!(took < std::time::Duration::from_secs(5), "{took:?}");
}

/// F2: a GIF frame of 30000 x 30000 on a 1 x 1 screen. The allocation limit refuses the frame buffer: `TooLarge`,
/// fast, and a reply (no dead helper). Probe reads only the header (the 1 x 1 screen) and answers. Control: the
/// same file with a 1 x 1 frame gives a thumbnail.
#[test]
fn it_med_004_gif_frame_over_screen() {
    let fx = Fixtures::new().unwrap();
    let mut p = slot();
    ok_thumb(
        &mut p,
        &file(&fx, &gif_frame_over_screen(1, 1)),
        32,
        "1 x 1 frame",
    );
    for side in [30_000, 65_535] {
        let f = file(&fx, &gif_frame_over_screen(side, side));
        let start = std::time::Instant::now();
        assert_eq!(err_kind(thumb(&mut p, &f, 32)), ErrKind::TooLarge, "{side}");
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "{side}"
        );
        ok_probe(&mut p, &f, "probe");
    }
}

/// F3: six ASCII tags of 6 MiB that all point at one region of NULs. The probe answers in less than 1 second
/// with the fields dropped. Control: the old reader made one string for each NUL and took seconds or died.
#[test]
fn it_med_003_exif_ascii_amplification() {
    let fx = Fixtures::new().unwrap();
    let mut p = slot();
    let len = 6 << 20;
    let mut tail = b"Canon".to_vec();
    tail.resize(len as usize, 0);
    let ascii = |tag| TiffEntry::tail(tag, 2, len, 0);
    let tiff = tiff_1x1(
        &[],
        &[ascii(0x10f), ascii(0x110)],
        &[0x9003, 0x9004, 0x9011, 0xa434].map(ascii),
        &tail,
    );
    let f = file(&fx, &tiff);
    let start = std::time::Instant::now();
    let info = ok_probe(&mut p, &f, "amplification");
    let took = start.elapsed();
    eprintln!("probe with six ASCII fields of 6 MiB: {took:?}");
    assert!(took < std::time::Duration::from_secs(1), "{took:?}");
    assert_eq!(
        (info.make, info.model, info.lens, info.capture_time),
        (None, None, None, None)
    );
    // The helper is still the same process.
    let pid = p.pid();
    ok_probe(&mut p, &f, "again");
    assert_eq!(p.pid(), pid);
}

/// Probe and thumbnail take the orientation from one source. An orientation tag of type LONG: kamadak-exif reads
/// it, the `image` crate does not. The thumbnail stays unturned, so the probe says 1. Control: the code before this
/// change said 6 in the probe.
#[test]
fn it_med_002_probe_and_thumb_agree() {
    let fx = Fixtures::new().unwrap();
    let mut p = slot();
    let exif = Exif {
        orientation_long: Some(6),
        ..Exif::default()
    };
    let f = file(&fx, &jpeg_of(&quadrants(64, 32), 95, &exif));
    let t = ok_thumb(&mut p, &f, 64, "thumb");
    let info = ok_probe(&mut p, &f, "probe");
    assert_eq!((t.size.width, t.size.height), (64, 32));
    assert_eq!(info.orientation, 1);
    for o in 1..=8 {
        let exif = Exif {
            orientation: Some(o),
            ..Exif::default()
        };
        let f = file(&fx, &jpeg_of(&quadrants(64, 32), 95, &exif));
        assert_eq!(ok_probe(&mut p, &f, "probe").orientation, o as u8);
    }
}

/// A WebP whose EXIF chunk states a length of 0xffffffff. The orientation comes from the EXIF block of the helper,
/// which refuses a chunk past `MAX_EXIF_SCAN`: the thumbnail and the probe answer with no orientation, and the
/// helper stays alive. Control: the same WebP with a correct length and orientation 6 gives a turned thumbnail and
/// orientation 6 in the probe. The code before this change asked the decoder, which allocated 4 GiB and aborted.
#[test]
fn it_med_002_webp_exif_length() {
    let fx = Fixtures::new().unwrap();
    let mut p = slot();
    let img = quadrants(64, 32);
    let exif = exif_tiff(&Exif {
        orientation: Some(6),
        ..Exif::default()
    });
    let good = file(&fx, &webp_with_exif(&img, exif.len() as u32, &exif));
    let t = ok_thumb(&mut p, &good, 64, "good WebP");
    assert_eq!((t.size.width, t.size.height), (32, 64));
    assert_eq!(ok_probe(&mut p, &good, "good WebP").orientation, 6);
    let pid = p.pid();
    let bad = file(&fx, &webp_with_exif(&img, u32::MAX, &exif));
    let t = ok_thumb(&mut p, &bad, 64, "EXIF length 0xffffffff");
    assert_eq!((t.size.width, t.size.height), (64, 32));
    assert_eq!(
        ok_probe(&mut p, &bad, "EXIF length 0xffffffff").orientation,
        1
    );
    assert_eq!(p.pid(), pid);
}

/// The chunks of a 1 x 1 PNG, with `before` between the signature and IHDR and `after` between IHDR and IDAT.
fn png_with(before: &[u8], after: &[u8]) -> Vec<u8> {
    let mut png = png_bytes(1, 1);
    png.splice(33..33, after.iter().copied());
    png.splice(8..8, before.iter().copied());
    png
}

/// The pre-IDAT scan of a PNG stops after 4096 chunks: 100,000 pairs of an empty iCCP and an empty private chunk
/// are `Corrupt`, fast. A sparse file of 4 GiB with zeros after IHDR is `Corrupt` at the first chunk with a type of
/// zeros. Control: 2000 pairs (4001 chunks before IDAT) decode. The code before this change scanned each chunk and
/// walked the segment list from the start on each read, and took seconds or reached the deadline.
#[test]
fn it_med_004_png_chunk_flood() {
    let fx = Fixtures::new().unwrap();
    let mut p = slot();
    let pairs = |n: usize| {
        [png_chunk(b"iCCP", b""), png_chunk(b"prVt", b"")]
            .concat()
            .repeat(n)
    };
    ok_thumb(
        &mut p,
        &file(&fx, &png_with(&[], &pairs(2000))),
        32,
        "2000 pairs",
    );
    let flood = file(&fx, &png_with(&[], &pairs(100_000)));
    let sparse = fx.write("sparse", &png_bytes(1, 1)[..33]).unwrap();
    File::options()
        .write(true)
        .open(&sparse)
        .unwrap()
        .set_len(4 << 30)
        .unwrap();
    let sparse = File::open(sparse).unwrap();
    for (name, f) in [("100,000 pairs", &flood), ("sparse 4 GiB", &sparse)] {
        let start = std::time::Instant::now();
        assert_eq!(err_kind(thumb(&mut p, f, 32)), ErrKind::Corrupt, "{name}");
        assert_eq!(err_kind(probe(&mut p, f)), ErrKind::Corrupt, "{name}");
        let took = start.elapsed();
        eprintln!("PNG {name}: {took:?}");
        assert!(took < std::time::Duration::from_secs(2), "{name}: {took:?}");
    }
}

/// A PNG whose first chunk is not IHDR is `Corrupt`, also when the chunk is an iCCP that the helper hides from the
/// decoder. Control: the same iCCP after IHDR decodes. The code before this change hid the iCCP and decoded the
/// file.
#[test]
fn it_med_004_png_first_chunk_ihdr() {
    let fx = Fixtures::new().unwrap();
    let mut p = slot();
    let iccp = png_chunk(b"iCCP", b"");
    ok_thumb(
        &mut p,
        &file(&fx, &png_with(&[], &iccp)),
        32,
        "iCCP after IHDR",
    );
    let f = file(&fx, &png_with(&iccp, &[]));
    assert_eq!(err_kind(thumb(&mut p, &f, 32)), ErrKind::Corrupt);
    assert_eq!(err_kind(probe(&mut p, &f)), ErrKind::Corrupt);
}

/// A little-endian IFD of `(tag, type, count, value)` entries and the offset of the next IFD.
fn le_ifd(entries: &[(u16, u16, u32, u32)], next: u32) -> Vec<u8> {
    let mut out = (entries.len() as u16).to_le_bytes().to_vec();
    for &(tag, typ, count, value) in entries {
        out.extend(tag.to_le_bytes());
        out.extend(typ.to_le_bytes());
        out.extend(count.to_le_bytes());
        out.extend(value.to_le_bytes());
    }
    out.extend(next.to_le_bytes());
    out
}

/// An EXIF block whose IFD0 has Make (`Can`) and `pointers` Exif pointers. Pointer j gives a child IFD at
/// 12 j bytes after the first. The child IFDs overlap in one region of 12-byte steps: each has 65,535 entries of
/// type 0.
fn overlapping_ifds(pointers: u32) -> Vec<u8> {
    let first = 8 + 2 + 12 * (pointers + 1) + 4;
    let mut entries = vec![(0x10f, 2, 4, u32::from_le_bytes(*b"Can\0"))];
    entries.extend((0..pointers).map(|j| (0x8769, 4, 1, first + 12 * j)));
    let mut b = b"II*\0\x08\0\0\0".to_vec();
    b.extend(le_ifd(&entries, 0));
    for _ in 0..65_535 + pointers {
        b.extend(65_535u16.to_le_bytes());
        b.extend([0; 10]);
    }
    b.extend([0; 16]);
    b
}

/// 4096 Exif pointers into one region of overlapping IFDs with 65,535 entries each. kamadak-exif keeps about 49
/// bytes for each entry that it reads, so the full parse needs about 13 GB, and it aborts at an allocation of
/// 6 GiB. The entry budget of the EXIF walk refuses the block: the probe answers with no metadata, and the helper
/// stays alive. Control: a PNG with a normal
/// EXIF block gives its Make and GPS position. The code before this change aborted the helper.
#[test]
fn it_med_003_exif_entry_budget() {
    let fx = Fixtures::new().unwrap();
    let mut p = slot();
    let exif = exif_tiff(&Exif {
        make: Some("Canon".into()),
        gps: Some((25.0, 121.5)),
        ..Exif::default()
    });
    let good = ok_probe(
        &mut p,
        &file(&fx, &png_with(&[], &png_chunk(b"eXIf", &exif))),
        "normal EXIF",
    );
    assert_eq!(good.make.as_deref(), Some("Canon"));
    assert!(good.gps.is_some());
    let f = file(
        &fx,
        &png_with(&[], &png_chunk(b"eXIf", &overlapping_ifds(4096))),
    );
    let pid = p.pid();
    let info = ok_probe(&mut p, &f, "overlapping IFDs");
    assert_eq!((info.make, info.gps), (None, None));
    assert_eq!(p.pid(), pid);
}

/// An uncompressed RGB TIFF of `img` with Orientation `o`. With `ifd_last`, IFD0 comes after the pixels and after
/// zeros up to 9 MiB, so it is outside the first 8 MiB. Else IFD0 comes first and the zeros come last.
fn tiff_oriented(img: &image::RgbImage, o: u16, ifd_last: bool) -> Vec<u8> {
    const PAD: usize = 9 << 20;
    let (w, h) = img.dimensions();
    let pixels = img.as_raw();
    let n = 11u32;
    let ifd_len = 2 + 12 * n + 4;
    let (ifd_at, bits_at, pixel_at) = if ifd_last {
        let bits = 8 + pixels.len() as u32;
        (PAD as u32, bits, 8)
    } else {
        (8, 8 + ifd_len, 8 + ifd_len + 6)
    };
    let ifd = le_ifd(
        &[
            (256, 3, 1, w),
            (257, 3, 1, h),
            (258, 3, 3, bits_at),
            (259, 3, 1, 1),
            (262, 3, 1, 2),
            (273, 4, 1, pixel_at),
            (274, 3, 1, u32::from(o)),
            (277, 3, 1, 3),
            (278, 3, 1, h),
            (279, 4, 1, pixels.len() as u32),
            (284, 3, 1, 1),
        ],
        0,
    );
    assert_eq!(ifd.len() as u32, ifd_len);
    let mut b = b"II*\0".to_vec();
    b.extend(ifd_at.to_le_bytes());
    let bits: Vec<u8> = [8u16; 3].iter().flat_map(|v| v.to_le_bytes()).collect();
    if ifd_last {
        b.extend(pixels);
        b.extend(bits);
        b.resize(PAD, 0);
        b.extend(ifd);
    } else {
        b.extend(ifd);
        b.extend(bits);
        b.extend(pixels);
        b.resize(PAD, 0);
    }
    b
}

/// A TIFF whose IFD0 is after the first 8 MiB keeps its orientation: the helper reads IFD0 of a TIFF at its real
/// offset. The thumbnail is turned and the probe says 6. Control: the same TIFF with IFD0 first. The code before
/// this change read the orientation from the first 8 MiB only and said 1.
#[test]
fn it_med_002_tiff_ifd0_after_8_mib() {
    let fx = Fixtures::new().unwrap();
    let mut p = slot();
    let img = quadrants(64, 32);
    for (name, last) in [("IFD0 first", false), ("IFD0 after 8 MiB", true)] {
        let f = file(&fx, &tiff_oriented(&img, 6, last));
        let t = ok_thumb(&mut p, &f, 64, name);
        assert_eq!((t.size.width, t.size.height), (32, 64), "{name}");
        assert_eq!(top_corners(&t.img), [2, 0], "{name}");
        assert_eq!(ok_probe(&mut p, &f, name).orientation, 6, "{name}");
    }
}

/// MED-001: an uncompressed CMYK TIFF of 18 megapixels with 16 bits and one strip. The strip is larger than the limit
/// of the other formats leaves for it. The file is sparse.
#[test]
fn it_med_001_tiff_with_one_strip() {
    const SIDE: u32 = 4200;
    let entries = [
        (256, 4, 1, SIDE),
        (257, 4, 1, SIDE),
        (258, 3, 4, 8 + 2 + 9 * 12 + 4),
        (259, 3, 1, 1),
        (262, 3, 1, 5),
        (273, 4, 1, 4096),
        (277, 3, 1, 4),
        (278, 4, 1, SIDE),
        (279, 4, 1, SIDE * SIDE * 8),
    ];
    let mut b = [b"II*\0\x08\0\0\0".to_vec(), le_ifd(&entries, 0)].concat();
    b.extend([16, 0].repeat(4));
    let fx = Fixtures::new().unwrap();
    let path = fx.write("strip.tif", &b).unwrap();
    let file = File::options().write(true).open(&path).unwrap();
    file.set_len(4096 + u64::from(SIDE * SIDE * 8)).unwrap();
    let t = ok_thumb(&mut slot(), &File::open(&path).unwrap(), 32, "one strip");
    assert_eq!((t.size.width, t.size.height), (32, 32));
}

/// LIB-046: the burst identifier of a Samsung trailer at the end of a JPEG reaches the probe reply. A Panasonic
/// SequenceNumber gives the frame number. A value that the reply check would refuse (too long) is `None`, and the
/// other fields stay. A PNG and a TIFF with the same trailer have no burst identifier: only a JPEG gets the trailer
/// read. Control: the same JPEG with no trailer has no burst identifier.
#[test]
fn it_lib_046_burst_tags() {
    let fx = Fixtures::new().unwrap();
    let mut p = slot();
    let exif = Exif {
        make: Some("samsung".into()),
        maker_note: Some(vernicia_testkit::fixtures::panasonic_maker_note(4)),
        ..Exif::default()
    };
    let jpeg = jpeg_of(&quadrants(16, 16), 90, &exif);
    let trailer = |mut f: Vec<u8>, value: &[u8]| {
        f.extend(samsung_trailer(&[
            (0x0a01, b"Image_UTC_Data", b"1700000000000"),
            (0x09e0, b"Burst_Shot_Info", value),
        ]));
        f
    };
    let with = |value: &[u8]| trailer(jpeg.clone(), value);
    for format in [ImageFormat::Png, ImageFormat::Tiff] {
        let f = trailer(encode(&quadrants(16, 16), format), b"725734385");
        let info = ok_probe(&mut p, &file(&fx, &f), "trailer after another format");
        assert_eq!(info.burst_id, None, "{format:?}");
    }
    let info = ok_probe(&mut p, &file(&fx, &with(b"725734385")), "JPEG");
    assert_eq!(info.burst_id.as_deref(), Some("725734385"));
    assert_eq!(info.seq_no, Some(4));
    let info = ok_probe(&mut p, &file(&fx, &with(&[b'7'; 65])), "JPEG");
    assert_eq!(
        (info.burst_id, info.make.as_deref()),
        (None, Some("samsung"))
    );
    let info = ok_probe(&mut p, &file(&fx, &jpeg), "JPEG");
    assert_eq!(info.burst_id, None);
}

/// An MP4 file with a sound track only.
fn video_sound() -> Vec<u8> {
    let mut file = video_bytes(&VideoSpec::default());
    let at = file.windows(4).position(|w| w == b"vide").unwrap();
    file[at..at + 4].copy_from_slice(b"soun");
    file
}

/// MED-031: the values of a video come from its boxes, in the sandbox of the image role. A thumbnail and a full image are
/// `Unsupported`. A cut file is `Corrupt`, and pictures above the pixel limit are `TooLarge`.
#[test]
fn it_med_031_values_of_a_video() {
    let fx = Fixtures::new().unwrap();
    let mut p = slot();
    let mut spec = VideoSpec {
        brand: b"qt  ",
        turn: 90,
        utc: Some(1_744_464_030),
        codec: b"hvc1",
        apple: &[
            (
                "com.apple.quicktime.creationdate",
                "2025-04-12T15:20:30+0200",
            ),
            ("com.apple.quicktime.location.ISO6709", "+48.8577+002.2950/"),
        ],
        index_last: true,
        ..VideoSpec::default()
    };
    let good = video_bytes(&spec);
    let f = file(&fx, &good);
    let info = p.probe(f.as_fd()).unwrap().unwrap();
    assert_eq!((info.size.width, info.size.height), (1920, 1080));
    assert_eq!(info.orientation, 6);
    let time = CaptureTime {
        local: 1_744_471_230,
        offset: Some(120),
    };
    assert_eq!(info.capture_time, Some(time));
    let place = Gps {
        lat: 48.8577,
        lon: 2.295,
    };
    assert_eq!(info.gps, Some(place));
    let want = Video {
        duration_ms: Some(83_400),
        utc: Some(1_744_464_030),
        codec: Some("hvc1".into()),
    };
    assert_eq!(info.video, Some(want));
    assert_eq!(err_kind(thumb(&mut p, &f, 64)), ErrKind::Unsupported);
    let cut = file(&fx, &good[..good.len() / 2]);
    assert_eq!(err_kind(probe(&mut p, &cut)), ErrKind::Corrupt);
    spec.size = (60_000, 60_000);
    let large = file(&fx, &video_bytes(&spec));
    assert_eq!(err_kind(probe(&mut p, &large)), ErrKind::TooLarge);
}

/// IMP-050: the look at the first bytes that starts the adopt of a new library agrees with the probe of the helper: yes for
/// each format and for RAW files, no for a text, a PDF and a TIFF container with an unknown extension.
#[test]
fn the_look_at_a_new_library_agrees_with_the_probe() {
    use vernicia_core::import::looks_supported;
    let fx = Fixtures::new().unwrap();
    let mut p = slot();
    for f in FORMATS {
        let name = format!("a.{}", f.extensions_str()[0]);
        let file = file(&fx, &encode(&quadrants(64, 48), f));
        assert!(looks_supported(&file, name.as_ref()), "{name}");
        assert!(p.probe(file.as_fd()).unwrap().is_ok(), "{name}");
    }
    let (img, jpeg) = (
        quadrants(64, 48),
        jpeg_of(&quadrants(64, 48), 90, &Exif::default()),
    );
    let dng = raw_fixtures(&img, &jpeg, &jpeg).swap_remove(0).1;
    for (name, bytes) in [("a.dng", dng), ("a.MEF", mef(&img, &jpeg))] {
        let file = file(&fx, &bytes);
        assert!(looks_supported(&file, name.as_ref()), "{name}");
        assert!(p.probe(file.as_fd()).unwrap().is_ok(), "{name}");
    }
    // The brand counts, not the name. A build without the feature `heic` also knows the format of a HEIC file.
    for (name, bytes) in heif_files() {
        let file = file(&fx, &bytes);
        assert!(looks_supported(&file, "a.xyz".as_ref()), "{name}");
        match p.probe(file.as_fd()).unwrap() {
            Err(e) if !cfg!(feature = "heic") && name.ends_with(".heic") => {
                assert_eq!(e.kind, ErrKind::NoHeic, "{name}");
            }
            r => {
                let size = r.expect(name).size;
                let r = p.full(file.as_fd(), size).unwrap();
                assert!(r.is_ok(), "{name}: {:?}", r.err());
            }
        }
    }
    for brand in [b"isom", b"qt  ", b"3gp4"] {
        let spec = VideoSpec {
            brand,
            ..VideoSpec::default()
        };
        let file = file(&fx, &video_bytes(&spec));
        assert!(looks_supported(&file, "a".as_ref()), "{brand:?}");
        assert!(p.probe(file.as_fd()).unwrap().is_ok(), "{brand:?}");
    }
    let tiff = encode(&quadrants(64, 48), ImageFormat::Tiff);
    for (name, bytes) in [
        ("notes.txt", b"some notes".as_slice()),
        ("invoice.pdf", b"%PDF-1.7 "),
        ("a.xyz", &tiff),
        ("empty.jpg", b""),
    ] {
        assert!(!looks_supported(&file(&fx, bytes), name.as_ref()), "{name}");
    }
}
