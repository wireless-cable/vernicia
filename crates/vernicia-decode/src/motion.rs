//! The video part of a motion photo in a JPEG: the XMP directory of the Google Container format and the box headers
//! of the MP4. Nothing here decodes the video. The file is hostile: each loop has a count cap, each number from the
//! file goes through checked arithmetic, and no allocation is larger than one JPEG segment and its UTF-8 repair.

use quick_xml::NsReader;
use quick_xml::events::{BytesStart, Event};
use quick_xml::name::{Namespace, ResolveResult};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom};

/// The XMP packet must end in the first `MAX_SCAN` bytes of the file.
pub const MAX_SCAN: u64 = 8 << 20;
/// The most JPEG segments before the end of the search. A fill byte (0xFF) before a marker counts as one.
pub const MAX_SEGMENTS: usize = 256;
/// The most items of the XMP directory.
pub const MAX_ITEMS: usize = 8;
/// The most MP4 boxes of the video at the top level.
pub const MAX_BOXES: usize = 64;
/// The latest time of the still image in the video, in microseconds: 10 minutes.
pub const MAX_STILL_US: u32 = 600_000_000;

/// The shortest `ftyp` box at the start of the video, and thus a lower limit of each part.
pub const MIN_LEN: u64 = 16;

const XMP_HEAD: &[u8; 29] = b"http://ns.adobe.com/xap/1.0/\0";
const CAMERA: &str = "http://ns.google.com/photos/1.0/camera/";
const ITEM: &str = "http://ns.google.com/photos/1.0/container/item/";

/// The result of [`motion`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Motion {
    /// The file has no motion mark that the reader can find.
    None,
    /// The video is the `len` bytes at `offset`, inside the file. `len` ends at the last MP4 box, so the Samsung
    /// trailer is not in it. `still_us` is the time of the still image in the video, when the file has a valid one.
    Part {
        offset: u64,
        len: u64,
        still_us: Option<u32>,
    },
    /// The file has the motion mark and no usable video, or a read of it failed. The text has no bytes of the file.
    Damaged(String),
}

/// Finds the video part of a JPEG of `size` bytes. A file of another format gives `None` after 2 bytes.
pub fn motion<R: Read + Seek>(r: &mut R, size: u64) -> Motion {
    let (packet, end) = match packet(r, size) {
        Ok(Some(p)) => p,
        Ok(None) => return Motion::None,
        Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Motion::None,
        Err(e) => return Motion::Damaged(format!("the file cannot be read: {e}")),
    };
    let xmp = Xmp::read(&String::from_utf8_lossy(&packet));
    if !xmp.marked {
        return Motion::None;
    }
    let part = xmp.back().and_then(|(back, own)| {
        let offset = size
            .checked_sub(back)
            .filter(|&o| o >= end)
            .ok_or("the byte range of the video is not inside the file")?;
        // No overflow: `own` is a part of `back`.
        Ok((offset, video_len(r, offset, offset + own)?))
    });
    match part {
        Ok((offset, len)) => Motion::Part {
            offset,
            len,
            still_us: xmp.still_us,
        },
        Err(text) => Motion::Damaged(text.to_owned()),
    }
}

/// Fills `buf` from the position `at`. A range that is not in the first `size` bytes is `UnexpectedEof`.
pub(crate) fn read_at<R: Read + Seek>(
    r: &mut R,
    size: u64,
    at: u64,
    buf: &mut [u8],
) -> io::Result<()> {
    if at
        .checked_add(buf.len() as u64)
        .is_none_or(|end| end > size)
    {
        return Err(ErrorKind::UnexpectedEof.into());
    }
    r.seek(SeekFrom::Start(at))?;
    r.read_exact(buf)
}

