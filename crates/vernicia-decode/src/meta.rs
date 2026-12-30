//! The EXIF metadata of MED-003, read with kamadak-exif, and the RAW check of a TIFF container. The values are from
//! a hostile file: the helper checks the ranges and the strings again (`ProbeInfo::sanitize`) before it sends them.

use exif::{DateTime, Exif, Field, In, Reader, Tag, Value};
use std::io::{self, BufReader, Read, Seek, SeekFrom};

/// The largest ASCII field that the reader gives to kamadak-exif. kamadak-exif makes one string for each NUL of
/// an ASCII value, so a large field of NULs costs one allocation for each byte.
pub const MAX_ASCII: u32 = 4096;

/// A capture time from EXIF.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capture {
    /// The wall-clock time of the camera, in seconds since 1970-01-01T00:00:00 of that clock.
    pub local: i64,
    /// The offset of the wall clock from UTC in minutes, when the file has `OffsetTimeOriginal`.
    pub offset: Option<i16>,
}

/// An unsigned EXIF rational. The denominator is never 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ratio {
    pub num: u32,
    pub den: u32,
}

/// The fields that the file has. A field with a bad value is `None`. The orientation is not here: the helper takes
/// it from the EXIF block with the parser of `image`, for the thumbnail and the probe.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Meta {
    pub capture: Option<Capture>,
    pub make: Option<String>,
    pub model: Option<String>,
    pub lens: Option<String>,
    pub exposure_time: Option<Ratio>,
    pub f_number: Option<Ratio>,
    pub focal_length: Option<Ratio>,
    pub iso: Option<u32>,
    /// Latitude and longitude in degrees, in range. South and west are negative. 0, 0 is "no fix" and is `None`.
    pub gps: Option<(f64, f64)>,
    /// SubSecTimeOriginal in milliseconds: its first 3 digits, with zeros added on the right ("5" is 500).
    pub subsec_ms: Option<u16>,
    /// The burst identifier of the MakerNote (Apple BurstUUID). See also [`samsung_burst`].
    pub burst_id: Option<String>,
    /// The frame number in a burst series (Panasonic SequenceNumber). 0 is no series and is `None`.
    pub seq_no: Option<u32>,
    /// The camera was not in a mode for a series (Canon ContinuousDrive).
    pub single_shot: bool,
    /// BodySerialNumber.
    pub body_serial: Option<String>,
}

/// The longest identifier (burst identifier, body serial number). The proto crate has the same bound.
pub const MAX_ID: usize = 64;
/// The most entries of a MakerNote IFD that the reader looks at. A MakerNote with more entries gives no value.
pub const MAX_NOTE_ENTRIES: usize = 256;
/// The most entries of a Samsung trailer directory that the reader looks at. A directory with more entries gives
/// no value.
pub const MAX_SEF_ENTRIES: u32 = 64;

/// Reads the EXIF block of a JPEG, TIFF, PNG or WebP file. The reader sees at most `max` bytes. Each ASCII field
/// above `MAX_ASCII` bytes becomes empty before kamadak-exif parses the block. A file without a readable EXIF
/// block gives an empty `Meta`.
pub fn read_exif<R: Read + Seek>(r: &mut R, max: u64) -> Meta {
    exif_block(r, max).map(parse).unwrap_or_default()
}

/// The fields of an EXIF block from [`exif_block`]. Each ASCII field above `MAX_ASCII` bytes becomes empty before
/// kamadak-exif parses the block.
pub fn parse(mut block: Vec<u8>) -> Meta {
    if !defuse(&mut block) {
        return Meta::default();
    }
    Reader::new()
        .read_raw(block)
        .map(|e| meta(&e))
        .unwrap_or_default()
}

/// The TIFF structure of the EXIF block, from the first `max` bytes of the file.
pub fn exif_block<R: Read + Seek>(r: &mut R, max: u64) -> Option<Vec<u8>> {
    let mut head = [0u8; 12];
    r.read_exact(&mut head).ok()?;
    r.seek(SeekFrom::Start(0)).ok()?;
    let mut r = r.take(max);
    if Tiff::header(&head).is_some() {
        let mut all = Vec::new();
        r.read_to_end(&mut all).ok()?;
        return Some(all);
    }
    if head[..2] == [0xff, 0xd8] {
        return exif::get_exif_attr_from_jpeg(&mut BufReader::new(r)).ok();
    }
    // PNG: chunks of length (big-endian), type, data and CRC. WebP: RIFF chunks of type, length (little-endian)
    // and data padded to an even length.
    let (mut at, want, le, pad) = if head[..8] == *b"\x89PNG\r\n\x1a\n" {
        (8u64, *b"eXIf", false, 4)
    } else if head[..4] == *b"RIFF" && head[8..12] == *b"WEBP" {
        (12, *b"EXIF", true, 0)
    } else {
        return None;
    };
    let r = r.into_inner();
    while at < max {
        let mut h = [0u8; 8];
        r.seek(SeekFrom::Start(at)).ok()?;
        r.read_exact(&mut h).ok()?;
        let (len, kind) = if le {
            (
                u32::from_le_bytes([h[4], h[5], h[6], h[7]]),
                [h[0], h[1], h[2], h[3]],
            )
        } else {
            (
                u32::from_be_bytes([h[0], h[1], h[2], h[3]]),
                [h[4], h[5], h[6], h[7]],
            )
        };
        if kind == want {
            if at + 8 + u64::from(len) > max {
                return None;
            }
            let mut data = vec![0; len as usize];
            r.read_exact(&mut data).ok()?;
            if data.starts_with(b"Exif\0\0") {
                data.drain(..6);
            }
            return Some(data);
        }
        at += 8 + u64::from(len) + if le { u64::from(len & 1) } else { pad };
    }
    None
}

/// The byte order of a TIFF structure.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Tiff {
    le: bool,
}

impl Tiff {
    /// The byte order and the offset of IFD0 of a classic TIFF header.
    pub fn header(h: &[u8]) -> Option<(Tiff, u32)> {
        let t = match h.get(..4)? {
            b"II*\0" => Tiff { le: true },
            b"MM\0*" => Tiff { le: false },
            _ => return None,
        };
        Some((t, t.u32(h.get(4..8)?)))
    }
    pub fn u16(self, b: &[u8]) -> u16 {
        let b = [b[0], b[1]];
        if self.le {
            u16::from_le_bytes(b)
        } else {
            u16::from_be_bytes(b)
        }
    }
    pub fn u32(self, b: &[u8]) -> u32 {
        let b = [b[0], b[1], b[2], b[3]];
        if self.le {
            u32::from_le_bytes(b)
        } else {
            u32::from_be_bytes(b)
        }
    }
    pub fn f64(self, b: &[u8]) -> f64 {
        let (a, b) = (u64::from(self.u32(b)), u64::from(self.u32(&b[4..])));
        f64::from_bits(if self.le { b << 32 | a } else { a << 32 | b })
    }
}

