use vernicia_proto::*;

const SEQ: u32 = 7;
const S10: Size = Size {
    width: 10,
    height: 10,
};
const RGBA_IN: Pixels = Pixels {
    data: FdSlot(0),
    size: S10,
    format: PixelFormat::Rgba8,
};

fn req(op: Op) -> Request {
    Request { seq: SEQ, op }
}

fn ok(p: Payload) -> Reply {
    Reply {
        seq: SEQ,
        result: Ok(p),
    }
}

fn err(text: &str) -> Reply {
    Reply {
        seq: SEQ,
        result: Err(HelperError {
            kind: ErrKind::Corrupt,
            text: text.into(),
        }),
    }
}

fn sealed(bufs: &[u64]) -> Vec<SealedLen> {
    bufs.iter()
        .map(|&b| SealedLen::after_seal_check(b))
        .collect()
}

fn check_as(op: Op, reply: &Reply, role: Role, bufs: &[u64]) -> Result<(), Error> {
    check_reply(&req(op), &encode(reply).unwrap(), role, &sealed(bufs)).map(|_| ())
}

fn check(op: Op, reply: &Reply, bufs: &[u64]) -> Result<(), Error> {
    check_as(op, reply, Role::Image, bufs)
}

fn hello(layers: &[Layer]) -> Reply {
    ok(Payload::Hello(Hello {
        proto: PROTO_VERSION,
        role: Role::Image,
        layers: Bounded::new(layers.to_vec()).unwrap(),
        landlock_abi: 6,
        threads: 1,
    }))
}

fn probe() -> ProbeInfo {
    ProbeInfo {
        size: Size {
            width: 6000,
            height: 4000,
        },
        orientation: 1,
        capture_time: Some(CaptureTime {
            local: 1_700_000_000,
            offset: Some(480),
        }),
        gps: Some(Gps {
            lat: 25.03,
            lon: 121.56,
        }),
        make: Some("samsung".into()),
        model: Some("SM-S918B".into()),
        lens: None,
        exposure_time: Some(Ratio { num: 1, den: 120 }),
        f_number: Some(Ratio { num: 17, den: 10 }),
        focal_length: Some(Ratio { num: 63, den: 10 }),
        iso: Some(50),
        embedded_preview: Some(Size {
            width: 1920,
            height: 1080,
        }),
        raw: false,
        subsec_ms: Some(123),
        burst_id: Some("4F2A1C3E-0B7D-4E21-9A35-6C8D2F1E0A47".into()),
        seq_no: Some(1),
        single_shot: false,
        body_serial: Some("R5CW1234567".into()),
        video: Some(Video {
            duration_ms: Some(MAX_DURATION_MS),
            utc: Some(1_700_000_000),
            codec: Some("hvc1".into()),
        }),
    }
}

fn probe_reply(f: impl FnOnce(&mut ProbeInfo)) -> Reply {
    let mut p = probe();
    f(&mut p);
    ok(Payload::Probe(Box::new(p)))
}

fn cached(n: u8) -> Bounded<CachedItem, MAX_BATCH> {
    Bounded::new(
        (0..n)
            .map(|i| CachedItem {
                src: FdSlot(2 * i),
                out: FdSlot(2 * i + 1),
            })
            .collect(),
    )
    .unwrap()
}

fn batch(sizes: &[Size]) -> Reply {
    ok(Payload::Batch(Bounded::new(sizes.to_vec()).unwrap()))
}

fn emb(v: Vec<f32>) -> Reply {
    ok(Payload::Ai(AiResult::Embedding(Bounded::new(v).unwrap())))
}

const fn embed(len: u16) -> Op {
    Op::Ai {
        task: AiTask::Embed { len },
        input: RGBA_IN,
    }
}

/// Each op, with a valid reply and the output buffer lengths.
fn cases() -> Vec<(Op, Reply, Vec<u64>)> {
    let f = FdSlot(0);
    let out = FdSlot(1);
    let jpeg = ok(Payload::Jpeg {
        size: Size {
            width: 256,
            height: 170,
        },
        len: 5000,
    });
    let thumb = ok(Payload::Thumb {
        size: Size {
            width: 256,
            height: 170,
        },
        len: 5000,
        phash: [0xa5; 8],
    });
    let rgba = PixelFormat::Rgba8;
    vec![
        (Op::Hello, hello(&REQUIRED_LAYERS), vec![]),
        (Op::Ping, ok(Payload::Empty), vec![]),
        (
            Op::Probe { file: f },
            ok(Payload::Probe(Box::new(probe()))),
            vec![],
        ),
        (
            Op::Thumb {
                file: f,
                edge: 256,
                out,
            },
            thumb,
            vec![jpeg_buf_len(256)],
        ),
        (
            Op::Preview {
                file: f,
                edge: 2048,
                out,
            },
            jpeg.clone(),
            vec![jpeg_buf_len(2048)],
        ),
        (
            Op::DecodeCached {
                items: cached(2),
                edge: 256,
                cover: 8,
                format: rgba,
            },
            batch(&[S10, S10]),
            vec![400, 400],
        ),
        (
            Op::Full {
                file: f,
                format: rgba,
                preview: false,
                out,
            },
            ok(Payload::Pixels(S10)),
            vec![400],
        ),
        (
            Op::OpenSession {
                file: f,
                session: 3,
            },
            ok(Payload::Session(Size {
                width: 8000,
                height: 6000,
            })),
            vec![],
        ),
        (
            Op::Tile {
                session: 3,
                rect: Rect {
                    x: 0,
                    y: 0,
                    width: 10,
                    height: 10,
                },
                format: rgba,
                out,
            },
            ok(Payload::Pixels(S10)),
            vec![400],
        ),
        (
            Op::EmbeddedPreview { file: f, out },
            jpeg,
            vec![MAX_JPEG_BYTES],
        ),
        (embed(512), emb(vec![0.5; 512]), vec![]),
        (
            Op::Ai {
                task: AiTask::Faces,
                input: RGBA_IN,
            },
            ok(Payload::Ai(AiResult::Faces(
                Bounded::new(vec![Rect {
                    x: 1,
                    y: 2,
                    width: 3,
                    height: 4,
                }])
                .unwrap(),
            ))),
            vec![],
        ),
        (Op::LoadModel { file: f }, ok(Payload::Empty), vec![]),
        (
            Op::Motion { file: f },
            ok(Payload::Motion(Motion::Part {
                offset: 4_000_000,
                len: 2_000_000,
                still_us: Some(1_500_000),
            })),
            vec![],
        ),
    ]
}

// Framing

