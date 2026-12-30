//! Settings: defaults, overlaid by the config file, overlaid by command-line flags.

use crate::{files, udp};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
    fs::File,
    io::Write,
    net::TcpListener,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

/// Output rates LAME supports.
const RATES: [u32; 9] = [8000, 11025, 12000, 16000, 22050, 24000, 32000, 44100, 48000];
const MAX_ROLL: u32 = 600;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Shown in the titles, to tell several copies of qsorder apart. Read at startup only.
    pub name: String,
    /// Seconds of audio kept before the QSO timestamp.
    pub pre: u32,
    /// Seconds of audio kept after the QSO timestamp (the delay before writing).
    pub post: u32,
    /// Cut each recording to its own QSO, as far as the logger tells where that begins and ends.
    /// Then `pre` and `post` are only the most that is kept.
    pub condensed: bool,
    /// Seconds kept before the first sign of a QSO, and after its log entry, when it is condensed.
    pub lead: u32,
    pub tail: u32,
    /// Input device: index, name or part of the name. `None` is the system default.
    pub device: Option<String>,
    pub so2r: bool,
    /// Also record everything into hourly files.
    pub continuous: bool,
    /// When the GUI turns `continuous` off again, in Unix seconds; `None` leaves it on.
    pub continuous_until: Option<i64>,
    pub station: Option<u32>,
    pub radio: Option<u32>,
    pub dir: PathBuf,
    /// MP3 sample rate.
    pub rate: u32,
    /// UDP port the logger broadcasts to.
    pub port: u16,
    /// Ctrl+Alt+<key>. Read at startup only.
    pub hot_key: char,
    /// Read at startup only.
    pub gui_port: u16,
    /// Let other computers open the GUI, to listen only. Read at startup only.
    pub gui_lan: bool,
    /// Read at startup only.
    pub debug: bool,
    /// The secret in the remote access link. Visitors from other computers need it; made when
    /// remote access is first turned on.
    pub remote_key: String,
    /// Replace `remote_key` at the next start, so the old link stops working.
    pub remote_new_key: bool,
    /// Upload each QSO clip to qsorder.hamradiomap.com.
    pub upload: bool,
    /// Upload speed cap in kbit/s, for shared links; `None` is no cap.
    pub upload_max_kbps: Option<u32>,
    /// When the operator agreed that uploaded clips are public (RFC 3339), or "command line".
    pub upload_consent: Option<String>,
    /// More folders to look for older QSO recordings in, besides the output folder.
    pub upload_folders: Vec<PathBuf>,
}

/// A new secret for the remote access link: 22 random letters and digits (about 128 bits).
pub fn new_key() -> String {
    const ABC: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut key = String::new();
    while key.len() < 22 {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).expect("the system random number generator works");
        // 248 = 4 × 62: dropping larger bytes keeps every character equally likely.
        key.extend(bytes.iter().filter(|&&b| b < 248).map(|&b| ABC[b as usize % 62] as char));
    }
    key.truncate(22);
    key
}

/// Default output folder: N1MM's "QsoRecording" folder when N1MM+ is installed, otherwise
/// Documents/qsorder. Never the executable's folder: installed copies (Program Files, the
/// Microsoft Store's WindowsApps) cannot write there.
pub fn default_dir() -> PathBuf {
    crate::n1mm::recording_dir()
        .or_else(|| dirs::document_dir().map(|d| d.join("qsorder")))
        .or_else(|| dirs::home_dir().map(|d| d.join("qsorder")))
        .unwrap_or_else(|| "qsorder".into())
}

impl Default for Config {
    fn default() -> Self {
        Self {
            name: String::new(),
            pre: 25,
            post: 20,
            condensed: false,
            lead: 4,
            tail: 5,
            device: None,
            so2r: false,
            continuous: false,
            continuous_until: None,
            station: None,
            radio: None,
            dir: default_dir(),
            rate: 11025,
            port: 12060,
            hot_key: 'O',
            gui_port: 8873,
            gui_lan: false,
            debug: false,
            remote_key: String::new(),
            remote_new_key: false,
            upload: false,
            upload_max_kbps: None,
            upload_consent: None,
            upload_folders: vec![],
        }
    }
}

