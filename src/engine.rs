//! Turns N1MM packets and manual triggers into MP3 clips; optional continuous recording.

use crate::{
    clock::Clocks,
    config::Config,
    console, crash,
    cut::{self, Cut, History, Qso},
    dropbox::Dropbox,
    encode::{self, Channels, DEFAULT_ARTIST, Mp3, Tags, write_clip},
    full::{self, Hours, Mark},
    logger::{self, Heard},
    n1mm::{self, Contact, Correction, Dedup, Packet},
    ring::{Frame, Ring, frames_to_time, peak_db},
    udp,
    waterfall::{self, QsoMark},
};
use chrono::{DateTime, Datelike, TimeDelta, Timelike, Utc};
use serde::Serialize;
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    io::ErrorKind,
    net::{IpAddr, Ipv4Addr, UdpSocket},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Info,
    Warn,
    Error,
}

/// A recording, as listed in the GUI.
#[derive(Clone, Debug, Serialize)]
pub struct Clip {
    pub call: String,
    pub band: String,
    pub mode: String,
    pub contest: String,
    /// Length and peak level; `None` while a continuous file is being written.
    pub secs: Option<f32>,
    pub peak_db: Option<f32>,
    /// Of one that was condensed: whether it is full now.
    pub full: Option<bool>,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub corrected: Option<Corrected>,
}

/// A recording listed before that has another name now.
#[derive(Clone, Serialize)]
pub struct Corrected {
    /// The event that announced it.
    pub id: u64,
    pub clip: Clip,
}

const MAX_EVENTS: usize = 500;
/// QSOs marked on the waterfall, and for how many seconds: longer than one stays on the widest screen.
const MAX_MARKS: usize = 20;
const MARK_SECS: u64 = 40;
/// Rescoring a contest may send an edit of each QSO.
const MAX_CORRECTIONS: usize = 20_000;
/// N1MM timestamps are whole seconds, so a QSO may look up to a second older than it is. Also
/// allows for small clock differences between networked PCs.
const CLOCK_SLACK: i64 = 2;
/// How long shutting down may take when the console is closed (Windows allows about 5 s),
const QUICK_EXIT: Duration = Duration::from_secs(2);
/// and how long it waits for a disk that does not answer otherwise.
const SLOW_DISK: Duration = Duration::from_secs(30);
/// Seconds until the continuous recording tries again after a failure, longer each time: a full
/// disk must not fill the log or leave a file for each try.
const RETRY: [u32; 5] = [2, 5, 10, 30, 60];
/// The hourly file ends, and another one begins, if its time is off by more than this.
const JUMP: TimeDelta = TimeDelta::seconds(2);
/// Tests run faster.
const SECOND: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 1000 });
const MINUTE: Duration = Duration::from_millis(if cfg!(test) { 40 } else { 60_000 });

/// News about a QSO clip, for the uploader.
pub enum ClipNews<'a> {
    /// It is written. `silent`: there is no sound in it.
    Saved { path: &'a Path, silent: bool },
    /// Its QSO was corrected in the log, so it has another name now.
    Renamed { from: &'a Path, to: &'a Path },
    /// It was condensed and is full now, or the other way round.
    Changed { path: &'a Path },
}

/// What is done about QSO clips.
type ClipHook = Box<dyn Fn(ClipNews) + Send + Sync>;
/// Shows an urgent message outside the GUI.
type AlertHook = Box<dyn Fn(Alert, &str) + Send + Sync>;

/// What an urgent message is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Alert {
    /// Nothing is being recorded, for want of an audio input.
    InputLost,
    /// Recording again.
    InputBack,
    /// Recording, but not from the usual input.
    InputAway,
    /// The system's default input is another one now; the recording goes on as before.
    DefaultInput,
    /// A recording was not saved.
    Clip,
    /// A recording is silent.
    Silent,
    /// The continuous recording has stopped for now.
    Continuous,
    /// The logger's port cannot be used.
    Port,
    /// The times of the QSOs do not match the clock.
    Clock,
    /// A part of qsorder failed.
    Bug,
}

impl Alert {
    /// After one is shown, others about the same thing are only logged for this long.
    fn quiet(self) -> Duration {
        match self {
            Alert::InputLost | Alert::InputBack | Alert::InputAway | Alert::DefaultInput => Duration::ZERO,
            Alert::Silent | Alert::Clock => MINUTE * 60,
            _ => MINUTE * 10,
        }
    }
}

#[derive(Default)]
struct Alerts {
    /// The last one of each kind.
    shown: Vec<(Alert, Instant)>,
    /// Raised at start, before there was anything to show them.
    early: Vec<(Alert, String)>,
}

pub struct Engine {
    cfg: Mutex<Config>,
    pub ring: Arc<Mutex<Ring>>,
    events: Mutex<VecDeque<Event>>,
    dedup: Mutex<Dedup>,
    clips: Mutex<Clips>,
    /// Wakes the waiting clips when `Clips::closed` is set.
    closed: Condvar,
    /// Files being written, so two clips never share a name.
    writing: Mutex<HashSet<PathBuf>>,
    /// Held while a written recording is renamed, or made full or condensed.
    changing: Mutex<()>,
    /// Edits of QSOs whose recordings are written. The first is being dealt with.
    corrections: Mutex<VecDeque<Correction>>,
    /// Continuous recording is asked to end its file and pause, and confirms with `paused`.
    hold: AtomicBool,
    paused: AtomicBool,
    continuous_running: AtomicBool,
    /// How the time goes in the hourly file that is being written.
    tape: Mutex<Option<Tape>>,
    /// Told about each QSO clip once it is written (the uploader).
    on_qso_clip: OnceLock<ClipHook>,
    /// Called with messages that must not wait until somebody looks at the GUI.
    on_alert: OnceLock<AlertHook>,
    alerts: Mutex<Alerts>,
    /// When the last QSO came that was recorded.
    last_qso: Mutex<Option<Instant>>,
    senders: Mutex<Senders>,
    heard: Mutex<Heard>,
    clocks: Mutex<Clocks>,
    /// What the logger tells about its radios, for condensed recordings.
    history: Mutex<History>,
    /// The last QSOs, for the waterfall.
    marked: Mutex<VecDeque<Marked>>,
    /// Dropbox on this computer; tests set another one before it is used.
    pub dropbox: OnceLock<Dropbox>,
    /// The log has told that recordings go to the site through Dropbox too.
    dropbox_told: AtomicBool,
}

/// A QSO to mark on the waterfall. By frames and not by the time, so that the marks stay where they are
/// in the sound when the clock of the sound card is a little off.
struct Marked {
    /// Its clip.
    id: u64,
    contact: Contact,
    logged: At,
    /// The first frame of a condensed recording, and the one after the last.
    span: Option<(u64, u64)>,
}

/// Which audio goes into a clip.
enum Part {
    /// From the first time to the second one.
    Fixed(DateTime<Utc>, DateTime<Utc>),
    /// What belongs to this QSO, as far as the logger tells.
    Condensed(cut::Source, Qso),
}

/// The clips that wait for the end of their audio, or are being written.
#[derive(Default)]
struct Clips {
    waiting: BTreeMap<u64, Contact>,
    last_id: u64,
    /// When quitting: no new ones, and those waiting are saved at once with the audio so far.
    closed: bool,
}

/// Which computers sent the QSOs that were recorded since qsorder started. The logger's packets carry no
/// password, and a correction renames recordings here and on the site: only the computer that sent
/// a QSO may correct it, or this one, which is always `LOCALHOST` here.
#[derive(Default)]
struct Senders {
    /// Sent the first one. It may also correct QSOs of earlier sessions.
    first: Option<IpAddr>,
    /// By call and time.
    of: HashMap<(String, DateTime<Utc>), IpAddr>,
    /// When the log last told about a correction from another one.
    refused: Option<Instant>,
}

impl Senders {
    fn sent(&mut self, c: &Contact, from: IpAddr) {
        self.first.get_or_insert(from);
        self.of.entry((c.call.clone(), c.time)).or_insert(from);
    }

    /// Whether `from` may make this correction. If so, it may correct the QSO again.
    fn may(&mut self, fix: &Correction, from: IpAddr) -> bool {
        let sender = self.of.get(&(fix.old_call.clone(), fix.old_time)).copied();
        let may = from == Ipv4Addr::LOCALHOST || sender.or(self.first) == Some(from);
        if may && let Some(sender) = sender {
            self.of.entry((fix.contact.call.clone(), fix.contact.time)).or_insert(sender);
        }
        may
    }
}

/// `LOCALHOST` for any address of this computer. N1MM may send to its own network address, or to all
/// computers of the network.
fn sender(ip: IpAddr) -> IpAddr {
    let own = ip.is_loopback() || !ip.is_unspecified() && !ip.is_multicast() && UdpSocket::bind((ip, 0)).is_ok();
    if own { Ipv4Addr::LOCALHOST.into() } else { ip }
}

/// When the frames of an hourly file were captured. A sound card's clock is off by up to a second in an
/// hour, and the file follows that clock. The recordings cut meanwhile get their times from here too,
/// so they agree with it to the sample.
#[derive(Clone, Copy)]
struct Tape {
    ring: u64,
    rate: u32,
    /// The first frame in the file, and its time.
    frame: u64,
    time: DateTime<Utc>,
}

impl Tape {
    fn time_at(&self, frame: u64) -> DateTime<Utc> {
        self.time + frames_to_time(frame as i64 - self.frame as i64, self.rate)
    }
}

/// A frame of a ring.
#[derive(Clone, Copy)]
struct At {
    ring: u64,
    frame: u64,
}

/// Audio from the ring for the hourly file.
struct New {
    frames: Vec<Frame>,
    /// Where it begins, and how much was lost before that.
    at: Tape,
    lost: u64,
}

/// The hourly file of the continuous recording.
struct Hourly {
    mp3: Mp3,
    path: PathBuf,
    hour: u32,
    tape: Tape,
    since: Instant,
    /// It holds audio, and is listed in the GUI.
    listed: bool,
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
    let name = format!(
        "{}_de_{}_{}_{}_{}Z_{}MHz.mp3",
        c.call,
        c.mycall,
        c.contest,
        c.mode,
        c.time.format("%Y%m%d_%H%M%S"),
        c.band
    );
    contest_dir(&c.contest, c.time).join(sanitize(&name))
}

