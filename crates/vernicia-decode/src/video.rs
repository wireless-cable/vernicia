//! The metadata of an MP4, MOV or 3GP video (MED-031), from its boxes. Nothing here decodes a picture or a sound.
//!
//! The file is hostile. The walk goes only down fixed paths of box types, so its depth is fixed. All boxes of a file
//! together have a budget, each number from the file goes through checked arithmetic, and a box must end inside its
//! parent. The reader jumps over each box that it does not need, so an index at the end of a file of many GB costs
//! some reads of 8 to 16 bytes. No read is larger than [`MAX_VALUE`].

use std::io::{self, ErrorKind, Read, Seek};
use std::ops::ControlFlow::{self, Break, Continue};

use exif::DateTime;

use crate::meta::{Capture, unix_seconds};
use crate::motion::{Box4, any_box, read_at};

/// The most boxes that the reader looks at in one file.
pub const MAX_BOXES: usize = 4096;
/// The most bytes of one value: a text, or the list of the names of the metadata.
pub const MAX_VALUE: u64 = 16 << 10;
/// The seconds from the start of 1904, where the times of MP4 start, to the start of 1970.
const FROM_1904: i64 = 2_082_844_800;
/// 1990-01-01. The formats are younger, so an earlier time in a header is a clock that was not set.
const FIRST_TIME: i64 = 631_152_000;

/// The values that the file has. A value that is not valid is `None`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Video {
    /// The size of the pictures before the turn, in pixels.
    pub size: (u32, u32),
    /// The turn as an EXIF orientation: 1, 3, 6 or 8.
    pub orientation: u8,
    pub duration_ms: Option<u64>,
    /// The date of the metadata, which has its own offset from UTC.
    pub capture: Option<Capture>,
    /// The time of the file header in seconds since 1970. By the standard it is UTC.
    pub utc: Option<i64>,
    /// Latitude and longitude in degrees, in range. 0, 0 is "no fix" and is `None`.
    pub gps: Option<(f64, f64)>,
    /// The four letters of the video format.
    pub codec: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The boxes are good, and no track has pictures.
    NoVideo,
    /// The text has no bytes of the file.
    Corrupt(&'static str),
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Self::Corrupt(match e.kind() {
            ErrorKind::UnexpectedEof => "a box of the video is too short",
            _ => "the video cannot be read",
        })
    }
}

/// Reads the values of the video `r` of `size` bytes.
pub fn video<R: Read + Seek>(r: &mut R, size: u64) -> Result<Video, Error> {
    let mut w = Walk {
        r,
        left: MAX_BOXES,
        out: Video {
            orientation: 1,
            ..Video::default()
        },
        found: Found::default(),
    };
    let file = Box4 {
        kind: *b"file",
        body: 0,
        end: size,
    };
    let mut index = false;
    w.each(file, |w, b| {
        match &b.kind {
            b"moov" if !index => {
                index = true;
                w.moov(b)?;
                // Only a video in fragments has more to read: its length can be in the list of the fragments.
                if !w.found.fragments || w.found.fragments_ms.is_some() {
                    return Ok(Break(()));
                }
            }
            b"sidx" => {
                w.found.list_ms = w.sidx(b, size).ok().flatten();
                return Ok(if index { Break(()) } else { Continue(()) });
            }
            b"moof" if index => return Ok(Break(())),
            _ => {}
        }
        Ok(Continue(()))
    })?;
    if !index {
        return Err(Error::Corrupt("the video has no complete index (moov box)"));
    }
    let Found {
        track,
        fragments,
        header_ms,
        fragments_ms,
        list_ms,
        media_ms,
    } = w.found;
    if !track {
        return Err(Error::NoVideo);
    }
    if w.out.size.0 == 0 || w.out.size.1 == 0 {
        return Err(Error::Corrupt("the video has no picture size"));
    }
    // The header of a video in fragments has the length of its first part only.
    w.out.duration_ms = match fragments {
        true => fragments_ms.or(list_ms),
        false => header_ms.or(media_ms),
    };
    Ok(w.out)
}

/// What the walk found, and the places where a length can be.
#[derive(Default)]
struct Found {
    /// A track with pictures.
    track: bool,
    /// The file has an `mvex` box.
    fragments: bool,
    /// `mvhd`.
    header_ms: Option<u64>,
    /// `mehd`.
    fragments_ms: Option<u64>,
    /// `sidx`.
    list_ms: Option<u64>,
    /// `mdhd` of the track with pictures.
    media_ms: Option<u64>,
}

