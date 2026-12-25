//! The helper process (ARC-010). It takes the channel from stdin, applies the sandbox, sends `Hello`, and serves
//! requests until the channel closes or until `MAX_REQUESTS`.
//!
//! Only the image role decodes. The binaries of the other roles send no `Hello` and end.

use image::codecs::jpeg::JpegEncoder;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits};
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::ops::AddAssign;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::process::ExitCode;
use vernicia_decode::{meta, motion, phash};
use vernicia_platform::channel::{Channel, MAX_FDS};
use vernicia_platform::helper::MAX_REQUESTS;
use vernicia_platform::outbuf::OutMap;
use vernicia_platform::sandbox::{self, Applied, Policy, SandboxError};
use vernicia_proto::{
    Bounded, CaptureTime, ErrKind, FdSlot, Gps, Hello, HelperError, MAX_ERR_TEXT, MAX_PIXELS,
    Motion, Op, PROTO_VERSION, Payload, ProbeInfo, Ratio, Reply, Request, Role, Size, decode,
    encode, is_format_char, text_ok,
};

/// The maximum size in bytes of a decoded image. An RGBA16 image of 400 MP has 3.2 GB.
const MAX_DECODED_BYTES: u64 = 1600 << 20;
/// The `oom_score_adj` of the helper: the kernel kills a helper before the main process when memory runs out.
const OOM_SCORE_ADJ: &str = "500";
/// The JPEG quality of a thumbnail.
const JPEG_QUALITY: u8 = 85;
/// The EXIF reader sees only this many bytes of a file. A TIFF container is read to this length.
// ponytail: a TIFF whose EXIF IFD lies past 8 MiB gives no metadata. Upgrade: an own IFD walk with pread.
const MAX_EXIF_SCAN: u64 = 8 << 20;
/// The pre-IDAT scan of a PNG reads at most this many chunks, up to and including the first IDAT. A file with more
/// is `Corrupt`.
const MAX_PNG_CHUNKS: usize = 4096;
/// The allocation limit of a decoder: the byte cap and 64 MiB for the buffers of the decoder.
const MAX_ALLOC: u64 = MAX_DECODED_BYTES + (64 << 20);
/// The text of an `Err` reply whose own text fails the text check of `check_reply`.
const HIDDEN_ERR_TEXT: &str = "the error text has characters that the reply check refuses";
/// The formats of MED-001 that the image role decodes. HEIF, AVIF, RAW and video get `Unsupported`.
const FORMATS: [ImageFormat; 6] = [
    ImageFormat::Jpeg,
    ImageFormat::Png,
    ImageFormat::WebP,
    ImageFormat::Gif,
    ImageFormat::Tiff,
    ImageFormat::Bmp,
];

const POLICY: Policy = Policy {
    // A 400 MP image in RGBA8 is 1.6 GB. The decoder and the scaled copy need more.
    address_space: 4 << 30,
    // fds 0 to 3 and the fds of one request frame.
    open_files: 256,
    read_dirs: &[],
};

type HelperResult = Result<Payload, HelperError>;

fn main() -> ExitCode {
    if env!("CARGO_BIN_NAME") != "vernicia-helper" {
        eprintln!("{}: role not implemented", env!("CARGO_BIN_NAME"));
        return ExitCode::FAILURE;
    }
    let chan = match Channel::from_helper_fd() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("no channel on stdin: {e}");
            return ExitCode::FAILURE;
        }
    };
    let test = test_mode::TestMode::from_args();
    // Before the sandbox: the seccomp list does not allow `prctl`.
    if let Err(e) = vernicia_platform::helper::set_helper_name() {
        eprintln!("process name: {e}");
    }
    // Before the sandbox: Landlock stops the open. A process can raise its own value with no privilege.
    if let Err(e) = std::fs::write("/proc/self/oom_score_adj", OOM_SCORE_ADJ) {
        eprintln!("oom_score_adj: {e}");
    }
    let applied = if test.no_sandbox() {
        // A crash of a control helper must not write a core file.
        let _ = sandbox::not_dumpable();
        Ok(Applied {
            layers: vec![],
            landlock_abi: 0,
        })
    } else {
        sandbox::apply(&POLICY)
    };
    let (applied, complete) = match applied {
        Ok(a) => (a, true),
        Err(SandboxError::Layers { applied, failed }) => {
            eprintln!("sandbox layers failed: {failed:?}");
            (applied, false)
        }
        Err(e) => {
            eprintln!("sandbox refused: {e:?}");
            let none = Applied {
                layers: vec![],
                landlock_abi: 0,
            };
            (none, false)
        }
    };
    let hello = Hello {
        proto: if test.bad_hello() { 0 } else { PROTO_VERSION },
        role: Role::Image,
        layers: Bounded::new(applied.layers).expect("fewer layers than MAX_LAYERS"),
        landlock_abi: applied.landlock_abi,
    };
    if send(
        &chan,
        &Reply {
            seq: 0,
            result: Ok(Payload::Hello(hello)),
        },
    )
    .is_err()
    {
        return ExitCode::FAILURE;
    }
    test.after_hello(&chan);
    // Fail closed: the main process sends no work to a helper with a missing layer, and this helper takes none.
    if !complete {
        return ExitCode::FAILURE;
    }
    for _ in 0..MAX_REQUESTS {
        let Ok((frame, fds)) = chan.recv(MAX_FDS) else {
            return ExitCode::SUCCESS;
        };
        // A frame that is not a request is a protocol error of the main process. No reply can name its `seq`.
        let Ok(req) = decode::<Request>(&frame) else {
            eprintln!("malformed request frame");
            return ExitCode::FAILURE;
        };
        let result = match &req.op {
            Op::Ping if test.on_ping() => test.run(&fds),
            Op::Full { .. } if test.full().is_some() => Ok(Payload::Pixels(test.full().unwrap())),
            Op::Motion { .. } if let Some(r) = test.motion(&fds) => r,
            op => serve(op, fds),
        };
        if send(
            &chan,
            &Reply {
                seq: req.seq,
                result,
            },
        )
        .is_err()
        {
            return ExitCode::FAILURE;
        }
        if req.op == Op::Ping {
            test.after_reply(&chan);
        }
    }
    ExitCode::SUCCESS
}