/// Where the hourly files of a year are, in the output folder.
pub fn hourly_dir(dir: &Path, year: i32) -> PathBuf {
    dir.join(format!("AUDIO_{year}"))
}

fn contest_dir(contest: &str, time: DateTime<Utc>) -> PathBuf {
    sanitize(&format!("{contest}_{}", time.year())).into()
}

/// The tags of a logged contact's recording: it is filed under the operator's call and the contest.
fn tags_of<'a>(c: &'a Contact, title: &'a str, year: &'a str) -> Tags<'a> {
    Tags { title, artist: &c.mycall, album: &c.contest, year, run: c.run, times: "" }
}

impl Engine {
    pub fn new(cfg: Config, ring: Arc<Mutex<Ring>>) -> Arc<Self> {
        Arc::new(Self {
            cfg: Mutex::new(cfg),
            ring,
            events: Mutex::default(),
            dedup: Mutex::default(),
            clips: Mutex::default(),
            closed: Condvar::new(),
            writing: Mutex::default(),
            changing: Mutex::default(),
            corrections: Mutex::default(),
            hold: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            continuous_running: AtomicBool::new(false),
            tape: Mutex::default(),
            on_qso_clip: OnceLock::new(),
            on_alert: OnceLock::new(),
            alerts: Mutex::default(),
            last_qso: Mutex::default(),
            senders: Mutex::default(),
            heard: Mutex::default(),
            clocks: Mutex::default(),
            history: Mutex::default(),
            marked: Mutex::default(),
            dropbox: OnceLock::new(),
            dropbox_told: AtomicBool::new(false),
        })
    }

    /// Whether `path`, a recording or the output folder, is in a folder that the site reads through
    /// Dropbox.
    pub fn in_dropbox(&self, path: &Path) -> bool {
        self.dropbox.get_or_init(Dropbox::here).holds(path)
    }

    /// Tells once, if uploads are on, that the recordings go to the site through Dropbox too.
    pub fn warn_of_dropbox(&self) {
        let cfg = self.cfg();
        if cfg.upload && self.in_dropbox(&cfg.dir) && !self.dropbox_told.swap(true, Ordering::SeqCst) {
            let text = "the output folder is in the Dropbox folder that the site reads, so each QSO gets there two \
                        ways. One is enough: turn off Share QSOs, or choose another output folder in Config";
            self.log(Level::Warn, text.into(), None);
        }
    }

    pub fn cfg(&self) -> Config {
        lock(&self.cfg).clone()
    }

    /// Applies new settings right away (except those only read at startup).
    pub fn set_cfg(&self, cfg: Config) {
        let secs = cfg.buffer_secs();
        let rate = {
            let ring = lock(&self.ring);
            (ring.secs() < secs).then(|| ring.rate())
        };
        if let Some(rate) = rate {
            // The new buffer is made outside the lock, so the capture callback waits only for the copy.
            let buf = Ring::buffer(rate, secs);
            lock(&self.ring).grow_into(buf, secs);
        }
        *lock(&self.cfg) = cfg;
    }

    /// Sets what is done with each QSO clip once it is written. Hotkey and Snap clips and
    /// continuous recordings never reach it. Only the first call counts.
    pub fn set_on_qso_clip(&self, f: impl Fn(ClipNews) + Send + Sync + 'static) {
        self.on_qso_clip.set(Box::new(f)).ok();
    }

    /// Sets how urgent messages are shown outside the GUI (the desktop app's notifications),
    /// beginning with those from the start of the program. Only the first call counts.
    pub fn set_on_alert(&self, f: impl Fn(Alert, &str) + Send + Sync + 'static) {
        self.on_alert.set(Box::new(f)).ok();
        for (about, text) in std::mem::take(&mut lock(&self.alerts).early) {
            self.show(about, &text);
        }
    }

    /// Logs an urgent message, and shows it outside the GUI if that is set up.
    pub fn alert(&self, about: Alert, level: Level, text: String) {
        self.notify(about, &text);
        self.log(level, text, None);
    }

    /// Shows a message outside the GUI, unless there was one about the same thing just now.
    fn notify(&self, about: Alert, text: &str) {
        let mut a = lock(&self.alerts);
        if a.shown.iter().any(|(k, t)| *k == about && t.elapsed() < about.quiet()) {
            return;
        }
        a.shown.retain(|(k, _)| *k != about);
        a.shown.push((about, Instant::now()));
        if self.on_alert.get().is_none() {
            if a.early.len() < 10 {
                a.early.push((about, text.to_owned()));
            }
            return;
        }
        drop(a);
        self.show(about, text);
    }

    fn show(&self, about: Alert, text: &str) {
        if let Some(f) = self.on_alert.get() {
            f(about, text);
        }
    }

    /// When the last QSO came that was recorded.
    pub fn last_qso(&self) -> Option<Instant> {
        *lock(&self.last_qso)
    }

    /// Whether the logger is heard, for the GUI.
    pub fn logger(&self) -> logger::Status {
        let port = lock(&self.cfg).port;
        lock(&self.heard).status(port, Instant::now())
    }

    /// Compares this computer's clock with a server's: it told `server` (Unix seconds) in answer to a
    /// request made at `asked`. This moves no recordings, so it is only logged and shown in the GUI.
    pub fn internet_time(&self, server: i64, asked: DateTime<Utc>) {
        let news = lock(&self.clocks).internet(server, asked, Utc::now(), Instant::now());
        if let Some((level, text)) = news {
            self.log(level, text, None);
        }
    }

    /// What is wrong with the clocks now, for the GUI.
    pub fn clock_trouble(&self) -> Option<String> {
        lock(&self.clocks).trouble(Utc::now(), Instant::now())
    }

    /// Clips that are still waiting for their audio or being written.
    pub fn pending(&self) -> usize {
        lock(&self.clips).waiting.len()
    }

    /// Notes where in the audio a QSO was logged: now.
    fn mark_logged(&self, id: u64, contact: Contact) {
        let logged = {
            let ring = lock(&self.ring);
            let Some(frame) = ring.frame_at(Utc::now()) else { return };
            At { ring: ring.id(), frame }
        };
        let mut marked = lock(&self.marked);
        if marked.len() == MAX_MARKS {
            marked.pop_front();
        }
        marked.push_back(Marked { id, contact, logged, span: None });
    }

    /// Notes where its condensed recording begins, and how many frames it has.
    fn mark_span(&self, id: u64, from: At, len: usize) {
        let mut marked = lock(&self.marked);
        if let Some(m) = marked.iter_mut().find(|m| m.id == id && m.logged.ring == from.ring) {
            m.span = Some((from.frame, from.frame + len as u64));
        }
    }

    /// The QSOs that may still be on the waterfall, oldest first.
    pub fn qso_marks(&self) -> Vec<QsoMark> {
        let (id, rate, written) = {
            let ring = lock(&self.ring);
            (ring.id(), ring.rate(), ring.written())
        };
        let oldest = written.saturating_sub(MARK_SECS * rate as u64);
        let column = |frame| waterfall::column(frame, rate);
        let marked = lock(&self.marked);
        let shown = marked.iter().filter(|m| {
            let last = m.span.map_or(m.logged.frame, |(_, end)| end.max(m.logged.frame));
            m.logged.ring == id && last >= oldest
        });
        shown
            .map(|m| QsoMark {
                call: m.contact.call.clone(),
                logged: column(m.logged.frame),
                start: m.span.map(|(start, _)| column(start)),
                end: m.span.map(|(_, end)| column(end)),
            })
            .collect()
    }

    /// Prints a console line and keeps it for the GUI.
    pub fn log(&self, level: Level, text: String, clip: Option<Clip>) {
        self.add_event(level, text, clip, None);
    }

    fn add_event(&self, level: Level, text: String, clip: Option<Clip>, corrected: Option<Corrected>) {
        let time = Utc::now().format("%m-%d %H:%M:%S").to_string();
        console::line(format!("{time} {text}"));
        let mut ev = lock(&self.events);
        if ev.len() == MAX_EVENTS {
            ev.pop_front();
        }
        let id = ev.back().map_or(1, |e| e.id + 1);
        ev.push_back(Event { id, time, level, text, clip, corrected });
    }

    /// Events newer than `id`, oldest first.
    pub fn events_since(&self, id: u64) -> Vec<Event> {
        lock(&self.events).iter().filter(|e| e.id > id).cloned().collect()
    }

    /// QSO clips still in the event list: event id and file.
    pub fn qso_clips(&self) -> Vec<(u64, PathBuf)> {
        let events = lock(&self.events);
        let qso = |c: &&Clip| c.secs.is_some() && c.call != "HOTKEY";
        events.iter().filter_map(|e| e.clip.as_ref().filter(qso).map(|c| (e.id, c.path.clone()))).collect()
    }

    /// File of the recording announced by event `id`.
    pub fn clip_file(&self, id: u64) -> Option<PathBuf> {
        lock(&self.events).iter().find(|e| e.id == id)?.clip.as_ref().map(|c| c.path.clone())
    }

    /// Handles one UDP datagram from a logger on this computer.
    pub fn on_packet(self: &Arc<Self>, data: &[u8], now: DateTime<Utc>) {
        self.on_packet_from(data, Ipv4Addr::LOCALHOST.into(), now);
    }

    /// Handles one UDP datagram from the logger on the computer with the address `from`.
    pub fn on_packet_from(self: &Arc<Self>, data: &[u8], from: IpAddr, now: DateTime<Utc>) {
        let text = String::from_utf8_lossy(data);
        let packet = n1mm::read(&text, now);
        if let Some(p) = &packet {
            lock(&self.heard).packet(p, Instant::now());
        }
        match packet {
            Some(Packet::New(c)) if lock(&self.dedup).is_new(data) => self.on_contact(c, sender(from), now),
            // The same one twice does no harm, and a QSO may be changed back and forth.
            Some(Packet::Corrected(c)) => self.on_correction(c, sender(from)),
            // Noted even if recordings are not condensed now: that may change before the next QSO.
            Some(Packet::Radio(r)) => lock(&self.history).radio(sender(from), &r, now),
            Some(Packet::Lookup(l)) => lock(&self.history).lookup(sender(from), &l),
            _ => log::debug!("ignored packet: {text}"),
        }
    }

