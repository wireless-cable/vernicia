//! Synthetic RAW files: a small DNG with a colour filter pattern or with linear data, and a RAW file of another maker.
//! The colours of the "camera" are linear sRGB, so the developed photo is the picture of the fixture.

use image::RgbImage;

/// The size of the picture of [`JXL_QUADRANTS`].
pub const JXL_SIZE: (u32, u32) = (16, 12);

/// [`crate::fixtures::quadrants`] as lossless JPEG XL: 16 x 12 pixels of 3 x 16 bits, linear, with the values 4000 and
/// 40000. Made with `cjxl -d 0 -e 7 -x color_space=RGB_D65_SRG_Rel_Lin` from a PPM file.
pub const JXL_QUADRANTS: [u8; 111] = [
    0x00, 0x00, 0x00, 0x0c, 0x4a, 0x58, 0x4c, 0x20, 0x0d, 0x0a, 0x87, 0x0a, 0x00, 0x00, 0x00, 0x14,
    0x66, 0x74, 0x79, 0x70, 0x6a, 0x78, 0x6c, 0x20, 0x00, 0x00, 0x00, 0x00, 0x6a, 0x78, 0x6c, 0x20,
    0x00, 0x00, 0x00, 0x09, 0x6a, 0x78, 0x6c, 0x6c, 0x0a, 0x00, 0x00, 0x00, 0x46, 0x6a, 0x78, 0x6c,
    0x63, 0xff, 0x0a, 0x58, 0x30, 0xfc, 0x00, 0x14, 0x2d, 0x02, 0x08, 0x00, 0x01, 0x00, 0xbc, 0x00,
    0x4b, 0x18, 0x93, 0x8e, 0x83, 0x83, 0x90, 0x02, 0xeb, 0x71, 0x77, 0x17, 0x83, 0x6b, 0x7b, 0x81,
    0x20, 0x00, 0x4e, 0xff, 0xc7, 0x05, 0x00, 0x71, 0xee, 0xff, 0x9f, 0x0c, 0x28, 0xfb, 0xc9, 0x80,
    0x32, 0xc2, 0x9f, 0x9f, 0xec, 0x27, 0x03, 0xca, 0xc4, 0x27, 0x6a, 0x7b, 0x21, 0xbf, 0x01,
];

/// A tag of an IFD: the number, the TIFF type and the value bytes in little-endian order.
#[derive(Clone, Debug)]
pub struct Tag(pub u16, pub u16, pub Vec<u8>);

pub fn short(tag: u16, v: &[u16]) -> Tag {
    Tag(tag, 3, v.iter().flat_map(|v| v.to_le_bytes()).collect())
}

pub fn long(tag: u16, v: &[u32]) -> Tag {
    Tag(tag, 4, v.iter().flat_map(|v| v.to_le_bytes()).collect())
}

pub fn ascii(tag: u16, v: &str) -> Tag {
    Tag(tag, 2, [v.as_bytes(), &[0]].concat())
}

/// SRATIONAL values with the denominator 10,000.
pub fn rational(tag: u16, v: &[f64]) -> Tag {
    let part = |v: &f64| [(v * 10_000.0).round() as i32, 10_000].map(i32::to_le_bytes);
    Tag(tag, 10, v.iter().flat_map(part).flatten().collect())
}

/// A little-endian TIFF file: the data comes first and the IFDs after it.
struct Tiff(Vec<u8>);

impl Tiff {
    fn new() -> Self {
        Self(b"II*\0\0\0\0\0".to_vec())
    }

    /// Adds `data` and gives its offset.
    fn data(&mut self, data: &[u8]) -> u32 {
        self.0.resize(self.0.len().next_multiple_of(4), 0);
        let at = self.0.len() as u32;
        self.0.extend_from_slice(data);
        at
    }

    fn ifd(&mut self, mut tags: Vec<Tag>) -> u32 {
        tags.sort_by_key(|t| t.0);
        let mut ifd = (tags.len() as u16).to_le_bytes().to_vec();
        for Tag(tag, typ, value) in &tags {
            let size = [0, 1, 1, 2, 4, 8, 1, 1, 2, 4, 8, 4, 8][usize::from(*typ)];
            ifd.extend(tag.to_le_bytes());
            ifd.extend(typ.to_le_bytes());
            ifd.extend((value.len() as u32 / size).to_le_bytes());
            if value.len() <= 4 {
                ifd.extend(value);
                ifd.resize(ifd.len() + 4 - value.len(), 0);
            } else {
                ifd.extend(self.data(value).to_le_bytes());
            }
        }
        ifd.extend([0; 4]);
        self.data(&ifd)
    }