fn send(chan: &Channel, reply: &Reply) -> Result<(), ()> {
    let frame = encode(reply).map_err(|e| eprintln!("reply encode: {e:?}"))?;
    chan.send(&frame, &[])
        .map_err(|e| eprintln!("reply send: {e:?}"))
}

/// The text passes the checks of `check_reply`: format characters become `?`, and the text is cut to
/// `MAX_ERR_TEXT` bytes. A text that still fails the check (for example a blank character from a file) becomes
/// `HIDDEN_ERR_TEXT`.
fn err(kind: ErrKind, text: impl Into<String>) -> HelperError {
    let mut text: String = text
        .into()
        .chars()
        .map(|c| if is_format_char(c) { '?' } else { c })
        .collect();
    while text.len() > MAX_ERR_TEXT {
        text.pop();
    }
    if !text_ok(&text, MAX_ERR_TEXT) {
        text = HIDDEN_ERR_TEXT.into();
    }
    HelperError { kind, text }
}

fn serve(op: &Op, fds: Vec<OwnedFd>) -> HelperResult {
    let mut fds: Vec<Option<OwnedFd>> = fds.into_iter().map(Some).collect();
    let mut take = |s: FdSlot| {
        fds.get_mut(usize::from(s.0))
            .and_then(Option::take)
            .ok_or_else(|| err(ErrKind::Internal, "no fd in the slot"))
    };
    match op {
        // `Hello` is the first frame of the helper. No request frame carries it.
        Op::Hello => Err(err(ErrKind::Unsupported, "Hello is not a request")),
        Op::Ping => Ok(Payload::Empty),
        Op::Thumb { file, edge, out } => {
            let (file, out) = (take(*file)?, take(*out)?);
            thumb(&File::from(file), *edge, out)
        }
        Op::Probe { file } => probe(&File::from(take(*file)?)),
        Op::DecodeCached {
            items,
            edge,
            cover,
            format,
        } => {
            let fds = items
                .iter()
                .map(|i| Ok((take(i.src)?, take(i.out)?)))
                .collect::<Result<Vec<_>, HelperError>>()?;
            decode_cached(fds, *edge, *cover, *format)
        }
        Op::Full { file, format, out } => {
            let (file, out) = (take(*file)?, take(*out)?);
            full(&File::from(file), *format, out)
        }
        Op::Motion { file } => motion_part(&File::from(take(*file)?)),
        _ => Err(err(ErrKind::Unsupported, "not implemented")),
    }
}

/// The video part of a motion photo. A damaged part is an `Ok` reply: an `Err` reply ends the helper. Its text passes
/// the checks of `check_reply`.
fn motion_part(file: &File) -> HelperResult {
    let found = match file.metadata() {
        Ok(m) => motion::motion(&mut PreadFile::new(file, u64::MAX), m.len()),
        Err(e) => motion::Motion::Damaged(format!("the file size cannot be read: {e}")),
    };
    Ok(Payload::Motion(match found {
        motion::Motion::None => Motion::None,
        motion::Motion::Part {
            offset,
            len,
            still_us,
        } => Motion::Part {
            offset,
            len,
            still_us,
        },
        motion::Motion::Damaged(text) => Motion::Damaged(err(ErrKind::Corrupt, text).text),
    }))
}

/// Reads a file with `pread` only, from its own position. The file offset belongs to the open file description,
/// which the main process shares: the helper never uses it or moves it.
///
/// The reader sees only the byte ranges `segs` (start, length) of the file, one after the other.
struct PreadFile<'a> {
    file: &'a File,
    pos: u64,
    segs: Vec<(u64, u64)>,
    /// The index of the segment of the last read, and the reader position where that segment starts. A read goes
    /// on from there: it does not walk the segments from the first.
    seg: usize,
    base: u64,
}

impl<'a> PreadFile<'a> {
    /// The first `end` bytes of the file.
    fn new(file: &'a File, end: u64) -> Self {
        Self::with_segs(file, vec![(0, end)])
    }

    fn with_segs(file: &'a File, segs: Vec<(u64, u64)>) -> Self {
        Self {
            file,
            pos: 0,
            segs,
            seg: 0,
            base: 0,
        }
    }