/// The limits of a video part. The check does not know the size of the file.
#[test]
fn ut_motion_reply() {
    let check = |m: Motion| check(Op::Motion { file: FdSlot(0) }, &ok(Payload::Motion(m)), &[]);
    let part = |offset, len, still_us| {
        check(Motion::Part {
            offset,
            len,
            still_us,
        })
    };
    const MAX: u64 = i64::MAX as u64;
    // Each bound, and the value past it.
    assert_eq!(check(Motion::None), Ok(()));
    assert_eq!(part(1, 16, None), Ok(()));
    assert_eq!(part(0, 16, None), Err(Error::Motion));
    assert_eq!(part(1, 15, None), Err(Error::Motion));
    assert_eq!(part(1, 0, None), Err(Error::Motion));
    assert_eq!(part(MAX - 16, 16, None), Ok(()));
    assert_eq!(part(MAX - 15, 16, None), Err(Error::Motion));
    assert_eq!(part(1, MAX - 1, None), Ok(()));
    assert_eq!(part(1, MAX, None), Err(Error::Motion));
    assert_eq!(part(u64::MAX, 16, None), Err(Error::Motion));
    assert_eq!(part(u64::MAX - 15, 16, None), Err(Error::Motion));
    assert_eq!(part(16, u64::MAX, None), Err(Error::Motion));
    assert_eq!(part(1, 16, Some(0)), Ok(()));
    assert_eq!(part(1, 16, Some(MAX_STILL_US)), Ok(()));
    assert_eq!(part(1, 16, Some(MAX_STILL_US + 1)), Err(Error::Motion));
    assert_eq!(part(1, 16, Some(u32::MAX)), Err(Error::Motion));
    let text = |t: &str| check(Motion::Damaged(t.into()));
    assert_eq!(text(&"a".repeat(MAX_ERR_TEXT)), Ok(()));
    assert_eq!(text(&"a".repeat(MAX_ERR_TEXT + 1)), Err(Error::Text));
    assert_eq!(text("a\u{1b}[2J"), Err(Error::TextChar));
    assert_eq!(text("a\u{202e}b"), Err(Error::TextChar));
}

/// Only the image role can answer `Motion`.
#[test]
fn ut_motion_role() {
    let check = |role| {
        let reply = ok(Payload::Motion(Motion::None));
        check_as(Op::Motion { file: FdSlot(0) }, &reply, role, &[])
    };
    assert_eq!(check(Role::Image), Ok(()));
    for role in [Role::Video, Role::Ai] {
        assert_eq!(check(role), Err(Error::Role), "{role:?}");
    }
}

#[test]
fn ut_round_trip_requests() {
    for (op, _, _) in cases() {
        let r = req(op);
        assert_eq!(decode::<Request>(&encode(&r).unwrap()), Ok(r));
    }
}

#[test]
fn ut_round_trip_replies() {
    let mut replies: Vec<Reply> = cases().into_iter().map(|(_, r, _)| r).collect();
    replies.push(err("bad marker"));
    for reply in replies {
        assert_eq!(decode::<Reply>(&encode(&reply).unwrap()), Ok(reply));
    }
}

#[test]
fn ut_frame_over_cap() {
    let big = err(&"x".repeat(MAX_FRAME));
    assert_eq!(encode(&big), Err(FrameError::TooLarge));
    let frame = postcard::to_allocvec(&big).unwrap();
    assert!(frame.len() > MAX_FRAME);
    assert_eq!(decode::<Reply>(&frame), Err(FrameError::TooLarge));
    assert_eq!(
        check_reply(&req(Op::Ping), &frame, Role::Image, &[]).unwrap_err(),
        Error::Frame(FrameError::TooLarge)
    );
    // Control: seq, Err tag, kind and a 3-byte length are 6 bytes, so this frame is exactly MAX_FRAME bytes.
    let fits = err(&"x".repeat(MAX_FRAME - 6));
    let frame = encode(&fits).unwrap();
    assert_eq!(frame.len(), MAX_FRAME);
    assert_eq!(decode::<Reply>(&frame), Ok(fits));
}

#[test]
fn ut_truncated_frame() {
    for (op, reply, bufs) in cases() {
        let frame = encode(&req(op.clone())).unwrap();
        for len in 0..frame.len() {
            assert!(
                decode::<Request>(&frame[..len]).is_err(),
                "{op:?} cut at {len}"
            );
        }
        let frame = encode(&reply).unwrap();
        for len in 0..frame.len() {
            let r = check_reply(&req(op.clone()), &frame[..len], Role::Image, &sealed(&bufs));
            assert!(r.is_err(), "reply to {op:?} cut at {len}");
        }
    }
}

#[test]
fn ut_trailing_bytes() {
    let mut frame = encode(&req(Op::Ping)).unwrap();
    frame.push(0);
    assert_eq!(decode::<Request>(&frame), Err(FrameError::Malformed));
}

#[test]
fn ut_sequence_cap() {
    // seq 0, variant 5 (DecodeCached), the item count, two bytes for each item, edge 16, cover 8, format 0.
    let frame = |n: usize| [vec![0, 5, n as u8], vec![0; 2 * n], vec![16, 8, 0]].concat();
    assert!(decode::<Request>(&frame(MAX_BATCH)).is_ok());
    assert_eq!(
        decode::<Request>(&frame(MAX_BATCH + 1)),
        Err(FrameError::Malformed)
    );
    // A count of u32::MAX with no items behind it.
    assert_eq!(
        decode::<Request>(&[0, 5, 0xff, 0xff, 0xff, 0xff, 0x0f]),
        Err(FrameError::Malformed)
    );
}

/// xorshift64*: a fixed seed gives the same frames in each run.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

#[test]
fn ut_random_frames() {
    let mut rng = Rng(0x005e_ed0f_7e57_ab1e);
    let cases = cases();
    let seeds: Vec<Vec<u8>> = cases
        .iter()
        .flat_map(|(op, reply, _)| [encode(&req(op.clone())).unwrap(), encode(reply).unwrap()])
        .collect();
    let (mut ok_req, mut decoded, mut passed) = (0, 0, 0);
    for i in 0..100_000 {
        let frame: Vec<u8> = if i % 2 == 0 {
            (0..rng.below(512)).map(|_| rng.next() as u8).collect()
        } else {
            let mut f = seeds[rng.below(seeds.len())].clone();
            for _ in 0..1 + rng.below(4) {
                let at = rng.below(f.len() + 1);
                match rng.below(3) {
                    0 if at < f.len() => f[at] = rng.next() as u8,
                    1 => f.insert(at, rng.next() as u8),
                    _ => f.truncate(at),
                }
            }
            if !f.is_empty() && rng.below(2) == 0 {
                // Keep the seq of the requests, so that more replies reach the payload checks.
                f[0] = SEQ as u8;
            }
            f
        };
        ok_req += decode::<Request>(&frame).is_ok() as u32;
        for (op, _, bufs) in &cases {
            match check_reply(&req(op.clone()), &frame, Role::Image, &sealed(bufs)) {
                Ok(_) => passed += 1,
                Err(Error::Frame(_)) => {}
                Err(_) => decoded += 1,
            }
        }
    }
    // Control: the mutations reach the decoder and the payload checks, not only the first error.
    assert!(
        ok_req > 1000 && decoded > 1000 && passed > 100,
        "{ok_req} {decoded} {passed}"
    );
    let over = vec![0u8; MAX_FRAME + 1 + rng.below(MAX_FRAME)];
    assert_eq!(
        check_reply(&req(Op::Ping), &over, Role::Image, &[]).unwrap_err(),
        Error::Frame(FrameError::TooLarge)
    );
}

