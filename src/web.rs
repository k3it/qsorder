//! Local web GUI: one embedded page polling a small API, served on 127.0.0.1, or
//! on every interface with `gui_lan`. Other computers can then look and listen but change nothing.

use crate::{
    audio::{self, Capture, Msg},
    config::{Config, Store},
    engine::{Engine, lock},
    ring::Frame,
    waterfall,
};
use serde::Serialize;
use serde_json::json;
use std::{
    fs::File,
    io::{Cursor, Read, Seek, SeekFrom},
    net::{IpAddr, UdpSocket},
    path::Path,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{SystemTime, UNIX_EPOCH},
};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

const INDEX: &str = include_str!("../assets/index.html");
const ICON: &[u8] = include_bytes!("../qsorder.ico");
const MARK: &[u8] = include_bytes!("../qsorder-mark.png");

/// Set in the environment of a process started by the GUI's Restart button.
pub const RESTARTED: &str = "QSORDER_RESTARTED";

pub struct Gui {
    pub engine: Arc<Engine>,
    pub capture: Capture,
    pub store: Store,
    /// Settings at startup, to tell which changes still need a restart.
    started: Config,
    /// Tells the page that it is talking to a new process.
    boot: u64,
    restarting: AtomicBool,
    exiting: AtomicBool,
    /// One settings change at a time, so the running settings always match the saved ones.
    saving: Mutex<()>,
    /// This computer's name, shown to remote visitors.
    host: Option<String>,
    /// With `gui_lan`, the address other computers use (if this computer has one).
    lan_url: OnceLock<Option<String>>,
}

impl Gui {
    pub fn new(engine: Arc<Engine>, capture: Capture, store: Store) -> Arc<Self> {
        let boot = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
        let started = engine.cfg();
        let (restarting, exiting, saving) = (AtomicBool::new(false), AtomicBool::new(false), Mutex::new(()));
        Arc::new(Self {
            engine,
            capture,
            store,
            started,
            boot,
            restarting,
            exiting,
            saving,
            host: computer_name(),
            lan_url: OnceLock::new(),
        })
    }

    /// Serves forever. Each request gets its own thread so a slow audio download never stalls
    /// the polling.
    pub fn serve(self: &Arc<Self>, server: Server) {
        let port = server.server_addr().to_ip().map_or(0, |a| a.port());
        let lan = self.started.gui_lan.then(lan_ip).flatten();
        self.lan_url.set(lan.map(|ip| format!("http://{ip}:{port}/"))).ok();
        for req in server.incoming_requests() {
            let me = Arc::clone(self);
            thread::spawn(move || me.handle(req, port).unwrap_or_else(|e| log::debug!("web: {e}")));
        }
    }