    /// A PNG without its iCCP chunks. png inflates an iCCP profile with no bound below the allocation limit, and
    /// vernicia does not use the profile yet. The chunks before the first IDAT are scanned: an iCCP after it has no
    /// effect. The file is `Corrupt` when its first chunk is not IHDR, when a chunk before IDAT is not valid (the end
    /// of the file, a length above 2^31 - 1, or a type that is not four ASCII letters), or when more than
    /// `MAX_PNG_CHUNKS` chunks come up to and including the first IDAT. Thus a hidden iCCP never makes an invalid file decode.
    fn png_without_iccp(file: &'a File) -> Result<Self, HelperError> {
        let (mut segs, mut start, mut at) = (Vec::new(), 0, 8u64);
        let mut h = [0u8; 8];
        for n in 0..MAX_PNG_CHUNKS {
            file.read_exact_at(&mut h, at)
                .map_err(|e| err(ErrKind::Corrupt, format!("PNG chunk at byte {at}: {e}")))?;
            let len = u32::from_be_bytes([h[0], h[1], h[2], h[3]]);
            let kind = &h[4..];
            if len > i32::MAX as u32
                || !kind.iter().all(u8::is_ascii_alphabetic)
                || (n == 0) != (kind == b"IHDR")
            {
                return Err(err(
                    ErrKind::Corrupt,
                    format!("PNG chunk {n} at byte {at} is not valid"),
                ));
            }
            if kind == b"IDAT" {
                segs.push((start, u64::MAX - start));
                return Ok(Self::with_segs(file, segs));
            }
            let next = at + 12 + u64::from(len);
            if kind == b"iCCP" {
                segs.push((start, at - start));
                start = next;
            }
            at = next;
        }
        Err(err(
            ErrKind::Corrupt,
            format!("more than {MAX_PNG_CHUNKS} PNG chunks up to and including the first IDAT"),
        ))
    }
}

impl Read for PreadFile<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos < self.base {
            (self.seg, self.base) = (0, 0);
        }
        while let Some(&(start, len)) = self.segs.get(self.seg) {
            if self.pos < self.base + len {
                let off = self.pos - self.base;
                let n = buf
                    .len()
                    .min(usize::try_from(len - off).unwrap_or(usize::MAX));
                let n = self.file.read_at(&mut buf[..n], start + off)?;
                self.pos += n as u64;
                return Ok(n);
            }
            self.base += len;
            self.seg += 1;
        }
        Ok(0)
    }
}

impl Seek for PreadFile<'_> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let pos = match to {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
            SeekFrom::End(d) => {
                let file_len = self.file.metadata()?.len();
                let len: u64 = self
                    .segs
                    .iter()
                    .map(|&(start, len)| len.min(file_len.saturating_sub(start)))
                    .sum();
                len.checked_add_signed(d)
            }
        };
        self.pos = pos.ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        Ok(self.pos)
    }
}

/// A reader for a format of `FORMATS`. An empty file is `Corrupt`. Each other format, a RAW file in a TIFF
/// container, and bytes of no known format are `Unsupported`.
fn image_reader(file: &File) -> Result<ImageReader<BufReader<PreadFile<'_>>>, HelperError> {
    let corrupt = |e: io::Error| err(ErrKind::Corrupt, e.to_string());
    if file.metadata().map_err(corrupt)?.len() == 0 {
        return Err(err(ErrKind::Corrupt, "empty file"));
    }
    let reader = ImageReader::new(BufReader::new(PreadFile::new(file, u64::MAX)))
        .with_guessed_format()
        .map_err(corrupt)?;
    let mut reader = match reader.format() {
        Some(ImageFormat::Tiff) if meta::is_tiff_raw(&mut PreadFile::new(file, u64::MAX)) => {
            return Err(err(ErrKind::Unsupported, "RAW is not supported"));
        }
        Some(ImageFormat::Png) => ImageReader::with_format(
            BufReader::new(PreadFile::png_without_iccp(file)?),
            ImageFormat::Png,
        ),
        Some(f) if FORMATS.contains(&f) => reader,
        Some(f) => return Err(err(ErrKind::Unsupported, format!("{f:?} is not supported"))),
        None => return Err(err(ErrKind::Unsupported, "unknown format")),
    };
    // The pixel and byte caps of `caps` stop a bomb before the decoder allocates the image. The allocation limit
    // bounds the other buffers of a decoder, for example a GIF frame larger than the screen. It is just above the
    // byte cap, because the TIFF decoder needs the image size from the same limit.
    let mut limits = Limits::no_limits();
    limits.max_alloc = Some(MAX_ALLOC);
    reader.limits(limits);
    Ok(reader)
}

/// An error of a decoder: `TooLarge` at the allocation limit, else `Corrupt`.
fn decode_err(e: image::ImageError) -> HelperError {
    let kind = match e {
        image::ImageError::Limits(_) => ErrKind::TooLarge,
        _ => ErrKind::Corrupt,
    };
    err(kind, e.to_string())
}

/// The allocation limit of a decoder for an image of `total` decoded bytes: twice these bytes and 64 MiB, at most
/// `MAX_ALLOC`. A buffer that the declared size does not need, for example a GIF frame larger than its screen, fails
/// before the allocation.
///
/// A TIFF gets more. Its decoder subtracts the bytes of the image from the limit, and refuses a strip that is larger
/// than the rest. One strip can hold the whole image, and the bytes of a CMYK image are 4/3 of `total`. The decoder
/// reads a strip in small parts, except a JPEG strip. `RLIMIT_AS` bounds the memory for that one.
fn alloc_limit(total: u64, tiff: bool) -> u64 {
    const EXTRA: u64 = 64 << 20;
    match tiff {
        true => total * 3 + EXTRA,
        false => (total * 2 + EXTRA).min(MAX_ALLOC),
    }
}

/// The decoder for `file` and its stored size, after the caps.
fn open_decoder(file: &File) -> Result<(impl ImageDecoder, Size), HelperError> {
    let reader = image_reader(file)?;
    let tiff = reader.format() == Some(ImageFormat::Tiff);
    let mut decoder = reader.into_decoder().map_err(decode_err)?;
    let size = caps(&mut decoder, tiff)?;
    Ok((decoder, size))
}

