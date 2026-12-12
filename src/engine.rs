//! Turns N1MM packets and manual triggers into MP3 clips; optional continuous recording.

use crate::{
    config::Config,
    encode::{Channels, Mp3, write_clip},
    n1mm::{self, Contact, Dedup},
    ring::{Ring, peak_db},
};
use chrono::{DateTime, Datelike, TimeDelta, Timelike, Utc};
use serde::Serialize;
use std::{
    collections::VecDeque,
    io::ErrorKind,
    net::UdpSocket,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

#[derive(Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Info,
    Warn,
    Error,
}

/// A recording, as listed in the GUI.
#[derive(Clone, Serialize)]
pub struct Clip {
    pub call: String,
    pub band: String,
    pub mode: String,
    pub contest: String,
    /// Length and peak level; `None` while a continuous file is being written.
    pub secs: Option<f32>,
    pub peak_db: Option<f32>,
    #[serde(skip)]
    pub path: PathBuf,
}

#[derive(Clone, Serialize)]
pub struct Event {
    /// Counts up from 1.
    pub id: u64,
    pub time: String,
    pub level: Level,
    pub text: String,
    pub clip: Option<Clip>,
}

const MAX_EVENTS: usize = 500;

pub struct Engine {
    cfg: Mutex<Config>,
    pub ring: Arc<Mutex<Ring>>,
    events: Mutex<VecDeque<Event>>,
    dedup: Mutex<Dedup>,
    pending: AtomicUsize,
}