    fn finish(mut self, ifd0: Vec<Tag>) -> Vec<u8> {
        let at = self.ifd(ifd0);
        self.0[4..8].copy_from_slice(&at.to_le_bytes());
        self.0
    }
}

/// The raw data of a [`Dng`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Data {
    /// One sample for each pixel in the RGGB pattern, as lossless JPEG.
    Cfa,
    /// Three linear samples for each pixel, as lossless JPEG.
    Linear,
    /// The same with a restart marker after each 4 rows, as a Samsung phone writes it.
    Restarts,
    /// [`JXL_QUADRANTS`]. The picture must have the size [`JXL_SIZE`]; its pixels are not used.
    Jxl,
}

/// The parts of a synthetic DNG.
pub struct Dng<'a> {
    pub img: &'a RgbImage,
    pub data: Data,
    /// The JPEG file of the preview, in a SubIFD.
    pub preview: Option<&'a [u8]>,
    pub orientation: u16,
    /// The capture time as EXIF text.
    pub date: Option<&'a str>,
    /// More tags for IFD0, which is also the IFD of the raw data. A tag here replaces the tag of the maker.
    pub tags: Vec<Tag>,
}

fn linear(v: u8) -> u16 {
    let v = f64::from(v) / 255.0;
    let v = match v <= 0.04045 {
        true => v / 12.92,
        false => ((v + 0.055) / 1.055).powf(2.4),
    };
    (v * 65535.0).round() as u16
}

impl Dng<'_> {
    /// The file, and the byte range of its raw strip.
    pub fn build(&self) -> (Vec<u8>, std::ops::Range<usize>) {
        let (w, h) = self.img.dimensions();
        let (planes, strip) = match self.data {
            Data::Cfa => {
                let v = self.img.enumerate_pixels();
                let v: Vec<_> = v
                    .map(|(x, y, p)| linear(p.0[(x % 2 + y % 2) as usize]))
                    .collect();
                (1, lossless_jpeg(&v, w, h, 1))
            }
            Data::Linear | Data::Restarts => {
                let v: Vec<_> = self.img.as_raw().iter().map(|&v| linear(v)).collect();
                match self.data {
                    Data::Linear => (3, lossless_jpeg(&v, w, h, 3)),
                    _ => (3, lossless_jpeg_restarts(&v, w, h, 4)),
                }
            }
            Data::Jxl => {
                assert_eq!((w, h), JXL_SIZE);
                (3, JXL_QUADRANTS.to_vec())
            }
        };
        let mut f = Tiff::new();
        let at = f.data(&strip);
        let mut tags = vec![
            long(0xfe, &[0]),
            long(0x100, &[w]),
            long(0x101, &[h]),
            short(0x102, &vec![16; planes]),
            short(0x103, &[if self.data == Data::Jxl { 52546 } else { 7 }]),
            short(0x106, &[if planes == 1 { 32803 } else { 34892 }]),
            ascii(0x10f, "Fixture"),
            ascii(0x110, "Camera 1"),
            long(0x111, &[at]),
            short(0x112, &[self.orientation]),
            short(0x115, &[planes as u16]),
            long(0x116, &[h]),
            long(0x117, &[strip.len() as u32]),
            Tag(0xc612, 1, vec![1, 7, 0, 0]),
            // Linear sRGB from XYZ, for daylight (D65).
            rational(
                0xc621,
                &[
                    3.2406, -1.5372, -0.4986, -0.9689, 1.8758, 0.0415, 0.0557, -0.204, 1.057,
                ],
            ),
            short(0xc65a, &[21]),
            rational(0xc628, &[1.0, 1.0, 1.0]),
        ];
        if planes == 1 {
            tags.push(short(0x828d, &[2, 2]));
            tags.push(Tag(0x828e, 1, vec![0, 1, 1, 2]));
        }
        if let Some(jpeg) = self.preview {
            let at = f.data(jpeg);
            let sub = f.ifd(vec![
                long(0xfe, &[1]),
                short(0x103, &[7]),
                short(0x106, &[6]),
                long(0x111, &[at]),
                long(0x117, &[jpeg.len() as u32]),
            ]);
            tags.push(long(0x14a, &[sub]));
        }
        if let Some(date) = self.date {
            let exif = f.ifd(vec![ascii(0x9003, date)]);
            tags.push(long(0x8769, &[exif]));
        }
        tags.retain(|t| self.tags.iter().all(|n| n.0 != t.0));
        tags.extend(self.tags.iter().cloned());
        let strip = at as usize..at as usize + strip.len();
        (f.finish(tags), strip)
    }
}