    fn on_contact(self: &Arc<Self>, c: Contact, from: IpAddr, now: DateTime<Utc>) {
        let cfg = self.cfg();
        let what = format!("{} {} {}", c.call, c.band, c.mode);
        let age = (now - c.time).num_seconds();
        if !c.original {
            // Networked N1MM computers pass on each other's contacts; the audio here is not theirs.
            self.log(Level::Info, format!("{what} ignored: relayed from station {}", c.station), None);
        } else if cfg.station.is_some_and(|s| s != c.station) {
            self.log(Level::Info, format!("{what} ignored: station {}", c.station), None);
        } else if cfg.radio.is_some_and(|r| r != c.radio) {
            self.log(Level::Info, format!("{what} ignored: radio {}", c.radio), None);
        } else if age.abs() > cfg.post as i64 + CLOCK_SLACK {
            let when = if age > 0 { format!("{age}s ago") } else { format!("{}s in the future", -age) };
            let text = format!("{what} ignored: logged {when}, check the PC clock");
            self.alert(Alert::Clock, Level::Warn, text);
            self.compare(age);
        } else {
            let ch = match (cfg.so2r, c.radio) {
                (true, 1) => Channels::Left,
                (true, 2) => Channels::Right,
                _ => Channels::Stereo,
            };
            self.log(Level::Info, format!("QSO {what}"), None);
            *lock(&self.last_qso) = Some(Instant::now());
            lock(&self.senders).sent(&c, from);
            let source = (from, c.computer.clone(), c.radio);
            let logged = Qso { log: c.time, came: now, run: c.run == Some(true) };
            lock(&self.history).logged(&source, logged);
            let part = if cfg.condensed {
                Part::Condensed(source, logged)
            } else {
                Part::Fixed(c.time - TimeDelta::seconds(cfg.pre as i64), c.time + TimeDelta::seconds(cfg.post as i64))
            };
            self.clip(part, c, ch, true);
            self.compare(age);
        }
    }

    /// Tells if QSOs keep coming with times that are off by the same.
    fn compare(&self, age: i64) {
        let news = lock(&self.clocks).qso(age);
        match news {
            Some((Level::Warn, text)) => self.alert(Alert::Clock, Level::Warn, text),
            Some((level, text)) => self.log(level, text, None),
            None => {}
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
            original: true,
            run: None,
            id: String::new(),
            computer: String::new(),
        };
        let start = now - TimeDelta::seconds((cfg.pre + cfg.post) as i64);
        self.clip(Part::Fixed(start, now), c, Channels::Stereo, false);
    }

    /// Writes this part of the audio to the contact's file once the wall clock has passed its end.
    /// `qso`: a logged contact, not a hotkey or Snap clip.
    fn clip(self: &Arc<Self>, part: Part, c: Contact, ch: Channels, qso: bool) {
        let mut clips = lock(&self.clips);
        if clips.closed {
            drop(clips);
            self.log(Level::Warn, format!("{} not recorded: qsorder is shutting down", c.call), None);
            return;
        }
        clips.last_id += 1;
        let id = clips.last_id;
        let failed = format!("FAILED {} {} {}", c.call, c.band, c.mode);
        let logged = qso.then(|| c.clone());
        clips.waiting.insert(id, c);
        drop(clips);
        if let Some(c) = logged {
            self.mark_logged(id, c);
        }
        let me = Arc::clone(self);
        let text = failed.clone();
        let started = thread::Builder::new().name("clip".into()).spawn(move || {
            let written = crash::catch(|| me.write(part, id, ch, qso));
            let mut clips = lock(&me.clips);
            let last = clips.waiting.remove(&id);
            match (written, last) {
                // Corrected in the log while it was being written.
                (Ok(Some(old)), Some(contact)) if clip_path(&old) != clip_path(&contact) => {
                    me.correct(Correction { contact, old_call: old.call, old_time: old.time });
                }
                (Err(e), _) => {
                    drop(clips);
                    me.alert(Alert::Clip, Level::Error, format!("{text}: {e:#}"));
                }
                _ => {}
            }
        });
        if let Err(e) = started {
            lock(&self.clips).waiting.remove(&id);
            self.alert(Alert::Clip, Level::Error, format!("{failed}: {e}"));
        }
    }

    /// The times of a clip, and what decided about them. For a condensed one, this waits until the
    /// logger has told enough.
    fn cut(&self, part: Part) -> Cut {
        let (source, qso) = match part {
            Part::Fixed(start, end) => return Cut { start, end, why: String::new(), full: None },
            Part::Condensed(source, qso) => (source, qso),
        };
        loop {
            let cfg = self.cfg();
            // When quitting, with what is known: nothing more will come.
            let quits = lock(&self.clips).closed;
            let latest = qso.log + TimeDelta::seconds(cfg.post as i64);
            let now = if quits { latest } else { Utc::now() };
            if let Some(cut) = lock(&self.history).cut(&source, &qso, &cfg, now) {
                return cut;
            }
            self.nap(Duration::from_millis(100));
        }
    }

    /// Waits for the end of a clip, then writes it. It waits as `id`. Returns its contact as it was
    /// then, if there is a file.
    fn write(&self, part: Part, id: u64, ch: Channels, qso: bool) -> Option<Contact> {
        let Cut { start, end, why, full } = self.cut(part);
        // Half a second of margin so the capture callback has delivered `end`.
        self.nap((end + TimeDelta::milliseconds(500) - Utc::now()).to_std().unwrap_or_default());
        let c = lock(&self.clips).waiting.get(&id)?.clone();
        let rel = clip_path(&c);
        let (frames, rate, from) = self.read_span(start, end);
        let mark = full.and_then(|full| self.mark(from, frames.len(), full));
        if full.is_some() && !frames.is_empty() {
            self.mark_span(id, from, frames.len());
        }
        let secs = frames.len() as f32 / rate as f32;
        // Of what goes into the file: with SO2R, the other radio's channel says nothing about it.
        let db = peak_db(frames.iter().flat_map(|f| ch.of(f)));
        let cfg = self.cfg();
        let path = self.claim(cfg.dir.join(&rel));
        let shown = path.strip_prefix(&cfg.dir).unwrap_or(&path).display().to_string();
        let silent = db < -60.0;
        let warn = if silent { " SILENT? check the input device" } else { "" };
        let title = rel.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        let res = if frames.is_empty() {
            Err(anyhow::anyhow!("no audio captured"))
        } else {
            let year = end.year().to_string();
            let times = mark.map_or(String::new(), |m| m.text());
            let mut tags = Tags { times: &times, ..tags_of(&c, &title, &year) };
            if !qso {
                (tags.artist, tags.album) = (DEFAULT_ARTIST, "");
            }
            write_clip(&path, rate, cfg.rate, ch, &frames, &tags)
        };
        lock(&self.writing).remove(&path);
        match res {
            Ok(()) => {
                let level = if silent { Level::Warn } else { Level::Info };
                let why = if why.is_empty() { why } else { format!(" ({why})") };
                let text = format!("saved {secs:.0}s{why} peak {db:.0} dBFS{warn} {shown}");
                if silent {
                    self.notify(
                        Alert::Silent,
                        &format!("the recording of {} is silent, check the input device", c.call),
                    );
                }
                let (call, band, mode, contest) = (c.call.clone(), c.band.clone(), c.mode.clone(), c.contest.clone());
                let full = mark.map(|m| m.is_full);
                let clip = Clip { call, band, mode, contest, secs: Some(secs), peak_db: Some(db), full, path };
                let hook = qso.then(|| self.on_qso_clip.get()).flatten();
                let file = hook.is_some().then(|| clip.path.clone());
                self.log(level, text, Some(clip));
                if let (Some(f), Some(path)) = (hook, &file) {
                    f(ClipNews::Saved { path, silent });
                }
                Some(c)
            }
            Err(e) => {
                self.alert(Alert::Clip, Level::Error, format!("FAILED {shown}: {e:#}"));
                None
            }
        }
    }

    /// Handles an edit in the log. A recording that is not written yet gets the right name from the
    /// start.
    fn on_correction(self: &Arc<Self>, fix: Correction, from: IpAddr) {
        let mut senders = lock(&self.senders);
        if !senders.may(&fix, from) {
            // Once a minute: anybody on the network could fill the log.
            if senders.refused.is_none_or(|t| t.elapsed() > SECOND * 60) {
                senders.refused = Some(Instant::now());
                drop(senders);
                let text = "ignored: that is not the computer that sent the QSO";
                self.log(Level::Warn, format!("correction of {} from {from} {text}", fix.old_call), None);
            }
            return;
        }
        drop(senders);
        for m in lock(&self.marked).iter_mut().filter(|m| fix.is_about(&m.contact)) {
            m.contact.clone_from(&fix.contact);
        }
        let mut clips = lock(&self.clips);
        let Some(c) = clips.waiting.values_mut().find(|c| fix.is_about(c)) else {
            drop(clips);
            return self.correct(fix);
        };
        let old = std::mem::replace(c, fix.contact);
        if clip_path(&old) != clip_path(c) {
            let text = format!("QSO {} {} {}: corrected in the log, was {}", c.call, c.band, c.mode, old.call);
            drop(clips);
            self.log(Level::Info, text, None);
        }
    }

    /// Puts an edit in the queue for recordings that are written. They are dealt with one after the
    /// other, on a thread of their own: a QSO may be corrected more than once.
    fn correct(self: &Arc<Self>, fix: Correction) {
        let mut queue = lock(&self.corrections);
        if queue.len() == MAX_CORRECTIONS {
            log::warn!("too many corrections at once: {} left out", fix.contact.call);
            return;
        }
        queue.push_back(fix);
        if queue.len() > 1 {
            return; // the thread is at work
        }
        let me = Arc::clone(self);
        let started = thread::Builder::new().name("corrections".into()).spawn(move || {
            loop {
                let Some(fix) = lock(&me.corrections).front().cloned() else { return };
                if let Err(e) = crash::catch(|| me.rename(&fix)) {
                    me.log(Level::Error, format!("correcting {}: {e:#}", fix.old_call), None);
                }
                let mut queue = lock(&me.corrections);
                queue.pop_front();
                if queue.is_empty() {
                    return;
                }
            }
        });
        if let Err(e) = started {
            queue.clear();
            log::error!("corrections: {e}");
        }
    }

