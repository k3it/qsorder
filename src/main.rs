// No console window when launched from Explorer (the usual GUI start). When run from a terminal
// we reattach to it below so -q and --no-gui still print.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod hotkey;

use anyhow::{Context, Result, anyhow, bail};
use clap::Parser;
use qsorder::{
    audio,
    config::{self, Store},
    engine::{Engine, Level, lock},
    ring::Ring,
    web::{Gui, RESTARTED},
};
use serde_json::{Map, Value};
use std::{net::UdpSocket, path::PathBuf, sync::Arc, sync::Mutex, thread, time::Duration};
use tiny_http::Server;

/// Records N1MM Logger+ contest QSOs: keeps a rolling audio buffer and saves an MP3 around each
/// logged contact.
///
/// Settings come from the GUI (saved in a config file); options given here override them for this run.
#[derive(Parser)]
#[command(version)]
struct Args {
    /// Console only: don't start the GUI.
    #[arg(short, long)]
    no_gui: bool,
    /// Opening the GUI is the default now; accepted for old shortcuts.
    #[arg(short, long, hide = true, conflicts_with = "no_gui")]
    gui: bool,
    /// Seconds recorded after the QSO is logged (also the wait before saving) [default: 20].
    #[arg(short, long)]
    delay: Option<u32>,
    /// Seconds recorded before the QSO is logged [default: 25].
    #[arg(short = 'b', long)]
    pre: Option<u32>,
    /// Deprecated 2.x option: total clip length (sets --pre to this minus --delay).
    #[arg(short = 'l', long, hide = true)]
    buffer_length: Option<u32>,
    /// Input device: index or part of its name (see -q) [default: the system default input].
    #[arg(short = 'i', long = "device", alias = "device-index")]
    device: Option<String>,
    /// List input devices and exit.
    #[arg(short, long)]
    query_inputs: bool,
    /// Hotkey for a manual recording: Ctrl+Alt+<key> [default: O].
    #[arg(short = 'k', long)]
    hot_key: Option<char>,
    /// Also record everything into hourly files.
    #[arg(short = 'C', long)]
    continuous: bool,
    /// UDP port the logger broadcasts to [default: 12060].
    #[arg(short = 'P', long)]
    port: Option<u16>,
    /// Output directory [default: the current directory].
    #[arg(short, long)]
    path: Option<PathBuf>,
    /// SO2R: radio 1 QSOs from the left channel, radio 2 from the right (mono files).
    #[arg(short = 'S', long)]
    so2r: bool,
    /// Record only QSOs from this networked station number.
    #[arg(short = 's', long)]
    station_nr: Option<u32>,
    /// Record only QSOs from this radio number.
    #[arg(short = 'r', long)]
    radio_nr: Option<u32>,
    /// MP3 sample rate [default: 11025].
    #[arg(short = 'R', long)]
    sample_rate: Option<u32>,
    /// Port of the local web GUI [default: 8873].
    #[arg(long)]
    gui_port: Option<u16>,
    /// Config file [default: qsorder/config.json in the user's application data folder].
    #[arg(long)]
    config: Option<PathBuf>,
    /// Write a debug log to qsorder-debug-log.txt.
    #[arg(short = 'D', long)]
    debug: bool,
}

impl Args {
    /// The settings given on the command line, under their config file names.
    fn overrides(&self) -> Map<String, Value> {
        let flag = |on: bool| on.then_some(Value::Bool(true));
        let all = [
            ("post", self.delay.map(Value::from)),
            ("pre", self.pre.map(Value::from)),
            ("device", self.device.clone().map(Value::from)),
            ("hot_key", self.hot_key.map(|c| c.to_string().into())),
            ("continuous", flag(self.continuous)),
            ("port", self.port.map(Value::from)),
            ("dir", self.path.as_ref().map(|p| p.to_string_lossy().into())),
            ("so2r", flag(self.so2r)),
            ("station", self.station_nr.map(Value::from)),
            ("radio", self.radio_nr.map(Value::from)),
            ("rate", self.sample_rate.map(Value::from)),
            ("gui_port", self.gui_port.filter(|p| *p != 0).map(Value::from)),
            ("debug", flag(self.debug)),
        ];
        all.into_iter().filter_map(|(k, v)| Some((k.to_owned(), v?))).collect()
    }
}

