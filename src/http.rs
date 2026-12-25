//! The GUI's web server: axum on hyper, within limits. Other computers may reach it, so nothing
//! they send can use up the recorder's threads or memory, or take the connections that this
//! computer's own GUI needs.

use axum::{
    Extension, Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, FromRequest},
    http::{HeaderValue, Request, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
    serve::Listener,
};
use hyper::server::conn::http1;
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    service::TowerToHyperService,
};
use std::{
    io::{self, Write},
    net::{SocketAddr, TcpListener},
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    runtime::{self, Handle},
    sync::{OwnedSemaphorePermit, Semaphore},
    task, time,
};
use tokio_io_timeout::TimeoutStream;
use tokio_util::io::{ReaderStream, SyncIoBridge};
use tower::ServiceExt;
use tower_http::services::ServeFile;

/// Connections at once: this many from here, and as many from other computers.
const MAX_CONNECTIONS: usize = if cfg!(test) { 5 } else { 100 };
/// Longest request, without its body. Browsers send the cookies of all local pages along.
const MAX_HEAD: usize = 64 * 1024;
const MAX_BODY: usize = 64 * 1024;
/// A request's headers must be complete this long after the last reply, and its body this long
/// after them.
const REQUEST_TIME: Duration = Duration::from_millis(if cfg!(test) { 400 } else { 15_000 });
/// A connection is closed when the other side takes nothing for this long.
const WRITE_TIME: Duration = Duration::from_secs(30);

/// Free places for connections from this computer, and from others.
type Places = [Arc<Semaphore>; 2];

/// The other end of a connection.
struct Visitor {
    remote: bool,
    places: Places,
    /// The place it holds, and whether that is one for other computers.
    place: Mutex<(bool, OwnedSemaphorePermit)>,
}

impl Visitor {
    /// `None` if there is no place left.
    fn new(peer: SocketAddr, places: &Places) -> Option<Self> {
        let remote = !peer.ip().is_loopback();
        let place = Arc::clone(&places[remote as usize]).try_acquire_owned().ok()?;
        Some(Self { remote, places: places.clone(), place: Mutex::new((remote, place)) })
    }

    /// Takes a place for other computers instead, for a visitor who comes through a proxy on
    /// this one. False if there is none left.
    fn move_to_remote(&self) -> bool {
        let mut place = self.place.lock().unwrap_or_else(|e| e.into_inner());
        if !place.0 {
            let Ok(other) = Arc::clone(&self.places[1]).try_acquire_owned() else { return false };
            *place = (true, other);
        }
        true
    }
}

/// Answers requests forever. `handle` gets each request and whether it comes from another
/// computer. It runs on a thread where it may take its time.
pub fn serve<H>(listener: &TcpListener, handle: H) -> !
where
    H: Fn(Request<Bytes>, bool) -> Response + Send + Sync + 'static,
{
    // If this panics, `crash::keep_running` starts the server again.
    let runtime = runtime::Builder::new_current_thread().enable_all().build().expect("no web server");
    runtime.block_on(async {
        let listener = listener.try_clone().and_then(|l| {
            l.set_nonblocking(true)?; // on the copy: on Windows, it does not take this over
            tokio::net::TcpListener::from_std(l)
        });
        accept(listener.expect("no web server"), Arc::new(handle)).await
    })
}

async fn accept<H>(mut listener: tokio::net::TcpListener, handle: Arc<H>) -> !
where
    H: Fn(Request<Bytes>, bool) -> Response + Send + Sync + 'static,
{
    let any = get(answer::<H>).post(answer::<H>);
    let app = Router::new()
        .route("/", any.clone())
        .route("/{*path}", any)
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .layer(Extension(handle));
    let mut http = http1::Builder::new();
    http.timer(TokioTimer::new()).header_read_timeout(REQUEST_TIME).max_buf_size(MAX_HEAD);
    let places: Places = std::array::from_fn(|_| Arc::new(Semaphore::new(MAX_CONNECTIONS)));
    loop {
        // axum's: after an error, such as too many open files, it tries again.
        let (stream, peer) = Listener::accept(&mut listener).await;
        let Some(visitor) = Visitor::new(peer, &places) else {
            // Into the empty buffer of a new connection, so without waiting.
            let full = b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            stream.writable().await.and_then(|()| stream.try_write(full)).ok();
            continue;
        };
        stream.set_nodelay(true).ok();
        let mut stream = TimeoutStream::new(stream);
        stream.set_write_timeout(Some(WRITE_TIME));
        let app = app.clone().layer(Extension(Arc::new(visitor)));
        let conn = http.serve_connection(TokioIo::new(Box::pin(stream)), TowerToHyperService::new(app));
        task::spawn(async move { conn.await.unwrap_or_else(|e| log::debug!("web: {peer}: {e}")) });
    }
}

async fn answer<H>(
    Extension(handle): Extension<Arc<H>>,
    Extension(visitor): Extension<Arc<Visitor>>,
    req: Request<Body>,
) -> Response
where
    H: Fn(Request<Bytes>, bool) -> Response + Send + Sync + 'static,
{
    // A proxy or tunnel on this computer (forwarding headers) relays other computers.
    let forwarded = ["X-Forwarded-For", "Forwarded", "X-Real-IP"].iter().any(|h| req.headers().contains_key(*h));
    let remote = forwarded || visitor.remote;
    let mut reply = if remote && !visitor.move_to_remote() {
        StatusCode::SERVICE_UNAVAILABLE.into_response()
    } else {
        let (parts, body) = req.into_parts();
        let body = Bytes::from_request(Request::from_parts(parts.clone(), body), &());
        match time::timeout(REQUEST_TIME, body).await {
            Err(_) => StatusCode::REQUEST_TIMEOUT.into_response(),
            Ok(Err(refused)) => refused.into_response(),
            Ok(Ok(body)) => task::spawn_blocking(move || handle(Request::from_parts(parts, body), remote))
                .await
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        }
    };
    // Nothing here is for the browser to keep.
    reply.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if reply.status().is_client_error() || reply.status().is_server_error() {
        // A visitor who may not come in keeps no connection.
        reply.headers_mut().insert(header::CONNECTION, HeaderValue::from_static("close"));
    }
    reply
}

