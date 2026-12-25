//! `Op::DecodeCached` through a real sandboxed helper: a cached thumbnail becomes RGBA8 pixels. The cache bytes are
//! hostile (B1), so a JPEG larger than the edge, a damaged JPEG and a JPEG with a false large size give an `Err`
//! reply and no crash.

use std::path::Path;
use std::time::{Duration, Instant};

use vernicia_platform::helper::{BatchReply, DecodedReply, HelperProc, ProcError};
use vernicia_proto::{ErrKind, Role, Size};
use vernicia_testkit::fixtures::{Exif, QUADRANT_COLOURS, damaged, jpeg_of, quadrants};

const BIN: &str = env!("CARGO_BIN_EXE_vernicia-helper");
const EDGE: u32 = 512;

fn slot() -> HelperProc {
    let log = Box::new(|| Box::new(|_: &[u8]| {}) as Box<dyn FnMut(&[u8]) + Send>);
    HelperProc::new(Path::new(BIN), &[], Role::Image, log).unwrap()
}

fn jpeg(w: u32, h: u32) -> Vec<u8> {
    jpeg_of(&quadrants(w, h), 95, &Exif::default())
}

/// One image in a batch.
fn decode(
    h: &mut HelperProc,
    bytes: &[u8],
    edge: u32,
    cover: u32,
) -> Result<DecodedReply, ProcError> {
    let r = h.decode_cached(&[bytes], edge, cover)?;
    Ok(r.map(|mut v| v.pop().expect("one image")))
}

/// The error kind of the `Err` reply. A `ProcError` (a crash, a bad reply) fails the test.
fn refused(h: &mut HelperProc, bytes: &[u8]) -> ErrKind {
    match decode(h, bytes, EDGE, EDGE) {
        Ok(Err(e)) => e.kind,
        Ok(Ok((size, _))) => panic!("decoded to {size:?}"),
        Err(e) => panic!("no Err reply: {e:?}"),
    }
}

/// A JPEG of 400 x 300 gives 400 x 300 RGBA8 pixels with the colours of the four quadrants. A JPEG of exactly the
/// edge fits too.
#[test]
fn a_cached_jpeg_becomes_rgba_pixels() {
    let mut h = slot();
    let (size, px) = decode(&mut h, &jpeg(400, 300), EDGE, EDGE)
        .unwrap()
        .unwrap();
    assert_eq!(
        size,
        Size {
            width: 400,
            height: 300
        }
    );
    assert_eq!(px.len(), 400 * 300 * 4);
    let at = |x: usize, y: usize| &px[(y * 400 + x) * 4..][..4];
    for (i, (x, y)) in [(50, 50), (350, 50), (50, 250), (350, 250)]
        .into_iter()
        .enumerate()
    {
        let p = at(x, y);
        let want = QUADRANT_COLOURS[i];
        for c in 0..3 {
            assert!(
                p[c].abs_diff(want[c]) < 16,
                "quadrant {i}: {p:?}, want {want:?}"
            );
        }
        assert_eq!(p[3], 255);
    }
    let (size, _) = decode(&mut h, &jpeg(EDGE, 10), EDGE, EDGE)
        .unwrap()
        .unwrap();
    assert_eq!(size.width, EDGE);
}

/// The helper makes the image smaller by the largest whole factor that keeps both sides at `cover` or more. The colours
/// stay. Control: a cover above half of the short side changes nothing.
#[test]
fn the_cover_gives_a_smaller_image() {
    let mut h = slot();
    let mut size = |w, height, cover| {
        let (s, px) = decode(&mut h, &jpeg(w, height), EDGE, cover)
            .unwrap()
            .unwrap();
        assert_eq!(px.len(), (s.width * s.height * 4) as usize);
        ((s.width, s.height), px)
    };
    let ((w, height), px) = size(400, 300, 150);
    assert_eq!((w, height), (200, 150));
    for (i, (x, y)) in [(25, 25), (175, 25), (25, 125), (175, 125)]
        .into_iter()
        .enumerate()
    {
        let p = &px[(y * 200 + x) * 4..][..4];
        let want = QUADRANT_COLOURS[i];
        assert!((0..3).all(|c| p[c].abs_diff(want[c]) < 16), "{p:?}");
        assert_eq!(p[3], 255);
    }
    assert_eq!(size(400, 300, 151).0, (400, 300));
    assert_eq!(size(401, 302, 100).0, (133, 100));
    assert_eq!(size(512, 20, 100).0, (512, 20));
    assert_eq!(size(40, 30, 0).0, (1, 1));
    // The sum of the largest square of pixels has room.
    let (one, px) = size(EDGE, EDGE, 0);
    assert_eq!(one, (1, 1));
    for c in 0..3 {
        let mean = QUADRANT_COLOURS
            .iter()
            .map(|q| u32::from(q[c]))
            .sum::<u32>()
            / 4;
        assert!(u32::from(px[c]).abs_diff(mean) < 16, "{px:?}, {mean}");
    }
}

/// A cached JPEG must have a thumbnail size: one pixel more than the edge is refused before the decode.
#[test]
fn a_jpeg_larger_than_the_edge_is_refused() {
    let mut h = slot();
    assert_eq!(refused(&mut h, &jpeg(EDGE + 1, 10)), ErrKind::TooLarge);
    assert_eq!(refused(&mut h, &jpeg(10, EDGE + 1)), ErrKind::TooLarge);
    // The next request gets a new helper and works.
    assert!(decode(&mut h, &jpeg(10, 10), EDGE, EDGE).unwrap().is_ok());
}

