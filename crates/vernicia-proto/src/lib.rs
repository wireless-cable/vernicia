//! IPC message types, framing, size limits and reply validation between the UI process and the helpers.
//!
//! The crate does no I/O. A file or a memfd travels next to the request frame (SCM_RIGHTS). A message refers to
//! it only through `FdSlot`, an index into the fds of the same frame. The receiver never trusts a raw fd number.
//!
//! Output buffers come from the main process. Each request that produces bytes or pixels names a memfd in `out`
//! that the main process made and sized. The helper writes into it and never creates or resizes a buffer. A reply
//! carries no fds.
//!
//! The main process reads each reply frame only through `check_reply`. `decode` is for the helper side and tests.

use serde::de::{self, DeserializeOwned, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::marker::PhantomData;
use std::ops::Deref;

mod validate;
pub use validate::{Checked, Error, check_reply, id_ok, is_format_char, text_ok};

/// VLT-023: a place for the bytes of a locked picture. The locked view decrypts only into such a place. A type with this
/// mark has no name on a disk. `vernicia-platform` has the only two of the program. `outbuf::InputBuf` gives its bytes only to
/// a helper that works for nothing else than the locked view. `copies::Copy` is a plain copy in memory for another program,
/// after a command of the user (VLT-025). A `Vec` or a `File` cannot have the mark outside this crate.
pub trait PrivateSink: std::io::Write {}

/// Protocol version. The helper sends it in `Hello`. The main process sends no work on a mismatch.
pub const PROTO_VERSION: u16 = 11;
/// Maximum size of one encoded frame in bytes.
pub const MAX_FRAME: usize = 64 * 1024;
/// Maximum image area in pixels, for each width and height in a reply.
pub const MAX_PIXELS: u64 = 400_000_000;
/// Maximum size in bytes of a JPEG output buffer.
pub const MAX_JPEG_BYTES: u64 = 32 * 1024 * 1024;
/// Added to `edge * edge * 3` in `jpeg_buf_len` for JPEG headers and metadata.
pub const JPEG_HEADROOM: u64 = 64 * 1024;
/// Maximum length in bytes of the text of an `Err` reply.
pub const MAX_ERR_TEXT: usize = 1024;
/// Maximum length in bytes of a metadata string (camera model, lens).
pub const MAX_NAME: usize = 256;
/// Earliest capture time, in Unix seconds (1800-01-01T00:00:00Z).
pub const MIN_CAPTURE_TIME: i64 = -5_364_662_400;
/// Latest capture time, in Unix seconds (2200-01-01T00:00:00Z).
pub const MAX_CAPTURE_TIME: i64 = 7_258_118_400;
/// The lowest UTC offset of a capture time in minutes (-12:00).
pub const MIN_UTC_OFFSET: i16 = -720;
/// The highest UTC offset of a capture time in minutes (+14:00).
pub const MAX_UTC_OFFSET: i16 = 840;
/// The exposure times of a probe reply in seconds: 1/100000 to 3600.
pub const EXPOSURE_RANGE: (Ratio, Ratio) = (
    Ratio {
        num: 1,
        den: 100_000,
    },
    Ratio { num: 3600, den: 1 },
);
/// The f-numbers of a probe reply: 0.5 to 128.
pub const F_NUMBER_RANGE: (Ratio, Ratio) = (Ratio { num: 1, den: 2 }, Ratio { num: 128, den: 1 });
/// The focal lengths of a probe reply in millimetres: 0.5 to 5000.
pub const FOCAL_LENGTH_RANGE: (Ratio, Ratio) =
    (Ratio { num: 1, den: 2 }, Ratio { num: 5000, den: 1 });
/// The highest sub-second part of a capture time in milliseconds.
pub const MAX_SUBSEC_MS: u16 = 999;
/// Maximum length in bytes of an identifier of a probe reply (burst identifier, body serial number). An
/// identifier has 1 to `MAX_ID` bytes, and each byte is ASCII graphic (`!` to `~`).
pub const MAX_ID: usize = 64;
/// The ISO values of a probe reply: 1 to 10,000,000.
pub const ISO_RANGE: std::ops::RangeInclusive<u32> = 1..=10_000_000;
/// The shortest video part of a `Motion` reply in bytes: two MP4 box headers.
pub const MIN_MOTION_LEN: u64 = 16;
/// The longest length of a video in a probe reply in milliseconds: 1000 hours.
pub const MAX_DURATION_MS: u64 = 3_600_000_000;
/// The latest time of the still image in the video of a motion photo, in microseconds: 10 minutes.
pub const MAX_STILL_US: u32 = 600_000_000;
/// The version of the perceptual hash in the `Thumb` reply. A new version gives other hashes for the same image:
/// core compares only hashes of one version. Version 1: the thumbnail scaled to 32 x 32 grey with a triangle
/// filter, the DCT-II of that image, and the 8 x 8 lowest frequencies. Bit `8 * v + u` is 1 when the coefficient
/// of row frequency `v` and column frequency `u` is above the median of the 63 coefficients without the DC term.
/// Bit 0 (the DC term) is always 0, so the hash has 63 bits of content.
pub const PHASH_VERSION: u16 = 1;
/// Maximum number of items in a `DecodeCached` batch and in its reply.
pub const MAX_BATCH: usize = 64;
/// Maximum number of entries in the sandbox layer list of `Hello`.
pub const MAX_LAYERS: usize = 8;
/// Maximum number of values in an embedding.
pub const MAX_EMBEDDING: usize = 2048;
/// Maximum absolute value of one embedding value.
pub const MAX_EMBEDDING_ABS: f32 = 1e3;
/// Minimum sum of the squares of the values of an embedding, in f32. A smaller vector has no usable direction.
pub const MIN_EMBEDDING_NORM_SQ: f32 = 1e-12;
/// Maximum number of combining marks in a row in a reply string.
pub const MAX_COMBINING_RUN: usize = 8;
/// Maximum number of face boxes in one reply.
pub const MAX_FACES: usize = 256;
/// The lowest Landlock ABI that a helper accepts. ABI 6 (Linux 6.12) adds the abstract-socket and signal scopes.
/// Below it, the helper takes no work, and the main process sends none.
pub const MIN_LANDLOCK_ABI: u8 = 6;

/// True when `abi` is at least `MIN_LANDLOCK_ABI`. 0 is a kernel without Landlock.
pub fn landlock_abi_ok(abi: u8) -> bool {
    abi >= MIN_LANDLOCK_ABI
}

/// The layers that a helper must apply before the main process sends work. Network isolation is best effort.
pub const REQUIRED_LAYERS: [Layer; 5] = [
    Layer::NoNewPrivs,
    Layer::Rlimits,
    Layer::ClearedEnv,
    Layer::Landlock,
    Layer::Seccomp,
];

/// True when `head`, the first 12 bytes of a file, starts a HEIC, HEIF or AVIF file: an `ftyp` box with one of these main
/// brands. The import and the helper use this one list. A video has other brands.
pub fn is_heif(head: &[u8]) -> bool {
    const BRANDS: [&[u8; 4]; 14] = [
        b"heic", b"heix", b"heim", b"heis", b"hevc", b"hevx", b"hevm", b"hevs", b"mif1", b"mif2",
        b"mif3", b"msf1", b"avif", b"avis",
    ];
    head.get(4..8) == Some(b"ftyp")
        && (head.get(8..12)).is_some_and(|b| BRANDS.iter().any(|x| x[..] == *b))
}

/// True when `head`, the first 12 bytes of a file, starts an MP4, MOV or 3GP file: an `ftyp` box with one of these main
/// brands, or the first box of an old MOV file, which has no `ftyp`. The import and the helper use this one list. A photo
/// or an audio file has other brands.
pub fn is_video(head: &[u8]) -> bool {
    const BRANDS: [&[u8]; 20] = [
        b"qt  ", b"iso", b"mp4", b"mp71", b"avc1", b"hvc1", b"av01", b"3gp", b"3gr", b"3gs",
        b"3ge", b"3gg", b"3g2", b"M4V", b"MSNV", b"XAVC", b"mmp4", b"f4v ", b"F4V ", b"dash",
    ];
    match head.get(4..8) {
        Some(b"ftyp") => (head.get(8..12)).is_some_and(|b| BRANDS.iter().any(|x| b.starts_with(x))),
        Some(b"moov" | b"mdat" | b"wide" | b"skip" | b"free" | b"pnot") => true,
        _ => false,
    }
}

/// The size of the JPEG output buffer for a requested edge: `min(MAX_JPEG_BYTES, edge * edge * 3 + JPEG_HEADROOM)`.
/// `EmbeddedPreview` has no edge and uses `MAX_JPEG_BYTES`.
pub fn jpeg_buf_len(edge: u32) -> u64 {
    (u64::from(edge) * u64::from(edge))
        .saturating_mul(3)
        .saturating_add(JPEG_HEADROOM)
        .min(MAX_JPEG_BYTES)
}

/// Index into the fds that travel with the same request frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FdSlot(pub u8);

/// The length of a sealed output buffer.
///
/// Contract: the platform crate makes a value only after `F_GET_SEALS` on the memfd shows
/// `F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_SEAL`. The length is then the `fstat` size of that memfd.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SealedLen(u64);

impl SealedLen {
    /// Call only after the seal check of the type contract.
    pub fn after_seal_check(len: u64) -> Self {
        Self(len)
    }
    pub fn get(self) -> u64 {
        self.0
    }
}

/// A sequence of at most `N` items. Decode rejects a longer sequence before it allocates for it.
#[derive(Clone, Debug, PartialEq)]
pub struct Bounded<T, const N: usize>(Vec<T>);

impl<T, const N: usize> Bounded<T, N> {
    /// Returns `None` when `items` has more than `N` items.
    pub fn new(items: Vec<T>) -> Option<Self> {
        (items.len() <= N).then_some(Self(items))
    }
}

impl<T, const N: usize> Deref for Bounded<T, N> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        &self.0
    }
}

