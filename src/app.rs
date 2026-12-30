//! Startup shared by the console program (`src/main.rs`) and the desktop app (`src-tauri`).

use crate::{
    audio,
    config::Store,
    console, crash,
    engine::{Alert, Engine, Level, lock},
    hotkey,
    ring::Ring,
    udp,
    update::Updates,
    upload::{self, Uploader},
    web::{self, Gui},
};
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Map, Value};
use std::{
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket},
    path::PathBuf,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

/// Upload options given on the command line.
#[derive(Default)]
pub struct UploadArgs {
    /// Another upload server, for testing.
    pub server: Option<String>,
    /// A registration code to connect this computer to an account with, once.
    pub code: Option<String>,
    /// A folder of older recordings to upload.
    pub backfill: Option<PathBuf>,
}

/// A running recorder.
pub struct Started {
    pub engine: Arc<Engine>,
    /// `None` if the upload queue could not be opened.
    pub uploader: Option<Arc<Uploader>>,
    /// The local GUI's address, when the GUI is on.
    pub gui_url: Option<String>,
    /// What the console program prints at startup, one line each.
    pub summary: Vec<String>,
}

/// Sets up logging: warnings to stderr, or with `debug` a debug log next to the settings file.
/// Returns the log file, or why it could not be made. Bugs (panics) are always written to a file
/// there.
pub fn init_log(store: &Store, debug: bool) -> Result<Option<PathBuf>, String> {
    crash::write_to(store.file.with_file_name("qsorder-errors.txt"));
    // Next to the config file: the current directory may not be writable (often C:\Windows\System32).
    let file = store.file.with_file_name("qsorder-debug-log.txt");
    let mut log = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn"));
    log.target(env_logger::Target::Pipe(Box::new(console::Stderr)));
    let mut result = Ok(None);
    if debug {
        let dir = file.parent().map_or(Ok(()), std::fs::create_dir_all);
        match dir.and_then(|()| std::fs::File::create(&file)) {
            Ok(f) => {
                log.filter_module("qsorder", log::LevelFilter::Debug).target(env_logger::Target::Pipe(Box::new(f)));
                result = Ok(Some(file));
            }
            Err(e) => result = Err(format!("no debug log: {}: {e}", file.display())),
        }
    }
    log.try_init().ok();
    // Below that, the HTTP client writes what it sends as it is, with this computer's upload key.
    log::set_max_level(log::max_level().min(log::LevelFilter::Debug));
    result
}