/// The pixel cap and the decoded byte cap. Then the decoder gets its `alloc_limit`. Returns the stored size.
fn caps(decoder: &mut impl ImageDecoder, tiff: bool) -> Result<Size, HelperError> {
    let (width, height) = decoder.dimensions();
    let area = u64::from(width) * u64::from(height);
    if area == 0 {
        return Err(err(ErrKind::Corrupt, "no pixels"));
    }
    if area > MAX_PIXELS {
        return Err(err(ErrKind::TooLarge, format!("{width} x {height} pixels")));
    }
    if decoder.total_bytes() > MAX_DECODED_BYTES {
        let n = decoder.total_bytes();
        return Err(err(ErrKind::TooLarge, format!("{n} decoded bytes")));
    }
    let mut limits = Limits::no_limits();
    limits.max_alloc = Some(alloc_limit(decoder.total_bytes(), tiff));
    decoder.set_limits(limits).map_err(decode_err)?;
    Ok(Size { width, height })
}

/// The EXIF block of the first `MAX_EXIF_SCAN` bytes of `file`.
fn exif_block(file: &File) -> Option<Vec<u8>> {
    meta::exif_block(&mut PreadFile::new(file, MAX_EXIF_SCAN), MAX_EXIF_SCAN)
}

/// The orientation of the image: a SHORT Orientation entry in IFD0. For a TIFF file, IFD0 is read at its real
/// offset, also after the first 8 MiB, and `block` is not called. For the other formats, the parser of `image`
/// reads IFD0 of the EXIF block that `block` gives. A missing or bad entry is no turn. This is the one source of the
/// orientation of `Thumb` and `Probe`. The orientation of a decoder is not used: the WebP decoder reads its EXIF
/// chunk with no memory limit.
fn orientation<B: AsRef<[u8]>>(file: &File, block: impl FnOnce() -> Option<B>) -> Orientation {
    match meta::tiff_orientation(&mut PreadFile::new(file, u64::MAX)) {
        Some(v) => u8::try_from(v).ok().and_then(Orientation::from_exif),
        None => block().and_then(|b| Orientation::from_exif_chunk(b.as_ref())),
    }
    .unwrap_or(Orientation::NoTransforms)
}

/// Decodes `file` (the first frame of an animation), scales it to fit in `edge` x `edge`, turns it upright by its
/// EXIF orientation, and writes it as JPEG into `out`. The reply has the perceptual hash of the upright thumbnail.
fn thumb(file: &File, edge: u32, out: OwnedFd) -> HelperResult {
    if edge == 0 {
        return Err(err(ErrKind::Unsupported, "edge 0"));
    }
    let (
        decoder,
        Size {
            width: w,
            height: h,
        },
    ) = open_decoder(file)?;
    let orientation = orientation(file, || exif_block(file));
    let img = DynamicImage::from_decoder(decoder).map_err(decode_err)?;
    let mut img = if w > edge || h > edge {
        img.thumbnail(edge, edge)
    } else {
        img
    };
    img.apply_orientation(orientation);
    let phash = phash::phash(&img).to_be_bytes();
    let rgb = img.into_rgb8();
    let mut map = OutMap::new(out.as_fd()).map_err(|e| err(ErrKind::Internal, e.to_string()))?;
    let cap = map.len();
    let mut w_out: &mut [u8] = &mut map;
    JpegEncoder::new_with_quality(&mut w_out, JPEG_QUALITY)
        .encode_image(&rgb)
        .map_err(|e| err(ErrKind::TooLarge, e.to_string()))?;
    w_out.flush().ok();
    let len = cap - w_out.len();
    Ok(Payload::Thumb {
        size: Size {
            width: rgb.width(),
            height: rgb.height(),
        },
        len: len as u64,
        phash,
    })
}

/// Decodes `file` (the first frame of an animation) at its full size for the viewer, turns it upright by its EXIF
/// orientation, and writes it as tightly packed RGBA8 into `out`. The main process sizes `out` from the probe. The
/// declared size of the decoder, turned upright, must fill `out` exactly, else the result is `TooLarge` before the
/// decoder allocates the image: `check_reply` needs the exact buffer length.
fn full(file: &File, format: vernicia_proto::PixelFormat, out: OwnedFd) -> HelperResult {
    if format != vernicia_proto::PixelFormat::Rgba8 {
        return Err(err(ErrKind::Unsupported, format!("{format:?} output")));
    }
    let (decoder, stored) = open_decoder(file)?;
    let orientation = orientation(file, || exif_block(file));
    let turned = matches!(
        orientation,
        Orientation::Rotate90
            | Orientation::Rotate270
            | Orientation::Rotate90FlipH
            | Orientation::Rotate270FlipH
    );
    let (width, height) = if turned {
        (stored.height, stored.width)
    } else {
        (stored.width, stored.height)
    };
    let mut map = OutMap::new(out.as_fd()).map_err(|e| err(ErrKind::Internal, e.to_string()))?;
    let need = u64::from(width) * u64::from(height) * 4;
    if need != map.len() as u64 {
        return Err(err(
            ErrKind::TooLarge,
            format!("{width} x {height} pixels, buffer {}", map.len()),
        ));
    }
    let mut img = DynamicImage::from_decoder(decoder).map_err(decode_err)?;
    img.apply_orientation(orientation);
    let rgba = img.into_rgba8();
    let px = rgba.as_raw();
    // The decoder can give another size than it declared.
    if px.len() != map.len() {
        return Err(err(
            ErrKind::Corrupt,
            format!("{} x {} decoded pixels", rgba.width(), rgba.height()),
        ));
    }
    map.copy_from_slice(px);
    Ok(Payload::Pixels(Size {
        width: rgba.width(),
        height: rgba.height(),
    }))
}