    /// Gives the recording of a QSO that was corrected in the log the name and tags it should have.
    /// Only if it is certain which one it is.
    fn rename(&self, fix: &Correction) {
        let _one_at_a_time = lock(&self.changing);
        let (c, dir) = (&fix.contact, self.cfg().dir);
        let to = dir.join(clip_path(c));
        if c.call == fix.old_call && c.time == fix.old_time && to.exists() {
            return; // something else was edited
        }
        let start = sanitize(&format!("{}_de_{}_", fix.old_call, c.mycall));
        let time = format!("_{}Z_", fix.old_time.format("%Y%m%d_%H%M%S"));
        let is_it = |p: &PathBuf| {
            let name = p.file_name().unwrap_or_default().to_string_lossy();
            name.starts_with(&start) && name.contains(&time) && name.ends_with(".mp3")
        };
        // One of this session, or else in the contest's folder.
        let mut found: Vec<PathBuf> = self.qso_clips().into_iter().map(|(_, p)| p).filter(is_it).collect();
        found.retain(|p| p.is_file());
        if found.is_empty() {
            let folder = dir.join(contest_dir(&c.contest, fix.old_time));
            let files = std::fs::read_dir(folder).into_iter().flatten().flatten().map(|e| e.path());
            found = files.filter(is_it).collect();
        }
        let what = format!("{} corrected in the log", fix.old_call);
        let from = match &found[..] {
            [] => return log::debug!("{what}: no recording of it"),
            [one] => one,
            _ => return self.log(Level::Info, format!("{what}: it has {} recordings, not renamed", found.len()), None),
        };
        let stem = |p: &Path| p.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        let title = stem(&to);
        if stem(from).starts_with(&title) {
            return;
        }
        let path = self.claim(to);
        let year = c.time.year().to_string();
        // The site takes a Dropbox file for the same recording under a new name only if nothing in it
        // has changed. With new tags it would keep the wrong call's recording beside the right one.
        let tags = (!self.in_dropbox(from)).then(|| tags_of(c, &title, &year));
        let renamed = encode::rename_clip(from, &path, tags.as_ref());
        lock(&self.writing).remove(&path);
        let name = |p: &Path| p.file_name().unwrap_or_default().to_string_lossy().into_owned();
        if let Err(e) = renamed {
            let text = format!("{what}, but {} could not be renamed to {}: {e:#}", name(from), name(&path));
            return self.log(Level::Warn, text, None);
        }
        let mut corrected = None;
        for e in lock(&self.events).iter_mut() {
            if let Some(clip) = e.clip.as_mut().filter(|clip| clip.path == *from) {
                clip.path.clone_from(&path);
                clip.call.clone_from(&c.call);
                clip.band.clone_from(&c.band);
                clip.mode.clone_from(&c.mode);
                clip.contest.clone_from(&c.contest);
                corrected = Some(Corrected { id: e.id, clip: clip.clone() });
            }
        }
        let shown = path.strip_prefix(&dir).unwrap_or(&path).display();
        self.add_event(Level::Info, format!("{what}: {} is now {shown}", name(from)), None, corrected);
        if let Some(f) = self.on_qso_clip.get() {
            f(ClipNews::Renamed { from, to: &path });
        }
    }

    /// Makes a condensed recording full, from the hourly files, or condensed again. `id`: the event that
    /// announced it. If that is not possible, it stays as it is, and the error says why.
    pub fn switch(&self, id: u64, full: bool) -> anyhow::Result<()> {
        let _one_at_a_time = lock(&self.changing);
        let path = self.clip_file(id).ok_or_else(|| anyhow::anyhow!("this recording is not in the list any more"))?;
        let switched = Hours::default().switch(&path, full)?;
        // If the command line has done it, the list does not know that yet.
        let span = Mark::of(&path).map(|m| if full { m.full } else { m.part });
        let secs = switched.or(span.map(|(a, b)| (b - a).as_seconds_f32())).unwrap_or_default();
        let mut changed = None;
        if let Some(clip) = lock(&self.events).iter_mut().find(|e| e.id == id).and_then(|e| e.clip.as_mut()) {
            (clip.secs, clip.full) = (Some(secs), Some(full));
            changed = Some(Corrected { id, clip: clip.clone() });
        }
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let how = if full { "full now" } else { "condensed again" };
        self.add_event(Level::Info, format!("{how}, {secs:.0}s: {name}"), None, changed);
        if let Some(f) = self.on_qso_clip.get()
            && switched.is_some()
        {
            f(ClipNews::Changed { path: &path });
        }
        Ok(())
    }

    /// The times for the tags of a condensed recording with `len` frames of audio, the first one `from`.
    /// `full`: the span of a normal one. `None` if the audio input was replaced meanwhile.
    fn mark(&self, from: At, len: usize, full: (DateTime<Utc>, DateTime<Utc>)) -> Option<Mark> {
        let tape = *lock(&self.tape);
        let ring = lock(&self.ring);
        if ring.id() != from.ring {
            return None;
        }
        let tape = tape.filter(|t| t.ring == ring.id());
        let time = |frame| tape.map_or_else(|| ring.time_at(frame), |t| Some(t.time_at(frame)));
        // Before qsorder was started, there was nothing to record.
        let first = ring.frame_at(full.0)?.max(ring.oldest()).min(from.frame);
        let starts = time(from.frame)?;
        Some(Mark {
            part: (starts, time(from.frame + len as u64)?),
            full: (time(first)?, time(ring.frame_at(full.1)?)?),
            is_full: false,
            starts,
        })
    }

    /// Sleeps for `d`, or until qsorder quits.
    fn nap(&self, d: Duration) {
        drop(self.closed.wait_timeout_while(lock(&self.clips), d, |c| !c.closed));
    }

    /// Copies the audio captured between `start` and `end`, a couple of seconds at a time, so
    /// the capture callback never waits long for the ring. Returns the rate and the place of the first
    /// frame with it.
    fn read_span(&self, start: DateTime<Utc>, end: DateTime<Utc>) -> (Vec<Frame>, u32, At) {
        let (mut from, to, rate, id) = {
            let ring = lock(&self.ring);
            match (ring.frame_at(start), ring.frame_at(end)) {
                (Some(a), Some(b)) => (a.max(ring.oldest()), b.min(ring.written()), ring.rate(), ring.id()),
                _ => return (Vec::new(), ring.rate(), At { ring: ring.id(), frame: 0 }),
            }
        };
        let at = At { ring: id, frame: from };
        let mut frames = Vec::with_capacity(to.saturating_sub(from) as usize);
        while from < to {
            let ring = lock(&self.ring);
            if ring.id() != id {
                break; // the device switched to another rate meanwhile
            }
            from = from.max(ring.oldest());
            let chunk = ring.read(from, to.min(from + 2 * rate as u64));
            drop(ring);
            if chunk.is_empty() {
                break;
            }
            from += chunk.len() as u64;
            frames.extend(chunk);
        }
        (frames, rate, at)
    }

    /// Reserves `path`, or `<name>_2.mp3`, `<name>_3.mp3`... if it exists or another clip is
    /// writing it (two clips in the same second). Release it from `writing` when done.
    fn claim(&self, path: PathBuf) -> PathBuf {
        let mut writing = lock(&self.writing);
        let stem = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        let mut pick = path.clone();
        for n in 2.. {
            if !writing.contains(&pick) && !pick.exists() {
                break;
            }
            pick = path.with_file_name(format!("{stem}_{n}.mp3"));
        }
        writing.insert(pick.clone());
        pick
    }

    /// Gets ready to quit. Unless `quick`, first waits for the clips that are waiting now, and still
    /// takes the QSOs logged meanwhile. Then it takes no more, saves the clips left at once with the
    /// audio captured so far, and ends the continuous file cleanly. `resume` undoes it.
    pub fn shutdown(&self, quick: bool) {
        let wait = |longest: Duration, done: &dyn Fn(&Clips) -> bool| {
            let until = Instant::now() + longest;
            while !done(&lock(&self.clips)) && Instant::now() < until {
                thread::sleep(Duration::from_millis(50));
            }
        };
        if !quick {
            let now = lock(&self.clips).waiting.clone();
            let done = |c: &Clips| now.keys().all(|id| !c.waiting.contains_key(id));
            wait(Duration::from_secs(self.cfg().post as u64) + SLOW_DISK, &done);
        }
        lock(&self.clips).closed = true;
        self.closed.notify_all();
        let done = |c: &Clips| c.waiting.is_empty() && lock(&self.corrections).is_empty();
        wait(if quick { QUICK_EXIT } else { SLOW_DISK }, &done);
        self.hold.store(true, Ordering::SeqCst);
        let until = Instant::now() + QUICK_EXIT;
        while self.continuous_running.load(Ordering::SeqCst)
            && !self.paused.load(Ordering::SeqCst)
            && Instant::now() < until
        {
            thread::sleep(Duration::from_millis(20));
        }
        console::flush(Duration::from_millis(300));
    }

    /// Carries on after `shutdown` (a restart that failed).
    pub fn resume(&self) {
        lock(&self.clips).closed = false;
        self.paused.store(false, Ordering::SeqCst);
        self.hold.store(false, Ordering::SeqCst);
    }

    /// Receives logger packets forever on the configured port, following changes to it.
    pub fn serve_udp(self: &Arc<Self>) {
        let mut failed = None;
        loop {
            let port = self.cfg().port;
            match udp::open(port) {
                Ok(open) => {
                    lock(&self.heard).port(port, true);
                    if failed.take().is_some() {
                        self.log(Level::Info, format!("listening on UDP port {port}"), None);
                    }
                    self.listen(&open.sock, Some(port));
                }
                Err(e) => {
                    lock(&self.heard).port(port, false);
                    if failed != Some(port) {
                        let text = format!(
                            "UDP port {port}: {e} (is another qsorder running, or a program that does not share the port?)"
                        );
                        self.alert(Alert::Port, Level::Error, text);
                        failed = Some(port);
                    }
                    thread::sleep(SECOND * 2);
                }
            }
        }
    }

    /// Receives packets on `sock`, until the configured port is no longer `port` (if given).
    pub fn listen(self: &Arc<Self>, sock: &UdpSocket, port: Option<u16>) {
        sock.set_read_timeout(Some(Duration::from_millis(500))).ok();
        let mut buf = vec![0u8; 65536];
        while port.is_none_or(|p| p == lock(&self.cfg).port) {
            match sock.recv_from(&mut buf) {
                Ok((n, from)) => self.on_packet_from(&buf[..n], from.ip(), Utc::now()),
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => {}
                Err(e) => log::warn!("udp: {e}"),
            }
        }
    }

