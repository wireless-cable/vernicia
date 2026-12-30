//! Checks a reply frame against its request and the limits. The main process treats each reply as hostile.

use crate::*;
use unicode_normalization::char::is_combining_mark;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Error {
    Frame(FrameError),
    /// The reply `seq` is not the request `seq`.
    Seq,
    /// `bufs` does not have one length for each output buffer of the request.
    BufCount,
    /// The payload kind does not belong to the request, or a probe has the wrong kind of file.
    WrongPayload,
    /// The helper answered `Hello` with an error.
    HelloRefused,
    Proto,
    Role,
    MissingLayer(Layer),
    /// The Landlock ABI of `Hello` is below `MIN_LANDLOCK_ABI`.
    LandlockAbi(u8),
    /// The helper has this count of threads, and the main process asked for another one.
    Threads(u8),
    /// A width or a height is 0, or the area is more than `MAX_PIXELS`.
    Dims,
    /// The output buffer length is not width x height x bytes per pixel.
    BufferSize,
    /// The used JPEG length is 0 or more than the output buffer length.
    JpegLen,
    /// An image is larger than the requested edge, or larger than the reduction for the requested `cover` gives.
    Edge,
    /// A string is longer than its cap.
    Text,
    /// A string has a control character or an invisible formatting character.
    TextChar,
    /// The capture time or its UTC offset is out of range.
    CaptureTime,
    /// The length of a video is above `MAX_DURATION_MS`.
    Duration,
    /// An exposure time, f-number or focal length is out of its range.
    Ratio,
    Iso,
    /// The sub-second part of the capture time is above `MAX_SUBSEC_MS`.
    SubSec,
    /// A burst identifier or a body serial number fails `id_ok`.
    Id,
    /// The sequence number is 0.
    SeqNo,
    Gps,
    Orientation,
    /// The batch reply does not have one item for each request item.
    BatchLen,
    Embedding,
    FaceBox,
    /// The byte range or the still time of a video part is outside its limits, or the range is not inside the file.
    Motion,
    /// The tile does not have the size of the requested rectangle.
    TileSize,
}

/// A reply that passed `check_reply`: a checked payload, or the error that the helper reported.
#[derive(Debug)]
pub struct Checked(Result<Payload, HelperError>);

impl Checked {
    pub fn result(&self) -> Result<&Payload, &HelperError> {
        self.0.as_ref()
    }
    pub fn into_result(self) -> Result<Payload, HelperError> {
        self.0
    }
}

/// The only entry point of the main process for a reply frame. `role` is the role that the main process gave
/// the helper. `bufs` holds the sealed length of each output buffer of `req`, in the order of `Op::out_slots`.
pub fn check_reply(
    req: &Request,
    frame: &[u8],
    role: Role,
    bufs: &[SealedLen],
) -> Result<Checked, Error> {
    ensure(bufs.len() == req.op.out_slots().len(), Error::BufCount)?;
    let reply: Reply = decode(frame).map_err(Error::Frame)?;
    ensure(reply.seq == req.seq, Error::Seq)?;
    match &reply.result {
        Err(_) if req.op == Op::Hello => return Err(Error::HelloRefused),
        Err(e) => text(&e.text, MAX_ERR_TEXT)?,
        Ok(p) => payload(&req.op, p, role, bufs)?,
    }
    Ok(Checked(reply.result))
}

