//! HEIC, HEIF and AVIF files (MED-020, MED-001) with the crate heifer.
//!
//! heifer applies the crop, the rotation and the mirror of the container (`clap`, `irot`, `imir`). The EXIF orientation of
//! such a file is only a note, and nothing applies it a second time. The colours become sRGB, from the ICC profile or
//! from the numbers of the `nclx` box. A PQ or HLG picture gets a tone curve for a normal screen.
//!
//! heifer gets one thread. With more, it starts its own threads, which the sandbox does not allow. A grid of tiles, as
//! phones write it, decodes in strips in the pool that the helper has.

use heifer::{HeifFile, ItemId, Options, PreviewOptions, Region};
use heifer_isobmff::BoxIter;
use heifer_isobmff::boxes::{ColorInfo, Property};
use image::RgbaImage;
use rayon::prelude::*;
use std::collections::HashSet;

use crate::raw::guard;

/// The largest file. heifer reads a file from memory.
pub const MAX_HEIF_FILE: u64 = 512 << 20;

/// The most bytes in the boxes that heifer parses, the ICC profile included, and in the headers of the other boxes. heifer
/// reads them again for each strip.
/// Photos have less than 100 KB there. A `mini` box also holds the picture data, but its format is for small pictures.
const MAX_BOXES: usize = 4 << 20;

/// Why a file gives no picture. The texts are for the log and the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The picture is HEVC, and this build has no decoder for it (the feature `heic`).
    NoHeic,
    /// A codec or a part of the format that heifer does not have.
    Unsupported(String),
    TooLarge(String),
    Corrupt(String),
}

impl From<heifer::Error> for Error {
    fn from(e: heifer::Error) -> Self {
        let text = e.to_string();
        match e {
            heifer::Error::Unsupported(_) => Self::Unsupported(text),
            heifer::Error::LimitExceeded(_) => Self::TooLarge(text),
            _ => Self::Corrupt(text),
        }
    }
}

/// Runs `f`, and makes an error of a panic of heifer.
fn quiet<T>(f: impl FnOnce() -> Result<T, Error>) -> Result<T, Error> {
    guard(|| Ok(f())).unwrap_or_else(|e| Err(Error::Corrupt(e)))
}

/// A file with its primary picture. Another picture of the file has no use.
pub struct Heif {
    bytes: Vec<u8>,
    size: (u32, u32),
    alpha: bool,
    options: Options,
    max_pixels: u64,
}

impl Heif {
    /// Reads the boxes and no picture data. The limits apply before each allocation of the decoder: `max_pixels` for
    /// each picture and tile, `max_bytes` for the pixel buffers.
    pub fn read(mut bytes: Vec<u8>, max_pixels: u64, max_bytes: u64) -> Result<Self, Error> {
        let wrong_flags = quiet(|| {
            let parsed = [*b"ftyp", *b"meta", *b"mini", *b"moov"];
            let boxes: usize = BoxIter::new(&bytes)
                .map_while(Result::ok)
                .map(|b| match parsed.contains(&b.header.box_type.0) {
                    true => b.header.header_size as usize + b.content.len(),
                    false => b.header.header_size as usize,
                })
                .sum();
            if boxes > MAX_BOXES {
                return Err(Error::TooLarge(format!("{boxes} bytes of boxes")));
            }
            let file = match HeifFile::parse(&bytes) {
                Ok(file) => file,
                Err(_) if matches!(heifer::read_sequence(&bytes), Ok(Some(_))) => {
                    return Err(Error::Unsupported("an image sequence with no photo".into()));
                }
                Err(e) => return Err(heifer::Error::from(e).into()),
            };
            if !cfg!(feature = "heic") && needs(&file, &[*b"hvc1", *b"hev1", *b"lhv1"]) {
                return Err(Error::NoHeic);
            }
            // No camera writes uncompressed pictures.
            if needs(&file, &[*b"unci"]) {
                return Err(Error::Unsupported("an uncompressed picture".into()));
            }
            Ok(wrong_range(&file, &bytes))
        })?;
        for at in wrong_flags {
            bytes[at] = FULL_RANGE;
        }
        // After the change: the data of an item can overlap a box, so the size comes from the bytes that decode.
        let info = quiet(|| {
            let file = HeifFile::parse(&bytes).map_err(heifer::Error::from)?;
            Ok(heifer::item_info(&file, file.primary_id)?)
        })?;
        let (w, h) = (info.width, info.height);
        match u64::from(w) * u64::from(h) {
            0 => return Err(Error::Corrupt("no pixels".into())),
            n if n > max_pixels => return Err(Error::TooLarge(format!("{w} x {h} pixels"))),
            _ => {}
        }
        let options = Options::new()
            .with_max_threads(1)
            .with_max_pixels(max_pixels)
            .with_max_memory_bytes(max_bytes)
            .with_fallback_to_coded_color(true);
        Ok(Self {
            bytes,
            size: (w, h),
            alpha: info.has_alpha,
            options,
            max_pixels,
        })
    }