/// The IFDs that kamadak-exif reads: IFD0 and its chain (`Tiff`), and the Exif, GPS and Interop IFDs.
#[derive(Clone, Copy, PartialEq)]
enum Ctx {
    Tiff,
    Exif,
    Gps,
    Interop,
}

/// The walks of `defuse` before it gives up.
const MAX_WALKS: usize = 8;
/// The IFD entries that the walks of `defuse` read in total. kamadak-exif keeps about 49 bytes for each entry that
/// it reads, and IFDs can overlap: 4096 pointers into one region of 65,535 entries need about 13 GB.
const MAX_ENTRIES: usize = 16_384;

/// The walks of `defuse` read more than `MAX_ENTRIES` entries.
struct TooMany;

/// Makes an EXIF block safe for kamadak-exif. In each IFD that kamadak-exif reads, the count of each ASCII entry
/// above `MAX_ASCII` becomes 0. A child IFD pointer that is not a LONG with count 1 gets type 0: kamadak-exif then
/// refuses the block, and the walk need not follow a BYTE, a SHORT or a value of a longer list.
///
/// One walk reads the block and collects the changes, and then they apply. A change can alter an entry that the
/// walk read already, for example the offset of a pointer that overlaps the count of an ASCII entry in another IFD.
/// So the walks repeat until a walk changes nothing: kamadak-exif then reads exactly the IFDs of the last walk. Each
/// change sets bytes to 0, so the walks end. Returns false when the block is not stable after `MAX_WALKS` walks, or
/// when the walks read more than `MAX_ENTRIES` entries in total.
fn defuse(buf: &mut [u8]) -> bool {
    let Some((t, ifd0)) = Tiff::header(buf) else {
        return true;
    };
    let mut budget = MAX_ENTRIES;
    for _ in 0..MAX_WALKS {
        let mut zero = Vec::new();
        let mut seen = Vec::new();
        // kamadak-exif reads at most 8 IFDs in the chain.
        let mut at = ifd0 as usize;
        for _ in 0..8 {
            match walk(buf, t, at, Ctx::Tiff, &mut seen, &mut zero, &mut budget) {
                Ok(Some(next)) if next != 0 => at = next,
                Ok(_) => break,
                Err(TooMany) => return false,
            }
        }
        let mut changed = false;
        for r in zero {
            if buf[r.clone()].iter().any(|&b| b != 0) {
                buf[r].fill(0);
                changed = true;
            }
        }
        if !changed {
            return true;
        }
    }
    false
}

/// Collects in `zero` the byte ranges of one IFD and its child IFDs that `defuse` sets to 0, and takes the count of
/// each IFD from `budget`. Returns the offset of the next IFD.
fn walk(
    buf: &[u8],
    t: Tiff,
    at: usize,
    ctx: Ctx,
    seen: &mut Vec<usize>,
    zero: &mut Vec<std::ops::Range<usize>>,
    budget: &mut usize,
) -> Result<Option<usize>, TooMany> {
    // kamadak-exif refuses a block that has an IFD twice.
    if seen.contains(&at) {
        return Ok(None);
    }
    seen.push(at);
    let Some(n) = buf.get(at..at + 2).map(|b| usize::from(t.u16(b))) else {
        return Ok(None);
    };
    *budget = budget.checked_sub(n).ok_or(TooMany)?;
    for i in 0..n {
        let e = at + 2 + 12 * i;
        let Some(entry) = buf.get(e..e + 12) else {
            return Ok(None);
        };
        let (tag, typ, count) = (t.u16(&entry[..2]), t.u16(&entry[2..4]), t.u32(&entry[4..8]));
        let child = match (ctx, tag) {
            (Ctx::Tiff, 0x8769) => Some(Ctx::Exif),
            (Ctx::Tiff, 0x8825) => Some(Ctx::Gps),
            (Ctx::Exif, 0xa005) => Some(Ctx::Interop),
            _ => None,
        };
        match child {
            Some(c) if typ == 4 && count == 1 => {
                // kamadak-exif refuses a child IFD with a next IFD: its offset is not followed.
                walk(buf, t, t.u32(&entry[8..]) as usize, c, seen, zero, budget)?;
            }
            Some(_) => zero.push(e + 2..e + 4),
            None if typ == 2 && count > MAX_ASCII => zero.push(e + 4..e + 8),
            None => {}
        }
    }
    let next = at + 2 + 12 * n;
    Ok(buf.get(next..next + 4).map(|b| t.u32(b) as usize))
}

fn meta(exif: &Exif) -> Meta {
    let field = |tag| exif.get_field(tag, In::PRIMARY);
    let uint = |tag| field(tag).and_then(|f: &Field| f.value.get_uint(0));
    let ratio = |tag| match field(tag).map(|f: &Field| &f.value) {
        Some(Value::Rational(v)) => v.first().filter(|r| r.denom != 0).map(|r| Ratio {
            num: r.num,
            den: r.denom,
        }),
        _ => None,
    };
    let capture = [
        (Tag::DateTimeOriginal, Tag::OffsetTimeOriginal),
        (Tag::DateTimeDigitized, Tag::OffsetTimeDigitized),
    ]
    .into_iter()
    .find_map(|(date, offset)| {
        let mut raw = ascii(field(date)?)?.to_vec();
        // Some cameras write no seconds: `YYYY:MM:DD HH:MM`.
        if raw.len() == 16 {
            raw.extend_from_slice(b":00");
        }
        let mut dt = DateTime::from_ascii(&raw).ok()?;
        let offset = ascii_opt(field(offset)).and_then(|o| dt.parse_offset(o).ok().and(dt.offset));
        Some(Capture {
            local: unix_seconds(&dt)?,
            offset,
        })
    });
    let make = text(field(Tag::Make));
    let mut single_shot = false;
    let (burst_id, seq_no) = match field(Tag::MakerNote).map(|f| &f.value) {
        Some(Value::Undefined(note, _)) => {
            let t = Tiff {
                le: exif.little_endian(),
            };
            let canon = make.as_deref().is_some_and(|m| m.starts_with("Canon"));
            single_shot = canon && canon_single(exif.buf(), note, t) == Some(true);
            maker_note(note, exif.little_endian())
        }
        _ => (None, None),
    };
    Meta {
        capture,
        make,
        model: text(field(Tag::Model)),
        lens: text(field(Tag::LensModel)),
        exposure_time: ratio(Tag::ExposureTime),
        f_number: ratio(Tag::FNumber),
        focal_length: ratio(Tag::FocalLength),
        iso: uint(Tag::PhotographicSensitivity),
        gps: gps(exif),
        subsec_ms: field(Tag::SubSecTimeOriginal)
            .and_then(ascii)
            .and_then(subsec_ms),
        burst_id,
        seq_no,
        single_shot,
        body_serial: field(Tag::BodySerialNumber).and_then(ascii).and_then(id),
    }
}

