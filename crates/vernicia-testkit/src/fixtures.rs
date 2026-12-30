//! Generated test files in a private temp folder, and the skip helpers of the private sample tier.
//!
//! The fixture maker reads no file. It writes only into its own folder under `std::env::temp_dir()`, or under the
//! folder of the caller, and removes the folder when it is dropped.

use exif::experimental::Writer;
use exif::{Field, In, Rational, Tag, Value};
use image::codecs::jpeg::JpegEncoder;
use image::{ImageEncoder, ImageFormat, RgbImage};
use std::ffi::OsStr;
use std::io::{self, Cursor};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// The size that the IHDR of [`Fixtures::lying_png`] gives: 30,000 x 30,000 pixels.
pub const LYING_SIZE: u32 = 30_000;

/// The EXIF fields of a generated JPEG.
#[derive(Clone, Debug, Default)]
pub struct Exif {
    /// `DateTimeOriginal`, for example `2024:05:01 12:30:00`.
    pub date: Option<String>,
    /// Latitude and longitude in degrees. South and west are negative.
    pub gps: Option<(f64, f64)>,
    /// The EXIF orientation, 1 to 8.
    pub orientation: Option<u16>,
    /// The orientation tag as LONG. The `image` crate reads only a SHORT orientation, kamadak-exif reads both.
    pub orientation_long: Option<u32>,
    /// `OffsetTimeOriginal`, for example `+08:00`.
    pub offset: Option<String>,
    pub make: Option<String>,
    pub model: Option<String>,
    pub lens: Option<String>,
    /// `ExposureTime`, `FNumber` and `FocalLength` as numerator and denominator.
    pub exposure_time: Option<(u32, u32)>,
    pub f_number: Option<(u32, u32)>,
    pub focal_length: Option<(u32, u32)>,
    /// `PhotographicSensitivity`.
    pub iso: Option<u16>,
    /// `SubSecTimeOriginal`, for example `123`.
    pub subsec: Option<String>,
    /// `BodySerialNumber`.
    pub body_serial: Option<String>,
    /// The bytes of `MakerNote`, for example from [`apple_maker_note`] or [`panasonic_maker_note`].
    pub maker_note: Option<Vec<u8>>,
}

/// A temp folder of generated files. Drop removes it.
pub struct Fixtures {
    dir: PathBuf,
}

impl Fixtures {
    pub fn new() -> io::Result<Self> {
        Self::new_in(&std::env::temp_dir())
    }