    fn handle(self: &Arc<Self>, mut req: Request, port: u16) -> std::io::Result<()> {
        let post = *req.method() == Method::Post;
        // DNS rebinding guard, and custom-header CSRF guard (cross-site pages can't set it without a preflight).
        if !host_ok(header(&req, "Host"), port, self.started.gui_lan)
            || (post && header(&req, "X-Qsorder") != Some("1"))
        {
            return req.respond(Response::empty(403));
        }
        // There is no password, so every action (all of them are POSTs) is for this computer only.
        let remote = !req.remote_addr().is_some_and(|a| a.ip().is_loopback());
        if remote && post {
            return req.respond(Response::from_string("only possible on the recording computer").with_status_code(403));
        }
        let url = req.url().to_owned();
        let (path, query) = url.split_once('?').unwrap_or((&url, ""));
        let param = |name| query.split('&').filter_map(|p| p.split_once('=')).find(|(k, _)| *k == name).map(|(_, v)| v);
        let number = |name| param(name).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        match (post, path) {
            (false, "/") => req.respond(typed(Response::from_string(INDEX), "text/html; charset=utf-8")),
            (false, "/favicon.ico") => req.respond(typed(Response::from_data(ICON), "image/x-icon")),
            (false, "/qsorder-mark.png") => req.respond(typed(Response::from_data(MARK), "image/png")),
            (false, "/api/status") => {
                let level_db = {
                    let ring = lock(&self.engine.ring);
                    ring.level(ring.rate() as u64 / 10)
                };
                req.respond(json_response(&json!({
                    "boot": self.boot,
                    "version": env!("CARGO_PKG_VERSION"),
                    "local_url": format!("http://127.0.0.1:{port}/"),
                    "lan_url": self.lan_url.get().cloned().flatten(),
                    "lan": self.started.gui_lan,
                    "remote": remote,
                    "host": self.host,
                    "device": *lock(&self.capture.device),
                    "level_db": level_db,
                    "pending": self.engine.pending(),
                    "restarting": self.restarting.load(Ordering::SeqCst),
                    "exiting": self.exiting.load(Ordering::SeqCst),
                    "events": self.engine.events_since(number("since")),
                })))
            }
            (false, "/api/waterfall") => {
                let pick: fn(&Frame) -> f32 = match param("ch") {
                    Some("left") => |f| f[0] as f32,
                    Some("right") => |f| f[1] as f32,
                    _ => |f| (f[0] as f32 + f[1] as f32) / 2.0,
                };
                // Shows what ends up in the MP3: everything up to half its sample rate.
                let max_hz = self.engine.cfg().rate as f32 / 2.0;
                let c = waterfall::columns(&self.engine.ring, number("from"), max_hz, pick);
                let mut body = Vec::with_capacity(12 + c.data.len());
                body.extend((c.next as u32).to_le_bytes());
                body.extend((c.bins as u32).to_le_bytes());
                body.extend(c.bin_hz.to_le_bytes());
                body.extend(c.data);
                req.respond(typed(Response::from_data(body), "application/octet-stream"))
            }
            (false, "/api/inputs") => req.respond(json_response(&audio::inputs())),
            (false, "/api/config") => req.respond(json_response(&self.config())),
            (true, "/api/config") => {
                let mut body = String::new();
                req.as_reader().take(65536).read_to_string(&mut body)?;
                match self.update(&body) {
                    Ok(()) => req.respond(json_response(&self.config())),
                    Err(e) => req.respond(Response::from_string(format!("{e:#}")).with_status_code(400)),
                }
            }
            (true, "/api/record") => {
                self.engine.record_now();
                req.respond(Response::empty(204))
            }
            (true, "/api/browse") => {
                // Opens a native folder picker on this machine (remote POSTs are refused above).
                let start = self.engine.cfg().dir.to_string_lossy().into_owned();
                match pick_folder(&start) {
                    Some(dir) => req.respond(json_response(&json!({ "dir": dir }))),
                    None => req.respond(Response::empty(204)), // cancelled, or no picker available
                }
            }
            (true, "/api/exit") => {
                if !self.exiting.swap(true, Ordering::SeqCst) {
                    let me = Arc::clone(self);
                    thread::spawn(move || {
                        me.engine.shutdown(false);
                        std::process::exit(0);
                    });
                }
                req.respond(Response::empty(204))
            }
            (true, "/api/restart") => {
                if !self.restarting.swap(true, Ordering::SeqCst) {
                    let me = Arc::clone(self);
                    thread::spawn(move || me.restart());
                }
                req.respond(Response::empty(204))
            }
            (false, p) if p.starts_with("/clip/") => {
                let file = p["/clip/".len()..].parse().ok().and_then(|id| self.engine.clip_file(id));
                match file {
                    Some(f) => send_audio(req, &f),
                    None => req.respond(Response::empty(404)),
                }
            }
            _ => req.respond(Response::empty(404)),
        }
    }

    fn config(&self) -> serde_json::Value {
        let cfg = self.engine.cfg();
        json!({
            "config": cfg,
            "defaults": Config::default(),
            "locked": self.store.overrides.keys().collect::<Vec<_>>(),
            "restart": self.started.needs_restart(&cfg),
            "gui_moved": self.started.gui_port != cfg.gui_port,
            "file": self.store.file,
            "dir": std::path::absolute(&cfg.dir).unwrap_or(cfg.dir.clone()),
        })
    }

    fn update(&self, body: &str) -> anyhow::Result<()> {
        let _one_at_a_time = lock(&self.saving);
        let old = self.engine.cfg();
        let new = self.store.update(&serde_json::from_str(body)?)?;
        let device = (new.device != old.device).then(|| new.device.clone());
        self.engine.set_cfg(new);
        if let Some(d) = device {
            self.capture.tx.send(Msg::Select(d)).ok();
        }
        Ok(())
    }