impl<T: Serialize, const N: usize> Serialize for Bounded<T, N> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(s)
    }
}

impl<'de, T: Deserialize<'de>, const N: usize> Deserialize<'de> for Bounded<T, N> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V<T, const N: usize>(PhantomData<T>);
        impl<'de, T: Deserialize<'de>, const N: usize> Visitor<'de> for V<T, N> {
            type Value = Bounded<T, N>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                write!(f, "a sequence of at most {N} items")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                if let Some(n) = seq.size_hint().filter(|&n| n > N) {
                    return Err(de::Error::invalid_length(n, &self));
                }
                let mut items = Vec::new();
                while let Some(item) = seq.next_element()? {
                    if items.len() == N {
                        return Err(de::Error::invalid_length(N + 1, &self));
                    }
                    items.push(item);
                }
                Ok(Bounded(items))
            }
        }
        d.deserialize_seq(V(PhantomData))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Size {
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PixelFormat {
    Rgb8,
    Rgba8,
    Rgba16,
}

impl PixelFormat {
    pub fn bytes_per_pixel(self) -> u64 {
        match self {
            Self::Rgb8 => 3,
            Self::Rgba8 => 4,
            Self::Rgba16 => 8,
        }
    }
}

/// Tightly packed input pixels (no row padding) in the memfd at `data`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pixels {
    pub data: FdSlot,
    pub size: Size,
    pub format: PixelFormat,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Role {
    Image,
    Video,
    Ai,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Layer {
    NoNewPrivs,
    Rlimits,
    ClearedEnv,
    Landlock,
    Seccomp,
    NetNamespace,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AiTask {
    /// `len` is the embedding length of the loaded model, at most `MAX_EMBEDDING`.
    Embed {
        len: u16,
    },
    Faces,
}

/// One `DecodeCached` item: the cached JPEG bytes in `src`, the output pixels in `out`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedItem {
    pub src: FdSlot,
    pub out: FdSlot,
}

/// Main process to helper. The reply repeats `seq`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub seq: u32,
    pub op: Op,
}

/// A request operation. Each `out` is an output memfd of the main process. Pixel output is tightly packed in
/// `format`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Op {
    /// No frame carries it. The helper sends its `Hello` reply first, with `seq` 0, and the main process checks
    /// that frame as the reply to this request.
    Hello,
    Ping,
    Probe {
        file: FdSlot,
    },
    /// `out` has the size `jpeg_buf_len(edge)`.
    Thumb {
        file: FdSlot,
        edge: u32,
        out: FdSlot,
    },
    /// `out` has the size `jpeg_buf_len(edge)`.
    Preview {
        file: FdSlot,
        edge: u32,
        out: FdSlot,
    },
    /// Each output image has a width and a height of at most `edge`. The helper makes an image smaller by the largest
    /// whole factor that keeps its width and its height at `cover` pixels or more.
    DecodeCached {
        items: Bounded<CachedItem, MAX_BATCH>,
        edge: u32,
        cover: u32,
        format: PixelFormat,
    },
    /// `preview`: the embedded preview of a RAW file, not its raw data.
    Full {
        file: FdSlot,
        format: PixelFormat,
        preview: bool,
        out: FdSlot,
    },
    /// The main process chooses the session id.
    OpenSession {
        file: FdSlot,
        session: u32,
    },
    Tile {
        session: u32,
        rect: Rect,
        format: PixelFormat,
        out: FdSlot,
    },
    /// `out` has the size `MAX_JPEG_BYTES`.
    EmbeddedPreview {
        file: FdSlot,
        out: FdSlot,
    },
    /// The AI helper gets decoded pixels only, never a file.
    Ai {
        task: AiTask,
        input: Pixels,
    },
    LoadModel {
        file: FdSlot,
    },
    /// Only the image role serves it.
    Motion {
        file: FdSlot,
    },
}