impl Config {
    /// The title of this copy's windows. The name comes first: taskbars cut off the end.
    pub fn title(&self) -> String {
        if self.name.is_empty() { "qsorder".into() } else { format!("{} - qsorder", self.name) }
    }

    /// Ring length: the whole clip plus slack for late timers.
    pub fn buffer_secs(&self) -> u32 {
        self.pre + self.post + 10
    }

    pub fn validate(&self) -> Result<()> {
        let times = [self.pre, self.post, self.lead, self.tail];
        ensure!(times.iter().all(|t| *t <= MAX_ROLL), "recording times are limited to {MAX_ROLL} s");
        ensure!(self.pre + self.post > 0, "the clip length is zero");
        ensure!(RATES.contains(&self.rate), "MP3 sample rate must be one of {RATES:?}");
        ensure!(self.hot_key.is_ascii_alphanumeric(), "the hotkey must be a letter or digit");
        ensure!(self.port != 0 && self.gui_port != 0, "port 0 is not valid");
        ensure!(!self.dir.as_os_str().is_empty(), "the output folder is empty");
        ensure!(self.upload_max_kbps != Some(0), "the upload speed cap must be above 0");
        // Uploaded clips are public, so turning uploads on goes through a confirmation.
        ensure!(!self.upload || self.upload_consent.is_some(), "uploading needs the operator's confirmation first");
        Ok(())
    }

    /// Whether going from `self` to `new` needs an app restart.
    pub fn needs_restart(&self, new: &Config) -> bool {
        let startup = |c: &Config| (c.name.clone(), c.hot_key, c.gui_port, c.gui_lan, c.debug, c.remote_new_key);
        startup(self) != startup(new)
    }

    fn with(&self, patch: &Map<String, Value>) -> Result<Config> {
        let mut v = serde_json::to_value(self)?;
        let map = v.as_object_mut().expect("config is an object");
        map.extend(patch.iter().map(|(k, v)| (k.clone(), v.clone())));
        Ok(serde_json::from_value(v)?)
    }
}

/// Per-user config file.
pub fn default_file() -> PathBuf {
    let var = |k| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    let dir = if cfg!(windows) {
        var("APPDATA")
    } else if cfg!(target_os = "macos") {
        var("HOME").map(|h| h.join("Library/Application Support"))
    } else {
        var("XDG_CONFIG_HOME").or_else(|| var("HOME").map(|h| h.join(".config")))
    };
    dir.unwrap_or_default().join("qsorder").join("config.json")
}

/// Remembers the config file chosen in the GUI. It is next to the default config file, and holds the path.
fn note(default: &Path) -> PathBuf {
    default.with_file_name("config-file.txt")
}

/// The config file for a copy started without `--config`: the one chosen in the GUI, else the default. Also
/// returns a chosen one that cannot be opened (on a drive that is not connected, for example), and why.
fn find(default: &Path) -> (PathBuf, Option<(PathBuf, String)>) {
    let text = files::patiently(|| std::fs::read_to_string(note(default))).unwrap_or_default();
    let chosen = PathBuf::from(text.trim_start_matches('\u{feff}').trim());
    if !chosen.is_absolute() {
        return (default.into(), None);
    }
    match files::patiently(|| File::open(&chosen)) {
        Ok(_) => (chosen, None),
        Err(e) => (default.into(), Some((chosen, e.to_string()))),
    }
}

/// The config file to use: the one given with `--config`, else as chosen in the GUI, else the default.
pub fn file(given: Option<PathBuf>) -> PathBuf {
    given.unwrap_or_else(|| find(&default_file()).0)
}

/// The config file plus this run's command-line overrides, which are never written to the file.
pub struct Store {
    pub file: PathBuf,
    /// The default config file, if another one can be chosen in the GUI: not after `--config`.
    default: Option<PathBuf>,
    /// The file chosen in the GUI, if it could not be opened, so `file` is the default one.
    pub missing: Option<PathBuf>,
    pub overrides: Map<String, Value>,
    saved: Mutex<Config>,
    /// The file is there but could not be read, so `saved` holds defaults. It is read again before
    /// anything is saved, and never replaced while it cannot be read.
    unread: AtomicBool,
}