// Reply checks: each rule has a passing case and a failing case.

#[test]
fn ut_valid_replies_pass() {
    for (op, reply, bufs) in cases() {
        assert_eq!(check(op.clone(), &reply, &bufs), Ok(()), "{op:?}");
    }
}

#[test]
fn ut_checked_result() {
    let frame = encode(&ok(Payload::Empty)).unwrap();
    let c = check_reply(&req(Op::Ping), &frame, Role::Image, &[]).unwrap();
    assert_eq!(c.result(), Ok(&Payload::Empty));
    let frame = encode(&err("no codec")).unwrap();
    let c = check_reply(&req(Op::Ping), &frame, Role::Image, &[]).unwrap();
    assert_eq!(c.into_result().unwrap_err().text, "no codec");
}

#[test]
fn ut_wrong_payload() {
    let cases = cases();
    assert_eq!(check(Op::Ping, &ok(Payload::Empty), &[]), Ok(()));
    assert_eq!(
        check(Op::Ping, &ok(Payload::Session(S10)), &[]),
        Err(Error::WrongPayload)
    );
    // Each payload kind is rejected for each op of another kind, with the buffers of that op.
    let kind = |r: &Reply| std::mem::discriminant(r.result.as_ref().unwrap());
    for (op, good, bufs) in &cases {
        for (_, reply, _) in &cases {
            if kind(reply) != kind(good) {
                assert_eq!(
                    check(op.clone(), reply, bufs),
                    Err(Error::WrongPayload),
                    "{op:?} {reply:?}"
                );
            }
        }
    }
}

#[test]
fn ut_seq() {
    let mut r = ok(Payload::Empty);
    assert_eq!(check(Op::Ping, &r, &[]), Ok(()));
    r.seq = SEQ + 1;
    assert_eq!(check(Op::Ping, &r, &[]), Err(Error::Seq));
}

#[test]
fn ut_buf_count() {
    let full = Op::Full {
        file: FdSlot(0),
        format: PixelFormat::Rgba8,
        preview: false,
        out: FdSlot(1),
    };
    let px = ok(Payload::Pixels(S10));
    assert_eq!(check(full.clone(), &px, &[400]), Ok(()));
    assert_eq!(check(full.clone(), &px, &[]), Err(Error::BufCount));
    assert_eq!(check(full, &px, &[400, 400]), Err(Error::BufCount));
    assert_eq!(
        check(Op::Ping, &ok(Payload::Empty), &[400]),
        Err(Error::BufCount)
    );
    let dc = Op::DecodeCached {
        items: cached(2),
        edge: 64,
        cover: 8,
        format: PixelFormat::Rgba8,
    };
    assert_eq!(check(dc, &batch(&[S10, S10]), &[400]), Err(Error::BufCount));
}

#[test]
fn ut_batch_buffer_order() {
    let dc = || Op::DecodeCached {
        items: cached(2),
        edge: 64,
        cover: 8,
        format: PixelFormat::Rgba8,
    };
    let r = batch(&[
        S10,
        Size {
            width: 20,
            height: 10,
        },
    ]);
    assert_eq!(check(dc(), &r, &[400, 800]), Ok(()));
    assert_eq!(check(dc(), &r, &[800, 400]), Err(Error::BufferSize));
}

#[test]
fn ut_hello_err() {
    assert_eq!(check(Op::Hello, &hello(&REQUIRED_LAYERS), &[]), Ok(()));
    assert_eq!(
        check(Op::Hello, &err("sandbox"), &[]),
        Err(Error::HelloRefused)
    );
}

#[test]
fn ut_hello_proto() {
    let mut r = hello(&REQUIRED_LAYERS);
    if let Ok(Payload::Hello(h)) = &mut r.result {
        h.proto = PROTO_VERSION + 1;
    }
    assert_eq!(check(Op::Hello, &r, &[]), Err(Error::Proto));
}

#[test]
fn ut_hello_role() {
    let r = hello(&REQUIRED_LAYERS);
    assert_eq!(check_as(Op::Hello, &r, Role::Image, &[]), Ok(()));
    assert_eq!(check_as(Op::Hello, &r, Role::Ai, &[]), Err(Error::Role));
}

/// A `Hello` with a Landlock ABI below `MIN_LANDLOCK_ABI` fails the check, also with each required layer. 0 is a
/// helper without Landlock.
#[test]
fn ut_hello_landlock_abi() {
    let abi = |landlock_abi| {
        let mut r = hello(&REQUIRED_LAYERS);
        if let Ok(Payload::Hello(h)) = &mut r.result {
            h.landlock_abi = landlock_abi;
        }
        check(Op::Hello, &r, &[])
    };
    assert_eq!(MIN_LANDLOCK_ABI, 6);
    for ok in [MIN_LANDLOCK_ABI, 11, u8::MAX] {
        assert_eq!(abi(ok), Ok(()), "{ok}");
    }
    for low in [0, 1, MIN_LANDLOCK_ABI - 1] {
        assert_eq!(abi(low), Err(Error::LandlockAbi(low)), "{low}");
    }
}

#[test]
fn ut_hello_layers() {
    let mut all = REQUIRED_LAYERS.to_vec();
    all.push(Layer::NetNamespace);
    assert_eq!(check(Op::Hello, &hello(&all), &[]), Ok(()));
    for missing in REQUIRED_LAYERS {
        let some: Vec<Layer> = all.iter().copied().filter(|&l| l != missing).collect();
        assert_eq!(
            check(Op::Hello, &hello(&some), &[]),
            Err(Error::MissingLayer(missing))
        );
    }
}

