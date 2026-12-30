//! The structure of a RAW file in a TIFF container (REQ-MED-010 to REQ-MED-013): the size of the photo and the embedded
//! JPEG preview, from an own walk of the IFDs, and the decode of the raw data with rawler. The walk does not use
//! rawler, so a file that makes rawler panic still gives its preview.
//!
//! The file is hostile. The walk reads at most [`MAX_IFDS`] IFDs of [`MAX_ENTRIES`] entries, and a value only when its
//! count is below the limit of the caller.

use std::cell::Cell;
use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;
use std::panic::{self, AssertUnwindSafe, catch_unwind};
use std::sync::Once;

use image::{DynamicImage, ImageBuffer};
use rawler::RawImageData;
use rawler::cfa::{CFA_COLOR_B, CFA_COLOR_G, CFA_COLOR_R};
use rawler::decoders::{FormatHint, RawDecodeParams};
use rawler::decompressors::ljpeg::LjpegDecompressor;
use rawler::imgop::develop::{Intermediate, RawDevelop};
use rawler::imgop::sensor::SensorType;
use rawler::rawimage::{BlackLevel, RawPhotometricInterpretation};
use rawler::rawsource::RawSource;

use crate::dngops;
use crate::meta::Tiff;
use crate::tone::{self, Look};

/// The IFDs that the walk reads: IFD0, its chain, and the SubIFDs of each of them.
const MAX_IFDS: usize = 32;
const MAX_ENTRIES: usize = 1024;
/// The entries that rawler reads in an IFD.
const RAWLER_ENTRIES: usize = 4096;
/// The strips or tiles of the raw data.
const MAX_STRIPS: usize = 65_536;
/// The markers of a JPEG before its frame header.
const MAX_MARKERS: usize = 256;
/// The most pixels of raw data. rawler and the development need up to 30 bytes for each pixel, and the address space of
/// the helper is 4 GiB.
pub const MAX_RAW_PIXELS: u64 = 100_000_000;
/// The smallest side of pattern data. rawler reads outside its buffer below it.
const MIN_PATTERN: u32 = 7;
const TOO_SMALL: &str = "raw data of less than 7 pixels on a side";
const BAD_IFD: &str = "an IFD of the file is damaged";
/// The largest file that the decoder reads into memory.
pub const MAX_RAW_FILE: u64 = 512 << 20;

/// The decoders of rawler that a file can use. None of them uses an index from the file with no check. The others do not get the
/// file: RW2 and IIQ write at a place that the file gives, with no check. KDC has an index with no check that is not from
/// the file, and the rest has no test.
const FORMATS: [FormatHint; 12] = [
    FormatHint::DNG,
    FormatHint::CR2,
    // Also NRW.
    FormatHint::NEF,
    FormatHint::ARW,
    FormatHint::PEF,
    FormatHint::MEF,
    FormatHint::SRW,
    // 3FR.
    FormatHint::TFR,
    FormatHint::ERF,
    FormatHint::DCR,
    FormatHint::DCS,
    FormatHint::MOS,
];

pub(crate) const LINEAR_RAW: f64 = 34892.0;

/// One IFD: its byte order and its entries of 12 bytes.
#[derive(Clone, Debug)]
pub(crate) struct Ifd {
    pub t: Tiff,
    entries: Vec<[u8; 12]>,
}

impl Ifd {
    /// The IFD at `at` and the offset of the next one. `None` when it leaves the file or has more than [`MAX_ENTRIES`].
    fn read<R: Read + Seek>(r: &mut R, t: Tiff, at: u64) -> Option<(Self, u32)> {
        let mut n = [0; 2];
        r.seek(SeekFrom::Start(at)).ok()?;
        r.read_exact(&mut n).ok()?;
        let n = usize::from(t.u16(&n));
        if n > MAX_ENTRIES {
            return None;
        }
        let mut b = vec![0; 12 * n];
        r.read_exact(&mut b).ok()?;
        let mut next = [0; 4];
        // Some files end after the last entry.
        let next = r.read_exact(&mut next).map_or(0, |()| t.u32(&next));
        let entries = b.as_chunks::<12>().0.to_vec();
        Some((Self { t, entries }, next))
    }

    pub fn has(&self, tag: u16) -> bool {
        self.entries.iter().any(|e| self.t.u16(e) == tag)
    }

    /// The type and the value bytes of `tag`, at most `max` bytes.
    fn value<R: Read + Seek>(&self, r: &mut R, tag: u16, max: usize) -> Option<(u16, Vec<u8>)> {
        let e = self.entries.iter().find(|e| self.t.u16(&e[..]) == tag)?;
        let (typ, count) = (self.t.u16(&e[2..]), self.t.u32(&e[4..]) as usize);
        let len = count.checked_mul(match typ {
            1 | 2 | 6 | 7 => 1,
            3 | 8 => 2,
            4 | 9 | 11 | 13 => 4,
            5 | 10 | 12 => 8,
            _ => return None,
        })?;
        if len > max {
            return None;
        }
        let mut b = vec![0; len];
        if len <= 4 {
            b.copy_from_slice(&e[8..8 + len]);
        } else {
            r.seek(SeekFrom::Start(self.t.u32(&e[8..]).into())).ok()?;
            r.read_exact(&mut b).ok()?;
        }
        Some((typ, b))
    }

    /// The bytes of a BYTE or UNDEFINED value.
    pub fn bytes<R: Read + Seek>(&self, r: &mut R, tag: u16, max: usize) -> Option<Vec<u8>> {
        let (typ, b) = self.value(r, tag, max)?;
        matches!(typ, 1 | 7).then_some(b)
    }

    /// The numbers of a value, at most `max`. A rational with the denominator 0 is not finite.
    pub fn nums<R: Read + Seek>(&self, r: &mut R, tag: u16, max: usize) -> Option<Vec<f64>> {
        let (typ, b) = self.value(r, tag, max * 8)?;
        let t = self.t;
        let (n2, n4, n8) = (
            b.as_chunks::<2>().0.iter(),
            b.as_chunks::<4>().0.iter(),
            b.as_chunks::<8>().0.iter(),
        );
        let int = |b: &[u8]| f64::from(t.u32(b) as i32);
        let v: Vec<f64> = match typ {
            1 | 7 => b.iter().map(|&b| b.into()).collect(),
            3 => n2.map(|b| t.u16(b).into()).collect(),
            4 | 13 => n4.map(|b| t.u32(b).into()).collect(),
            9 => n4.map(|b| int(b)).collect(),
            11 => n4.map(|b| f32::from_bits(t.u32(b)).into()).collect(),
            5 => n8
                .map(|b| f64::from(t.u32(b)) / f64::from(t.u32(&b[4..])))
                .collect(),
            10 => n8.map(|b| int(b) / int(&b[4..])).collect(),
            12 => n8.map(|b| t.f64(b)).collect(),
            _ => return None,
        };
        (!v.is_empty() && v.len() <= max).then_some(v)
    }