impl Store {
    /// The settings in the file given with `--config`, else in the one chosen in the GUI, else in the default
    /// one, and warnings about them.
    pub fn open(given: Option<PathBuf>, overrides: Map<String, Value>) -> (Self, Vec<String>) {
        match given {
            Some(file) => {
                let (store, warning) = Self::load(file, overrides);
                (store, warning.into_iter().collect())
            }
            None => Self::open_chosen(default_file(), overrides),
        }
    }

    /// Like `open` without a given file, for a default file anywhere.
    pub fn open_chosen(default: PathBuf, overrides: Map<String, Value>) -> (Self, Vec<String>) {
        let default = std::path::absolute(&default).unwrap_or(default);
        let (file, missing) = find(&default);
        let mut warnings = vec![];
        if let Some((file, why)) = &missing {
            let (file, used) = (file.display(), default.display());
            warnings.push(format!("config file {file} could not be opened, so {used} is used this time: {why}"));
        }
        let (store, warning) = Self::load(file, overrides);
        warnings.extend(warning);
        (Self { default: Some(default), missing: missing.map(|(file, _)| file), ..store }, warnings)
    }

    /// Also returns a warning when the file, or some settings in it, could not be used.
    pub fn load(file: PathBuf, overrides: Map<String, Value>) -> (Self, Option<String>) {
        let (saved, warning, unread) = match read(&file) {
            Ok((c, None)) => (c, None, false),
            Ok((c, Some(problem))) => {
                let kept = keep_bad(&file, &c);
                (c, Some(format!("settings: {problem} ({kept})")), false)
            }
            Err(e) => {
                let text = format!("settings: {} could not be read, so the defaults are used: {e}", file.display());
                (Config::default(), Some(text), true)
            }
        };
        let (saved, unread) = (Mutex::new(saved), AtomicBool::new(unread));
        (Self { file, default: None, missing: None, overrides, saved, unread }, warning)
    }

    /// Whether another config file can be chosen: not when `--config` was given.
    pub fn can_choose(&self) -> bool {
        self.default.is_some()
    }

    /// The config file that is meant by `text`, as typed in the GUI, and whether it exists. Nothing means the
    /// default one, and a folder means `config.json` in it. A file that is not qsorder's is refused: saving
    /// settings would overwrite it.
    pub fn look_up(&self, text: &str) -> Result<(PathBuf, bool)> {
        let default = self.default.as_ref().context("the config file is set on the command line for this run")?;
        let text = text.trim().trim_matches('"'); // Windows copies a path with quotes
        let file = if text.is_empty() { default.clone() } else { PathBuf::from(text) };
        ensure!(file.is_absolute(), "enter the full path of the config file");
        let file = std::path::absolute(file)?;
        let folder = file.is_dir() || file.extension().is_none() && !file.exists();
        let file = if folder { file.join("config.json") } else { file };
        let bytes = match files::patiently(|| std::fs::read(&file)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((file, false)),
            r => r.with_context(|| format!("{} cannot be read", file.display()))?,
        };
        let settings = serde_json::to_value(Config::default())?;
        let ours = parse(&bytes).is_ok_and(|map| {
            // Most of them, since another version may have some that this one does not know.
            map.keys().filter(|k| settings.get(k).is_some()).count() * 2 > map.len()
        });
        ensure!(ours, "{} is not a qsorder config file", file.display());
        Ok((file, true))
    }