struct Walk<'a, R> {
    r: &'a mut R,
    /// The boxes that the walk can still look at.
    left: usize,
    out: Video,
    found: Found,
}

type Step = Result<ControlFlow<()>, Error>;

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([b[at], b[at + 1]])
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from(u32_at(b, at)) << 32 | u64::from(u32_at(b, at + 4))
}

/// `units` of `1 / scale` seconds in milliseconds.
fn ms(units: u64, scale: u32) -> Option<u64> {
    let ms = (u128::from(units) * 1000).checked_div(scale.into())?;
    u64::try_from(ms).ok().filter(|&ms| ms > 0)
}

impl<R: Read + Seek> Walk<'_, R> {
    /// Calls `f` for each box in `parent`, up to the first bytes that are not a box. Some files end a box with 4 zeros.
    fn each(
        &mut self,
        parent: Box4,
        mut f: impl FnMut(&mut Self, Box4) -> Step,
    ) -> Result<(), Error> {
        let mut at = parent.body;
        while at < parent.end {
            let b = match any_box(self.r, at, parent.end) {
                Ok(Some(b)) => b,
                Ok(None) => return Ok(()),
                Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(()),
                Err(e) => return Err(e.into()),
            };
            self.left =
                (self.left.checked_sub(1)).ok_or(Error::Corrupt("the video has too many boxes"))?;
            if f(self, b)?.is_break() {
                return Ok(());
            }
            at = b.end;
        }
        Ok(())
    }

    /// The first `N` bytes of the content of `b`.
    fn head<const N: usize>(&mut self, b: Box4) -> Result<[u8; N], Error> {
        let mut out = [0; N];
        read_at(self.r, b.end, b.body, &mut out)?;
        Ok(out)
    }

    /// The content of `b` after `skip` bytes, `None` when it is longer than [`MAX_VALUE`].
    fn value(&mut self, b: Box4, skip: u64) -> Result<Option<Vec<u8>>, Error> {
        let len = (b.end - b.body).saturating_sub(skip);
        if len > MAX_VALUE {
            return Ok(None);
        }
        let mut out = vec![0; len as usize];
        read_at(self.r, b.end, b.body + skip, &mut out)?;
        Ok(Some(out))
    }

    /// The time, the scale and the length of `mvhd` or `mdhd`. The two have the same start, in two versions. A length
    /// with all bits set is not known.
    fn times(&mut self, b: Box4) -> Result<(u64, u32, Option<u64>), Error> {
        let h: [u8; 20] = self.head(b)?;
        let (time, scale, units) = if h[0] == 1 {
            let h: [u8; 32] = self.head(b)?;
            let units = u64_at(&h, 24);
            (
                u64_at(&h, 4),
                u32_at(&h, 20),
                (units != u64::MAX).then_some(units),
            )
        } else {
            let units = u32_at(&h, 16);
            let known = (units != u32::MAX).then_some(units.into());
            (u32_at(&h, 4).into(), u32_at(&h, 12), known)
        };
        Ok((time, scale, units.and_then(|u| ms(u, scale))))
    }

    fn moov(&mut self, moov: Box4) -> Result<(), Error> {
        let mut scale = 0;
        // `mvex` can come before `mvhd` has given the scale.
        let mut fragments = None;
        self.each(moov, |w, b| {
            match &b.kind {
                b"mvhd" => {
                    let (time, s, ms) = w.times(b)?;
                    scale = s;
                    w.found.header_ms = ms;
                    w.out.utc = header_time(time);
                }
                b"trak" => w.trak(b)?,
                b"mvex" => {
                    w.found.fragments = true;
                    w.each(b, |w, b| {
                        if b.kind == *b"mehd" {
                            let h: [u8; 8] = w.head(b)?;
                            fragments = Some(match h[0] {
                                1 => u64_at(&w.head::<12>(b)?, 4),
                                _ => u32_at(&h, 4).into(),
                            });
                        }
                        Ok(Continue(()))
                    })?;
                }
                // Damaged metadata does not cost the video.
                b"udta" => drop(w.udta(b)),
                b"meta" => drop(w.meta(b)),
                _ => {}
            }
            Ok(Continue(()))
        })?;
        self.found.fragments_ms = fragments.and_then(|units| ms(units, scale));
        Ok(())
    }

    /// The first track with pictures gives the size, the turn and the format.
    fn trak(&mut self, trak: Box4) -> Result<(), Error> {
        if self.found.track {
            return Ok(());
        }
        let (mut shown, mut turn, mut media, mut stored) = ((0, 0), 1, None, None);
        let mut pictures = false;
        self.each(trak, |w, b| {
            match &b.kind {
                b"tkhd" => {
                    let version: [u8; 1] = w.head(b)?;
                    // Version 1 has three values of 8 bytes in place of 4.
                    let (matrix, size) = match version[0] {
                        1 => {
                            let h: [u8; 96] = w.head(b)?;
                            (matrix(&h[52..88]), (u32_at(&h, 88), u32_at(&h, 92)))
                        }
                        _ => {
                            let h: [u8; 84] = w.head(b)?;
                            (matrix(&h[40..76]), (u32_at(&h, 76), u32_at(&h, 80)))
                        }
                    };
                    turn = matrix;
                    // 16.16 fixed point.
                    shown = (size.0 >> 16, size.1 >> 16);
                }
                b"mdia" => w.each(b, |w, b| {
                    match &b.kind {
                        b"mdhd" => media = w.times(b)?.2,
                        b"hdlr" => pictures = w.head::<12>(b)?[8..] == *b"vide",
                        b"minf" => w.each(b, |w, b| {
                            if b.kind == *b"stbl" {
                                w.each(b, |w, b| {
                                    if b.kind == *b"stsd" {
                                        // The version, the count, and the first entry up to its size.
                                        stored = Some(w.head::<44>(b)?);
                                        return Ok(Break(()));
                                    }
                                    Ok(Continue(()))
                                })?;
                            }
                            Ok(Continue(()))
                        })?,
                        _ => {}
                    }
                    Ok(Continue(()))
                })?,
                _ => {}
            }
            Ok(Continue(()))
        })?;
        if !pictures {
            return Ok(());
        }
        self.found.track = true;
        self.found.media_ms = media;
        self.out.orientation = turn;
        self.out.size = shown;
        if let Some(entry) = stored {
            // The size of the stored pixels. The size in `tkhd` has the shape of the pixels in it.
            let size = (u16_at(&entry, 40).into(), u16_at(&entry, 42).into());
            if size.0 > 0 && size.1 > 0 {
                self.out.size = size;
            }
            let codec = entry[12..16].trim_ascii();
            if !codec.is_empty() && codec.iter().all(u8::is_ascii_graphic) {
                self.out.codec = Some(String::from_utf8_lossy(codec).into_owned());
            }
        }
        Ok(())
    }

    /// The length of the first list of the fragments: its scale, and the lengths of its parts. `None` when the list does
    /// not reach the end of the file of `size` bytes: some writers put one list before each fragment.
    fn sidx(&mut self, b: Box4, size: u64) -> Result<Option<u64>, Error> {
        let h: [u8; 20] = self.head(b)?;
        let (skip, gap) = match h[0] {
            1 => (28, u64_at(&self.head::<28>(b)?, 20)),
            _ => (20, u32_at(&h, 16).into()),
        };
        let Some(v) = self.value(b, skip)? else {
            return Ok(None);
        };
        let [_, _, hi, lo, parts @ ..] = v.as_slice() else {
            return Ok(None);
        };
        let count = usize::from(u16::from_be_bytes([*hi, *lo]));
        let parts = parts.as_chunks::<12>().0;
        // A part of a list of lists has no full length here.
        if parts.len() < count || parts[..count].iter().any(|p| p[0] & 0x80 != 0) {
            return Ok(None);
        }
        let bytes: u64 = parts[..count].iter().map(|p| u64::from(u32_at(p, 0))).sum();
        let end = b.end.checked_add(gap).and_then(|e| e.checked_add(bytes));
        match end {
            Some(end) if end == size => {}
            // An index for random access can come last.
            Some(end) if end < size => match any_box(self.r, end, size)? {
                Some(last) if last.kind == *b"mfra" => {}
                _ => return Ok(None),
            },
            _ => return Ok(None),
        }
        let units = parts[..count].iter().map(|p| u64::from(u32_at(p, 4))).sum();
        Ok(ms(units, u32_at(&h, 8)))
    }

    /// The user data: the place of a phone (`©xyz`, `loci`), the date (`©day`), and the metadata box of some files.
    fn udta(&mut self, udta: Box4) -> Result<(), Error> {
        self.each(udta, |w, b| {
            match &b.kind {
                b"\xa9xyz" | b"\xa9day" => {
                    // The length of the text and its language come first.
                    let Some(v) = w.value(b, 0)? else {
                        return Ok(Continue(()));
                    };
                    let text = v.get(4..).unwrap_or_default();
                    let len = v.get(..2).map_or(0, |v| u16_at(v, 0)).into();
                    let text = text.get(..len).unwrap_or(text);
                    match b.kind[1] {
                        b'x' => w.place(text),
                        _ => w.date(text),
                    }
                }
                b"loci" => {
                    let gps = w.value(b, 6)?.and_then(|v| loci(&v));
                    w.out.gps = w.out.gps.or(gps);
                }
                b"meta" => w.meta(b)?,
                _ => {}
            }
            Ok(Continue(()))
        })
    }

    /// The metadata of Apple: `keys` has the names, and an entry of `ilst` has the number of its name as its type.
    fn meta(&mut self, meta: Box4) -> Result<(), Error> {
        // In MP4 the box starts with a version of 4 zeros, in MOV with its first box.
        let full = u32_at(&self.head::<4>(meta)?, 0) == 0;
        let mut names = Vec::new();
        let meta = Box4 {
            body: meta.body + if full { 4 } else { 0 },
            ..meta
        };
        self.each(meta, |w, b| {
            match &b.kind {
                b"keys" => names = w.value(b, 8)?.unwrap_or_default(),
                b"ilst" => w.each(b, |w, b| {
                    let name = key(&names, u32::from_be_bytes(b.kind)).unwrap_or(&b.kind);
                    let take: fn(&mut Self, &[u8]) = match name {
                        b"com.apple.quicktime.creationdate" | b"\xa9day" => Self::date,
                        b"com.apple.quicktime.location.ISO6709" | b"\xa9xyz" => Self::place,
                        _ => return Ok(Continue(())),
                    };
                    w.each(b, |w, b| {
                        // The type and the language come before the text.
                        if let (b"data", Some(v)) = (&b.kind, w.value(b, 8)?) {
                            take(w, &v);
                        }
                        Ok(Continue(()))
                    })?;
                    Ok(Continue(()))
                })?,
                _ => {}
            }
            Ok(Continue(()))
        })
    }

    /// Takes the first good place.
    fn place(&mut self, text: &[u8]) {
        self.out.gps = self.out.gps.or_else(|| iso6709(text));
    }

    /// Takes the first good date. A date in UTC (`Z`) tells nothing about the clock of the camera. A date before
    /// [`FIRST_TIME`] is a clock that was not set, as in the header.
    fn date(&mut self, text: &[u8]) {
        match iso8601(text).filter(|(c, _)| c.local >= FIRST_TIME) {
            Some((utc, true)) => self.out.utc = Some(utc.local),
            Some((local, false)) => self.out.capture = self.out.capture.or(Some(local)),
            None => {}
        }
    }
}