/// The first XMP packet before the image data of a JPEG, and the position after its segment.
fn packet<R: Read + Seek>(r: &mut R, size: u64) -> io::Result<Option<(Vec<u8>, u64)>> {
    let size = size.min(MAX_SCAN);
    let mut soi = [0; 2];
    read_at(r, size, 0, &mut soi)?;
    if soi != [0xff, 0xd8] {
        return Ok(None);
    }
    let mut at = 2;
    for _ in 0..MAX_SEGMENTS {
        let mut h = [0; 4];
        read_at(r, size, at, &mut h)?;
        match h[..2] {
            [0xff, 0xff] => {
                at += 1;
                continue;
            }
            // Start of scan, end of image, and the markers with no length field.
            [0xff, 0x00 | 0x01 | 0xd0..=0xda] => return Ok(None),
            [0xff, _] => {}
            _ => return Ok(None),
        }
        let len = u16::from_be_bytes([h[2], h[3]]);
        let end = at + 2 + u64::from(len);
        if let Some(n) = usize::from(len).checked_sub(2 + XMP_HEAD.len())
            && h[1] == 0xe1
        {
            let mut head = [0; XMP_HEAD.len()];
            read_at(r, size, at + 4, &mut head)?;
            if head == *XMP_HEAD {
                let mut packet = vec![0; n];
                read_at(r, size, end - n as u64, &mut packet)?;
                return Ok(Some((packet, end)));
            }
        }
        at = end;
    }
    Ok(None)
}

/// The values of the XMP packet that the reader needs.
#[derive(Default)]
struct Xmp {
    marked: bool,
    still_us: Option<u32>,
    items: usize,
    /// The bytes from the start of the video to the end of the file: the sizes of the video item and of each item
    /// after it. `None` before the video item.
    back: Option<u64>,
    /// The size of the video item alone, with its padding.
    own: u64,
    bad: Option<&'static str>,
}

impl Xmp {
    /// Reads the attributes of each element, up to the first XML error. The names match by namespace, not by
    /// prefix. The values stay as they are in the file, so a reference to an entity is never a number.
    fn read(text: &str) -> Self {
        let mut xmp = Self::default();
        let mut xml = NsReader::from_str(text);
        loop {
            let read = match xml.read_event() {
                Ok(Event::Start(e) | Event::Empty(e)) => xmp.element(&xml, &e),
                Ok(Event::Eof) => return xmp,
                Ok(_) => Ok(()),
                Err(e) => Err(e),
            };
            if read.is_err() {
                xmp.bad = Some("the XMP packet is not valid XML");
                return xmp;
            }
        }
    }

    fn element(&mut self, xml: &NsReader<&[u8]>, e: &BytesStart) -> quick_xml::Result<()> {
        let (mut item, mut mime, mut semantic) = (false, false, false);
        let (mut length, mut padding) = (None, Some(0));
        for a in e.attributes() {
            let a = a?;
            let (ResolveResult::Bound(Namespace(ns)), name) =
                xml.resolver().resolve_attribute(a.key)
            else {
                continue;
            };
            let value = a.value.as_ref();
            match (ns, name.as_ref()) {
                (CAMERA, "MotionPhoto") => self.marked |= value == "1",
                (CAMERA, "MotionPhotoPresentationTimestampUs") => {
                    self.still_us = number(value)
                        .and_then(|n| u32::try_from(n).ok())
                        .filter(|&n| n <= MAX_STILL_US);
                }
                (ITEM, name) => {
                    item = true;
                    match name {
                        "Mime" => mime = value == "video/mp4",
                        "Semantic" => semantic = value == "MotionPhoto",
                        "Length" => length = number(value),
                        "Padding" => padding = number(value),
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        if !item {
            return Ok(());
        }
        self.items += 1;
        if self.items > MAX_ITEMS {
            self.bad = Some("the XMP directory has too many items");
        }
        let size = length
            .zip(padding)
            .and_then(|(l, p): (u64, u64)| l.checked_add(p));
        if mime && semantic {
            self.own = size.unwrap_or(0);
            if self.back.replace(0).is_some() {
                self.bad = Some("the XMP directory has more than one video");
            }
        }
        if let Some(back) = self.back {
            self.back = size.and_then(|s| s.checked_add(back));
            if self.back.is_none() {
                self.bad = Some("the XMP directory has an item length that is not valid");
            }
        }
        Ok(())
    }

    /// `back` and `own`.
    fn back(&self) -> Result<(u64, u64), &'static str> {
        match (self.bad, self.back) {
            (Some(bad), _) => Err(bad),
            (None, back) => Ok((back.ok_or("the XMP directory has no video")?, self.own)),
        }
    }
}

/// A decimal number of 1 to 20 ASCII digits.
fn number(s: &str) -> Option<u64> {
    ((1..=20).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()))
        .then(|| s.parse().ok())?
}

/// The length of the MP4 at `start`: from its `ftyp` box to the end of the last box at the top level. The walk
/// stops at the first bytes that are not a box before `size`, the end of the video item. The item of a Samsung file
/// includes the trailer, and the walk stops there too. It reads only the box headers.
fn video_len<R: Read + Seek>(r: &mut R, start: u64, size: u64) -> Result<u64, &'static str> {
    let mut at = start;
    let mut index = false;
    for n in 0..=MAX_BOXES {
        let next = match next_box(r, at, size) {
            Ok(b) => b,
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => None,
            Err(_) => return Err("the video cannot be read"),
        };
        if n == 0 && !next.is_some_and(|(kind, end)| kind == *b"ftyp" && end - at >= MIN_LEN) {
            return Err("the video has no valid MP4 header");
        }
        let Some((kind, end)) = next else {
            return if index {
                Ok(at - start)
            } else {
                Err("the video has no complete index (moov box)")
            };
        };
        index |= kind == *b"moov";
        at = end;
    }
    Err("the video has too many MP4 boxes")
}

/// The type and the end of the box at `at`. `None` when the bytes are not a box that ends inside the file.
fn next_box<R: Read + Seek>(r: &mut R, at: u64, size: u64) -> io::Result<Option<([u8; 4], u64)>> {
    let b = any_box(r, at, size)?;
    Ok(
        b.filter(|b| b.kind.iter().all(|b| (0x20..0x7f).contains(b)))
            .map(|b| (b.kind, b.end)),
    )
}

/// An MP4 box: its type, the start of its content and its end.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Box4 {
    pub kind: [u8; 4],
    pub body: u64,
    pub end: u64,
}

