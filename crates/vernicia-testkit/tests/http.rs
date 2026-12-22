//! The fake HTTP server. A raw client on a `TcpStream` sends each request, so the test needs no HTTP library.
#![cfg(feature = "it")]

use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};
use vernicia_testkit::http::{BODY_CAP, FakeServer, HEAD_CAP, MARKER, READ_TIMEOUT, Response};

/// Sends `GET path` with the `Host` header `host` and reads the full response.
fn get(server: &FakeServer, host: &str, path: &str) -> (String, Vec<u8>) {
    let mut conn = TcpStream::connect(server.addr()).unwrap();
    write!(
        conn,
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: raw-test\r\n\r\n"
    )
    .unwrap();
    let mut resp = Vec::new();
    conn.read_to_end(&mut resp).unwrap();
    let end = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("no end of head")
        + 4;
    let body = resp.split_off(end);
    (String::from_utf8(resp).unwrap(), body)
}

#[test]
fn binds_loopback_on_a_free_port() {
    let server = FakeServer::start(|_| Response::ok(""));
    assert!(server.addr().ip().is_loopback());
    assert_ne!(server.addr().port(), 0);
    assert_eq!(
        server.url("/a"),
        format!("http://127.0.0.1:{}/a", server.addr().port())
    );
}

#[test]
fn scripted_response_and_request_log() {
    let server = FakeServer::start(|req| {
        Response::new(404, format!("no {}", req.path)).header("Cache-Control", "max-age=60")
    });
    // The control of the log: no request yet, no entry.
    assert!(server.requests().is_empty());
    let (head, body) = get(&server, "tile.example", "/1/2/3.png");
    assert!(head.starts_with("HTTP/1.1 404 "), "{head}");
    assert!(head.contains("Cache-Control: max-age=60\r\n"), "{head}");
    assert!(head.contains("Content-Length: 13\r\n"), "{head}");
    assert_eq!(body, b"no /1/2/3.png");
    let log = server.requests();
    assert_eq!(log.len(), 1);
    assert_eq!(
        (log[0].method.as_str(), log[0].path.as_str()),
        ("GET", "/1/2/3.png")
    );
    assert_eq!(log[0].host(), Some("tile.example"));
    assert_eq!(log[0].header("user-agent"), Some("raw-test"));
}

#[test]
fn request_body_is_logged() {
    let server = FakeServer::start(|_| Response::ok("ok"));
    let mut conn = TcpStream::connect(server.addr()).unwrap();
    write!(
        conn,
        "POST /up HTTP/1.1\r\nHost: h\r\nContent-Length: 5\r\n\r\nhello"
    )
    .unwrap();
    conn.read_to_end(&mut Vec::new()).unwrap();
    assert_eq!(server.requests()[0].body, b"hello");
}

#[test]
fn redirect_to_another_host() {
    let server = FakeServer::start(|_| Response::redirect("http://other.invalid/x"));
    let (head, body) = get(&server, "h", "/");
    assert!(head.starts_with("HTTP/1.1 302 "), "{head}");
    assert!(
        head.contains("Location: http://other.invalid/x\r\n"),
        "{head}"
    );
    assert!(body.is_empty());
}

#[test]
fn body_over_a_cap() {
    const CAP: usize = 1 << 20;
    let server = FakeServer::start(|_| Response::ok(vec![b'y'; CAP + 1]));
    let (head, body) = get(&server, "h", "/model.onnx");
    assert!(
        head.contains(&format!("Content-Length: {}\r\n", CAP + 1)),
        "{head}"
    );
    assert_eq!(body.len(), CAP + 1);
}

#[test]
fn delay() {
    const DELAY: Duration = Duration::from_millis(500);
    let server = FakeServer::start(|req| {
        let r = Response::ok("");
        if req.path == "/slow" {
            r.delay(DELAY)
        } else {
            r
        }
    });
    let start = Instant::now();
    get(&server, "h", "/slow");
    assert!(start.elapsed() >= DELAY);
    // The control, with a wide margin: the same server without the delay answers well before 10 times the delay.
    let start = Instant::now();
    get(&server, "h", "/fast");
    assert!(start.elapsed() < DELAY * 10);
}