/// The time of a header in seconds since 1970. Some writers count from 1970 and not from 1904.
fn header_time(t: u64) -> Option<i64> {
    let t = i64::try_from(t).ok()?;
    let t = if t >= FROM_1904 { t - FROM_1904 } else { t };
    (t >= FIRST_TIME).then_some(t)
}

/// The EXIF orientation of the matrix of a track. A matrix that is no turn by a quarter is 1.
fn matrix(m: &[u8]) -> u8 {
    let [a, b, c, d] = [0, 4, 12, 16].map(|at| (u32_at(m, at) as i32).signum());
    match [a, b, c, d] {
        [0, 1, -1, 0] => 6,
        [-1, 0, 0, -1] => 3,
        [0, -1, 1, 0] => 8,
        _ => 1,
    }
}

/// The name with the number `n`, from 1, in the content of `keys`: entries of a length, `mdta` and the name.
fn key(mut names: &[u8], n: u32) -> Option<&[u8]> {
    for i in 1..=n {
        let len = u32_at(names.get(..8)?, 0) as usize;
        let name = names.get(8..len)?;
        if i == n {
            return Some(name);
        }
        names = &names[len..];
    }
    None
}

fn in_range(lat: f64, lon: f64) -> Option<(f64, f64)> {
    let ok = (-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon);
    (ok && (lat, lon) != (0.0, 0.0)).then_some((lat, lon))
}