fn payload(op: &Op, payload: &Payload, role: Role, bufs: &[SealedLen]) -> Result<(), Error> {
    let buf = |i: usize| bufs[i].get();
    match (op, payload) {
        (Op::Ping | Op::LoadModel { .. }, Payload::Empty) => Ok(()),
        (Op::Hello, Payload::Hello(h)) => {
            ensure(h.proto == PROTO_VERSION, Error::Proto)?;
            ensure(h.role == role, Error::Role)?;
            if let Some(&l) = REQUIRED_LAYERS.iter().find(|l| !h.layers.contains(l)) {
                return Err(Error::MissingLayer(l));
            }
            ensure(
                landlock_abi_ok(h.landlock_abi),
                Error::LandlockAbi(h.landlock_abi),
            )
        }
        (Op::Probe { .. }, Payload::Probe(p)) => {
            dims(p.size)?;
            p.embedded_preview.map_or(Ok(()), dims)?;
            ensure((1..=8).contains(&p.orientation), Error::Orientation)?;
            ensure(p.capture_time.is_none_or(capture_ok), Error::CaptureTime)?;
            let ratios = [
                (p.exposure_time, EXPOSURE_RANGE),
                (p.f_number, F_NUMBER_RANGE),
                (p.focal_length, FOCAL_LENGTH_RANGE),
            ];
            let ratio_ok = ratios
                .iter()
                .all(|(r, range)| r.is_none_or(|r| r.within(*range)));
            ensure(ratio_ok, Error::Ratio)?;
            ensure(p.iso.is_none_or(|i| ISO_RANGE.contains(&i)), Error::Iso)?;
            ensure(p.gps.is_none_or(gps_ok), Error::Gps)?;
            ensure(p.subsec_ms.is_none_or(subsec_ok), Error::SubSec)?;
            ensure(p.seq_no.is_none_or(seq_ok), Error::SeqNo)?;
            ensure(
                [&p.burst_id, &p.body_serial]
                    .into_iter()
                    .flatten()
                    .all(|s| id_ok(s)),
                Error::Id,
            )?;
            if let Some(v) = &p.video {
                ensure(v.duration_ms.is_none_or(duration_ok), Error::Duration)?;
                ensure(v.utc.is_none_or(time_ok), Error::CaptureTime)?;
                ensure(v.codec.as_deref().is_none_or(id_ok), Error::Id)?;
                ensure(!p.raw, Error::WrongPayload)?;
            }
            [&p.make, &p.model, &p.lens]
                .into_iter()
                .flatten()
                .try_for_each(|s| text(s, MAX_NAME))
        }
        (Op::Thumb { edge, .. }, Payload::Thumb { size, len, .. })
        | (Op::Preview { edge, .. }, Payload::Jpeg { size, len }) => {
            jpeg(*size, *len, buf(0))?;
            within(*size, *edge)
        }
        (Op::EmbeddedPreview { .. }, Payload::Jpeg { size, len }) => jpeg(*size, *len, buf(0)),
        (Op::Full { format, .. }, Payload::Pixels(size)) => pixels(*size, *format, buf(0)),
        (Op::Tile { rect, format, .. }, Payload::Pixels(size)) => {
            ensure(
                *size
                    == Size {
                        width: rect.width,
                        height: rect.height,
                    },
                Error::TileSize,
            )?;
            pixels(*size, *format, buf(0))
        }
        (
            Op::DecodeCached {
                items,
                edge,
                cover,
                format,
            },
            Payload::Batch(sizes),
        ) => {
            ensure(items.len() == sizes.len(), Error::BatchLen)?;
            // The main process sizes each buffer before it knows the image size, for example `edge` x `edge`. The
            // image fills the start of its buffer.
            // The helper divides both sides by k, the short side of the cached image divided by `cover` (a `cover` of 0
            // counts as 1), and at least 1. With k = 1, the short side is below 2 x `cover`. With a larger k, it is
            // below `cover` + `cover` / k. Thus an image with a short side of 2 x `cover` is not a result of the helper.
            let short = u64::from((*cover).max(1)) * 2;
            sizes.iter().enumerate().try_for_each(|(i, s)| {
                within(*s, *edge)?;
                ensure(u64::from(s.width.min(s.height)) < short, Error::Edge)?;
                dims(*s)?;
                let len = u64::from(s.width) * u64::from(s.height) * format.bytes_per_pixel();
                ensure(len <= buf(i), Error::BufferSize)
            })
        }
        (Op::OpenSession { .. }, Payload::Session(size)) => dims(*size),
        (
            Op::Ai {
                task: AiTask::Embed { len },
                ..
            },
            Payload::Ai(AiResult::Embedding(v)),
        ) => {
            // `abs() <= MAX_EMBEDDING_ABS` is false for NaN and infinity.
            let ok = v.len() == usize::from(*len)
                && v.iter().all(|x| x.abs() <= MAX_EMBEDDING_ABS)
                && v.iter().map(|x| x * x).sum::<f32>() >= MIN_EMBEDDING_NORM_SQ;
            ensure(ok, Error::Embedding)
        }
        (
            Op::Ai {
                task: AiTask::Faces,
                input,
            },
            Payload::Ai(AiResult::Faces(boxes)),
        ) => {
            let inside = |r: &Rect| {
                r.width > 0
                    && r.height > 0
                    && u64::from(r.x) + u64::from(r.width) <= u64::from(input.size.width)
                    && u64::from(r.y) + u64::from(r.height) <= u64::from(input.size.height)
            };
            ensure(boxes.iter().all(inside), Error::FaceBox)
        }
        (Op::Motion { .. }, Payload::Motion(m)) => {
            ensure(role == Role::Image, Error::Role)?;
            match m {
                Motion::None => Ok(()),
                // `HelperProc::motion` compares the range with the size of the file.
                Motion::Part {
                    offset,
                    len,
                    still_us,
                } => {
                    let end = offset.checked_add(*len);
                    let ok = *offset > 0
                        && *len >= MIN_MOTION_LEN
                        && end.is_some_and(|e| i64::try_from(e).is_ok())
                        && still_us.is_none_or(|t| t <= MAX_STILL_US);
                    ensure(ok, Error::Motion)
                }
                Motion::Damaged(t) => text(t, MAX_ERR_TEXT),
            }
        }
        _ => Err(Error::WrongPayload),
    }
}

