//! The GUI's web server: HTTP/1.1 with a thread per connection, within fixed limits. Other
//! computers may reach it, so nothing they send can use up the recorder's threads or memory, or
//! take the connections that this computer's own GUI needs.

use serde::Serialize;
use std::{
    borrow::Cow,
    fs::File,
    io::{self, ErrorKind, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

/// Connections at once: this many from here, and as many from other computers.
const MAX_CONNECTIONS: usize = if cfg!(test) { 5 } else { 100 };
/// Longest request, without its body. Browsers send the cookies of all local pages along.
const MAX_HEAD: usize = 64 * 1024;
const MAX_HEADERS: usize = 100;
const MAX_BODY: usize = 64 * 1024;
/// A request must be complete this long after it began.
const REQUEST_TIME: Duration = Duration::from_millis(if cfg!(test) { 400 } else { 15_000 });
/// A connection is closed when it is not used for this long,
const IDLE: Duration = Duration::from_secs(60);
/// or when the other side takes nothing for this long.
const WRITE_TIME: Duration = Duration::from_secs(30);

pub struct Request {
    pub post: bool,
    /// Wants the headers of the reply only.
    head: bool,
    /// Path and query.
    pub url: String,
    headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    peer: SocketAddr,
    /// The last request on its connection.
    last: bool,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    /// Whether it comes from another computer. A proxy or tunnel on this computer (forwarding
    /// headers) relays other computers.
    pub fn remote(&self) -> bool {
        let forwarded = ["X-Forwarded-For", "Forwarded", "X-Real-IP"].iter().any(|h| self.header(h).is_some());
        forwarded || !self.peer.ip().is_loopback()
    }
}

/// Writes the body of a reply until it ends, and with it the connection.
type Stream = Box<dyn FnOnce(&mut TcpStream) -> io::Result<()>>;

enum Body {
    Bytes(Cow<'static, [u8]>),
    /// This many bytes from where the file is.
    File(File, u64),
    Stream(Stream),
}

pub struct Reply {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: Body,
}

impl Reply {
    fn new(status: u16, body: Body) -> Self {
        Self { status, headers: Vec::new(), body }
    }

    pub fn empty(status: u16) -> Self {
        Self::new(status, Body::Bytes(Cow::Borrowed(b"")))
    }

    /// A plain text, for people to read.
    pub fn text(status: u16, text: impl Into<String>) -> Self {
        let body = Body::Bytes(Cow::Owned(text.into().into_bytes()));
        Self::new(status, body).header("Content-Type", "text/plain; charset=utf-8")
    }

    /// Something the browser must not keep.
    fn typed(mime: &str, body: Body) -> Self {
        Self::new(200, body).header("Content-Type", mime).header("Cache-Control", "no-store")
    }

    pub fn data(mime: &str, bytes: impl Into<Cow<'static, [u8]>>) -> Self {
        Self::typed(mime, Body::Bytes(bytes.into()))
    }

    pub fn json(v: &impl Serialize) -> Self {
        Self::data("application/json", serde_json::to_vec(v).unwrap_or_default())
    }

    /// The next `len` bytes of `file`.
    pub fn file(mime: &str, file: File, len: u64) -> Self {
        Self::typed(mime, Body::File(file, len))
    }

    pub fn stream(mime: &str, f: impl FnOnce(&mut TcpStream) -> io::Result<()> + 'static) -> Self {
        Self::typed(mime, Body::Stream(Box::new(f)))
    }

    pub fn status(self, status: u16) -> Self {
        Self { status, ..self }
    }

    pub fn header(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.headers.push((name, value.into()));
        self
    }
}

/// Answers requests forever.
pub fn serve(listener: &TcpListener, handle: impl Fn(Request) -> Reply + Send + Sync + 'static) -> ! {
    let handle = Arc::new(handle);
    let counts = Arc::new([AtomicUsize::new(0), AtomicUsize::new(0)]);
    loop {
        let (stream, peer) = match listener.accept() {
            Ok(accepted) => accepted,
            Err(e) => {
                log::debug!("web: {e}");
                // The visitor left again, or this process has too many files open for now.
                if !matches!(e.kind(), ErrorKind::ConnectionAborted | ErrorKind::ConnectionReset) {
                    thread::sleep(Duration::from_millis(100));
                }
                continue;
            }
        };
        let Some(place) = Place::take(&counts, !peer.ip().is_loopback()) else {
            // Into the empty buffer of a new connection, so without waiting.
            stream.set_nonblocking(true).ok();
            (&stream)
                .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .ok();
            continue;
        };
        let handle = Arc::clone(&handle);
        let started = thread::Builder::new().name("web".into()).spawn(move || {
            let conn = Connection { stream, peer, place, buf: Vec::new() };
            conn.run(&*handle).unwrap_or_else(|e| log::debug!("web: {peer}: {e}"));
        });
        if let Err(e) = started {
            log::debug!("web: no thread: {e}");
            thread::sleep(Duration::from_millis(100));
        }
    }
}

/// A connection's place among `MAX_CONNECTIONS`, given back when dropped.
struct Place {
    /// From this computer, and from others.
    counts: Arc<[AtomicUsize; 2]>,
    remote: bool,
}

impl Place {
    fn take(counts: &Arc<[AtomicUsize; 2]>, remote: bool) -> Option<Self> {
        let place = Self { counts: Arc::clone(counts), remote };
        let taken = counts[remote as usize].fetch_add(1, Ordering::SeqCst);
        (taken < MAX_CONNECTIONS).then_some(place)
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        self.counts[self.remote as usize].fetch_sub(1, Ordering::SeqCst);
    }
}

/// Why there is no request.
enum NoRequest {
    /// None came.
    Closed,
    /// The connection ended in the middle of one, or it took too long.
    Broken(io::Error),
    /// The request is refused, with this status.
    Bad(u16),
}

impl From<io::Error> for NoRequest {
    fn from(e: io::Error) -> Self {
        NoRequest::Broken(e)
    }
}

struct Connection {
    stream: TcpStream,
    peer: SocketAddr,
    place: Place,
    /// Received, but not used yet.
    buf: Vec<u8>,
}

impl Connection {
    fn run(mut self, handle: &dyn Fn(Request) -> Reply) -> io::Result<()> {
        self.stream.set_nodelay(true)?;
        self.stream.set_write_timeout(Some(WRITE_TIME))?;
        let mut wait = REQUEST_TIME;
        loop {
            let req = match self.request(wait) {
                Ok(req) => req,
                Err(NoRequest::Closed) => return Ok(()),
                Err(NoRequest::Broken(e)) => return Err(e),
                Err(NoRequest::Bad(status)) => {
                    self.reply(Reply::empty(status), false, true)?;
                    return self.discard();
                }
            };
            // Visitors who come through a proxy on this computer count as such.
            if req.remote() && !self.place.remote {
                match Place::take(&self.place.counts, true) {
                    Some(place) => self.place = place,
                    None => return self.reply(Reply::empty(503), false, true),
                }
            }
            let (head, last) = (req.head, req.last);
            let reply = handle(req);
            // A visitor who may not come in keeps no connection.
            let last = last || reply.status >= 400 || matches!(reply.body, Body::Stream(_));
            self.reply(reply, head, last)?;
            if last {
                return Ok(());
            }
            wait = IDLE;
        }
    }

    /// The next request, if it begins within `wait`.
    fn request(&mut self, wait: Duration) -> Result<Request, NoRequest> {
        if self.buf.is_empty() && self.receive(Instant::now() + wait).is_err() {
            return Err(NoRequest::Closed);
        }
        let until = Instant::now() + REQUEST_TIME;
        let mut seen = 0;
        let end = loop {
            if let Some(i) = self.buf[seen..].windows(4).position(|w| w == b"\r\n\r\n") {
                break seen + i + 4;
            }
            if self.buf.len() > MAX_HEAD {
                return Err(NoRequest::Bad(431));
            }
            seen = self.buf.len().saturating_sub(3);
            self.receive(until)?;
        };
        let mut req = parse(&self.buf[..end], self.peer).map_err(NoRequest::Bad)?;
        self.buf.drain(..end);

        if req.header("Transfer-Encoding").is_some() {
            return Err(NoRequest::Bad(411));
        }
        let mut lengths = req.headers.iter().filter(|(n, _)| n.eq_ignore_ascii_case("Content-Length"));
        let len = match (lengths.next(), lengths.next()) {
            (None, _) => 0,
            (Some((_, n)), None) => n.trim().parse::<usize>().map_err(|_| NoRequest::Bad(400))?,
            _ => return Err(NoRequest::Bad(400)),
        };
        if len > MAX_BODY {
            return Err(NoRequest::Bad(413));
        }
        if self.buf.len() < len && req.header("Expect").is_some_and(|e| e.eq_ignore_ascii_case("100-continue")) {
            self.stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
        }
        while self.buf.len() < len {
            self.receive(until)?;
        }
        req.body = self.buf.drain(..len).collect();
        Ok(req)
    }

    /// Waits for more bytes, no longer than `until`.
    fn receive(&mut self, until: Instant) -> io::Result<()> {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(ErrorKind::TimedOut.into());
        }
        self.stream.set_read_timeout(Some(left))?;
        let mut chunk = [0; 8192];
        let n = self.stream.read(&mut chunk)?;
        if n == 0 {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        self.buf.extend_from_slice(&chunk[..n]);
        Ok(())
    }

    fn reply(&mut self, reply: Reply, head_only: bool, last: bool) -> io::Result<()> {
        let Reply { status, headers, body } = reply;
        let mut out = format!("HTTP/1.1 {status} {}\r\n", reason(status));
        let len = match &body {
            Body::Bytes(b) => Some(b.len() as u64),
            Body::File(_, len) => Some(*len),
            Body::Stream(_) => None,
        };
        for (name, value) in &headers {
            out += &format!("{name}: {}\r\n", value.replace(['\r', '\n'], " "));
        }
        if let Some(len) = len.filter(|_| status != 204) {
            out += &format!("Content-Length: {len}\r\n");
        }
        out += if last { "Connection: close\r\n\r\n" } else { "\r\n" };
        let mut out = out.into_bytes();
        match body {
            _ if head_only => self.stream.write_all(&out),
            Body::Bytes(b) => {
                out.extend_from_slice(&b);
                self.stream.write_all(&out)
            }
            Body::File(file, len) => {
                self.stream.write_all(&out)?;
                let sent = io::copy(&mut file.take(len), &mut self.stream)?;
                // A file that got shorter meanwhile: only the end of the connection can tell.
                if sent < len { Err(ErrorKind::UnexpectedEof.into()) } else { Ok(()) }
            }
            Body::Stream(f) => {
                self.stream.write_all(&out)?;
                f(&mut self.stream)
            }
        }
    }

    /// Reads what is still coming, for a moment: closing a connection with unread data would
    /// take the reply back.
    fn discard(mut self) -> io::Result<()> {
        self.stream.shutdown(std::net::Shutdown::Write)?;
        let until = Instant::now() + Duration::from_secs(1);
        while self.receive(until).is_ok() {
            self.buf.clear();
        }
        Ok(())
    }
}

/// The request line and the headers, or the status to refuse them with.
fn parse(head: &[u8], peer: SocketAddr) -> Result<Request, u16> {
    let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut r = httparse::Request::new(&mut headers);
    match r.parse(head) {
        Ok(httparse::Status::Complete(_)) => {}
        Err(httparse::Error::TooManyHeaders) => return Err(431),
        _ => return Err(400),
    }
    let method = r.method.unwrap_or_default();
    if !["GET", "HEAD", "POST"].contains(&method) {
        return Err(405);
    }
    let text = |v: &[u8]| String::from_utf8_lossy(v).into_owned();
    let mut req = Request {
        post: method == "POST",
        head: method == "HEAD",
        url: r.path.unwrap_or_default().to_owned(),
        headers: r.headers.iter().map(|h| (h.name.to_owned(), text(h.value))).collect(),
        body: Vec::new(),
        peer,
        last: r.version != Some(1), // HTTP/1.0
    };
    req.last |= req.header("Connection").is_some_and(|c| c.to_ascii_lowercase().contains("close"));
    Ok(req)
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        206 => "Partial Content",
        303 => "See Other",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        411 => "Length Required",
        413 => "Content Too Large",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A server that echoes the path and the body.
    fn start() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            serve(&listener, |req| match req.url.as_str() {
                "/no" => Reply::empty(403),
                "/stream" => Reply::stream("audio/webm", |out| out.write_all(b"one two")),
                "/panic" => panic!("on purpose"),
                url => Reply::text(200, format!("{url} {}", String::from_utf8_lossy(&req.body))),
            })
        });
        addr
    }

    fn open(addr: SocketAddr) -> TcpStream {
        let s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s
    }

    /// Reads one reply: the headers, and as much body as they say.
    fn reply(s: &mut TcpStream) -> String {
        let mut got = Vec::new();
        let mut byte = [0];
        while !got.ends_with(b"\r\n\r\n") {
            s.read_exact(&mut byte).unwrap();
            got.push(byte[0]);
        }
        let head = String::from_utf8(got).unwrap();
        let len = head.lines().find_map(|l| l.strip_prefix("Content-Length: ")).map_or(0, |n| n.parse().unwrap());
        let mut body = vec![0; len];
        s.read_exact(&mut body).unwrap();
        head + std::str::from_utf8(&body).unwrap()
    }

    /// Sends `request` on a connection of its own and reads all of the answer.
    fn ask(addr: SocketAddr, request: impl AsRef<[u8]>) -> String {
        let mut s = open(addr);
        s.write_all(request.as_ref()).unwrap();
        let mut got = String::new();
        s.read_to_string(&mut got).ok();
        got
    }

    #[test]
    fn answers_several_requests_on_one_connection() {
        let mut s = open(start());
        // The second one arrives with the first, the third in pieces.
        s.write_all(b"GET /a HTTP/1.1\r\nHost: x\r\n\r\nPOST /b HTTP/1.1\r\nContent-Length: 5\r\n\r\nhello").unwrap();
        assert!(reply(&mut s).ends_with("Content-Length: 3\r\n\r\n/a "));
        assert!(reply(&mut s).ends_with("\r\n\r\n/b hello"));
        for part in ["POST /c HTTP", "/1.1\r\nContent-Le", "ngth: 4\r\n\r", "\nda", "ta"] {
            s.write_all(part.as_bytes()).unwrap();
            thread::sleep(Duration::from_millis(5));
        }
        assert!(reply(&mut s).ends_with("\r\n\r\n/c data"));
        s.write_all(b"POST /d HTTP/1.1\r\nExpect: 100-continue\r\nContent-Length: 2\r\n\r\n").unwrap();
        assert_eq!(reply(&mut s), "HTTP/1.1 100 Continue\r\n\r\n");
        s.write_all(b"ok").unwrap();
        assert!(reply(&mut s).ends_with("/d ok"));
        s.write_all(b"GET /e HTTP/1.1\r\nConnection: close\r\n\r\n").unwrap();
        assert!(reply(&mut s).contains("Connection: close"));
        assert_eq!(s.read(&mut [0]).unwrap(), 0, "closed");
    }

    #[test]
    fn headers_only_and_streams() {
        let addr = start();
        let got = ask(addr, "HEAD /a HTTP/1.1\r\nConnection: close\r\n\r\n");
        assert!(got.starts_with("HTTP/1.1 200 OK\r\n") && got.contains("Content-Length: 3\r\n"), "{got}");
        assert!(got.ends_with("\r\n\r\n"), "{got}");
        let got = ask(addr, "GET /stream HTTP/1.1\r\n\r\n");
        assert!(got.ends_with("\r\n\r\none two") && !got.contains("Content-Length"), "{got}");
    }

    #[test]
    fn refuses_what_it_does_not_understand() {
        let addr = start();
        for (request, status) in [
            ("nonsense\r\n\r\n".to_owned(), 400),
            ("DELETE /a HTTP/1.1\r\n\r\n".into(), 405),
            ("POST /a HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n1\r\nx\r\n0\r\n\r\n".into(), 411),
            ("POST /a HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\nxx".into(), 400),
            ("POST /a HTTP/1.1\r\nContent-Length: -1\r\n\r\n".into(), 400),
            (format!("POST /a HTTP/1.1\r\nContent-Length: 100000\r\n\r\n{}", "x".repeat(100_000)), 413),
            (format!("GET /a HTTP/1.1\r\n{}\r\n", "A: b\r\n".repeat(200)), 431),
            (format!("GET /a HTTP/1.1\r\nCookie: {}", "x".repeat(100_000)), 431),
            ("GET /no HTTP/1.1\r\n\r\n".into(), 403),
        ] {
            let got = ask(addr, &request);
            assert!(got.starts_with(&format!("HTTP/1.1 {status} ")), "{status}: {got}");
        }
    }

    #[test]
    fn a_slow_visitor_is_dropped() {
        let addr = start();
        let t = Instant::now();
        // Nothing at all, and a request that never ends.
        assert_eq!(ask(addr, ""), "");
        let mut s = open(addr);
        let mut sent = 0;
        while s.write_all(b"GET").is_ok() {
            sent += 1;
            thread::sleep(Duration::from_millis(20));
            assert!(sent < 200, "still open");
        }
        assert!(t.elapsed() < REQUEST_TIME * 6, "{:?}", t.elapsed());
    }

    #[test]
    fn visitors_cannot_lock_out_this_computer() {
        let addr = start();
        let visit = || {
            let mut s = open(addr);
            s.write_all(b"GET /a HTTP/1.1\r\nX-Forwarded-For: 192.0.2.7\r\n\r\n").unwrap();
            (reply(&mut s), s)
        };
        let visitors: Vec<_> = (0..MAX_CONNECTIONS).map(|_| visit()).collect();
        assert!(visitors.iter().all(|(r, _)| r.starts_with("HTTP/1.1 200")));
        assert!(visit().0.starts_with("HTTP/1.1 503"), "one too many");
        assert!(ask(addr, "GET /a HTTP/1.1\r\nConnection: close\r\n\r\n").starts_with("HTTP/1.1 200"));
        drop(visitors);
        let until = Instant::now() + Duration::from_secs(5);
        while !visit().0.starts_with("HTTP/1.1 200") {
            assert!(Instant::now() < until, "the places are not free again");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_crashed_reply_takes_nothing_else_down() {
        let addr = start();
        for _ in 0..MAX_CONNECTIONS * 2 {
            assert_eq!(ask(addr, "GET /panic HTTP/1.1\r\n\r\n"), "");
        }
        let until = Instant::now() + Duration::from_secs(5);
        while !ask(addr, "GET /a HTTP/1.1\r\nConnection: close\r\n\r\n").starts_with("HTTP/1.1 200") {
            assert!(Instant::now() < until);
        }
    }
}