/// Starts recording: audio capture, the N1MM listener, continuous files, the hotkey and (with
/// `gui`) the web GUI. `warnings` go into the GUI log. With the GUI, problems with the output
/// folder or the audio input are shown there and can be fixed there; without it they are errors.
pub fn start(
    mut store: Store,
    gui: bool,
    restarted: bool,
    mut warnings: Vec<String>,
    upload_args: UploadArgs,
) -> Result<Started> {
    let mut c = store.effective()?;
    if gui && (c.remote_new_key || c.gui_lan && c.remote_key.is_empty()) {
        // Remote access needs a secret link: make one (or a new one, when asked for, so the old
        // link stops working), and keep it for next time.
        let key = crate::config::new_key();
        let patch = Map::from_iter([
            ("remote_key".to_owned(), Value::from(key.clone())),
            ("remote_new_key".to_owned(), false.into()),
        ]);
        match store.update(&patch) {
            Ok(new) => c = new,
            Err(e) => {
                warnings.push(format!("could not save the remote access key, it is new each start: {e:#}"));
                store.overrides.insert("remote_key".into(), key.clone().into());
                c.remote_key = key;
            }
        }
    }
    let dir = std::fs::create_dir_all(&c.dir).with_context(|| format!("output directory {}", c.dir.display()));
    let ring = Arc::new(Mutex::new(Ring::new(c.rate, c.buffer_secs())));
    let engine = Engine::new(c.clone(), Arc::clone(&ring));
    let (e, l) = (Arc::clone(&engine), Arc::clone(&engine));
    let logging = move || l.last_qso().is_some();
    let (capture, opened) = audio::spawn(c.device.clone(), ring, logging, move |n| input_notice(&e, n));

    let mut s = vec![
        format!("qsorder {} - QSO recorder for N1MM Logger+", env!("CARGO_PKG_VERSION")),
        format!("  settings   {}", store.file.display()),
        format!("  input      {}", lock(&capture.device)),
        if c.condensed {
            let (pre, post) = (c.pre, c.post);
            format!("  clip       cut to each QSO, at most {pre}s before + {post}s after it, {} Hz mp3", c.rate)
        } else {
            format!("  clip       {}s before + {}s after each QSO, {} Hz mp3", c.pre, c.post, c.rate)
        },
        format!("  output     {}", std::path::absolute(&c.dir)?.display()),
        format!("  UDP port   {}", c.port),
    ];
    if !c.name.is_empty() {
        s.push(format!("  name       {}", c.name));
    }
    if c.so2r {
        s.push("  SO2R       radio 1 = left, radio 2 = right".into());
    }
    if let Some(n) = c.station {
        s.push(format!("  station    only #{n}"));
    }
    if let Some(r) = c.radio {
        s.push(format!("  radio      only #{r}"));
    }
    let key = c.hot_key.to_ascii_uppercase();
    let hotkey = hotkey::spawn(key, Arc::clone(&engine));
    match &hotkey {
        Ok(()) => s.push(format!("  hotkey     Ctrl+Alt+{key}")),
        Err(e) => s.push(format!("  hotkey     disabled: {e}")),
    }
    if c.continuous {
        s.push("  continuous hourly files in AUDIO_<year>/".into());
    }
    for w in warnings {
        engine.log(Level::Warn, w, None);
    }
    if crate::n1mm::is_old_default(&c.dir) {
        let text = "recordings are saved in \"Contest Recordings\", where N1MM+ does not find them to play from its \
                    log window: change the output folder in Config to \"QsoRecording\", next to it";
        engine.log(Level::Warn, text.into(), None);
    }

    let server = upload_args.server.unwrap_or_else(|| upload::client::SERVER.into());
    let queue_wait = Duration::from_secs(if restarted { 5 } else { 0 });
    let opts = upload::Options { server: server.clone(), queue_wait, ..Default::default() };
    let uploader = match Uploader::spawn(Arc::clone(&engine), &store.file, opts) {
        Ok(u) => {
            let hook = Arc::clone(&u);
            engine.set_on_qso_clip(move |news| hook.on_clip(news));
            Some(u)
        }
        Err(e) => {
            engine.log(Level::Error, format!("uploads are not possible this run: {e:#}"), None);
            None
        }
    };
    if c.upload {
        s.push(format!("  upload     QSO clips to {server}"));
        engine.warn_of_dropbox();
    }
    if let (Some(u), Some(code)) = (&uploader, upload_args.code) {
        let u = Arc::clone(u);
        let e = Arc::clone(&engine);
        thread::spawn(move || {
            let text = match u.connect(&code, false) {
                Ok(_) => return,
                Err(upload::CodeFail::OtherAccount) => {
                    "this PC is connected to another account; enter the code in Share QSOs to switch".to_owned()
                }
                Err(upload::CodeFail::Text(t)) => t,
            };
            e.log(Level::Error, format!("code: {text}"), None);
        });
    }
    if let (Some(u), Some(dir)) = (&uploader, upload_args.backfill)
        && let Err(err) = u.start_backfill(dir)
    {
        engine.log(Level::Error, format!("backfill: {err}"), None);
    }

    let updates = Updates::spawn(Arc::clone(&engine));
    let mut gui_url = None;
    if gui {
        let listener = bind_gui(c.gui_port, c.gui_lan, restarted)?;
        let port = listener.local_addr()?.port();
        let url = format!("http://127.0.0.1:{port}/");
        s.push(format!("  GUI        {url}"));
        if c.gui_lan {
            let ip = web::lan_ip().map_or("<this computer's IP>".into(), |ip| ip.to_string());
            s.push(format!("  remote GUI http://{ip}:{port}/?key={} (watch and listen only)", c.remote_key));
        }
        // The audio input has told about itself.
        if let Err(e) = dir {
            engine.alert(Alert::Clip, Level::Error, format!("{e:#}"));
        }
        if let Err(e) = hotkey {
            engine.log(Level::Warn, format!("hotkey Ctrl+Alt+{key} is off: {e}"), None);
        }
        let gui = Gui::new(Arc::clone(&engine), capture, store, uploader.clone());
        if let Some(u) = updates {
            gui.updates.set(u).ok();
        }
        let g = Arc::clone(&gui);
        crash::keep_running(&engine, "the timer of the continuous recording", move || g.continuous_timer());
        crash::keep_running(&engine, "the GUI", move || gui.serve(&listener));
        gui_url = Some(url);
    } else {
        dir?;
        opened?;
        if !udp_port_free(c.port) {
            bail!(
                "UDP port {} is in use (by another qsorder, or a program that does not share it?), pick another with -P",
                c.port
            );
        }
    }
    let e = Arc::clone(&engine);
    crash::keep_running(&engine, "the continuous recording", move || e.continuous());
    let e = Arc::clone(&engine);
    crash::keep_running(&engine, "listening to the logger", move || e.serve_udp());
    Ok(Started { engine, uploader, gui_url, summary: s })
}

