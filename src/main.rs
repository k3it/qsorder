use anyhow::{Context, Result};
use clap::Parser;
use qsorder::{
    app, audio,
    config::{self, Store},
    console,
    engine::Level,
    full::{self, Hours},
    upload,
    web::RESTARTED,
};
use serde_json::{Map, Value};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::Duration,
};

/// Records N1MM Logger+ contest QSOs: keeps a rolling audio buffer and saves an MP3 around each
/// logged contact.
///
/// Settings come from the GUI (saved in a config file); options given here override them for this run.
#[derive(Parser)]
#[command(version)]
struct Args {
    /// Name of this copy, shown in the window title and the GUI, to tell several copies apart.
    #[arg(long)]
    name: Option<String>,
    /// Seconds recorded after the QSO is logged (also the wait before saving) [default: 20].
    #[arg(short, long)]
    delay: Option<u32>,
    /// Seconds recorded before the QSO is logged [default: 25].
    #[arg(short = 'b', long)]
    pre: Option<u32>,
    /// Cut each recording to its own QSO, with what N1MM tells about its radio (tick Radio in its
    /// Broadcast Data). --pre and --delay are then the most that is kept.
    #[arg(long)]
    condensed: bool,
    /// Seconds kept before the first sign of a QSO in a condensed recording [default: 4].
    #[arg(long)]
    lead: Option<u32>,
    /// Seconds kept after the log entry in a condensed recording, if N1MM does not send the TU [default: 5].
    #[arg(long)]
    tail: Option<u32>,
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
    /// Output directory [default: N1MM's QsoRecording folder, or Documents/qsorder].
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
    /// Let other computers open the GUI with its secret link, to watch and play recordings only.
    #[arg(long)]
    gui_lan: bool,
    /// Config file [default: qsorder/config.json in the user's application data folder].
    #[arg(long)]
    config: Option<PathBuf>,
    /// Write a debug log to qsorder-debug-log.txt, next to the config file.
    #[arg(short = 'D', long)]
    debug: bool,
    /// Upload each QSO clip to qsorder.hamradiomap.com, where anyone can find it by the DX callsign.
    #[arg(long)]
    upload: bool,
    /// Cap the upload speed, in kbit/s (for shared links) [default: no cap].
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    upload_max_kbps: Option<u32>,
    /// Enter a registration code (connects this PC to an account) or a backfill code (used
    /// once, never saved).
    #[arg(long, value_name = "CODE")]
    registration_code: Option<String>,
    /// Also upload the older QSO recordings in this folder that the site does not have yet.
    #[arg(long, value_name = "DIR")]
    upload_backfill: Option<PathBuf>,
    /// Make condensed recordings full again, from the hourly files of --continuous, and exit: a file, or a
    /// folder with all in it.
    #[arg(long, value_name = "PATH", conflicts_with = "short")]
    full: Option<PathBuf>,
    /// Make them condensed again, and exit.
    #[arg(long, value_name = "PATH")]
    short: Option<PathBuf>,
    /// Upload server, for testing (its key and queue are kept apart from the real ones).
    #[arg(long, hide = true)]
    upload_server: Option<String>,
}