/// Milliseconds from the digits of a sub-second field. Each byte between the blanks at the ends must be a digit.
fn subsec_ms(raw: &[u8]) -> Option<u16> {
    let d = raw.trim_ascii();
    if d.is_empty() || !d.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let mut ms = [b'0'; 3];
    let n = d.len().min(3);
    ms[..n].copy_from_slice(&d[..n]);
    std::str::from_utf8(&ms).ok()?.parse().ok()
}

/// An identifier: the bytes up to the first NUL, without blanks at the ends, 1 to `MAX_ID` ASCII graphic bytes.
fn id(raw: &[u8]) -> Option<String> {
    let v = raw.split(|&b| b == 0).next()?.trim_ascii();
    ((1..=MAX_ID).contains(&v.len()) && v.iter().all(u8::is_ascii_graphic))
        .then(|| String::from_utf8_lossy(v).into_owned())
}

/// The type, the count and the 4 value bytes of the first entry with `tag` in the IFD at `at` of a MakerNote. `None`
/// when the IFD has more than `MAX_NOTE_ENTRIES` entries or leaves `note` before that entry. No child IFD is read.
fn note_entry(note: &[u8], t: Tiff, at: usize, tag: u16) -> Option<(u16, u32, [u8; 4])> {
    let n = usize::from(t.u16(note.get(at..at.checked_add(2)?)?));
    if n > MAX_NOTE_ENTRIES {
        return None;
    }
    (0..n).find_map(|i| {
        let e = note.get(at + 2 + 12 * i..at + 14 + 12 * i)?;
        (t.u16(&e[..2]) == tag)
            .then(|| (t.u16(&e[2..4]), t.u32(&e[4..8]), [e[8], e[9], e[10], e[11]]))
    })
}

/// True when a Canon camera was in a mode for single pictures. The MakerNote `note` has no head: its IFD is at byte 0, and offsets
/// count from the start of the EXIF block `exif`. CameraSettings is tag 1, a list of SHORT. Its value 5 is ContinuousDrive: 0 is
/// a single picture, and so are the silent modes 6 and 9. `None` without this value.
fn canon_single(exif: &[u8], note: &[u8], t: Tiff) -> Option<bool> {
    let (typ, count, v) = note_entry(note, t, 0, 0x0001)?;
    if typ != 3 || count < 6 {
        return None;
    }
    let at = usize::try_from(t.u32(&v)).ok()?.checked_add(2 * 5)?;
    let drive = t.u16(exif.get(at..at.checked_add(2)?)?);
    Some(matches!(drive, 0 | 6 | 9))
}

/// The burst identifier and the frame number of a MakerNote:
///
/// - Apple: `Apple iOS\0`, a version of 2 bytes, the byte order (`MM` or `II`), then the IFD at byte 14. Offsets
///   count from the start of the MakerNote. BurstUUID is tag 0x000b, ASCII.
/// - Panasonic: `Panasonic\0\0\0`, then the IFD at byte 12 in the byte order of the EXIF block. SequenceNumber is
///   tag 0x002b, one LONG in the entry.
///
/// Each value must be inside the MakerNote.
fn maker_note(note: &[u8], le: bool) -> (Option<String>, Option<u32>) {
    if note.starts_with(b"Apple iOS\0") {
        let t = match note.get(12..14) {
            Some(b"MM") => Tiff { le: false },
            Some(b"II") => Tiff { le: true },
            _ => return (None, None),
        };
        let burst = note_entry(note, t, 14, 0x000b).and_then(|(typ, count, v)| {
            let count = usize::try_from(count).ok()?;
            if typ != 2 {
                return None;
            }
            if count <= 4 {
                return id(&v[..count]);
            }
            let at = t.u32(&v) as usize;
            id(note.get(at..at.checked_add(count)?)?)
        });
        return (burst, None);
    }
    if note.starts_with(b"Panasonic\0\0\0") {
        let t = Tiff { le };
        let seq = note_entry(note, t, 12, 0x002b)
            .filter(|&(typ, count, _)| typ == 4 && count == 1)
            .map(|(_, _, v)| t.u32(&v))
            .filter(|&n| n > 0);
        return (None, seq);
    }
    (None, None)
}

/// The value of the entry `Burst_Shot_Info` of the Samsung trailer at the end of the file. The trailer ends with
/// the length of its directory (LE u32) and `SEFT`. The directory starts with `SEFH`, a version and the entry count
/// (LE u32 each). Each entry of 12 bytes has a type, the distance of its data back from `SEFH`, and the data
/// length. The data is a type, the name length, the name and the value. The reader reads at most
/// `MAX_SEF_ENTRIES` entries, and only the data of an entry that is short enough for the name and an identifier:
/// at most a few KiB in total, at any file size.
pub fn samsung_burst<R: Read + Seek>(r: &mut R) -> Option<String> {
    const NAME: &[u8] = b"Burst_Shot_Info";
    let end = r.seek(SeekFrom::End(0)).ok()?;
    let mut foot = [0u8; 8];
    r.seek(SeekFrom::Start(end.checked_sub(8)?)).ok()?;
    r.read_exact(&mut foot).ok()?;
    if foot[4..] != *b"SEFT" {
        return None;
    }
    let len = u32::from_le_bytes([foot[0], foot[1], foot[2], foot[3]]);
    if !(12..=12 + 12 * MAX_SEF_ENTRIES).contains(&len) {
        return None;
    }
    let head = end.checked_sub(8 + u64::from(len))?;
    let mut dir = vec![0u8; len as usize];
    r.seek(SeekFrom::Start(head)).ok()?;
    r.read_exact(&mut dir).ok()?;
    let le32 = |b: &[u8]| u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    if dir[..4] != *b"SEFH" || u64::from(le32(&dir[8..12])) * 12 + 12 > u64::from(len) {
        return None;
    }
    let max = 8 + NAME.len() + MAX_ID;
    dir[12..]
        .as_chunks::<12>()
        .0
        .iter()
        .take(le32(&dir[8..12]) as usize)
        .find_map(|e| {
            let (back, size) = (u64::from(le32(&e[4..8])), le32(&e[8..12]) as usize);
            if !(8 + NAME.len()..=max).contains(&size) {
                return None;
            }
            let mut data = vec![0u8; size];
            r.seek(SeekFrom::Start(head.checked_sub(back)?)).ok()?;
            r.read_exact(&mut data).ok()?;
            let name_len = le32(&data[4..8]) as usize;
            (name_len == NAME.len() && data[8..8 + name_len] == *NAME)
                .then(|| id(&data[8 + name_len..]))?
        })
}