/// A file, or the part of it that the request asks for. Only for use in `serve`'s `handle`.
pub fn file(req: &Request<Bytes>, mime: &'static str, path: &Path) -> Response {
    let mut ask = Request::new(Body::empty());
    *ask.method_mut() = req.method().clone();
    *ask.headers_mut() = req.headers().clone();
    let file = ServeFile::new_with_mime(path, &mime.parse().expect("a MIME type"));
    Handle::current().block_on(file.oneshot(ask)).into_response()
}

/// What `f` writes, sent at once, until `f` returns or the visitor leaves (writing then fails).
/// Only for use in `serve`'s `handle`.
pub fn stream(mime: &'static str, f: impl FnOnce(&mut dyn Write) -> io::Result<()> + Send + 'static) -> Response {
    let (ours, theirs) = tokio::io::duplex(1024);
    task::spawn_blocking(move || f(&mut SyncIoBridge::new(ours)));
    ([(header::CONTENT_TYPE, mime)], Body::from_stream(ReaderStream::new(theirs))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::Read,
        net::TcpStream,
        sync::atomic::{AtomicUsize, Ordering},
        thread,
        time::Instant,
    };

    static ENDED: AtomicUsize = AtomicUsize::new(0);

    /// A server that echoes the path and the body.
    fn start() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            serve(&listener, |req, _| match req.uri().path() {
                "/no" => StatusCode::FORBIDDEN.into_response(),
                "/stream" => stream("audio/webm", |out| out.write_all(b"one two")),
                "/endless" => stream("audio/webm", |out| {
                    while out.write_all(b"more").is_ok() {
                        thread::sleep(Duration::from_millis(5));
                    }
                    ENDED.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }),
                "/panic" => panic!("on purpose"),
                path => format!("{path} {}", String::from_utf8_lossy(req.body())).into_response(),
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
        let len = head.lines().find_map(|l| l.strip_prefix("content-length: ")).map_or(0, |n| n.parse().unwrap());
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
        assert!(reply(&mut s).ends_with("\r\n\r\n/a "));
        assert!(reply(&mut s).ends_with("\r\n\r\n/b hello"));
        for part in ["POST /c HTTP", "/1.1\r\nContent-Le", "ngth: 4\r\n\r", "\nda", "ta"] {
            s.write_all(part.as_bytes()).unwrap();
            thread::sleep(Duration::from_millis(5));
        }
        assert!(reply(&mut s).ends_with("\r\n\r\n/c data"));
        s.write_all(b"POST /d HTTP/1.1\r\nExpect: 100-continue\r\nContent-Length: 2\r\n\r\n").unwrap();
        assert!(reply(&mut s).starts_with("HTTP/1.1 100 "));
        s.write_all(b"ok").unwrap();
        assert!(reply(&mut s).ends_with("/d ok"));
        s.write_all(b"GET /e HTTP/1.1\r\nConnection: close\r\n\r\n").unwrap();
        assert!(reply(&mut s).contains("\r\nconnection: close\r\n"));
        assert_eq!(s.read(&mut [0]).unwrap(), 0, "closed");
    }

    #[test]
    fn headers_only_and_streams() {
        let addr = start();
        let got = ask(addr, "HEAD /a HTTP/1.1\r\nConnection: close\r\n\r\n");
        assert!(got.starts_with("HTTP/1.1 200 OK\r\n") && got.contains("content-length: 3\r\n"), "{got}");
        assert!(got.ends_with("\r\n\r\n"), "{got}");
        let got = ask(addr, "GET /stream HTTP/1.1\r\nConnection: close\r\n\r\n");
        assert!(got.contains("one two") && got.ends_with("\r\n0\r\n\r\n"), "{got}");
    }

    #[test]
    fn a_stream_ends_when_the_listener_leaves() {
        let mut s = open(start());
        s.write_all(b"GET /endless HTTP/1.1\r\n\r\n").unwrap();
        reply(&mut s);
        assert_eq!(ENDED.load(Ordering::SeqCst), 0);
        drop(s);
        let until = Instant::now() + Duration::from_secs(5);
        while ENDED.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < until, "still streaming");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn refuses_what_it_does_not_understand() {
        let addr = start();
        for (request, status) in [
            ("nonsense\r\n\r\n".to_owned(), 400),
            ("DELETE /a HTTP/1.1\r\n\r\n".into(), 405),
            (format!("POST /a HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n186a0\r\n{}", "x".repeat(100_000)), 413),
            ("POST /a HTTP/1.1\r\nContent-Length: 5\r\n\r\nhalf".into(), 408),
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
            assert!(ask(addr, "GET /panic HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 500 "));
        }
        let until = Instant::now() + Duration::from_secs(5);
        while !ask(addr, "GET /a HTTP/1.1\r\nConnection: close\r\n\r\n").starts_with("HTTP/1.1 200") {
            assert!(Instant::now() < until);
        }
    }
}
