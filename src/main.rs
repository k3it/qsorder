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
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, UdpSocket},
    path::PathBuf,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};
use tiny_http::Server;

/// Records N1MM Logger+ contest QSOs: keeps a rolling audio buffer and saves an MP3 around each
/// logged contact.
///
/// Settings come from the GUI (saved in a config file); options given here override them for this run.
#[derive(Parser)]
#[command(version)]
struct Args {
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
    /// Output directory [default: the folder the qsorder executable is in].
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
    /// MP3 sample rate; higher than the default is not recommended, it adds nothing to radio audio [default: 11025].
    #[arg(short = 'R', long)]
    sample_rate: Option<u32>,
    /// Port of the local web GUI [default: 8873].
    #[arg(long)]
    gui_port: Option<u16>,
    /// Let other computers on the network open the GUI, to watch and play recordings only (no password).
    #[arg(long)]
    gui_lan: bool,
    /// Config file [default: qsorder/config.json in the user's application data folder].
    #[arg(long)]
    config: Option<PathBuf>,
    /// Write a debug log to qsorder-debug-log.txt, next to the config file.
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
            ("gui_lan", flag(self.gui_lan)),
            ("debug", flag(self.debug)),
        ];
        all.into_iter().filter_map(|(k, v)| Some((k.to_owned(), v?))).collect()
    }
}

fn main() -> Result<()> {
    let a = Args::parse();
    if a.query_inputs {
        for (i, name) in audio::inputs().iter().enumerate() {
            println!("{i:>3}  {name}");
        }
        return Ok(());
    }
    let gui = a.gui_port != Some(0);
    let restarted = std::env::var_os(RESTARTED).is_some();

    let (mut store, warning) = Store::load(a.config.clone().unwrap_or_else(config::default_file), a.overrides());
    if let Some(len) = a.buffer_length {
        let pre = len.saturating_sub(store.effective()?.post);
        store.overrides.insert("pre".into(), pre.into());
    }
    let c = store.effective()?;

    // Next to the config file: the current directory may not be writable (often C:\Windows\System32).
    let debug_log = store.file.with_file_name("qsorder-debug-log.txt");
    let mut log = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn"));
    let mut log_failed = None;
    if c.debug {
        let dir = debug_log.parent().map_or(Ok(()), std::fs::create_dir_all);
        match dir.and_then(|()| std::fs::File::create(&debug_log)) {
            Ok(file) => {
                log.filter_module("qsorder", log::LevelFilter::Debug).target(env_logger::Target::Pipe(Box::new(file)));
            }
            Err(e) => log_failed = Some(format!("no debug log: {}: {e}", debug_log.display())),
        }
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
    if c.debug && log_failed.is_none() {
        println!("  debug log  {}", debug_log.display());
    }
    for w in [warning, log_failed].into_iter().flatten() {
        engine.log(Level::Warn, w, None);
    }
    let e = Arc::clone(&engine);
    if let Err(err) = on_terminate(move || e.shutdown(true)) {
        engine.log(Level::Warn, format!("Ctrl+C will not save waiting clips: {err:#}"), None);
    }

    if gui {
        let server = bind_gui(c.gui_port, c.gui_lan, restarted)?;
        let port = server.server_addr().to_ip().map_or(c.gui_port, |a| a.port());
        let url = format!("http://127.0.0.1:{port}/");
        println!("  GUI        {url}");
        if c.gui_lan {
            let ip = lan_ip().map_or("<this computer's IP>".into(), |ip| ip.to_string());
            println!("  remote GUI http://{ip}:{port}/ (listen only, no password)");
        }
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

/// This computer's address on the network, if it has a default route. Sends nothing: connecting
/// a UDP socket only picks the route.
fn lan_ip() -> Option<IpAddr> {
    let s = UdpSocket::bind(("0.0.0.0", 0)).ok()?;
    s.connect(("192.0.2.1", 9)).ok()?;
    Some(s.local_addr().ok()?.ip())
}

/// Binds the GUI port, or one of the next few if it is taken.
fn bind_gui(port: u16, lan: bool, restarted: bool) -> Result<Server> {
    let host = if lan { Ipv4Addr::UNSPECIFIED } else { Ipv4Addr::LOCALHOST };
    let bind = |p: u16| {
        // Windows lets 0.0.0.0 and 127.0.0.1 share a port, so a second copy could end up behind
        // the first one. Ask whether anybody answers instead of relying on the bind.
        let local = SocketAddr::from((Ipv4Addr::LOCALHOST, p));
        if TcpStream::connect_timeout(&local, Duration::from_millis(100)).is_ok() {
            return Err(anyhow!("port {p} is in use"));
        }
        Server::http((host, p)).map_err(|e| anyhow!(e))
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

/// On Ctrl+C, a closed console window, logoff or system shutdown, runs `f` (saving what can be
/// saved quickly) and exits. A second Ctrl+C exits at once.
#[cfg(unix)]
fn on_terminate(f: impl Fn() + Send + Sync + 'static) -> Result<()> {
    let f = Arc::new(f);
    let mut first = true;
    ctrlc::set_handler(move || {
        if std::mem::take(&mut first) {
            let f = Arc::clone(&f);
            thread::spawn(move || {
                f();
                std::process::exit(0);
            });
        } else {
            std::process::exit(130);
        }
    })?;
    Ok(())
}

#[cfg(windows)]
fn on_terminate(f: impl Fn() + Send + Sync + 'static) -> Result<()> {
    use std::sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    };
    use windows_sys::Win32::{Foundation::BOOL, System::Console::SetConsoleCtrlHandler};
    static HANDLER: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();
    static STARTED: AtomicBool = AtomicBool::new(false);
    // Windows calls this on a thread of its own and, for a closed window, waits about 5 s.
    unsafe extern "system" fn handler(_event: u32) -> BOOL {
        if !STARTED.swap(true, Ordering::SeqCst)
            && let Some(f) = HANDLER.get()
        {
            f();
        }
        std::process::exit(0)
    }
    HANDLER.set(Box::new(f)).map_err(|_| anyhow!("already set"))?;
    // SAFETY: `handler` has the signature Windows expects and only touches statics.
    if unsafe { SetConsoleCtrlHandler(Some(handler), 1) } == 0 {
        bail!(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn on_terminate(_f: impl Fn() + Send + Sync + 'static) -> Result<()> {
    Ok(())
}

/// Opens the GUI as a normal tab in the user's default browser.
fn open_gui(url: &str) {
    use std::process::Command;
    let cmd = if cfg!(windows) {
        Command::new("cmd").args(["/C", "start", "", url]).spawn()
    } else if cfg!(target_os = "macos") {
        Command::new("open").arg(url).spawn()
    } else {
        Command::new("xdg-open").arg(url).spawn()
    };
    if let Err(e) = cmd {
        eprintln!("could not open a browser ({e}), go to {url}");
    }
}
