//! The stored preview (VIEW-014, VIEW-023) through `HelperProc` and the real helper in its sandbox: the size, the kind of
//! file and the turn of the preview, and its difference from the full view. The samples of `VERNICIA_SAMPLES_RAW` and
//! `VERNICIA_SAMPLES_HEIF` run when the variables are set. The output names no sample file, only its number.

use image::{DynamicImage, ImageFormat, RgbImage, RgbaImage};
use std::fs::File;
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::time::Instant;
use vernicia_platform::helper::{HelperProc, viewer_threads};
use vernicia_proto::{ErrKind, Role, Size};
use vernicia_testkit::fixtures::{
    Exif, Fixtures, encode, jpeg_of, quadrants, samples_heif, samples_raw, scene,
};
use vernicia_testkit::raw::{Data, Dng};

fn slot() -> HelperProc {
    let sink = Box::new(|| Box::new(|_: &[u8]| {}) as Box<dyn FnMut(&[u8]) + Send>);
    let bin = Path::new(env!("CARGO_BIN_EXE_vernicia-helper"));
    HelperProc::new(bin, &[], Role::Image, sink).unwrap()
}

/// The preview of `f`, and the length of its JPEG. The bytes are a JPEG with no ICC profile.
fn preview(p: &mut HelperProc, f: &File, edge: u32) -> (RgbImage, usize) {
    let jpeg = p.stored_preview(f.as_fd(), edge).unwrap().unwrap();
    assert_eq!(image::guess_format(&jpeg).unwrap(), ImageFormat::Jpeg);
    assert!(!jpeg.windows(11).any(|w| w == b"ICC_PROFILE"));
    let img = image::load_from_memory(&jpeg).unwrap().into_rgb8();
    (img, jpeg.len())
}

fn full(p: &mut HelperProc, f: &File) -> RgbImage {
    let info = p.probe(f.as_fd()).unwrap().unwrap();
    let size = match info.orientation {
        5..=8 => Size {
            width: info.size.height,
            height: info.size.width,
        },
        _ => info.size,
    };
    let (size, px) = p.full(f.as_fd(), size).unwrap().unwrap();
    let img = RgbaImage::from_raw(size.width, size.height, px).unwrap();
    DynamicImage::from(img).into_rgb8()
}

/// The mean absolute difference in percent of the full range, both pictures scaled to the size that `b` has with the long
/// side `edge` (VIEW-023).
fn difference(a: &RgbImage, b: &RgbImage, edge: u32) -> f64 {
    let long = b.width().max(b.height());
    let side = |s: u32| (u64::from(s) * u64::from(edge.min(long)) / u64::from(long)) as u32;
    let (w, h) = (side(b.width()), side(b.height()));
    let small = |i: &RgbImage| image::imageops::thumbnail(i, w, h);
    let (a, b) = (small(a), small(b));
    let sum: u64 = (a.iter().zip(b.iter()))
        .map(|(a, b)| u64::from(a.abs_diff(*b)))
        .sum();
    sum as f64 / a.len() as f64 / 2.55
}

/// A picture with grain of four pixels, as a camera gives it. `scene` alone has another random value in each pixel. That is
/// more than a photo has: its difference is above the limit of VIEW-023.
fn photo(w: u32, h: u32) -> RgbImage {
    let small = scene(w / 4, h / 4, 1);
    image::imageops::resize(&small, w, h, image::imageops::FilterType::Triangle)
}

/// One file of each expensive kind. The long side of the photos is 5000.
fn kinds() -> Vec<(&'static str, Vec<u8>)> {
    let img = photo(5000, 3400);
    let dng = Dng {
        img: &photo(3000, 2000),
        data: Data::Linear,
        preview: None,
        orientation: 6,
        date: None,
        tags: vec![],
    };
    let exif = Exif {
        orientation: Some(6),
        ..Exif::default()
    };
    vec![
        ("jpeg", jpeg_of(&img, 92, &exif)),
        ("png", encode(&img, ImageFormat::Png)),
        ("webp", encode(&img, ImageFormat::WebP)),
        ("tiff", encode(&img, ImageFormat::Tiff)),
        ("dng", dng.build().0),
    ]
}