fn ascii(f: &Field) -> Option<&[u8]> {
    match &f.value {
        Value::Ascii(v) => v.first().map(Vec::as_slice),
        _ => None,
    }
}

fn ascii_opt(f: Option<&Field>) -> Option<&[u8]> {
    f.and_then(ascii)
}

/// The text of an ASCII field, with NULs and blanks at the ends removed. Bytes that are not UTF-8 become U+FFFD.
fn text(f: Option<&Field>) -> Option<String> {
    let s = String::from_utf8_lossy(ascii_opt(f)?);
    let s = s.trim_matches(|c: char| c == '\0' || c.is_whitespace());
    (!s.is_empty()).then(|| s.to_owned())
}

fn days_in_month(year: i64, month: u8) -> u8 {
    match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Seconds since 1970-01-01 of the date and time as they are, or `None` when a part is out of range. A leap
/// second (60) counts as 59.
pub(crate) fn unix_seconds(dt: &DateTime) -> Option<i64> {
    let year = i64::from(dt.year);
    let ok = (1..=12).contains(&dt.month)
        && (1..=days_in_month(year, dt.month)).contains(&dt.day)
        && dt.hour < 24
        && dt.minute < 60
        && dt.second <= 60;
    ok.then(|| {
        // Days from civil date (H. Hinnant), for the proleptic Gregorian calendar.
        let (m, d) = (i64::from(dt.month), i64::from(dt.day));
        let y = year - i64::from(m <= 2);
        let era = y.div_euclid(400);
        let yoe = y - era * 400;
        let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
        let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
        days * 86_400
            + i64::from(dt.hour) * 3600
            + i64::from(dt.minute) * 60
            + i64::from(dt.second.min(59))
    })
}

fn gps(exif: &Exif) -> Option<(f64, f64)> {
    let coord = |value, sign_ref, neg: &[u8], max: f64| {
        let Value::Rational(dms) = &exif.get_field(value, In::PRIMARY)?.value else {
            return None;
        };
        let [d, m, s] = dms.get(..3)? else {
            return None;
        };
        if [d, m, s].iter().any(|r| r.denom == 0) {
            return None;
        }
        let deg = d.to_f64() + m.to_f64() / 60.0 + s.to_f64() / 3600.0;
        let r = ascii_opt(exif.get_field(sign_ref, In::PRIMARY))?;
        let deg = if r.first().is_some_and(|c| neg.contains(c)) {
            -deg
        } else {
            deg
        };
        // `contains` is false for NaN.
        (-max..=max).contains(&deg).then_some(deg)
    };
    let pos = (
        coord(Tag::GPSLatitude, Tag::GPSLatitudeRef, b"S", 90.0)?,
        coord(Tag::GPSLongitude, Tag::GPSLongitudeRef, b"W", 180.0)?,
    );
    (pos != (0.0, 0.0)).then_some(pos)
}

/// The makes whose RAW files are TIFF containers with a small preview in IFD0.
const RAW_MAKES: [&[u8]; 6] = [
    b"NIKON",
    b"SONY",
    b"PENTAX",
    b"OLYMPUS",
    b"FUJIFILM",
    b"PANASONIC",
];

/// The byte order and the entries (12 bytes each) of IFD0 of a TIFF file, read at the real offset of IFD0.
/// `Ok(None)` when the file is not TIFF.
fn ifd0<R: Read + Seek>(r: &mut R) -> io::Result<Option<(Tiff, Vec<u8>)>> {
    let mut h = [0u8; 8];
    r.seek(SeekFrom::Start(0))?;
    r.read_exact(&mut h)?;
    let Some((t, at)) = Tiff::header(&h) else {
        return Ok(None);
    };
    r.seek(SeekFrom::Start(u64::from(at)))?;
    let mut n = [0u8; 2];
    r.read_exact(&mut n)?;
    let mut entries = vec![0u8; 12 * usize::from(t.u16(&n))];
    r.read_exact(&mut entries)?;
    Ok(Some((t, entries)))
}

/// The value of the first Orientation entry (0x112) of type SHORT with count 1 in IFD0 of a TIFF file, at any
/// offset of IFD0, or 1 (no turn) when IFD0 has no such entry. `None` when the file is not TIFF or IFD0 cannot be
/// read. These are the rules of the EXIF parser of `image`, which reads only the first 8 MiB.
pub fn tiff_orientation<R: Read + Seek>(r: &mut R) -> Option<u16> {
    let (t, entries) = ifd0(r).ok()??;
    let value = entries.as_chunks::<12>().0.iter().find_map(|e| {
        let (tag, typ, count) = (t.u16(&e[..2]), t.u16(&e[2..4]), t.u32(&e[4..8]));
        (tag == 0x112 && typ == 3 && count == 1).then(|| t.u16(&e[8..10]))
    });
    Some(value.unwrap_or(1))
}

/// True for a RAW file in a TIFF container. The TIFF decoder would show the small preview of IFD0 of such a file as
/// the photo. The marks:
///
/// - A Canon CR2 header: IFD0 at byte 16, `CR` at byte 8, version 2.0 at byte 10.
/// - In IFD0: DNGVersion (0xc612), SubIFDs (0x14a), bit 0 (reduced resolution) of NewSubfileType (0xfe), or a
///   Make (0x10f) that starts with a name of `RAW_MAKES` (ASCII case ignored).
pub fn is_tiff_raw<R: Read + Seek>(r: &mut R) -> bool {
    let mut scan = || -> io::Result<bool> {
        let mut h = [0u8; 16];
        r.read_exact(&mut h[..8])?;
        let Some((_, ifd0)) = Tiff::header(&h) else {
            return Ok(false);
        };
        if r.read_exact(&mut h[8..]).is_ok() && ifd0 == 16 && h[8..12] == *b"CR\x02\0" {
            return Ok(true);
        }
        let Some((t, entries)) = self::ifd0(r)? else {
            return Ok(false);
        };
        let mut make = None;
        for e in entries.as_chunks::<12>().0 {
            let (tag, typ, count) = (t.u16(&e[..2]), t.u16(&e[2..4]), t.u32(&e[4..8]));
            let value = if typ == 3 {
                u32::from(t.u16(&e[8..10]))
            } else {
                t.u32(&e[8..])
            };
            match tag {
                0xc612 | 0x14a => return Ok(true),
                0xfe if value & 1 == 1 => return Ok(true),
                0x10f if typ == 2 => make = Some((count, value, [e[8], e[9], e[10], e[11]])),
                _ => {}
            }
        }
        let Some((count, at, inline)) = make else {
            return Ok(false);
        };
        let mut name = [0u8; 9];
        let len = (count as usize).min(name.len());
        if count <= 4 {
            name[..len].copy_from_slice(&inline[..len]);
        } else {
            r.seek(SeekFrom::Start(u64::from(at)))?;
            r.read_exact(&mut name[..len])?;
        }
        let name = name[..len].to_ascii_uppercase();
        Ok(RAW_MAKES.iter().any(|m| name.starts_with(m)))
    };
    scan().unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use vernicia_testkit::fixtures::{
        APPLE_NOTE_HEAD, Exif as Fx, TiffEntry, apple_maker_note, jpeg_bytes, maker_note_ifd,
        panasonic_maker_note, samsung_trailer, tiff_1x1,
    };

    fn dt(s: &str) -> Option<i64> {
        unix_seconds(&DateTime::from_ascii(s.as_bytes()).unwrap())
    }

    #[test]
    fn unix_seconds_of_dates() {
        assert_eq!(dt("1970:01:01 00:00:00"), Some(0));
        assert_eq!(dt("2024:05:01 12:30:00"), Some(1_714_566_600));
        assert_eq!(dt("2000:02:29 00:00:00"), Some(951_782_400));
        assert_eq!(dt("1800:01:01 00:00:00"), Some(-5_364_662_400));
        assert_eq!(dt("2024:13:01 00:00:00"), None);
        assert_eq!(dt("2024:00:01 00:00:00"), None);
        assert_eq!(dt("2024:01:01 24:00:00"), None);
    }

    /// The day must exist in its month. A leap second counts as 59.
    #[test]
    fn day_of_month_and_leap_second() {
        assert_eq!(dt("2024:02:29 00:00:00"), Some(1_709_164_800));
        assert_eq!(dt("2023:02:29 00:00:00"), None);
        assert_eq!(dt("1900:02:29 00:00:00"), None);
        assert_eq!(dt("2024:04:31 00:00:00"), None);
        assert_eq!(dt("2024:04:30 00:00:00"), Some(1_714_435_200));
        assert_eq!(dt("2016:12:31 23:59:60"), dt("2016:12:31 23:59:59"));
        assert_eq!(dt("2016:12:31 23:59:61"), None);
    }

    fn exif_of(fx: Fx) -> Meta {
        read_exif(&mut Cursor::new(jpeg_bytes(8, 8, &fx)), u64::MAX)
    }

    /// A date without seconds gets `:00`. GPS 0, 0 is no fix. Controls: the full date, and a position of 0, 1.
    #[test]
    fn short_date_and_null_island() {
        let at = |date: &str| {
            exif_of(Fx {
                date: Some(date.into()),
                ..Fx::default()
            })
            .capture
            .map(|c| c.local)
        };
        assert_eq!(at("2024:05:01 12:30"), Some(1_714_566_600));
        assert_eq!(at("2024:05:01 12:30:00"), Some(1_714_566_600));
        let gps = |pos| {
            exif_of(Fx {
                gps: Some(pos),
                ..Fx::default()
            })
            .gps
        };
        assert_eq!(gps((0.0, 0.0)), None);
        assert_eq!(gps((0.0, 1.0)), Some((0.0, 1.0)));
    }

    fn ascii_entry(tag: u16, count: u32, at: u32) -> TiffEntry {
        TiffEntry::tail(tag, 2, count, at)
    }

    /// Six ASCII fields that all point at the same large region of NULs: each becomes empty, and the read is fast.
    /// Control: the same file with fields of 4096 bytes gives the text.
    #[test]
    fn large_ascii_fields_dropped() {
        let read = |len: u32| {
            let mut tail = b"Canon".to_vec();
            tail.resize(len as usize, 0);
            let ifd0 = [ascii_entry(0x10f, len, 0), ascii_entry(0x110, len, 0)];
            let exif = [0x9003, 0x9004, 0x9011, 0xa434].map(|t| ascii_entry(t, len, 0));
            let tiff = tiff_1x1(&[], &ifd0, &exif, &tail);
            let start = std::time::Instant::now();
            let m = read_exif(&mut Cursor::new(tiff), 8 << 20);
            (m, start.elapsed())
        };
        let (m, _) = read(MAX_ASCII);
        assert_eq!(m.make.as_deref(), Some("Canon"));
        let (m, took) = read(6 << 20);
        assert_eq!(
            (m.make, m.model, m.lens, m.capture),
            (None, None, None, None)
        );
        assert!(took < std::time::Duration::from_secs(1), "{took:?}");
    }

    /// A little-endian IFD of `(tag, type, count, value)` entries and the offset of the next IFD.
    fn ifd(entries: &[(u16, u16, u32, u32)], next: u32) -> Vec<u8> {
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

    /// The type, the count and the value of a pointer entry, from the offset of its IFD and the offset of a place
    /// for a list of two LONG values.
    type Ptr = fn(u32, u32) -> (u16, u32, u32);

    /// An EXIF block with Make in IFD0, two ASCII fields in the Exif IFD and a GPS position of 25 degrees 2' 3''
    /// north and east. Each ASCII field has `n` bytes at one region of `Canon` and NULs. `ptr` gives the type, the
    /// count and the value of the two pointer entries for the offsets of the Exif IFD and the GPS IFD.
    fn pointer_block(ptr: Ptr, n: u32) -> Vec<u8> {
        // Header 8, IFD0 3 entries (42), Exif IFD 2 entries (30), GPS IFD 4 entries (54), the two LONG values of a
        // count-2 pointer (16), three rationals (24), then the region.
        let (exif, gps, pairs, rat, region) = (50, 80, 134, 150, 174);
        let (et, ec, ev) = ptr(exif, pairs);
        let (gt, gc, gv) = ptr(gps, pairs + 8);
        let mut b = b"II*\0\x08\0\0\0".to_vec();
        b.extend(ifd(
            &[
                (0x10f, 2, n, region),
                (0x8769, et, ec, ev),
                (0x8825, gt, gc, gv),
            ],
            0,
        ));
        b.extend(ifd(&[(0x9003, 2, n, region), (0xa434, 2, n, region)], 0));
        b.extend(ifd(
            &[
                (1, 2, 2, u32::from(b'N')),
                (2, 5, 3, rat),
                (3, 2, 2, u32::from(b'E')),
                (4, 5, 3, rat),
            ],
            0,
        ));
        for v in [exif, 0, gps, 0, 25, 1, 2, 1, 3, 1] {
            b.extend(v.to_le_bytes());
        }
        assert_eq!(b.len(), region as usize);
        b.extend(b"Canon");
        b.resize(region as usize + n as usize, 0);
        b
    }

    /// A child IFD pointer that is not a LONG with count 1: kamadak-exif follows a BYTE, a SHORT and the first
    /// value of a LONG with count 2, and the walk of `defuse` did not, so the ASCII cap did not apply in the child
    /// IFDs. Now such a pointer gets type 0, and kamadak-exif refuses the block: each field is dropped, fast.
    /// Control: LONG pointers with count 1 give the GPS position. The code before this change gave the GPS position
    /// for each pointer type.
    #[test]
    fn child_pointer_types() {
        let read = |ptr: Ptr| {
            let start = std::time::Instant::now();
            let m = read_exif(&mut Cursor::new(pointer_block(ptr, 2 << 20)), 8 << 20);
            (m, start.elapsed())
        };
        let (m, _) = read(|at, _| (4, 1, at));
        let (lat, lon) = m.gps.expect("GPS with LONG pointers");
        assert!((lat - 25.034_166).abs() < 1e-5 && (lon - 25.034_166).abs() < 1e-5);
        let kinds: [(&str, Ptr); 3] = [
            ("BYTE", |at, _| (1, 1, at)),
            ("SHORT", |at, _| (3, 1, at)),
            ("LONG count 2", |_, pair| (4, 2, pair)),
        ];
        for (name, ptr) in kinds {
            let (m, took) = read(ptr);
            assert_eq!(m, Meta::default(), "{name}");
            assert!(took < std::time::Duration::from_secs(1), "{name}: {took:?}");
        }
    }

    /// A decoy IFD whose ASCII entry overlaps the Exif pointer of IFD0. The cap of the decoy entry sets the high half
    /// of the pointer to 0, so kamadak-exif follows the pointer to byte 2, not to the IFD that the walk read. The
    /// IFD at byte 2 has a DateTimeOriginal of 5000 bytes. `defuse` walks again until a walk changes nothing, so it
    /// also caps the field at byte 2: no capture time. Control: the code before this change capped the fields while
    /// it walked and gave the capture time of the field at byte 2.
    #[test]
    fn defuse_walks_until_stable() {
        // IFD0 at 8: the Exif pointer at 10 (value 0x0002_0002), Make at 22 (value 0x0001_0000), the next IFD at
        // 14. The decoy IFD at 14 has 1 entry (the low half of the pointer count) at 16: type 2 (the low half of
        // the pointer value), and a count from the high half of the pointer value and the Make tag. Its next IFD
        // is 0: the high half of the Make count and the low half of the Make value.
        let mut b = b"II*\0\x08\0\0\0".to_vec();
        b.extend(ifd(
            &[(0x8769, 4, 1, 0x0002_0002), (0x10f, 2, 6, 0x0001_0000)],
            14,
        ));
        assert_eq!(b.len(), 38);
        // The IFD at byte 2 has 42 entries (the bytes `*\0`), from 4 to 508. Entry 3, at 40, is DateTimeOriginal.
        b.resize(40, 0);
        b.extend(ifd(&[(0x9003, 2, 5000, 600)], 0)[2..14].to_vec());
        b.resize(600, 0);
        b.extend(b"2024:05:01 12:30:00");
        b.resize(0x0001_0000, 0);
        b.extend(b"Canon\0");
        // An empty Exif IFD at 0x0002_0002, which the first walk reads.
        b.resize(0x0002_0002 + 6, 0);
        let m = read_exif(&mut Cursor::new(b), 8 << 20);
        assert_eq!(m.capture, None);
    }

    fn raw(tiff: Vec<u8>) -> bool {
        is_tiff_raw(&mut Cursor::new(tiff))
    }

    /// Each RAW mark, and the controls: a plain TIFF, NewSubfileType 0, a Make of another maker, and a TIFF with
    /// `CR` in a pad before IFD0 but no CR2 version.
    #[test]
    fn tiff_raw_marks() {
        let one =
            |tag, typ, value| tiff_1x1(&[], &[TiffEntry::inline(tag, typ, 1, value)], &[], &[]);
        let make = |name: &str| {
            let mut tail = name.as_bytes().to_vec();
            tail.push(0);
            tiff_1x1(&[], &[ascii_entry(0x10f, tail.len() as u32, 0)], &[], &tail)
        };
        assert!(!raw(tiff_1x1(&[], &[], &[], &[])));
        assert!(raw(one(0xc612, 1, 0x0104)));
        assert!(raw(one(0x14a, 4, 100)));
        assert!(raw(one(0xfe, 4, 1)));
        assert!(!raw(one(0xfe, 4, 0)));
        for m in [
            "NIKON CORPORATION",
            "SONY",
            "PENTAX Corporation",
            "OLYMPUS",
            "FUJIFILM",
            "Panasonic",
        ] {
            assert!(raw(make(m)), "{m}");
        }
        assert!(!raw(make("Canon")));
        assert!(raw(tiff_1x1(b"CR\x02\0\0\0\0\0", &[], &[], &[])));
        assert!(!raw(tiff_1x1(b"CR\0\0\0\0\0\0", &[], &[], &[])));
        assert!(!raw(Vec::new()));
    }

    const UUID: &str = "4F2A1C3E-0B7D-4E21-9A35-6C8D2F1E0A47";

    fn note(bytes: Vec<u8>) -> Meta {
        exif_of(Fx {
            maker_note: Some(bytes),
            ..Fx::default()
        })
    }

    /// Each burst tag of a synthesised JPEG: SubSecTimeOriginal, BodySerialNumber, Apple BurstUUID and Panasonic
    /// SequenceNumber. Controls: a file with no such tag gives `None`, and a Panasonic SequenceNumber of 0 is no
    /// series.
    #[test]
    fn burst_tags() {
        let m = exif_of(Fx {
            subsec: Some("12".into()),
            body_serial: Some("033021001234".into()),
            maker_note: Some(apple_maker_note(UUID.as_bytes())),
            ..Fx::default()
        });
        assert_eq!(m.subsec_ms, Some(120));
        assert_eq!(m.body_serial.as_deref(), Some("033021001234"));
        assert_eq!(m.burst_id.as_deref(), Some(UUID));
        assert_eq!(m.seq_no, None);
        assert_eq!(note(panasonic_maker_note(3)).seq_no, Some(3));
        assert_eq!(note(panasonic_maker_note(0)).seq_no, None);
        let none = exif_of(Fx::default());
        assert_eq!(
            (none.subsec_ms, none.burst_id, none.seq_no, none.body_serial),
            (None, None, None, None)
        );
    }

    /// SubSecTimeOriginal: digits only, the first 3 digits, zeros added on the right. A sign, a point, a letter or
    /// an empty value is `None`.
    #[test]
    fn subsec_values() {
        let ms = |s: &str| {
            exif_of(Fx {
                subsec: Some(s.into()),
                ..Fx::default()
            })
            .subsec_ms
        };
        for (s, want) in [
            ("5", Some(500)),
            ("07", Some(70)),
            ("123", Some(123)),
            ("999999", Some(999)),
            ("000", Some(0)),
            ("12 ", Some(120)),
            ("", None),
            ("1a", None),
            ("-1", None),
            ("+5", None),
            ("1.5", None),
            ("\u{663}", None),
        ] {
            assert_eq!(ms(s), want, "{s:?}");
        }
    }

    /// An identifier has 1 to `MAX_ID` ASCII graphic bytes. Too long, a non-ASCII byte and a blank inside give
    /// `None`. Controls: `MAX_ID` bytes pass, and blanks at the ends are removed.
    #[test]
    fn malformed_ids() {
        let serial = |s: &str| {
            exif_of(Fx {
                body_serial: Some(s.into()),
                ..Fx::default()
            })
            .body_serial
        };
        let burst = |s: &[u8]| note(apple_maker_note(s)).burst_id;
        let max = "A".repeat(MAX_ID);
        assert_eq!(serial(&max), Some(max.clone()));
        assert_eq!(burst(max.as_bytes()), Some(max.clone()));
        assert_eq!(serial(" 12 "), Some("12".into()));
        assert_eq!(burst(b"1"), Some("1".into()));
        let long = "A".repeat(MAX_ID + 1);
        assert_eq!(serial(&long), None);
        assert_eq!(burst(long.as_bytes()), None);
        assert_eq!(serial("caf\u{e9}"), None);
        assert_eq!(burst("caf\u{e9}".as_bytes()), None);
        assert_eq!(burst(b"a\xffb"), None);
        assert_eq!(serial("a b"), None);
        assert_eq!(burst(b"a\x1bb"), None);
        assert_eq!(burst(b""), None);
    }

    /// The drive mode of a whole file: the offset in a Canon MakerNote counts from the start of the EXIF block. Controls: a mode for
    /// a series, and the same note of another maker.
    #[test]
    fn canon_single_shot_of_a_file() {
        const MARK: [u8; 10] = *b"\x00\x0cdrivemod";
        let file = |make: &str, at: u32, mode: u8| {
            let data = [&MARK[..], &[0, mode]].concat();
            jpeg_bytes(
                8,
                8,
                &Fx {
                    make: Some(make.into()),
                    maker_note: Some(maker_note_ifd(&[], &[(1, 3, 6, at.to_be_bytes())], &data)),
                    ..Fx::default()
                },
            )
        };
        let place = |b: &[u8], what: &[u8]| b.windows(what.len()).position(|w| w == what);
        let first = file("Canon", 0, 0);
        let at = place(&first, &MARK).unwrap() - place(&first, b"MM\0*").unwrap();
        let single = |make, mode| {
            read_exif(&mut Cursor::new(file(make, at as u32, mode)), u64::MAX).single_shot
        };
        assert!(single("Canon", 0));
        assert!(!single("Canon", 5));
        assert!(!single("Sonya", 0));
    }

    /// Canon ContinuousDrive in both byte orders: single, silent single and series. Controls: a list that is too
    /// short, another type, an offset past the end and the largest offset, and an IFD that is cut.
    #[test]
    fn canon_drive_mode() {
        let drive = |le: bool, typ: u16, count: u32, at: u32, mode: u16| {
            let b16 = |v: u16| if le { v.to_le_bytes() } else { v.to_be_bytes() };
            let b32 = |v: u32| if le { v.to_le_bytes() } else { v.to_be_bytes() };
            let mut exif = vec![0xff; 20];
            exif.extend([0, 7, 7, 7, 7].map(b16).concat());
            exif.extend(b16(mode));
            let mut note = [b16(1), b16(1), b16(typ)].concat();
            note.extend([b32(count), b32(at)].concat());
            (canon_single(&exif, &note, Tiff { le }), note, exif)
        };
        for le in [true, false] {
            let single = |m: &u16| drive(le, 3, 6, 20, *m).0 == Some(true);
            let modes: Vec<u16> = (0..11).filter(single).collect();
            assert_eq!(modes, [0, 6, 9], "{le}");
            assert_eq!(drive(le, 3, 6, 20, 5).0, Some(false));
            assert_eq!(drive(le, 3, 5, 20, 0).0, None);
            assert_eq!(drive(le, 4, 6, 20, 0).0, None);
            for at in [21, 22, 0x7fff_ffff, u32::MAX] {
                assert_eq!(drive(le, 3, 6, at, 0).0, None, "{at}");
            }
            let (_, note, exif) = drive(le, 3, 6, 20, 0);
            for n in 0..note.len() {
                assert_eq!(canon_single(&exif, &note[..n], Tiff { le }), None);
            }
        }
    }

    /// The BurstUUID entry of an Apple MakerNote with its value outside the MakerNote: an offset past the end, a
    /// count past the end, and a count that overflows. Each gives `None` and no panic. Another byte order, a type
    /// that is not ASCII and a bad head give `None` too. Control: the same note with its real offset, and in `II`
    /// order.
    #[test]
    fn apple_note_out_of_bounds() {
        let at = (APPLE_NOTE_HEAD.len() + 18) as u32;
        let uuid = UUID.as_bytes();
        let one = |typ, count: u32, value: u32| {
            note(maker_note_ifd(
                APPLE_NOTE_HEAD,
                &[(0x000b, typ, count, value.to_be_bytes())],
                uuid,
            ))
            .burst_id
        };
        let n = uuid.len() as u32;
        assert_eq!(one(2, n, at).as_deref(), Some(UUID));
        assert_eq!(one(2, n, at + 1), None);
        assert_eq!(one(2, n + 1, at), None);
        assert_eq!(one(2, n, u32::MAX), None);
        assert_eq!(one(2, u32::MAX, at), None);
        assert_eq!(one(7, n, at), None);
        let mut le = apple_maker_note(uuid);
        le[12..14].copy_from_slice(b"II");
        assert_eq!(note(le.clone()).burst_id, None);
        // The same note in `II` order: the entry count, the tag, the type, the count and the offset swapped.
        for r in [14..16, 16..18, 18..20, 20..24, 24..28] {
            le[r].reverse();
        }
        assert_eq!(note(le.clone()).burst_id.as_deref(), Some(UUID));
        le[12..14].copy_from_slice(b"XX");
        assert_eq!(note(le).burst_id, None);
        // A MakerNote cut inside the entry, and one cut inside the entry count.
        let full = apple_maker_note(uuid);
        assert_eq!(note(full[..20].to_vec()).burst_id, None);
        assert_eq!(note(full[..15].to_vec()).burst_id, None);
    }

    /// A MakerNote IFD with more than `MAX_NOTE_ENTRIES` entries gives `None`: the BurstUUID entry comes
    /// after `MAX_NOTE_ENTRIES` other entries, and an entry count of 65,535 with a short note. Control: the same
    /// note with `MAX_NOTE_ENTRIES` entries in total gives the identifier.
    #[test]
    fn note_entry_count_bomb() {
        let with = |others: usize| {
            let mut e = vec![(0x0001, 4, 1, [0; 4]); others];
            e.push((0x000b, 2, 4, *b"abc\0"));
            note(maker_note_ifd(APPLE_NOTE_HEAD, &e, &[])).burst_id
        };
        assert_eq!(with(MAX_NOTE_ENTRIES - 1).as_deref(), Some("abc"));
        assert_eq!(with(MAX_NOTE_ENTRIES), None);
        let mut bomb = apple_maker_note(UUID.as_bytes());
        bomb[14..16].copy_from_slice(&u16::MAX.to_be_bytes());
        assert_eq!(note(bomb).burst_id, None);
    }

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

    const BURST_NAME: &[u8] = b"Burst_Shot_Info";

    /// `samsung_burst` on a JPEG with `trailer`, and the bytes that it read.
    fn sef(trailer: &[u8]) -> (Option<String>, u64) {
        let mut file = jpeg_bytes(8, 8, &Fx::default());
        file.extend_from_slice(trailer);
        let mut r = Counted(Cursor::new(file), 0);
        (samsung_burst(&mut r), r.1)
    }

    /// The `Burst_Shot_Info` entry among other entries of a Samsung trailer. Controls: a trailer without the entry,
    /// a file without a trailer, and an empty file give `None`.
    #[test]
    fn samsung_trailer_burst() {
        let t = samsung_trailer(&[
            (0x0cc1, b"Color_Display_P3", b"P3\0"),
            (0x09e0, BURST_NAME, b"725734385"),
            (0x0a01, b"Image_UTC_Data", b"1700000000000"),
        ]);
        assert_eq!(sef(&t).0.as_deref(), Some("725734385"));
        let t = samsung_trailer(&[(0x0a01, b"Image_UTC_Data", b"1700000000000")]);
        assert_eq!(sef(&t).0, None);
        assert_eq!(sef(&[]).0, None);
        assert_eq!(samsung_burst(&mut Cursor::new(Vec::new())), None);
    }

    /// A hostile Samsung trailer: a directory length above the cap, an entry count above the directory, an entry
    /// that points before the file start or overlaps the directory, a value that is too long or not ASCII graphic, a
    /// large entry and a name length past the data. Each gives `None`, reads at most a few KiB and does not panic.
    /// Controls: the good trailer of each case, and `MAX_SEF_ENTRIES` entries with the burst entry last.
    #[test]
    fn samsung_trailer_hostile() {
        let good = samsung_trailer(&[(0x09e0, BURST_NAME, b"1234")]);
        let n = good.len();
        // The directory: `SEFH` at n - 32, its entry at n - 20, the length at n - 8.
        let (dir, entry) = (n - 32, n - 20);
        let with = |at: usize, v: u32| {
            let mut t = good.clone();
            t[at..at + 4].copy_from_slice(&v.to_le_bytes());
            sef(&t)
        };
        assert_eq!(sef(&good).0.as_deref(), Some("1234"));
        let cases = [
            ("directory length", n - 8, 12 + 12 * (MAX_SEF_ENTRIES + 1)),
            ("directory length short", n - 8, 8),
            ("entry count", dir + 8, 2),
            ("entry count bomb", dir + 8, u32::MAX),
            ("offset before the file", entry + 4, u32::MAX),
            ("offset into the directory", entry + 4, 4),
            ("large entry", entry + 8, 1 << 30),
            ("size below the name", entry + 8, 8),
        ];
        for (name, at, v) in cases {
            let (id, read) = with(at, v);
            assert_eq!(id, None, "{name}");
            assert!(read < 4096, "{name}: {read} bytes");
        }
        // A name length that points past the data.
        let mut t = good.clone();
        t[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(sef(&t).0, None);
        let long = [b'7'; MAX_ID + 1];
        for v in [&long[..], b"12 34", b"12\xff", b""] {
            assert_eq!(sef(&samsung_trailer(&[(0x09e0, BURST_NAME, v)])).0, None);
        }
        // A large entry with the burst name is skipped before its data is read.
        let big = vec![b'7'; 100_000];
        let (id, read) = sef(&samsung_trailer(&[(0x09e0, BURST_NAME, &big)]));
        assert_eq!(id, None);
        assert!(read < 4096, "{read} bytes");
        let max = [b'7'; MAX_ID];
        assert!(
            sef(&samsung_trailer(&[(0x09e0, BURST_NAME, &max)]))
                .0
                .is_some()
        );
        let many = |count: u32| {
            let mut e = vec![(0x0aa1, &b"MCC_Data"[..], &b"232"[..]); count as usize - 1];
            e.push((0x09e0, BURST_NAME, b"1234"));
            sef(&samsung_trailer(&e))
        };
        let (id, read) = many(MAX_SEF_ENTRIES);
        assert_eq!(id.as_deref(), Some("1234"));
        assert!(read < 8192, "{read} bytes");
        assert_eq!(many(MAX_SEF_ENTRIES + 1).0, None);
    }
}