    /// Replaces this process with a fresh one, once waiting clips are written and the hourly
    /// file has ended.
    fn restart(&self) {
        self.engine.shutdown(false);
        let err = match std::env::current_exe() {
            Ok(exe) => {
                let mut cmd = std::process::Command::new(exe);
                cmd.args(std::env::args_os().skip(1)).env(RESTARTED, "1");
                replace_process(cmd)
            }
            Err(e) => e,
        };
        self.engine.resume();
        self.restarting.store(false, Ordering::SeqCst);
        self.engine.log(crate::engine::Level::Error, format!("restart failed: {err}"), None);
    }
}

/// Returns only on failure.
#[cfg(unix)]
fn replace_process(mut cmd: std::process::Command) -> std::io::Error {
    std::os::unix::process::CommandExt::exec(&mut cmd)
}

/// Returns only on failure.
#[cfg(not(unix))]
fn replace_process(mut cmd: std::process::Command) -> std::io::Error {
    // A console of its own: Windows Terminal closes the old one when this process exits.
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x10); // CREATE_NEW_CONSOLE
    match cmd.spawn() {
        Ok(_) => std::process::exit(0),
        Err(e) => e,
    }
}

/// Opens the OS folder picker, starting at `start`, and returns the chosen path.
/// `None` means the user cancelled or no picker is available on this machine.
#[cfg(windows)]
fn pick_folder(start: &str) -> Option<String> {
    use std::os::windows::process::CommandExt;
    // FolderBrowserDialog needs a single-threaded apartment, so run PowerShell with -STA. The
    // start folder goes in through the environment: no quoting can break the script.
    let script = "Add-Type -AssemblyName System.Windows.Forms | Out-Null; \
         $d = New-Object System.Windows.Forms.FolderBrowserDialog; \
         $d.Description = 'qsorder output folder'; $d.SelectedPath = $env:QSORDER_START; \
         if ($d.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) { [Console]::Out.Write($d.SelectedPath) }";
    let out = std::process::Command::new("powershell")
        .args(["-STA", "-NoProfile", "-NonInteractive", "-Command", script])
        .env("QSORDER_START", start)
        .creation_flags(0x08000000) // CREATE_NO_WINDOW: no flashing console
        .output()
        .ok()?;
    let path = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (!path.is_empty()).then_some(path)
}