/// The box at `at` with any type. `None` when it does not end before `size`.
pub(crate) fn any_box<R: Read + Seek>(r: &mut R, at: u64, size: u64) -> io::Result<Option<Box4>> {
    let mut h = [0; 8];
    read_at(r, size, at, &mut h)?;
    let [a, b, c, d, kind @ ..] = h;
    let (len, head) = match u32::from_be_bytes([a, b, c, d]) {
        0 => (size - at, 8),
        1 => {
            read_at(r, size, at + 8, &mut h)?;
            (u64::from_be_bytes(h), 16)
        }
        n => (u64::from(n), 8),
    };
    let end = at.checked_add(len).filter(|&e| len >= head && e <= size);
    Ok(end.map(|end| Box4 {
        kind,
        body: at + head,
        end,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use vernicia_testkit::fixtures::{
        Exif, jpeg_bytes, motion_jpeg, motion_xmp, mp4, samsung_trailer,
    };

    const STILL_US: &str = "1500000";
    const PRIMARY: (&str, &str, &str, &str) = ("image/jpeg", "Primary", "0", "0");

    /// A reader that counts the bytes that it gives.
    struct Counted<R>(R, u64);

    impl<R: Read> Read for Counted<R> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.0.read(buf)?;
            self.1 += n as u64;
            Ok(n)
        }
    }

    impl<R: Seek> Seek for Counted<R> {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            self.0.seek(to)
        }
    }

    /// The most bytes that one call can read: the JPEG marker, the headers of the segments, one packet and the
    /// headers of the boxes.
    const MAX_READ: u64 = 2 + 256 * (4 + 29) + 65_535 + 65 * 16;

    /// `motion` on `file`. Each call checks the bound of the read, the range of a part and the text of a damaged one.
    fn run(file: &[u8]) -> Motion {
        run_sized(file, file.len() as u64)
    }

    fn run_sized(file: &[u8], size: u64) -> Motion {
        let mut r = Counted(Cursor::new(file), 0);
        let m = motion(&mut r, size);
        assert!(r.1 <= MAX_READ, "{} bytes", r.1);
        match &m {
            Motion::Part {
                offset,
                len,
                still_us,
            } => {
                assert!(*offset > 0 && *len >= 16 && len.checked_add(*offset).unwrap() <= size);
                assert!(still_us.is_none_or(|t| t <= MAX_STILL_US));
            }
            Motion::Damaged(text) => assert!(text.len() <= 1024),
            Motion::None => {}
        }
        m
    }

    fn still() -> Vec<u8> {
        let exif = Exif {
            make: Some("samsung".into()),
            ..Exif::default()
        };
        jpeg_bytes(8, 8, &exif)
    }

    fn video() -> Vec<u8> {
        mp4(&[
            (b"ftyp", b"mp42\0\0\0\0isommp42"),
            (b"mdat", &[0x5a; 300]),
            (b"moov", &[0x11; 64]),
        ])
    }

    fn trailer() -> Vec<u8> {
        samsung_trailer(&[
            (0x0a30, b"MotionPhoto_Data", b"mpv3"),
            (0x0a01, b"Image_UTC_Data", b"1700000000000"),
        ])
    }

    /// The packet of a directory with one video of `length` bytes.
    fn xmp(length: &str) -> String {
        motion_xmp(
            &[PRIMARY, ("video/mp4", "MotionPhoto", length, "0")],
            STILL_US,
        )
    }

    /// The file with a correct length, and the offset of its video.
    fn file_with(video: &[u8], trailer: &[u8]) -> (Vec<u8>, u64) {
        let back = video.len() + trailer.len();
        let file = motion_jpeg(&still(), &xmp(&back.to_string()), video, trailer);
        let offset = (file.len() - back) as u64;
        (file, offset)
    }

    fn part(offset: u64, len: usize) -> Motion {
        Motion::Part {
            offset,
            len: len as u64,
            still_us: Some(1_500_000),
        }
    }

    /// The result for `packet` in a file with the video and no trailer.
    fn run_xmp(packet: &str) -> Motion {
        run(&motion_jpeg(&still(), packet, &video(), &[]))
    }

    /// The packet with the correct length for [`run_xmp`].
    fn good_xmp() -> String {
        xmp(&video().len().to_string())
    }

    #[track_caller]
    fn assert_part(m: &Motion) {
        assert!(matches!(m, Motion::Part { .. }), "{m:?}");
    }

    #[track_caller]
    fn assert_damaged(m: &Motion, text: &str) {
        assert!(
            matches!(m, Motion::Damaged(t) if t.contains(text)),
            "{m:?}, not {text:?}"
        );
    }

    /// A file with the structure of a Samsung phone: the item length covers the trailer, and the part does not.
    /// Controls: the same file with the mark 0, a JPEG with no packet, a PNG signature and an empty file.
    #[test]
    fn motion_photo_range() {
        let (file, offset) = file_with(&video(), &trailer());
        assert_eq!(run(&file), part(offset, video().len()));
        assert_eq!(file[offset as usize + 4..][..4], *b"ftyp");
        let unmarked = good_xmp().replace("MotionPhoto=\"1\"", "MotionPhoto=\"0\"");
        assert_eq!(run_xmp(&unmarked), Motion::None);
        assert_eq!(run(&still()), Motion::None);
        assert_eq!(run(b"\x89PNG\r\n\x1a\n"), Motion::None);
        assert_eq!(run(&[]), Motion::None);
    }

    /// A video that is cut at each length, with a directory that agrees with the cut length. Only the whole video is
    /// a part. Also a video with no `moov` box before a Samsung trailer.
    #[test]
    fn cut_off_video_is_damaged() {
        let v = video();
        for n in 0..v.len() {
            assert_damaged(&run(&file_with(&v[..n], &[]).0), "the video has no");
        }
        let (file, offset) = file_with(&v, &[]);
        assert_eq!(run(&file), part(offset, v.len()));
        let no_moov = &v[..v.len() - 72];
        assert_damaged(&run(&file_with(no_moov, &trailer()).0), "moov");
    }

    /// The good file cut at each length. No cut file is a part. A cut before the end of the packet is a normal photo,
    /// and each later cut is damaged.
    #[test]
    fn each_cut_of_a_good_file() {
        let (file, _) = file_with(&video(), &trailer());
        let (_, end) = packet(&mut Cursor::new(&file), file.len() as u64)
            .unwrap()
            .unwrap();
        for n in 0..file.len() {
            match run(&file[..n]) {
                Motion::None => assert!((n as u64) < end, "cut at {n}"),
                Motion::Damaged(_) => assert!(n as u64 >= end, "cut at {n}"),
                m @ Motion::Part { .. } => panic!("cut at {n}: {m:?}"),
            }
        }
        assert_part(&run(&file));
    }

    /// 20,000 copies of the good file with 1 to 4 changed bytes, from a fixed seed. Half of them change only the
    /// packet and the box headers. `run` checks each result. The copies give each of the three results.
    #[test]
    fn flipped_bytes() {
        let (file, offset) = file_with(&video(), &trailer());
        let len = file.len() as u64;
        let (packet, end) = packet(&mut Cursor::new(&file), len).unwrap().unwrap();
        let start = end - packet.len() as u64;
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = |n: u64| {
            // xorshift64
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let mut seen = [0; 3];
        for i in 0..20_000 {
            let mut f = file.clone();
            for _ in 0..=next(4) {
                let at = match i % 4 {
                    0 => start + next(packet.len() as u64),
                    1 => offset + next(40),
                    _ => next(len),
                };
                // Half of the new values are characters that have a meaning in XML.
                f[at as usize] = if next(2) == 0 {
                    b"<>/!?-[]&;\"'= :"[next(15) as usize]
                } else {
                    next(256) as u8
                };
            }
            seen[match run(&f) {
                Motion::None => 0,
                Motion::Part { .. } => 1,
                Motion::Damaged(_) => 2,
            }] += 1;
        }
        assert!(seen.iter().all(|&n| n > 100), "{seen:?}");
    }

    /// Lengths and paddings outside the file, near the limits of the integers, and with other characters.
    #[test]
    fn range_outside_the_file_is_damaged() {
        let v = video().len();
        let size = motion_jpeg(&still(), &good_xmp(), &video(), &[]).len();
        let range = "not inside the file";
        let number = "not valid";
        for (length, text) in [
            ((size + 1000).to_string(), range),
            (u32::MAX.to_string(), range),
            ((u64::from(u32::MAX) + 1).to_string(), range),
            (i64::MAX.to_string(), range),
            (u64::MAX.to_string(), range),
            ("18446744073709551616".into(), number),
            (format!("{v:021}"), number),
            ("-1".into(), number),
            (format!("+{v}"), number),
            (format!(" {v}"), number),
            ("".into(), number),
            ("0".into(), "no valid MP4 header"),
            ("1".into(), "no valid MP4 header"),
            ((v - 1).to_string(), "no valid MP4 header"),
        ] {
            assert_damaged(&run_xmp(&xmp(&length)), text);
        }
        assert_part(&run_xmp(&xmp(&format!("{v:020}"))));

        // The sum over the video and an item after it.
        let sum = |length: &str, padding: &str, after: &str| {
            let items = [
                PRIMARY,
                ("video/mp4", "MotionPhoto", length, padding),
                ("image/jpeg", "GainMap", after, "0"),
            ];
            run_xmp(&motion_xmp(&items, STILL_US))
        };
        let max = u64::MAX.to_string();
        let len = v.to_string();
        assert_damaged(&sum(&len, &max, "0"), number);
        assert_damaged(&sum(&len, "0", &max), number);
        assert_damaged(&sum(&max, &max, &max), number);
        assert_damaged(&sum(&len, "x", "0"), number);
        assert_part(&sum(&len, "0", "0"));
        // The video item with its padding ends before the last box of the video.
        assert_damaged(&sum(&(v - 8).to_string(), "3", "5"), "moov");
    }

    /// A second item after the video is not in the part, also when its bytes are MP4 boxes, and when the last box of
    /// the video goes to the end of the item (size 0). The padding of the video item can hold boxes of the video.
    #[test]
    fn the_part_ends_in_the_video_item() {
        let mut open = video();
        let moov = open.len() - 72;
        open[moov..moov + 4].fill(0);
        let second = mp4(&[(b"free", &[0; 24])]);
        for v in [video(), open] {
            let run = |length: usize, padding: usize| {
                let items = [
                    PRIMARY,
                    (
                        "video/mp4",
                        "MotionPhoto",
                        &length.to_string(),
                        &padding.to_string(),
                    ),
                    ("video/mp4", "Other", &second.len().to_string(), "0"),
                ];
                let file = motion_jpeg(&still(), &motion_xmp(&items, STILL_US), &v, &second);
                (run(&file), (file.len() - v.len() - second.len()) as u64)
            };
            for padding in [0, 8, 72] {
                let (m, offset) = run(v.len() - padding, padding);
                assert_eq!(m, part(offset, v.len()));
            }
        }
    }

    /// A `size` argument near the integer limits, larger than the reader. No result is a part.
    #[test]
    fn size_argument_near_the_limits() {
        let (file, _) = file_with(&video(), &[]);
        for size in [u64::from(u32::MAX), i64::MAX as u64, u64::MAX] {
            assert_damaged(&run_sized(&file, size), "no valid MP4 header");
        }
        for size in 0..4 {
            assert_eq!(run_sized(&file, size), Motion::None);
        }
    }

    /// The range starts inside the packet, where the bytes are a good MP4. Control: the MP4 right after the segment.
    #[test]
    fn range_into_the_header_is_damaged() {
        // A JPEG with no data after the segment: the video starts where the segment ends.
        let build = |back: usize, inside: &str| {
            let app1 = format!(
                "http://ns.adobe.com/xap/1.0/\0{}{inside}",
                xmp(&format!("{back:04}"))
            );
            let mut f = vec![0xff, 0xd8, 0xff, 0xe1];
            f.extend((app1.len() as u16 + 2).to_be_bytes());
            f.extend(app1.as_bytes());
            f.extend(video());
            f
        };
        let v = video().len();
        assert_part(&run(&build(v, "")));
        assert_damaged(&run(&build(v + 1, "")), "not inside the file");
        let ascii = "\0\0\0\x10ftypmp42\0\0\0\0\0\0\0\x08moov";
        let f = build(v + ascii.len(), ascii);
        assert_eq!(
            video_len(
                &mut Cursor::new(&f),
                (f.len() - v - ascii.len()) as u64,
                f.len() as u64
            ),
            Ok((ascii.len() + v) as u64)
        );
        assert_damaged(&run(&f), "not inside the file");
    }

    /// The sizes and the count of the MP4 boxes.
    #[test]
    fn box_sizes_are_bounded() {
        let on = |v: &[u8]| run(&file_with(v, &[]).0);
        let ftyp = mp4(&[(b"ftyp", &[0; 8])]);
        let moov = mp4(&[(b"moov", &[0; 8])]);
        let header = "no valid MP4 header";
        // A box with a 32-bit size, and one with a 64-bit size.
        let b32 = |n: u32, kind: &[u8; 4]| [&n.to_be_bytes()[..], kind, &[0; 8]].concat();
        let b64 = |n: u64, kind: &[u8; 4]| [&[0, 0, 0, 1], &kind[..], &n.to_be_bytes()].concat();

        assert_part(&on(&[&ftyp[..], &moov].concat()));
        assert_damaged(&on(&moov), header);
        assert_damaged(&on(&mp4(&[(b"ftyp", &[0; 7]), (b"moov", &[0; 8])])), header);
        for n in [2, 7, 15, 1000, u32::MAX - 1, u32::MAX] {
            assert_damaged(&on(&[b32(n, b"ftyp"), moov.clone()].concat()), header);
        }
        for n in [
            0,
            1,
            15,
            1000,
            u64::from(u32::MAX),
            i64::MAX as u64,
            u64::MAX - 1,
            u64::MAX,
        ] {
            assert_damaged(&on(&[b64(n, b"ftyp"), moov.clone()].concat()), header);
            let v = [ftyp.clone(), b64(n, b"mdat"), moov.clone()].concat();
            assert_damaged(&on(&v), "moov");
            assert_damaged(&on(&[ftyp.clone(), b64(n, b"moov")].concat()), "moov");
        }
        assert_part(&on(&[ftyp.clone(), b64(16, b"mdat"), moov.clone()].concat()));
        for n in [1, 2, 7, 17, u32::MAX] {
            assert_damaged(&on(&[ftyp.clone(), b32(n, b"moov")].concat()), "moov");
        }
        // Size 0 goes to the end of the file, so no box comes after it.
        assert_damaged(&on(&[b32(0, b"ftyp"), moov.clone()].concat()), "moov");
        assert_damaged(
            &on(&[ftyp.clone(), b32(0, b"mdat"), moov.clone()].concat()),
            "moov",
        );
        assert_part(&on(&[ftyp.clone(), b32(0, b"moov")].concat()));
        // A type that is not printable ASCII stops the walk.
        assert_damaged(&on(&[ftyp.clone(), b32(16, b"mo\x7fv")].concat()), "moov");

        let boxes =
            |n: usize| [ftyp.clone(), b64(16, b"free").repeat(n - 2), moov.clone()].concat();
        assert_part(&on(&boxes(MAX_BOXES)));
        assert_part(&run(&file_with(&boxes(MAX_BOXES), &trailer()).0));
        assert_damaged(&on(&boxes(MAX_BOXES + 1)), "too many MP4 boxes");
        assert_damaged(&on(&boxes(10_000)), "too many MP4 boxes");
    }

    /// Nested entities in a DOCTYPE. The length is a reference, so it is not a number. Control: the same packet with
    /// digits.
    #[test]
    fn xmp_entities_are_not_expanded() {
        let mut dtd = format!(
            "<!DOCTYPE x [<!ENTITY big \"{}\"><!ENTITY e0 \"0000000000\">",
            video().len()
        );
        for i in 1..30 {
            let refs = format!("&e{};", i - 1).repeat(10);
            dtd.push_str(&format!("<!ENTITY e{i} \"{refs}\">"));
        }
        dtd.push_str("]>");
        assert_damaged(&run_xmp(&format!("{dtd}{}", xmp("&big;"))), "not valid");
        assert_damaged(&run_xmp(&format!("{dtd}{}", xmp("&e29;"))), "not valid");
        assert_damaged(&run_xmp(&format!("{dtd}{}", xmp("&#49;"))), "not valid");
        assert_part(&run_xmp(&format!("{dtd}{}", good_xmp())));
        let text = good_xmp().replace("</rdf:Seq>", "&e29;</rdf:Seq>");
        assert_part(&run_xmp(&format!("{dtd}{text}")));
    }

    /// The URI of a name decides, not its prefix.
    #[test]
    fn xmp_namespaces_decide() {
        let good = good_xmp();
        assert_part(&run_xmp(
            &good.replace("GCamera:", "a:").replace(":GCamera=", ":a="),
        ));
        assert_part(&run_xmp(
            &good.replace("Item:", "b:").replace(":Item=", ":b="),
        ));
        assert_part(&run_xmp(&good.replace('"', "'")));
        let camera = good.replace("photos/1.0/camera/", "photos/1.0/other/");
        assert_eq!(run_xmp(&camera), Motion::None);
        let item = good.replace("container/item/", "container/other/");
        assert_damaged(&run_xmp(&item), "no video");
    }

    /// The count of the directory items, a second video, a directory with no video, and a video of another type.
    #[test]
    fn xmp_item_cap() {
        let len = video().len().to_string();
        let mp4 = ("video/mp4", "MotionPhoto", len.as_str(), "0");
        let run = |before: usize, last: &[(&str, &str, &str, &str)]| {
            let items = [&vec![PRIMARY; before][..], last].concat();
            run_xmp(&motion_xmp(&items, STILL_US))
        };
        assert_part(&run(MAX_ITEMS - 1, &[mp4]));
        assert_damaged(&run(MAX_ITEMS, &[mp4]), "too many items");
        assert_damaged(
            &run(1, &[mp4, ("video/mp4", "MotionPhoto", "0", "0")]),
            "more than one",
        );
        assert_damaged(&run(1, &[]), "no video");
        assert_damaged(
            &run(1, &[("video/avi", "MotionPhoto", &len, "0")]),
            "no video",
        );
        assert_damaged(&run(1, &[("video/mp4", "Other", &len, "0")]), "no video");
    }

    /// Packets with a large nest, attribute, attribute count or namespace count, up to the size of one segment, and
    /// packets that are not well-formed.
    #[test]
    fn deep_and_long_xmp() {
        let good = good_xmp();
        let room = 65_533 - XMP_HEAD.len() - good.len();
        let nest = format!("{}{good}{}", "<a>".repeat(8_000), "</a>".repeat(8_000));
        assert_part(&run_xmp(&nest));
        assert_part(&run_xmp(&format!("{}{good}", "<a>".repeat(room / 3))));
        assert_part(&run_xmp(&format!(
            "<a b=\"{}\"/>{good}",
            "x".repeat(room - 9)
        )));
        let many = |f: &dyn Fn(usize) -> String, n| {
            let attrs: String = (0..n).map(f).collect();
            format!("<a{attrs}/>{good}")
        };
        assert_part(&run_xmp(&many(&|i| format!(" a{i:x}=\"\""), room / 9)));
        assert_part(&run_xmp(&many(&|i| format!(" xmlns:n{i}=\"u\""), 100)));
        // More namespaces than the XML reader keeps. The packet is not read up to the mark.
        assert_eq!(
            run_xmp(&many(&|i| format!(" xmlns:n{i}=\"u\""), 200)),
            Motion::None
        );

        // An error after the mark gives a damaged part, and one before the mark gives none.
        for bad in [
            "</b>",
            "<!-->",
            "<!--->",
            "<?>",
            "<a b>",
            "<a b=\"1\" b=\"1\"/>",
            "<![CDATA[",
            "<",
        ] {
            let after = good.replace("</rdf:Description>", &format!("{bad}</rdf:Description>"));
            assert_damaged(&run_xmp(&after), "not valid XML");
            assert_eq!(run_xmp(&format!("{bad}{good}")), Motion::None, "{bad}");
        }
        // Bytes that are not UTF-8 in another value do no harm.
        let mut file = motion_jpeg(&still(), &format!("<a b=\"~\"/>{good}"), &video(), &[]);
        let at = file.windows(3).position(|w| w == b"\"~\"").unwrap();
        file[at + 1] = 0xff;
        assert_part(&run(&file));
    }

    /// The search for the packet: the segment cap, the byte cap, the fill bytes, a packet after the start of scan, a
    /// second packet, and an extended packet.
    #[test]
    fn packet_scan_is_bounded() {
        // `count` segments of `len` bytes (with the marker) before the good file.
        let pad = |count: usize, len: usize| {
            let (file, _) = file_with(&video(), &[]);
            let mut seg = vec![0; len];
            seg[..2].copy_from_slice(&[0xff, 0xe5]);
            seg[2..4].copy_from_slice(&((len - 2) as u16).to_be_bytes());
            [&file[..2], &seg.repeat(count), &file[2..]].concat()
        };
        // The packet is in the segment after APP0 and the EXIF segment.
        assert_part(&run(&pad(MAX_SEGMENTS - 3, 4)));
        assert_eq!(run(&pad(MAX_SEGMENTS - 2, 4)), Motion::None);
        assert_part(&run(&pad(127, 65_537)));
        assert_eq!(run(&pad(128, 65_537)), Motion::None);

        let (file, _) = file_with(&video(), &[]);
        let fill = |n| run(&[&file[..2], &vec![0xff; n], &file[2..]].concat());
        assert_part(&fill(MAX_SEGMENTS - 3));
        assert_eq!(fill(MAX_SEGMENTS - 2), Motion::None);
        assert_eq!(fill(100_000), Motion::None);

        let sos = [&file[..2], &[0xff, 0xda, 0, 2], &file[2..]].concat();
        assert_eq!(run(&sos), Motion::None);
        let short = [&file[..2], &[0xff, 0xe1, 0, 1], &file[2..]].concat();
        assert_eq!(run(&short), Motion::None);

        // `motion_jpeg` adds each packet after the packets that the file has.
        let first = motion_jpeg(&still(), "<a/>", &[], &[]);
        assert_eq!(
            run(&motion_jpeg(&first, &good_xmp(), &video(), &[])),
            Motion::None
        );
        let mut extended = file.clone();
        let at = file.windows(29).position(|w| w == XMP_HEAD).unwrap();
        extended[at..at + 29].copy_from_slice(b"http://ns.adobe.com/xmp/exten");
        assert_eq!(run(&extended), Motion::None);
    }

    /// A time that is not valid gives a part with no time.
    #[test]
    fn still_time_values() {
        let len = video().len().to_string();
        let time = |t: &str| {
            let items = [PRIMARY, ("video/mp4", "MotionPhoto", len.as_str(), "0")];
            match run_xmp(&motion_xmp(&items, t)) {
                Motion::Part { still_us, .. } => still_us,
                m => panic!("{t}: {m:?}"),
            }
        };
        assert_eq!(time("0"), Some(0));
        assert_eq!(time("600000000"), Some(MAX_STILL_US));
        for t in [
            "600000001",
            "4294967296",
            "18446744073709551616",
            "-1",
            "x",
            "",
            "1.5",
        ] {
            assert_eq!(time(t), None, "{t}");
        }
    }

    /// A read error of the system is not "no video": the report must have a line.
    #[test]
    fn a_read_error_is_damaged() {
        struct Broken(Cursor<Vec<u8>>, u64);
        impl Read for Broken {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.0.position() >= self.1 {
                    return Err(io::Error::other("broken"));
                }
                self.0.read(buf)
            }
        }
        impl Seek for Broken {
            fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
                self.0.seek(to)
            }
        }
        let (file, offset) = file_with(&video(), &[]);
        let size = file.len() as u64;
        let run = |from| motion(&mut Broken(Cursor::new(file.clone()), from), size);
        assert_damaged(&run(0), "cannot be read");
        assert_damaged(&run(offset), "cannot be read");
        assert_part(&run(size));
    }
}