    /// The first number of a value with at most 16 numbers.
    pub fn num<R: Read + Seek>(&self, r: &mut R, tag: u16) -> Option<f64> {
        self.nums(r, tag, 16).map(|v| v[0])
    }
}

/// A rectangle in pixels of the raw data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// The raw data of a DNG.
#[derive(Clone, Debug)]
pub(crate) struct Main {
    pub ifd: Ifd,
    pub width: u32,
    pub height: u32,
    /// The area with light. The positions of a gain map and a gain table count from it.
    pub active: Rect,
    /// The area of the photo.
    pub crop: Rect,
    /// 3 linear samples for each pixel. The other files have one, with a colour filter pattern.
    pub linear: bool,
}

/// An embedded JPEG: its bytes in the file and the size in its frame header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Jpeg {
    pub offset: u64,
    pub len: u64,
    pub width: u32,
    pub height: u32,
}

/// The structure of a RAW file.
#[derive(Clone, Debug)]
pub struct Raw {
    pub dng: bool,
    /// IFD0. The colour tags of a DNG are here.
    pub(crate) root: Ifd,
    pub(crate) main: Option<Main>,
    /// The largest embedded JPEG that a common JPEG decoder reads.
    pub preview: Option<Jpeg>,
}

impl Raw {
    /// The stored size of the photo in a DNG. `None` for the other formats ([`Raw::size`] asks rawler) and for a DNG
    /// whose structure is not valid.
    pub(crate) fn dng_size(&self) -> Option<(u32, u32)> {
        self.main.as_ref().map(|m| (m.crop.w, m.crop.h))
    }

    /// Reads the structure. `len` is the length of the file. `None` when the file has no TIFF header or no IFD0.
    pub fn read<R: Read + Seek>(r: &mut R, len: u64) -> Option<Self> {
        let mut h = [0; 8];
        r.seek(SeekFrom::Start(0)).ok()?;
        r.read_exact(&mut h).ok()?;
        let (t, ifd0) = Tiff::header(&h)?;
        let (mut ifds, mut at) = (Vec::new(), ifd0);
        // The order of rawler: each IFD of the chain, then its SubIFDs.
        while at != 0 && ifds.len() < MAX_IFDS {
            let Some((ifd, next)) = Ifd::read(r, t, at.into()) else {
                break;
            };
            let subs = ifd.nums(r, 0x14a, MAX_IFDS).unwrap_or_default();
            ifds.push(ifd);
            for sub in subs {
                if ifds.len() < MAX_IFDS
                    && let Some((ifd, _)) = Ifd::read(r, t, sub as u64)
                {
                    ifds.push(ifd);
                }
            }
            at = next;
        }
        let root = ifds.first()?.clone();
        let dng = root.has(0xc612);
        let main = dng.then(|| {
            let ifd = ifds.iter().find(|i| {
                let small = i.num(r, 0xfe).is_some_and(|v| v as u32 & 1 == 1);
                !small
                    && (i.num(r, 0x103))
                        .is_some_and(|c| [1.0, 7.0, 8.0, 34892.0, 52546.0].contains(&c))
            })?;
            main(r, ifd)
        });
        let mut preview: Option<Jpeg> = None;
        for i in &ifds {
            for j in jpegs(r, i, len) {
                let area = |j: &Jpeg| u64::from(j.width) * u64::from(j.height);
                if preview.as_ref().is_none_or(|p| area(p) < area(&j)) {
                    preview = Some(j);
                }
            }
        }
        Some(Self {
            dng,
            root,
            main: main.flatten(),
            preview,
        })
    }

    /// The stored size of the photo: for a DNG from its tags, else from rawler, which reads `file` and decodes no
    /// pixels.
    pub fn size(
        &self,
        file: impl FnOnce() -> Result<Vec<u8>, String>,
    ) -> Result<(u32, u32), String> {
        if self.dng {
            return self
                .dng_size()
                .ok_or_else(|| "the raw data is not valid".into());
        }
        let img = raw_image(file()?, true)?;
        let d = match img.crop_area.or(img.active_area) {
            Some(area) => area.d,
            None => img.dim(),
        };
        let area = (d.w as u64).saturating_mul(d.h as u64);
        if area == 0 || area > MAX_RAW_PIXELS {
            return Err(format!("{} x {} raw pixels", d.w, d.h));
        }
        Ok((d.w as u32, d.h as u32))
    }