    /// While enabled, records everything into hourly files under `AUDIO_<year>/`. Runs forever.
    pub fn continuous(self: &Arc<Self>) {
        self.continuous_running.store(true, Ordering::SeqCst);
        let mut cur: Option<Hourly> = None;
        let (mut failures, mut retry) = (0, Instant::now()); // in a row, and when to try again
        let (mut ring_id, mut cursor) = {
            let ring = lock(&self.ring);
            (ring.id(), ring.written())
        };
        loop {
            // Once a second, or at once when asked to pause.
            for _ in 0..10 {
                if self.hold.load(Ordering::SeqCst) && !self.paused.load(Ordering::SeqCst) {
                    break;
                }
                thread::sleep(SECOND / 10);
            }
            let (now, cfg) = (Utc::now(), self.cfg());
            let held = self.hold.load(Ordering::SeqCst);
            let on = cfg.continuous && !held;
            if on && Instant::now() < retry {
                continue;
            }
            let new = {
                let ring = lock(&self.ring);
                if ring.id() != ring_id {
                    (ring_id, cursor) = (ring.id(), ring.oldest()); // device switched to another rate
                }
                if cur.is_none() && !on {
                    cursor = ring.written();
                }
                let (frame, rate) = (cursor.max(ring.oldest()), ring.rate());
                let at = Tape { ring: ring_id, rate, frame, time: ring.time_at(frame).unwrap_or(now) };
                New { frames: ring.read(cursor, ring.written()), at, lost: frame - cursor }
            };
            match self.write_hourly(&mut cur, on, &new, now, &cfg) {
                Ok(()) => {
                    if new.lost > 0 {
                        let lost = new.lost as f32 / new.at.rate as f32;
                        self.log(Level::Warn, format!("continuous: lost {lost:.1}s of audio"), None);
                    }
                    cursor = new.at.frame + new.frames.len() as u64;
                    if cur.as_ref().is_none_or(|h| h.since.elapsed() > MINUTE) {
                        failures = 0;
                    }
                }
                Err(e) if !on => self.log(Level::Error, format!("continuous: {e:#}"), None),
                // The same audio goes into the next file.
                Err(e) => {
                    retry = Instant::now() + SECOND * RETRY[failures.min(RETRY.len() - 1)];
                    failures += 1;
                    let text = format!("continuous: NOT recording to {}, trying again: {e:#}", cfg.dir.display());
                    let file = cur.take();
                    if failures == 1 {
                        self.alert(Alert::Continuous, Level::Error, text);
                    } else if file.as_ref().is_some_and(|h| h.listed) {
                        self.log(Level::Error, text, None);
                    }
                    if let Some(Hourly { mp3, path, listed: false, .. }) = file {
                        drop(mp3); // closes the file: Windows removes no open ones
                        std::fs::remove_file(path).ok();
                    }
                }
            }
            self.paused.store(held && cur.is_none(), Ordering::SeqCst);
        }
    }

    /// Adds `new` audio to the hourly file `cur`, and begins and ends files as needed. In a file, the
    /// time goes on evenly from its beginning: recordings are cut out of it later.
    fn write_hourly(
        &self,
        cur: &mut Option<Hourly>,
        on: bool,
        new: &New,
        now: DateTime<Utc>,
        cfg: &Config,
    ) -> anyhow::Result<()> {
        // Also a file of its own after the clock was set, or an outage longer than the ring.
        let jumped = |h: &Hourly| (h.tape.time_at(new.at.frame) - new.at.time).abs() > JUMP;
        if let Some(h) = cur.take_if(|h| h.hour != now.hour() || h.tape.ring != new.at.ring || jumped(h)) {
            h.mp3.finish()?;
        }
        if (on || cur.is_some()) && !new.frames.is_empty() {
            let h = match cur {
                Some(h) => {
                    // Silence in place of what was lost.
                    let second = vec![[0; 2]; new.at.rate as usize];
                    for from in (0..new.lost).step_by(second.len()) {
                        h.mp3.write(&second[..second.len().min((new.lost - from) as usize)])?;
                    }
                    h
                }
                None => {
                    let h = cur.insert(Hourly::create(new.at, now, cfg)?);
                    *lock(&self.tape) = Some(h.tape);
                    h
                }
            };
            h.mp3.write(&new.frames)?;
            if !std::mem::replace(&mut h.listed, true) {
                let path = h.path.clone();
                let shown = path.strip_prefix(&cfg.dir).unwrap_or(&path);
                let text = format!("continuous: recording {}", shown.display());
                let clip = Clip {
                    call: "CONTINUOUS".into(),
                    band: String::new(),
                    mode: String::new(),
                    contest: String::new(),
                    secs: None,
                    peak_db: None,
                    full: None,
                    path,
                };
                self.log(Level::Info, text, Some(clip));
            }
        }
        if !on && let Some(h) = cur.take() {
            *lock(&self.tape) = None;
            self.log(Level::Info, "continuous: stopped".into(), None);
            h.mp3.finish()?;
        }
        Ok(())
    }
}