/// The latitude and the longitude of `+48.8577+002.295+035.000/`. Only degrees: phones write no other form.
fn iso6709(text: &[u8]) -> Option<(f64, f64)> {
    let text = std::str::from_utf8(text).ok()?;
    let mut parts = [""; 2];
    let mut rest = text;
    for p in &mut parts {
        if !rest.starts_with(['+', '-']) {
            return None;
        }
        let digits = rest[1..].find(|c: char| !c.is_ascii_digit() && c != '.');
        (*p, rest) = rest.split_at(digits.map_or(rest.len(), |d| d + 1));
    }
    in_range(parts[0].parse().ok()?, parts[1].parse().ok()?)
}

/// The place of the 3GP box `loci`: a name, its role, and the longitude and the latitude in 16.16 fixed point.
fn loci(v: &[u8]) -> Option<(f64, f64)> {
    let end = match v {
        // The name is UTF-16.
        [0xfe, 0xff, ..] | [0xff, 0xfe, ..] => {
            2 * v.as_chunks::<2>().0.iter().position(|c| *c == [0, 0])? + 2
        }
        _ => v.iter().position(|&c| c == 0)? + 1,
    };
    let v = v.get(end + 1..)?.get(..8)?;
    let deg = |at| f64::from(u32_at(v, at) as i32) / 65536.0;
    in_range(deg(4), deg(0))
}