/// Locks a mutex even if another thread panicked while holding it.
pub fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn sanitize(s: &str) -> String {
    s.chars().map(|c| if r#"/\:*?"<>|"#.contains(c) || c.is_control() { '-' } else { c }).collect()
}

/// `<contest>_<year>/<call>_de_<mycall>_<contest>_<mode>_<YYYYMMDD_HHMMSS>Z_<band>MHz.mp3`,
/// the 2.x naming that N1MM's log playback expects.
pub fn clip_path(c: &Contact) -> PathBuf {
    let dir = sanitize(&format!("{}_{}", c.contest, c.time.year()));
    let name = format!(
        "{}_de_{}_{}_{}_{}Z_{}MHz.mp3",
        c.call,
        c.mycall,
        c.contest,
        c.mode,
        c.time.format("%Y%m%d_%H%M%S"),
        c.band
    );
    Path::new(&dir).join(sanitize(&name))
}

impl Engine {
    pub fn new(cfg: Config, ring: Arc<Mutex<Ring>>) -> Arc<Self> {
        Arc::new(Self {
            cfg: Mutex::new(cfg),
            ring,
            events: Mutex::default(),
            dedup: Mutex::default(),
            pending: AtomicUsize::new(0),
        })
    }

    pub fn cfg(&self) -> Config {
        lock(&self.cfg).clone()
    }

    /// Applies new settings right away (except those only read at startup).
    pub fn set_cfg(&self, cfg: Config) {
        lock(&self.ring).grow(cfg.buffer_secs());
        *lock(&self.cfg) = cfg;
    }

    /// Clips that are still waiting for their audio or being written.
    pub fn pending(&self) -> usize {
        self.pending.load(Ordering::SeqCst)
    }

    /// Prints a console line and keeps it for the GUI.
    pub fn log(&self, level: Level, text: String, clip: Option<Clip>) {
        let time = Utc::now().format("%m-%d %H:%M:%S").to_string();
        println!("{time} {text}");
        let mut ev = lock(&self.events);
        if ev.len() == MAX_EVENTS {
            ev.pop_front();
        }
        let id = ev.back().map_or(1, |e| e.id + 1);
        ev.push_back(Event { id, time, level, text, clip });
    }

    /// Events newer than `id`, oldest first.
    pub fn events_since(&self, id: u64) -> Vec<Event> {
        lock(&self.events).iter().filter(|e| e.id > id).cloned().collect()
    }

    /// File of the recording announced by event `id`.
    pub fn clip_file(&self, id: u64) -> Option<PathBuf> {
        lock(&self.events).iter().find(|e| e.id == id)?.clip.as_ref().map(|c| c.path.clone())
    }

    /// Handles one UDP datagram from the logger.
    pub fn on_packet(self: &Arc<Self>, data: &[u8], now: DateTime<Utc>) {
        if !lock(&self.dedup).is_new(data) {
            return;
        }
        let Some(c) = n1mm::parse(&String::from_utf8_lossy(data), now) else {
            log::debug!("ignored packet: {}", String::from_utf8_lossy(data));
            return;
        };
        let cfg = self.cfg();
        let what = format!("{} {} {}", c.call, c.band, c.mode);
        let age = (now - c.time).num_seconds();
        if cfg.station.is_some_and(|s| s != c.station) {
            self.log(Level::Info, format!("{what} ignored: station {}", c.station), None);
        } else if cfg.radio.is_some_and(|r| r != c.radio) {
            self.log(Level::Info, format!("{what} ignored: radio {}", c.radio), None);
        } else if age.abs() > cfg.post as i64 {
            self.log(Level::Warn, format!("{what} ignored: logged {age}s from now, check the PC clock"), None);
        } else {
            let ch = match (cfg.so2r, c.radio) {
                (true, 1) => Channels::Left,
                (true, 2) => Channels::Right,
                _ => Channels::Stereo,
            };
            self.log(Level::Info, format!("QSO {what}"), None);
            let end = c.time + TimeDelta::seconds(cfg.post as i64);
            let start = c.time - TimeDelta::seconds(cfg.pre as i64);
            self.clip(start, end, c, ch);
        }
    }

    /// Saves the last `pre + post` seconds right away (hotkey / GUI button).
    pub fn record_now(self: &Arc<Self>) {
        let (now, cfg) = (Utc::now(), self.cfg());
        let c = Contact {
            call: "HOTKEY".into(),
            mycall: "AUDIO".into(),
            mode: "RF".into(),
            band: "0".into(),
            contest: "AUDIO".into(),
            station: 0,
            radio: 0,
            time: now,
        };
        let start = now - TimeDelta::seconds((cfg.pre + cfg.post) as i64);
        self.clip(start, now, c, Channels::Stereo);
    }

    /// Writes `[start, end)` to the contact's file once the wall clock has passed `end`.
    fn clip(self: &Arc<Self>, start: DateTime<Utc>, end: DateTime<Utc>, c: Contact, ch: Channels) {
        let me = Arc::clone(self);
        let rel = clip_path(&c);
        self.pending.fetch_add(1, Ordering::SeqCst);
        thread::spawn(move || {
            // Half a second of margin so the capture callback has delivered `end`.
            let wait = end + TimeDelta::milliseconds(500) - Utc::now();
            thread::sleep(wait.to_std().unwrap_or_default());
            let (frames, rate) = {
                let ring = lock(&me.ring);
                match (ring.frame_at(start), ring.frame_at(end)) {
                    (Some(a), Some(b)) => (ring.read(a, b), ring.rate()),
                    _ => (Vec::new(), ring.rate()),
                }
            };
            let secs = frames.len() as f32 / rate as f32;
            let db = peak_db(&frames);
            let cfg = me.cfg();
            let path = cfg.dir.join(&rel);
            let silent = db < -60.0;
            let warn = if silent { " SILENT? check the input device" } else { "" };
            let title = rel.file_stem().unwrap_or_default().to_string_lossy().into_owned();
            let res = if frames.is_empty() {
                Err(anyhow::anyhow!("no audio captured"))
            } else {
                write_clip(&path, rate, cfg.rate, ch, &frames, &title, &end.year().to_string())
            };
            match res {
                Ok(()) => {
                    let level = if silent { Level::Warn } else { Level::Info };
                    let text = format!("saved {secs:.0}s peak {db:.0} dBFS{warn} {}", rel.display());
                    let (call, band, mode, contest) = (c.call, c.band, c.mode, c.contest);
                    let clip = Clip { call, band, mode, contest, secs: Some(secs), peak_db: Some(db), path };
                    me.log(level, text, Some(clip));
                }
                Err(e) => me.log(Level::Error, format!("FAILED {}: {e:#}", rel.display()), None),
            }
            me.pending.fetch_sub(1, Ordering::SeqCst);
        });
    }

    /// Receives logger packets forever on the configured port, following changes to it.
    pub fn serve_udp(self: &Arc<Self>) {
        let mut failed = None;
        loop {
            let port = self.cfg().port;
            match UdpSocket::bind(("0.0.0.0", port)) {
                Ok(sock) => {
                    if failed.take().is_some() {
                        self.log(Level::Info, format!("listening on UDP port {port}"), None);
                    }
                    self.listen(&sock, Some(port));
                }
                Err(e) => {
                    if failed != Some(port) {
                        let text = format!("UDP port {port}: {e} (is another qsorder or N1MM plugin running?)");
                        self.log(Level::Error, text, None);
                        failed = Some(port);
                    }
                    thread::sleep(Duration::from_secs(2));
                }
            }
        }
    }

    /// Receives packets on `sock`, until the configured port is no longer `port` (if given).
    pub fn listen(self: &Arc<Self>, sock: &UdpSocket, port: Option<u16>) {
        sock.set_read_timeout(Some(Duration::from_millis(500))).ok();
        let mut buf = vec![0u8; 65536];
        while port.is_none_or(|p| p == lock(&self.cfg).port) {
            match sock.recv(&mut buf) {
                Ok(n) => self.on_packet(&buf[..n], Utc::now()),
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(e) => log::warn!("udp: {e}"),
            }
        }
    }

    /// While enabled, records everything into hourly files under `AUDIO_<year>/`. Runs forever.
    pub fn continuous(self: &Arc<Self>) {
        let fail = |e: anyhow::Error| self.log(Level::Error, format!("continuous: {e:#}"), None);
        let mut cur: Option<(Mp3, u32, u32)> = None; // encoder, hour, rate
        let mut cursor = lock(&self.ring).written();
        loop {
            thread::sleep(Duration::from_secs(1));
            let (now, cfg) = (Utc::now(), self.cfg());
            if !cfg.continuous {
                cursor = lock(&self.ring).written();
                if let Some((mp3, ..)) = cur.take() {
                    mp3.finish().unwrap_or_else(fail);
                    self.log(Level::Info, "continuous: stopped".into(), None);
                }
                continue;
            }
            let (frames, rate, oldest) = {
                let ring = lock(&self.ring);
                if ring.written() < cursor {
                    cursor = ring.written(); // device switched, ring was replaced
                }
                let f = ring.read(cursor, ring.written());
                (f, ring.rate(), ring.oldest())
            };
            if oldest > cursor {
                let lost = (oldest - cursor) / rate as u64;
                self.log(Level::Warn, format!("continuous: lost {lost}s of audio"), None);
            }
            cursor = cursor.max(oldest) + frames.len() as u64;
            if cur.as_ref().is_some_and(|(_, h, r)| *h != now.hour() || *r != rate) {
                let (mp3, ..) = cur.take().unwrap();
                mp3.finish().unwrap_or_else(fail);
            }
            if cur.is_none() {
                let dir = cfg.dir.join(format!("AUDIO_{}", now.year()));
                let mut path = dir.join(format!("CONTEST_AUDIO_{}Z.mp3", now.format("%Y%m%d_%H%M")));
                if path.exists() {
                    // Restarted within the same minute: don't overwrite the first file.
                    path = dir.join(format!("CONTEST_AUDIO_{}Z.mp3", now.format("%Y%m%d_%H%M%S")));
                }
                let title = "Qsorder Contest Recording";
                match Mp3::create(&path, rate, cfg.rate, Channels::Stereo, title, &now.year().to_string()) {
                    Ok(mp3) => {
                        let text = format!("continuous: recording {}", path.display());
                        let clip = Clip {
                            call: "CONTINUOUS".into(),
                            band: String::new(),
                            mode: String::new(),
                            contest: String::new(),
                            secs: None,
                            peak_db: None,
                            path,
                        };
                        self.log(Level::Info, text, Some(clip));
                        cur = Some((mp3, now.hour(), rate));
                    }
                    Err(e) => fail(e),
                }
            }
            if let Some((mp3, ..)) = cur.as_mut()
                && let Err(e) = mp3.write(&frames)
            {
                fail(e);
                cur = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names_match_2x() {
        let c = n1mm::parse(include_str!("../tests/udp-test-packet.xml"), Utc::now()).unwrap();
        assert_eq!(
            clip_path(&c),
            Path::new("OKOMDX_DX_2016").join("UT0UM_de_K3IT_OKOMDX_DX_CW_20160415_024745Z_14MHz.mp3")
        );
        assert_eq!(sanitize("K3IT/P: a?"), "K3IT-P- a-");
    }
}