fn offset_ok(o: i16) -> bool {
    (MIN_UTC_OFFSET..=MAX_UTC_OFFSET).contains(&o)
}

fn time_ok(t: i64) -> bool {
    (MIN_CAPTURE_TIME..=MAX_CAPTURE_TIME).contains(&t)
}

fn capture_ok(t: CaptureTime) -> bool {
    time_ok(t.local) && t.offset.is_none_or(offset_ok)
}

fn duration_ok(ms: u64) -> bool {
    ms <= MAX_DURATION_MS
}

/// A range check on a NaN is false, so NaN fails here too.
fn gps_ok(g: Gps) -> bool {
    (-90.0..=90.0).contains(&g.lat) && (-180.0..=180.0).contains(&g.lon)
}

fn subsec_ok(ms: u16) -> bool {
    ms <= MAX_SUBSEC_MS
}

fn seq_ok(n: u32) -> bool {
    n >= 1
}

/// True for an identifier of a probe reply: 1 to `MAX_ID` bytes, each ASCII graphic. The helper and the reply check
/// use it.
pub fn id_ok(s: &str) -> bool {
    (1..=MAX_ID).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_graphic())
}

impl ProbeInfo {
    /// Drops each optional value that `check_reply` would reject, with the same checks, so that one bad tag does
    /// not lose the other values. A UTC offset out of range drops only the offset. A string longer than `MAX_NAME`
    /// is cut at a character boundary first. The size and the orientation stay: the helper makes them valid.
    pub fn sanitize(&mut self) {
        if let Some(t) = &mut self.capture_time {
            t.offset = t.offset.filter(|&o| offset_ok(o));
        }
        self.capture_time = self.capture_time.filter(|&t| capture_ok(t));
        self.exposure_time = self.exposure_time.filter(|r| r.within(EXPOSURE_RANGE));
        self.f_number = self.f_number.filter(|r| r.within(F_NUMBER_RANGE));
        self.focal_length = self.focal_length.filter(|r| r.within(FOCAL_LENGTH_RANGE));
        self.iso = self.iso.filter(|i| ISO_RANGE.contains(i));
        self.gps = self.gps.filter(|&g| gps_ok(g));
        self.subsec_ms = self.subsec_ms.filter(|&ms| subsec_ok(ms));
        self.seq_no = self.seq_no.filter(|&n| seq_ok(n));
        for s in [&mut self.burst_id, &mut self.body_serial] {
            *s = s.take().filter(|s| id_ok(s));
        }
        if let Some(v) = &mut self.video {
            v.duration_ms = v.duration_ms.filter(|&ms| duration_ok(ms));
            v.utc = v.utc.filter(|&t| time_ok(t));
            v.codec = v.codec.take().filter(|s| id_ok(s));
        }
        for s in [&mut self.make, &mut self.model, &mut self.lens] {
            *s = s.take().and_then(|mut s| {
                while s.len() > MAX_NAME {
                    s.pop();
                }
                text_ok(&s, MAX_NAME).then_some(s)
            });
        }
    }
}