#[cfg(target_os = "macos")]
fn pick_folder(start: &str) -> Option<String> {
    // `choose folder` returns an alias; `POSIX path of` turns it into a plain path. A bad
    // default location or a cancel both fall through the `try`, yielding empty output.
    let script = format!(
        "try\nset f to choose folder with prompt \"qsorder output folder\" default location (POSIX file \"{}\")\nreturn POSIX path of f\nend try",
        start.replace('\\', "\\\\").replace('"', "\\\""),
    );
    let out = std::process::Command::new("osascript").args(["-e", &script]).output().ok()?;
    let path = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (!path.is_empty()).then_some(path)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn pick_folder(start: &str) -> Option<String> {
    // Try zenity (GTK), then kdialog (KDE); skip to the next if one is not installed.
    let tries: [(&str, Vec<String>); 2] = [
        (
            "zenity",
            vec![
                "--file-selection".into(),
                "--directory".into(),
                "--title=qsorder output folder".into(),
                format!("--filename={}/", start.trim_end_matches('/')),
            ],
        ),
        ("kdialog", vec!["--getexistingdirectory".into(), start.into()]),
    ];
    for (cmd, args) in tries {
        if let Ok(out) = std::process::Command::new(cmd).args(&args).output() {
            let path = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            // The picker ran: a path means a choice, empty means the user cancelled.
            return (!path.is_empty()).then_some(path);
        }
    }
    None
}

fn header<'a>(req: &'a Request, name: &'static str) -> Option<&'a str> {
    req.headers().iter().find(|h| h.field.equiv(name)).map(|h| h.value.as_str())
}

fn field(name: &str, value: &str) -> Header {
    Header::from_bytes(name, value).expect("valid header")
}

fn typed<R: Read>(resp: Response<R>, mime: &str) -> Response<R> {
    resp.with_header(field("Content-Type", mime)).with_header(field("Cache-Control", "no-store"))
}

fn json_response(v: &impl Serialize) -> Response<Cursor<Vec<u8>>> {
    typed(Response::from_data(serde_json::to_vec(v).unwrap_or_default()), "application/json")
}

/// Sends an MP3, honouring `Range` so the player can seek.
fn send_audio(req: Request, path: &Path) -> std::io::Result<()> {
    let Ok(mut file) = File::open(path) else {
        return req.respond(Response::empty(404));
    };
    let len = file.metadata()?.len();
    let range = header(&req, "Range").and_then(|r| parse_range(r, len));
    let (from, to) = range.unwrap_or((0, len));
    file.seek(SeekFrom::Start(from))?;
    let status = StatusCode(if range.is_some() { 206 } else { 200 });
    let body = file.take(to - from);
    let mut resp = typed(Response::new(status, Vec::new(), body, Some((to - from) as usize), None), "audio/mpeg")
        .with_header(field("Accept-Ranges", "bytes"))
        .with_chunked_threshold(usize::MAX); // always send Content-Length
    if range.is_some() {
        resp = resp.with_header(field("Content-Range", &format!("bytes {from}-{}/{len}", to - 1)));
    }
    req.respond(resp)
}

/// Parses a single `bytes=a-b`, `a-` or `-n` range into `[from, to)`. Anything else means the whole file.
fn parse_range(r: &str, len: u64) -> Option<(u64, u64)> {
    let (a, b) = r.strip_prefix("bytes=")?.split_once('-')?;
    let (from, to) = match (a.trim(), b.trim()) {
        ("", n) => (len.saturating_sub(n.parse().ok()?), len),
        (a, "") => (a.parse().ok()?, len),
        (a, b) => (a.parse().ok()?, b.parse::<u64>().ok()?.saturating_add(1).min(len)),
    };
    (from < to).then_some((from, to))
}

/// This computer's name (`SHACK-PC`), if it can be found.
fn computer_name() -> Option<String> {
    let name = std::env::var("COMPUTERNAME").ok().or_else(|| {
        let out = std::process::Command::new("hostname").output().ok()?;
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    })?;
    let name = name.trim().trim_end_matches(".local");
    (!name.is_empty()).then(|| name.to_owned())
}

/// This computer's address on the network, if it has a default route. Sends nothing: connecting
/// a UDP socket only picks the route.
pub fn lan_ip() -> Option<IpAddr> {
    let s = UdpSocket::bind(("0.0.0.0", 0)).ok()?;
    s.connect(("192.0.2.1", 9)).ok()?;
    Some(s.local_addr().ok()?.ip())
}

/// With `lan`, also accepts addresses and local computer names (`shack-pc`, `shack-pc.local`):
/// names no outside website can have, so DNS rebinding stays blocked.
fn host_ok(host: Option<&str>, port: u16, lan: bool) -> bool {
    let Some((name, p)) = host.and_then(|h| h.rsplit_once(':')) else { return false };
    let name = name.to_ascii_lowercase();
    let local = || name.parse::<IpAddr>().is_ok() || !name.trim_end_matches(".local").contains(['.', ':', '[']);
    p.parse() == Ok(port) && !name.is_empty() && (name == "127.0.0.1" || name == "localhost" || (lan && local()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-", 100), Some((0, 100)));
        assert_eq!(parse_range("bytes=10-19", 100), Some((10, 20)));
        assert_eq!(parse_range("bytes=90-500", 100), Some((90, 100)));
        assert_eq!(parse_range("bytes=-30", 100), Some((70, 100)));
        for bad in ["bytes=100-", "bytes=5-2", "bytes=0-1,4-5", "lines=1-2", "bytes=-0", "bytes=0-"] {
            assert_eq!(parse_range(bad, if bad == "bytes=0-" { 0 } else { 100 }), None, "{bad}");
        }
    }

    #[test]
    fn host_check() {
        for lan in [false, true] {
            assert!(host_ok(Some("127.0.0.1:8000"), 8000, lan));
            assert!(host_ok(Some("LocalHost:8000"), 8000, lan));
            for bad in [Some("localhost:8001"), Some("evil.example:8000"), Some("127.0.0.1"), Some(":8000"), None] {
                assert!(!host_ok(bad, 8000, lan), "{bad:?}");
            }
        }
        for name in ["192.168.1.5:8000", "Shack-PC:8000", "shack-pc.local:8000"] {
            assert!(host_ok(Some(name), 8000, true), "{name}");
            assert!(!host_ok(Some(name), 8000, false), "{name}");
        }
    }
}
