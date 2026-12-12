mod hotkey;

use anyhow::{Context, Result, bail};
use clap::Parser;
use qsorder::{audio, engine::Config, engine::Engine, ring::Ring, web};
use std::{net::UdpSocket, path::PathBuf, sync::Arc, sync::Mutex, thread};

/// Records N1MM Logger+ contest QSOs: keeps a rolling audio buffer and saves an MP3 around each
/// logged contact.
#[derive(Parser)]
#[command(version)]
struct Args {
    /// Seconds recorded after the QSO is logged (also the wait before saving).
    #[arg(short, long, default_value_t = 20)]
    delay: u32,
    /// Seconds recorded before the QSO is logged.
    #[arg(short = 'b', long, default_value_t = 25)]
    pre: u32,
    /// Deprecated 2.x option: total clip length (sets --pre to this minus --delay).
    #[arg(short = 'l', long, hide = true)]
    buffer_length: Option<u32>,
    /// Input device: index or part of its name (see -q). Default: the system default input.
    #[arg(short = 'i', long = "device", alias = "device-index")]
    device: Option<String>,
    /// List input devices and exit.
    #[arg(short, long)]
    query_inputs: bool,
    /// Hotkey for a manual recording: Ctrl+Alt+<key>.
    #[arg(short = 'k', long, default_value_t = 'O')]
    hot_key: char,
    /// Also record everything into hourly files.
    #[arg(short = 'C', long)]
    continuous: bool,
    /// UDP port the logger broadcasts to.
    #[arg(short = 'P', long, default_value_t = 12060)]
    port: u16,
    /// Output directory.
    #[arg(short, long, default_value = ".")]
    path: PathBuf,
    /// SO2R: radio 1 QSOs from the left channel, radio 2 from the right (mono files).
    #[arg(short = 'S', long)]
    so2r: bool,
    /// Record only QSOs from this networked station number.
    #[arg(short = 's', long)]
    station_nr: Option<u32>,
    /// Record only QSOs from this radio number.
    #[arg(short = 'r', long)]
    radio_nr: Option<u32>,
    /// MP3 sample rate.
    #[arg(short = 'R', long, default_value_t = 11025)]
    sample_rate: u32,
    /// Port of the local web GUI (0 disables it).
    #[arg(long, default_value_t = 8073)]
    gui_port: u16,
    /// Open the web GUI in the browser.
    #[arg(short, long)]
    gui: bool,
    /// Write a debug log to qsorder-debug-log.txt.
    #[arg(short = 'D', long)]
    debug: bool,
}

fn main() -> Result<()> {
    let a = Args::parse();
    let mut log = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn"));
    if a.debug {
        let file = std::fs::File::create("qsorder-debug-log.txt")?;
        log.filter_module("qsorder", log::LevelFilter::Debug).target(env_logger::Target::Pipe(Box::new(file)));
    }
    log.init();

    if a.query_inputs {
        for (i, name) in audio::inputs().iter().enumerate() {
            println!("{i:>3}  {name}");
        }
        return Ok(());
    }
    if !a.hot_key.is_ascii_alphanumeric() {
        bail!("the hotkey must be a letter or digit");
    }
    let pre = a.buffer_length.map_or(a.pre, |l| l.saturating_sub(a.delay));
    let cfg = Config {
        pre,
        post: a.delay,
        so2r: a.so2r,
        station: a.station_nr,
        radio: a.radio_nr,
        dir: a.path,
        rate: a.sample_rate,
    };
    std::fs::create_dir_all(&cfg.dir).with_context(|| format!("output directory {}", cfg.dir.display()))?;
    let sock = UdpSocket::bind(("0.0.0.0", a.port))
        .with_context(|| format!("UDP port {} is in use (another plugin?), pick another with -P", a.port))?;

    let ring = Arc::new(Mutex::new(Ring::new(a.sample_rate, 1)));
    let capture = Arc::new(audio::spawn(a.device, Arc::clone(&ring), cfg.buffer_secs())?);
    let engine = Engine::new(cfg, ring);
    let c = &engine.cfg;

    println!("qsorder {} - QSO recorder for N1MM Logger+", env!("CARGO_PKG_VERSION"));
    println!("  input      {}", qsorder::engine::lock(&capture.device));
    println!("  clip       {}s before + {}s after each QSO, {} Hz mp3", c.pre, c.post, c.rate);
    println!("  output     {}", std::path::absolute(&c.dir)?.display());
    println!("  UDP port   {}", a.port);
    if c.so2r {
        println!("  SO2R       radio 1 = left, radio 2 = right");
    }
    if let Some(s) = c.station {
        println!("  station    only #{s}");
    }
    if let Some(r) = c.radio {
        println!("  radio      only #{r}");
    }
    match hotkey::spawn(a.hot_key.to_ascii_uppercase(), Arc::clone(&engine)) {
        Ok(()) => println!("  hotkey     Ctrl+Alt+{}", a.hot_key.to_ascii_uppercase()),
        Err(e) => println!("  hotkey     disabled: {e}"),
    }
    if a.continuous {
        println!("  continuous hourly files in AUDIO_<year>/");
        let e = Arc::clone(&engine);
        thread::spawn(move || e.continuous());
    }
    if a.gui_port != 0 {
        let url = format!("http://127.0.0.1:{}/", a.gui_port);
        println!("  GUI        {url}");
        let (e, cap, port) = (Arc::clone(&engine), Arc::clone(&capture), a.gui_port);
        thread::spawn(move || web::serve(e, cap, port).map_err(|e| eprintln!("GUI: {e:#}")));
        if a.gui {
            open_browser(&url);
        }
    }
    println!();
    engine.listen(sock);
    Ok(())
}

fn open_browser(url: &str) {
    let cmd = if cfg!(windows) {
        std::process::Command::new("cmd").args(["/C", "start", "", url]).spawn()
    } else if cfg!(target_os = "macos") {
        std::process::Command::new("open").arg(url).spawn()
    } else {
        std::process::Command::new("xdg-open").arg(url).spawn()
    };
    if let Err(e) = cmd {
        eprintln!("could not open a browser ({e}), go to {url}");
    }
}