/// Decodes the JPEG of each item (a thumbnail from the cache) into its `out` as tightly packed RGBA8 at the start of
/// the buffer. The cache bytes are hostile (B1): the decoder reads JPEG only, with the allocation limit of the
/// `Thumb` path and a size limit of `edge` x `edge`. Thus a declared size above the edge fails before the decoder
/// allocates the image. A JPEG longer than `jpeg_buf_len(edge)` fails before the read. [`reduce`] makes the image
/// smaller for `cover`. The pixels go into the buffer only when they fit in it. One bad item fails the batch.
fn decode_cached(
    items: Vec<(OwnedFd, OwnedFd)>,
    edge: u32,
    cover: u32,
    format: vernicia_proto::PixelFormat,
) -> HelperResult {
    if format != vernicia_proto::PixelFormat::Rgba8 {
        return Err(err(ErrKind::Unsupported, format!("{format:?} output")));
    }
    let mut sizes = Vec::with_capacity(items.len());
    // A cached thumbnail is at most the output buffer of the `Thumb` request that made it.
    let max_len = vernicia_proto::jpeg_buf_len(edge);
    for (src, out) in items {
        let src = File::from(src);
        let len = src
            .metadata()
            .map_err(|e| err(ErrKind::Corrupt, e.to_string()))?
            .len();
        if len > max_len {
            return Err(err(
                ErrKind::TooLarge,
                format!("{len} JPEG bytes, at most {max_len}"),
            ));
        }
        let mut reader = ImageReader::with_format(
            BufReader::new(PreadFile::new(&src, max_len)),
            ImageFormat::Jpeg,
        );
        let mut limits = Limits::no_limits();
        limits.max_alloc = Some(MAX_ALLOC);
        limits.max_image_width = Some(edge);
        limits.max_image_height = Some(edge);
        reader.limits(limits);
        let mut decoder = reader.into_decoder().map_err(decode_err)?;
        let size = caps(&mut decoder, false)?;
        if size.width > edge || size.height > edge {
            return Err(err(
                ErrKind::TooLarge,
                format!("{} x {} pixels, edge {edge}", size.width, size.height),
            ));
        }
        let rgb = DynamicImage::from_decoder(decoder)
            .map_err(decode_err)?
            .into_rgb8();
        // The decoder can give another size than it declared.
        if (rgb.width(), rgb.height()) != (size.width, size.height) {
            return Err(err(
                ErrKind::Corrupt,
                format!("{} x {} decoded pixels", rgb.width(), rgb.height()),
            ));
        }
        let mut map =
            OutMap::new(out.as_fd()).map_err(|e| err(ErrKind::Internal, e.to_string()))?;
        let cover = cover.max(1);
        let k = (size.width / cover).min(size.height / cover).max(1);
        let size = Size {
            width: size.width / k,
            height: size.height / k,
        };
        let need = size.width as usize * size.height as usize * 4;
        if need > map.len() {
            return Err(err(
                ErrKind::TooLarge,
                format!("{need} pixel bytes, buffer {}", map.len()),
            ));
        }
        reduce(&rgb, k as usize, &mut map[..need]);
        sizes.push(size);
    }
    Ok(Payload::Batch(
        Bounded::new(sizes).expect("the request has at most MAX_BATCH items"),
    ))
}

/// Writes `rgb` as RGBA8 into `out`, `k` times smaller in width and height: each pixel is the mean of `k` x `k` pixels.
/// The last columns and rows that do not fill a pixel go. `out` has exactly the bytes of the smaller image.
fn reduce(rgb: &image::RgbImage, k: usize, out: &mut [u8]) {
    // The compiler makes fast code only for a factor that it knows.
    match k {
        1 => reduce_by::<u16>(rgb, 1, out),
        2 => reduce_by::<u16>(rgb, 2, out),
        3 => reduce_by::<u16>(rgb, 3, out),
        k => reduce_by::<u32>(rgb, k, out),
    }
}

/// The columns of `k` rows add up first, in a loop over plain bytes that the compiler makes with SIMD code.
/// `T` holds the sum of `k` bytes.
#[inline(always)]
fn reduce_by<T>(rgb: &image::RgbImage, k: usize, out: &mut [u8])
where
    T: Copy + From<u8> + Into<u32> + AddAssign,
{
    let row = rgb.width() as usize * 3;
    let mut tall = vec![T::from(0); row];
    let lines = out.chunks_exact_mut(row / 3 / k * 4);
    for (line, rows) in lines.zip(rgb.as_raw().chunks_exact(k * row)) {
        let (first, more) = rows.split_at(row);
        for (s, &c) in tall.iter_mut().zip(first) {
            *s = T::from(c);
        }
        for r in more.chunks_exact(row) {
            for (s, &c) in tall.iter_mut().zip(r) {
                *s += T::from(c);
            }
        }
        let cells = tall.chunks_exact(k * 3);
        for (px, cell) in line.as_chunks_mut::<4>().0.iter_mut().zip(cells) {
            let mut sum = [(k * k / 2) as u32; 3];
            for p in cell.as_chunks::<3>().0 {
                for (s, &c) in sum.iter_mut().zip(p) {
                    *s += c.into();
                }
            }
            let [r, g, b] = sum.map(|s| (s / (k * k) as u32) as u8);
            *px = [r, g, b, 255];
        }
    }
}