/// The damaged copies of the testkit and bytes that are not a JPEG give an `Err` reply, not a crash.
#[test]
fn a_damaged_jpeg_is_an_error_reply() {
    let mut h = slot();
    for (what, bytes) in damaged(&jpeg(300, 200)) {
        // An inverted byte in the entropy data can still decode: only the reply kind matters then.
        if let Err(e) = decode(&mut h, &bytes, EDGE, EDGE) {
            panic!("{what}: {e:?}");
        }
    }
    let truncated = &jpeg(300, 200)[..400];
    assert_eq!(refused(&mut h, truncated), ErrKind::Corrupt);
    assert_eq!(refused(&mut h, b"not a jpeg at all"), ErrKind::Corrupt);
}

/// A JPEG whose frame header says 60,000 x 60,000 pixels fails at once with `TooLarge`: the decoder does not
/// allocate the image. The helper then serves the next request.
#[test]
fn a_false_large_size_fails_before_the_allocation() {
    let mut bytes = jpeg(16, 16);
    let sof = bytes
        .windows(2)
        .position(|w| w == [0xff, 0xc0])
        .expect("a baseline frame header");
    // Marker (2), length (2), precision (1), height (2), width (2).
    bytes[sof + 5..sof + 9].copy_from_slice(&[0xea, 0x60, 0xea, 0x60]);
    let mut h = slot();
    let start = Instant::now();
    assert_eq!(refused(&mut h, &bytes), ErrKind::TooLarge);
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "{:?}",
        start.elapsed()
    );
    assert!(decode(&mut h, &jpeg(10, 10), EDGE, EDGE).unwrap().is_ok());
}

/// A cached JPEG longer than the output buffer of a `Thumb` request (`jpeg_buf_len`) is refused before the read,
/// also when its image is small. Control: the same JPEG with a shorter tail decodes.
#[test]
fn a_jpeg_longer_than_a_thumbnail_is_refused() {
    let max = usize::try_from(vernicia_proto::jpeg_buf_len(EDGE)).unwrap();
    let mut bytes = jpeg(10, 10);
    let mut h = slot();
    bytes.resize(max, 0);
    assert!(decode(&mut h, &bytes, EDGE, EDGE).unwrap().is_ok());
    bytes.push(0);
    assert_eq!(refused(&mut h, &bytes), ErrKind::TooLarge);
}

/// A helper never sees more than 256 images: after 255 single images, a batch of 32 goes to a new helper. Control: a
/// single image is the last one of the first helper.
#[test]
fn a_batch_above_the_limit_goes_to_a_new_helper() {
    let one = jpeg(40, 40);
    let after_255 = |n: usize| {
        let mut h = slot();
        decode(&mut h, &one, EDGE, EDGE).unwrap().unwrap();
        let first = h.pid().expect("a running helper");
        for _ in 1..255 {
            decode(&mut h, &one, EDGE, EDGE).unwrap().unwrap();
        }
        assert_eq!(h.pid(), Some(first), "255 images");
        let refs = vec![one.as_slice(); n];
        let got = h.decode_cached(&refs, EDGE, EDGE).unwrap().unwrap();
        assert_eq!(got.len(), n);
        (first, h.pid())
    };
    let (first, now) = after_255(32);
    assert!(now.is_some_and(|p| p != first), "{now:?}, first {first}");
    assert_eq!(after_255(1).1, None);
}

/// A batch gives each image in the order of the request. One bad image fails the batch, and the next batch works. A
/// helper ends after 256 images, not after 256 batches. More than 64 images are refused.
#[test]
fn a_batch_keeps_the_order() {
    let mut h = slot();
    let images: Vec<_> = (1..=8u32).map(|i| jpeg(i * 20, 100)).collect();
    let refs: Vec<&[u8]> = images.iter().map(Vec::as_slice).collect();
    let widths = |r: BatchReply| -> Vec<u32> { r.unwrap().iter().map(|i| i.0.width).collect() };
    let got = h.decode_cached(&refs, EDGE, EDGE).unwrap();
    assert_eq!(widths(got), [20, 40, 60, 80, 100, 120, 140, 160]);
    let first = h.pid().expect("a running helper");
    for _ in 0..30 {
        assert!(h.decode_cached(&refs, EDGE, EDGE).unwrap().is_ok());
    }
    assert_eq!(h.pid(), Some(first), "248 images");
    assert!(h.decode_cached(&refs, EDGE, EDGE).unwrap().is_ok());
    assert_eq!(h.pid(), None, "256 images");
    let mut bad = refs.clone();
    bad[3] = b"not a jpeg at all";
    let e = h.decode_cached(&bad, EDGE, EDGE).unwrap().unwrap_err();
    assert_eq!(e.kind, ErrKind::Corrupt);
    assert!(h.decode_cached(&refs, EDGE, EDGE).unwrap().is_ok());
    let many = vec![refs[0]; 65];
    assert!(matches!(
        h.decode_cached(&many, EDGE, EDGE),
        Err(ProcError::Usage(_))
    ));
}