    /// Uses this config file (from `look_up`) from the next start on, and returns the settings that will
    /// apply then. If it does not exist, it is made, with the settings of the current one.
    pub fn choose(&self, file: &Path) -> Result<Config> {
        let default = self.default.as_ref().context("the config file is set on the command line for this run")?;
        if !file.exists() {
            let mut saved = crate::engine::lock(&self.saved);
            self.read_again(&mut saved)?;
            write(file, &saved).with_context(|| format!("creating {}", file.display()))?;
        }
        let next = read(file).with_context(|| format!("{} cannot be read", file.display()))?.0;
        let note = note(default);
        if file == default {
            match files::remove(&note) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            }
            .with_context(|| format!("removing {}", note.display()))?;
        } else {
            let path = file.to_str().context("the path has characters that cannot be saved")?;
            save(&note, path.as_bytes()).with_context(|| format!("saving {}", note.display()))?;
        }
        next.with(&self.overrides)
    }

    /// Reads the file now, if that was not possible before.
    fn read_again(&self, saved: &mut Config) -> Result<()> {
        if self.unread.load(Ordering::SeqCst) {
            let (c, problem) = read(&self.file)
                .with_context(|| format!("{} cannot be read, and is not overwritten", self.file.display()))?;
            if problem.is_some() {
                keep_bad(&self.file, &c);
            }
            *saved = c;
            self.unread.store(false, Ordering::SeqCst);
        }
        Ok(())
    }

    /// The settings this run should use.
    pub fn effective(&self) -> Result<Config> {
        let c = crate::engine::lock(&self.saved).with(&self.overrides)?;
        c.validate()?;
        Ok(c)
    }

    /// Checks and saves changed settings; returns the new effective settings. A bad value changes nothing.
    pub fn update(&self, patch: &Map<String, Value>) -> Result<Config> {
        if let Some((k, _)) = patch.iter().find(|(k, v)| self.overrides.get(*k).is_some_and(|o| o != *v)) {
            bail!("{k} is set on the command line for this run");
        }
        let mut saved = crate::engine::lock(&self.saved);
        self.read_again(&mut saved)?;
        let old = saved.with(&self.overrides)?;
        let next = saved.with(patch)?;
        let new = next.with(&self.overrides)?;
        new.validate()?;
        std::fs::create_dir_all(&new.dir).with_context(|| format!("output folder {}", new.dir.display()))?;
        if new.port != old.port {
            udp::open(new.port).with_context(|| format!("UDP port {}", new.port))?;
        }
        if new.gui_port != old.gui_port {
            TcpListener::bind(("127.0.0.1", new.gui_port)).with_context(|| format!("GUI port {}", new.gui_port))?;
        }
        write(&self.file, &next).with_context(|| format!("saving {}", self.file.display()))?;
        *saved = next;
        Ok(new)
    }
}

/// The values in a config file.
fn parse(bytes: &[u8]) -> serde_json::Result<Map<String, Value>> {
    // Edited by hand, it may start with a byte order mark (Notepad).
    serde_json::from_str(String::from_utf8_lossy(bytes).trim_start_matches('\u{feff}'))
}

/// The settings in `file`, and what is wrong with it, if anything: settings that cannot be used
/// are at their defaults. An error means that the file could not be read at all.
fn read(file: &Path) -> std::io::Result<(Config, Option<String>)> {
    let bytes = match files::patiently(|| std::fs::read(file)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Config::default(), None)),
        r => r?,
    };
    let map = match parse(&bytes) {
        Ok(map) => map,
        Err(e) => return Ok((Config::default(), Some(format!("the file is damaged, back to the defaults: {e}")))),
    };
    let (mut c, mut bad) = (Config::default(), vec![]);
    // One by one, so that one bad value costs only itself. `upload` last: it needs the consent.
    let (last, first): (Vec<_>, Vec<_>) = map.into_iter().partition(|(k, _)| k == "upload");
    for (k, v) in first.into_iter().chain(last) {
        match c.with(&Map::from_iter([(k.clone(), v)])).and_then(|c| c.validate().map(|()| c)) {
            Ok(next) => c = next,
            Err(_) => bad.push(k),
        }
    }
    let problem = (!bad.is_empty()).then(|| format!("{} not usable, back to the default", bad.join(", ")));
    Ok((c, problem))
}

/// Keeps a copy of a settings file with problems, and puts the usable settings in its place.
/// Says where the copy is.
fn keep_bad(file: &Path, usable: &Config) -> String {
    let bad = file.with_extension("json.bad");
    match std::fs::copy(file, &bad).map_err(anyhow::Error::from).and_then(|_| write(file, usable)) {
        Ok(()) => format!("the old file is {}", bad.display()),
        Err(e) => format!("the file stays as it is: {e:#}"),
    }
}

fn write(file: &Path, c: &Config) -> Result<()> {
    save(file, &serde_json::to_vec_pretty(c)?)
}