    /// Decodes the raw data of `file` and gives the photo with the sRGB curve, not turned. It gets the brightness of
    /// `preview` when both show the same picture.
    pub fn develop(&self, file: Vec<u8>, preview: Option<&Look>) -> Result<DynamicImage, String> {
        let linear = match &self.main {
            Some(m) if m.linear => Some(dngops::Ops::read(
                &mut std::io::Cursor::new(&file),
                self,
                m,
            )?),
            Some(_) => None,
            None if self.dng => return Err("the raw data is not valid".into()),
            None => None,
        };
        if let Some(m) = &self.main
            && let Some((strip, rows)) = restarts(&file, m)?
        {
            let data = guard(|| ljpeg_parts(&file[strip], m, rows))?;
            drop(file);
            let ops = linear.ok_or("restart intervals in pattern data")?;
            return ops.render(&data, m, preview).map(DynamicImage::ImageRgb8);
        }
        let mut img = raw_image(file, false)?;
        // The small RAW formats of Canon (sRAW, mRAW) have no black level in their samples. rawler subtracts the level of
        // the full format again, and the dark parts become black and green.
        if !self.dng && img.cpp == 3 && img.clean_make == "Canon" {
            img.blacklevel = BlackLevel::new(&[0u16; 3], 1, 1, 3);
        }
        if let (Some(ops), Some(m)) = (linear, &self.main) {
            let RawImageData::Integer(data) = &img.data else {
                return Err("linear raw data with float samples".into());
            };
            return ops.render(data, m, preview).map(DynamicImage::ImageRgb8);
        }
        let (w, h) = (img.active_area).map_or((img.width, img.height), |a| (a.d.w, a.d.h));
        if w.min(h) < MIN_PATTERN as usize {
            return Err(TOO_SMALL.into());
        }
        // rawler reads the samples of a 6 x 6 pattern with no check. It takes the last one of two equal tags, and the walk
        // takes the first one.
        if let Some(a) = img.active_area
            && (a.p.x.saturating_add(a.d.w) > img.width || a.p.y.saturating_add(a.d.h) > img.height)
        {
            return Err("the active area is not inside the raw data".into());
        }
        // For each other 2 x 2 pattern, the threads of rawler can read pixels that another thread writes. The picture is
        // then another one at each decode.
        if let RawPhotometricInterpretation::Cfa(c) = &img.photometric
            && c.sensor == SensorType::Bayer
            && c.cfa.is_rgb()
            && !bayer(|y, x| c.cfa.color_at(y, x))
        {
            return Err("the colour pattern is not a Bayer pattern".into());
        }
        guard(|| {
            let out = RawDevelop::default()
                .develop_intermediate(&img)
                .map_err(|e| e.to_string())?;
            drop(img);
            let d = out.dim();
            let (w, h) = (d.w as u32, d.h as u32);
            let look = |at: &dyn Fn(usize) -> [f32; 3]| {
                let look = Look::new((w, h), |points, y| {
                    tone::row(points, w, |x| at(y * w as usize + x));
                });
                look.curve(preview?)
            };
            let curve = match &out {
                Intermediate::Monochrome(p) => look(&|i| [p.data[i]; 3]),
                Intermediate::ThreeColor(p) => look(&|i| p.data[i]),
                Intermediate::FourColor(_) => None,
            };
            let to8 = |v: f32| {
                let v = v.clamp(0.0, 1.0);
                (curve.as_ref().map_or(v, |c| c.at(v)) * 255.0).round() as u8
            };
            let out = match out {
                Intermediate::Monochrome(p) => {
                    let v = p.data.iter().map(|&v| to8(v)).collect();
                    ImageBuffer::from_raw(w, h, v).map(DynamicImage::ImageLuma8)
                }
                Intermediate::ThreeColor(p) => {
                    let v = p.data.iter().flatten().map(|&v| to8(v)).collect();
                    ImageBuffer::from_raw(w, h, v).map(DynamicImage::ImageRgb8)
                }
                Intermediate::FourColor(_) => return Err("raw data with 4 colours".into()),
            };
            out.ok_or_else(|| "the developed photo has a bad size".into())
        })
    }
}

/// True when the colours `at` (row, column) are 2 x 2 samples that repeat: green on one diagonal, red and blue on the other.
/// The pattern of rawler has 48 x 48 entries, and it repeats after them.
fn bayer(at: impl Fn(usize, usize) -> usize) -> bool {
    let repeats = (0..48).all(|y| (0..48).all(|x| at(y, x) == at(y % 2, x % 2)));
    let (a, b) = ([at(0, 0), at(1, 1)], [at(0, 1), at(1, 0)]);
    let green = |d: [usize; 2]| d == [CFA_COLOR_G; 2];
    let other = |d: [usize; 2]| d == [CFA_COLOR_R, CFA_COLOR_B] || d == [CFA_COLOR_B, CFA_COLOR_R];
    repeats && ((green(a) && other(b)) || (green(b) && other(a)))
}

/// Scales a large picture down to `side` pixels on its long side. For 12 megapixels it needs a fraction of the time of
/// `DynamicImage::thumbnail`. A picture that it cannot scale comes back as it is.
pub fn shrink(img: DynamicImage, side: u32) -> DynamicImage {
    use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer, images};
    let long = img.width().max(img.height());
    let DynamicImage::ImageRgb8(rgb) = &img else {
        return img;
    };
    if long <= side {
        return img;
    }
    let scale = |v: u32| (u64::from(v) * u64::from(side) / u64::from(long)).max(1) as u32;
    let (w, h) = (scale(rgb.width()), scale(rgb.height()));
    let mut out = images::Image::new(w, h, PixelType::U8x3);
    let alg = ResizeAlg::Convolution(FilterType::Box);
    let done =
        images::ImageRef::new(rgb.width(), rgb.height(), rgb, PixelType::U8x3).is_ok_and(|src| {
            let opt = ResizeOptions::new().resize_alg(alg);
            Resizer::new().resize(&src, &mut out, &opt).is_ok()
        });
    match image::RgbImage::from_raw(w, h, out.into_vec()) {
        Some(small) if done => small.into(),
        _ => img,
    }
}

thread_local! {
    /// This thread is in [`guard`]: the panic hook prints nothing.
    static QUIET: Cell<bool> = const { Cell::new(false) };
}

/// For a thread that only runs parts of a decoder, for example a thread of its pool: a panic there prints nothing, as
/// in [`guard`]. The pool gives the panic to the thread of [`guard`].
pub fn quiet_thread() {
    QUIET.set(true);
}

/// Runs a part of rawler or heifer. rawler panics on odd input: the panic becomes an error with its text, and prints nothing. The
/// lines of many damaged files would spend the log budget of the helper slot, which ends the helper at a good file. An
/// abort and a hang still end the helper.
pub(crate) fn guard<T>(f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    static HOOK: Once = Once::new();
    HOOK.call_once(|| {
        let next = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            if !QUIET.get() {
                next(info);
            }
        }));
    });
    let was = QUIET.replace(true);
    let r = catch_unwind(AssertUnwindSafe(f));
    QUIET.set(was);
    r.unwrap_or_else(|p| {
        let text = (p.downcast_ref::<String>().map(String::as_str))
            .or_else(|| p.downcast_ref::<&str>().copied())
            .unwrap_or("panic");
        Err(format!("the decoder failed: {text}"))
    })
}