#[test]
fn ut_dims() {
    let full = |format| Op::Full {
        file: FdSlot(0),
        format,
        preview: false,
        out: FdSlot(1),
    };
    let px = |width, height| ok(Payload::Pixels(Size { width, height }));
    // 20000 x 20000 = MAX_PIXELS.
    assert_eq!(
        check(
            full(PixelFormat::Rgb8),
            &px(20_000, 20_000),
            &[3 * MAX_PIXELS]
        ),
        Ok(())
    );
    assert_eq!(
        check(
            full(PixelFormat::Rgb8),
            &px(20_000, 20_001),
            &[3 * 20_000 * 20_001]
        ),
        Err(Error::Dims)
    );
    assert_eq!(
        check(full(PixelFormat::Rgb8), &px(0, 10), &[0]),
        Err(Error::Dims)
    );
    assert_eq!(
        check(
            full(PixelFormat::Rgba16),
            &px(u32::MAX, u32::MAX),
            &[u64::MAX]
        ),
        Err(Error::Dims)
    );
    let open = || Op::OpenSession {
        file: FdSlot(0),
        session: 1,
    };
    let session = |width, height| ok(Payload::Session(Size { width, height }));
    assert_eq!(check(open(), &session(20_000, 20_000), &[]), Ok(()));
    assert_eq!(
        check(open(), &session(20_001, 20_000), &[]),
        Err(Error::Dims)
    );
}

#[test]
fn ut_buffer_size() {
    let full = |format| Op::Full {
        file: FdSlot(0),
        format,
        preview: false,
        out: FdSlot(1),
    };
    let px = ok(Payload::Pixels(S10));
    assert_eq!(check(full(PixelFormat::Rgba8), &px, &[400]), Ok(()));
    assert_eq!(check(full(PixelFormat::Rgb8), &px, &[300]), Ok(()));
    assert_eq!(check(full(PixelFormat::Rgba16), &px, &[800]), Ok(()));
    assert_eq!(
        check(full(PixelFormat::Rgba8), &px, &[399]),
        Err(Error::BufferSize)
    );
    assert_eq!(
        check(full(PixelFormat::Rgba8), &px, &[401]),
        Err(Error::BufferSize)
    );
    assert_eq!(
        check(full(PixelFormat::Rgb8), &px, &[400]),
        Err(Error::BufferSize)
    );
}

#[test]
fn ut_jpeg_buf_len() {
    assert_eq!(jpeg_buf_len(0), JPEG_HEADROOM);
    assert_eq!(jpeg_buf_len(256), 256 * 256 * 3 + 64 * 1024);
    assert_eq!(jpeg_buf_len(u32::MAX), MAX_JPEG_BYTES);
}

#[test]
fn ut_jpeg_len() {
    let op = || Op::Preview {
        file: FdSlot(0),
        edge: 256,
        out: FdSlot(1),
    };
    let buf = jpeg_buf_len(256);
    let r = |len| {
        ok(Payload::Jpeg {
            size: Size {
                width: 256,
                height: 170,
            },
            len,
        })
    };
    assert_eq!(check(op(), &r(buf), &[buf]), Ok(()));
    assert_eq!(check(op(), &r(buf + 1), &[buf]), Err(Error::JpegLen));
    assert_eq!(check(op(), &r(0), &[buf]), Err(Error::JpegLen));
    let ep = Op::EmbeddedPreview {
        file: FdSlot(0),
        out: FdSlot(1),
    };
    assert_eq!(
        check(ep, &r(MAX_JPEG_BYTES + 1), &[MAX_JPEG_BYTES]),
        Err(Error::JpegLen)
    );
}

/// The cap holds also when the caller gives a buffer that is larger than `MAX_JPEG_BYTES`.
#[test]
fn ut_jpeg_len_cap_without_buffer() {
    let ep = || Op::EmbeddedPreview {
        file: FdSlot(0),
        out: FdSlot(1),
    };
    let r = |len| {
        ok(Payload::Jpeg {
            size: Size {
                width: 256,
                height: 170,
            },
            len,
        })
    };
    let big = 2 * MAX_JPEG_BYTES;
    assert_eq!(check(ep(), &r(MAX_JPEG_BYTES), &[big]), Ok(()));
    assert_eq!(
        check(ep(), &r(MAX_JPEG_BYTES + 1), &[big]),
        Err(Error::JpegLen)
    );
}

#[test]
fn ut_jpeg_dims() {
    let op = || Op::EmbeddedPreview {
        file: FdSlot(0),
        out: FdSlot(1),
    };
    let r = |width, height| {
        ok(Payload::Jpeg {
            size: Size { width, height },
            len: 100,
        })
    };
    assert_eq!(check(op(), &r(1, 1), &[MAX_JPEG_BYTES]), Ok(()));
    assert_eq!(check(op(), &r(0, 1), &[MAX_JPEG_BYTES]), Err(Error::Dims));
}

#[test]
fn ut_edge() {
    let r = |width, height| {
        ok(Payload::Jpeg {
            size: Size { width, height },
            len: 100,
        })
    };
    let thumb = || Op::Thumb {
        file: FdSlot(0),
        edge: 256,
        out: FdSlot(1),
    };
    let preview = || Op::Preview {
        file: FdSlot(0),
        edge: 256,
        out: FdSlot(1),
    };
    let t = |width, height| {
        ok(Payload::Thumb {
            size: Size { width, height },
            len: 100,
            phash: [0; 8],
        })
    };
    let b = [jpeg_buf_len(256)];
    assert_eq!(check(thumb(), &t(256, 100), &b), Ok(()));
    assert_eq!(check(thumb(), &t(100, 257), &b), Err(Error::Edge));
    assert_eq!(check(thumb(), &t(0, 1), &b), Err(Error::Dims));
    assert_eq!(check(thumb(), &r(256, 100), &b), Err(Error::WrongPayload));
    assert_eq!(check(preview(), &r(256, 256), &b), Ok(()));
    assert_eq!(check(preview(), &r(257, 100), &b), Err(Error::Edge));
}

#[test]
fn ut_batch_edge() {
    let dc = || Op::DecodeCached {
        items: cached(2),
        edge: 10,
        cover: 8,
        format: PixelFormat::Rgba8,
    };
    assert_eq!(check(dc(), &batch(&[S10, S10]), &[400, 400]), Ok(()));
    let wide = Size {
        width: 11,
        height: 10,
    };
    let tall = Size {
        width: 10,
        height: 11,
    };
    assert_eq!(
        check(dc(), &batch(&[S10, wide]), &[400, 440]),
        Err(Error::Edge)
    );
    assert_eq!(
        check(dc(), &batch(&[tall, S10]), &[440, 400]),
        Err(Error::Edge)
    );
}