    /// A folder in `parent`, for a test that cannot use the temp folder of the environment.
    pub fn new_in(parent: &Path) -> io::Result<Self> {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = parent.join(format!("vernicia-fixtures-{}-{n}", std::process::id()));
        std::fs::create_dir(&dir)?;
        Ok(Self { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Writes `bytes` to the file `name` in the folder.
    pub fn write(&self, name: impl AsRef<OsStr>, bytes: &[u8]) -> io::Result<PathBuf> {
        let path = self.dir.join(name.as_ref());
        std::fs::write(&path, bytes)?;
        Ok(path)
    }

    pub fn png(&self, name: impl AsRef<OsStr>, width: u32, height: u32) -> io::Result<PathBuf> {
        self.write(name, &png_bytes(width, height))
    }

    pub fn jpeg(
        &self,
        name: impl AsRef<OsStr>,
        width: u32,
        height: u32,
        exif: &Exif,
    ) -> io::Result<PathBuf> {
        self.write(name, &jpeg_bytes(width, height, exif))
    }

    /// The first half of a 64 x 64 JPEG.
    pub fn truncated_jpeg(&self, name: impl AsRef<OsStr>) -> io::Result<PathBuf> {
        let jpeg = jpeg_bytes(64, 64, &Exif::default());
        self.write(name, &jpeg[..jpeg.len() / 2])
    }

    /// A PNG with the pixel data of 1 x 1, but its IHDR gives [`LYING_SIZE`] x [`LYING_SIZE`]. The IHDR CRC is
    /// correct, so only the size check of a decoder stops it.
    pub fn lying_png(&self, name: impl AsRef<OsStr>) -> io::Result<PathBuf> {
        let mut png = png_bytes(1, 1);
        // Signature (8), IHDR length (4), "IHDR" (4), width (4), height (4), ..., CRC over bytes 12..29.
        png[16..20].copy_from_slice(&LYING_SIZE.to_be_bytes());
        png[20..24].copy_from_slice(&LYING_SIZE.to_be_bytes());
        let crc = crc32(&png[12..29]);
        png[29..33].copy_from_slice(&crc.to_be_bytes());
        self.write(name, &png)
    }

    pub fn empty(&self, name: impl AsRef<OsStr>) -> io::Result<PathBuf> {
        self.write(name, &[])
    }

    /// A 16 x 16 JPEG with the name [`non_utf8_name`].
    pub fn non_utf8_jpeg(&self) -> io::Result<PathBuf> {
        self.jpeg(non_utf8_name(), 16, 16, &Exif::default())
    }
}

impl Drop for Fixtures {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A file name that is not UTF-8: `photo-` 0xFF 0xFE `.jpg`.
pub fn non_utf8_name() -> &'static OsStr {
    OsStr::from_bytes(b"photo-\xff\xfe.jpg")
}

fn pixels(width: u32, height: u32) -> RgbImage {
    RgbImage::from_fn(width, height, |x, y| image::Rgb([x as u8, y as u8, 128]))
}

pub fn png_bytes(width: u32, height: u32) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    pixels(width, height)
        .write_to(&mut out, ImageFormat::Png)
        .expect("PNG encode");
    out.into_inner()
}

pub fn jpeg_bytes(width: u32, height: u32, exif: &Exif) -> Vec<u8> {
    jpeg_of(&pixels(width, height), 90, exif)
}

/// `img` as a JPEG of `quality`, with the EXIF fields of `exif`.
pub fn jpeg_of(img: &RgbImage, quality: u8, exif: &Exif) -> Vec<u8> {
    let mut out = Vec::new();
    let mut enc = JpegEncoder::new_with_quality(&mut out, quality);
    let tiff = exif_tiff(exif);
    if !tiff.is_empty() {
        enc.set_exif_metadata(tiff).expect("JPEG EXIF");
    }
    enc.write_image(
        img,
        img.width(),
        img.height(),
        image::ExtendedColorType::Rgb8,
    )
    .expect("JPEG encode");
    out
}

/// `img` in `format`, with no metadata. GIF, WebP and BMP are lossless or palette encodes of `image`.
pub fn encode(img: &RgbImage, format: ImageFormat) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, format).expect("encode");
    out.into_inner()
}

/// The four quadrant colours of [`quadrants`]: top left, top right, bottom left, bottom right.
pub const QUADRANT_COLOURS: [[u8; 3]; 4] = [[255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 255]];

/// A `width` x `height` image with one flat colour of [`QUADRANT_COLOURS`] in each quadrant. A test finds the
/// orientation of a decoded copy from its corners.
pub fn quadrants(width: u32, height: u32) -> RgbImage {
    RgbImage::from_fn(width, height, |x, y| {
        let i = usize::from(x >= width / 2) + 2 * usize::from(y >= height / 2);
        image::Rgb(QUADRANT_COLOURS[i])
    })
}

/// A photo-like test image: shading, a disc, a bar and pixel noise. Seed 0 and each other seed give two
/// different scenes.
pub fn scene(w: u32, h: u32, seed: u32) -> RgbImage {
    let (cx, cy, r) = match seed {
        0 => (0.35, 0.4, 0.2),
        _ => (0.7, 0.65, 0.15),
    };
    RgbImage::from_fn(w, h, |x, y| {
        let (fx, fy) = (x as f32 / w as f32, y as f32 / h as f32);
        let disc = (fx - cx).powi(2) + (fy - cy).powi(2) < r * r;
        let bar = if seed == 0 {
            (0.7..0.8).contains(&fx)
        } else {
            (0.1..0.25).contains(&fy)
        };
        let base = if seed == 0 { fy } else { 1.0 - fx };
        let v = if disc {
            0.95
        } else if bar {
            0.05
        } else {
            0.2 + 0.5 * base
        };
        // Noise of -20 to +20 grey levels from a hash of the position.
        let noise = (x.wrapping_mul(2_654_435_761) ^ y.wrapping_mul(40_503)) % 41;
        let g = (v * 255.0 + noise as f32 - 20.0).clamp(0.0, 255.0) as u8;
        image::Rgb([g, g.saturating_sub(30), 255 - g / 2])
    })
}