/// Makes a file safe for the IFD reader of rawler, which has no limits:
///
/// - It allocates the size that the count of an entry states before it reads the value, and a failed allocation ends the
///   helper. An entry whose value leaves the file gets the offset `u32::MAX`. rawler refuses this offset before the
///   allocation, and it skips an entry in both cases.
/// - It follows a chain of IFDs with no end. The chain ends at an IFD that the walk visited, and at [`MAX_IFDS`].
///
/// The walk reads the IFDs of the chain and their direct children, at most [`MAX_IFDS`]. It does not read maker notes,
/// pointers of an unusual type, and children above the limit. IFDs can also overlap, so that a change of one makes a new
/// entry in another. The address space and the deadline of the helper bound these.
fn defuse(file: &mut [u8]) -> Result<(), String> {
    let Some((t, ifd0)) = file.get(..8).and_then(Tiff::header) else {
        return Ok(());
    };
    let len = file.len() as u64;
    // The offset of each IFD, and if it is in the chain.
    let mut ifds = vec![(ifd0, true)];
    let mut i = 0;
    while let Some(&(at, chain)) = ifds.get(i) {
        i += 1;
        let Some(n) = file.get(at as usize..).filter(|b| b.len() > 2) else {
            continue;
        };
        let n = usize::from(t.u16(n));
        let start = at as usize + 2;
        let end = start + 12 * n;
        let last = end.min(file.len());
        // The place of a list of children, or of the child in the entry.
        let mut lists = vec![];
        let mut bad = 0;
        for (i, e) in (file[start..last].as_chunks_mut::<12>().0.iter_mut()).enumerate() {
            let (tag, typ, count) = (t.u16(&*e), t.u16(&e[2..]), t.u32(&e[4..]));
            let shift = match typ {
                3 | 8 => 1,
                4 | 9 | 11 => 2,
                5 | 10 | 12 => 3,
                _ => 0,
            };
            let (size, value) = (u64::from(count) << shift, t.u32(&e[8..]));
            if size > 4 && u64::from(value) + size > len {
                e[8..].fill(0xff);
                bad += 1;
                // rawler leaves the IFD here, and takes the next IFD from the wrong place.
                if chain && bad == 5 {
                    return Err(BAD_IFD.into());
                }
                continue;
            }
            bad = 0;
            let child = chain && [0x14a, 0x8769, 0x8773, 0x8825].contains(&tag);
            if child && lists.len() < MAX_IFDS {
                lists.push(match typ {
                    4 if size > 4 => {
                        let size = (size as usize).min(4 * MAX_IFDS);
                        value as usize..value as usize + size
                    }
                    _ => start + 12 * i + 8..start + 12 * i + 12,
                });
            }
        }
        if !chain {
            continue;
        }
        if n > RAWLER_ENTRIES {
            return Err(BAD_IFD.into());
        }
        if let Some(b) = file.get_mut(end..end + 4) {
            let next = (t.u32(b), true);
            if next.0 != 0 && !ifds.contains(&next) && ifds.len() < MAX_IFDS {
                ifds.push(next);
            } else {
                b.fill(0);
            }
        }
        for b in lists.into_iter().flat_map(|l| file[l].as_chunks::<4>().0) {
            if ifds.len() < MAX_IFDS {
                ifds.push((t.u32(b), false));
            }
        }
    }
    Ok(())
}

/// The raw data of `file`. With `dummy`, most decoders give the sizes and no pixels.
fn raw_image(mut file: Vec<u8>, dummy: bool) -> Result<rawler::RawImage, String> {
    defuse(&mut file)?;
    guard(|| {
        let src = RawSource::new_from_shared_vec(std::sync::Arc::new(file));
        let decoder = rawler::get_decoder(&src).map_err(|e| e.to_string())?;
        let format = decoder.format_hint();
        if !FORMATS.contains(&format) {
            return Err(format!("{format:?} RAW is not supported"));
        }
        let img = (decoder.raw_image(&src, &RawDecodeParams::default(), dummy))
            .map_err(|e| e.to_string())?;
        if (img.width as u64).saturating_mul(img.height as u64) > MAX_RAW_PIXELS {
            return Err(format!("{} x {} raw pixels", img.width, img.height));
        }
        Ok(img)
    })
}

/// The markers of a JPEG from its start to its scan: the marker, and the place of the marker and its segment.
fn segments(jpeg: &[u8]) -> Vec<(u8, Range<usize>)> {
    let mut out = vec![];
    let mut at = 2;
    while out.len() < MAX_MARKERS
        && let Some(&[0xff, m, a, b]) = jpeg.get(at..at + 4)
    {
        let end = at + 2 + usize::from(u16::from_be_bytes([a, b]));
        if end < at + 4 || end > jpeg.len() {
            break;
        }
        out.push((m, at..end));
        at = end;
        if m == 0xda {
            break;
        }
    }
    out
}

/// rawler ignores the restart intervals of a lossless JPEG and gives noise after the first one. `None` when the raw data
/// has no intervals. Else the one strip of the photo, and the rows of an interval. Samsung phones write such strips. Each
/// other layout with intervals is an error.
fn restarts(file: &[u8], m: &Main) -> Result<Option<(Range<usize>, usize)>, String> {
    let r = &mut std::io::Cursor::new(file);
    if m.ifd.num(r, 0x103) != Some(7.0) {
        return Ok(None);
    }
    let tiles = m.ifd.has(0x144);
    let (at, n) = if tiles {
        (0x144, 0x145)
    } else {
        (0x111, 0x117)
    };
    let mut list =
        |tag| (m.ifd.nums(r, tag, MAX_STRIPS)).ok_or("the list of the strips is not valid");
    let (at, n) = (list(at)?, list(n)?);
    let strips: Vec<_> = (at.iter().zip(&n))
        .map(|(&at, &n)| at as usize..(at as usize).saturating_add(n as usize))
        .collect();
    for s in &strips {
        let jpeg = file.get(s.clone()).ok_or("a strip outside the file")?;
        let interval = (segments(jpeg).iter())
            .filter(|(m, s)| *m == 0xdd && s.len() == 6)
            .map(|(_, s)| usize::from(u16::from_be_bytes([jpeg[s.start + 4], jpeg[s.start + 5]])))
            .next_back();
        let Some(interval @ 1..) = interval else {
            continue;
        };
        if tiles || strips.len() != 1 || !interval.is_multiple_of(m.width as usize) {
            return Err("restart intervals that are not whole rows of the photo".into());
        }
        return Ok(Some((s.clone(), interval / m.width as usize)));
    }
    Ok(None)
}

/// Decodes a lossless JPEG with 3 planes and a restart marker after each `rows` rows. Each part is a stream of its own:
/// it goes to rawler as a JPEG of these rows.
fn ljpeg_parts(jpeg: &[u8], m: &Main, rows: usize) -> Result<Vec<u16>, String> {
    let bad = "the lossless JPEG is not valid";
    let parts = segments(jpeg);
    let mut head = jpeg[..2].to_vec();
    let mut height = None;
    for (m, s) in &parts {
        match m {
            0xc3 => height = Some(head.len() + 5),
            0xc4 | 0xda => {}
            _ => continue,
        }
        head.extend(&jpeg[s.clone()]);
    }
    let (height, Some((0xda, scan))) = (height.ok_or(bad)?, parts.last()) else {
        return Err(bad.into());
    };
    let size = [m.height as u16, m.width as u16]
        .map(u16::to_be_bytes)
        .concat();
    if head.get(height..height + 5) != Some(&[&size[..], &[3]].concat()) {
        return Err("the lossless JPEG has another size than the photo".into());
    }
    let stride = m.width as usize * 3;
    let mut out = vec![0; stride * m.height as usize];
    let mut at = scan.end;
    let count = (m.height as usize).div_ceil(rows);
    for (i, part) in out.chunks_mut(stride * rows).enumerate() {
        let len = (jpeg[at..].windows(2))
            .position(|w| w[0] == 0xff && w[1] != 0)
            .ok_or(bad)?;
        let rows = part.len() / stride;
        head[height..height + 2].copy_from_slice(&(rows as u16).to_be_bytes());
        let one = [&head, &jpeg[at..at + len], &[0xff, 0xd9]].concat();
        LjpegDecompressor::new(&one)?.decode(part, 0, stride, stride, rows, false)?;
        at += len + 2;
        if i + 1 < count && jpeg[at - 1] != 0xd0 + (i % 8) as u8 {
            return Err(bad.into());
        }
    }
    Ok(out)
}