impl Op {
    /// The output buffers of the request, in the order of the `bufs` argument of `check_reply`.
    pub fn out_slots(&self) -> Vec<FdSlot> {
        match self {
            Op::Thumb { out, .. }
            | Op::Preview { out, .. }
            | Op::Full { out, .. }
            | Op::Tile { out, .. }
            | Op::EmbeddedPreview { out, .. } => vec![*out],
            Op::DecodeCached { items, .. } => items.iter().map(|i| i.out).collect(),
            _ => vec![],
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Hello {
    pub proto: u16,
    pub role: Role,
    pub layers: Bounded<Layer, MAX_LAYERS>,
    /// The Landlock ABI that the ruleset used: the lower of the kernel ABI and the ABI that the helper knows.
    /// 0 when Landlock did not apply. The main process logs it and sends no work when it is below
    /// `MIN_LANDLOCK_ABI`.
    pub landlock_abi: u8,
    /// The threads of the helper, with its main thread. The sandbox allows no other thread. The main process sends no
    /// work when it asked for another count.
    pub threads: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Gps {
    pub lat: f64,
    pub lon: f64,
}

/// A capture time from the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureTime {
    /// The wall-clock time of the camera, in seconds since 1970-01-01T00:00:00 of that clock. From
    /// `MIN_CAPTURE_TIME` to `MAX_CAPTURE_TIME`.
    pub local: i64,
    /// The offset of the wall clock from UTC in minutes, from `MIN_UTC_OFFSET` to `MAX_UTC_OFFSET`. `None` when
    /// the file has no offset: the UTC time is not known.
    pub offset: Option<i16>,
}

/// An EXIF rational. The reply check accepts it only inside the range of its field.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ratio {
    pub num: u32,
    pub den: u32,
}

impl Ratio {
    /// True when the denominator is above 0 and `lo <= self <= hi`. The compare is exact, in integers.
    pub fn within(self, (lo, hi): (Ratio, Ratio)) -> bool {
        let (n, d) = (u64::from(self.num), u64::from(self.den));
        d > 0
            && n * u64::from(lo.den) >= u64::from(lo.num) * d
            && n * u64::from(hi.den) <= u64::from(hi.num) * d
    }
}

/// The metadata of MED-003. A field that the file does not have is `None`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProbeInfo {
    /// The pixel size as the file stores it, before the orientation. The size of a HEIC, HEIF or AVIF file is the upright
    /// one, because the turn of the container is a part of the decode. Its `orientation` is always 1.
    pub size: Size,
    /// EXIF orientation, 1 to 8.
    pub orientation: u8,
    /// `None` when the file has no capture date. The main process then uses the modification time of the file and
    /// marks the date as not known.
    pub capture_time: Option<CaptureTime>,
    pub gps: Option<Gps>,
    pub make: Option<String>,
    pub model: Option<String>,
    pub lens: Option<String>,
    /// Exposure time in seconds.
    pub exposure_time: Option<Ratio>,
    pub f_number: Option<Ratio>,
    /// Focal length in millimetres.
    pub focal_length: Option<Ratio>,
    pub iso: Option<u32>,
    pub embedded_preview: Option<Size>,
    /// The file has the structure of a RAW file. The name of the file has no effect.
    pub raw: bool,
    /// The sub-second part of the capture time in milliseconds, 0 to `MAX_SUBSEC_MS` (EXIF SubSecTimeOriginal).
    pub subsec_ms: Option<u16>,
    /// The burst identifier that the camera writes. The frames of one burst series have the same identifier. 1 to
    /// `MAX_ID` ASCII graphic bytes.
    pub burst_id: Option<String>,
    /// The number of the frame in its burst series, from 1.
    pub seq_no: Option<u32>,
    /// The camera tells that it took one picture and no series.
    pub single_shot: bool,
    /// The serial number of the camera body (EXIF BodySerialNumber). 1 to `MAX_ID` ASCII graphic bytes.
    pub body_serial: Option<String>,
    /// `Some` for a video. `None` for a photo.
    pub video: Option<Video>,
}

/// The values that only a video has (MED-031).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Video {
    /// The length in milliseconds, at most `MAX_DURATION_MS`.
    pub duration_ms: Option<u64>,
    /// The time of the file header in seconds since 1970-01-01, from `MIN_CAPTURE_TIME` to `MAX_CAPTURE_TIME`. By the
    /// standard it is UTC, but some cameras write their local time. `capture_time` is a time with a known clock.
    pub utc: Option<i64>,
    /// The four letters of the video format, for example `avc1`. 1 to `MAX_ID` ASCII graphic bytes.
    pub codec: Option<String>,
}