/// Damaged copies of a good file (MED-004): the first half, zero bytes, and one byte inverted in the middle.
pub fn damaged(good: &[u8]) -> [(&'static str, Vec<u8>); 3] {
    let mut flipped = good.to_vec();
    flipped[good.len() / 2] ^= 0xff;
    [
        ("truncated", good[..good.len() / 2].to_vec()),
        ("empty", Vec::new()),
        ("byte flipped", flipped),
    ]
}

/// The HEIC and AVIF files that `tools/heif-fixtures.py` makes, with their names. They are hexadecimal text in the
/// repository, because the check of the public export reads only text.
///
/// `photo.*`, `alpha.*`, `ten-bit`, `p3`, `limited`, `flipped` and `two` hold four colour quadrants, 96 x 64 as stored.
/// `photo.*` has a turn of 90 degrees in the container and also in its EXIF block. `grid*` holds a gradient of 300 x 200
/// in tiles of 64 x 64, also `mirror-grid`. The one of `grid-pq` is brighter in each row of tiles. `mixed*` holds AV1 and
/// HEVC data, and its primary item or first tile is AV1. In `stale-size`, the data of the grid looks like a colour box.
pub fn heif_files() -> Vec<(&'static str, Vec<u8>)> {
    let digit = |b: u8| (b as char).to_digit(16).expect("a hexadecimal digit") as u8;
    (include_str!("../fixtures/heif.txt").lines())
        .map(|line| {
            let (name, hex) = line.split_once(' ').expect("a name and the bytes");
            let pairs = hex.as_bytes().as_chunks::<2>().0;
            (
                name,
                pairs
                    .iter()
                    .map(|&[a, b]| digit(a) << 4 | digit(b))
                    .collect(),
            )
        })
        .collect()
}

/// The bytes of a file of [`heif_files`].
pub fn heif(name: &str) -> Vec<u8> {
    let mut all = heif_files().into_iter();
    all.find(|f| f.0 == name).expect("a file of `heif_files`").1
}

/// The HEIC and AVIF sample folder of `VERNICIA_SAMPLES_HEIF`, with the rules of [`samples`].
pub fn samples_heif() -> Option<PathBuf> {
    sample_dir("VERNICIA_SAMPLES_HEIF")
}

/// The TIFF structure of the EXIF APP1 segment, without the `Exif\0\0` prefix. Empty when `exif` has no field.
pub fn exif_tiff(exif: &Exif) -> Vec<u8> {
    let field = |tag, value| Field {
        tag,
        ifd_num: In::PRIMARY,
        value,
    };
    let ascii = |s: &str| Value::Ascii(vec![s.as_bytes().to_vec()]);
    let mut fields = Vec::new();
    if let Some(date) = &exif.date {
        fields.push(field(Tag::DateTimeOriginal, ascii(date)));
    }
    if let Some(o) = exif.orientation {
        fields.push(field(Tag::Orientation, Value::Short(vec![o])));
    }
    if let Some(o) = exif.orientation_long {
        fields.push(field(Tag::Orientation, Value::Long(vec![o])));
    }
    if let Some(o) = &exif.offset {
        fields.push(field(Tag::OffsetTimeOriginal, ascii(o)));
    }
    for (tag, s) in [
        (Tag::Make, &exif.make),
        (Tag::Model, &exif.model),
        (Tag::LensModel, &exif.lens),
        (Tag::SubSecTimeOriginal, &exif.subsec),
        (Tag::BodySerialNumber, &exif.body_serial),
    ] {
        if let Some(s) = s {
            fields.push(field(tag, ascii(s)));
        }
    }
    for (tag, r) in [
        (Tag::ExposureTime, exif.exposure_time),
        (Tag::FNumber, exif.f_number),
        (Tag::FocalLength, exif.focal_length),
    ] {
        if let Some((num, denom)) = r {
            fields.push(field(tag, Value::Rational(vec![Rational { num, denom }])));
        }
    }
    if let Some(note) = &exif.maker_note {
        fields.push(field(Tag::MakerNote, Value::Undefined(note.clone(), 0)));
    }
    if let Some(iso) = exif.iso {
        fields.push(field(Tag::PhotographicSensitivity, Value::Short(vec![iso])));
    }
    if let Some((lat, lon)) = exif.gps {
        fields.push(field(Tag::GPSVersionID, Value::Byte(vec![2, 3, 0, 0])));
        fields.push(field(
            Tag::GPSLatitudeRef,
            ascii(if lat < 0.0 { "S" } else { "N" }),
        ));
        fields.push(field(Tag::GPSLatitude, dms(lat)));
        fields.push(field(
            Tag::GPSLongitudeRef,
            ascii(if lon < 0.0 { "W" } else { "E" }),
        ));
        fields.push(field(Tag::GPSLongitude, dms(lon)));
    }
    if fields.is_empty() {
        return Vec::new();
    }
    let mut writer = Writer::new();
    for f in &fields {
        writer.push_field(f);
    }
    let mut out = Cursor::new(Vec::new());
    writer.write(&mut out, false).expect("EXIF write");
    out.into_inner()
}

/// A big-endian MakerNote IFD after `head`, with `(tag, type, count, value)` entries and then `data`. Offsets in
/// the values count from the start of the MakerNote.
pub fn maker_note_ifd(head: &[u8], entries: &[(u16, u16, u32, [u8; 4])], data: &[u8]) -> Vec<u8> {
    let mut out = head.to_vec();
    out.extend((entries.len() as u16).to_be_bytes());
    for &(tag, typ, count, value) in entries {
        out.extend(tag.to_be_bytes());
        out.extend(typ.to_be_bytes());
        out.extend(count.to_be_bytes());
        out.extend(value);
    }
    out.extend(0u32.to_be_bytes());
    out.extend_from_slice(data);
    out
}

/// The 14-byte head of an Apple MakerNote: `Apple iOS`, NUL, version 1 and the byte order `MM`.
pub const APPLE_NOTE_HEAD: &[u8; 14] = b"Apple iOS\0\0\x01MM";

/// An Apple MakerNote with one entry: BurstUUID (0x000b, ASCII) with `uuid` and a NUL. A value of up to 4 bytes is
/// in the entry.
pub fn apple_maker_note(uuid: &[u8]) -> Vec<u8> {
    let mut data = uuid.to_vec();
    data.push(0);
    let count = data.len() as u32;
    if count <= 4 {
        let mut v = [0; 4];
        v[..data.len()].copy_from_slice(&data);
        return maker_note_ifd(APPLE_NOTE_HEAD, &[(0x000b, 2, count, v)], &[]);
    }
    let at = APPLE_NOTE_HEAD.len() as u32 + 2 + 12 + 4;
    maker_note_ifd(
        APPLE_NOTE_HEAD,
        &[(0x000b, 2, count, at.to_be_bytes())],
        &data,
    )
}

/// A Panasonic MakerNote in big-endian order with one entry: SequenceNumber (0x002b, one LONG) with `seq`.
pub fn panasonic_maker_note(seq: u32) -> Vec<u8> {
    maker_note_ifd(
        b"Panasonic\0\0\0",
        &[(0x002b, 4, 1, seq.to_be_bytes())],
        &[],
    )
}

/// A Samsung trailer: each entry `(type, name, value)` as data, then the `SEFH` directory and the `SEFT` footer.
/// Append it to a JPEG.
pub fn samsung_trailer(entries: &[(u16, &[u8], &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut dir = Vec::new();
    let mut at = Vec::new();
    for &(typ, name, value) in entries {
        at.push(out.len());
        out.extend([0, 0]);
        out.extend(typ.to_le_bytes());
        out.extend((name.len() as u32).to_le_bytes());
        out.extend_from_slice(name);
        out.extend_from_slice(value);
    }
    let head = out.len();
    for (i, &(typ, name, value)) in entries.iter().enumerate() {
        dir.extend([0, 0]);
        dir.extend(typ.to_le_bytes());
        dir.extend(((head - at[i]) as u32).to_le_bytes());
        dir.extend(((8 + name.len() + value.len()) as u32).to_le_bytes());
    }
    out.extend(b"SEFH");
    out.extend(107u32.to_le_bytes());
    out.extend((entries.len() as u32).to_le_bytes());
    out.extend(dir);
    out.extend(((12 + 12 * entries.len()) as u32).to_le_bytes());
    out.extend(b"SEFT");
    out
}

/// The XMP packet of a motion photo in the Google Container format. Each item is (Mime, Semantic, Length, Padding),
/// and the values go into the packet as they are.
pub fn motion_xmp(items: &[(&str, &str, &str, &str)], still_us: &str) -> String {
    let items: String = items
        .iter()
        .map(|(mime, semantic, length, padding)| {
            format!(
                r#"<rdf:li rdf:parseType="Resource"><Container:Item Item:Mime="{mime}" Item:Semantic="{semantic}" Item:Length="{length}" Item:Padding="{padding}"/></rdf:li>"#
            )
        })
        .collect();
    format!(
        r#"<?xpacket begin="" id="W5M0MpCehiHzreSzNTczkc9d"?><x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description rdf:about="" xmlns:GCamera="http://ns.google.com/photos/1.0/camera/" xmlns:Container="http://ns.google.com/photos/1.0/container/" xmlns:Item="http://ns.google.com/photos/1.0/container/item/" GCamera:MotionPhoto="1" GCamera:MotionPhotoVersion="1" GCamera:MotionPhotoPresentationTimestampUs="{still_us}"><Container:Directory><rdf:Seq>{items}</rdf:Seq></Container:Directory></rdf:Description></rdf:RDF></x:xmpmeta><?xpacket end="w"?>"#
    )
}

/// MP4 boxes of (type, payload), one after the other. The payload is not a real video.
pub fn mp4(boxes: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    for (kind, payload) in boxes {
        out.extend((8 + payload.len() as u32).to_be_bytes());
        out.extend_from_slice(*kind);
        out.extend_from_slice(payload);
    }
    out
}

/// The values of [`video_bytes`]. The file has the boxes of a real video and no picture data.
#[derive(Clone, Debug)]
pub struct VideoSpec<'a> {
    /// The main brand, for example `isom`, `qt  ` or `3gp4`.
    pub brand: &'a [u8; 4],
    /// The size of the stored pictures.
    pub size: (u16, u16),
    /// The turn to the right for the display: 0, 90, 180 or 270.
    pub turn: u16,
    /// The time of the file header in seconds since 1970. `None` writes 0, for a clock that was not set.
    pub utc: Option<i64>,
    pub duration_ms: u32,
    pub codec: &'a [u8; 4],
    /// The Apple names and texts in `meta`.
    pub apple: &'a [(&'a str, &'a str)],
    /// The boxes in `udta`.
    pub udta: &'a [u8],
    /// Header boxes of version 1, with times and lengths of 8 bytes, and an `mdat` with a size of 8 bytes.
    pub wide: bool,
    /// The index comes after the picture data.
    pub index_last: bool,
}

impl Default for VideoSpec<'_> {
    fn default() -> Self {
        Self {
            brand: b"isom",
            size: (1920, 1080),
            turn: 0,
            utc: None,
            duration_ms: 83_400,
            codec: b"avc1",
            apple: &[],
            udta: &[],
            wide: false,
            index_last: false,
        }
    }
}

/// An MP4, MOV or 3GP file with the values of `v`.
pub fn video_bytes(v: &VideoSpec) -> Vec<u8> {
    let time = v.utc.map_or(0, |t| (t + 2_082_844_800) as u64);
    let num = |n: u64| match v.wide {
        true => n.to_be_bytes().to_vec(),
        false => (n as u32).to_be_bytes().to_vec(),
    };
    let version = [u8::from(v.wide), 0, 0, 0];
    let turn: [i32; 4] = match v.turn {
        90 => [0, 1, -1, 0],
        180 => [-1, 0, 0, -1],
        270 => [0, -1, 1, 0],
        _ => [1, 0, 0, 1],
    };
    let [a, b, c, d] = turn.map(|n| n << 16);
    let matrix = [a, b, 0, c, d, 0, 0, 0, 1 << 30]
        .map(i32::to_be_bytes)
        .concat();
    let head = |scale: u32| {
        let len = u64::from(v.duration_ms) * u64::from(scale) / 1000;
        [
            &version[..],
            &num(time),
            &num(time),
            &scale.to_be_bytes(),
            &num(len),
        ]
        .concat()
    };
    let mvhd = [&head(1000)[..], &[0; 16], &matrix, &[0; 28]].concat();
    let len = num(v.duration_ms.into());
    let shown = [v.size.0, v.size.1]
        .map(|n| (u32::from(n) << 16).to_be_bytes())
        .concat();
    let tkhd = [
        &version[..],
        &num(time),
        &num(time),
        &[0, 0, 0, 1, 0, 0, 0, 0],
        &len,
        &[0; 16],
        &matrix,
        &shown,
    ]
    .concat();
    let entry = [
        &[0; 24][..],
        &v.size.0.to_be_bytes(),
        &v.size.1.to_be_bytes(),
        &[0; 50],
    ]
    .concat();
    let stsd = [&[0, 0, 0, 0, 0, 0, 0, 1][..], &mp4(&[(v.codec, &entry)])].concat();
    let stbl = mp4(&[(b"stsd", &stsd)]);
    let minf = mp4(&[(b"stbl", &stbl)]);
    let hdlr = |kind: &[u8]| [&[0; 8][..], kind, &[0; 13]].concat();
    let track = |kind: &[u8], tkhd: &[u8], minf: &[u8]| {
        let mdhd = [&head(30_000)[..], &[0; 4]].concat();
        let mdia = mp4(&[(b"mdhd", &mdhd), (b"hdlr", &hdlr(kind)), (b"minf", minf)]);
        mp4(&[(b"tkhd", tkhd), (b"mdia", &mdia)])
    };
    // The sound comes first, as in the files of some cameras.
    let mut moov = mp4(&[
        (b"mvhd", &mvhd),
        (b"trak", &track(b"soun", &tkhd, &[])),
        (b"trak", &track(b"vide", &tkhd, &minf)),
        (b"udta", v.udta),
    ]);
    if !v.apple.is_empty() {
        let mut keys = (v.apple.len() as u64).to_be_bytes().to_vec();
        let mut list = Vec::new();
        for (i, (name, text)) in (1u32..).zip(v.apple) {
            keys.extend(mp4(&[(b"mdta", name.as_bytes())]));
            let data = [&[0, 0, 0, 1, 0, 0, 0, 0], text.as_bytes()].concat();
            list.extend(mp4(&[(&i.to_be_bytes(), &mp4(&[(b"data", &data)]))]));
        }
        let meta = mp4(&[
            (b"hdlr", &hdlr(b"mdta")),
            (b"keys", &keys),
            (b"ilst", &list),
        ]);
        moov.extend(mp4(&[(b"meta", &meta)]));
    }
    let moov = mp4(&[(b"moov", &moov)]);
    let ftyp = mp4(&[(b"ftyp", &[&v.brand[..], &[0; 4], v.brand].concat())]);
    let mdat = match v.wide {
        true => [
            &[0, 0, 0, 1][..],
            b"mdat",
            &80u64.to_be_bytes(),
            &[0x55; 64],
        ]
        .concat(),
        false => mp4(&[(b"mdat", &[0x55; 64])]),
    };
    match v.index_last {
        true => [ftyp, mdat, moov].concat(),
        false => [ftyp, moov, mdat].concat(),
    }
}

/// The box `©xyz` or `©day` of the user data, with `kind` as `xyz` or `day`.
pub fn udta_text(kind: &[u8; 3], text: &str) -> Vec<u8> {
    let payload = [
        &(text.len() as u16).to_be_bytes()[..],
        &[0x15, 0xc7],
        text.as_bytes(),
    ]
    .concat();
    mp4(&[(&[0xa9, kind[0], kind[1], kind[2]], &payload)])
}

/// The 3GP box `loci` with the name of a place.
pub fn loci(name: &str, lat: f64, lon: f64) -> Vec<u8> {
    let n = |deg: f64| ((deg * 65536.0) as i32).to_be_bytes();
    let v = [
        &[0, 0, 0, 0, 0x15, 0xc7][..],
        name.as_bytes(),
        &[0, 0],
        &n(lon),
        &n(lat),
        &[0; 4],
        b"earth\0\0",
    ];
    mp4(&[(b"loci", &v.concat())])
}

/// The JPEG `still` with `xmp` in an APP1 segment after its other APPn segments, then `video` and `trailer`.
pub fn motion_jpeg(still: &[u8], xmp: &str, video: &[u8], trailer: &[u8]) -> Vec<u8> {
    const HEAD: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
    let mut at = 2;
    while still[at + 1] & 0xf0 == 0xe0 {
        at += 2 + usize::from(u16::from_be_bytes([still[at + 2], still[at + 3]]));
    }
    let len = u16::try_from(2 + HEAD.len() + xmp.len()).expect("XMP fits in one segment");
    let app1 = [&[0xff, 0xe1], &len.to_be_bytes()[..], HEAD, xmp.as_bytes()].concat();
    [&still[..at], &app1, &still[at..], video, trailer].concat()
}

/// Degrees, minutes and seconds (in 1/1000 s) of the absolute value.
fn dms(deg: f64) -> Value {
    let ms = (deg.abs() * 3_600_000.0).round() as u64;
    let r = |num: u64, denom: u32| Rational {
        num: num as u32,
        denom,
    };
    Value::Rational(vec![
        r(ms / 3_600_000, 1),
        r(ms / 60_000 % 60, 1),
        r(ms % 60_000, 1000),
    ])
}

/// One IFD entry of [`tiff_1x1`]: a value in the entry, or an offset into the tail.
#[derive(Clone, Copy, Debug)]
pub struct TiffEntry {
    pub tag: u16,
    pub typ: u16,
    pub count: u32,
    value: u32,
    in_tail: bool,
}

impl TiffEntry {
    /// The value is in the entry: a SHORT or a LONG, or up to 4 bytes.
    pub fn inline(tag: u16, typ: u16, count: u32, value: u32) -> Self {
        Self {
            tag,
            typ,
            count,
            value,
            in_tail: false,
        }
    }

    /// The value is at byte `at` of the tail.
    pub fn tail(tag: u16, typ: u16, count: u32, at: u32) -> Self {
        Self {
            tag,
            typ,
            count,
            value: at,
            in_tail: true,
        }
    }
}

/// A little-endian TIFF with a 1 x 1 grey pixel. `pad` comes after the 8-byte header, and IFD0 follows it. IFD0
/// has the image entries and `ifd0`. When `exif` is not empty, IFD0 points to an Exif IFD with `exif`. `tail` comes
/// last: [`TiffEntry::tail`] values point into it.
pub fn tiff_1x1(pad: &[u8], ifd0: &[TiffEntry], exif: &[TiffEntry], tail: &[u8]) -> Vec<u8> {
    let ifd0_at = 8 + pad.len() as u32;
    let n0 = 9 + ifd0.len() as u32 + u32::from(!exif.is_empty());
    let exif_at = ifd0_at + 2 + 12 * n0 + 4;
    let pixel_at = exif_at
        + if exif.is_empty() {
            0
        } else {
            2 + 12 * exif.len() as u32 + 4
        };
    let tail_at = pixel_at + 2;
    let short = |tag, v| TiffEntry::inline(tag, 3, 1, v);
    let mut entries = vec![
        short(256, 1),
        short(257, 1),
        short(258, 8),
        short(259, 1),
        short(262, 1),
        TiffEntry::inline(273, 4, 1, pixel_at),
        short(277, 1),
        short(278, 1),
        TiffEntry::inline(279, 4, 1, 1),
    ];
    entries.extend_from_slice(ifd0);
    if !exif.is_empty() {
        entries.push(TiffEntry::inline(0x8769, 4, 1, exif_at));
    }
    entries.sort_by_key(|e| e.tag);
    let mut out = b"II*\0".to_vec();
    out.extend(ifd0_at.to_le_bytes());
    out.extend_from_slice(pad);
    for list in [&entries[..], exif].into_iter().filter(|l| !l.is_empty()) {
        out.extend((list.len() as u16).to_le_bytes());
        for e in list {
            out.extend(e.tag.to_le_bytes());
            out.extend(e.typ.to_le_bytes());
            out.extend(e.count.to_le_bytes());
            let v = if e.in_tail {
                tail_at + e.value
            } else {
                e.value
            };
            out.extend(v.to_le_bytes());
        }
        out.extend(0u32.to_le_bytes());
    }
    assert_eq!(out.len() as u32, pixel_at);
    out.extend([0x80, 0]);
    out.extend_from_slice(tail);
    out
}

/// A 1 x 1 PNG with an iCCP chunk whose zlib stream inflates to about `inflated` zero bytes. The stream is one
/// fixed Huffman block of a literal 0 and copies of 258 bytes at distance 1: 13 bits for each copy.
pub fn png_with_iccp(inflated: u64) -> Vec<u8> {
    let mut z = vec![0x78, 0x01];
    let (mut acc, mut n) = (0u64, 0u32);
    let mut put = |z: &mut Vec<u8>, bits: u64, len: u32| {
        acc |= bits << n;
        n += len;
        while n >= 8 {
            z.push(acc as u8);
            acc >>= 8;
            n -= 8;
        }
    };
    // BFINAL 1, BTYPE 01. Huffman codes go most significant bit first, so each code is reversed here.
    put(&mut z, 0b011, 3);
    put(&mut z, 0b0000_1100, 8); // Literal 0: 00110000.
    let copy = 0b1010_0011; // Length 258 (code 285): 11000101, then distance 1: 00000.
    for _ in 0..inflated / 258 {
        put(&mut z, copy, 13);
    }
    put(&mut z, 0, 7 + 7); // End of block (0000000), and padding.
    z.extend([0; 4]); // The Adler-32 is wrong: the reader must stop before it.
    let mut data = b"icc\0\0".to_vec();
    data.extend(z);
    let mut png = png_bytes(1, 1);
    // Signature (8) and IHDR (25).
    png.splice(33..33, png_chunk(b"iCCP", &data));
    png
}

/// One PNG chunk: length, `kind`, `data` and CRC.
pub fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut chunk = (data.len() as u32).to_be_bytes().to_vec();
    chunk.extend(kind);
    chunk.extend(data);
    let crc = crc32(&chunk[4..]);
    chunk.extend(crc.to_be_bytes());
    chunk
}