#[test]
fn endless_body_and_server_stays_up() {
    let server = FakeServer::start(|req| {
        if req.path == "/endless" {
            Response::endless()
        } else {
            Response::ok("next")
        }
    });
    let mut conn = TcpStream::connect(server.addr()).unwrap();
    write!(conn, "GET /endless HTTP/1.1\r\nHost: h\r\n\r\n").unwrap();
    let mut buf = vec![0; 64 * 1024];
    let mut total = 0;
    while total < 8 << 20 {
        let n = conn.read(&mut buf).unwrap();
        assert_ne!(n, 0, "the body ended after {total} bytes");
        total += n;
    }
    drop(conn);
    assert_eq!(get(&server, "h", "/next").1, b"next");
}

#[test]
fn drop_stops_the_server() {
    let server = FakeServer::start(|_| Response::ok(""));
    let addr = server.addr();
    // The control: the server accepts before the drop.
    TcpStream::connect(addr).unwrap();
    drop(server);
    // Another program can own the port now. It must not be this server: no marker header.
    match TcpStream::connect(addr) {
        Err(e) => assert_eq!(e.kind(), ErrorKind::ConnectionRefused),
        Ok(mut conn) => {
            conn.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let _ = conn.write_all(b"GET / HTTP/1.1\r\nHost: h\r\n\r\n");
            let mut resp = Vec::new();
            let _ = conn.read_to_end(&mut resp);
            assert!(!String::from_utf8_lossy(&resp).contains(MARKER));
        }
    }
}

#[test]
fn responses_carry_the_marker() {
    let server = FakeServer::start(|_| Response::ok(""));
    let (head, _) = get(&server, "h", "/");
    assert!(head.contains(&format!("{MARKER}: 1\r\n")), "{head}");
}

/// Sends `raw` and reads until EOF or a reset. Gives the bytes that came back. A write error is ignored: the
/// server can close while the client still writes.
fn send_raw(server: &FakeServer, raw: &[u8]) -> Vec<u8> {
    let mut conn = TcpStream::connect(server.addr()).unwrap();
    conn.set_read_timeout(Some(READ_TIMEOUT * 4)).unwrap();
    let _ = conn.write_all(raw);
    let mut resp = Vec::new();
    match conn.read_to_end(&mut resp) {
        Ok(_) => {}
        Err(e) => assert_eq!(e.kind(), ErrorKind::ConnectionReset, "{e}"),
    }
    resp
}

fn head_with_header_of(len: usize) -> Vec<u8> {
    format!(
        "GET /big HTTP/1.1\r\nHost: h\r\nX-Fill: {}\r\n\r\n",
        "a".repeat(len)
    )
    .into_bytes()
}

#[test]
fn head_over_the_cap_closes() {
    let server = FakeServer::start(|_| Response::ok("ok"));
    let cap = HEAD_CAP as usize;
    assert!(send_raw(&server, &head_with_header_of(cap)).is_empty());
    assert!(server.requests().is_empty());
    // The control: a head just below the cap gets a response.
    let resp = send_raw(&server, &head_with_header_of(cap - 1024));
    assert!(resp.starts_with(b"HTTP/1.1 200 "));
    assert_eq!(server.requests().len(), 1);
}

#[test]
fn body_over_the_cap_closes() {
    let server = FakeServer::start(|_| Response::ok("ok"));
    let raw = format!(
        "POST /up HTTP/1.1\r\nHost: h\r\nContent-Length: {}\r\n\r\n",
        BODY_CAP + 1
    );
    assert!(send_raw(&server, raw.as_bytes()).is_empty());
    assert!(server.requests().is_empty());
    // The control: the same request with a body of 5 bytes gets a response.
    let resp = send_raw(
        &server,
        b"POST /up HTTP/1.1\r\nHost: h\r\nContent-Length: 5\r\n\r\nhello",
    );
    assert!(resp.starts_with(b"HTTP/1.1 200 "));
}

#[test]
fn silent_client_is_dropped() {
    let server = FakeServer::start(|_| Response::ok("ok"));
    let start = Instant::now();
    assert!(send_raw(&server, b"").is_empty());
    assert!(start.elapsed() >= READ_TIMEOUT);
    // The control: a client that sends a request gets a response.
    assert!(send_raw(&server, b"GET / HTTP/1.1\r\nHost: h\r\n\r\n").starts_with(b"HTTP/1.1 200 "));
}

#[test]
fn handler_panic_gives_eof_and_server_stays_up() {
    let server = FakeServer::start(|req| {
        assert_ne!(req.path, "/panic", "the handler panics on purpose");
        Response::ok("next")
    });
    assert!(send_raw(&server, b"GET /panic HTTP/1.1\r\nHost: h\r\n\r\n").is_empty());
    assert_eq!(get(&server, "h", "/next").1, b"next");
}