/// The main process sizes a `DecodeCached` buffer for `edge` x `edge` before it knows the image size: a smaller image
/// fills the start of it. A reply with an image that does not fit in its buffer, or that is larger than the edge, fails.
#[test]
fn ut_batch_image_fills_the_start_of_its_buffer() {
    let dc = || Op::DecodeCached {
        items: cached(1),
        edge: 64,
        cover: 64,
        format: PixelFormat::Rgba8,
    };
    let full = 64 * 64 * 4;
    assert_eq!(check(dc(), &batch(&[S10]), &[full]), Ok(()));
    let edge = Size {
        width: 64,
        height: 64,
    };
    assert_eq!(check(dc(), &batch(&[edge]), &[full]), Ok(()));
    assert_eq!(
        check(dc(), &batch(&[edge]), &[full - 1]),
        Err(Error::BufferSize)
    );
    let wide = Size {
        width: 65,
        height: 1,
    };
    assert_eq!(check(dc(), &batch(&[wide]), &[full]), Err(Error::Edge));
    let empty = Size {
        width: 0,
        height: 10,
    };
    assert_eq!(check(dc(), &batch(&[empty]), &[full]), Err(Error::Dims));
}

/// The reply check accepts exactly the sizes that the reduction of the helper can give for `cover`. The loop makes
/// each cached image up to the edge and reduces its size with the formula of the helper. A hostile reply with any other
/// size fails, also for cover 0. The large thumbnail of the viewer (cover = edge) can have each size up to the edge.
#[test]
fn ut_batch_cover() {
    const E: u32 = 24;
    for cover in 0..=E {
        let mut honest = std::collections::HashSet::new();
        for (w, h) in (1..=E).flat_map(|w| (1..=E).map(move |h| (w, h))) {
            let c = cover.max(1);
            let k = (w / c).min(h / c).max(1);
            honest.insert((w / k, h / k));
        }
        if cover == E {
            assert_eq!(honest.len(), (E * E) as usize);
        }
        for (width, height) in (1..=E).flat_map(|w| (1..=E).map(move |h| (w, h))) {
            let op = Op::DecodeCached {
                items: cached(1),
                edge: E,
                cover,
                format: PixelFormat::Rgba8,
            };
            let want = match honest.contains(&(width, height)) {
                true => Ok(()),
                false => Err(Error::Edge),
            };
            assert_eq!(
                check(
                    op,
                    &batch(&[Size { width, height }]),
                    &[u64::from(E * E * 4)]
                ),
                want,
                "{width} x {height}, cover {cover}"
            );
        }
    }
}

#[test]
fn ut_batch_len() {
    let dc = || Op::DecodeCached {
        items: cached(2),
        edge: 64,
        cover: 8,
        format: PixelFormat::Rgba8,
    };
    assert_eq!(check(dc(), &batch(&[S10, S10]), &[400, 400]), Ok(()));
    assert_eq!(
        check(dc(), &batch(&[S10]), &[400, 400]),
        Err(Error::BatchLen)
    );
    assert_eq!(
        check(dc(), &batch(&[S10, S10, S10]), &[400, 400]),
        Err(Error::BatchLen)
    );
}

#[test]
fn ut_tile_size() {
    let tile = || Op::Tile {
        session: 1,
        rect: Rect {
            x: 100,
            y: 100,
            width: 10,
            height: 10,
        },
        format: PixelFormat::Rgba8,
        out: FdSlot(1),
    };
    assert_eq!(check(tile(), &ok(Payload::Pixels(S10)), &[400]), Ok(()));
    let wrong = Size {
        width: 10,
        height: 11,
    };
    assert_eq!(
        check(tile(), &ok(Payload::Pixels(wrong)), &[440]),
        Err(Error::TileSize)
    );
}

#[test]
fn ut_text_len() {
    assert_eq!(
        check(Op::Ping, &err(&"e".repeat(MAX_ERR_TEXT)), &[]),
        Ok(())
    );
    assert_eq!(
        check(Op::Ping, &err(&"e".repeat(MAX_ERR_TEXT + 1)), &[]),
        Err(Error::Text)
    );
    let probe = || Op::Probe { file: FdSlot(0) };
    let name = |n| Some("c".repeat(n));
    for set in [
        |p: &mut ProbeInfo, s| p.make = s,
        |p: &mut ProbeInfo, s| p.model = s,
    ] {
        assert_eq!(
            check(probe(), &probe_reply(|p| set(p, name(MAX_NAME))), &[]),
            Ok(())
        );
        assert_eq!(
            check(probe(), &probe_reply(|p| set(p, name(MAX_NAME + 1))), &[]),
            Err(Error::Text)
        );
    }
    assert_eq!(
        check(probe(), &probe_reply(|p| p.lens = name(MAX_NAME)), &[]),
        Ok(())
    );
    assert_eq!(
        check(probe(), &probe_reply(|p| p.lens = name(MAX_NAME + 1)), &[]),
        Err(Error::Text)
    );
}

/// Each string field of a reply: the error text, the make, the model and the lens.
fn text_result(s: &str) -> [Result<(), Error>; 4] {
    let probe = || Op::Probe { file: FdSlot(0) };
    [
        check(Op::Ping, &err(s), &[]),
        check(probe(), &probe_reply(|p| p.make = Some(s.into())), &[]),
        check(probe(), &probe_reply(|p| p.model = Some(s.into())), &[]),
        check(probe(), &probe_reply(|p| p.lens = Some(s.into())), &[]),
    ]
}

fn assert_rejected(chars: &[char]) {
    for &c in chars {
        assert_eq!(
            text_result(&format!("ab{c}cd")),
            [Err(Error::TextChar); 4],
            "U+{:04X}",
            c as u32
        );
    }
}

#[test]
fn ut_text_plain_passes() {
    assert_eq!(text_result("Café 油桐花 – f/1.8 \u{2010}"), [Ok(()); 4]);
}

#[test]
fn ut_text_control() {
    assert_rejected(&[
        '\0', '\t', '\n', '\r', '\u{1b}', '\u{7f}', '\u{80}', '\u{85}', '\u{9f}',
    ]);
}

#[test]
fn ut_text_zero_width() {
    assert_rejected(&['\u{200b}', '\u{200c}', '\u{200d}', '\u{200e}', '\u{200f}']);
}

#[test]
fn ut_text_bidi_embedding() {
    assert_rejected(&['\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}', '\u{202e}']);
}

#[test]
fn ut_text_bidi_isolate() {
    assert_rejected(&['\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}']);
}

#[test]
fn ut_text_separators() {
    assert_rejected(&['\u{2028}', '\u{2029}']);
}

#[test]
fn ut_text_bom() {
    assert_rejected(&['\u{feff}']);
}

#[test]
fn ut_text_hidden_format() {
    assert_rejected(&[
        '\u{61c}',
        '\u{ad}',
        '\u{180e}',
        '\u{2060}',
        '\u{2064}',
        '\u{206a}',
        '\u{206f}',
        '\u{fff9}',
        '\u{fffb}',
        '\u{e0001}',
        '\u{e0020}',
        '\u{e007f}',
    ]);
}