/// A RAW file of another maker than DNG: the Mamiya ZD, with 12 bits for each pixel and no compression. IFD0 has the
/// preview and a SubIFD has the raw data. The width of `img` must be even.
pub fn mef(img: &RgbImage, preview: &[u8]) -> Vec<u8> {
    let (w, h) = img.dimensions();
    let px: Vec<u16> = (img.enumerate_pixels())
        .map(|(x, y, p)| {
            (f64::from(linear(p.0[(x % 2 + y % 2) as usize])) / 65535.0 * 4000.0) as u16
        })
        .collect();
    let packed: Vec<u8> = (px.as_chunks::<2>().0.iter())
        .flat_map(|[a, b]| [(a >> 4) as u8, ((a & 15) << 4 | b >> 8) as u8, *b as u8])
        .collect();
    let mut f = Tiff::new();
    let (raw, jpeg) = (f.data(&packed), f.data(preview));
    let sub = f.ifd(vec![
        long(0xfe, &[0]),
        long(0x100, &[w]),
        long(0x101, &[h]),
        short(0x103, &[1]),
        long(0x111, &[raw]),
        long(0x117, &[packed.len() as u32]),
        short(0x828d, &[2, 2]),
        Tag(0x828e, 1, vec![0, 1, 1, 2]),
    ]);
    f.finish(vec![
        long(0xfe, &[1]),
        ascii(0x10f, "Mamiya-OP Co.,Ltd."),
        ascii(0x110, "MAMIYA ZD"),
        long(0x14a, &[sub]),
        long(0x201, &[jpeg]),
        long(0x202, &[preview.len() as u32]),
    ])
}

/// A Panasonic file of format 8 with the header of a plain TIFF, which no camera writes: 96 x 64 pixels in strips of the
/// full size. `places` has the first row of each strip. The decoder of rawler writes there with no check.
pub fn rw2(places: &[u16]) -> Vec<u8> {
    let (w, h, n) = (96, 64, places.len());
    // A count, and then the values.
    let list = |tag, size: usize, v: Vec<u8>| {
        let count = (v.len() / size) as u16;
        Tag(tag, 7, [&count.to_le_bytes()[..], &v].concat())
    };
    let shorts = |v: &[u16]| v.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<_>>();
    let longs = |v: &[u32]| v.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<_>>();
    let mut f = Tiff::new();
    // Each sample is one bit, 0: no difference to the sample before. The decoder reads 4 bytes more.
    let bits = u32::from(w) * u32::from(h);
    let at = f.data(&vec![0; bits as usize / 8 + 4]);
    let place = |&row: &u16| [0, row];
    f.finish(vec![
        short(0x2, &[w]),
        short(0x3, &[h]),
        short(0xa, &[14]),
        short(0x24, &[256]),
        short(0x25, &[256]),
        short(0x26, &[256]),
        short(0x2d, &[8]),
        long(0x37, &[h.into()]),
        list(0x39, 4, longs(&[65536; 6])),
        list(0x3a, 4, longs(&[0; 6])),
        short(0x3b, &[16383]),
        short(0x3c, &[1000]),
        short(0x3d, &[1000]),
        short(0x3e, &[1000]),
        short(0x3f, &[1000]),
        list(0x40, 4, shorts(&[1, 0])),
        list(0x41, 2, shorts(&[0; 17])),
        short(0x42, &[1]),
        short(0x43, &[n as u16]),
        list(0x44, 4, longs(&vec![at; n])),
        list(
            0x45,
            4,
            shorts(&places.iter().flat_map(place).collect::<Vec<_>>()),
        ),
        list(0x46, 4, longs(&vec![bits + 32; n])),
        list(0x47, 2, shorts(&vec![w; n])),
        list(0x48, 2, shorts(&vec![h; n])),
        long(0x64, &[w.into()]),
        ascii(0x10f, "Panasonic"),
        ascii(0x110, "DC-S1M2"),
        long(0x118, &[at]),
    ])
}

