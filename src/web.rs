//! Local web GUI: one embedded page polling a small JSON API, served on 127.0.0.1 only.

use crate::{
    audio::{self, Capture},
    engine::{Engine, lock},
};
use anyhow::anyhow;
use serde::Serialize;
use std::{
    fs::File,
    io::{Cursor, Read},
    path::{Component, Path, PathBuf},
    sync::Arc,
    thread,
};
use tiny_http::{Header, Method, Request, Response, Server};

const INDEX: &str = include_str!("../assets/index.html");

/// Serves the GUI forever. Each request gets its own thread so a slow audio download
/// never stalls the status polling.
pub fn serve(engine: Arc<Engine>, capture: Arc<Capture>, port: u16) -> anyhow::Result<()> {
    let server = Server::http(("127.0.0.1", port)).map_err(|e| anyhow!("web GUI on port {port}: {e}"))?;
    log::info!("web GUI at http://127.0.0.1:{port}/");
    for req in server.incoming_requests() {
        let (engine, capture) = (Arc::clone(&engine), Arc::clone(&capture));
        thread::spawn(move || handle(req, &engine, &capture, port).unwrap_or_else(|e| log::debug!("web: {e}")));
    }
    Ok(())
}

fn handle(mut req: Request, engine: &Arc<Engine>, capture: &Capture, port: u16) -> std::io::Result<()> {
    let header = |name| req.headers().iter().find(|h| h.field.equiv(name)).map(|h| h.value.as_str());
    let post = *req.method() == Method::Post;
    // DNS rebinding guard, and custom-header CSRF guard (cross-site pages can't set it without a preflight).
    if !host_ok(header("Host"), port) || (post && header("X-Qsorder") != Some("1")) {
        return req.respond(Response::empty(403));
    }
    let path = req.url().split('?').next().unwrap_or_default().to_owned();
    match (post, path.as_str()) {
        (false, "/") => req.respond(typed(Response::from_string(INDEX), "text/html; charset=utf-8")),
        (false, "/api/status") => {
            let level_db = {
                let ring = lock(&engine.ring);
                ring.level(ring.rate() as u64 / 10)
            };
            let device = lock(&capture.device).clone();
            let events = engine.events();
            req.respond(json(
                serde_json::json!({ "device": device, "level_db": level_db, "config": engine.cfg, "events": events }),
            ))
        }
        (false, "/api/inputs") => req.respond(json(audio::inputs())),
        (true, "/api/record") => {
            engine.record_now();
            req.respond(Response::empty(204))
        }
        (true, "/api/device") => {
            let mut body = String::new();
            req.as_reader().take(256).read_to_string(&mut body)?;
            let sel = Some(body.trim().to_owned()).filter(|s| !s.is_empty());
            capture.tx.send(audio::Msg::Select(sel)).ok();
            req.respond(Response::empty(204))
        }
        (false, p) if p.starts_with("/files/") => {
            match safe_path(&decode(&p["/files/".len()..])).and_then(|rel| File::open(engine.cfg.dir.join(rel)).ok()) {
                Some(f) => req.respond(typed(Response::from_file(f), "audio/mpeg")),
                None => req.respond(Response::empty(404)),
            }
        }
        _ => req.respond(Response::empty(404)),
    }
}

fn typed<R: Read>(resp: Response<R>, mime: &str) -> Response<R> {
    resp.with_header(Header::from_bytes("Content-Type", mime).expect("valid header"))
}

fn json(v: impl Serialize) -> Response<Cursor<Vec<u8>>> {
    typed(Response::from_data(serde_json::to_vec(&v).unwrap_or_default()), "application/json")
}

fn host_ok(host: Option<&str>, port: u16) -> bool {
    host.is_some_and(|h| ["127.0.0.1", "localhost"].iter().any(|n| h.eq_ignore_ascii_case(&format!("{n}:{port}"))))
}

/// Accepts only relative `.mp3` paths made of plain names (no `..`, root or drive prefix).
fn safe_path(p: &str) -> Option<PathBuf> {
    let path = Path::new(p);
    let plain = path.components().all(|c| matches!(c, Component::Normal(_)));
    let mp3 = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("mp3"));
    (plain && mp3).then(|| path.to_path_buf())
}

/// Decodes `%XX` escapes; malformed escapes are kept as-is.
fn decode(s: &str) -> String {
    let (b, mut out, mut i) = (s.as_bytes(), Vec::with_capacity(s.len()), 0);
    while i < b.len() {
        let hex = b.get(i + 1..i + 3).filter(|h| h.iter().all(u8::is_ascii_hexdigit));
        match (b[i], hex) {
            (b'%', Some(h)) => {
                out.push(u8::from_str_radix(std::str::from_utf8(h).unwrap(), 16).unwrap());
                i += 3;
            }
            (c, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_stay_inside_the_output_dir() {
        assert_eq!(safe_path("AUDIO_2026/a b.mp3"), Some(PathBuf::from("AUDIO_2026/a b.mp3")));
        for bad in ["", "../x.mp3", "a/../../x.mp3", "/etc/x.mp3", "./x.mp3", "a/notes.txt", "a"] {
            assert_eq!(safe_path(bad), None, "{bad}");
        }
        #[cfg(windows)]
        for bad in [r"C:\x.mp3", r"C:x.mp3", r"..\x.mp3", r"\\srv\share\x.mp3"] {
            assert_eq!(safe_path(bad), None, "{bad}");
        }
    }

    #[test]
    fn percent_decoding() {
        assert_eq!(decode("K3IT%20de%2FW1AW.mp3"), "K3IT de/W1AW.mp3");
        assert_eq!(decode("%C3%A9%2e%2E"), "é..");
        assert_eq!(decode("100%%zz%4%+1"), "100%%zz%4%+1");
    }

    #[test]
    fn host_check() {
        assert!(host_ok(Some("127.0.0.1:8000"), 8000));
        assert!(host_ok(Some("localhost:8000"), 8000));
        for bad in [Some("localhost:8001"), Some("evil.example:8000"), Some("127.0.0.1"), None] {
            assert!(!host_ok(bad, 8000), "{bad:?}");
        }
    }
}