#[test]
fn ut_text_hidden_other() {
    assert_rejected(&[
        '\u{34f}',
        '\u{115f}',
        '\u{1160}',
        '\u{3164}',
        '\u{ffa0}',
        '\u{fffc}',
        '\u{fe00}',
        '\u{fe0f}',
        '\u{180b}',
        '\u{e0100}',
        '\u{e01ef}',
        '\u{e000}',
        '\u{f8ff}',
        '\u{f0000}',
        '\u{10fffd}',
    ]);
}

#[test]
fn ut_text_combining_run() {
    let marks = |n| "\u{301}".repeat(n);
    assert_eq!(text_result(&format!("e{}", marks(8))), [Ok(()); 4]);
    assert_eq!(
        text_result(&format!("e{}e{}", marks(8), marks(8))),
        [Ok(()); 4]
    );
    assert_eq!(
        text_result(&format!("e{}", marks(9))),
        [Err(Error::TextChar); 4]
    );
    // A run of marks of different blocks and scripts counts as one run.
    let mixed = "a\u{300}\u{301}\u{302}\u{5b0}\u{5b1}\u{93f}\u{1dc0}\u{20d0}\u{fe20}";
    assert_eq!(text_result(mixed), [Err(Error::TextChar); 4]);
}

#[test]
fn ut_text_mixed() {
    assert_eq!(
        text_result("a\0b\u{1b}[2J\n\u{202e}"),
        [Err(Error::TextChar); 4]
    );
}

#[test]
fn ut_probe_dims() {
    let probe = || Op::Probe { file: FdSlot(0) };
    let big = Size {
        width: 20_001,
        height: 20_000,
    };
    assert_eq!(
        check(probe(), &probe_reply(|p| p.embedded_preview = None), &[]),
        Ok(())
    );
    assert_eq!(
        check(probe(), &probe_reply(|p| p.size = big), &[]),
        Err(Error::Dims)
    );
    assert_eq!(
        check(
            probe(),
            &probe_reply(|p| p.embedded_preview = Some(big)),
            &[]
        ),
        Err(Error::Dims)
    );
}

#[test]
fn ut_capture_time() {
    let probe = || Op::Probe { file: FdSlot(0) };
    let at = |local, offset| probe_reply(|p| p.capture_time = Some(CaptureTime { local, offset }));
    let none = probe_reply(|p| p.capture_time = None);
    assert_eq!(check(probe(), &none, &[]), Ok(()));
    assert_eq!(check(probe(), &at(MIN_CAPTURE_TIME, None), &[]), Ok(()));
    assert_eq!(check(probe(), &at(MAX_CAPTURE_TIME, None), &[]), Ok(()));
    assert_eq!(
        check(probe(), &at(MIN_CAPTURE_TIME - 1, None), &[]),
        Err(Error::CaptureTime)
    );
    assert_eq!(
        check(probe(), &at(MAX_CAPTURE_TIME + 1, None), &[]),
        Err(Error::CaptureTime)
    );
    let t = 1_700_000_000;
    assert_eq!(check(probe(), &at(t, Some(MIN_UTC_OFFSET)), &[]), Ok(()));
    assert_eq!(check(probe(), &at(t, Some(MAX_UTC_OFFSET)), &[]), Ok(()));
    assert_eq!(
        check(probe(), &at(t, Some(MIN_UTC_OFFSET - 1)), &[]),
        Err(Error::CaptureTime)
    );
    assert_eq!(
        check(probe(), &at(t, Some(MAX_UTC_OFFSET + 1)), &[]),
        Err(Error::CaptureTime)
    );
}

/// Exposure time, f-number and focal length: a 0 numerator or denominator, or a huge value, fails.
#[test]
fn ut_probe_ratios() {
    let probe = || Op::Probe { file: FdSlot(0) };
    let r = |num, den| Some(Ratio { num, den });
    for set in [
        |p: &mut ProbeInfo, v| p.exposure_time = v,
        |p: &mut ProbeInfo, v| p.f_number = v,
        |p: &mut ProbeInfo, v| p.focal_length = v,
    ] {
        let at = |v| probe_reply(|p| set(p, v));
        assert_eq!(check(probe(), &at(None), &[]), Ok(()));
        assert_eq!(check(probe(), &at(r(1, 1)), &[]), Ok(()));
        assert_eq!(check(probe(), &at(r(0, 1)), &[]), Err(Error::Ratio));
        assert_eq!(check(probe(), &at(r(u32::MAX, 1)), &[]), Err(Error::Ratio));
        assert_eq!(check(probe(), &at(r(1, 0)), &[]), Err(Error::Ratio));
    }
}

/// A setter of one ratio field, two values in range and two values out of range.
type RangeCase = (
    fn(&mut ProbeInfo, Option<Ratio>),
    [Option<Ratio>; 2],
    [Option<Ratio>; 2],
);

/// The ends of each range pass, a step past each end fails.
#[test]
fn ut_probe_ranges() {
    let probe = || Op::Probe { file: FdSlot(0) };
    let r = |num, den| Some(Ratio { num, den });
    let cases: [RangeCase; 3] = [
        (
            |p, v| p.exposure_time = v,
            [r(1, 100_000), r(3600, 1)],
            [r(1, 100_001), r(3601, 1)],
        ),
        (
            |p, v| p.f_number = v,
            [r(1, 2), r(128, 1)],
            [r(49, 100), r(1281, 10)],
        ),
        (
            |p, v| p.focal_length = v,
            [r(5, 10), r(5000, 1)],
            [r(4, 10), r(50_001, 10)],
        ),
    ];
    for (set, good, bad) in cases {
        for v in good {
            assert_eq!(
                check(probe(), &probe_reply(|p| set(p, v)), &[]),
                Ok(()),
                "{v:?}"
            );
        }
        for v in bad {
            let got = check(probe(), &probe_reply(|p| set(p, v)), &[]);
            assert_eq!(got, Err(Error::Ratio), "{v:?}");
        }
    }
    for (iso, want) in [
        (1, Ok(())),
        (10_000_000, Ok(())),
        (0, Err(Error::Iso)),
        (10_000_001, Err(Error::Iso)),
    ] {
        assert_eq!(
            check(probe(), &probe_reply(|p| p.iso = Some(iso)), &[]),
            want,
            "ISO {iso}"
        );
    }
}