fn ensure(ok: bool, err: Error) -> Result<(), Error> {
    if ok { Ok(()) } else { Err(err) }
}

/// Rejects, and does not clean, a string that the UI could show in a misleading form: each character of
/// `is_format_char`, characters that show as nothing or as a blank box, private use characters, and a run of more
/// than `MAX_COMBINING_RUN` combining marks.
fn text(s: &str, max: usize) -> Result<(), Error> {
    ensure(s.len() <= max, Error::Text)?;
    let mut run = 0;
    for c in s.chars() {
        ensure(!is_format_char(c) && !is_blank_char(c), Error::TextChar)?;
        run = if is_combining_mark(c) { run + 1 } else { 0 };
        ensure(run <= MAX_COMBINING_RUN, Error::TextChar)?;
    }
    Ok(())
}

/// True when `s` passes the string check of `check_reply` with the cap `max`. The helper uses it to drop a
/// metadata string that the check would reject.
pub fn text_ok(s: &str, max: usize) -> bool {
    text(s, max).is_ok()
}

/// Control characters (Cc), format characters (Cf), and line and paragraph separators (Zl, Zp): bidirectional
/// controls, zero-width characters and tag characters can hide or reorder the text that a label shows. The log
/// module of `vernicia-core` escapes this set.
pub fn is_format_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{ad}'
                | '\u{600}'..='\u{605}'
                | '\u{61c}'
                | '\u{6dd}'
                | '\u{70f}'
                | '\u{890}'..='\u{891}'
                | '\u{8e2}'
                | '\u{180e}'
                | '\u{200b}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{2064}'
                | '\u{2066}'..='\u{206f}'
                | '\u{feff}'
                | '\u{fff9}'..='\u{fffb}'
                | '\u{110bd}'
                | '\u{110cd}'
                | '\u{13430}'..='\u{1343f}'
                | '\u{1bca0}'..='\u{1bca3}'
                | '\u{1d173}'..='\u{1d17a}'
                | '\u{e0000}'..='\u{e007f}'
        )
}

/// Characters outside `is_format_char` that show as nothing or as a box: the combining grapheme joiner, the
/// Hangul fillers, the object replacement character, the variation selectors and the private use areas.
fn is_blank_char(c: char) -> bool {
    matches!(
        c,
        '\u{34f}'
            | '\u{115f}'
            | '\u{1160}'
            | '\u{180b}'..='\u{180d}'
            | '\u{180f}'
            | '\u{3164}'
            | '\u{e000}'..='\u{f8ff}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{ffa0}'
            | '\u{fffc}'
            | '\u{e0100}'..='\u{e01ef}'
            | '\u{f0000}'..='\u{10ffff}'
    )
}

fn dims(s: Size) -> Result<(), Error> {
    let area = u64::from(s.width) * u64::from(s.height);
    ensure(area > 0 && area <= MAX_PIXELS, Error::Dims)
}

fn within(s: Size, edge: u32) -> Result<(), Error> {
    ensure(s.width <= edge && s.height <= edge, Error::Edge)
}

fn pixels(s: Size, format: PixelFormat, buf: u64) -> Result<(), Error> {
    dims(s)?;
    // No overflow: the area is at most MAX_PIXELS, and a pixel has at most 8 bytes.
    let len = u64::from(s.width) * u64::from(s.height) * format.bytes_per_pixel();
    ensure(len == buf, Error::BufferSize)
}

fn jpeg(s: Size, len: u64, buf: u64) -> Result<(), Error> {
    dims(s)?;
    ensure(len > 0 && len <= buf.min(MAX_JPEG_BYTES), Error::JpegLen)
}