impl Args {
    /// The settings given on the command line, under their config file names.
    fn overrides(&self) -> Map<String, Value> {
        let flag = |on: bool| on.then_some(Value::Bool(true));
        let all = [
            ("name", self.name.clone().map(Value::from)),
            ("post", self.delay.map(Value::from)),
            ("pre", self.pre.map(Value::from)),
            ("condensed", flag(self.condensed)),
            ("lead", self.lead.map(Value::from)),
            ("tail", self.tail.map(Value::from)),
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
            ("upload", flag(self.upload)),
            ("upload_consent", self.upload.then(|| "command line".into())),
            ("upload_max_kbps", self.upload_max_kbps.map(Value::from)),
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
    if let Some(path) = a.full.as_ref().or(a.short.as_ref()) {
        let config = a.config.clone().unwrap_or_else(config::default_file);
        return switch(path, a.full.is_some(), &config, a.upload_server.as_deref());
    }
    let result = run(a);
    console::flush(Duration::from_secs(1)); // what led to the error, before the error
    result
}

/// Makes the recordings in `path` full, or condensed again, and leaves word for the uploader of the qsorder
/// with this config file.
fn switch(path: &Path, full: bool, config: &Path, server: Option<&str>) -> Result<()> {
    let files = full::condensed_in(path).with_context(|| path.display().to_string())?;
    let (mut hours, mut done, mut failed) = (Hours::default(), vec![], 0);
    for file in &files {
        match hours.switch(file, full) {
            Ok(Some(secs)) => {
                println!("{secs:4.0} s  {}", file.display());
                done.push(file.clone());
            }
            Ok(None) => {}
            Err(e) => {
                failed += 1;
                println!("not changed: {}: {e:#}", file.display());
            }
        }
    }
    let how = if full { "full" } else { "condensed" };
    let (count, kept) = (done.len(), files.len() - done.len() - failed);
    println!("{count} recordings are {how} now, {kept} were before, {failed} could not be changed");
    match upload::tell_changed(config, server, &done) {
        Ok(true) => println!("If they are on the site, qsorder replaces them there while it runs with uploads on"),
        Ok(false) => {}
        Err(e) => println!("The copies on the site stay as they are: {e:#}"),
    }
    anyhow::ensure!(failed == 0, "{failed} of {} recordings stay as they were", files.len());
    Ok(())
}

/// Records until the program is stopped; returns only when it could not start.
fn run(a: Args) -> Result<()> {
    let gui = a.gui_port != Some(0);
    let restarted = std::env::var_os(RESTARTED).is_some();

    let file = a.config.clone().unwrap_or_else(config::default_file);
    let first_run = !file.exists();
    let (mut store, warning) = Store::load(file, a.overrides());
    if let Some(len) = a.buffer_length {
        let pre = len.saturating_sub(store.effective()?.post);
        store.overrides.insert("pre".into(), pre.into());
    }
    let c = store.effective()?;
    let debug_log = app::init_log(&store, c.debug);
    #[cfg(windows)]
    if !c.name.is_empty() {
        set_console_title(&c.title());
    }

    // First run: keep the folder found now (N1MM's, or Documents), even if N1MM moves later.
    let mut notes = vec![];
    if first_run && !store.overrides.contains_key("dir") {
        let dir = Map::from_iter([("dir".to_owned(), Value::from(c.dir.to_string_lossy()))]);
        match store.update(&dir) {
            Ok(_) => notes.push(format!("first run: recordings go to {} (change it in Config)", c.dir.display())),
            Err(e) => notes.push(format!("first run: could not save settings: {e:#}")),
        }
    }
    if !app::udp_port_free_after(c.port, restarted)
        && let Some(port) = ask_new_port(c.port)
    {
        store.overrides.insert("port".into(), port.into());
    }

    let mut warnings: Vec<String> = warning.into_iter().collect();
    warnings.extend(debug_log.as_ref().err().cloned());
    let upload = app::UploadArgs {
        server: a.upload_server.clone(),
        code: a.registration_code.clone(),
        backfill: a.upload_backfill.clone(),
    };
    let started = app::start(store, gui, restarted, warnings, upload)?;
    let engine = started.engine;
    for line in started.summary.into_iter().chain(notes) {
        console::line(line);
    }
    if let Ok(Some(f)) = &debug_log {
        console::line(format!("  debug log  {}", f.display()));
    }
    let e = Arc::clone(&engine);
    if let Err(err) = on_terminate(move || e.shutdown(true)) {
        engine.log(Level::Warn, format!("Ctrl+C will not save waiting clips: {err:#}"), None);
    }
    if let Some(url) = &started.gui_url
        && !restarted
    {
        app::open(url);
    }
    console::line("");
    loop {
        thread::park();
    }
}

#[cfg(windows)]
fn set_console_title(title: &str) {
    let text: Vec<u16> = title.encode_utf16().chain([0]).collect();
    // SAFETY: the text ends with a zero and outlives the call.
    unsafe { windows_sys::Win32::System::Console::SetConsoleTitleW(text.as_ptr()) };
}

/// The UDP port is taken, most likely by another qsorder. Asks on the console whether to run
/// on the next free port instead (for this run only) or to exit. Without a console to ask on,
/// carries on: the GUI then shows the port error.
fn ask_new_port(port: u16) -> Option<u16> {
    use std::io::{BufRead, IsTerminal, Write};
    if !std::io::stdin().is_terminal() {
        return None;
    }
    let Some(next) = app::next_free_udp(port) else {
        eprintln!("UDP port {port} is already in use, and so are the next 20.");
        return None;
    };
    println!("UDP port {port} is already in use, probably by another qsorder.");
    println!("N1MM must also send to port {next} if this copy is to record anything");
    println!("(Broadcast Data tab: add 127.0.0.1:{next} to the Contact destinations).");
    print!("[N]ew port {next} for this run, or [E]xit? ");
    std::io::stdout().flush().ok();
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer).ok();
    if answer.trim().to_ascii_lowercase().starts_with('n') { Some(next) } else { std::process::exit(1) }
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
    HANDLER.set(Box::new(f)).map_err(|_| anyhow::anyhow!("already set"))?;
    // SAFETY: `handler` has the signature Windows expects and only touches statics.
    if unsafe { SetConsoleCtrlHandler(Some(handler), 1) } == 0 {
        anyhow::bail!(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn on_terminate(_f: impl Fn() + Send + Sync + 'static) -> Result<()> {
    Ok(())
}