/// The checked sizes of the raw data of a DNG. `None` when a size is above the caps or an area is not inside the
/// other.
fn main<R: Read + Seek>(r: &mut R, ifd: &Ifd) -> Option<Main> {
    let mut int = |tag| {
        let v = ifd.num(r, tag)?;
        (0.0..=u32::MAX.into()).contains(&v).then_some(v as u32)
    };
    let (width, height) = (int(0x100)?, int(0x101)?);
    let area = |w: u32, h: u32| u64::from(w) * u64::from(h);
    if !(1..=MAX_RAW_PIXELS).contains(&area(width, height)) {
        return None;
    }
    let (spp, bits) = (int(0x115)?, int(0x102)?);
    if !(1..=32).contains(&bits) {
        return None;
    }
    // rawler allocates whole tiles.
    if let (Some(w), Some(h)) = (int(0x142), int(0x143)) {
        let (w, h) = (
            width.checked_next_multiple_of(w)?,
            height.checked_next_multiple_of(h)?,
        );
        if area(w, h) > 2 * MAX_RAW_PIXELS {
            return None;
        }
    }
    let linear = match (spp, f64::from(int(0x106)?)) {
        (3, LINEAR_RAW) => true,
        (1, _) => false,
        _ => return None,
    };
    let full = Rect {
        x: 0,
        y: 0,
        w: width,
        h: height,
    };
    let mut nums = |tag, n| match ifd.has(tag) {
        true => {
            let v = ifd.nums(r, tag, 4).filter(|v| v.len() == n)?;
            let ok = |v: &f64| (0.0..=u32::MAX.into()).contains(v);
            v.iter()
                .all(ok)
                .then(|| Some(v.iter().map(|&v| v as u32).collect::<Vec<_>>()))
        }
        false => Some(None),
    };
    // ActiveArea is top, left, bottom, right.
    let active = match nums(0xc68d, 4)? {
        Some(a) => inside(
            Rect {
                x: a[1],
                y: a[0],
                w: a[3].checked_sub(a[1])?,
                h: a[2].checked_sub(a[0])?,
            },
            full,
        )?,
        None => full,
    };
    if !linear && active.w.min(active.h) < MIN_PATTERN {
        return None;
    }
    let crop = match (nums(0xc61f, 2)?, nums(0xc620, 2)?) {
        (Some(o), Some(s)) => inside(
            Rect {
                x: active.x.checked_add(o[0])?,
                y: active.y.checked_add(o[1])?,
                w: s[0],
                h: s[1],
            },
            active,
        )?,
        _ => active,
    };
    Some(Main {
        ifd: ifd.clone(),
        width,
        height,
        active,
        crop,
        linear,
    })
}

/// `a` when it has pixels and is inside `b`.
fn inside(a: Rect, b: Rect) -> Option<Rect> {
    let ok = a.w > 0
        && a.h > 0
        && a.x >= b.x
        && a.y >= b.y
        && a.x.checked_add(a.w)? <= b.x + b.w
        && a.y.checked_add(a.h)? <= b.y + b.h;
    ok.then_some(a)
}

/// The embedded JPEG files that an IFD points to: JPEGInterchangeFormat, and one strip with a JPEG.
fn jpegs<R: Read + Seek>(r: &mut R, ifd: &Ifd, len: u64) -> Vec<Jpeg> {
    let mut found = Vec::new();
    for (at, n, strip) in [(0x201, 0x202, false), (0x111, 0x117, true)] {
        if strip && !matches!(ifd.num(r, 0x103), Some(6.0 | 7.0)) {
            continue;
        }
        let mut one = |tag| match ifd.nums(r, tag, 1)?[0] {
            v if v >= 0.0 => Some(v as u64),
            _ => None,
        };
        if let (Some(offset), Some(n)) = (one(at), one(n))
            && offset.checked_add(n).is_some_and(|end| end <= len)
            && let Some((width, height)) = jpeg_size(r, offset, n)
        {
            found.push(Jpeg {
                offset,
                len: n,
                width,
                height,
            });
        }
    }
    found
}