/// `sanitize` drops each value that the check rejects and keeps the others. Control: the same reply without
/// `sanitize` fails the check.
#[test]
fn ut_probe_sanitize() {
    let op = || Op::Probe { file: FdSlot(0) };
    let mut bad = probe();
    bad.capture_time = Some(CaptureTime {
        local: 1_700_000_000,
        offset: Some(MAX_UTC_OFFSET + 1),
    });
    bad.exposure_time = Some(Ratio { num: 1, den: 0 });
    bad.f_number = Some(Ratio { num: 1000, den: 1 });
    bad.iso = Some(0);
    bad.gps = Some(Gps {
        lat: f64::NAN,
        lon: 0.0,
    });
    bad.make = Some("a\u{202e}b".into());
    bad.subsec_ms = Some(MAX_SUBSEC_MS + 1);
    bad.seq_no = Some(0);
    bad.burst_id = Some("x".repeat(MAX_ID + 1));
    bad.body_serial = Some("a b".into());
    bad.lens = Some("é".repeat(MAX_NAME));
    let mut info = bad.clone();
    assert_eq!(
        check(op(), &ok(Payload::Probe(Box::new(bad))), &[]),
        Err(Error::CaptureTime)
    );
    info.sanitize();
    assert_eq!(
        check(op(), &ok(Payload::Probe(Box::new(info.clone()))), &[]),
        Ok(())
    );
    let t = info.capture_time.unwrap();
    assert_eq!((t.local, t.offset), (1_700_000_000, None));
    assert_eq!(
        (info.exposure_time, info.f_number, info.iso, info.gps),
        (None, None, None, None)
    );
    assert_eq!(info.make, None);
    assert_eq!(
        (
            info.subsec_ms,
            info.seq_no,
            &info.burst_id,
            &info.body_serial
        ),
        (None, None, &None, &None)
    );
    assert_eq!(info.model.as_deref(), Some("SM-S918B"));
    assert_eq!(info.focal_length, Some(Ratio { num: 63, den: 10 }));
    assert_eq!(info.lens, Some("é".repeat(MAX_NAME / 2)));
}

/// The helper drops a string that the reply check would reject: both use one function.
#[test]
fn ut_text_ok_agrees() {
    assert!(text_ok("Canon EOS R5", MAX_NAME));
    assert!(!text_ok("a\u{202e}b", MAX_NAME));
    assert!(!text_ok(&"c".repeat(MAX_NAME + 1), MAX_NAME));
}

#[test]
fn ut_gps() {
    let probe = || Op::Probe { file: FdSlot(0) };
    let at = |lat, lon| probe_reply(|p| p.gps = Some(Gps { lat, lon }));
    assert_eq!(check(probe(), &at(90.0, 180.0), &[]), Ok(()));
    assert_eq!(check(probe(), &at(-90.0, -180.0), &[]), Ok(()));
    assert_eq!(check(probe(), &at(90.1, 0.0), &[]), Err(Error::Gps));
    assert_eq!(check(probe(), &at(0.0, -180.1), &[]), Err(Error::Gps));
    assert_eq!(check(probe(), &at(f64::NAN, 0.0), &[]), Err(Error::Gps));
    assert_eq!(
        check(probe(), &at(0.0, f64::INFINITY), &[]),
        Err(Error::Gps)
    );
}

#[test]
fn ut_orientation() {
    let probe = || Op::Probe { file: FdSlot(0) };
    assert_eq!(
        check(probe(), &probe_reply(|p| p.orientation = 8), &[]),
        Ok(())
    );
    assert_eq!(
        check(probe(), &probe_reply(|p| p.orientation = 0), &[]),
        Err(Error::Orientation)
    );
    assert_eq!(
        check(probe(), &probe_reply(|p| p.orientation = 9), &[]),
        Err(Error::Orientation)
    );
}

#[test]
fn ut_embedding_len() {
    assert_eq!(check(embed(4), &emb(vec![1.0; 4]), &[]), Ok(()));
    assert_eq!(
        check(embed(4), &emb(vec![1.0; 3]), &[]),
        Err(Error::Embedding)
    );
    assert_eq!(
        check(embed(4), &emb(vec![1.0; 5]), &[]),
        Err(Error::Embedding)
    );
    assert_eq!(check(embed(0), &emb(vec![]), &[]), Err(Error::Embedding));
}

#[test]
fn ut_embedding_values() {
    assert_eq!(
        check(
            embed(2),
            &emb(vec![MAX_EMBEDDING_ABS, -MAX_EMBEDDING_ABS]),
            &[]
        ),
        Ok(())
    );
    assert_eq!(
        check(embed(2), &emb(vec![1.0, 1000.1]), &[]),
        Err(Error::Embedding)
    );
    assert_eq!(
        check(embed(2), &emb(vec![-1000.1, 1.0]), &[]),
        Err(Error::Embedding)
    );
    assert_eq!(
        check(embed(2), &emb(vec![1.0, f32::NAN]), &[]),
        Err(Error::Embedding)
    );
    assert_eq!(
        check(embed(2), &emb(vec![f32::INFINITY, 1.0]), &[]),
        Err(Error::Embedding)
    );
}

#[test]
fn ut_embedding_zero_norm() {
    assert_eq!(check(embed(3), &emb(vec![0.0, 0.0, 1e-3]), &[]), Ok(()));
    assert_eq!(
        check(embed(3), &emb(vec![0.0, -0.0, 0.0]), &[]),
        Err(Error::Embedding)
    );
}

/// The squares of 1e-30 underflow to 0 in f32: the vector has no direction, although no value is 0.
#[test]
fn ut_embedding_tiny_norm() {
    assert_eq!(
        check(embed(512), &emb(vec![1e-30; 512]), &[]),
        Err(Error::Embedding)
    );
}

#[test]
fn ut_ai_task() {
    let faces = ok(Payload::Ai(AiResult::Faces(Bounded::new(vec![]).unwrap())));
    assert_eq!(check(embed(1), &faces, &[]), Err(Error::WrongPayload));
    let faces_op = Op::Ai {
        task: AiTask::Faces,
        input: RGBA_IN,
    };
    assert_eq!(
        check(faces_op, &emb(vec![1.0]), &[]),
        Err(Error::WrongPayload)
    );
}

#[test]
fn ut_face_box() {
    let op = || Op::Ai {
        task: AiTask::Faces,
        input: RGBA_IN,
    };
    let faces = |r: Rect| ok(Payload::Ai(AiResult::Faces(Bounded::new(vec![r]).unwrap())));
    assert_eq!(
        check(
            op(),
            &faces(Rect {
                x: 0,
                y: 0,
                width: 10,
                height: 10
            }),
            &[]
        ),
        Ok(())
    );
    assert_eq!(
        check(
            op(),
            &faces(Rect {
                x: 1,
                y: 0,
                width: 10,
                height: 10
            }),
            &[]
        ),
        Err(Error::FaceBox)
    );
    assert_eq!(
        check(
            op(),
            &faces(Rect {
                x: 0,
                y: 0,
                width: 0,
                height: 5
            }),
            &[]
        ),
        Err(Error::FaceBox)
    );
    let wrap = Rect {
        x: u32::MAX,
        y: 0,
        width: 2,
        height: 1,
    };
    assert_eq!(check(op(), &faces(wrap), &[]), Err(Error::FaceBox));
}

