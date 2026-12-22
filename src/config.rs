//! Settings: defaults, overlaid by the config file, overlaid by command-line flags.

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
    net::{TcpListener, UdpSocket},
    path::{Path, PathBuf},
    sync::Mutex,
};

/// Output rates LAME supports.
const RATES: [u32; 9] = [8000, 11025, 12000, 16000, 22050, 24000, 32000, 44100, 48000];
const MAX_ROLL: u32 = 600;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Seconds of audio kept before the QSO timestamp.
    pub pre: u32,
    /// Seconds of audio kept after the QSO timestamp (the delay before writing).
    pub post: u32,
    /// Input device: index, name or part of the name. `None` is the system default.
    pub device: Option<String>,
    pub so2r: bool,
    /// Also record everything into hourly files.
    pub continuous: bool,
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
    /// Look for a newer release on GitHub once a day (not the Microsoft Store version).
    pub check_updates: bool,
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
            pre: 25,
            post: 20,
            device: None,
            so2r: false,
            continuous: false,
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
            check_updates: true,
        }
    }
}

impl Config {
    /// Ring length: the whole clip plus slack for late timers.
    pub fn buffer_secs(&self) -> u32 {
        self.pre + self.post + 10
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(self.pre <= MAX_ROLL && self.post <= MAX_ROLL, "recording times are limited to {MAX_ROLL} s");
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
        let startup = |c: &Config| (c.hot_key, c.gui_port, c.gui_lan, c.debug, c.remote_new_key);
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

/// The config file plus this run's command-line overrides, which are never written to the file.
pub struct Store {
    pub file: PathBuf,
    pub overrides: Map<String, Value>,
    saved: Mutex<Config>,
}

impl Store {
    /// Also returns a warning when the file was unusable and defaults were taken instead.
    pub fn load(file: PathBuf, overrides: Map<String, Value>) -> (Self, Option<String>) {
        let (saved, warning) = match read(&file) {
            Ok(c) => (c, None),
            Err(e) => {
                let bad = file.with_extension("json.bad");
                std::fs::rename(&file, &bad).ok();
                (Config::default(), Some(format!("settings reset to defaults, old file is {}: {e:#}", bad.display())))
            }
        };
        (Self { file, overrides, saved: Mutex::new(saved) }, warning)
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
        let old = saved.with(&self.overrides)?;
        let next = saved.with(patch)?;
        let new = next.with(&self.overrides)?;
        new.validate()?;
        std::fs::create_dir_all(&new.dir).with_context(|| format!("output folder {}", new.dir.display()))?;
        if new.port != old.port {
            UdpSocket::bind(("0.0.0.0", new.port)).with_context(|| format!("UDP port {}", new.port))?;
        }
        if new.gui_port != old.gui_port {
            TcpListener::bind(("127.0.0.1", new.gui_port)).with_context(|| format!("GUI port {}", new.gui_port))?;
        }
        write(&self.file, &next).with_context(|| format!("saving {}", self.file.display()))?;
        *saved = next;
        Ok(new)
    }
}

fn read(file: &Path) -> Result<Config> {
    let text = match std::fs::read_to_string(file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Config::default()),
        r => r?,
    };
    let c: Config = serde_json::from_str(&text)?;
    c.validate()?;
    Ok(c)
}

/// Writes a temporary file first so a crash never leaves half a config.
fn write(file: &Path, c: &Config) -> Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = file.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(c)?)?;
    Ok(std::fs::rename(tmp, file)?)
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

        std::fs::write(&file, "{ nope").unwrap();
        let (s, warn) = Store::load(file, Map::new());
        assert!(warn.is_some() && s.effective().unwrap() == Config::default());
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