/// The size in the frame header of a baseline or progressive JPEG with 8 bits. `None` for a lossless JPEG, which holds
/// raw data.
fn jpeg_size<R: Read + Seek>(r: &mut R, offset: u64, len: u64) -> Option<(u32, u32)> {
    let be = |b: &[u8]| u16::from_be_bytes([b[0], b[1]]);
    let mut soi = [0; 2];
    r.seek(SeekFrom::Start(offset)).ok()?;
    r.read_exact(&mut soi).ok()?;
    if soi != [0xff, 0xd8] {
        return None;
    }
    let mut at = 2;
    for _ in 0..MAX_MARKERS {
        let mut h = [0; 9];
        if at + 9 > len {
            return None;
        }
        r.seek(SeekFrom::Start(offset + at)).ok()?;
        r.read_exact(&mut h).ok()?;
        match h[1] {
            _ if h[0] != 0xff => return None,
            0xff => at += 1,
            0xc0..=0xc2 => {
                let (height, width) = (be(&h[5..]).into(), be(&h[7..]).into());
                return (h[4] == 8 && width > 0 && height > 0).then_some((width, height));
            }
            // Another frame type, the end, or the pixels before a frame header.
            0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf | 0xd8..=0xda => return None,
            _ => at += 2 + u64::from(be(&h[2..])),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::RgbImage;
    use std::io::Cursor;
    use vernicia_testkit::fixtures::{Exif, jpeg_of, quadrants};
    use vernicia_testkit::raw::{Data, Dng, JXL_SIZE, Tag, long, mef, rw2, short};

    fn read(b: &[u8]) -> Option<Raw> {
        Raw::read(&mut Cursor::new(b), b.len() as u64)
    }

    fn dng(img: &RgbImage, data: Data, preview: Option<&[u8]>, tags: Vec<Tag>) -> Vec<u8> {
        Dng {
            img,
            data,
            preview,
            orientation: 1,
            date: None,
            tags,
        }
        .build()
        .0
    }

    /// The largest difference of a colour at the centre of the 4 quadrants.
    fn distance(a: &DynamicImage, b: &RgbImage) -> u8 {
        let a = a.to_rgb8();
        assert_eq!(a.dimensions(), b.dimensions());
        let (w, h) = a.dimensions();
        let at = [
            (w / 4, h / 4),
            (3 * w / 4, h / 4),
            (w / 4, 3 * h / 4),
            (3 * w / 4, 3 * h / 4),
        ];
        at.iter()
            .flat_map(|&(x, y)| {
                let (a, b) = (a.get_pixel(x, y).0, b.get_pixel(x, y).0);
                [0, 1, 2].map(|c| a[c].abs_diff(b[c]))
            })
            .max()
            .unwrap()
    }

    /// Each kind of raw data gives the picture of the fixture, and the preview is found. The preview has another size
    /// than the raw data, so the test cannot mistake one for the other.
    #[test]
    fn each_kind_of_raw_data_gives_the_photo() {
        // Not the full range: rawler makes a colour above the range paler.
        let mut img = quadrants(64, 48);
        img.iter_mut().for_each(|c| *c = *c / 2 + 50);
        let jpeg = jpeg_of(&quadrants(32, 24), 90, &Exif::default());
        let files = [
            ("cfa", dng(&img, Data::Cfa, Some(&jpeg), vec![])),
            ("linear", dng(&img, Data::Linear, Some(&jpeg), vec![])),
            ("restarts", dng(&img, Data::Restarts, Some(&jpeg), vec![])),
            ("mef", mef(&img, &jpeg)),
        ];
        for (name, file) in files {
            let raw = read(&file).unwrap();
            let p = raw.preview.unwrap();
            assert_eq!(
                (p.width, p.height, p.len),
                (32, 24, jpeg.len() as u64),
                "{name}"
            );
            assert_eq!(raw.size(|| Ok(file.clone())).unwrap(), (64, 48), "{name}");
            let d = distance(&raw.develop(file, None).unwrap(), &img);
            // The Mamiya has its own colour matrix in rawler: the colours are strong, and not the ones of the fixture.
            assert!(d <= if name == "mef" { 110 } else { 3 }, "{name}: {d}");
        }
    }

    /// Each kind of raw data gets the brightness of a preview of the same scene. With a preview of another scene, each
    /// byte is the one with no preview.
    #[test]
    fn the_photo_gets_the_brightness_of_the_preview() {
        let scene = |w: u32, h: u32, power: f64| {
            RgbImage::from_fn(w, h, |x, y| {
                let v =
                    0.1 + 0.8 * f64::from(x) / f64::from(w) * f64::from(y + h) / f64::from(2 * h);
                image::Rgb([(v.powf(power) * 255.0).round() as u8; 3])
            })
        };
        let look = |i: &RgbImage| Look::of_preview(i).unwrap();
        let (bright, other) = (scene(240, 180, 0.6), scene(240, 180, 0.6));
        let other = image::imageops::flip_horizontal(&other);
        let img = scene(200, 150, 1.0);
        for (name, file) in [
            ("cfa", dng(&img, Data::Cfa, None, vec![])),
            ("linear", dng(&img, Data::Linear, None, vec![])),
            ("restarts", dng(&img, Data::Restarts, None, vec![])),
            ("mef", mef(&img, &[])),
        ] {
            let raw = read(&file).unwrap();
            let develop = |l: Option<&Look>| raw.develop(file.clone(), l).unwrap().into_rgb8();
            let plain = develop(None);
            assert_eq!(develop(Some(&look(&other))), plain, "{name}");
            let got = develop(Some(&look(&bright)));
            // The Mamiya has its own colour matrix in rawler, so its grey is not the one of the fixture.
            let limit = if name == "mef" { 12.0 } else { 5.0 };
            let want = scene(200, 150, 0.6);
            let mean = |i: &RgbImage| i.iter().map(|&v| f64::from(v)).sum::<f64>() / 90_000.0;
            assert!(mean(&want) - mean(&plain) > 25.0, "{name}: control");
            let d = (mean(&got) - mean(&want)).abs();
            assert!(d < limit, "{name}: {d}");
        }
    }

    /// A restart interval that is not whole rows, a missing marker and a marker out of order: an error, not noise.
    #[test]
    fn bad_restart_intervals_are_refused() {
        let img = quadrants(64, 48);
        let good = dng(&img, Data::Restarts, None, vec![]);
        let find = |m: u8| good.windows(2).position(|w| w == [0xff, m]).unwrap();
        for (at, v) in [(find(0xdd) + 5, 1), (find(0xd2), 0), (find(0xd2) + 1, 0xd5)] {
            let mut file = good.clone();
            file[at] = v;
            let raw = read(&file).unwrap();
            assert!(raw.develop(file, None).is_err(), "{at}");
        }
    }

    /// JPEG XL raw data (compression 52546). The values of the strip are 4000 and 40000 of 65535, linear.
    #[test]
    fn jpeg_xl_raw_data_gives_the_photo() {
        let file = dng(&quadrants(JXL_SIZE.0, JXL_SIZE.1), Data::Jxl, None, vec![]);
        let raw = read(&file).unwrap();
        assert_eq!(raw.preview, None);
        let (low, high) = (70, 204);
        let want = RgbImage::from_fn(JXL_SIZE.0, JXL_SIZE.1, |x, y| {
            image::Rgb(match (x < 8, y < 6) {
                (true, true) => [high, low, low],
                (false, true) => [low, high, low],
                (true, false) => [low, low, high],
                (false, false) => [high; 3],
            })
        });
        let d = distance(&raw.develop(file, None).unwrap(), &want);
        assert!(d <= 3, "{d}");
    }

    /// The crop counts from the active area. Controls: without the tags, the photo has all pixels, and an area that is
    /// not inside the other one makes the structure not valid, with no panic at the end of the number range.
    #[test]
    fn the_crop_is_inside_the_active_area() {
        let img = quadrants(64, 48);
        let size = |tags| {
            read(&dng(&img, Data::Linear, None, tags))
                .unwrap()
                .dng_size()
        };
        let area = |v: [u32; 4]| long(0xc68d, &v);
        let crop = |o: [u32; 2], s: [u32; 2]| [long(0xc61f, &o), long(0xc620, &s)];
        assert_eq!(size(vec![]), Some((64, 48)));
        assert_eq!(size(vec![area([4, 2, 44, 62])]), Some((60, 40)));
        let [o, s] = crop([10, 8], [32, 24]);
        let tags = vec![area([4, 2, 44, 62]), o, s];
        assert_eq!(size(tags.clone()), Some((32, 24)));
        let file = dng(&img, Data::Linear, None, tags);
        let out = read(&file).unwrap().develop(file, None).unwrap().to_rgb8();
        let want = image::imageops::crop_imm(&img, 12, 12, 32, 24).to_image();
        assert_eq!(out.dimensions(), (32, 24));
        for (a, b) in out.pixels().zip(want.pixels()) {
            assert!((0..3).all(|c| a.0[c].abs_diff(b.0[c]) <= 2), "{a:?} {b:?}");
        }
        for bad in [[4, 2, 49, 62], [4, 2, 2, 62], [0, u32::MAX, 48, 64]] {
            assert_eq!(size(vec![area(bad)]), None, "{bad:?}");
        }
        for (o, s) in [
            ([60, 0], [5, 48]),
            ([u32::MAX, 0], [2, 48]),
            ([0, 0], [0, 48]),
            ([0, 0], [u32::MAX; 2]),
        ] {
            assert_eq!(size(crop(o, s).to_vec()), None, "{o:?} {s:?}");
        }
    }

    /// Sizes above the caps give no raw data, before an allocation. The preview stays.
    #[test]
    fn large_sizes_are_refused() {
        let img = quadrants(16, 16);
        let jpeg = jpeg_of(&img, 90, &Exif::default());
        for tags in [
            vec![long(0x100, &[u32::MAX]), long(0x101, &[u32::MAX])],
            vec![long(0x100, &[20_000]), long(0x101, &[5_001])],
            vec![long(0x100, &[0])],
            vec![long(0x142, &[1 << 20]), long(0x143, &[1 << 20])],
            vec![long(0x142, &[0]), long(0x143, &[0])],
            vec![short(0x115, &[9])],
            vec![short(0x102, &[0, 0, 0])],
        ] {
            let what = format!("{tags:?}");
            let raw = read(&dng(&img, Data::Linear, Some(&jpeg), tags)).unwrap();
            assert_eq!(raw.dng_size(), None, "{what}");
            assert!(raw.preview.is_some(), "{what}");
            assert!(raw.develop(vec![], None).is_err(), "{what}");
        }
    }

    /// A smaller picture has the size of the long side. A small one comes back as it is.
    #[test]
    fn a_large_picture_shrinks() {
        let big = DynamicImage::from(quadrants(1000, 750));
        let small = shrink(big.clone(), 100);
        assert_eq!((small.width(), small.height()), (100, 75));
        assert!(distance(&small, &quadrants(100, 75)) <= 1);
        assert_eq!(shrink(big.clone(), 1000), big);
        let line = shrink(DynamicImage::new_rgb8(1000, 1), 100);
        assert_eq!((line.width(), line.height()), (100, 1));
    }

    /// Runs `f` on a thread of its own. The time is far above the one of a good run, which is some milliseconds.
    fn ends(f: impl FnOnce() + Send + 'static) {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            f();
            tx.send(()).unwrap();
        });
        rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
    }

    fn entry(tag: u16, typ: u16, count: u32, value: u32) -> Vec<u8> {
        let head = [tag.to_le_bytes(), typ.to_le_bytes()].concat();
        [head, [count.to_le_bytes(), value.to_le_bytes()].concat()].concat()
    }

    fn ifd(entries: &[Vec<u8>], next: u32) -> Vec<u8> {
        let n = (entries.len() as u16).to_le_bytes();
        [&n[..], &entries.concat(), &next.to_le_bytes()].concat()
    }

    /// Many SubIFDs entries that name one long list end at `MAX_IFDS` lists and offsets.
    #[test]
    fn many_long_lists_of_sub_ifds_end() {
        ends(|| {
            let count = 180_000;
            let e = entry(0x14a, 4, count, 8);
            // Below the entry limit of rawler, and more than 700 million steps with no limit.
            let list = ifd(&vec![e; 4096], 0);
            let mut file = [b"II*\0\x08\0\0\0".to_vec(), list].concat();
            file.resize(8 + 4 * count as usize, 1);
            let _ = defuse(&mut file);
        });
    }

    /// rawler follows a chain with no end. A next IFD that the walk visited, and one above `MAX_IFDS`, become 0. Control:
    /// a short chain stays.
    #[test]
    fn a_chain_of_ifds_ends() {
        let chain = |n: u32, last: u32| {
            let one = |i: u32| {
                let next = if i + 1 == n { last } else { 8 + 18 * (i + 1) };
                ifd(&[entry(0x100, 4, 1, 1)], next)
            };
            [b"II*\0\x08\0\0\0".to_vec(), (0..n).flat_map(one).collect()].concat()
        };
        let next =
            |f: &[u8], i: usize| u32::from_le_bytes(f[22 + 18 * i..][..4].try_into().unwrap());
        for (n, last, zero) in [(1, 8, 0), (3, 26, 2), (40, 0, MAX_IFDS - 1)] {
            let mut file = chain(n, last);
            assert_ne!(next(&file, zero), 0);
            let _ = defuse(&mut file);
            assert_eq!(next(&file, zero), 0, "{n}");
        }
        let mut file = chain(3, 0);
        let _ = defuse(&mut file);
        assert_eq!(file, chain(3, 0));
        // rawler leaves such an IFD early, and takes the next IFD from another place.
        for n in [5, 4097] {
            let bad = entry(0x111, 4, u32::MAX, 8);
            let good = entry(0x100, 4, 1, 1);
            let e = vec![if n == 5 { bad } else { good }; n];
            let file = [b"II*\0\x08\0\0\0".to_vec(), ifd(&e, 0)].concat();
            let e = raw_image(file, true).unwrap_err();
            assert_eq!(e, BAD_IFD, "{n}");
        }
    }

    /// rawler reads outside its buffer for pattern data below 7 pixels on a side. A DNG has no raw data then, and another
    /// format is an error. Control: 7 pixels.
    #[test]
    fn tiny_pattern_data_is_refused() {
        let img = quadrants(64, 48);
        let area = |v: [u32; 4]| read(&dng(&img, Data::Cfa, None, vec![long(0xc68d, &v)])).unwrap();
        assert_eq!(area([0, 0, 7, 7]).dng_size(), Some((7, 7)));
        assert_eq!(area([0, 0, 6, 48]).dng_size(), None);
        assert_eq!(area([0, 0, 48, 6]).dng_size(), None);
        for (w, h) in [(6, 48), (64, 4)] {
            let file = mef(&quadrants(w, h), &[]);
            let e = read(&file).unwrap().develop(file, None).unwrap_err();
            assert_eq!(e, TOO_SMALL, "{w} x {h}");
        }
    }

    /// The threads of rawler give another picture at each decode of a pattern that is not a Bayer pattern, so it is an
    /// error. Control: the four Bayer patterns.
    #[test]
    fn a_pattern_that_is_not_bayer_is_refused() {
        let img = quadrants(64, 48);
        let develop = |p: [u8; 4]| {
            let file = dng(&img, Data::Cfa, None, vec![Tag(0x828e, 1, p.to_vec())]);
            read(&file).unwrap().develop(file, None).map(drop)
        };
        for good in [[0, 1, 1, 2], [2, 1, 1, 0], [1, 0, 2, 1], [1, 2, 0, 1]] {
            assert_eq!(develop(good), Ok(()), "{good:?}");
        }
        for bad in [[1, 1, 0, 2], [0, 1, 2, 1], [0, 0, 1, 2], [0, 2, 2, 1]] {
            let e = develop(bad).unwrap_err();
            assert!(e.contains("not a Bayer pattern"), "{bad:?}: {e}");
        }
    }

    /// rawler writes the strips of a Panasonic file at the place that the file gives, with no check. The size and the photo
    /// of such a file are an error before that. A real file of Panasonic has another header, which the walk refuses.
    #[test]
    fn a_panasonic_file_is_refused() {
        for (what, places) in [
            ("8 strips at one place", &[0; 8][..]),
            ("row 60000", &[60000]),
        ] {
            let file = rw2(places);
            let raw = read(&file).unwrap();
            let size = raw.size(|| Ok(file.clone())).unwrap_err();
            let photo = raw.develop(file.clone(), None).map(drop).unwrap_err();
            for e in [size, photo] {
                assert_eq!(e, "RW2 RAW is not supported", "{what}");
            }
            let mut real = file;
            real[2] = b'U';
            assert!(read(&real).is_none());
        }
    }

    /// A Phase One file: its decoder is not in [`FORMATS`]. It writes up to a row and a column that the file gives, with no
    /// check.
    #[test]
    fn only_the_formats_in_the_list_get_a_decoder() {
        let mut file = rw2(&[0]);
        for (old, new) in [
            (&b"Panasonic"[..], &b"Phase One"[..]),
            (&b"DC-S1M2"[..], &b"iXM-100"[..]),
        ] {
            let at = file.windows(old.len()).position(|w| w == old).unwrap();
            file[at..at + old.len()].copy_from_slice(new);
        }
        let raw = read(&file).unwrap();
        for e in [
            raw.size(|| Ok(file.clone())).map(drop).unwrap_err(),
            raw.develop(file.clone(), None).map(drop).unwrap_err(),
        ] {
            assert_eq!(e, "IIQ RAW is not supported");
        }
    }

    /// Two ActiveArea tags: the walk reads the first one, and rawler the last one, which is not inside the raw data. rawler
    /// reads a 6 x 6 pattern with no check. Control: the same file with two good tags.
    #[test]
    fn an_active_area_outside_the_raw_data_is_refused() {
        let img = quadrants(64, 48);
        let pattern = b"\x01\x02\x01\x01\0\x01\0\x01\0\x02\x01\x02\x01\x02\x01\x01\0\x01\x01\0\x01\x01\x02\x01\x02\x01\x02\0\x01\0\x01\0\x01\x01\x02\x01";
        let develop = |second: [u32; 4]| {
            let tags = vec![
                short(0x828d, &[6, 6]),
                Tag(0x828e, 1, pattern.to_vec()),
                long(0xc68d, &[0, 0, 48, 64]),
                long(0xc68d, &second),
            ];
            let file = dng(&img, Data::Cfa, None, tags);
            read(&file).unwrap().develop(file, None).map(drop)
        };
        assert_eq!(develop([0, 0, 48, 64]), Ok(()));
        for area in [[0, 0, 4000, 64], [20_000, 0, 20_048, 64]] {
            let e = develop(area).unwrap_err();
            // A debug build panics before, at the subtraction.
            assert!(e.contains("active area") || e.contains("overflow"), "{e}");
        }
    }

    /// The end of a strip above the number range.
    #[test]
    fn a_strip_outside_the_number_range_is_refused() {
        let img = quadrants(64, 48);
        let at = Tag(0x111, 12, 1e30f64.to_le_bytes().to_vec());
        let file = dng(&img, Data::Restarts, None, vec![at]);
        let raw = read(&file).unwrap();
        let e = restarts(&file, raw.main.as_ref().unwrap()).unwrap_err();
        assert_eq!(e, "a strip outside the file");
    }

    /// A count above the file: the entry gets an invalid offset, in IFD0 and in a SubIFD. A good entry stays.
    #[test]
    fn a_value_outside_the_file_is_defused() {
        let build = |bad: u32| {
            let first = [
                entry(0x10f, 2, 8, 0),
                entry(0x14a, 4, 2, 50),
                entry(0x111, 4, 0x4000_0000, bad),
            ];
            let first = ifd(&first, 0);
            let sub = ifd(&[entry(0x117, 5, 0x2000_0000, bad)], 0);
            let list = [58u32.to_le_bytes(), 58u32.to_le_bytes()].concat();
            [&b"II*\0\x08\0\0\0"[..], &first, &list, &sub].concat()
        };
        let mut file = build(8);
        defuse(&mut file).unwrap();
        assert_eq!(file, build(u32::MAX));
    }

    /// An IFD chain that points to itself, and SubIFDs that all point to one IFD, end at `MAX_IFDS`. A preview outside
    /// the file and a lossless JPEG are no preview.
    #[test]
    fn loops_and_bad_previews_end() {
        let img = quadrants(16, 16);
        let mut file = dng(&img, Data::Linear, None, vec![]);
        let at = u32::from_le_bytes(file[4..8].try_into().unwrap());
        let n = file.len();
        file[n - 4..].copy_from_slice(&at.to_le_bytes());
        assert_eq!(read(&file).unwrap().dng_size(), Some((16, 16)));
        for v in [vec![at; 32], vec![at; 100_000]] {
            let raw = read(&dng(&img, Data::Linear, None, vec![long(0x14a, &v)])).unwrap();
            assert_eq!(raw.dng_size(), Some((16, 16)));
        }
        let end = n as u32;
        for tags in [
            vec![long(0x201, &[end - 4]), long(0x202, &[400])],
            vec![long(0x201, &[8]), long(0x202, &[u32::MAX])],
            // The strip of the raw data at byte 8 is a lossless JPEG.
            vec![long(0x201, &[8]), long(0x202, &[200])],
        ] {
            assert_eq!(
                read(&dng(&img, Data::Linear, None, tags)).unwrap().preview,
                None
            );
        }
    }
}