/// The stored pixel size from the image decoder, and the orientation and the EXIF metadata of MED-003 from the EXIF
/// block. A burst identifier comes from the MakerNote, or else from the Samsung trailer at the end of a JPEG. Only a
/// JPEG gets the trailer read: in another format, a forged identifier would cost only a few appended bytes.
/// `ProbeInfo::sanitize` drops each value that `check_reply` would reject, so that one bad tag does not lose the
/// rest. Probe reads only the headers: a file with a good header and damaged pixels gives a probe and no thumbnail.
fn probe(file: &File) -> HelperResult {
    let reader = image_reader(file)?;
    let jpeg = reader.format() == Some(ImageFormat::Jpeg);
    // The limit of the decoder has no effect: a probe decodes nothing.
    let size = caps(&mut reader.into_decoder().map_err(decode_err)?, false)?;
    let block = exif_block(file);
    // The same source as the thumbnail, so the two never disagree.
    let orientation = orientation(file, || block.as_deref());
    let m = block.map(meta::parse).unwrap_or_default();
    let ratio = |r: Option<meta::Ratio>| {
        r.map(|r| Ratio {
            num: r.num,
            den: r.den,
        })
    };
    let mut info = ProbeInfo {
        size,
        orientation: orientation.to_exif(),
        capture_time: m.capture.map(|c| CaptureTime {
            local: c.local,
            offset: c.offset,
        }),
        gps: m.gps.map(|(lat, lon)| Gps { lat, lon }),
        make: m.make,
        model: m.model,
        lens: m.lens,
        exposure_time: ratio(m.exposure_time),
        f_number: ratio(m.f_number),
        focal_length: ratio(m.focal_length),
        iso: m.iso,
        embedded_preview: None,
        subsec_ms: m.subsec_ms,
        burst_id: m.burst_id.or_else(|| {
            jpeg.then(|| meta::samsung_burst(&mut PreadFile::new(file, u64::MAX)))
                .flatten()
        }),
        seq_no: m.seq_no,
        body_serial: m.body_serial,
    };
    info.sanitize();
    Ok(Payload::Probe(Box::new(info)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The helper, the reply check and the import use one length bound for an identifier. A bound in one crate
    /// only would make the reply check refuse a value of the helper, or let the import keep a value that the
    /// reply check refuses.
    #[test]
    fn id_bounds_agree() {
        assert_eq!(meta::MAX_ID, vernicia_proto::MAX_ID);
        assert_eq!(meta::MAX_ID, vernicia_core::import::CAMERA_BURST_MAX);
    }

    /// The parser and the reply check use one limit for the still time and one for the length, and the two header scans one byte limit.
    #[test]
    fn motion_bounds_agree() {
        assert_eq!(motion::MAX_STILL_US, vernicia_proto::MAX_STILL_US);
        assert_eq!(motion::MIN_LEN, vernicia_proto::MIN_MOTION_LEN);
        assert_eq!(motion::MAX_SCAN, MAX_EXIF_SCAN);
    }

    /// The mean of each square, calculated pixel by pixel. A half rounds up.
    fn plain_mean(rgb: &image::RgbImage, k: usize) -> Vec<u8> {
        let (w, h, k2) = (rgb.width() as usize, rgb.height() as usize, (k * k) as u64);
        let mut out = Vec::new();
        for (y, x) in (0..h / k).flat_map(|y| (0..w / k).map(move |x| (y, x))) {
            for c in 0..3 {
                let mut sum = k2 / 2;
                for row in y * k..(y + 1) * k {
                    for col in x * k..(x + 1) * k {
                        sum += u64::from(rgb.as_raw()[(row * w + col) * 3 + c]);
                    }
                }
                out.push((sum / k2) as u8);
            }
            out.push(255);
        }
        out
    }

    /// The fast reduction gives the plain mean for each small size and factor, with no overflow for the largest image.
    #[test]
    fn the_reduction_is_the_mean_of_each_square() {
        let check = |rgb: &image::RgbImage, k: usize| {
            let (w, h) = (rgb.width() as usize, rgb.height() as usize);
            let mut out = vec![0; (w / k) * (h / k) * 4];
            reduce(rgb, k, &mut out);
            assert!(out == plain_mean(rgb, k), "{w} x {h}, factor {k}");
        };
        let mut seed = 1u32;
        let noise: Vec<u8> = std::iter::repeat_with(|| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 24) as u8
        })
        .take(48 * 48 * 3)
        .collect();
        for (w, h) in (1..=48u32).flat_map(|w| (1..=48u32).map(move |h| (w, h))) {
            let raw = noise[..(w * h * 3) as usize].to_vec();
            let rgb = image::RgbImage::from_raw(w, h, raw).unwrap();
            for k in 1..=w.min(h) as usize {
                check(&rgb, k);
            }
        }
        let white = image::RgbImage::from_pixel(512, 512, image::Rgb([255; 3]));
        for k in [1, 2, 3, 4, 512] {
            check(&white, k);
        }
    }

    /// The decoder of a TIFF subtracts the bytes of the image from its limit. The rest takes a strip with all the
    /// pixels: RGB at the pixel cap, and 4 CMYK bytes for 3 decoded bytes. Control: another format has the byte cap.
    #[test]
    fn the_limit_of_a_tiff_takes_one_strip() {
        for (total, image) in [
            (MAX_PIXELS * 3, MAX_PIXELS * 3),
            (MAX_PIXELS * 3, MAX_PIXELS * 4),
        ] {
            assert!(alloc_limit(total, true) - image >= image);
            assert_eq!(alloc_limit(total, false), MAX_ALLOC);
        }
        assert_eq!(alloc_limit(100, false), 200 + (64 << 20));
    }

    /// A blank character passes the format character map but fails `text_ok`: the text becomes the fixed text.
    /// Control: plain text and a format character keep their text.
    #[test]
    fn err_text_passes_the_reply_check() {
        assert_eq!(
            err(ErrKind::Corrupt, "bad \u{fe00} mark").text,
            HIDDEN_ERR_TEXT
        );
        assert_eq!(err(ErrKind::Corrupt, "bad\u{202e}").text, "bad?");
        assert_eq!(err(ErrKind::Corrupt, "plain").text, "plain");
        assert!(text_ok(HIDDEN_ERR_TEXT, MAX_ERR_TEXT));
    }

    /// A reader over 50,000 segments of one byte reads each second byte of the file, fast, and a seek back reads the
    /// same bytes again. Control: the code before this change walked the segments from the first on each read and
    /// took seconds.
    #[test]
    fn pread_file_keeps_its_segment() {
        let fx = vernicia_testkit::fixtures::Fixtures::new().unwrap();
        let bytes: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        let f = File::open(fx.write("segs", &bytes).unwrap()).unwrap();
        let mut r = PreadFile::with_segs(&f, (0..50_000).map(|i| (2 * i, 1)).collect());
        let start = std::time::Instant::now();
        let mut got = Vec::new();
        r.read_to_end(&mut got).unwrap();
        let took = start.elapsed();
        assert!(took < std::time::Duration::from_secs(1), "{took:?}");
        assert_eq!(got, bytes.iter().step_by(2).copied().collect::<Vec<_>>());
        r.seek(SeekFrom::Start(10)).unwrap();
        let mut b = [0; 3];
        r.read_exact(&mut b).unwrap();
        assert_eq!(b, [20, 22, 24]);
    }
}