/// VIEW-014, VIEW-023: each kind gives a JPEG with the long side of the edge, turned as the full view, with less than one
/// percent of difference. Control: a picture with other brightness is above the limit.
#[test]
fn it_view_023_the_preview_looks_like_the_full_view() {
    let fx = Fixtures::new().unwrap();
    let mut p = slot();
    for (name, bytes) in kinds() {
        let f = File::open(fx.write(name, &bytes).unwrap()).unwrap();
        let t = Instant::now();
        let want = full(&mut p, &f);
        let time = t.elapsed().as_millis();
        let (got, _) = preview(&mut p, &f, 2560);
        assert_eq!(got.width().max(got.height()), 2560, "{name}");
        assert_eq!(got.width() < got.height(), want.width() < want.height());
        let d = difference(&got, &want, 1920);
        eprintln!("{name}: {d:.3} %, full decode {time} ms");
        assert!(d < 1.0, "{name}: {d} %");
        let mut other = got;
        other.iter_mut().for_each(|c| *c = c.saturating_add(8));
        assert!(difference(&other, &want, 1920) > 1.0, "{name}: control");
    }
}

/// VIEW-014: a preview is not larger than its photo.
#[test]
fn a_small_photo_is_not_made_larger() {
    let fx = Fixtures::new().unwrap();
    let bytes = encode(&quadrants(300, 200), ImageFormat::Tiff);
    let f = File::open(fx.write("small", &bytes).unwrap()).unwrap();
    assert_eq!(preview(&mut slot(), &f, 2560).0.dimensions(), (300, 200));
}

/// A JPEG holds no transparent pixel, so such a picture has no preview. Control: the same picture with an alpha channel
/// and no transparent pixel has one.
#[test]
fn a_transparent_picture_has_no_preview() {
    let fx = Fixtures::new().unwrap();
    let mut p = slot();
    let mut img = RgbaImage::from_pixel(40, 30, image::Rgba([9, 99, 199, 255]));
    for clear in [false, true] {
        if clear {
            img.get_pixel_mut(7, 7).0[3] = 254;
        }
        let path = fx.write("a", b"").unwrap();
        img.save_with_format(&path, ImageFormat::Png).unwrap();
        let got = p.stored_preview(File::open(&path).unwrap().as_fd(), 2560);
        let kind = got.unwrap().map(|_| ()).map_err(|e| e.kind);
        let want = if clear {
            Err(ErrKind::Unsupported)
        } else {
            Ok(())
        };
        assert_eq!(kind, want);
    }
}

fn files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let path = e.unwrap().path();
        match path.is_dir() {
            true => files(&path, out),
            false => out.push(path),
        }
    }
}

/// VIEW-014, VIEW-023 with the samples: the size of the preview on the disk, the times and the difference.
/// `VERNICIA_EDGE` gives another edge.
#[test]
#[ignore = "needs samples; run it in release"]
fn it_view_014_samples() {
    let mut all = vec![];
    let dirs = [samples_raw(), samples_heif()];
    dirs.iter().flatten().for_each(|d| files(d, &mut all));
    all.sort();
    let mut checked = 0;
    let mut p = slot();
    // As the viewer: more threads.
    let mut viewer = slot().with_threads(viewer_threads());
    let edge = std::env::var("VERNICIA_EDGE").map_or(3840, |e| e.parse().unwrap());
    for (i, path) in all.iter().enumerate() {
        let f = File::open(path).unwrap();
        let mut head = [0; 12];
        let video =
            rustix::io::pread(&f, &mut head, 0) == Ok(12) && vernicia_proto::is_video(&head);
        let Some(Ok(info)) = (!video).then(|| p.probe(f.as_fd()).unwrap()) else {
            continue;
        };
        let t = Instant::now();
        let Ok(jpeg) = p.stored_preview(f.as_fd(), edge).unwrap() else {
            eprintln!("{i}: no preview");
            continue;
        };
        let time = t.elapsed().as_millis();
        let t = Instant::now();
        let shown = p.decode_cached(&[&jpeg], edge, edge / 2 + 1).unwrap();
        let show = t.elapsed().as_millis();
        assert_eq!(shown.unwrap().len(), 1);
        let (got, len) = preview(&mut p, &f, edge);
        let t = Instant::now();
        let want = full(&mut viewer, &f);
        let whole = t.elapsed().as_millis();
        let d = difference(&got, &want, 2560);
        let mp = f64::from(info.size.width) * f64::from(info.size.height) / 1e6;
        eprintln!(
            "{i}: raw {}, {mp:.0} MP, preview {} KiB made in {time} ms, shown in {show} ms, full view in {whole} ms, difference {d:.3} %",
            info.raw,
            len / 1024
        );
        assert!(d < 1.0, "{i}: {d} %");
        checked += 1;
    }
    match checked {
        0 => eprintln!("it_view_014_samples: NOTHING WAS CHECKED, there are no samples"),
        n => eprintln!("it_view_014_samples: {n} samples checked"),
    }
}