/// `img` as an extended lossless WebP (VP8X, VP8L) with an EXIF chunk. The chunk header states the length `len`,
/// and `exif` follows it.
pub fn webp_with_exif(img: &RgbImage, len: u32, exif: &[u8]) -> Vec<u8> {
    let simple = encode(img, ImageFormat::WebP);
    assert_eq!(&simple[12..16], b"VP8L", "a lossless WebP");
    let mut body = b"WEBPVP8X\x0a\0\0\0\x08\0\0\0".to_vec();
    body.extend(&(img.width() - 1).to_le_bytes()[..3]);
    body.extend(&(img.height() - 1).to_le_bytes()[..3]);
    body.extend(&simple[12..]);
    body.extend(b"EXIF");
    body.extend(len.to_le_bytes());
    body.extend(exif);
    if exif.len() % 2 == 1 {
        body.push(0);
    }
    let mut out = b"RIFF".to_vec();
    out.extend((body.len() as u32).to_le_bytes());
    out.extend(body);
    out
}

/// A GIF with a 1 x 1 screen and one frame of `w` x `h` at 0, 0, with a 1-pixel LZW stream.
pub fn gif_frame_over_screen(w: u16, h: u16) -> Vec<u8> {
    let mut g = b"GIF89a\x01\0\x01\0\x80\0\0\0\0\0\xff\xff\xff,\0\0\0\0".to_vec();
    g.extend(w.to_le_bytes());
    g.extend(h.to_le_bytes());
    g.extend(b"\0\x02\x02\x4c\x01\0;");
    g
}

/// CRC-32 (ISO 3309), as PNG uses it.
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

/// The private sample folder of `VERNICIA_SAMPLES`. `None`, with a SKIP line on stderr, when the variable is not
/// set. Use: `let Some(dir) = samples() else { return };`. A test opens the files read-only and copies them into a
/// [`Fixtures`] folder before a change.
pub fn samples() -> Option<PathBuf> {
    sample_dir("VERNICIA_SAMPLES")
}

/// The RAW sample folder of `VERNICIA_SAMPLES_RAW`, with the rules of [`samples`].
pub fn samples_raw() -> Option<PathBuf> {
    sample_dir("VERNICIA_SAMPLES_RAW")
}

fn sample_dir(var: &str) -> Option<PathBuf> {
    match std::env::var_os(var) {
        Some(dir) if !dir.is_empty() => Some(dir.into()),
        _ => {
            eprintln!("SKIP: {var} is not set. The sample tests do not run.");
            None
        }
    }
}