/// Test behaviour for IT-ARC-010 and IT-ARC-011. It exists only with the feature `it`. A release build ignores
/// its arguments.
#[cfg(feature = "it")]
mod test_mode {
    use super::*;

    /// `--it-no-sandbox`: no layer applies (the control of each sandbox test). `--it-ping <action>`: a `Ping`
    /// request runs the action. The other requests work as normal. `--it-hello <extra>`: a `Hello` with a wrong
    /// protocol version, then the extra frame of `extra`. `--it-full <w>x<h>`: each `Full` request gets the reply
    /// `Pixels` with this size and no decode, as a compromised helper can send. `--it-motion <reply>`: a `Motion`
    /// request for a file that starts or ends with `!` gets the hostile reply of `motion`. A JPEG can end with it.
    pub struct TestMode {
        no_sandbox: bool,
        action: Option<String>,
        hello: Option<String>,
        full: Option<Size>,
        motion: Option<String>,
    }

    #[expect(unsafe_code)]
    unsafe extern "C" {
        /// `raise` of libc. It sends the signal with `tgkill`, as `abort` does.
        safe fn raise(signal: i32) -> i32;
    }

    /// Writes newlines to stderr until the kill, and ignores write errors.
    fn spin() -> ! {
        loop {
            let _ = std::io::stderr().write_all(&[b'\n'; 65536]);
        }
    }

    /// After `inflight`, an extra frame that carries the stderr fd. After `inflight:nofd`, the same frame with no fd.
    fn extra(chan: &Channel, what: &str) {
        let stderr = std::io::stderr();
        let fds = match what {
            "inflight" => vec![stderr.as_fd()],
            "inflight:nofd" => vec![],
            _ => return,
        };
        let _ = chan.send(b"extra", &fds);
    }

    impl TestMode {
        pub fn from_args() -> Self {
            let args: Vec<String> = std::env::args().skip(1).collect();
            let value = |name: &str| {
                args.iter()
                    .position(|a| a == name)
                    .and_then(|i| args.get(i + 1).cloned())
            };
            Self {
                no_sandbox: args.iter().any(|a| a == "--it-no-sandbox"),
                action: value("--it-ping"),
                hello: value("--it-hello"),
                full: value("--it-full").and_then(|v| {
                    let (w, h) = v.split_once('x')?;
                    Some(Size {
                        width: w.parse().ok()?,
                        height: h.parse().ok()?,
                    })
                }),
                motion: value("--it-motion"),
            }
        }

        pub fn full(&self) -> Option<Size> {
            self.full
        }

        /// `abort`, `hang`, `err` (an `Err` reply), `internal` and `sandbox` (the same of that kind),
        /// `kind` (the payload of `Ping`), `none`, `text:<n>` (a damaged part with a text of n bytes), `escape` (a text
        /// with a control character), or the numbers `<offset>:<len>[:<still_us>]` of a part.
        pub fn motion(&self, fds: &[OwnedFd]) -> Option<HelperResult> {
            let action = self.motion.as_deref()?;
            let file = File::from(fds.first()?.try_clone().ok()?);
            let last = file.metadata().ok()?.len().checked_sub(1)?;
            let mut b = [0];
            let marked = [0, last]
                .iter()
                .any(|&at| file.read_exact_at(&mut b, at).is_ok() && b == *b"!");
            if !marked {
                return None;
            }
            let m = match action.split_once(':').unwrap_or((action, "")) {
                ("abort", _) => std::process::abort(),
                // The line tells the test that the helper has the request.
                ("hang", _) => {
                    let _ = std::io::stderr().write_all(b"hang\n");
                    loop {
                        std::thread::sleep(std::time::Duration::from_secs(3600));
                    }
                }
                ("err", _) => return Some(Err(err(ErrKind::Corrupt, "err"))),
                ("internal", _) => return Some(Err(err(ErrKind::Internal, "err"))),
                ("sandbox", _) => return Some(Err(err(ErrKind::Sandbox, "err"))),
                ("kind", _) => return Some(Ok(Payload::Empty)),
                ("none", _) => Motion::None,
                ("text", n) => Motion::Damaged("a".repeat(n.parse().unwrap())),
                ("escape", _) => Motion::Damaged("a\x1b[2J".into()),
                (offset, rest) => {
                    let (len, still) = rest.split_once(':').unwrap_or((rest, ""));
                    Motion::Part {
                        offset: offset.parse().unwrap(),
                        len: len.parse().unwrap(),
                        still_us: still.parse().ok(),
                    }
                }
            };
            Some(Ok(Payload::Motion(m)))
        }