fn main() -> Result<()> {
    attach_console();
    let a = Args::parse();
    if a.query_inputs {
        for (i, name) in audio::inputs().iter().enumerate() {
            println!("{i:>3}  {name}");
        }
        return Ok(());
    }
    let gui = !a.no_gui && a.gui_port != Some(0);
    let restarted = std::env::var_os(RESTARTED).is_some();

    let (mut store, warning) = Store::load(a.config.clone().unwrap_or_else(config::default_file), a.overrides());
    if let Some(len) = a.buffer_length {
        let pre = len.saturating_sub(store.effective()?.post);
        store.overrides.insert("pre".into(), pre.into());
    }
    let c = store.effective()?;

    let mut log = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn"));
    if c.debug {
        let file = std::fs::File::create("qsorder-debug-log.txt")?;
        log.filter_module("qsorder", log::LevelFilter::Debug).target(env_logger::Target::Pipe(Box::new(file)));
    }
    log.init();

    // With the GUI, problems are shown there and can be fixed there. Without it they are fatal.
    let dir = std::fs::create_dir_all(&c.dir).with_context(|| format!("output directory {}", c.dir.display()));
    let ring = Arc::new(Mutex::new(Ring::new(c.rate, c.buffer_secs())));
    let (capture, opened) = audio::spawn(c.device.clone(), Arc::clone(&ring));
    let engine = Engine::new(c.clone(), ring);

    println!("qsorder {} - QSO recorder for N1MM Logger+", env!("CARGO_PKG_VERSION"));
    println!("  settings   {}", store.file.display());
    println!("  input      {}", lock(&capture.device));
    println!("  clip       {}s before + {}s after each QSO, {} Hz mp3", c.pre, c.post, c.rate);
    println!("  output     {}", std::path::absolute(&c.dir)?.display());
    println!("  UDP port   {}", c.port);
    if c.so2r {
        println!("  SO2R       radio 1 = left, radio 2 = right");
    }
    if let Some(s) = c.station {
        println!("  station    only #{s}");
    }
    if let Some(r) = c.radio {
        println!("  radio      only #{r}");
    }
    let key = c.hot_key.to_ascii_uppercase();
    let hotkey = hotkey::spawn(key, Arc::clone(&engine));
    match &hotkey {
        Ok(()) => println!("  hotkey     Ctrl+Alt+{key}"),
        Err(e) => println!("  hotkey     disabled: {e}"),
    }
    if c.continuous {
        println!("  continuous hourly files in AUDIO_<year>/");
    }
    if let Some(w) = warning {
        engine.log(Level::Warn, w, None);
    }

    if gui {
        let server = bind_gui(c.gui_port, restarted)?;
        let url = format!("http://{}/", server.server_addr());
        println!("  GUI        {url}");
        for e in [dir.err(), opened.err().map(|e| e.context("audio input"))].into_iter().flatten() {
            engine.log(Level::Error, format!("{e:#}"), None);
        }
        if let Err(e) = hotkey {
            engine.log(Level::Warn, format!("hotkey Ctrl+Alt+{key} is off: {e}"), None);
        }
        let gui = Gui::new(Arc::clone(&engine), capture, store);
        thread::spawn(move || gui.serve(server));
        if !restarted {
            open_gui(&url);
        }
    } else {
        dir?;
        opened?;
        if let Err(e) = UdpSocket::bind(("0.0.0.0", c.port)) {
            bail!("UDP port {} is in use (another plugin?), pick another with -P: {e}", c.port);
        }
    }
    println!();
    let e = Arc::clone(&engine);
    thread::spawn(move || e.continuous());
    engine.serve_udp();
    Ok(())
}

/// Binds the GUI port, or one of the next few if it is taken.
fn bind_gui(port: u16, restarted: bool) -> Result<Server> {
    let mut last = None;
    // After a restart the previous process may need a moment to let go of the port.
    for _ in 0..if restarted { 25 } else { 0 } {
        match Server::http(("127.0.0.1", port)) {
            Ok(s) => return Ok(s),
            Err(_) => thread::sleep(Duration::from_millis(200)),
        }
    }
    for p in port..=port.saturating_add(9) {
        match Server::http(("127.0.0.1", p)) {
            Ok(s) => return Ok(s),
            Err(e) => last = Some(e),
        }
    }
    Err(anyhow!("no free GUI port from {port} up, pick another with --gui-port: {}", last.expect("tried one")))
}

/// With the windows subsystem the process has no console, so a GUI start shows no black window.
/// If it was launched from a terminal, reuse that terminal so console output still appears.
#[cfg(windows)]
fn attach_console() {
    use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
    unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
}
#[cfg(not(windows))]
fn attach_console() {}

/// Opens the GUI in an Edge app window (no tabs or address bar) on Windows, else in the default browser.
fn open_gui(url: &str) {
    use std::process::Command;
    let cmd = if cfg!(windows) {
        let edge = ["ProgramFiles(x86)", "ProgramFiles"]
            .iter()
            .filter_map(std::env::var_os)
            .map(|d| PathBuf::from(d).join(r"Microsoft\Edge\Application\msedge.exe"))
            .find(|p| p.is_file());
        match edge {
            Some(edge) => Command::new(edge).args([&format!("--app={url}"), "--window-size=1240,960"]).spawn(),
            None => Command::new("cmd").args(["/C", "start", "", url]).spawn(),
        }
    } else if cfg!(target_os = "macos") {
        Command::new("open").arg(url).spawn()
    } else {
        Command::new("xdg-open").arg(url).spawn()
    };
    if let Err(e) = cmd {
        eprintln!("could not open a browser ({e}), go to {url}");
    }
}