/// A lossless JPEG (SOF3, predictor 1) of 16 bits with `planes` samples for each pixel.
pub fn lossless_jpeg(px: &[u16], w: u32, h: u32, planes: usize) -> Vec<u8> {
    let mut out = vec![0xff, 0xd8, 0xff, 0xc4, 0, 36, 0];
    // One code of 5 bits for each of the 17 lengths of a difference.
    out.extend((1..=16).map(|bits| if bits == 5 { 17 } else { 0 }));
    out.extend(0..17u8);
    let n = planes as u8;
    out.extend([0xff, 0xc3, 0, 8 + 3 * n, 16]);
    out.extend((h as u16).to_be_bytes());
    out.extend((w as u16).to_be_bytes());
    out.push(n);
    out.extend((0..n).flat_map(|c| [c, 0x11, 0]));
    out.extend([0xff, 0xda, 0, 6 + 2 * n, n]);
    out.extend((0..n).flat_map(|c| [c, 0]));
    out.extend([1, 0, 0]);
    let (mut acc, mut bits) = (0u64, 0u32);
    let mut put = |out: &mut Vec<u8>, v: u64, n: u32| {
        acc = acc << n | v;
        bits += n;
        while bits >= 8 {
            bits -= 8;
            let b = (acc >> bits) as u8;
            out.push(b);
            if b == 0xff {
                out.push(0);
            }
        }
        acc &= (1 << bits) - 1;
    };
    let row = w as usize * planes;
    for (i, &v) in px.iter().enumerate() {
        let before = match (i / row, i % row) {
            (0, x) if x < planes => 1 << 15,
            (_, x) if x < planes => px[i - row],
            _ => px[i - planes],
        };
        let diff = i32::from(v.wrapping_sub(before) as i16);
        let len = 32 - diff.unsigned_abs().leading_zeros();
        put(&mut out, len.into(), 5);
        if len < 16 {
            let low = if diff < 0 { diff - 1 } else { diff } as u32;
            put(&mut out, u64::from(low & ((1 << len) - 1)), len);
        }
    }
    put(&mut out, 0x7f, 7);
    out.extend([0xff, 0xd9]);
    out
}

/// [`lossless_jpeg`] with 3 planes and a restart marker after each `rows` rows. Each part is a stream of its own.
fn lossless_jpeg_restarts(px: &[u16], w: u32, h: u32, rows: u32) -> Vec<u8> {
    let mut out = vec![];
    for (i, part) in px.chunks((w * rows * 3) as usize).enumerate() {
        let one = lossless_jpeg(part, w, part.len() as u32 / 3 / w, 3);
        let scan = 2 + 2 + 36 + 2 + 17 + 2 + 12;
        if i == 0 {
            out.extend(&one[..40]);
            // DRI, then the frame header with the height of the picture.
            out.extend([0xff, 0xdd, 0, 4]);
            out.extend(((w * rows) as u16).to_be_bytes());
            out.extend(&one[40..45]);
            out.extend((h as u16).to_be_bytes());
            out.extend(&one[47..scan]);
        } else {
            out.extend([0xff, 0xd0 + (i as u8 - 1) % 8]);
        }
        out.extend(&one[scan..one.len() - 2]);
    }
    out.extend([0xff, 0xd9]);
    out
}

/// OpcodeList2 with one gain map (opcode 9) over the whole picture of `w` x `h`: `points` (down, across) of one gain
/// for all colours.
pub fn gain_map(w: u32, h: u32, points: (u32, u32), gains: &[f32]) -> Vec<u8> {
    let mut p = Vec::new();
    for v in [0, 0, h, w, 0, 3, 1, 1, points.0, points.1] {
        p.extend(v.to_be_bytes());
    }
    let step = |n: u32| 1.0 / f64::from(n.max(2) - 1);
    for v in [step(points.0), step(points.1), 0.0, 0.0] {
        p.extend(v.to_be_bytes());
    }
    p.extend(1u32.to_be_bytes());
    p.extend(gains.iter().flat_map(|g| g.to_be_bytes()));
    let mut out = Vec::new();
    for v in [1, 9, 0x0103_0000, 0, p.len() as u32] {
        out.extend(v.to_be_bytes());
    }
    out.extend(p);
    out
}

/// ProfileGainTableMap: `points` (down, across), each with `n` gains over the largest colour of a pixel.
pub fn gain_table(points: (u32, u32), n: u32, gains: &[f32]) -> Vec<u8> {
    let mut out = [points.0, points.1].map(u32::to_le_bytes).concat();
    let step = |n: u32| 1.0 / f64::from(n.max(2) - 1);
    for v in [step(points.0), step(points.1), 0.0, 0.0] {
        out.extend(v.to_le_bytes());
    }
    out.extend(n.to_le_bytes());
    out.extend(
        [0f32, 0.0, 0.0, 0.0, 1.0]
            .iter()
            .flat_map(|w| w.to_le_bytes()),
    );
    out.extend(gains.iter().flat_map(|g| g.to_le_bytes()));
    out
}