        pub fn bad_hello(&self) -> bool {
            self.hello.is_some()
        }

        pub fn after_hello(&self, chan: &Channel) {
            extra(chan, self.hello.as_deref().unwrap_or_default());
        }

        pub fn after_reply(&self, chan: &Channel) {
            let action = self.action.as_deref().unwrap_or_default();
            match action {
                "okflood" => spin(),
                // The reader kills the helper after the flood of `run`. Without a pidfd, the deadline stops it.
                "errflood" => loop {
                    std::thread::sleep(std::time::Duration::from_secs(3600));
                },
                _ => {}
            }
            extra(chan, action);
        }

        pub fn no_sandbox(&self) -> bool {
            self.no_sandbox
        }

        pub fn on_ping(&self) -> bool {
            self.action.is_some()
        }

        /// `connect:<port>` to 127.0.0.1, `write:<path>` (open and write a file), `write-fd` (write into the first
        /// fd of the request), `log` (stderr lines), `hang`, `busy`, `abort` or `raise:<signal>` to itself. The
        /// reply is `Ok` when the try succeeded.
        /// `inflight` and `inflight:nofd` reply `Err`, and `after_reply` sends the extra frame. `flood` writes
        /// 5000 lines of 2000 bytes to stderr and replies `Err`. `spin` writes newlines to stderr until the kill.
        /// `okflood` replies `Ok`, then writes newlines as `spin`. `errflood` writes newlines until a write fails,
        /// that is until the reader spent the budget and closed the pipe, then replies `Err` and blocks. A flood
        /// after an `Err` reply would race with the stop that follows the reply. These actions ignore write errors,
        /// as a hostile helper that ignores EPIPE.
        pub fn run(&self, fds: &[OwnedFd]) -> HelperResult {
            let action = self.action.as_deref().unwrap_or_default();
            let fail = |e: std::io::Error| err(ErrKind::Sandbox, e.to_string());
            match action.split_once(':').unwrap_or((action, "")) {
                ("connect", port) => std::net::TcpStream::connect(format!("127.0.0.1:{port}"))
                    .map(drop)
                    .map_err(fail)?,
                ("write", path) => std::fs::write(path, b"x").map_err(fail)?,
                ("write-fd", _) => {
                    let fd = fds.first().ok_or_else(|| err(ErrKind::Internal, "no fd"))?;
                    File::from(fd.try_clone().map_err(fail)?)
                        .write_all(b"x")
                        .map_err(fail)?
                }
                ("log", _) => {
                    eprintln!("{}", "a".repeat(100_000));
                    eprintln!("hello: protocol 1, forged");
                    for i in 0..300 {
                        eprintln!("line {i} \x1b[2J\u{202e}");
                    }
                }
                ("flood", _) => {
                    let mut line = vec![b'A'; 2000];
                    line.push(b'\n');
                    for _ in 0..5000 {
                        let _ = std::io::stderr().write_all(&line);
                    }
                    return Err(err(ErrKind::Internal, "flood"));
                }
                ("spin", _) => spin(),
                ("okflood", _) => {}
                ("errflood", _) => {
                    while std::io::stderr().write_all(&[b'\n'; 65536]).is_ok() {}
                    return Err(err(ErrKind::Internal, "errflood"));
                }
                // The line tells the test that the helper has the request.
                ("hang", _) => {
                    let _ = std::io::stderr().write_all(b"hang\n");
                    loop {
                        std::thread::sleep(std::time::Duration::from_secs(3600));
                    }
                }
                // As `hang`, but it uses the CPU.
                ("busy", _) => {
                    let _ = std::io::stderr().write_all(b"hang\n");
                    loop {
                        std::hint::spin_loop();
                    }
                }
                ("abort", _) => std::process::abort(),
                ("raise", n) => drop(raise(n.parse().unwrap())),
                ("inflight", _) => return Err(err(ErrKind::Internal, "inflight")),
                _ => return Err(err(ErrKind::Unsupported, "unknown test action")),
            }
            Ok(Payload::Empty)
        }
    }
}

#[cfg(not(feature = "it"))]
mod test_mode {
    use super::*;

    pub struct TestMode;

    impl TestMode {
        pub fn from_args() -> Self {
            Self
        }
        pub fn no_sandbox(&self) -> bool {
            false
        }
        pub fn on_ping(&self) -> bool {
            false
        }
        pub fn bad_hello(&self) -> bool {
            false
        }
        pub fn full(&self) -> Option<Size> {
            None
        }
        pub fn motion(&self, _: &[OwnedFd]) -> Option<HelperResult> {
            None
        }
        pub fn after_hello(&self, _: &Channel) {}
        pub fn after_reply(&self, _: &Channel) {}
        pub fn run(&self, _: &[OwnedFd]) -> HelperResult {
            unreachable!("no test mode in this build")
        }
    }
}
