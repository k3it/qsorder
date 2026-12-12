//! Turns N1MM packets and manual triggers into MP3 clips; optional continuous recording.

use crate::{
    encode::{write_clip, Channels, Mp3},
    n1mm::{self, Contact, Dedup},
    ring::{peak_db, Ring},
};
use chrono::{DateTime, Datelike, TimeDelta, Timelike, Utc};
use serde::Serialize;
use std::{
    collections::VecDeque,
    net::UdpSocket,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

#[derive(Clone, Debug, Serialize)]
pub struct Config {
    /// Seconds of audio kept before the QSO timestamp.
    pub pre: u32,
    /// Seconds of audio kept after the QSO timestamp (the delay before writing).
    pub post: u32,
    pub so2r: bool,
    pub station: Option<u32>,
    pub radio: Option<u32>,
    pub dir: PathBuf,
    /// MP3 sample rate.
    pub rate: u32,
}

impl Config {
    /// Ring length: the whole clip plus slack for late timers.
    pub fn buffer_secs(&self) -> u32 {
        self.pre + self.post + 10
    }
}

#[derive(Clone, Serialize)]
pub struct Event {
    pub time: String,
    pub text: String,
    /// Path of the written file, relative to the output directory.
    pub file: Option<String>,
}

pub struct Engine {
    pub cfg: Config,
    pub ring: Arc<Mutex<Ring>>,
    events: Mutex<VecDeque<Event>>,
    dedup: Mutex<Dedup>,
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
        Arc::new(Self { cfg, ring, events: Mutex::default(), dedup: Mutex::default() })
    }

    /// Prints a console line and keeps it for the GUI.
    pub fn log(&self, text: String, file: Option<&Path>) {
        let time = Utc::now().format("%m-%d %H:%M:%S").to_string();
        println!("{time} {text}");
        let mut ev = lock(&self.events);
        if ev.len() == 50 {
            ev.pop_front();
        }
        ev.push_back(Event { time, text, file: file.map(|f| f.to_string_lossy().replace('\\', "/")) });
    }

    pub fn events(&self) -> Vec<Event> {
        lock(&self.events).iter().rev().cloned().collect()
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
        let what = format!("{} {} {}", c.call, c.band, c.mode);
        let age = (now - c.time).num_seconds();
        if self.cfg.station.is_some_and(|s| s != c.station) {
            self.log(format!("{what} ignored: station {}", c.station), None);
        } else if self.cfg.radio.is_some_and(|r| r != c.radio) {
            self.log(format!("{what} ignored: radio {}", c.radio), None);
        } else if age.abs() > self.cfg.post as i64 {
            self.log(format!("{what} ignored: logged {age}s from now, check the PC clock"), None);
        } else {
            let ch = match (self.cfg.so2r, c.radio) {
                (true, 1) => Channels::Left,
                (true, 2) => Channels::Right,
                _ => Channels::Stereo,
            };
            self.log(format!("QSO {what}"), None);
            let end = c.time + TimeDelta::seconds(self.cfg.post as i64);
            let start = c.time - TimeDelta::seconds(self.cfg.pre as i64);
            self.clip(start, end, clip_path(&c), ch);
        }
    }

    /// Saves the last `pre + post` seconds right away (hotkey / GUI button).
    pub fn record_now(self: &Arc<Self>) {
        let now = Utc::now();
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
        let start = now - TimeDelta::seconds((self.cfg.pre + self.cfg.post) as i64);
        self.clip(start, now, clip_path(&c), Channels::Stereo);
    }

    /// Writes `[start, end)` to `rel` once the wall clock has passed `end`.
    fn clip(self: &Arc<Self>, start: DateTime<Utc>, end: DateTime<Utc>, rel: PathBuf, ch: Channels) {
        let me = Arc::clone(self);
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
            let warn = if db < -60.0 { " SILENT? check the input device" } else { "" };
            let title = rel.file_stem().unwrap_or_default().to_string_lossy().into_owned();
            let res = if frames.is_empty() {
                Err(anyhow::anyhow!("no audio captured"))
            } else {
                write_clip(&me.cfg.dir.join(&rel), rate, me.cfg.rate, ch, &frames, &title, &end.year().to_string())
            };
            match res {
                Ok(()) => me.log(format!("saved {secs:.0}s peak {db:.0} dBFS{warn} {}", rel.display()), Some(&rel)),
                Err(e) => me.log(format!("FAILED {}: {e:#}", rel.display()), None),
            }
        });
    }

    /// Receives logger packets forever.
    pub fn listen(self: &Arc<Self>, sock: UdpSocket) {
        let mut buf = vec![0u8; 65536];
        loop {
            match sock.recv(&mut buf) {
                Ok(n) => self.on_packet(&buf[..n], Utc::now()),
                Err(e) => log::warn!("udp: {e}"),
            }
        }
    }

    /// Records everything into hourly files under `AUDIO_<year>/`. Runs forever.
    pub fn continuous(self: &Arc<Self>) {
        let mut cur: Option<(Mp3, u32, u32)> = None; // encoder, hour, rate
        let mut cursor = lock(&self.ring).written();
        loop {
            thread::sleep(Duration::from_secs(1));
            let now = Utc::now();
            let (frames, rate, oldest) = {
                let ring = lock(&self.ring);
                if ring.written() < cursor {
                    cursor = ring.written(); // device switched, ring was replaced
                }
                let f = ring.read(cursor, ring.written());
                (f, ring.rate(), ring.oldest())
            };
            if oldest > cursor {
                self.log(format!("continuous: lost {}s of audio", (oldest - cursor) / rate as u64), None);
            }
            cursor = cursor.max(oldest) + frames.len() as u64;
            if cur.as_ref().is_some_and(|(_, h, r)| *h != now.hour() || *r != rate) {
                let (mp3, ..) = cur.take().unwrap();
                if let Err(e) = mp3.finish() {
                    self.log(format!("continuous: {e:#}"), None);
                }
            }
            if cur.is_none() {
                let rel = PathBuf::from(format!("AUDIO_{}", now.year()))
                    .join(format!("CONTEST_AUDIO_{}Z.mp3", now.format("%Y%m%d_%H%M")));
                let title = "Qsorder Contest Recording";
                let year = now.year().to_string();
                match Mp3::create(&self.cfg.dir.join(&rel), rate, self.cfg.rate, Channels::Stereo, title, &year) {
                    Ok(mp3) => {
                        self.log(format!("continuous: recording {}", rel.display()), Some(&rel));
                        cur = Some((mp3, now.hour(), rate));
                    }
                    Err(e) => self.log(format!("continuous: {e:#}"), None),
                }
            }
            if let Some((mp3, ..)) = cur.as_mut() {
                if let Err(e) = mp3.write(&frames) {
                    self.log(format!("continuous: {e:#}"), None);
                    cur = None;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names_match_2x() {
        let c = n1mm::parse(include_str!("../test/udp-test-packet.xml"), Utc::now()).unwrap();
        assert_eq!(
            clip_path(&c),
            Path::new("OKOMDX_DX_2016").join("UT0UM_de_K3IT_OKOMDX_DX_CW_20160415_024745Z_14MHz.mp3")
        );
        assert_eq!(sanitize("K3IT/P: a?"), "K3IT-P- a-");
    }
}