    /// The width and the height of the upright picture.
    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// The TIFF structure of the EXIF item of the picture, at most `max` bytes.
    pub fn exif(&self, max: u64) -> Option<Vec<u8>> {
        let read = || Ok(heifer::read_metadata(&self.bytes)?.exif);
        quiet(read).ok()?.filter(|b| b.len() as u64 <= max)
    }

    /// The upright picture, not larger than `edge` x `edge`. The tiles of a grid go into the small picture one after the
    /// other, so a photo of 200 megapixels needs little memory.
    pub fn thumb(&self, edge: u32) -> Result<RgbaImage, Error> {
        let options = PreviewOptions::new(edge, edge)
            .with_decode_options(self.options)
            .with_max_canvas_pixels(self.max_pixels);
        let i = quiet(|| Ok(heifer::decode_preview_rgba8(&self.bytes, &options)?))?;
        RgbaImage::from_raw(i.width, i.height, i.data).ok_or_else(wrong_size)
    }

    /// Writes the upright picture into `out` as tightly packed RGBA8. `out` has exactly the bytes of [`Heif::size`].
    pub fn decode(&self, out: &mut [u8]) -> Result<(), Error> {
        let (w, h) = self.size;
        let row = w as usize * 4;
        let strips = || quiet(|| Ok(self.strips())).ok().flatten();
        let pool = rayon::current_num_threads() > 1;
        let Some((first, step)) = pool.then(strips).flatten() else {
            let i = quiet(|| Ok(heifer::decode_srgb_rgba8(&self.bytes, &self.options)?))?;
            return fill(out, &i.data);
        };
        let (head, rest) = out.split_at_mut(first as usize * row);
        let mut parts = vec![(0, head)];
        let tops = (first..h).step_by(step as usize);
        parts.extend(tops.zip(rest.chunks_mut(step as usize * row)));
        parts.into_par_iter().try_for_each(|(y, part)| {
            let region = Region::new(0, y, w, (part.len() / row) as u32);
            let decode = || heifer::decode_region_srgb_rgba8(&self.bytes, region, &self.options);
            fill(part, &quiet(|| Ok(decode()?))?.data)
        })
    }