/// The time of `2025-04-12T15:20:30+0200`, and true for a time in UTC (`Z`). A text with no time of the day or with no
/// offset gives none.
fn iso8601(text: &[u8]) -> Option<(Capture, bool)> {
    let t = text.trim_ascii();
    let n = |from: usize, len: usize| -> Option<u16> {
        let d = t.get(from..from + len)?;
        d.iter().all(u8::is_ascii_digit).then_some(())?;
        Some(d.iter().fold(0, |n, d| n * 10 + u16::from(d - b'0')))
    };
    let mark = |at: usize, of: &[u8]| t.get(at).is_some_and(|c| of.contains(c));
    if !(mark(4, b"-:") && mark(7, b"-:") && mark(10, b"T ") && mark(13, b":") && mark(16, b":")) {
        return None;
    }
    let local = unix_seconds(&DateTime {
        year: n(0, 4)?,
        month: n(5, 2)? as u8,
        day: n(8, 2)? as u8,
        hour: n(11, 2)? as u8,
        minute: n(14, 2)? as u8,
        second: n(17, 2)? as u8,
        nanosecond: None,
        offset: None,
    })?;
    let mut at = 19;
    if mark(at, b".") {
        at += 1;
        while t.get(at).is_some_and(u8::is_ascii_digit) {
            at += 1;
        }
    }
    let capture = |offset| Capture { local, offset };
    let sign = match t.get(at)? {
        b'Z' => return Some((capture(Some(0)), true)),
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let minutes = if mark(at + 3, b":") { at + 4 } else { at + 3 };
    let offset = n(at + 1, 2)? * 60 + n(minutes, 2)?;
    Some((capture(Some(sign * offset as i16)), false))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, SeekFrom};
    use vernicia_testkit::fixtures::{VideoSpec, loci, mp4, udta_text, video_bytes};

    /// 2025-04-12 13:20:30 UTC.
    const UTC: i64 = 1_744_464_030;
    const DATE: &str = "com.apple.quicktime.creationdate";
    const PLACE: &str = "com.apple.quicktime.location.ISO6709";

    /// A reader that counts its reads and its bytes.
    struct Counted<R>(R, u64, u64);

    impl<R: Read> Read for Counted<R> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.0.read(buf)?;
            self.1 += 1;
            self.2 += n as u64;
            Ok(n)
        }
    }

    impl<R: Seek> Seek for Counted<R> {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            self.0.seek(to)
        }
    }

    /// `video` on `file`. Each call checks the bound of the reads and the range of each value.
    fn run(file: &[u8]) -> Result<Video, Error> {
        let mut r = Counted(Cursor::new(file), 0, 0);
        let v = video(&mut r, file.len() as u64);
        assert!(r.1 <= 5 * MAX_BOXES as u64, "{} reads", r.1);
        assert!(r.2 <= MAX_BOXES as u64 * (MAX_VALUE + 160), "{} bytes", r.2);
        if let Ok(v) = &v {
            assert!(v.size.0 > 0 && v.size.1 > 0 && [1, 3, 6, 8].contains(&v.orientation));
            assert!(
                v.gps
                    .is_none_or(|(a, o)| a.abs() <= 90.0 && o.abs() <= 180.0)
            );
            assert!(v.codec.iter().all(|s| s.is_ascii()));
        }
        v
    }

    #[test]
    fn values_of_a_plain_video() {
        let spec = VideoSpec {
            utc: Some(UTC),
            ..VideoSpec::default()
        };
        let want = Video {
            size: (1920, 1080),
            orientation: 1,
            duration_ms: Some(83_400),
            utc: Some(UTC),
            codec: Some("avc1".into()),
            ..Video::default()
        };
        for (wide, index_last) in [(false, false), (false, true), (true, false), (true, true)] {
            let spec = VideoSpec {
                wide,
                index_last,
                ..spec.clone()
            };
            assert_eq!(
                run(&video_bytes(&spec)),
                Ok(want.clone()),
                "{wide} {index_last}"
            );
        }
    }

    #[test]
    fn turns_and_clocks_that_were_not_set() {
        for (turn, orientation) in [(0, 1), (90, 6), (180, 3), (270, 8)] {
            let v = run(&video_bytes(&VideoSpec {
                turn,
                ..VideoSpec::default()
            }))
            .unwrap();
            assert_eq!((v.orientation, v.utc), (orientation, None));
        }
        let v = VideoSpec {
            utc: Some(FIRST_TIME - 1),
            ..VideoSpec::default()
        };
        assert_eq!(run(&video_bytes(&v)).unwrap().utc, None);
        // A date in UTC in the metadata has the same limit: it replaces the time of the header only when it is good.
        for (date, want) in [
            ("1970-01-01T00:00:00Z", (Some(UTC), None)),
            ("1970-01-01T00:00:00+0000", (Some(UTC), None)),
            ("2025-04-12T13:20:31Z", (Some(UTC + 1), None)),
        ] {
            let v = run(&video_bytes(&VideoSpec {
                utc: Some(UTC),
                apple: &[(DATE, date)],
                ..VideoSpec::default()
            }))
            .unwrap();
            assert_eq!((v.utc, v.capture), want, "{date}");
        }
        // A header that counts from 1970.
        assert_eq!(header_time(UTC as u64), Some(UTC));
        assert_eq!(header_time(u64::MAX), None);
    }

    #[test]
    fn the_metadata_of_apple() {
        let apple = [
            ("com.apple.quicktime.make", "Apple"),
            (PLACE, "+48.8577-002.2950+035.000/"),
            (DATE, "2025-04-12T15:20:30+0200"),
        ];
        let v = run(&video_bytes(&VideoSpec {
            brand: b"qt  ",
            utc: Some(UTC),
            apple: &apple,
            ..VideoSpec::default()
        }))
        .unwrap();
        let local = UTC + 7200;
        assert_eq!(
            v.capture,
            Some(Capture {
                local,
                offset: Some(120)
            })
        );
        assert_eq!(v.gps, Some((48.8577, -2.295)));
    }

    #[test]
    fn the_places_of_phones() {
        let boxes = [
            (
                udta_text(b"xyz", "-33.8568+151.2153/"),
                (-33.8568, 151.2153),
            ),
            (loci("a place", 47.5, -8.25), (47.5, -8.25)),
        ];
        for (udta, want) in boxes {
            let v = run(&video_bytes(&VideoSpec {
                brand: b"3gp4",
                udta: &udta,
                ..VideoSpec::default()
            }));
            assert_eq!(v.unwrap().gps, Some(want));
        }
        let wide = [
            &[0xfe, 0xff, 0, 65, 0, 0, 0][..],
            &[0, 8, 0, 0, 0, 47, 0, 0],
        ]
        .concat();
        assert_eq!(super::loci(&wide), Some((47.0, 8.0)));
        for bad in [
            "",
            "+",
            "48+2/",
            "+91+2/",
            "+48/",
            "+1.2.3+4/",
            "+0+0/",
            "+nan+inf/",
            "+48.8",
        ] {
            assert_eq!(iso6709(bad.as_bytes()), None, "{bad}");
        }
    }

    #[test]
    fn dates_as_text() {
        let t = |s: &str| iso8601(s.as_bytes()).map(|(c, utc)| (c.local - UTC, c.offset, utc));
        assert_eq!(
            t("2025-04-12T15:20:30+0200"),
            Some((7200, Some(120), false))
        );
        assert_eq!(
            t("2025-04-12T15:20:30.123-03:30"),
            Some((7200, Some(-210), false))
        );
        assert_eq!(t("2025-04-12T13:20:30Z"), Some((0, Some(0), true)));
        for bad in [
            "",
            "2025",
            "2025-04-12",
            "2025-04-12T15:20:30",
            "2025-04-12T15:20:30+",
            "2025-04-12T15:20:30+02",
            "2025-13-12T15:20:30Z",
            "2025-04-12T15:20:3",
        ] {
            assert_eq!(t(bad), None, "{bad}");
        }
    }

    /// The good file with `add` at the end of its `moov` box, and `tail` at the end of the file.
    fn fragments(add: &[u8], tail: &[u8]) -> Vec<u8> {
        let mut f = video_bytes(&VideoSpec {
            index_last: true,
            ..VideoSpec::default()
        });
        let at = f.windows(4).position(|w| w == b"moov").unwrap() - 4;
        let len = u32_at(&f, at) + add.len() as u32;
        f[at..at + 4].copy_from_slice(&len.to_be_bytes());
        [&f, add, tail].concat()
    }

    #[test]
    fn the_length_of_a_video_in_fragments() {
        let len = |f: Vec<u8>| run(&f).unwrap().duration_ms;
        let mehd = mp4(&[(b"mehd", &[0, 0, 0, 0, 0, 0, 0x13, 0x88])]);
        let with = mp4(&[(b"mvex", &mehd)]);
        let without = mp4(&[(b"mvex", &[])]);
        let moof = mp4(&[(b"moof", &[0; 32])]);
        // Two parts of 1.5 s, of 20 bytes each.
        let part = [&20u32.to_be_bytes()[..], &1500u32.to_be_bytes(), &[0; 4]].concat();
        let head = [&[0; 8][..], &1000u32.to_be_bytes(), &[0; 8], &[0, 0, 0, 2]].concat();
        let sidx = mp4(&[(b"sidx", &[&head[..], &part, &part].concat())]);
        assert_eq!(len(fragments(&with, &moof)), Some(5000));
        assert_eq!(len(fragments(&without, &moof)), None);
        assert_eq!(
            len(fragments(&without, &[&sidx[..], &moof].concat())),
            Some(3000)
        );
        // The list does not reach the end of the file.
        let more = [&sidx[..], &moof, &moof].concat();
        assert_eq!(len(fragments(&without, &more)), None);
    }

    /// The index of a file of 20 GB, after its picture data.
    #[test]
    fn a_large_file_costs_few_reads() {
        struct Large(Vec<u8>, Vec<u8>, u64);
        const DATA: u64 = 20 << 30;
        impl Seek for Large {
            fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
                let SeekFrom::Start(at) = to else {
                    panic!("{to:?}")
                };
                self.2 = at;
                Ok(at)
            }
        }
        impl Read for Large {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let head = self.0.len() as u64;
                let part = match self.2 {
                    at if at < head => &self.0[at as usize..],
                    at if at < head + DATA => panic!("a read of the picture data"),
                    at => &self.1[(at - head - DATA) as usize..],
                };
                let n = part.len().min(buf.len());
                buf[..n].copy_from_slice(&part[..n]);
                self.2 += n as u64;
                Ok(n)
            }
        }
        let file = video_bytes(&VideoSpec {
            index_last: true,
            ..VideoSpec::default()
        });
        let mdat = file.windows(4).position(|w| w == b"mdat").unwrap() - 4;
        let len = u32_at(&file, mdat) as usize;
        let mut head = file[..mdat].to_vec();
        head.extend([0, 0, 0, 1]);
        head.extend(b"mdat");
        head.extend((DATA + 16).to_be_bytes());
        let index = file[mdat + len..].to_vec();
        let size = (head.len() + index.len()) as u64 + DATA;
        let mut r = Counted(Large(head, index, 0), 0, 0);
        assert_eq!(video(&mut r, size).unwrap().duration_ms, Some(83_400));
        assert!(r.1 < 60 && r.2 < 1000, "{} reads, {} bytes", r.1, r.2);
    }

    #[test]
    fn hostile_files_end_with_an_error() {
        let no_index = Err(Error::Corrupt("the video has no complete index (moov box)"));
        let many = Err(Error::Corrupt("the video has too many boxes"));
        let good = video_bytes(&VideoSpec::default());
        assert_eq!(run(b""), no_index);
        assert_eq!(run(&good[..20]), no_index);
        // A box that has the size of its header only, again and again.
        assert_eq!(
            run(&[0, 0, 0, 8, b'f', b'r', b'e', b'e'].repeat(MAX_BOXES + 1)),
            many
        );
        // A box in itself does not move the walk back.
        assert_eq!(
            run(&mp4(&[(b"moov", &mp4(&[(b"moov", &[0; 8])]))])),
            Err(Error::NoVideo)
        );
        let sound = mp4(&[(b"moov", &mp4(&[(b"mvhd", &[0; 100])]))]);
        assert_eq!(run(&sound), Err(Error::NoVideo));
        // No size of the pictures.
        let zero = video_bytes(&VideoSpec {
            size: (0, 0),
            ..VideoSpec::default()
        });
        assert_eq!(
            run(&zero),
            Err(Error::Corrupt("the video has no picture size"))
        );
        // Each length of a cut file.
        for n in 0..good.len() - 72 {
            assert!(run(&good[..n]).is_err(), "{n}");
        }
        // A list of names with a count that is not true, and a text that is too long.
        let long = "x".repeat(MAX_VALUE as usize + 1);
        let place = format!("+1+2/{long}");
        for (name, text) in [(PLACE, place.as_str()), (long.as_str(), "x")] {
            let v = run(&video_bytes(&VideoSpec {
                apple: &[(name, text)],
                ..VideoSpec::default()
            }));
            assert_eq!(v.unwrap().gps, None);
        }
        assert_eq!(key(&[0, 0, 0, 0, 0, 0, 0, 0], u32::MAX), None);
        assert_eq!(key(&[0xff; 16], 1), None);
    }

    /// Copies of a file with each box and 1 to 4 changed bytes. `run` checks each result. `VIDEO_FUZZ_SECS` sets how
    /// long the run takes, and `VIDEO_FUZZ_SEED` its start.
    #[test]
    fn changed_bytes() {
        let env = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<u64>().ok());
        let limit = env("VIDEO_FUZZ_SECS").map(std::time::Duration::from_secs);
        let start = std::time::Instant::now();
        let udta = [udta_text(b"xyz", "+48.8577+002.2950/"), loci("a", 1.0, 2.0)].concat();
        let base = |wide| {
            video_bytes(&VideoSpec {
                utc: Some(UTC),
                apple: &[(DATE, "2025-04-12T15:20:30+0200"), (PLACE, "+1+2/")],
                udta: &udta,
                wide,
                ..VideoSpec::default()
            })
        };
        let mvex = mp4(&[(b"mvex", &mp4(&[(b"mehd", &[0, 0, 0, 0, 0, 0, 1, 0])]))]);
        let sidx = mp4(&[(b"sidx", &[1; 60])]);
        let files = [
            base(false),
            base(true),
            fragments(&mvex, &sidx),
            fragments(&mp4(&[(b"mvex", &[])]), &sidx),
        ];
        let mut seed = 0x9e37_79b9_7f4a_7c15u64 ^ env("VIDEO_FUZZ_SEED").unwrap_or(0);
        let mut next = |n: u64| {
            // xorshift64
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let (mut seen, mut i) = ([0u64; 3], 0u64);
        while match limit {
            Some(l) => i % 1000 != 0 || start.elapsed() < l,
            None => i < 40_000,
        } {
            let mut f = files[(i % 4) as usize].clone();
            for _ in 0..=next(4) {
                let at = next(f.len() as u64) as usize;
                f[at] =
                    [0, 1, 8, 0x7f, 0x80, 0xff, next(256) as u8, next(256) as u8][next(8) as usize];
            }
            if next(8) == 0 {
                f.truncate(next(f.len() as u64) as usize);
            }
            seen[match run(&f) {
                Ok(_) => 0,
                Err(Error::NoVideo) => 1,
                Err(Error::Corrupt(_)) => 2,
            }] += 1;
            i += 1;
        }
        println!("{seen:?}");
        assert!(seen.iter().all(|&n| n > 100), "{seen:?}");
    }
}