/// The burst fields of a probe reply from a fake helper: the sub-second part from 0 to `MAX_SUBSEC_MS`, a sequence
/// number from 1, and identifiers of 1 to `MAX_ID` ASCII graphic bytes. Each value out of range fails the check.
/// Controls: the limits pass, and `None` passes.
#[test]
fn ut_probe_burst_fields() {
    let op = || Op::Probe { file: FdSlot(0) };
    let run = |f: &dyn Fn(&mut ProbeInfo)| check(op(), &probe_reply(f), &[]);
    assert_eq!(run(&|p| p.subsec_ms = Some(0)), Ok(()));
    assert_eq!(run(&|p| p.subsec_ms = Some(MAX_SUBSEC_MS)), Ok(()));
    assert_eq!(run(&|p| p.subsec_ms = None), Ok(()));
    assert_eq!(
        run(&|p| p.subsec_ms = Some(MAX_SUBSEC_MS + 1)),
        Err(Error::SubSec)
    );
    assert_eq!(run(&|p| p.subsec_ms = Some(u16::MAX)), Err(Error::SubSec));
    assert_eq!(run(&|p| p.seq_no = Some(u32::MAX)), Ok(()));
    assert_eq!(run(&|p| p.seq_no = None), Ok(()));
    assert_eq!(run(&|p| p.seq_no = Some(0)), Err(Error::SeqNo));
    let max = "~".repeat(MAX_ID);
    for set in [
        |p: &mut ProbeInfo, s: Option<String>| p.burst_id = s,
        |p: &mut ProbeInfo, s: Option<String>| p.body_serial = s,
    ] {
        assert_eq!(run(&|p| set(p, Some(max.clone()))), Ok(()));
        assert_eq!(run(&|p| set(p, Some("!".into()))), Ok(()));
        assert_eq!(run(&|p| set(p, None)), Ok(()));
        for bad in [
            String::new(),
            "x".repeat(MAX_ID + 1),
            "a b".into(),
            "caf\u{e9}".into(),
            "a\u{7f}".into(),
            "a\tb".into(),
        ] {
            assert_eq!(
                run(&|p| set(p, Some(bad.clone()))),
                Err(Error::Id),
                "{bad:?}"
            );
            assert!(!id_ok(&bad), "{bad:?}");
        }
    }
}

/// MED-031: `check_reply` refuses a video with a length, a time or an identifier outside its limits, and `sanitize`
/// drops only the bad value. Control: the value at the limit passes.
#[test]
fn limits_of_a_video() {
    let req = Request {
        seq: 1,
        op: Op::Probe { file: FdSlot(0) },
    };
    let check = |p: ProbeInfo| {
        let reply = Reply {
            seq: 1,
            ..ok(Payload::Probe(Box::new(p)))
        };
        check_reply(&req, &encode(&reply).unwrap(), Role::Image, &[]).map(drop)
    };
    let good = probe();
    assert_eq!(check(good.clone()), Ok(()));
    // No file is a video and a RAW file.
    let both = ProbeInfo {
        raw: true,
        ..good.clone()
    };
    assert_eq!(check(both.clone()), Err(Error::WrongPayload));
    let raw = ProbeInfo {
        video: None,
        ..both
    };
    assert_eq!(check(raw), Ok(()));
    type Edit = fn(&mut Video);
    let cases: [(Edit, Error); 5] = [
        (
            |v| v.duration_ms = Some(MAX_DURATION_MS + 1),
            Error::Duration,
        ),
        (|v| v.utc = Some(MAX_CAPTURE_TIME + 1), Error::CaptureTime),
        (|v| v.codec = Some(String::new()), Error::Id),
        (|v| v.codec = Some("a b".into()), Error::Id),
        (|v| v.codec = Some("x".repeat(MAX_ID + 1)), Error::Id),
    ];
    for (edit, want) in cases {
        let mut bad = good.clone();
        edit(bad.video.as_mut().unwrap());
        assert_eq!(check(bad.clone()), Err(want));
        bad.sanitize();
        assert_eq!(check(bad.clone()), Ok(()));
        let (v, all) = (bad.video.unwrap(), good.video.clone().unwrap());
        let kept = [
            v.duration_ms == all.duration_ms,
            v.utc == all.utc,
            v.codec == all.codec,
        ];
        assert_eq!(kept.iter().filter(|k| **k).count(), 2);
    }
}

/// No head is a photo and a video. The brands of both lists, with the ones of image sequences. The main process checks a
/// probe with these functions, so a brand in both would end a good helper.
#[test]
fn no_head_is_a_photo_and_a_video() {
    let heif = "heic heix heim heis hevc hevx hevm hevs mif1 mif2 mif3 msf1 avif avis";
    let video = "isom iso2 iso8 mp41 mp42 mp71 avc1 hvc1 av01 3gp4 3gr6 3gs7 3ge6 3gg6 3g2a M4V  MSNV XAVC mmp4 f4v  \
                 F4V  dash qt  ";
    let brands = |s: &str| -> Vec<Vec<u8>> {
        let whole = s.as_bytes().chunks(5);
        whole.map(|b| b[..4].to_vec()).collect()
    };
    for (list, photo) in [(heif, true), (video, false)] {
        for b in brands(list) {
            let head = [b"\0\0\0\x18ftyp", &b[..]].concat();
            let name = String::from_utf8_lossy(&b).into_owned();
            assert_eq!((is_heif(&head), is_video(&head)), (photo, !photo), "{name}");
        }
    }
}

/// The brands of a video. A photo, a sound file and a short head are none.
#[test]
fn heads_of_videos() {
    let head = |b: &[u8]| is_video(&[b"\0\0\0\x18", b].concat());
    for b in [
        "ftypisom",
        "ftypiso6",
        "ftypmp42",
        "ftypqt  ",
        "ftyp3gp4",
        "ftyp3g2a",
        "ftypM4V ",
        "moov\0\0\0\0",
        "wide\0\0\0\0",
    ] {
        assert!(head(b.as_bytes()), "{b}");
    }
    for b in [
        "ftypheic",
        "ftypavif",
        "ftypmif1",
        "ftypM4A ",
        "ftypcrx ",
        "ftypjxl ",
        "ftyp",
        "JFIF\0\0\0\0",
    ] {
        assert!(!head(b.as_bytes()), "{b}");
    }
    assert!(!is_video(b""));
}