    /// The height of the first strip and of the next ones for a decode in the pool. Each strip has full rows of tiles, so
    /// that no tile decodes two times. `None` for a picture that decodes as a whole:
    ///
    /// - It is not a grid, or heifer has no way to decode a part of it. Each strip would then decode the full picture.
    /// - A full row or column of tiles is outside of the picture. Only the decode of the full picture reads such a tile,
    ///   so a damaged one would give an error with one thread only.
    /// - Its colours can be PQ or HLG. The tone curve depends on the brightest pixel, so strips would differ.
    fn strips(&self) -> Option<(u32, u32)> {
        let file = HeifFile::parse(&self.bytes).ok()?;
        let id = file.primary_id;
        let grid = file.grid(id).ok()?;
        let tile = *file.referenced_items(id, b"dimg").first()?;
        let (tw, th) = file.image_size(tile).ok()??;
        let covers =
            |n: u16, tile: u32, all: u32| all > 0 && all.div_ceil(tile.max(1)) == u32::from(n);
        if self.alpha
            || !covers(grid.columns, tw, grid.output_width)
            || !covers(grid.rows, th, grid.output_height)
            || !(file.icc_profile(id).ok()?.is_some() || is_sdr(&file, &[id, tile])?)
        {
            return None;
        }
        let down = down(&file, id)?;
        let tile = if down.0 != 0 { tw } else { th };
        let h = self.size.1;
        if tile == 0 || tile >= h {
            return None;
        }
        // Many small tiles: at most some strips for each thread, because each one reads the boxes again.
        let most = rayon::current_num_threads() as u32 * 4;
        let step = tile.checked_mul(h.div_ceil(tile).div_ceil(most))?;
        let first = match down.0 + down.1 < 0 {
            // The last tiles are cut, and they come first in the upright picture.
            true => (h - 1) % tile + 1,
            false => step.min(h),
        };
        Some((first, step))
    }
}

/// The step down in the upright picture, as the step (x, y) in the stored one. `None` with a crop: heifer decodes a part
/// of a picture only when no crop follows a turn, and photos have no crop.
fn down(file: &HeifFile, id: ItemId) -> Option<(i32, i32)> {
    let (mut right, mut down) = ((1, 0), (0, 1));
    let minus = |(x, y): (i32, i32)| (-x, -y);
    for p in file.item_properties(id).ok()? {
        match p {
            // Counterclockwise: the right column becomes the top row.
            Property::Rotation(n) => {
                for _ in 0..n % 4 {
                    (right, down) = (down, minus(right));
                }
            }
            Property::Mirror(true) => down = minus(down),
            Property::Mirror(false) => right = minus(right),
            Property::CleanAperture { .. } => return None,
            _ => {}
        }
    }
    Some(down)
}

/// True when the first `nclx` box of `items` names a colour curve that is not PQ or HLG. `None` with no such box: the
/// curve can then be in the picture data.
fn is_sdr(file: &HeifFile, items: &[ItemId]) -> Option<bool> {
    items.iter().find_map(|&id| {
        let nclx = |p: &Property| match p {
            Property::Color(ColorInfo::Nclx { transfer, .. }) => Some(!matches!(transfer, 16 | 18)),
            _ => None,
        };
        file.item_properties(id).ok()?.find_map(nclx)
    })
}

/// True when the primary picture, a picture that it is made of, or the alpha of one of them has one of `types`.
fn needs(file: &HeifFile, types: &[[u8; 4]]) -> bool {
    // The names of heifer for an alpha plane.
    let alpha = [
        "urn:mpeg:hevc:2015:auxid:1",
        "urn:mpeg:mpegB:cicp:systems:auxiliary:alpha",
    ];
    let is_alpha =
        |p: &Property| matches!(p, Property::AuxiliaryType(t) if alpha.contains(&t.as_str()));
    let mut seen = HashSet::new();
    let mut todo = vec![file.primary_id];
    while let Some(id) = todo.pop() {
        // The references can make a loop.
        if !seen.insert(id) {
            continue;
        }
        if file.item(id).is_ok_and(|i| types.contains(&i.item_type.0)) {
            return true;
        }
        todo.extend(file.referenced_items(id, b"dimg"));
        let mut extra = file.referencing_items(id, b"auxl");
        extra.retain(|&id| file.item_properties(id).is_ok_and(|mut p| p.any(is_alpha)));
        todo.extend(extra);
    }
    false
}

/// The flag byte of an `nclx` box for samples of the full range.
const FULL_RANGE: u8 = 0x80;