/// Writes a temporary file first, all the way to the disk, so that neither a crash nor a power cut
/// leaves half a file.
fn save(file: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = file.with_extension("json.tmp");
    let mut f = File::create(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    drop(f);
    Ok(files::rename(&tmp, file)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn keys_are_random_and_url_safe() {
        let (a, b) = (new_key(), new_key());
        assert_eq!(a.len(), 22);
        assert_ne!(a, b);
        assert!(a.chars().all(|c| c.is_ascii_alphanumeric()));
    }

    #[test]
    fn default_dir_is_not_the_executable_folder() {
        let exe = std::env::current_exe().unwrap();
        assert_ne!(Some(default_dir().as_path()), exe.parent());
        assert!(default_dir().is_absolute());
    }

    fn map(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn file_flags_and_updates() {
        let dir = std::env::temp_dir().join(format!("qsorder-cfg-{}", std::process::id()));
        let file = dir.join("config.json");
        let out = json!(dir.join("out"));
        let (s, warn) = Store::load(file.clone(), map(json!({ "pre": 7 })));
        assert!(warn.is_none());
        assert_eq!(s.effective().unwrap(), Config { pre: 7, ..Config::default() });

        let c = s.update(&map(json!({ "post": 5, "station": 2, "device": "USB", "dir": out }))).unwrap();
        assert_eq!((c.pre, c.post, c.station, c.device.as_deref()), (7, 5, Some(2), Some("USB")));
        // Bad values and flag-controlled settings are refused and nothing is kept.
        for bad in [json!({ "rate": 12345 }), json!({ "hot_key": "!" }), json!({ "pre": 9 }), json!({ "port": 70000 })]
        {
            assert!(s.update(&map(bad.clone())).is_err(), "{bad}");
        }
        s.update(&map(json!({ "station": null }))).unwrap();

        // A later run without the flag sees the file only.
        let (s, _) = Store::load(file.clone(), Map::new());
        let c = s.effective().unwrap();
        assert_eq!((c.pre, c.post, c.station), (25, 5, None));
        assert_eq!(
            (c.title(), Config { name: "Radio 1".into(), ..c }.title()),
            ("qsorder".into(), "Radio 1 - qsorder".into())
        );

        std::fs::write(&file, "{ nope").unwrap();
        let (s, warn) = Store::load(file.clone(), Map::new());
        assert!(warn.unwrap().contains("damaged") && s.effective().unwrap() == Config::default());
        assert_eq!(std::fs::read_to_string(dir.join("config.json.bad")).unwrap(), "{ nope");
        assert!(Store::load(file, Map::new()).1.is_none(), "warned once");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_bad_value_costs_only_itself() {
        let dir = std::env::temp_dir().join(format!("qsorder-cfg-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("config.json");
        let text = json!({ "rate": 44000, "port": "abc", "device": "USB Audio", "pre": 30, "upload": true,
            "upload_consent": "2026-12-15T10:00:00Z", "from_a_newer_version": 1 });
        // As Notepad saves it.
        std::fs::write(&file, format!("\u{feff}{text}")).unwrap();
        let (s, warn) = Store::load(file.clone(), Map::new());
        let warn = warn.unwrap();
        assert!(warn.starts_with("settings: port, rate not usable, back to the default (the old file is "), "{warn}");
        let c = s.effective().unwrap();
        assert_eq!((c.rate, c.port, c.device.as_deref(), c.pre, c.upload), (11025, 12060, Some("USB Audio"), 30, true));
        // The good ones are saved, so the next start has nothing to complain about.
        let (s, warn) = Store::load(file, Map::new());
        assert!(warn.is_none() && s.effective().unwrap() == c);
        assert!(std::fs::read_to_string(dir.join("config.json.bad")).unwrap().contains("44000"));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_file_that_cannot_be_read_is_not_overwritten() {
        let dir = std::env::temp_dir().join(format!("qsorder-cfg-unread-{}", std::process::id()));
        let file = dir.join("config.json");
        // A folder in its place: it is there, but reading it fails, on every system.
        std::fs::create_dir_all(&file).unwrap();
        let (s, warn) = Store::load(file.clone(), Map::new());
        assert!(warn.unwrap().contains("could not be read, so the defaults are used"));
        let change = map(json!({ "post": 5, "dir": dir.join("out") }));
        let e = format!("{:#}", s.update(&change).unwrap_err());
        assert!(e.contains("cannot be read, and is not overwritten"), "{e}");
        assert!(file.is_dir());

        // Readable again: the change goes on top of what it says.
        std::fs::remove_dir(&file).unwrap();
        std::fs::write(&file, r#"{ "pre": 33, "device": "USB" }"#).unwrap();
        let c = s.update(&change).unwrap();
        assert_eq!((c.pre, c.post, c.device.as_deref()), (33, 5, Some("USB")));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn another_config_file_can_be_chosen() {
        let dir = std::env::temp_dir().join(format!("qsorder-cfg-choice-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        let (default, note) = (dir.join("usual/config.json"), dir.join("usual/config-file.txt"));
        let open = || Store::open_chosen(default.clone(), map(json!({ "port": 12070 })));
        let (s, warnings) = open();
        assert!(warnings.is_empty() && s.file == default && s.can_choose());
        s.update(&map(json!({ "pre": 33, "dir": dir.join("out") }))).unwrap();

        // A new one, by its folder: it gets the current settings, without those of the command line.
        let path = |p: &str| dir.join(p).to_str().unwrap().to_owned();
        let (other, there) = s.look_up(&format!(" \"{}\" ", path("contest"))).unwrap();
        assert_eq!((&other, there), (&dir.join("contest/config.json"), false));
        assert!(!dir.join("contest").exists(), "looking changes nothing");
        let c = s.choose(&other).unwrap();
        assert_eq!((c.pre, c.port), (33, 12070));
        assert_eq!(read(&other).unwrap().0.port, 12060);
        assert_eq!(s.file, default, "until the next start");

        let (s, warnings) = open();
        assert!(warnings.is_empty() && s.file == other);
        s.update(&map(json!({ "pre": 11 }))).unwrap();
        assert_eq!((read(&other).unwrap().0.pre, read(&default).unwrap().0.pre), (11, 33));

        // One that exists keeps its settings.
        assert_eq!(s.look_up("").unwrap(), (default.clone(), true));
        assert_eq!(s.choose(&default).unwrap().pre, 33);
        assert!(!note.exists() && open().0.file == default);

        // Not there: the default one is used, and the choice stays.
        s.choose(&other).unwrap();
        std::fs::rename(dir.join("contest"), dir.join("unplugged")).unwrap();
        let (s, warnings) = open();
        assert!(warnings[0].contains("could not be opened") && warnings.len() == 1, "{warnings:?}");
        assert_eq!((&s.file, s.missing.as_ref()), (&default, Some(&other)));
        std::fs::rename(dir.join("unplugged"), dir.join("contest")).unwrap();
        assert_eq!(open().0.file, other);

        // Nothing else is ever taken for a config file.
        for (name, text) in [("notes.txt", "73"), ("package.json", r#"{ "name": "x", "version": "1", "main": "y" }"#)] {
            std::fs::write(dir.join(name), text).unwrap();
            let e = s.look_up(&path(name)).unwrap_err().to_string();
            assert!(e.ends_with("is not a qsorder config file"), "{e}");
        }
        assert!(s.look_up("contest/config.json").unwrap_err().to_string().contains("full path"));

        // Nor is there a choice with `--config`.
        let (s, _) = Store::open(Some(other.clone()), Map::new());
        assert!(!s.can_choose() && s.look_up("").is_err() && s.choose(&default).is_err());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn upload_needs_consent() {
        let on = Config { upload: true, ..Config::default() };
        assert!(on.validate().is_err());
        assert!(Config { upload_consent: Some("2026-12-15T10:00:00Z".into()), ..on }.validate().is_ok());
        assert!(Config { upload_max_kbps: Some(0), ..Config::default() }.validate().is_err());
        // Files from older versions have no upload settings: uploads stay off.
        let old: Config = serde_json::from_str(r#"{ "pre": 30 }"#).unwrap();
        assert!(!old.upload && old.upload_consent.is_none() && old.upload_max_kbps.is_none());
    }
}
