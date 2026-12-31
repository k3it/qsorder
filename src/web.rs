//! Local web GUI: one embedded page polling a small API, served on 127.0.0.1, or on every
//! interface with `gui_lan`. Other computers then need the secret link (`?key=`, kept in a
//! cookie afterwards), and can look and listen but change nothing.

use crate::{
    audio::{self, Capture, Msg},
    config::{Config, Store},
    engine::{Engine, Event, Level, lock},
    http, live,
    update::{self, Updates},
    upload::{CodeFail, Uploader},
    waterfall::{self, Pick},
};
use axum::{
    body::Bytes,
    http::{Method, Request, StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::Utc;
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::{
    net::{IpAddr, TcpListener, UdpSocket},
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const INDEX: &str = include_str!("../assets/index.html");
const ICON: &[u8] = include_bytes!("../qsorder.ico");
const MARK: &[u8] = include_bytes!("../qsorder-mark.png");

/// Set in the environment of a process started by the GUI's Restart button: to
/// [`RESTARTED_IN_TRAY`] when the desktop app's window was hidden, otherwise to "1".
pub const RESTARTED: &str = "QSORDER_RESTARTED";
/// The value of [`RESTARTED`] when the desktop app's window was hidden (the GUI in a browser):
/// the new process starts in the tray too, and the browser tab reconnects by itself.
pub const RESTARTED_IN_TRAY: &str = "tray";
/// Whether the desktop app's window is hidden; the app keeps it current.
pub static WINDOW_HIDDEN: AtomicBool = AtomicBool::new(false);

/// What other computers may fetch (with the key). Everything else is for this computer only.
const REMOTE_PATHS: [&str; 7] =
    ["/", "/favicon.ico", "/qsorder-mark.png", "/api/status", "/api/waterfall", "/api/config", "/live"];

const HTML: &str = "text/html; charset=utf-8";
const NO_KEY: &str = "<!doctype html><meta charset=utf-8><title>Secret link needed</title>\
    <p style=\"font:16px system-ui;margin:2em\">This page needs its secret link, the address that ends in \
    <code>?key=…</code>. Ask the station for it.</p>";

pub struct Gui {
    pub engine: Arc<Engine>,
    pub capture: Capture,
    pub store: Store,
    pub uploader: Option<Arc<Uploader>>,
    /// Set before serving, if this copy looks for newer releases.
    pub updates: OnceLock<Arc<Updates>>,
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
    /// With `gui_lan`, the address other computers use, without the key (if this computer has one).
    lan_url: OnceLock<Option<String>>,
}

impl Gui {
    pub fn new(engine: Arc<Engine>, capture: Capture, store: Store, uploader: Option<Arc<Uploader>>) -> Arc<Self> {
        let boot = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
        let started = engine.cfg();
        let (restarting, exiting, saving) = (AtomicBool::new(false), AtomicBool::new(false), Mutex::new(()));
        Arc::new(Self {
            engine,
            capture,
            store,
            uploader,
            updates: OnceLock::new(),
            started,
            boot,
            restarting,
            exiting,
            saving,
            host: computer_name(),
            lan_url: OnceLock::new(),
        })
    }

    /// Serves forever.
    pub fn serve(self: &Arc<Self>, listener: &TcpListener) -> ! {
        let port = listener.local_addr().map_or(0, |a| a.port());
        let lan = self.started.gui_lan.then(lan_ip).flatten();
        self.lan_url.set(lan.map(|ip| format!("http://{ip}:{port}/"))).ok();
        let me = Arc::clone(self);
        http::serve(listener, move |req, remote| me.handle(&req, remote, port))
    }

    fn handle(self: &Arc<Self>, req: &Request<Bytes>, remote: bool, port: u16) -> Response {
        let post = req.method() == Method::POST;
        let (path, query) = (req.uri().path(), req.uri().query().unwrap_or(""));
        let header = |name| req.headers().get(name).map(|v| String::from_utf8_lossy(v.as_bytes()));
        let param = |name| query.split('&').filter_map(|p| p.split_once('=')).find(|(k, _)| *k == name).map(|(_, v)| v);
        let number = |name| param(name).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        if !remote {
            // DNS rebinding guard, and custom-header CSRF guard (cross-site pages can't set it without a preflight).
            if !host_ok(header("Host").as_deref(), port, self.started.gui_lan)
                || (post && header("X-Qsorder").as_deref() != Some("1"))
            {
                return empty(403);
            }
        } else {
            // Other computers need the secret link. It works from any host name (DDNS, a public
            // address), since a rebinding site cannot know the key or read its cookie.
            let key = self.engine.cfg().remote_key;
            let cookie = cookie_name(port);
            let in_url = param("key").is_some_and(|k| same(k, &key));
            let in_cookie = header("Cookie").is_some_and(|c| cookie_value(&c, &cookie).is_some_and(|k| same(k, &key)));
            if key.is_empty() || !(in_url || in_cookie) {
                return (StatusCode::FORBIDDEN, data(HTML, NO_KEY)).into_response();
            }
            if post {
                return text(403, "only possible on the recording computer");
            }
            if !(REMOTE_PATHS.contains(&path) || path.starts_with("/clip/")) {
                return empty(403);
            }
            if in_url && path == "/" {
                // Keep the key in a cookie and take it out of the address bar.
                let set = format!("{cookie}={key}; Path=/; Max-Age=31536000; HttpOnly; SameSite=Lax");
                return (StatusCode::SEE_OTHER, [(header::LOCATION, "/".to_owned()), (header::SET_COOKIE, set)])
                    .into_response();
            }
        }
        match (post, path) {
            (false, "/") => {
                // Never inside another site's frame, where a hidden page could steer clicks.
                let frames =
                    [(header::X_FRAME_OPTIONS, "DENY"), (header::CONTENT_SECURITY_POLICY, "frame-ancestors 'none'")];
                (frames, data(HTML, INDEX)).into_response()
            }
            (false, "/favicon.ico") => data("image/x-icon", ICON),
            (false, "/qsorder-mark.png") => data("image/png", MARK),
            (false, "/api/status") => {
                let levels_db = {
                    let ring = lock(&self.engine.ring);
                    ring.levels(ring.rate() as u64 / 10, Utc::now())
                };
                let events = self.engine.events_since(number("since"));
                json(&json!({
                    "boot": self.boot,
                    "version": env!("CARGO_PKG_VERSION"),
                    "local_url": format!("http://127.0.0.1:{port}/"),
                    // The full secret link, for this computer to copy and pass on.
                    "lan_url": (!remote).then(|| self.lan_url.get().cloned().flatten()).flatten()
                        .map(|u| format!("{u}?key={}", self.engine.cfg().remote_key)),
                    "lan": self.started.gui_lan,
                    "remote": remote,
                    "host": self.host,
                    "name": self.started.name,
                    "device": *lock(&self.capture.device),
                    "levels_db": levels_db,
                    "logger": self.engine.logger(),
                    "clock": (!remote).then(|| self.engine.clock_trouble()).flatten(),
                    "update": (!remote).then(|| self.newer_version()).flatten(),
                    "pending": self.engine.pending(),
                    "marks": self.engine.qso_marks(),
                    "continuous": self.engine.cfg().continuous,
                    "restarting": self.restarting.load(Ordering::SeqCst),
                    "exiting": self.exiting.load(Ordering::SeqCst),
                    "events": if remote { self.without_folders(events) } else { events },
                    "upload": self.uploader.as_ref().map(|u| {
                        let s = u.status();
                        // Other computers see the sharing light and the count, not the account.
                        if remote {
                            json!({ "enabled": s.enabled, "light": s.light, "shared": s.shared })
                        } else {
                            json!(s)
                        }
                    }),
                    "upload_states": self.upload_states(),
                }))
            }
            (false, "/api/waterfall") => {
                let (left, right): (Pick, Pick) = (|f| f[0] as f32, |f| f[1] as f32);
                let picks: &[Pick] = match param("ch") {
                    Some("stereo") => &[left, right],
                    Some("left") => &[left],
                    Some("right") => &[right],
                    _ => &[|f| (f[0] as f32 + f[1] as f32) / 2.0],
                };
                // Shows what ends up in the MP3: everything up to half its sample rate.
                let max_hz = self.engine.cfg().rate as f32 / 2.0;
                let c = waterfall::columns(&self.engine.ring, number("from"), max_hz, picks);
                let mut body = Vec::with_capacity(12 + c.data.len());
                body.extend((c.next as u32).to_le_bytes());
                body.extend((c.bins as u32).to_le_bytes());
                body.extend(c.bin_hz.to_le_bytes());
                body.extend(c.data);
                data("application/octet-stream", body)
            }
            (false, "/api/inputs") => json(&audio::inputs()),
            // Other computers get only what their page shows: no folders, no secret link.
            (false, "/api/config") if remote => {
                let port = self.engine.cfg().port;
                json(&json!({ "config": { "port": port }, "defaults": {}, "locked": [] }))
            }
            (false, "/api/config") => json(&self.config()),
            (false, "/live") => self.live(),
            (true, "/api/config") => match self.update(req.body()) {
                Ok(()) => json(&self.config()),
                Err(e) => text(400, format!("{e:#}")),
            },
            (true, "/api/config-file") => match self.config_file(req.body()) {
                Ok(v) => json(&v),
                Err(e) => text(400, format!("{e:#}")),
            },
            (true, p) if p.starts_with("/api/upload/") => {
                let Some(u) = self.uploader.clone() else {
                    return text(503, "uploads are not possible this run, see the log");
                };
                let body: Value = serde_json::from_slice(req.body()).unwrap_or_default();
                match self.upload_action(&u, &p["/api/upload/".len()..], &body) {
                    Ok(v) => json(&v),
                    Err((code, why)) => text(code, why),
                }
            }
            (true, p) if p.starts_with("/api/clip/") => {
                let (id, how) = p["/api/clip/".len()..].split_once('/').unwrap_or_default();
                match (id.parse(), how) {
                    (Ok(id), "full" | "short") => match self.engine.switch(id, how == "full") {
                        Ok(()) => empty(204),
                        Err(e) => text(409, format!("{e:#}")),
                    },
                    _ => empty(404),
                }
            }
            (true, "/api/record") => {
                self.engine.record_now();
                empty(204)
            }
            (true, "/api/browse") => {
                // Opens a native folder picker on this machine (remote POSTs are refused above), in the
                // output folder or, for the config file, in that one's.
                let dir = match req.body().as_ref() {
                    b"config" => self.store.file.parent().unwrap_or(&self.store.file).to_owned(),
                    _ => self.engine.cfg().dir,
                };
                match pick_folder(&dir.to_string_lossy()) {
                    Some(dir) => json(&json!({ "dir": dir })),
                    None => empty(204), // canceled, or no picker available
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
                empty(204)
            }
            (true, "/api/restart") => {
                self.start_again();
                empty(204)
            }
            (false, p) if p.starts_with("/clip/") => {
                let file = p["/clip/".len()..].parse().ok().and_then(|id| self.engine.clip_file(id));
                file.map_or_else(|| empty(404), |f| http::file(req, "audio/mpeg", &f))
            }
            _ => empty(404),
        }
    }

    /// Streams live audio (see `live`) until the listener leaves.
    fn live(self: &Arc<Self>) -> Response {
        let Some(slot) = live::Slot::take() else {
            return text(503, "too many listeners, try again later");
        };
        match live::Live::new(Arc::clone(&self.engine)) {
            Ok(live) => {
                let reply = http::stream(live::CONTENT_TYPE, move |out| {
                    let _slot = slot;
                    live.run(out)
                });
                ([(header::X_CONTENT_TYPE_OPTIONS, "nosniff")], reply).into_response()
            }
            Err(e) => text(500, format!("{e:#}")),
        }
    }

    /// A newer release to tell the user about, and where to get it.
    fn newer_version(&self) -> Option<Value> {
        let version = self.updates.get()?.newer()?;
        Some(json!({ "version": version, "url": update::PAGE }))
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
            "file_locked": !self.store.can_choose(),
            "dir": std::path::absolute(&cfg.dir).unwrap_or(cfg.dir.clone()),
            "dropbox": self.engine.in_dropbox(&cfg.dir),
        })
    }

    /// The log as other computers see it: this computer's folders (which often hold the owner's
    /// name) shortened to `…`.
    fn without_folders(&self, mut events: Vec<Event>) -> Vec<Event> {
        let cfg = self.engine.cfg();
        let files = [Some(&self.store.file), self.store.missing.as_ref()];
        let known = [std::path::absolute(&cfg.dir).ok(), dirs::home_dir()];
        let mut folders: Vec<PathBuf> =
            files.into_iter().flatten().filter_map(|f| f.parent()).map(Into::into).collect();
        folders.extend(known.into_iter().flatten().chain([cfg.dir]).chain(cfg.upload_folders));
        folders.retain(|d| d.is_absolute() && d.parent().is_some());
        folders.sort_by_key(|d| std::cmp::Reverse(d.as_os_str().len()));
        for e in &mut events {
            for d in &folders {
                e.text = e.text.replace(&*d.to_string_lossy(), "…");
            }
        }
        events
    }

    /// Upload actions from this computer's GUI: the answer, or an HTTP status and message.
    fn upload_action(&self, u: &Arc<Uploader>, action: &str, body: &Value) -> Result<Value, (u16, String)> {
        let bad = |e: anyhow::Error| (400, format!("{e:#}"));
        match action {
            "enable" => {
                // The page asks what to do, and may send this again with `anyway`.
                let cfg = self.engine.cfg();
                if !cfg.upload && body["anyway"] != true && self.engine.in_dropbox(&cfg.dir) {
                    return Err((409, "dropbox".into()));
                }
                let patch = json!({ "upload": true, "upload_consent": Utc::now().to_rfc3339() });
                self.apply(patch.as_object().expect("an object")).map_err(bad)?;
                u.poke();
                u.start_scan(false).ok();
                Ok(json!(u.status()))
            }
            "disable" => {
                self.apply(json!({ "upload": false }).as_object().expect("an object")).map_err(bad)?;
                u.poke();
                Ok(json!(u.status()))
            }
            "connect" => {
                let code = body["code"].as_str().unwrap_or_default();
                if code.trim().is_empty() {
                    return Err((400, "Enter a code.".into()));
                }
                let switch = body["switch"].as_bool().unwrap_or(false);
                match u.connect(code, switch) {
                    Ok(r) => Ok(json!({
                        "paid": r.account.map(|a| a.paid),
                        "backfill": r.backfill,
                    })),
                    // The page asks before switching, then sends the code again with `switch`.
                    Err(CodeFail::OtherAccount) => Err((409, "other-account".into())),
                    Err(CodeFail::Text(e)) => Err((400, e)),
                }
            }
            "disconnect" => u.disconnect().map(|()| json!({})).map_err(|e| (500, format!("{e:#}"))),
            "rescan" => u.start_scan(true).map(|()| json!({})).map_err(|e| (400, e)),
            "queue-older" => u.queue_older().map(|n| json!({ "queued": n })).map_err(|e| (400, e)),
            "contact" => {
                let link = u.contact_link().ok_or((404, "Look for older recordings first.".to_owned()))?;
                crate::app::open(&link);
                Ok(json!({ "url": link }))
            }
            "buy" => {
                let qsos = body["qsos"].as_u64().map(|n| n as u32);
                let url = u.buy_link(qsos).map_err(|e| (502, e))?;
                // In the system browser, never inside the desktop app's window.
                crate::app::open(&url);
                Ok(json!({ "url": url }))
            }
            _ => Err((404, "no such action".into())),
        }
    }

    /// The upload state of each QSO clip in the event list, by event id.
    fn upload_states(&self) -> Map<String, Value> {
        let Some(u) = &self.uploader else { return Map::new() };
        let clips = self.engine.qso_clips();
        clips.into_iter().filter_map(|(id, path)| Some((id.to_string(), json!(u.state_of(&path)?)))).collect()
    }

    fn update(&self, body: &[u8]) -> anyhow::Result<()> {
        let patch: Map<String, Value> = serde_json::from_slice(body)?;
        // Uploaded clips are public: uploads are turned on through their own confirmation.
        let cfg = self.engine.cfg();
        let on = !cfg.upload && patch.get("upload") == Some(&true.into());
        let asks = patch.contains_key("upload_consent") || on && self.engine.in_dropbox(&cfg.dir);
        anyhow::ensure!(!asks, "uploads are turned on in Share QSOs");
        self.apply(&patch)
    }

    /// Looks at the config file that the user wants, and with `restart` goes on with it: the page asks in
    /// between, because everything can be different then.
    fn config_file(self: &Arc<Self>, body: &[u8]) -> anyhow::Result<Value> {
        let body: Value = serde_json::from_slice(body)?;
        let (file, exists) = self.store.look_up(body["file"].as_str().unwrap_or_default())?;
        let in_use = file == self.store.file;
        let mut answer = json!({ "file": file, "exists": exists, "in_use": in_use });
        if in_use {
            // Nothing changes now, but it may have been used only because the chosen one was missing.
            self.store.choose(&file)?;
        } else if body["restart"] == true {
            let next = self.store.choose(&file)?;
            answer["gui_port"] = next.gui_port.into();
            answer["gui_moved"] = (next.gui_port != self.started.gui_port).into();
            self.start_again();
        } else if let Some(u) = &self.uploader {
            answer["new_key"] = u.key_stays_behind(&file).into();
        }
        Ok(answer)
    }

    fn apply(&self, patch: &Map<String, Value>) -> anyhow::Result<()> {
        let _one_at_a_time = lock(&self.saving);
        let old = self.engine.cfg();
        let new = self.store.update(patch)?;
        let device = (new.device != old.device).then(|| new.device.clone());
        let folders = (&new.dir, &new.upload_folders) != (&old.dir, &old.upload_folders);
        self.engine.set_cfg(new);
        if folders && let Some(u) = &self.uploader {
            u.start_scan(false).ok(); // not with uploads off
            self.engine.warn_of_dropbox();
        }
        if let Some(d) = device {
            self.capture.tx.send(Msg::Select(d)).ok();
        }
        Ok(())
    }

    /// Turns the continuous recording off when its time is up, unless the command line turned it on. Runs forever.
    pub fn continuous_timer(&self) {
        loop {
            let cfg = self.engine.cfg();
            let over = cfg.continuous_until.is_some_and(|t| t <= Utc::now().timestamp());
            if cfg.continuous && over && !self.store.overrides.contains_key("continuous") {
                let patch = json!({ "continuous": false, "continuous_until": null });
                let (level, text) = match self.apply(patch.as_object().expect("an object")) {
                    Ok(()) => (Level::Info, "continuous: turned off, its time is up".into()),
                    Err(e) => (Level::Error, format!("continuous: could not be turned off, trying again: {e:#}")),
                };
                self.engine.log(level, text, None);
            }
            thread::sleep(Duration::from_secs(60));
        }
    }

    /// Restarts in the background, unless that is already on its way.
    fn start_again(self: &Arc<Self>) {
        if !self.restarting.swap(true, Ordering::SeqCst) {
            let me = Arc::clone(self);
            thread::spawn(move || me.restart());
        }
    }

    /// Replaces this process with a fresh one, once waiting clips are written and the hourly
    /// file has ended.
    fn restart(&self) {
        self.engine.shutdown(false);
        let err = match std::env::current_exe() {
            Ok(exe) => {
                let mut cmd = std::process::Command::new(exe);
                let how = if WINDOW_HIDDEN.load(Ordering::SeqCst) { RESTARTED_IN_TRAY } else { "1" };
                cmd.args(std::env::args_os().skip(1)).env(RESTARTED, how);
                replace_process(cmd)
            }
            Err(e) => e,
        };
        self.engine.resume();
        self.restarting.store(false, Ordering::SeqCst);
        self.engine.log(Level::Error, format!("restart failed: {err}"), None);
    }
}

fn status(code: u16) -> StatusCode {
    StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
}

fn empty(code: u16) -> Response {
    status(code).into_response()
}

/// A plain text, for people to read.
fn text(code: u16, text: impl Into<String>) -> Response {
    (status(code), text.into()).into_response()
}

fn data(mime: &'static str, body: impl IntoResponse) -> Response {
    ([(header::CONTENT_TYPE, mime)], body).into_response()
}

fn json(v: &impl Serialize) -> Response {
    data("application/json", serde_json::to_vec(v).unwrap_or_default())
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
/// `None` means the user canceled or no picker is available on this machine.
#[cfg(windows)]
fn pick_folder(start: &str) -> Option<String> {
    use std::os::windows::process::CommandExt;
    // FolderBrowserDialog needs a single-threaded apartment, so run PowerShell with -STA. The
    // start folder goes in through the environment: no quoting can break the script.
    // The browser has the focus, and Windows keeps a background process (this one) from taking
    // it, so the dialog would open behind. Its owner is a shown, always-on-top, invisible 1x1
    // window (an owned dialog stays above it), which takes the foreground with the Alt-key
    // unlock (a synthetic Alt press lets SetForegroundWindow through).
    // Without the output encoding, PowerShell answers in the console's old code page, and a
    // folder name with letters like ü comes back garbled.
    let script = "[Console]::OutputEncoding = New-Object System.Text.UTF8Encoding $false; \
         Add-Type -AssemblyName System.Windows.Forms | Out-Null; \
         Add-Type -Namespace Qsorder -Name Win -MemberDefinition '\
           [DllImport(\"user32.dll\")] public static extern bool SetForegroundWindow(IntPtr h); \
           [DllImport(\"user32.dll\")] public static extern void keybd_event(byte k, byte s, uint f, UIntPtr x);'; \
         $a = [System.Windows.Forms.Screen]::PrimaryScreen.WorkingArea; \
         $o = New-Object System.Windows.Forms.Form -Property @{ TopMost = $true; ShowInTaskbar = $false; \
           FormBorderStyle = 'None'; Opacity = 0; StartPosition = 'Manual'; \
           Size = New-Object System.Drawing.Size(1, 1); \
           Location = New-Object System.Drawing.Point(($a.X + $a.Width / 2), ($a.Y + $a.Height / 3)) }; \
         $o.Show(); \
         [Qsorder.Win]::keybd_event(0x12, 0, 0, [UIntPtr]::Zero); \
         [Qsorder.Win]::SetForegroundWindow($o.Handle) | Out-Null; \
         [Qsorder.Win]::keybd_event(0x12, 0, 2, [UIntPtr]::Zero); \
         $o.Activate(); \
         $d = New-Object System.Windows.Forms.FolderBrowserDialog; \
         $d.Description = 'qsorder folder'; $d.SelectedPath = $env:QSORDER_START; \
         if ($d.ShowDialog($o) -eq [System.Windows.Forms.DialogResult]::OK) { [Console]::Out.Write($d.SelectedPath) }; \
         $o.Dispose()";
    let out = std::process::Command::new("powershell")
        .args(["-STA", "-NoProfile", "-NonInteractive", "-Command", script])
        .env("QSORDER_START", start)
        .creation_flags(0x08000000) // CREATE_NO_WINDOW: no flashing console
        .output()
        .ok()?;
    let path = String::from_utf8_lossy(&out.stdout).trim_start_matches('\u{feff}').trim().to_owned();
    (!path.is_empty()).then_some(path)
}

#[cfg(target_os = "macos")]
fn pick_folder(start: &str) -> Option<String> {
    // `choose folder` returns an alias; `POSIX path of` turns it into a plain path. A bad
    // default location or a cancel both fall through the `try`, yielding empty output.
    // `activate` brings the dialog in front of the browser.
    let script = format!(
        "activate\ntry\nset f to choose folder with prompt \"qsorder folder\" default location (POSIX file \"{}\")\nreturn POSIX path of f\nend try",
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
                "--title=qsorder folder".into(),
                format!("--filename={}/", start.trim_end_matches('/')),
            ],
        ),
        ("kdialog", vec!["--getexistingdirectory".into(), start.into()]),
    ];
    for (cmd, args) in tries {
        if let Ok(out) = std::process::Command::new(cmd).args(&args).output() {
            let path = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            // The picker ran: a path means a choice, empty means the user canceled.
            return (!path.is_empty()).then_some(path);
        }
    }
    None
}

/// The key cookie's name. Cookies ignore the port, so each qsorder on a computer gets its own.
fn cookie_name(port: u16) -> String {
    format!("qsorder_key_{port}")
}

fn cookie_value<'a>(cookies: &'a str, name: &str) -> Option<&'a str> {
    cookies.split(';').filter_map(|c| c.trim().split_once('=')).find(|(k, _)| *k == name).map(|(_, v)| v)
}

/// Compares a guess with the key in time that does not depend on where they differ.
fn same(guess: &str, key: &str) -> bool {
    guess.len() == key.len() && guess.bytes().zip(key.bytes()).fold(0, |acc, (a, b)| acc | (a ^ b)) == 0
}

/// This computer's name (`SHACK-PC`), if it can be found.
pub fn computer_name() -> Option<String> {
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