/// The places of the flag bytes of the `nclx` boxes that say limited range for HEVC data of the full range. Some Sony
/// cameras write them. The data is right: with it, the picture has the tones of the JPEG in the same file. With the box,
/// the bright parts are white and the dark parts are black. libheif has the same rule (`autocorrect_broken_input`).
#[cfg(feature = "heic")]
fn wrong_range(file: &HeifFile, bytes: &[u8]) -> Vec<usize> {
    use heifer_hevc_dec::{nal::unescape_rbsp, params::Sps};
    const SPS: u8 = 33;
    let id = file.primary_id;
    let items = [
        Some(id),
        file.referenced_items(id, b"dimg").first().copied(),
    ];
    let props = items
        .into_iter()
        .flatten()
        .flat_map(|id| file.item_properties(id))
        .flatten();
    let mut nclx = None;
    let mut full = false;
    for p in props {
        match p {
            Property::Color(ColorInfo::Nclx {
                primaries,
                transfer,
                matrix,
                full_range: false,
            }) => {
                nclx.get_or_insert([*primaries, *transfer, *matrix]);
            }
            Property::HevcConfig(c) => {
                let sps = c
                    .nal_units
                    .iter()
                    .find(|n| n.len() > 2 && n[0] >> 1 & 0x3f == SPS);
                let sps = sps.and_then(|n| Sps::parse(&unescape_rbsp(&n[2..])).ok());
                full |= sps
                    .and_then(|s| s.vui)
                    .is_some_and(|v| v.video_full_range_flag);
            }
            _ => {}
        }
    }
    let Some(numbers) = nclx.filter(|_| full) else {
        return vec![];
    };
    let mut want = b"nclx".to_vec();
    want.extend(numbers.iter().flat_map(|n| n.to_be_bytes()));
    want.push(0);
    // Only the property boxes, and not a search in the bytes: the same bytes can be a part of other data.
    fn inner<'a>(data: &'a [u8], name: &'static [u8; 4]) -> impl Iterator<Item = &'a [u8]> {
        BoxIter::new(data)
            .map_while(Result::ok)
            .filter(move |b| b.header.box_type.0 == *name)
            .map(|b| b.content)
    }
    inner(bytes, b"meta")
        // The version and the flags come first.
        .flat_map(|b| inner(b.get(4..).unwrap_or_default(), b"iprp"))
        .flat_map(|b| inner(b, b"ipco"))
        .flat_map(|b| inner(b, b"colr"))
        .filter(|b| b.starts_with(&want))
        .filter_map(|b| bytes.element_offset(&b[want.len() - 1]))
        .collect()
}

#[cfg(not(feature = "heic"))]
fn wrong_range(_: &HeifFile, _: &[u8]) -> Vec<usize> {
    vec![]
}

fn wrong_size() -> Error {
    Error::Corrupt("another count of pixels than the file says".into())
}

/// Copies a decoded picture into its place. A decoder can give another size than the file says.
fn fill(out: &mut [u8], px: &[u8]) -> Result<(), Error> {
    if out.len() != px.len() {
        return Err(wrong_size());
    }
    out.copy_from_slice(px);
    Ok(())
}

#[cfg(all(test, feature = "heic"))]
mod tests {
    use super::*;
    use vernicia_testkit::fixtures::heif;