/// The video part of a motion photo (LIB-047).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Motion {
    /// The file has no motion mark.
    None,
    /// The video is the `len` bytes at `offset` of the file. The range is hostile: it can overlap the still image, and
    /// it does not prove that the bytes are a video. `still_us` is the time of the still image in the video.
    Part {
        offset: u64,
        len: u64,
        still_us: Option<u32>,
    },
    /// The file has the motion mark and no usable video. The text gives the reason, at most `MAX_ERR_TEXT` bytes.
    Damaged(String),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum AiResult {
    Embedding(Bounded<f32, MAX_EMBEDDING>),
    /// Boxes in the pixel coordinates of the input.
    Faces(Bounded<Rect, MAX_FACES>),
}

/// The payload of an `Ok` reply. Each request has one payload kind. No payload refers to an fd: output goes into
/// the `out` buffers of the request.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Payload {
    /// `Ping` and `LoadModel`.
    Empty,
    Hello(Hello),
    Probe(Box<ProbeInfo>),
    /// `Preview` and `EmbeddedPreview`: the image size and the used length of `out`.
    Jpeg {
        size: Size,
        len: u64,
    },
    /// `Thumb`: as `Jpeg`, and the perceptual hash of the thumbnail (LIB-015), a big-endian `u64`. The hash is a
    /// fixed value with no range.
    Thumb {
        size: Size,
        len: u64,
        phash: [u8; 8],
    },
    /// `Full` and `Tile`: the image size in `out`.
    Pixels(Size),
    /// `DecodeCached`: item i is the image size in the `out` of request item i.
    Batch(Bounded<Size, MAX_BATCH>),
    /// `OpenSession`: the full image size.
    Session(Size),
    Ai(AiResult),
    Motion(Motion),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ErrKind {
    Unsupported,
    /// The file is a HEIC photo, and the helper has no HEVC decoder (the feature `heic`).
    NoHeic,
    Corrupt,
    TooLarge,
    Sandbox,
    Internal,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HelperError {
    pub kind: ErrKind,
    pub text: String,
}

/// Helper to main process. `seq` repeats the `seq` of the request.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Reply {
    pub seq: u32,
    pub result: Result<Payload, HelperError>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameError {
    /// The frame is longer than `MAX_FRAME`.
    TooLarge,
    /// The bytes are not exactly one message.
    Malformed,
}

/// Encodes one message into a frame of at most `MAX_FRAME` bytes.
pub fn encode<T: Serialize>(msg: &T) -> Result<Vec<u8>, FrameError> {
    let mut buf = vec![0; MAX_FRAME];
    let len = match postcard::to_slice(msg, &mut buf) {
        Ok(used) => used.len(),
        Err(postcard::Error::SerializeBufferFull) => return Err(FrameError::TooLarge),
        Err(_) => return Err(FrameError::Malformed),
    };
    buf.truncate(len);
    Ok(buf)
}

/// Decodes one frame. Trailing bytes are an error.
pub fn decode<T: DeserializeOwned>(frame: &[u8]) -> Result<T, FrameError> {
    if frame.len() > MAX_FRAME {
        return Err(FrameError::TooLarge);
    }
    match postcard::take_from_bytes(frame) {
        Ok((msg, [])) => Ok(msg),
        _ => Err(FrameError::Malformed),
    }
}
