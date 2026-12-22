//! A fake HTTP/1.1 server on 127.0.0.1 for the IT tier: tiles, model downloads, and the request log of the network
//! rules. Each connection carries one request and closes after the response. No TLS.

use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// The cap of the request line and the headers together. The server closes a connection with a larger head.
pub const HEAD_CAP: u64 = 64 * 1024;
/// The cap of a request body. The server closes a connection with a larger `Content-Length`.
pub const BODY_CAP: usize = 16 << 20;
/// The server closes a connection when a read waits longer than this, so a silent client cannot hold a thread.
pub const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// Each response has this header, so a test can tell this server from another program on the same port.
pub const MARKER: &str = "X-Vernicia-Fake-Server";
/// The wait after an accept error (for example EMFILE), so the accept loop does not spin.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(50);
/// The interval at which a connection thread looks at the stop flag while a write blocks.
const STOP_POLL: Duration = Duration::from_millis(200);

/// A request as the server received it.
#[derive(Clone, Debug)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    /// The first header with this name. The name match ignores case.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// The `Host` header: the host that the client wanted to reach.
    pub fn host(&self) -> Option<&str> {
        self.header("host")
    }
}

#[derive(Clone, Debug)]
pub enum Body {
    Bytes(Vec<u8>),
    /// Bytes until the client closes the connection or the server stops. No `Content-Length`.
    Endless,
}

/// A scripted response. The server adds `Content-Length` to a `Bytes` body when the headers have none, and always
/// adds [`MARKER`] and `Connection: close`.
#[derive(Clone, Debug)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Body,
    /// The wait before the server sends the status line.
    pub delay: Duration,
}

impl Response {
    pub fn new(status: u16, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Body::Bytes(body.into()),
            delay: Duration::ZERO,
        }
    }

    pub fn ok(body: impl Into<Vec<u8>>) -> Self {
        Self::new(200, body)
    }

    /// A 302 to `location`, for example to another host.
    pub fn redirect(location: &str) -> Self {
        Self::new(302, "").header("Location", location)
    }

    /// A 200 with a body that never ends.
    pub fn endless() -> Self {
        Self {
            body: Body::Endless,
            ..Self::ok("")
        }
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn delay(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }
}

type Handler = dyn Fn(&Request) -> Response + Send + Sync;

/// The server. It stops when it is dropped.
pub struct FakeServer {
    addr: SocketAddr,
    log: Arc<Mutex<Vec<Request>>>,
    stop: Arc<AtomicBool>,
    accept: Option<JoinHandle<()>>,
}

impl FakeServer {
    /// Binds 127.0.0.1 on a free port. `handler` gives the response for each request.
    pub fn start(handler: impl Fn(&Request) -> Response + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind 127.0.0.1:0");
        let addr = listener.local_addr().unwrap();
        let log = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let handler: Arc<Handler> = Arc::new(handler);
        let (log2, stop2) = (log.clone(), stop.clone());
        let accept = std::thread::spawn(move || {
            for conn in listener.incoming() {
                if stop2.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(conn) = conn else {
                    std::thread::sleep(ACCEPT_BACKOFF);
                    continue;
                };
                let (log, stop, handler) = (log2.clone(), stop2.clone(), handler.clone());
                std::thread::spawn(move || serve(conn, &log, &stop, &*handler));
            }
        });
        Self {
            addr,
            log,
            stop,
            accept: Some(accept),
        }
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// `http://127.0.0.1:<port><path>`. `path` starts with `/`.
    pub fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    /// Each request so far, in the order of arrival.
    pub fn requests(&self) -> Vec<Request> {
        self.log.lock().unwrap().clone()
    }
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wakes the accept loop, which then sees the stop flag.
        let _ = TcpStream::connect(self.addr);
        if let Some(accept) = self.accept.take() {
            let _ = accept.join();
        }
    }
}

/// A panic of the handler ends only this thread. The client gets EOF.
fn serve(conn: TcpStream, log: &Mutex<Vec<Request>>, stop: &AtomicBool, handler: &Handler) {
    if conn.set_read_timeout(Some(READ_TIMEOUT)).is_err() {
        return;
    }
    let Some(req) = read_request(&conn) else {
        return;
    };
    log.lock().unwrap().push(req.clone());
    let resp = handler(&req);
    std::thread::sleep(resp.delay);
    let _ = write_response(conn, &resp, stop);
}

fn read_request(conn: &TcpStream) -> Option<Request> {
    let mut reader = BufReader::new(conn);
    let mut used = 0;
    // One line of the head, within the cap of the whole head.
    let mut line = move |reader: &mut BufReader<&TcpStream>| {
        let mut line = String::new();
        let n = reader.take(HEAD_CAP - used).read_line(&mut line).ok()?;
        used += n as u64;
        line.ends_with('\n').then_some(line)
    };
    let first = line(&mut reader)?;
    let mut parts = first.split_whitespace();
    let (method, path) = (parts.next()?.to_owned(), parts.next()?.to_owned());
    let mut headers = Vec::new();
    loop {
        let next = line(&mut reader)?;
        let next = next.trim_end();
        if next.is_empty() {
            break;
        }
        let (name, value) = next.split_once(':')?;
        headers.push((name.trim().to_owned(), value.trim().to_owned()));
    }
    let mut req = Request {
        method,
        path,
        headers,
        body: Vec::new(),
    };
    let len: usize = req
        .header("content-length")
        .map_or(Ok(0), str::parse)
        .ok()?;
    if len > BODY_CAP {
        return None;
    }
    req.body.resize(len, 0);
    reader.read_exact(&mut req.body).ok()?;
    Some(req)
}

fn write_response(mut conn: TcpStream, resp: &Response, stop: &AtomicBool) -> std::io::Result<()> {
    let reason = match resp.status {
        200 => "OK",
        302 => "Found",
        304 => "Not Modified",
        404 => "Not Found",
        _ => "Status",
    };
    let mut head = format!("HTTP/1.1 {} {reason}\r\n", resp.status);
    for (name, value) in &resp.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    let has_len = resp
        .headers
        .iter()
        .any(|(n, _)| n.eq_ignore_ascii_case("content-length"));
    if let (Body::Bytes(body), false) = (&resp.body, has_len) {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str(&format!("{MARKER}: 1\r\nConnection: close\r\n\r\n"));
    conn.write_all(head.as_bytes())?;
    match &resp.body {
        Body::Bytes(body) => conn.write_all(body),
        Body::Endless => {
            conn.set_write_timeout(Some(STOP_POLL))?;
            let chunk = [b'x'; 64 * 1024];
            while !stop.load(Ordering::SeqCst) {
                match conn.write(&chunk) {
                    Ok(_) => {}
                    Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        }
    }
}