impl Hourly {
    /// Its first frame is the one of `tape`.
    fn create(tape: Tape, now: DateTime<Utc>, cfg: &Config) -> anyhow::Result<Self> {
        let dir = hourly_dir(&cfg.dir, now.year());
        let mut path = dir.join(format!("CONTEST_AUDIO_{}Z.mp3", now.format("%Y%m%d_%H%M")));
        if path.exists() {
            // Restarted within the same minute: don't overwrite the first file.
            path = dir.join(format!("CONTEST_AUDIO_{}Z.mp3", now.format("%Y%m%d_%H%M%S")));
        }
        let year = now.year().to_string();
        let (title, times) = ("Qsorder Contest Recording", full::starts(tape.time));
        let tags = Tags { title, artist: DEFAULT_ARTIST, album: "", year: &year, run: None, times: &times };
        let mp3 = Mp3::create(&path, tape.rate, cfg.rate, Channels::Stereo, &tags)?;
        Ok(Self { mp3, path, hour: now.hour(), tape, since: Instant::now(), listed: false })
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

    fn engine(post: u32) -> Arc<Engine> {
        let cfg = Config { post, dir: std::env::temp_dir().join("qsorder-never-written"), ..Config::default() };
        Engine::new(cfg, Arc::new(Mutex::new(Ring::new(8000, 60))))
    }

    fn texts(e: &Engine) -> Vec<String> {
        e.events_since(0).into_iter().map(|e| e.text).collect()
    }

    /// N1MM's packet for a QSO logged at `time`.
    fn packet(time: DateTime<Utc>, call: &str) -> String {
        let ts = time.format("%Y-%m-%d %H:%M:%S").to_string();
        include_str!("../tests/udp-test-packet.xml").replace("2016-04-15 02:47:45", &ts).replace("UT0UM", call)
    }

    /// Waits until every clip is written.
    fn settle(e: &Engine) {
        let until = Instant::now() + Duration::from_secs(5);
        while e.pending() > 0 {
            assert!(Instant::now() < until, "still waiting: {:?}", texts(e));
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// An output folder of its own for a test, removed at the end.
    struct Tmp(PathBuf);

    impl Tmp {
        fn new(name: &str) -> Tmp {
            let dir = std::env::temp_dir().join(format!("qsorder-{name}-{}", std::process::id()));
            std::fs::remove_dir_all(&dir).ok();
            Tmp(dir)
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    #[test]
    fn decides_which_packets_to_record() {
        let e = engine(20);
        let now = Utc::now();
        let packet = |age: i64, call: &str| packet(now - TimeDelta::seconds(age), call);
        // Timestamps are whole seconds: 22 s ago may be 22.9 s ago, and 24 s ahead 23.1 s.
        e.on_packet(packet(22, "SLACK").as_bytes(), now);
        e.on_packet(packet(23, "LATE").as_bytes(), now);
        e.on_packet(packet(-24, "EARLY").as_bytes(), now);
        e.on_packet(packet(0, "RELAY").replace("<IsOriginal>True", "<IsOriginal>False").as_bytes(), now);
        let log = texts(&e);
        assert!(log.iter().any(|t| t == "QSO SLACK 14 CW"), "{log:?}");
        assert!(log.iter().any(|t| t == "LATE 14 CW ignored: logged 23s ago, check the PC clock"), "{log:?}");
        assert!(
            log.iter().any(|t| t == "EARLY 14 CW ignored: logged 23s in the future, check the PC clock"),
            "{log:?}"
        );
        assert!(log.iter().any(|t| t == "RELAY 14 CW ignored: relayed from station 0"), "{log:?}");

        // SLACK's clip was due at once; its thread may still be running on a slow machine.
        settle(&e);

        // Quitting saves a waiting clip at once instead of 20 s from now, then takes no new ones.
        e.on_packet(packet(0, "WAIT").as_bytes(), now);
        assert_eq!(e.pending(), 1);
        let t = Instant::now();
        e.shutdown(true);
        assert!(t.elapsed() < Duration::from_secs(1) && e.pending() == 0);
        assert!(texts(&e).iter().any(|t| t.contains("FAILED") && t.contains("WAIT")), "the ring holds no audio");
        e.on_packet(packet(0, "AFTER").as_bytes(), now);
        assert!(texts(&e).iter().any(|t| t == "AFTER not recorded: qsorder is shutting down"));
        e.resume();
        e.on_packet(packet(1, "AGAIN").as_bytes(), now);
        assert_eq!(e.pending(), 1);
    }

    #[test]
    fn qsos_logged_while_a_restart_waits_are_recorded() {
        let tmp = Tmp::new("restart");
        let cfg = Config { pre: 1, post: 3, dir: tmp.0.clone(), ..Config::default() };
        let e = Engine::new(cfg, Arc::new(Mutex::new(Ring::new(8000, 60))));
        let qso = |call: &str| e.on_packet(packet(Utc::now(), call).as_bytes(), Utc::now());
        let has = |text: &str| texts(&e).iter().any(|t| t.contains(text));
        // The times have whole seconds, and a clip is saved half a second after its end: FIRST 3 s after it
        // is logged, and SECOND, if it got all of its audio, 2 s after FIRST.
        run_until(&e, "half a second", || (500..550).contains(&Utc::now().timestamp_subsec_millis()));
        qso("FIRST");
        let (me, t) = (Arc::clone(&e), Instant::now());
        let restart = thread::spawn(move || me.shutdown(false));
        run_until(&e, "the second after the next", || t.elapsed() > Duration::from_millis(1600));
        qso("SECOND");
        assert!(has("QSO SECOND"));
        run_until(&e, "the restart", || restart.is_finished());
        restart.join().unwrap();
        assert_eq!(e.pending(), 0);
        let files: Vec<_> = e.qso_clips().into_iter().map(|(_, path)| path).collect();
        assert_eq!(files.len(), 2, "{:?}", texts(&e));
        assert!(files.iter().all(|f| f.is_file()));
        // SECOND did not get all of its audio: the restart waits for FIRST only.
        assert!(t.elapsed() < Duration::from_millis(4700), "{:?}", t.elapsed());
        qso("THIRD");
        assert!(has("THIRD not recorded: qsorder is shutting down"));
    }

    #[test]
    fn urgent_messages_are_shown_but_not_over_and_over() {
        let e = engine(20);
        let alert = |about, n: u32| e.alert(about, Level::Warn, format!("{about:?} {n}"));
        // The first ones come before the desktop app can show them.
        alert(Alert::InputLost, 1);
        alert(Alert::Clip, 1);
        alert(Alert::Clip, 2);
        let shown = Arc::new(Mutex::new(Vec::new()));
        let s = Arc::clone(&shown);
        e.set_on_alert(move |_, text| lock(&s).push(text.to_owned()));
        alert(Alert::InputBack, 1);
        alert(Alert::InputLost, 2); // always, or the last one shown would be wrong
        alert(Alert::Clip, 3);
        alert(Alert::Port, 1);
        assert_eq!(*lock(&shown), ["InputLost 1", "Clip 1", "InputBack 1", "InputLost 2", "Port 1"]);
        assert_eq!(texts(&e).len(), 7, "all of them are in the log");
        thread::sleep(Alert::Clip.quiet());
        alert(Alert::Clip, 4);
        assert_eq!(lock(&shown).last().unwrap(), "Clip 4", "again after a while");
    }

    #[test]
    fn only_qso_clips_reach_the_hook() {
        let tmp = Tmp::new("hook");
        let dir = &tmp.0;
        let cfg = Config { pre: 1, post: 0, dir: dir.clone(), ..Config::default() };
        let ring = Arc::new(Mutex::new(Ring::new(8000, 60)));
        let now = Utc::now();
        lock(&ring).push((0..3 * 8000).map(|n| [((n % 20) * 1000) as i16; 2]), now);
        let e = Engine::new(cfg, ring);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s = Arc::clone(&seen);
        e.set_on_qso_clip(move |news| match news {
            ClipNews::Saved { path, silent: false } => lock(&s).push(path.to_owned()),
            _ => panic!(),
        });

        e.on_packet(packet(now, "UT0UM").as_bytes(), now);
        e.on_packet(packet(now, "UT0UM").replace("1402547", "1402548").as_bytes(), now); // same call and second: `_2`
        e.record_now();
        e.record_now();
        settle(&e);
        let mut seen = lock(&seen).clone();
        seen.sort();
        let stamp = now.format("%Y%m%d_%H%M%S");
        let name = |n: &str| format!("UT0UM_de_K3IT_OKOMDX_DX_CW_{stamp}Z_14MHz{n}.mp3");
        let year = dir.join(format!("OKOMDX_DX_{}", now.year()));
        assert_eq!(seen, [year.join(name("")), year.join(name("_2"))], "{:?}", texts(&e));
        assert!(seen.iter().all(|p| p.is_file()));
        let hotkeys = std::fs::read_dir(dir.join(format!("AUDIO_{}", now.year()))).unwrap().count();
        assert_eq!(hotkeys, 2, "the hotkey clips were written but not passed on");
    }

    #[test]
    fn qso_times_that_are_off_are_told_once() {
        let tmp = Tmp::new("clock");
        let now = Utc::now();
        let e = quick_engine(&tmp, now);
        let cfg = Config { post: 6, ..e.cfg() };
        e.set_cfg(cfg);
        let shown = Arc::new(Mutex::new(Vec::new()));
        let s = Arc::clone(&shown);
        e.set_on_alert(move |about, text| lock(&s).push((about, text.to_owned())));
        let log = |e: &Arc<Engine>, call: &str, late: i64| {
            e.on_packet(packet(now - TimeDelta::seconds(late), call).as_bytes(), now);
        };
        let lines = |e: &Engine, start: &str| texts(e).iter().filter(|t| t.starts_with(start)).count();
        for (n, late) in [5, 6, 5].into_iter().enumerate() {
            assert_eq!(e.clock_trouble(), None);
            // Those of another computer tell nothing.
            let other =
                packet(now, "RELAY").replace("<IsOriginal>True", &format!("<IsOriginal>False</IsOriginal>{n}<X>"));
            e.on_packet(other.as_bytes(), now);
            log(&e, &format!("K{n}AA"), late);
        }
        assert!(e.clock_trouble().unwrap().starts_with("QSO times are 5 s behind this PC's clock"));
        log(&e, "K3AA", 6);
        assert_eq!((lines(&e, "QSO times are"), lock(&shown).len()), (1, 1), "{:?}", texts(&e));
        assert_eq!(lock(&shown)[0].0, Alert::Clock);
        // Too far off to be recorded.
        for n in 4..7 {
            log(&e, &format!("K{n}AA"), 30);
        }
        assert!(e.clock_trouble().unwrap().starts_with("QSO times are 30 s behind"));
        log(&e, "K7AA", 0);
        assert_eq!((e.clock_trouble(), lines(&e, "QSO times match")), (None, 1));

        // The time on the internet.
        e.internet_time((now - TimeDelta::seconds(60)).timestamp(), Utc::now());
        assert!(e.clock_trouble().unwrap().contains(" s fast"));
        assert_eq!((lines(&e, "PC clock is"), lock(&shown).len()), (1, 1), "only logged");
        e.internet_time(Utc::now().timestamp(), Utc::now());
        assert_eq!(e.clock_trouble(), None);
        e.shutdown(true);
    }

    #[test]
    fn a_port_in_use_shows_and_is_tried_again() {
        let other = UdpSocket::bind("0.0.0.0:0").unwrap();
        let port = other.local_addr().unwrap().port();
        let e = Engine::new(Config { port, ..Config::default() }, Arc::new(Mutex::new(Ring::new(8000, 60))));
        assert_eq!(e.logger().light, logger::Light::Off);
        let (me, wait) = (Arc::clone(&e), SECOND * 2);
        thread::spawn(move || me.serve_udp());
        run_until(&e, "the port in use", || e.logger().light == logger::Light::Stopped);
        thread::sleep(wait * 3);
        drop(other);
        run_until(&e, "the port", || e.logger().light == logger::Light::Off);
        let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
        tx.send_to(b"<AppInfo><app>N1MM</app></AppInfo>", ("127.0.0.1", port)).unwrap();
        run_until(&e, "the logger", || e.logger().light == logger::Light::On);
        let log = texts(&e);
        assert_eq!(log.len(), 2, "told once: {log:?}");
        assert!(log[0].contains("is another qsorder") && log[1].starts_with("listening on UDP port"), "{log:?}");
    }

    /// N1MM's packet about a QSO that was `old` and is `new` now.
    fn edit(old: (DateTime<Utc>, &str), new: (DateTime<Utc>, &str)) -> String {
        let old_time = old.0.format("%Y-%m-%d %H:%M:%S");
        let before = format!("<oldtimestamp>{old_time}</oldtimestamp><oldcall>{}</oldcall></contactreplace>", old.1);
        packet(new.0, new.1).replace("<contactinfo>", "<contactreplace>").replace("</contactinfo>", &before)
    }

    /// An engine with two seconds of audio that saves clips of one second at once.
    fn quick_engine(tmp: &Tmp, now: DateTime<Utc>) -> Arc<Engine> {
        let cfg = Config { pre: 1, post: 0, dir: tmp.0.clone(), ..Config::default() };
        let ring = Arc::new(Mutex::new(Ring::new(8000, 60)));
        lock(&ring).push((0..3 * 8000).map(|n| [((n % 20) * 1000) as i16; 2]), now);
        Engine::new(cfg, ring)
    }

    fn corrected(e: &Engine) {
        let until = Instant::now() + Duration::from_secs(10);
        while !lock(&e.corrections).is_empty() {
            assert!(Instant::now() < until, "{:?}", texts(e));
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_qso_corrected_before_it_is_saved_gets_the_right_name() {
        let tmp = Tmp::new("corrected-early");
        let cfg = Config { pre: 1, post: 2, dir: tmp.0.clone(), ..Config::default() };
        let e = Engine::new(cfg, Arc::new(Mutex::new(Ring::new(8000, 60))));
        let now = Utc::now();
        run_until(&e, "some audio", || lock(&e.ring).written() > 1000);
        e.on_packet(packet(now, "W1AW").as_bytes(), now);
        e.on_packet(packet(now, "G4XYZ").as_bytes(), now);
        e.on_packet(edit((now, "W1AW"), (now, "W1AX")).as_bytes(), now);
        e.on_packet(edit((now, "W1AX"), (now, "W1AY")).as_bytes(), now);
        run_until(&e, "the clips", || e.pending() == 0);
        corrected(&e);
        let mut names: Vec<String> =
            e.qso_clips().iter().map(|(_, p)| p.file_name().unwrap().to_string_lossy()[..5].to_owned()).collect();
        names.sort();
        assert_eq!(names, ["G4XYZ", "W1AY_"], "{:?}", texts(&e));
        assert!(e.qso_clips().iter().all(|(_, p)| p.is_file()));
        let log = texts(&e);
        assert!(log.iter().any(|t| t == "QSO W1AY 14 CW: corrected in the log, was W1AX"), "{log:?}");
    }

    #[test]
    fn only_the_logger_corrects_its_qsos() {
        let tmp = Tmp::new("corrected-by");
        let now = Utc::now();
        let e = quick_engine(&tmp, now);
        let [logger, second, other]: [IpAddr; 3] = ["192.0.2.1", "192.0.2.2", "192.0.2.3"].map(|a| a.parse().unwrap());
        let calls = |e: &Engine| -> Vec<String> {
            let mut c: Vec<_> = lock(&e.events).iter().filter_map(|e| Some(e.clip.as_ref()?.call.clone())).collect();
            c.sort();
            c
        };
        let fix = |from: IpAddr, was: &str, is: &str| {
            e.on_packet_from(edit((now, was), (now, is)).as_bytes(), from, now);
            corrected(&e);
        };
        e.on_packet_from(packet(now, "W1AW").as_bytes(), logger, now);
        e.on_packet_from(packet(now, "G4XYZ").as_bytes(), second, now);
        // Making up QSOs does not help, not even the same one.
        e.on_packet_from(packet(now, "N0CALL").as_bytes(), other, now);
        e.on_packet_from(packet(now, "W1AW").replace("1402547", "1402548").as_bytes(), other, now);
        settle(&e);
        std::fs::remove_file(
            e.qso_clips().iter().rfind(|(_, p)| p.to_string_lossy().contains("W1AW")).unwrap().1.clone(),
        )
        .unwrap();
        fix(other, "W1AW", "W1AX");
        fix(other, "G4XYZ", "G4XYA");
        fix(second, "W1AW", "W1AX");
        fix("0.0.0.0".parse().unwrap(), "W1AW", "W1AX");
        assert_eq!(calls(&e), ["G4XYZ", "N0CALL", "W1AW", "W1AW"], "{:?}", texts(&e));
        assert_eq!(texts(&e).iter().filter(|t| t.contains("ignored: that is not")).count(), 1, "{:?}", texts(&e));

        fix(logger, "W1AW", "W1AX");
        fix(logger, "W1AX", "W1AY");
        fix(second, "G4XYZ", "G4XYA");
        fix(Ipv4Addr::LOCALHOST.into(), "G4XYA", "G4XYB");
        assert_eq!(calls(&e), ["G4XYB", "N0CALL", "W1AW", "W1AY"], "{:?}", texts(&e));

        // Of an earlier session: only the first one that sends QSOs now.
        let e = quick_engine(&tmp, now);
        let year = tmp.0.join(format!("OKOMDX_DX_{}", now.year()));
        let has = |call: &str| {
            std::fs::read_dir(&year).unwrap().any(|f| f.unwrap().file_name().to_string_lossy().starts_with(call))
        };
        let fix = |from: IpAddr| {
            e.on_packet_from(edit((now, "W1AY"), (now, "W1AZ")).as_bytes(), from, now);
            corrected(&e);
        };
        fix(logger);
        assert!(has("W1AY"), "it has not sent any yet");
        e.on_packet_from(packet(now, "K1EL").as_bytes(), logger, now);
        e.on_packet_from(packet(now, "K1EM").as_bytes(), other, now);
        settle(&e);
        fix(other);
        assert!(has("W1AY"));
        fix(logger);
        assert!(!has("W1AY") && has("W1AZ"), "{:?}", texts(&e));
    }

    #[test]
    fn a_saved_recording_follows_the_log() {
        let tmp = Tmp::new("corrected");
        let now = Utc::now();
        let e = quick_engine(&tmp, now);
        let told = Arc::new(Mutex::new(Vec::new()));
        let t = Arc::clone(&told);
        e.set_on_qso_clip(move |news| {
            if let ClipNews::Renamed { from, to } = news {
                assert!(!from.exists() && to.is_file());
                lock(&t).push((from.to_owned(), to.to_owned()));
            }
        });
        let year = tmp.0.join(format!("OKOMDX_DX_{}", now.year()));
        let file = |time: DateTime<Utc>, call: &str| {
            year.join(format!("{call}_de_K3IT_OKOMDX_DX_CW_{}Z_14MHz.mp3", time.format("%Y%m%d_%H%M%S")))
        };
        let files = || {
            let mut f: Vec<_> = std::fs::read_dir(&year).unwrap().map(|f| f.unwrap().path()).collect();
            f.sort();
            f
        };
        let fix = |e: &Arc<Engine>, xml: String| {
            e.on_packet(xml.as_bytes(), now);
            corrected(e);
        };
        e.on_packet(packet(now, "UT0UM").as_bytes(), now);
        settle(&e);
        assert_eq!(files(), [file(now, "UT0UM")], "{:?}", texts(&e));

        // The same packet twice, as N1MM may send it to two addresses.
        let id = e.qso_clips()[0].0;
        for _ in 0..2 {
            fix(&e, edit((now, "UT0UM"), (now, "UT0UN")));
        }
        assert_eq!(files(), [file(now, "UT0UN")], "{:?}", texts(&e));
        assert_eq!(*lock(&told), [(file(now, "UT0UM"), file(now, "UT0UN"))]);
        // The list shows it in the same place.
        assert_eq!(e.qso_clips(), [(id, file(now, "UT0UN"))]);
        let news: Vec<Corrected> = e.events_since(id).into_iter().filter_map(|e| e.corrected).collect();
        assert_eq!((news.len(), news[0].id, news[0].clip.call.as_str()), (1, id, "UT0UN"));
        let mp3 = std::fs::read(file(now, "UT0UN")).unwrap();
        let has = |s: &str| mp3.windows(s.len()).any(|w| w == s.as_bytes());
        assert!(has("UT0UN_de_K3IT") && !has("UT0UM"), "the title too");

        // Another time, back again, and something that is not in the name.
        let later = now + TimeDelta::minutes(1);
        fix(&e, edit((now, "UT0UN"), (later, "UT0UN")));
        assert_eq!(files(), [file(later, "UT0UN")]);
        fix(&e, edit((later, "UT0UN"), (now, "UT0UM")));
        fix(&e, edit((now, "UT0UM"), (now, "UT0UM")));
        fix(&e, edit((now, "NEVER"), (now, "HEARD")));
        assert_eq!(files(), [file(now, "UT0UM")], "{:?}", texts(&e));
        assert_eq!(lock(&told).len(), 3);

        // After a restart, there is only the file.
        let e = quick_engine(&tmp, now);
        fix(&e, edit((now, "UT0UM"), (now, "UT0UN")));
        assert_eq!(files(), [file(now, "UT0UN")], "{:?}", texts(&e));
        assert!(e.qso_clips().is_empty(), "nothing is recorded");

        // Which of two is it?
        e.on_packet(packet(now, "UT0UN").as_bytes(), now);
        settle(&e);
        assert_eq!(files().len(), 2);
        std::fs::rename(&e.qso_clips()[0].1, year.join("away")).unwrap();
        std::fs::copy(file(now, "UT0UN"), file(now, "UT0UN").to_string_lossy().replace("14MHz", "7MHz")).unwrap();
        let before = files();
        fix(&e, edit((now, "UT0UN"), (now, "UT0UO")));
        assert_eq!(files(), before);
        assert!(texts(&e).iter().any(|t| t == "UT0UN corrected in the log: it has 2 recordings, not renamed"));
    }

    #[test]
    fn a_correction_leaves_a_file_in_dropbox_as_it_is() {
        let tmp = Tmp::new("corrected-dropbox");
        let now = Utc::now();
        let e = quick_engine(&tmp, now);
        let dir = tmp.0.join("Dropbox/Apps/QsoRecording");
        std::fs::create_dir_all(&dir).unwrap();
        let info = tmp.0.join("info.json");
        let home = serde_json::json!({ "personal": { "path": tmp.0.join("Dropbox") } });
        std::fs::write(&info, home.to_string()).unwrap();
        e.dropbox.set(Dropbox::at(info)).ok().unwrap();
        e.set_cfg(Config { dir, ..e.cfg() });
        e.on_packet(packet(now, "W1AW").as_bytes(), now);
        settle(&e);
        let before = std::fs::read(&e.qso_clips()[0].1).unwrap();
        e.on_packet(edit((now, "W1AW"), (now, "W1AX")).as_bytes(), now);
        corrected(&e);
        let after = &e.qso_clips()[0].1;
        assert!(after.to_string_lossy().contains("W1AX_de_"), "{:?}", texts(&e));
        assert!(std::fs::read(after).unwrap() == before, "the site's sync takes it for a renamed file");
    }

    #[test]
    fn a_dead_so2r_channel_is_silent() {
        let tmp = Tmp::new("so2r");
        let cfg = Config { pre: 1, post: 0, so2r: true, dir: tmp.0.clone(), ..Config::default() };
        let ring = Arc::new(Mutex::new(Ring::new(8000, 60)));
        let now = Utc::now();
        // Radio 1's receiver is heard on the left; nothing is plugged into the right.
        lock(&ring).push((0..3 * 8000).map(|n| [((n % 20) * 1000) as i16, 0]), now);
        let e = Engine::new(cfg, ring);
        let told = Arc::new(Mutex::new(Vec::new()));
        let t = Arc::clone(&told);
        e.set_on_qso_clip(move |news| match news {
            ClipNews::Saved { path, silent } => {
                lock(&t).push((path.file_name().unwrap().to_string_lossy()[..6].to_owned(), silent))
            }
            _ => panic!(),
        });
        e.on_packet(packet(now, "RADIO1").as_bytes(), now);
        e.on_packet(packet(now, "RADIO2").replace("<radionr>1", "<radionr>2").as_bytes(), now);
        settle(&e);
        lock(&told).sort();
        assert_eq!(*lock(&told), [("RADIO1".into(), false), ("RADIO2".into(), true)]);
        let saved = |call: &str| texts(&e).into_iter().find(|t| t.contains("saved") && t.contains(call)).unwrap();
        assert!(!saved("RADIO1").contains("SILENT"), "{}", saved("RADIO1"));
        assert!(saved("RADIO2").contains("SILENT? check the input device"), "{}", saved("RADIO2"));
    }

    /// Runs the continuous recording with audio arriving, until `done` or a time limit.
    fn run_until(e: &Engine, what: &str, done: impl Fn() -> bool) {
        let until = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < until, "timed out waiting for {what}: {:?}", texts(e));
            // As much as was heard since the last time, which on a slow machine is more than 10 ms.
            let (mut ring, now) = (lock(&e.ring), Utc::now());
            let since = ring.time_at(ring.written()).map_or(10_000, |at| (now - at).num_microseconds().unwrap_or(0));
            let frames = since.max(0) * i64::from(ring.rate()) / 1_000_000;
            ring.push((0..frames).map(|n| [(n % 20) as i16 * 1000; 2]), now);
            drop(ring);
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn start_continuous(tmp: &Tmp) -> Arc<Engine> {
        let cfg = Config { continuous: true, dir: tmp.0.clone(), ..Config::default() };
        let e = Engine::new(cfg, Arc::new(Mutex::new(Ring::new(8000, 60))));
        let c = Arc::clone(&e);
        thread::spawn(move || c.continuous());
        e
    }

    #[test]
    fn a_condensed_recording_becomes_full_from_the_hourly_file() {
        let tmp = Tmp::new("switch");
        let cfg = Config { condensed: true, continuous: true, pre: 2, post: 4, lead: 1, tail: 1, ..Config::default() };
        let e = Engine::new(Config { dir: tmp.0.clone(), ..cfg }, Arc::new(Mutex::new(Ring::new(8000, 60))));
        let changed = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let told = Arc::clone(&changed);
        e.set_on_qso_clip(move |news| {
            if let ClipNews::Changed { path } = news {
                assert!(path.is_file());
                told.fetch_add(1, Ordering::SeqCst);
            }
        });
        // A sound card whose clock is 3 % slow, so its seconds are not those of the computer.
        let (feeder, start, stop) = (Arc::clone(&e), Instant::now(), Arc::new(AtomicBool::new(false)));
        let stopped = Arc::clone(&stop);
        let feeding = thread::spawn(move || {
            let mut n = 0;
            while !stopped.load(Ordering::SeqCst) {
                let to = (start.elapsed().as_secs_f64() * 8000.0 * 0.97) as u64;
                let block = (n..to).map(|n| [full::tests::sound(n as f64 / 8000.0); 2]);
                lock(&feeder.ring).push(block, Utc::now());
                n = to;
                thread::sleep(Duration::from_millis(10));
            }
        });
        let c = Arc::clone(&e);
        thread::spawn(move || c.continuous());
        thread::sleep(Duration::from_secs(4));
        // The times in the log have whole seconds. Late in one, the rest would come up to a second sooner.
        thread::sleep(Duration::from_millis(1000 - u64::from(Utc::now().timestamp_subsec_millis() % 1000)));
        let now = Utc::now();
        e.on_packet(packet(now, "W1AW").as_bytes(), now);
        let clip = || e.events_since(0).into_iter().filter(|e| e.clip.is_some()).find(|e| e.text.contains("W1AW"));
        settle(&e);
        let (id, path) = (clip().unwrap().id, clip().unwrap().clip.unwrap().path);
        assert_eq!(clip().unwrap().clip.unwrap().full, Some(false));
        // On the waterfall, the marks are as far apart as the recording is long.
        let [m] = &e.qso_marks()[..] else { panic!("one QSO") };
        let (from, to) = (m.start.unwrap(), m.end.unwrap());
        assert!(from < m.logged && m.logged < to, "{m:?}");
        let secs = clip().unwrap().clip.unwrap().secs.unwrap();
        assert!(((to - from) as f32 / 100.0 - secs).abs() < 0.03, "{m:?}, {secs} s");
        assert!(e.switch(id, true).unwrap_err().to_string().contains("try again"), "the rest is still to come");
        // When the beeps of the sound card were, by the times in the file: each version tells the same.
        let phase = || {
            let starts = Mark::of(&path).unwrap().starts.timestamp_millis() as f64 / 1000.0;
            // Not one that had begun before the recording did.
            let (sound, rate) = full::tests::decode(&path);
            let first = sound.iter().position(|[s, _]| s.unsigned_abs() > 300).unwrap() as f64 / rate as f64;
            let mut at = full::tests::beeps(&path).0;
            at.retain(|t| t - first > 0.1);
            (at.len(), at.iter().map(|t| (t + starts).fract()).collect::<Vec<_>>())
        };
        let (few, part) = phase();
        thread::sleep(((now + TimeDelta::milliseconds(5500)) - Utc::now()).to_std().unwrap_or_default());
        e.switch(id, true).unwrap();
        let (more, whole) = phase();
        assert!(few >= 1 && more > few, "{few}, {more}");
        for p in part.iter().chain(&whole) {
            let off = (p - part[0]).abs();
            assert!(off.min(1.0 - off) < 0.02, "{part:?} {whole:?}");
        }
        let news = e.events_since(id).into_iter().rfind(|e| e.corrected.is_some()).unwrap();
        assert!(news.text.starts_with("full now, 6s: W1AW_de_K3IT"), "{}", news.text);
        let now_full = news.corrected.unwrap();
        assert_eq!((now_full.id, now_full.clip.full), (id, Some(true)));

        // A correction in the log changes the name, not the times.
        let mark = Mark::of(&path).unwrap();
        e.on_packet(edit((now, "W1AW"), (now, "W1AX")).as_bytes(), now);
        corrected(&e);
        let renamed = e.clip_file(id).unwrap();
        assert!(renamed.to_string_lossy().contains("W1AX_de_") && !path.exists());
        assert_eq!(Mark::of(&renamed), Some(mark));
        e.switch(id, false).unwrap();
        e.switch(id, false).unwrap(); // nothing to do
        assert_eq!(Mark::of(&renamed).map(|m| m.is_full), Some(false));
        assert_eq!(changed.load(Ordering::SeqCst), 2, "the uploader is told of each change");
        assert!(e.switch(9999, true).is_err());
        stop.store(true, Ordering::SeqCst);
        feeding.join().unwrap();
        e.shutdown(true);
    }

    #[test]
    fn the_time_in_an_hourly_file_goes_on_evenly() {
        let tmp = Tmp::new("hourly-time");
        let cfg = Config { continuous: true, dir: tmp.0.clone(), ..Config::default() };
        let e = Engine::new(cfg.clone(), Arc::new(Mutex::new(Ring::new(8000, 60))));
        let now: DateTime<Utc> = "2026-12-29T02:20:00.250Z".parse().unwrap();
        let mut cur = None;
        // 10 s of audio, 3.5 s lost, 5 s more.
        let audio = |from: u64, secs: u64, lost: u64, late: i64| New {
            frames: (from..from + secs * 8000).map(|n| [full::tests::sound(n as f64 / 8000.0); 2]).collect(),
            at: Tape {
                ring: 7,
                rate: 8000,
                frame: from,
                time: now + frames_to_time(from as i64, 8000) + TimeDelta::seconds(late),
            },
            lost,
        };
        e.write_hourly(&mut cur, true, &audio(0, 10, 0, 0), now, &cfg).unwrap();
        e.write_hourly(&mut cur, true, &audio(108_000, 5, 28_000, 1), now, &cfg).unwrap();
        // Then the clock is set by a minute.
        let later = now + TimeDelta::seconds(80);
        e.write_hourly(&mut cur, true, &audio(148_000, 4, 0, 61), later, &cfg).unwrap();
        cur.take().unwrap().mp3.finish().unwrap();
        let file = |name: &str| hourly_dir(&tmp.0, 2026).join(format!("CONTEST_AUDIO_20261229_{name}Z.mp3"));
        let beeps = |name: &str| -> Vec<i64> { full::tests::beeps(&file(name)).0.iter().map(|t| *t as i64).collect() };
        assert_eq!(beeps("0220"), [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 14, 15, 16, 17, 18]);
        assert_eq!(beeps("0221").len(), 4);
        let starts = |name: &str| {
            let data = std::fs::read(file(name)).unwrap();
            full::in_tags(&data).unwrap().1.to_owned()
        };
        assert_eq!(starts("0220"), " [starts 20261229T022000.250Z]");
        assert_eq!(starts("0221"), " [starts 20261229T022119.750Z]");
    }

    #[test]
    fn continuous_recording_tells_once_about_a_failure_and_comes_back() {
        let tmp = Tmp::new("hourly");
        std::fs::create_dir_all(&tmp.0).unwrap();
        // A file where the folder should be.
        let year = tmp.0.join(format!("AUDIO_{}", Utc::now().year()));
        std::fs::write(&year, "x").unwrap();
        let e = start_continuous(&tmp);
        let failures = || texts(&e).iter().filter(|t| t.starts_with("continuous: NOT recording to ")).count();
        run_until(&e, "the failure", || failures() > 0);
        let t = Instant::now();
        run_until(&e, "more tries", || t.elapsed() > SECOND * 30);
        assert_eq!(texts(&e).len(), 1, "{:?}", texts(&e));

        std::fs::remove_file(&year).unwrap();
        run_until(&e, "the recording", || texts(&e).iter().any(|t| t.starts_with("continuous: recording AUDIO_")));
        e.shutdown(true);
        let files: Vec<_> = std::fs::read_dir(&year).unwrap().flatten().collect();
        assert_eq!(files.len(), 1);
        assert!(files[0].metadata().unwrap().len() > 100);
        assert_eq!(texts(&e).last().unwrap(), "continuous: stopped");
    }

    /// Everything written to /dev/full fails as on a full disk.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_full_disk_gets_no_empty_hourly_file() {
        let tmp = Tmp::new("hourly-full");
        let year = tmp.0.join(format!("AUDIO_{}", Utc::now().year()));
        std::fs::create_dir_all(&year).unwrap();
        // Under each name that the recording may choose first.
        for s in 0..120 {
            let t = Utc::now() + TimeDelta::seconds(s);
            for name in ["%Y%m%d_%H%M", "%Y%m%d_%H%M%S"] {
                let file = year.join(format!("CONTEST_AUDIO_{}Z.mp3", t.format(name)));
                std::os::unix::fs::symlink("/dev/full", file).ok();
            }
        }
        let links = || std::fs::read_dir(&year).unwrap().flatten().filter(|f| f.path().is_symlink()).count();
        let before = links();
        let e = start_continuous(&tmp);
        run_until(&e, "the failure", || !texts(&e).is_empty());
        assert!(texts(&e)[0].ends_with("trying again: No space left on device (os error 28)"), "{:?}", texts(&e));
        run_until(&e, "the empty file to go", || links() < before);
        // The next try chooses the same name, which is free now.
        run_until(&e, "the recording", || texts(&e).iter().any(|t| t.starts_with("continuous: recording AUDIO_")));
        e.shutdown(true);
    }

    #[test]
    fn clips_never_share_a_file() {
        let tmp = Tmp::new("claim");
        let dir = &tmp.0;
        std::fs::create_dir_all(dir).unwrap();
        let e = engine(1);
        let path = dir.join("HOTKEY_de_AUDIO.mp3");
        assert_eq!(e.claim(path.clone()), path);
        assert_eq!(e.claim(path.clone()), dir.join("HOTKEY_de_AUDIO_2.mp3"), "the first is still being written");
        lock(&e.writing).clear();
        std::fs::write(&path, b"x").unwrap();
        assert_eq!(e.claim(path.clone()), dir.join("HOTKEY_de_AUDIO_2.mp3"), "the first exists");
    }
}