    /// Only a grid with SDR colours and no alpha decodes in strips. Each strip starts at a row of tiles of the upright
    /// picture. The stored picture has 300 x 200 pixels in tiles of 64, so a turn puts the cut tiles at the top.
    #[test]
    fn strips_have_full_rows_of_tiles() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(8)
            .build()
            .unwrap();
        for (name, want) in [
            ("grid.heic", Some((64, 64))),
            ("grid.avif", Some((64, 64))),
            ("grid-90.heic", Some((64, 64))),
            ("grid-180.heic", Some((200 - 3 * 64, 64))),
            ("grid-270.heic", Some((300 - 4 * 64, 64))),
            ("mirror-grid.heic", Some((200 - 3 * 64, 64))),
            ("grid-pq.heic", None),
            ("photo.heic", None),
            ("alpha.heic", None),
        ] {
            let h = Heif::read(heif(name), 1 << 20, 1 << 26).unwrap();
            assert_eq!(pool.install(|| h.strips()), want, "{name}");
        }
    }

    /// The decode of the full picture reads each tile, and strips read only the tiles that show. So there are no strips when
    /// a full row or column of tiles is outside of the picture.
    #[test]
    fn a_row_of_tiles_outside_of_the_picture_gives_no_strips() {
        let mut bytes = heif("grid.avif");
        // Rows and columns less one, the width and the height.
        let grid = [0, 0, 3, 4, 1, 44, 0, 200];
        let at = bytes.windows(8).position(|w| w == grid).unwrap();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(8)
            .build()
            .unwrap();
        for (height, strips) in [(193, true), (192, false)] {
            bytes[at + 7] = height;
            let h = Heif::read(bytes.clone(), 1 << 20, 1 << 26).unwrap();
            assert_eq!(h.size(), (300, height.into()));
            assert_eq!(pool.install(|| h.strips()).is_some(), strips, "{height}");
        }
    }

    /// MED-020: the change of a wrong range touches only property boxes. In this file, the data of the grid is inside of
    /// the same bytes as the box, and the height would become 32,968.
    #[test]
    fn a_wrong_range_changes_no_other_data() {
        let h = Heif::read(heif("stale-size.heic"), 1 << 20, 1 << 26).unwrap();
        assert_eq!(h.size(), (64, 200));
        assert_eq!(h.decode(&mut vec![0; 64 * 200 * 4]), Ok(()));
    }

    /// MED-004: heifer reads the boxes again for each strip, so their size has a cap.
    #[test]
    fn large_boxes_are_refused() {
        for (name, content, good) in [
            (b"moov", MAX_BOXES, false),
            (b"meta", MAX_BOXES, false),
            (b"moov", MAX_BOXES - 4096, true),
            (b"mdat", MAX_BOXES, true),
        ] {
            let mut bytes = heif("photo.heic");
            bytes.extend((content as u32 + 8).to_be_bytes());
            bytes.extend(name);
            bytes.resize(bytes.len() + content, 0);
            let got = Heif::read(bytes, 1 << 20, 1 << 26).map(|_| ());
            match good {
                true => assert_eq!(got, Ok(())),
                false => assert!(matches!(got, Err(Error::TooLarge(_))), "{got:?}"),
            }
        }
    }

    /// An uncompressed picture is refused, also as a tile or as the alpha.
    #[test]
    fn uncompressed_pictures_are_refused() {
        for name in ["photo.heic", "grid.heic", "alpha.heic"] {
            let mut bytes = heif(name);
            // The type of the last coded item.
            let at = bytes.windows(4).rposition(|w| w == b"hvc1").unwrap();
            bytes[at..at + 4].copy_from_slice(b"unci");
            let got = Heif::read(bytes, 1 << 20, 1 << 26).map(|_| ());
            assert!(matches!(got, Err(Error::Unsupported(_))), "{name}: {got:?}");
        }
    }

    /// MED-004: a file full of empty boxes is slow to read, so the headers count too.
    #[test]
    fn many_empty_boxes_are_refused() {
        let mut bytes = heif("photo.heic");
        bytes.extend(b"\0\0\0\x08free".repeat(MAX_BOXES / 8));
        let got = Heif::read(bytes, 1 << 20, 1 << 26).map(|_| ());
        assert!(matches!(got, Err(Error::TooLarge(_))), "{got:?}");
    }

    /// MED-004: the caps apply before the decode.
    #[test]
    fn the_caps_apply() {
        let read = |pixels, bytes| Heif::read(heif("photo.heic"), pixels, bytes);
        assert!(matches!(
            read(64 * 96 - 1, 1 << 26),
            Err(Error::TooLarge(_))
        ));
        let mut out = vec![0; 64 * 96 * 4];
        assert!(read(64 * 96, 1 << 26).unwrap().decode(&mut out).is_ok());
        let tight = read(64 * 96, 1000).unwrap().decode(&mut out);
        assert!(matches!(tight, Err(Error::TooLarge(_))), "{tight:?}");
    }
}