/// Tells the user what happened to the audio input.
fn input_notice(engine: &Engine, n: audio::Notice) {
    use audio::Notice;
    let (about, level, text) = match n {
        Notice::Lost(why) => {
            let text = format!("no audio input, NOT recording: {why}; trying again every 2 s");
            (Alert::InputLost, Level::Error, text)
        }
        Notice::Back(name) => {
            (Alert::InputBack, Level::Warn, format!("audio input was interrupted, recording again from {name}"))
        }
        Notice::Moved(name) => {
            return engine.log(Level::Info, format!("the default input changed, recording from {name}"), None);
        }
        Notice::Stays { default, input } => {
            let text = format!(
                "the default input is now {default}; still recording from {input} (choose the input in Config to change it)"
            );
            (Alert::DefaultInput, Level::Warn, text)
        }
        Notice::Away { from, input } => {
            let text = format!("audio input {from} is gone, recording from {input} until it is back");
            (Alert::InputAway, Level::Error, text)
        }
    };
    engine.alert(about, level, text);
}

/// True if this UDP port can be used: no other qsorder has it, and no program that does not share it.
pub fn udp_port_free(port: u16) -> bool {
    udp::open(port).is_ok()
}

/// The first UDP port after `port` that no program has, shared or not, trying the next 20.
pub fn next_free_udp(port: u16) -> Option<u16> {
    (port.checked_add(1)?..=port.saturating_add(20)).find(|&p| UdpSocket::bind((Ipv4Addr::UNSPECIFIED, p)).is_ok())
}

/// Like `udp_port_free`, but after a restart gives the previous process a few seconds to let go.
pub fn udp_port_free_after(port: u16, restarted: bool) -> bool {
    let until = Instant::now() + Duration::from_secs(if restarted { 5 } else { 0 });
    loop {
        if udp_port_free(port) {
            return true;
        }
        if Instant::now() >= until {
            return false;
        }
        thread::sleep(Duration::from_millis(200));
    }
}

/// Binds the GUI port, or one of the next few if it is taken.
fn bind_gui(port: u16, lan: bool, restarted: bool) -> Result<TcpListener> {
    let host = if lan { Ipv4Addr::UNSPECIFIED } else { Ipv4Addr::LOCALHOST };
    let bind = |p: u16| {
        // Windows lets 0.0.0.0 and 127.0.0.1 share a port, so a second copy could end up behind
        // the first one. Ask whether anybody answers instead of relying on the bind.
        let local = SocketAddr::from((Ipv4Addr::LOCALHOST, p));
        if TcpStream::connect_timeout(&local, Duration::from_millis(100)).is_ok() {
            return Err(anyhow!("port {p} is in use"));
        }
        Ok(TcpListener::bind((host, p))?)
    };
    let mut last = None;
    // After a restart the previous process may need a moment to let go of the port.
    for _ in 0..if restarted { 25 } else { 0 } {
        match bind(port) {
            Ok(s) => return Ok(s),
            Err(_) => thread::sleep(Duration::from_millis(200)),
        }
    }
    for p in port..=port.saturating_add(9) {
        match bind(p) {
            Ok(s) => return Ok(s),
            Err(e) => last = Some(e),
        }
    }
    Err(anyhow!("no free GUI port from {port} up, pick another with --gui-port: {}", last.expect("tried one")))
}

/// Opens a URL in the default browser, or a folder in the file manager.
pub fn open(target: &str) {
    use std::process::Command;
    let cmd = if cfg!(windows) {
        // `explorer` for folders: `start` would treat a path with spaces as a window title.
        // A `mailto:` link holds `&` and `%`, which `cmd` would read as its own: the URL
        // handler takes the link as it is.
        if target.starts_with("mailto:") {
            Command::new("rundll32").args(["url.dll,FileProtocolHandler", target]).spawn()
        } else if target.starts_with("http") {
            Command::new("cmd").args(["/C", "start", "", target]).spawn()
        } else {
            Command::new("explorer").arg(target).spawn()
        }
    } else if cfg!(target_os = "macos") {
        Command::new("open").arg(target).spawn()
    } else {
        Command::new("xdg-open").arg(target).spawn()
    };
    if let Err(e) = cmd {
        log::warn!("could not open {target}: {e}");
        console::line(format!("could not open ({e}), go to {target}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_free_udp_skips_a_bound_port() {
        let held = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        let port = held.local_addr().unwrap().port();
        assert!(!udp_port_free(port));
        assert_ne!(next_free_udp(port - 1), Some(port));
    }
}
