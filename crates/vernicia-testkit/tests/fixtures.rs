//! The fixture maker and the sample skip helpers. Each bad file has a good file as its control: the decoder that
//! refuses the bad file decodes the good file.

use image::{ImageDecoder, ImageReader, metadata::Orientation};
use std::path::Path;
use std::process::Command;
use vernicia_testkit::fixtures::{Exif, Fixtures, LYING_SIZE, non_utf8_name, samples, samples_raw};

fn decode(path: &Path) -> image::ImageResult<image::DynamicImage> {
    ImageReader::open(path)?.with_guessed_format()?.decode()
}

#[test]
fn png_and_jpeg_decode() {
    let fx = Fixtures::new().unwrap();
    let png = decode(&fx.png("a.png", 40, 30).unwrap()).unwrap();
    assert_eq!((png.width(), png.height()), (40, 30));
    let jpeg = decode(&fx.jpeg("a.jpg", 33, 17, &Exif::default()).unwrap()).unwrap();
    assert_eq!((jpeg.width(), jpeg.height()), (33, 17));
}

#[test]
fn bad_files_fail_to_decode() {
    let fx = Fixtures::new().unwrap();
    assert!(decode(&fx.truncated_jpeg("t.jpg").unwrap()).is_err());
    assert!(decode(&fx.empty("e.jpg").unwrap()).is_err());
    let lying = fx.lying_png("l.png").unwrap();
    // The header reads as valid and gives the false size. The pixel data is too short.
    let header = ImageReader::open(&lying)
        .unwrap()
        .into_dimensions()
        .unwrap();
    assert_eq!(header, (LYING_SIZE, LYING_SIZE));
    assert!(decode(&lying).is_err());
}

#[test]
fn jpeg_exif_fields() {
    let fx = Fixtures::new().unwrap();
    let exif = Exif {
        date: Some("2024:05:01 12:30:00".into()),
        gps: Some((25.0375, -121.5625)),
        orientation: Some(6),
        ..Exif::default()
    };
    let path = fx.jpeg("exif.jpg", 20, 10, &exif).unwrap();
    let file = std::fs::File::open(&path).unwrap();
    let data = exif::Reader::new()
        .read_from_container(&mut std::io::BufReader::new(file))
        .unwrap();
    let get = |tag| {
        data.get_field(tag, exif::In::PRIMARY)
            .unwrap_or_else(|| panic!("no {tag}"))
            .display_value()
            .to_string()
    };
    assert_eq!(get(exif::Tag::DateTimeOriginal), "2024-05-01 12:30:00");
    assert_eq!(get(exif::Tag::GPSLatitudeRef), "N");
    assert_eq!(get(exif::Tag::GPSLongitudeRef), "W");
    // 25.0375 = 25 deg 2 min 15 s. 121.5625 = 121 deg 33 min 45 s.
    assert_eq!(get(exif::Tag::GPSLatitude), "25 deg 2 min 15 sec");
    assert_eq!(get(exif::Tag::GPSLongitude), "121 deg 33 min 45 sec");
    // A second reader for the orientation: the JPEG decoder of the image crate.
    let mut dec = ImageReader::open(&path).unwrap().into_decoder().unwrap();
    assert_eq!(dec.orientation().unwrap(), Orientation::Rotate90);

    // The control: a JPEG with no EXIF has no orientation and no EXIF block.
    let plain = fx.jpeg("plain.jpg", 20, 10, &Exif::default()).unwrap();
    let mut dec = ImageReader::open(&plain).unwrap().into_decoder().unwrap();
    assert_eq!(dec.orientation().unwrap(), Orientation::NoTransforms);
    let file = std::fs::File::open(&plain).unwrap();
    assert!(
        exif::Reader::new()
            .read_from_container(&mut std::io::BufReader::new(file))
            .is_err()
    );
}

#[test]
fn non_utf8_name_is_written() {
    let fx = Fixtures::new().unwrap();
    let path = fx.non_utf8_jpeg().unwrap();
    assert_eq!(path.file_name(), Some(non_utf8_name()));
    assert!(path.to_str().is_none());
    assert!(decode(&path).is_ok());
}

#[test]
fn folder_is_private_and_removed() {
    let fx = Fixtures::new().unwrap();
    let other = Fixtures::new().unwrap();
    assert_ne!(fx.dir(), other.dir());
    assert!(fx.dir().starts_with(std::env::temp_dir()));
    let dir = fx.dir().to_owned();
    fx.png("a.png", 1, 1).unwrap();
    assert!(dir.join("a.png").exists());
    drop(fx);
    assert!(!dir.exists());
}

/// Runs `sample_probe` in a child with `var` set to `value` or removed.
fn probe(var: &str, value: Option<&str>) -> (String, String) {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "sample_probe", "--nocapture", "--test-threads=1"]);
    cmd.env_remove("VERNICIA_SAMPLES")
        .env_remove("VERNICIA_SAMPLES_RAW");
    if let Some(value) = value {
        cmd.env(var, value);
    }
    let out = cmd.output().unwrap();
    assert!(out.status.success());
    let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    (text(&out.stdout), text(&out.stderr))
}

/// Prints what the helpers give. It reads no folder.
#[test]
fn sample_probe() {
    println!("samples={:?}", samples());
    println!("samples_raw={:?}", samples_raw());
}

#[test]
fn samples_skip_when_unset() {
    let (out, err) = probe("VERNICIA_SAMPLES_RAW", None);
    assert!(
        out.contains("samples=None") && out.contains("samples_raw=None"),
        "{out}"
    );
    assert!(
        err.contains("SKIP: VERNICIA_SAMPLES_RAW is not set"),
        "{err}"
    );
    assert!(err.contains("SKIP: VERNICIA_SAMPLES is not set"), "{err}");
    // The control: with the variable set, the helper gives the folder and prints no SKIP for it.
    let (out, err) = probe("VERNICIA_SAMPLES_RAW", Some("/nonexistent/raw"));
    assert!(
        out.contains("samples_raw=Some(\"/nonexistent/raw\")"),
        "{out}"
    );
    assert!(!err.contains("SKIP: VERNICIA_SAMPLES_RAW"), "{err}");
}
