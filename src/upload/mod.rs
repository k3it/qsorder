//! Uploading QSO clips to qsorder.hamradiomap.com, where anyone can find them by the DX callsign.
//!
//! Each QSO clip goes into a durable queue first (`queue`). One background thread watches the
//! settings and the site, and hands jobs to upload streams: as many as the line is quick enough
//! for, or one when the upload speed is capped. New clips go before older recordings. Offline, jobs
//! wait (across restarts too) and go out when the network returns. Limits are whatever the site
//! reports; nothing about them is fixed here.

pub mod backfill;
pub mod client;
pub mod credentials;
pub mod names;
pub mod queue;

use crate::{
    crash,
    engine::{ClipNews, Engine, Level, lock},
};
use anyhow::Context;
use chrono::{DateTime, Datelike, TimeZone, Utc};
use client::{Account, Client, Fail, Grant, Left, Me, Redeemed};
use credentials::Credentials;
use queue::{Content, Contents, Job, New, Queue, Scanned, Site, State};
use serde::Serialize;
use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// When this many files in a row fail, the trouble is not the files.
const MANY: usize = 3;
/// Names removed from the site at a time, so that uploads do not wait long.
const REMOVE: usize = 10;
/// The longest that a stream waits because the site wants no questions about recordings.
const PATIENCE: Duration = Duration::from_secs(5);

/// How long after a file is gone the news may come that it has another name.
const NEWS: Duration = Duration::from_millis(500);

/// How long the uploader waits for things. Tests shorten all of it.
#[derive(Clone, Debug)]
pub struct Timing {
    /// Waits of all uploads while the site cannot be reached; the last one repeats.
    pub backoff: Vec<Duration>,
    /// Waits of one file whose upload fails while the site can be reached.
    pub file_backoff: Vec<Duration>,
    /// Longest sleep between looks at the settings and the queue.
    pub idle: Duration,
    /// How often to ask the site again while uploads are blocked (no uploads left, say).
    pub blocked_check: Duration,
    /// After a purchase, how often and for how long to ask the site for the new balance.
    pub purchase_every: Duration,
    pub purchase_for: Duration,
    /// Spreads the stations' calls at the start of metering and of each year.
    pub switch_jitter: Duration,
    /// The light shows "live" for this long after the site last answered, then dims to "quiet".
    /// The site is not asked just to keep the light on.
    pub live_for: Duration,
    /// Least time between two questions to the site about older recordings, to stay below its
    /// rate limit.
    pub check_every: Duration,
    /// Older recordings wait until no QSO has been logged for this long.
    pub contest: Duration,
    /// How long the site may take to answer an upload, besides the time for sending the file.
    pub answer: Duration,
    /// One more upload may go at once after one that took less than this,
    pub quick: Duration,
    /// and one less after one that took longer than this.
    pub slow: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        let min = |m: u64| Duration::from_secs(m * 60);
        Timing {
            backoff: vec![Duration::from_secs(30), min(1), min(2), min(5), min(10), min(15)],
            file_backoff: vec![Duration::from_secs(30), min(2), min(10), min(60)],
            idle: Duration::from_secs(3),
            blocked_check: min(60),
            purchase_every: min(2),
            purchase_for: min(30),
            switch_jitter: min(10),
            live_for: min(30),
            check_every: Duration::from_millis(2100),
            contest: min(10),
            answer: Duration::from_secs(30),
            quick: Duration::from_secs(5),
            slow: Duration::from_secs(12),
        }
    }
}

pub struct Options {
    /// The upload server (a test server with `--upload-server`).
    pub server: String,
    pub timing: Timing,
    /// How long to wait for the queue while another qsorder (one restarting) still has it.
    pub queue_wait: Duration,
    /// Most uploads at once, on a quick line and without a speed cap; `None`: one per logical CPU.
    pub streams: Option<usize>,
}

impl Default for Options {
    fn default() -> Self {
        Options { server: client::SERVER.into(), timing: Timing::default(), queue_wait: Duration::ZERO, streams: None }
    }
}

/// Why uploads have stopped until something changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Blocked {
    /// The key is no longer valid: this computer needs a new one.
    Reconnect,
    /// The account is disabled.
    Disabled,
    /// No free or paid uploads left.
    NoCredits,
}

#[derive(Default)]
struct Inner {
    enabled: bool,
    has_key: bool,
    woken: bool,
    me: Option<Me>,
    /// When the last `/v1/me` answer came.
    me_at: Option<Instant>,
    me_wanted: bool,
    /// When the site last answered anything.
    heard: Option<Instant>,
    left: Option<Left>,
    left_at: Option<Instant>,
    /// The yearly free amount, once seen (before metering, the site reports it for any call).
    full_free: Option<u64>,
    blocked: Option<Blocked>,
    paused: Option<(Instant, String)>,
    /// Step in `Timing::backoff`, and until when.
    backoff: Option<(usize, Instant)>,
    /// Jobs that failed since an upload last worked, while the site could be reached. `MANY` of
    /// them, and all uploads wait as if offline; then one goes at a time until one works.
    failing: HashSet<u64>,
    last_error: Option<String>,
    purchase_until: Option<Instant>,
    /// Failed tries to remove names from the site, and when to try again.
    removal: Option<(usize, Instant)>,
    /// The site answers no questions about recordings to be replaced before this.
    ask_from: Option<Instant>,
    /// The log has told that the site keeps a recording that was to be replaced.
    kept_told: bool,
    /// When to ask `/v1/me` again because metering starts or a new year begins.
    switch_at: Option<Instant>,
    announced: bool,
}

impl Inner {
    /// The site can be reached but does not take uploads.
    fn all_fail(&self) -> bool {
        self.failing.len() >= MANY
    }

    /// Nothing may be sent now.
    fn must_wait(&self) -> bool {
        let until = self.paused.as_ref().map(|p| p.0).into_iter().chain(self.backoff.map(|b| b.1)).max();
        self.blocked.is_some() || until.is_some_and(|t| t > Instant::now())
    }
}

/// The sharing light in the GUI's top bar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Light {
    /// Uploads are off in the settings.
    #[default]
    Off,
    /// On, and the site has not been asked anything yet (nothing to send).
    On,
    /// On, and the site answered within the last half hour or so.
    Live,
    /// On and fine when last heard, but nothing has gone to the site for a while.
    Quiet,
    /// Offline, or the site asked to wait: clips are kept and go out later.
    Waiting,
    /// Stopped until the user acts (no uploads left, reconnect, account disabled).
    Stopped,
}

/// A snapshot for the GUI. Never holds the key.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Status {
    pub enabled: bool,
    pub light: Light,
    pub has_key: bool,
    /// Connected to an account; `None` until the site has answered.
    pub connected: Option<bool>,
    pub queued: usize,
    pub queued_live: usize,
    pub conflict: usize,
    pub rejected: usize,
    pub done_today: usize,
    /// QSO clips this computer has shared, ever.
    pub shared: usize,
    pub blocked: Option<Blocked>,
    pub paused_secs: Option<u64>,
    pub paused_code: Option<String>,
    pub retry_secs: Option<u64>,
    /// Everything queued has failed before and waits for its next try.
    pub rest_secs: Option<u64>,
    /// The older recordings in the queue wait because QSOs are being logged.
    pub older_wait: bool,
    pub last_error: Option<String>,
    /// Whether uploads count against limits now, by the site's clock.
    pub metering_on: Option<bool>,
    pub metering_starts_at: Option<i64>,
    pub left: Option<Left>,
    pub free: BTreeMap<String, u64>,
    pub account: Option<Account>,
    /// Backfill codes that apply to this computer.
    pub backfills: Vec<Grant>,
    /// The status line: "All uploaded", "Offline, retrying in 5 min"…
    pub state: String,
    /// "Unlimited QSO search index uploads until 1 January 2027" or "1,742 left"; `None` when not known.
    pub limits: Option<String>,
    /// "K3IT: 742 free this year · 1,000 paid · expires 5 March 2027".
    pub limits_detail: Option<String>,
    /// The metering start date while uploads are unlimited: "1 January 2027".
    pub unlimited_until: Option<String>,
    /// The free uploads per callsign per year, once the site has shown it.
    pub free_per_year: Option<u64>,
    /// This station's call, when the site gives it a yearly free amount of its own.
    pub free_call: Option<String>,
    pub free_cap: Option<u64>,
    /// Older recordings are being looked for.
    pub backfilling: bool,
    /// Older recordings not on the site yet.
    pub older: backfill::OlderView,
}

pub struct Uploader {
    engine: Arc<Engine>,
    pub queue: Queue,
    agent: ureq::Agent,
    server: String,
    cred_file: PathBuf,
    timing: Timing,
    label: String,
    creds: Mutex<Option<Credentials>>,
    st: Mutex<Inner>,
    wake: Condvar,
    stop: AtomicBool,
    thread: Mutex<Option<JoinHandle<()>>>,
    /// Most uploads at once,
    streams: usize,
    /// how many the line is quick enough for, by the last uploads,
    at_once: Mutex<usize>,
    /// and how many are going now.
    in_flight: AtomicUsize,
    workers: Mutex<Vec<JoinHandle<()>>>,
    backfilling: AtomicBool,
    older: Mutex<backfill::Older>,
    /// Number of the last scan for older recordings that was started; earlier ones stop.
    scan_no: AtomicU64,
    /// When the site was last asked which recordings it has.
    last_check: Mutex<Option<Instant>>,
    /// Names the recordings that the command line has made full or condensed.
    told: PathBuf,
}

/// Whether the site can take the new version of a recording that it has.
enum Room {
    /// The old one is gone.
    Free,
    /// The one it has is the same.
    Same,
    /// It has the old one from somewhere else too, so that one stays.
    Kept,
}

/// The file that names the changed recordings, next to the settings.
fn told_file(config_file: &Path, server: &str) -> PathBuf {
    config_file.with_file_name(format!("upload-changed{}.json", client::suffix(server)))
}

/// Tells the qsorder with these settings, now or when it starts the next time, that these recordings are
/// full now, or condensed again. False if it has never had anything to upload.
pub fn tell_changed(config_file: &Path, server: Option<&str>, files: &[PathBuf]) -> anyhow::Result<bool> {
    let server = server.unwrap_or(client::SERVER);
    let queue = config_file.with_file_name(format!("upload-queue{}.redb", client::suffix(server)));
    if files.is_empty() || !queue.is_file() {
        return Ok(false);
    }
    let told = told_file(config_file, server);
    let mut all: Vec<PathBuf> =
        std::fs::read(&told).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    for f in files {
        all.push(std::path::absolute(f)?);
    }
    let part = told.with_extension("part");
    std::fs::write(&part, serde_json::to_vec(&all)?).with_context(|| part.display().to_string())?;
    crate::files::rename(&part, &told).with_context(|| told.display().to_string())?;
    Ok(true)
}

/// A random number in `[0, 1)`.
fn unit() -> f64 {
    let mut b = [0u8; 8];
    getrandom::fill(&mut b).ok();
    (u64::from_le_bytes(b) >> 11) as f64 / (1u64 << 53) as f64
}

/// The calendar date of a Unix time, in UTC: "1 January 2027".
pub fn utc_date(secs: i64) -> String {
    Utc.timestamp_opt(secs, 0).single().map(|t| t.format("%-d %B %Y").to_string()).unwrap_or_default()
}

/// `2500` → "2,500".
pub fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// `k3it-p` → "K3IT/P".
pub fn display_call(call: &str) -> String {
    call.replace('-', "/").to_uppercase()
}

/// "45 s", "5 min", "2 h".
fn span(d: Duration) -> String {
    let s = d.as_secs_f64().ceil() as u64;
    match s {
        0..90 => format!("{s} s"),
        90..5400 => format!("{} min", s.div_ceil(60)),
        _ => format!("{} h", s.div_ceil(3600)),
    }
}

/// How many uploads may go at once after one that took `took` (`None`: it ran out of time), when
/// `now` were allowed and `most` is the limit. `waiting`: more are waiting to be sent. On a slow line
/// it goes down to one: split among many, the line would be too slow for any of them to get through
/// in time.
fn next_at_once(now: usize, most: usize, took: Option<Duration>, waiting: bool, t: &Timing) -> usize {
    let n = match took {
        None => now / 2,
        Some(d) if d > t.slow => now.saturating_sub(1),
        Some(d) if d < t.quick && waiting => now + 1,
        Some(_) => now,
    };
    n.clamp(1, most)
}

/// What the site has said, for the limits lines.
pub struct Seen<'a> {
    pub me: Option<&'a Me>,
    pub left: Option<&'a Left>,
    /// `left` came after `me`.
    pub left_newer: bool,
    pub full_free: Option<u64>,
    /// Metering is on by the site's clock.
    pub metering_on: bool,
}

/// The limits line and its detail line, from what the site last reported.
pub fn limits(s: &Seen) -> (Option<String>, Option<String>) {
    let Some(me) = s.me else { return (None, None) };
    let paid = match (s.left, &me.account) {
        (Some(l), _) if s.left_newer => l.paid,
        (_, Some(a)) => a.paid,
        (Some(l), None) => l.paid,
        (None, None) => 0,
    };
    let expires = me
        .account
        .iter()
        .flat_map(|a| &a.packs)
        .filter(|p| p.remaining > 0 && p.expires_at > 0)
        .map(|p| p.expires_at)
        .min()
        .map(|t| format!(" · expires {}", utc_date(t)));
    let paid_part =
        (paid > 0 || me.account.is_some()).then(|| format!("{} paid{}", thousands(paid), expires.unwrap_or_default()));
    if !s.metering_on {
        let main = format!("Unlimited QSO search index uploads until {}", utc_date(me.metering.starts_at));
        return (Some(main), paid_part.filter(|_| paid > 0));
    }
    let free = s.left.map(|l| l.free).or_else(|| me.free.values().min().copied()).or(s.full_free);
    let Some(free) = free else { return (None, paid_part) };
    let call = s.left.map(|l| l.call.clone()).filter(|c| !c.is_empty()).or_else(|| {
        let mut calls = me.free.keys();
        calls.next().filter(|_| calls.next().is_none()).cloned()
    });
    let mut detail = match call {
        Some(c) => format!("{}: {} free this year", display_call(&c), thousands(free)),
        None => format!("{} free this year", thousands(free)),
    };
    if let Some(p) = paid_part {
        detail += &format!(" · {p}");
    }
    (Some(format!("{} left", thousands(free + paid))), Some(detail))
}

impl Uploader {
    /// Starts the uploader thread. It stays idle while uploads are off in the settings.
    pub fn spawn(engine: Arc<Engine>, config_file: &Path, opts: Options) -> anyhow::Result<Arc<Uploader>> {
        let server = opts.server.trim_end_matches('/').to_owned();
        // A test server gets a key file and a queue of its own, so testing never touches the
        // real ones.
        let suffix = client::suffix(&server);
        let cred_file = config_file.with_file_name(format!("credentials{suffix}.json"));
        let queue = Queue::open(&config_file.with_file_name(format!("upload-queue{suffix}.redb")), opts.queue_wait)?;
        let creds = match credentials::load(&cred_file) {
            Ok(c) => c.filter(|c| c.server.trim_end_matches('/') == server),
            Err(e) => {
                engine.log(Level::Warn, format!("upload: {e:#}; a new key will be made"), None);
                None
            }
        };
        let st = Inner { has_key: creds.is_some(), me_wanted: true, ..Inner::default() };
        let streams = opts.streams.unwrap_or_else(|| thread::available_parallelism().map_or(1, |n| n.get())).max(1);
        let me = Arc::new(Uploader {
            engine,
            queue,
            agent: client::agent(),
            server,
            cred_file,
            timing: opts.timing,
            label: crate::web::computer_name().unwrap_or_default(),
            creds: Mutex::new(creds),
            st: Mutex::new(st),
            wake: Condvar::new(),
            stop: AtomicBool::new(false),
            thread: Mutex::new(None),
            streams,
            at_once: Mutex::new(streams.min(2)),
            in_flight: AtomicUsize::new(0),
            workers: Mutex::new(vec![]),
            backfilling: AtomicBool::new(false),
            older: Mutex::default(),
            scan_no: AtomicU64::new(0),
            last_check: Mutex::new(None),
            told: told_file(config_file, &opts.server),
        });
        let u = Arc::clone(&me);
        *lock(&me.thread) = Some(crash::keep_running(&me.engine, "uploading", move || u.run()));
        if me.engine.cfg().upload {
            me.start_scan(false).ok();
        }
        Ok(me)
    }

    /// Ends the thread after its current step; uploads in flight finish first.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.poke();
        if let Some(t) = lock(&self.thread).take() {
            t.join().ok();
        }
        for w in std::mem::take(&mut *lock(&self.workers)) {
            w.join().ok();
        }
    }

    /// Wakes the thread early, to look at the settings and the queue now.
    pub fn poke(&self) {
        lock(&self.st).woken = true;
        self.wake.notify_all();
    }

    fn log(&self, level: Level, text: String) {
        self.engine.log(level, text, None);
    }

    /// Queues a clip just recorded, unless there is no sound in it, and follows new names.
    pub fn on_clip(&self, news: ClipNews) {
        match news {
            ClipNews::Saved { path, silent: false } => self.enqueue(path, true),
            // Noted with uploads off too, so it is not found as an older recording later.
            ClipNews::Saved { path, silent: true } => {
                match std::path::absolute(path).and_then(|p| Ok((queue::read_file(&p)?, p))) {
                    Ok((file, p)) => self.pass_over(&p, &file, Content::Silent),
                    Err(e) => log::warn!("upload: reading {}: {e}", path.display()),
                }
                if self.engine.cfg().upload {
                    let name = path.file_name().unwrap_or_default().to_string_lossy();
                    self.log(Level::Info, format!("{name} not uploaded: it is silent"));
                }
            }
            ClipNews::Renamed { from, to } => {
                if let Err(e) = self.renamed(from, to) {
                    self.log(Level::Warn, format!("upload: {} has a new name: {e:#}", from.display()));
                }
            }
            ClipNews::Changed { path } => self.changed(path),
        }
    }

    /// A recording was made full, or condensed again. The site gets it as it is now, in place of the one
    /// that it has.
    fn changed(&self, path: &Path) {
        let look = || -> anyhow::Result<()> {
            let path = std::path::absolute(path)?;
            let file = queue::read_file(&path)?;
            if self.queue.scanned(&path).is_some_and(|s| s.content == Some(Content::Silent)) {
                self.pass_over(&path, &file, Content::Silent);
            }
            // Found by the last search for older recordings.
            for f in lock(&self.older).found.iter_mut().filter(|f| f.path == path) {
                (f.md5, f.size) = (file.md5.clone(), file.size);
            }
            let send = self.queue.state_of(&path).is_some() && self.takes_name(&path);
            if send
                && self.takes_audio(&path, &file.data)
                && self.queue.changed(&path, file.md5, file.size, Utc::now())?
            {
                self.poke();
            }
            Ok(())
        };
        if let Err(e) = look() {
            self.log(Level::Warn, format!("upload: {} has changed: {e:#}", path.display()));
        }
    }

    /// Recordings that the command line has made full or condensed.
    fn look_what_changed(&self) {
        let Ok(told) = std::fs::read(&self.told) else { return };
        // The path as the queue has it: the same folder can be written in several ways.
        let dir = std::path::absolute(self.engine.cfg().dir).unwrap_or_default();
        let real = dir.canonicalize();
        let as_queued = |p: &PathBuf| -> Option<PathBuf> {
            Some(dir.join(p.canonicalize().ok()?.strip_prefix(real.as_ref().ok()?).ok()?))
        };
        for path in serde_json::from_slice::<Vec<PathBuf>>(&told).unwrap_or_default() {
            self.changed(&as_queued(&path).unwrap_or(path));
        }
        // More may have been added meanwhile: then all of them once more.
        if std::fs::read(&self.told).is_ok_and(|now| now == told)
            && let Err(e) = crate::files::remove(&self.told)
        {
            log::warn!("upload: {}: {e}", self.told.display());
        }
    }

    /// A clip has another name because its QSO was corrected in the log. The site gets it under that
    /// name; a copy that it has under the old one is removed there.
    fn renamed(&self, from: &Path, to: &Path) -> anyhow::Result<()> {
        let (from, path) = (std::path::absolute(from)?, std::path::absolute(to)?);
        let file = queue::read_file(&path)?;
        if self.queue.scanned(&from).is_some_and(|s| s.content == Some(Content::Silent)) {
            self.pass_over(&path, &file, Content::Silent);
        }
        let basename = names::site_name(&path).context("the file has no usable name")?;
        // Found by the last search for older recordings.
        for f in lock(&self.older).found.iter_mut().filter(|f| f.path == from) {
            (f.path, f.basename) = (path.clone(), basename.clone());
            (f.md5, f.size) = (file.md5.clone(), file.size);
        }
        // Only what was in the queue goes there under the new name.
        if self.queue.state_of(&from).is_some() {
            let again = self.takes_name(&path) && self.takes_audio(&path, &file.data);
            let new = New { path, basename, md5: file.md5, size: file.size, live: true };
            self.queue.renamed(&from, new, again, Utc::now())?;
            self.poke();
        }
        Ok(())
    }

    /// Queues a clip, if uploads are on and its name and contents are ones the site takes.
    pub fn enqueue(&self, path: &Path, live: bool) {
        if !self.takes_name(path) {
            return;
        }
        let add = || -> anyhow::Result<()> {
            let path = std::path::absolute(path)?;
            let c = queue::read_file(&path).with_context(|| format!("reading {}", path.display()))?;
            if !self.takes_audio(&path, &c.data) {
                return Ok(());
            }
            let basename = names::site_name(&path).context("the file has no usable name")?;
            if self.queue.add(path, basename, c.md5, c.size, live, Utc::now())? {
                self.poke();
            }
            Ok(())
        };
        if let Err(e) = add() {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            self.log(Level::Warn, format!("upload: could not queue {name}: {e:#}"));
        }
    }

    /// Whether uploads are on, and the site takes this file name. The log tells if it does not.
    fn takes_name(&self, path: &Path) -> bool {
        if !self.engine.cfg().upload {
            return false;
        }
        let skip = names::upload_check(path).err();
        if let Some(skip) = &skip {
            self.not_taken(Level::Info, path, skip);
        }
        skip.is_none()
    }

    /// Whether the site takes a file with these contents. The log tells if it does not.
    fn takes_audio(&self, path: &Path, file: &[u8]) -> bool {
        let skip = names::audio_check(path, file).err();
        if let Some(skip) = &skip {
            self.not_taken(Level::Warn, path, skip);
        }
        skip.is_none()
    }

    fn not_taken(&self, level: Level, path: &Path, skip: &names::Skip) {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        self.log(level, format!("{name} not uploaded: {skip}"));
    }

    fn run(self: &Arc<Self>) {
        while !self.stop.load(Ordering::SeqCst) {
            let wait = self.step().min(self.timing.idle);
            let st = lock(&self.st);
            let (mut st, _) = self.wake.wait_timeout_while(st, wait, |s| !s.woken).unwrap_or_else(|e| e.into_inner());
            st.woken = false;
        }
    }

    /// A client with this computer's key, made now if needed.
    fn client(&self) -> Result<Client, Fail> {
        let mut creds = lock(&self.creds);
        if creds.is_none() {
            let (key, key_id) = client::create_install(&self.agent, &self.server, &self.label)?;
            let c = Credentials { server: self.server.clone(), key, key_id, created_at: Utc::now().to_rfc3339() };
            if let Err(e) = credentials::save(&self.cred_file, &c) {
                self.log(Level::Warn, format!("upload: {e:#}; the key is kept until qsorder stops"));
            }
            *creds = Some(c);
            let mut st = lock(&self.st);
            st.has_key = true;
            st.me_wanted = true;
        }
        let c = creds.as_ref().expect("made above");
        Ok(Client::new(self.agent.clone(), &self.server, &c.key))
    }

    /// Whether qsorder would need a new upload key with this config file: the key is in the folder of the
    /// config file that is used now, and there is none in the other one's.
    pub fn key_stays_behind(&self, config_file: &Path) -> bool {
        let there = self.cred_file.file_name().map(|name| config_file.with_file_name(name));
        self.has_key() && there.is_some_and(|f| !f.exists())
    }

    fn has_key(&self) -> bool {
        lock(&self.creds).is_some()
    }

    /// Whether only new clips go out now. While QSOs are being logged, older recordings take nothing
    /// from the internet connection, which may be needed for the contest.
    fn live_only(&self) -> bool {
        self.engine.last_qso().is_some_and(|t| t.elapsed() < self.timing.contest)
    }

    /// One look at the settings, the site and the queue. Returns how long to rest.
    fn step(self: &Arc<Self>) -> Duration {
        let idle = self.timing.idle;
        self.look_what_changed();
        let on = self.engine.cfg().upload;
        let now = Instant::now();
        {
            let mut st = lock(&self.st);
            st.enabled = on;
            if !on {
                return idle;
            }
            if let Some((until, _)) = &st.paused {
                if *until > now {
                    return *until - now;
                }
                st.paused = None;
            }
            if let Some((_, until)) = st.backoff
                && until > now
            {
                return until - now;
            }
        }
        let live_only = self.live_only();
        let waiting = self.queue.next(Utc::now(), live_only).is_some();
        // The key is made when there is something to send, not before.
        if !waiting && !self.has_key() {
            return idle;
        }
        let client = match self.client() {
            Ok(c) => c,
            Err(f) => {
                self.failed(f);
                return Duration::ZERO;
            }
        };
        if self.me_due(now) {
            // Cleared before asking, not on the answer: a code connected meanwhile asks again,
            // since this answer may predate it.
            lock(&self.st).me_wanted = false;
            match self.ask_me(&client) {
                Ok(me) => self.got_me(me),
                Err(f) => {
                    lock(&self.st).me_wanted = true;
                    self.failed(f);
                    return Duration::ZERO;
                }
            }
        }
        let blocked = lock(&self.st).blocked;
        if !matches!(blocked, Some(Blocked::Reconnect | Blocked::Disabled)) {
            self.remove_old_names(&client);
        }
        if blocked.is_some() {
            return idle;
        }
        // Each stream sends one job and wakes this thread when it is done.
        let capped = self.engine.cfg().upload_max_kbps.is_some();
        let mut workers = lock(&self.workers);
        workers.retain(|w| !w.is_finished());
        loop {
            // In this order: a stream that is done has noted before what stops the next ones.
            let going = self.in_flight.load(Ordering::SeqCst);
            let (stop, all_fail) = {
                let st = lock(&self.st);
                (st.must_wait(), st.all_fail())
            };
            let most = if capped || all_fail { 1 } else { *lock(&self.at_once) };
            if stop || going >= most {
                break;
            }
            let Some(job) = self.queue.claim(Utc::now(), live_only) else { break };
            self.in_flight.fetch_add(1, Ordering::SeqCst);
            let (me, client, back) = (Arc::clone(self), client.clone(), job.clone());
            let started = thread::Builder::new().name("upload".into()).spawn(move || {
                let again = job.clone();
                let (id, path) = (job.id, job.path.clone());
                if let Err(e) = crash::catch(|| me.send(&client, job)) {
                    me.not_sent(again, &format!("{e:#}"));
                }
                // If it has another name too, that one is in the queue as it is now.
                if me.queue.changed_meanwhile(id) && path.is_file() {
                    me.changed(&path);
                }
                me.in_flight.fetch_sub(1, Ordering::SeqCst);
                me.poke();
            });
            match started {
                Ok(worker) => workers.push(worker),
                Err(e) => {
                    self.not_sent(back, &e.to_string());
                    self.in_flight.fetch_sub(1, Ordering::SeqCst);
                }
            }
        }
        idle
    }

    /// Removes the copies from the site that have an old name, because the QSOs were corrected in the
    /// log.
    fn remove_old_names(&self, client: &Client) {
        let mut last = lock(&self.st).removal;
        if last.is_some_and(|(_, at)| at > Instant::now()) {
            return;
        }
        for name in self.queue.removals(REMOVE) {
            match client.remove(&name) {
                Ok(true) => self.log(Level::Info, format!("upload: {name} removed from the site, it was corrected")),
                Ok(false) => log::debug!("upload: the site does not have {name}"),
                // Later; the uploads do not wait for this.
                Err(f) => {
                    log::debug!("upload: {name} not removed: {f}");
                    let waits = &self.timing.file_backoff;
                    let step = last.map_or(0, |(s, _)| (s + 1).min(waits.len() - 1));
                    lock(&self.st).removal = Some((step, Instant::now() + waits[step]));
                    return;
                }
            }
            last = None;
            lock(&self.st).removal = last;
            if let Err(e) = self.queue.removed(&name) {
                self.log(Level::Error, format!("upload: {e:#}"));
                return;
            }
        }
    }

    /// Puts a job back that could not be sent because of a problem on this computer, for a later
    /// try.
    fn not_sent(&self, mut job: Job, why: &str) {
        self.log(Level::Error, format!("upload: {} not sent: {why}", job.basename));
        self.put_off(&mut job);
        if let Err(e) = self.queue.set(&job, State::Pending, Some(why.into())) {
            self.log(Level::Error, format!("upload: {e:#}"));
        }
    }

    /// Gives a job that failed a wait of its own, longer each time.
    fn put_off(&self, job: &mut Job) -> Duration {
        let waits = &self.timing.file_backoff;
        let wait = waits[(job.fails as usize).min(waits.len() - 1)].mul_f64(0.8 + 0.4 * unit());
        job.fails += 1;
        job.next_attempt_at = Some(Utc::now().timestamp_millis() + wait.as_millis() as i64);
        wait
    }

    /// An upload failed, but the site can be reached: only this file waits, and the others go on.
    /// Unless `MANY` in a row fail: then all of them wait.
    fn file_failed(&self, job: &mut Job, why: &str) {
        let wait = self.put_off(job);
        let mut st = lock(&self.st);
        st.failing.insert(job.id);
        let all = st.all_fail();
        drop(st);
        let name = job.path.file_name().unwrap_or_default().to_string_lossy();
        if all {
            self.failed(Fail::Offline(why.into()));
        } else if job.fails == 1 {
            self.log(Level::Info, format!("{name} not uploaded yet ({why}), trying again in {}", span(wait)));
        } else if job.fails == self.timing.file_backoff.len() as u32 {
            let text = format!("{name} failed {} times ({why}): tried again now and then, the others go on", job.fails);
            self.log(Level::Warn, text);
        } else {
            log::debug!("upload: {name} failed {} times ({why})", job.fails);
        }
    }

    /// Whether to ask `/v1/me` now.
    fn me_due(&self, now: Instant) -> bool {
        let st = lock(&self.st);
        let Some(at) = st.me_at else { return true };
        st.me_wanted
            || st.backoff.is_some_and(|(_, until)| at < until) // probing a flaky link with a small request, not a file
            || (st.blocked.is_some() && now >= at + self.timing.blocked_check)
            || (st.purchase_until.is_some_and(|u| now < u) && now >= at + self.timing.purchase_every)
            || st.switch_at.is_some_and(|t| now >= t)
    }

    /// Asks the site about this computer. Its answer also tells whether the clock is right.
    fn ask_me(&self, client: &Client) -> Result<Me, Fail> {
        let asked = Utc::now();
        let me = client.me()?;
        if me.server_time > 0 {
            self.engine.internet_time(me.server_time, asked);
        }
        Ok(me)
    }

    fn got_me(&self, me: Me) {
        let now = Instant::now();
        let mut st = lock(&self.st);
        if !st.all_fail() && st.backoff.take().is_some() {
            self.log(Level::Info, "upload: back online".into());
        }
        st.last_error = None;
        // Older servers do not say the yearly amount; before metering their counts are full.
        if me.free_per_year.is_some() {
            st.full_free = me.free_per_year;
        } else if !me.metering.on {
            st.full_free = me.free.values().copied().max().or(st.full_free);
        }
        // Ask again when metering starts, or else when the next year (UTC) begins, a few
        // minutes apart from other stations.
        let server_now = DateTime::from_timestamp(me.server_time, 0).unwrap_or_else(Utc::now);
        let next_year = Utc.with_ymd_and_hms(server_now.year() + 1, 1, 1, 0, 0, 0).single();
        let switch = if !me.metering.on && me.metering.starts_at > me.server_time {
            Some(me.metering.starts_at)
        } else {
            next_year.map(|t| t.timestamp())
        };
        st.switch_at = switch.map(|t| {
            let jitter = self.timing.switch_jitter.mul_f64(unit());
            now + until(t, me.server_time) + jitter
        });
        match st.blocked {
            Some(Blocked::Reconnect | Blocked::Disabled) => {
                self.log(Level::Info, "upload: the site accepts uploads from this PC again".into());
                st.blocked = None;
            }
            Some(Blocked::NoCredits) if has_room(&me, st.left.as_ref(), metering_on(&me, Some(now), now)) => {
                self.log(Level::Info, "upload: uploads available again".into());
                st.blocked = None;
            }
            _ => {}
        }
        let first = !std::mem::replace(&mut st.announced, true);
        st.me = Some(me);
        st.me_at = Some(now);
        st.heard = Some(now);
        if first {
            let me = st.me.as_ref().expect("just set");
            let account = if me.install.connected { "connected to an account" } else { "not connected to an account" };
            let (line, _) = self.limits_of(&st, now);
            let line = line.map(|l| format!(", {l}")).unwrap_or_default();
            let queued = self.queue.counts().pending;
            drop(st);
            self.log(Level::Info, format!("upload: on, this PC is {account}{line}, {queued} queued"));
        }
    }

    /// Acts on a failed call that is not about one particular file.
    fn failed(&self, f: Fail) {
        let now = Instant::now();
        let mut st = lock(&self.st);
        match f {
            // Other streams failing too, in the same outage.
            Fail::Offline(e) if st.backoff.is_some_and(|(_, until)| until > now) => {
                log::debug!("upload: still offline ({e})");
                st.last_error = Some(e);
            }
            Fail::Offline(e) => {
                let step = st.backoff.map_or(0, |(s, _)| (s + 1).min(self.timing.backoff.len() - 1));
                let base = self.timing.backoff[step];
                let wait = base.mul_f64(0.8 + 0.4 * unit());
                if st.backoff.is_none() {
                    let what = if st.all_fail() { "all uploads fail" } else { "offline" };
                    self.log(Level::Warn, format!("upload: {what} ({e}), retrying in {}", span(wait)));
                } else {
                    log::debug!("upload: still offline ({e})");
                }
                st.backoff = Some((step, now + wait));
                st.last_error = Some(e);
            }
            Fail::Wait { secs, code } => {
                let text = if code == "uploads-paused" {
                    "upload: paused by the site, clips are kept and sent later".to_owned()
                } else {
                    format!("upload: the site is busy ({code}), retrying in {}", span(Duration::from_secs(secs)))
                };
                self.log(Level::Info, text);
                st.paused = Some((now + Duration::from_secs(secs), code));
            }
            Fail::InvalidKey => {
                if st.blocked != Some(Blocked::Reconnect) {
                    self.log(Level::Warn, "upload: this PC's upload key is no longer valid, reconnect it".into());
                }
                st.blocked = Some(Blocked::Reconnect);
            }
            Fail::Disabled => {
                if st.blocked != Some(Blocked::Disabled) {
                    self.log(Level::Warn, "upload: this PC's account is disabled".into());
                }
                st.blocked = Some(Blocked::Disabled);
            }
            Fail::NoCredits(left) => {
                if st.blocked != Some(Blocked::NoCredits) {
                    self.log(Level::Warn, "upload: out of uploads, clips are kept until more are bought".into());
                }
                st.blocked = Some(Blocked::NoCredits);
                if let Some(l) = left {
                    st.left = Some(l);
                    st.left_at = Some(now);
                }
            }
            // Not expected outside an upload; wait a while rather than ask again at once.
            other => {
                let wait = self.timing.backoff[0];
                st.last_error = Some(other.to_string());
                st.backoff = Some((0, now + wait));
            }
        }
    }

    /// Sends one claimed job and records the outcome.
    fn send(&self, client: &Client, mut job: Job) {
        let name = job.path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let set = |job: &Job, state, err: Option<String>| {
            if let Err(e) = self.queue.set(job, state, err) {
                self.log(Level::Error, format!("upload: {e:#}"));
            }
        };
        let max = self.max_bytes();
        let Ok(file) = queue::read_file(&job.path) else {
            // Perhaps its QSO was just corrected in the log: the file has its new name a moment before
            // the queue is told.
            let until = Instant::now() + NEWS;
            while !self.queue.to_be_removed(&job.basename) && Instant::now() < until {
                thread::sleep(Duration::from_millis(20));
            }
            match self.queue.set(&job, State::Rejected, Some(queue::FILE_MISSING.into())) {
                Ok(State::Rejected) => self.log(Level::Warn, format!("{name} not uploaded: the file is gone")),
                Ok(_) => {} // it goes under its new name
                Err(e) => self.log(Level::Error, format!("upload: {e:#}")),
            }
            return;
        };
        if file.size > max {
            set(&job, State::Rejected, Some("too long".into()));
            self.log(Level::Warn, format!("{name} not uploaded: longer than about 2 minutes"));
            return;
        }
        // Queued by an older version, or damaged since.
        if let Err(skip) = names::audio_check(&job.path, &file.data) {
            self.pass_over(&job.path, &file, Content::Damaged);
            // With the hash of the file as it is, so it can be queued again once repaired.
            (job.md5, job.size) = (file.md5, file.size);
            set(&job, State::Rejected, Some(skip.to_string()));
            let level = if job.live { Level::Warn } else { Level::Info };
            self.log(level, format!("{name} not uploaded: {skip}"));
            return;
        }
        if (!job.md5.is_empty() && file.md5 != job.md5) || file.size != job.size {
            // Changed since it was queued: it goes as it is now. If qsorder ended while it was sending
            // the file as it was, the site may have that.
            if job.replaces.is_empty() {
                job.replaces = std::mem::take(&mut job.md5);
            }
            (job.md5, job.size) = (file.md5.clone(), file.size);
        }
        if job.md5.is_empty() {
            // Queued before uploads used MD5: take the hash of the file as it is.
            job.md5 = file.md5.clone();
        }
        if !job.replaces.is_empty() {
            match self.make_room(client, &job) {
                Ok(Room::Free) => {}
                Ok(Room::Same) => return set(&job, State::Done, None),
                Ok(Room::Kept) => {
                    if !std::mem::replace(&mut lock(&self.st).kept_told, true) {
                        let text =
                            "the site keeps the version that it got first, through Dropbox or from another station";
                        self.log(Level::Warn, format!("{name}: {text} (told once)"));
                    }
                    // The QSO is there, with the old audio.
                    job.md5 = std::mem::take(&mut job.replaces);
                    return set(&job, State::Done, None);
                }
                Err(f) => return self.not_replaced(client, job, f),
            }
        }
        let kbps = self.engine.cfg().upload_max_kbps;
        let start = Instant::now();
        let answer = client.put(&job, kbps, self.timing.answer);
        if !matches!(answer, Err(Fail::Offline(_) | Fail::Slow)) {
            lock(&self.st).heard = Some(Instant::now());
        }
        if kbps.is_none() && matches!(answer, Ok(_) | Err(Fail::Slow)) {
            let took = answer.is_ok().then(|| start.elapsed());
            let waiting = self.queue.next(Utc::now(), self.live_only()).is_some();
            let mut n = lock(&self.at_once);
            *n = next_at_once(*n, self.streams, took, waiting, &self.timing);
        }
        match answer {
            Ok(left) => {
                set(&job, State::Done, None);
                let mut st = lock(&self.st);
                if st.backoff.take().is_some() {
                    self.log(Level::Info, "upload: uploads work again".into());
                }
                st.failing.clear();
                st.last_error = None;
                if let Some(l) = left {
                    let said = st.me.as_ref().is_some_and(|m| m.free_per_year.is_some());
                    if !said && !metering_on_st(&st, Instant::now()) {
                        st.full_free = Some(l.free.max(st.full_free.unwrap_or(0)));
                    }
                    st.left = Some(l);
                    st.left_at = Some(Instant::now());
                }
                drop(st);
                let queued = self.queue.counts().pending;
                self.log(Level::Info, format!("uploaded {name} ({queued} queued)"));
            }
            Err(Fail::Mismatch(code)) => {
                job.attempts += 1;
                let state = if job.attempts > 2 { State::Rejected } else { State::Pending };
                if state == State::Rejected {
                    self.log(Level::Warn, format!("{name} not uploaded: {code}"));
                }
                set(&job, state, Some(code));
            }
            Err(Fail::Refused { code, .. }) => {
                self.log(Level::Warn, format!("{name} not uploaded: the site refused it ({code})"));
                // Before the job is finished: from then on a scan looks at the file again.
                match code.as_str() {
                    "bad-magic" | "ext-magic-mismatch" | "too-small" => {
                        self.pass_over(&job.path, &file, Content::Damaged)
                    }
                    "too-large" => self.pass_over(&job.path, &file, Content::TooLong),
                    _ => {}
                }
                set(&job, State::Rejected, Some(code));
            }
            Err(Fail::Conflict) => {
                self.log(Level::Warn, format!("{name} not uploaded: the site has a different file with this name"));
                set(&job, State::Conflict, Some("conflict".into()));
            }
            Err(f) => self.not_now(client, job, f),
        }
    }

    /// A job could not be sent now, and waits.
    fn not_now(&self, client: &Client, mut job: Job, f: Fail) {
        // The wait first, then the job back, with the wait as its retry time: no other stream may
        // send it again in between.
        let why = match f {
            Fail::Offline(_) | Fail::Slow => {
                let why = if let Fail::Offline(e) = f { e } else { f.to_string() };
                // Whether the line is down, or only this upload does not work, a small request tells.
                match self.ask_me(client) {
                    Ok(me) => {
                        self.got_me(me);
                        self.file_failed(&mut job, &why);
                    }
                    Err(f) => {
                        self.failed(f);
                        job.next_attempt_at = self.resume_ms();
                    }
                }
                why
            }
            f => {
                let why = f.to_string();
                self.failed(f);
                job.next_attempt_at = self.resume_ms();
                why
            }
        };
        if let Err(e) = self.queue.set(&job, State::Pending, Some(why)) {
            self.log(Level::Error, format!("upload: {e:#}"));
        }
    }

    /// The recording that a job is to replace could not be removed from the site now. If the site asks to
    /// wait, or does not like the request, only this job waits.
    fn not_replaced(&self, client: &Client, mut job: Job, f: Fail) {
        match f {
            Fail::Wait { secs, code } if code != "uploads-paused" => {
                job.next_attempt_at = Some(Utc::now().timestamp_millis() + secs as i64 * 1000);
                if let Err(e) = self.queue.set(&job, State::Pending, Some(code)) {
                    self.log(Level::Error, format!("upload: {e:#}"));
                }
            }
            Fail::Refused { .. } | Fail::Mismatch(_) | Fail::Conflict | Fail::OtherAccount => {
                self.not_now(client, job, Fail::Offline(f.to_string()))
            }
            f => self.not_now(client, job, f),
        }
    }

    /// Removes the recording that a job is to replace from the site, which never takes other audio under a
    /// name that it has. It is asked afterwards whether it has the old one from somewhere else too: an
    /// upload would be refused then, and after many of those the site makes this computer wait.
    fn make_room(&self, client: &Client, job: &Job) -> Result<Room, Fail> {
        self.wait_for_turn()?;
        let there = || {
            let r = client.check(&[(job.basename.clone(), job.replaces.clone())]);
            if let Err(Fail::Wait { secs, .. }) = r {
                lock(&self.st).ask_from = Some(Instant::now() + Duration::from_secs(secs));
            }
            r.map(|c| c.present.contains(&job.basename))
        };
        // Changed back before the other version was sent.
        let back = job.md5 == job.replaces;
        if back && there()? {
            return Ok(Room::Same);
        }
        // What is there stays until there is room for the new one.
        if self.nothing_left() {
            return Err(Fail::NoCredits(None));
        }
        client.remove(&job.basename)?;
        if back {
            return Ok(Room::Free);
        }
        match there() {
            Ok(true) => Ok(Room::Kept),
            // It answers no more questions now, but the old one is removed: the new one must go.
            Ok(false) | Err(Fail::Wait { .. }) => Ok(Room::Free),
            Err(f) => Err(f),
        }
    }

    /// Waits until the site may be asked about a recording, as often as it allows. If that takes long, the
    /// error says how long.
    fn wait_for_turn(&self) -> Result<(), Fail> {
        let now = Instant::now();
        let later = lock(&self.st).ask_from.unwrap_or(now).max(now);
        if later - now > PATIENCE {
            return Err(Fail::Wait { secs: (later - now).as_secs() + 1, code: "rate-limited".into() });
        }
        let at = {
            let mut last = lock(&self.last_check);
            let at = last.map_or(now, |t| t + self.timing.check_every).max(later);
            *last = Some(at);
            at
        };
        while let Some(rest) = at.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()) {
            if self.stop.load(Ordering::SeqCst) {
                return Err(Fail::Wait { secs: 0, code: "qsorder is closing".into() });
            }
            thread::sleep(rest.min(Duration::from_millis(100)));
        }
        Ok(())
    }

    /// Whether the site would refuse another upload for lack of free and paid ones, as far as is known.
    fn nothing_left(&self) -> bool {
        let st = lock(&self.st);
        if !metering_on_st(&st, Instant::now()) {
            return false;
        }
        match (&st.left, &st.me) {
            (Some(l), _) if left_newer(&st) => l.free + l.paid + l.backfill == 0,
            (left, Some(me)) => !has_room(me, left.as_ref(), true),
            _ => false,
        }
    }

    /// Keeps scans from counting a file as missing from the site while it stays as it is.
    fn pass_over(&self, path: &Path, file: &Contents, content: Content) {
        let entry = Scanned {
            size: file.size,
            modified: file.modified,
            md5: file.md5.clone(),
            site: Some(Site::Invalid),
            checked_at: Utc::now().timestamp_millis(),
            content: Some(content),
        };
        if let Err(e) = self.queue.save_scanned(&[(path.to_owned(), entry)]) {
            self.log(Level::Warn, format!("upload: {e:#}"));
        }
    }

    /// When a backoff or a pause by the site ends, Unix ms.
    fn resume_ms(&self) -> Option<i64> {
        let st = lock(&self.st);
        let until = st.backoff.map(|(_, u)| u).into_iter().chain(st.paused.as_ref().map(|(u, _)| *u)).max()?;
        let wait = until.saturating_duration_since(Instant::now());
        Some(Utc::now().timestamp_millis() + wait.as_millis() as i64)
    }

    fn limits_of(&self, st: &Inner, now: Instant) -> (Option<String>, Option<String>) {
        limits(&Seen {
            me: st.me.as_ref(),
            left: st.left.as_ref(),
            left_newer: left_newer(st),
            full_free: st.full_free,
            metering_on: metering_on_st(st, now),
        })
    }

    /// What the GUI shows.
    pub fn status(&self) -> Status {
        let now = Instant::now();
        let c = self.queue.counts();
        let st = lock(&self.st);
        let (limits, limits_detail) = self.limits_of(&st, now);
        let me = st.me.as_ref();
        let on = st.me.as_ref().map(|_| metering_on_st(&st, now));
        let paused = st.paused.as_ref().filter(|(u, _)| *u > now);
        let retry = st.backoff.map(|(_, u)| u.saturating_duration_since(now));
        let rest = self.queue.rest(Utc::now());
        let live_only = self.live_only();
        let older_wait = live_only && c.pending > c.live_pending;
        let sending = self.in_flight.load(Ordering::SeqCst) > 0 || self.queue.next(Utc::now(), live_only).is_some();
        // The station's call: the last upload's, or the only one the site lists.
        let call = st.left.as_ref().map(|l| l.call.clone()).filter(|c| !c.is_empty()).or_else(|| {
            let mut calls = me.into_iter().flat_map(|m| m.free.keys());
            calls.next().filter(|_| calls.next().is_none()).cloned()
        });
        let own_cap = me.zip(call).and_then(|(m, c)| m.free_caps.get(&c).map(|n| (c.clone(), *n)));
        let light = if !st.enabled {
            Light::Off
        } else if st.blocked.is_some() {
            Light::Stopped
        } else if paused.is_some() || retry.is_some() {
            Light::Waiting
        } else if st.heard.is_some_and(|t| now.duration_since(t) < self.timing.live_for) {
            Light::Live
        } else if st.me.is_some() {
            Light::Quiet
        } else {
            Light::On
        };
        let state = if !st.enabled {
            "Off".to_owned()
        } else if let Some(b) = st.blocked {
            match (b, &st.left) {
                (Blocked::Reconnect, _) => "Reconnect needed".to_owned(),
                (Blocked::Disabled, _) => "This PC's account is disabled".to_owned(),
                (Blocked::NoCredits, Some(l)) if l.qrz => {
                    format!("Out of uploads: confirm {} on QRZ.com for more", display_call(&l.call))
                }
                (Blocked::NoCredits, _) => "Out of uploads: Buy more".to_owned(),
            }
        } else if let Some((u, code)) = paused {
            if code == "uploads-paused" {
                "Uploads paused by the site; recordings stay queued".to_owned()
            } else {
                format!("The site is busy, retrying in {}", span(*u - now))
            }
        } else if let Some(r) = retry {
            let what = if st.all_fail() { "The site takes no uploads now" } else { "Offline" };
            format!("{what}, retrying in {}", span(r))
        } else if let Some(r) = rest {
            format!("{} queued, trying again in {}", thousands(c.pending as u64), span(r))
        } else if older_wait && !sending {
            format!("{} queued, older recordings wait while QSOs are logged", thousands(c.pending as u64))
        } else if c.pending > 0 {
            format!("Uploading, {} queued", thousands(c.pending as u64))
        } else {
            "All uploaded".to_owned()
        };
        Status {
            enabled: st.enabled,
            light,
            has_key: st.has_key,
            connected: me.map(|m| m.install.connected),
            queued: c.pending,
            queued_live: c.live_pending,
            conflict: c.conflict,
            rejected: c.rejected,
            done_today: c.done_today,
            shared: c.done,
            blocked: st.blocked,
            paused_secs: paused.map(|(u, _)| (*u - now).as_secs()),
            paused_code: paused.map(|(_, c)| c.clone()),
            retry_secs: retry.map(|r| r.as_secs()),
            rest_secs: rest.map(|r| r.as_secs()),
            older_wait,
            last_error: st.last_error.clone(),
            metering_on: on,
            metering_starts_at: me.map(|m| m.metering.starts_at),
            left: st.left.clone(),
            free: me.map(|m| m.free.clone()).unwrap_or_default(),
            account: me.and_then(|m| m.account.clone()),
            backfills: me.map(|m| m.backfills.clone()).unwrap_or_default(),
            state,
            limits,
            limits_detail,
            unlimited_until: me.filter(|_| on == Some(false)).map(|m| utc_date(m.metering.starts_at)),
            free_per_year: st.full_free,
            free_call: own_cap.as_ref().map(|(c, _)| display_call(c)),
            free_cap: own_cap.map(|(_, n)| n),
            backfilling: self.backfilling.load(Ordering::SeqCst),
            older: self.older_view(me, on == Some(true), st.full_free),
        }
    }

    /// The upload state of a clip, for the GUI's badges.
    pub fn state_of(&self, path: &Path) -> Option<State> {
        self.queue.state_of(path)
    }

    /// Enters a registration code (this computer joins its account) or a backfill code (added to
    /// this computer). A registration code of another account than this computer's is refused
    /// with `CodeFail::OtherAccount` unless `switch` is set.
    pub fn connect(&self, code: &str, switch: bool) -> Result<Redeemed, CodeFail> {
        let r = self.client().and_then(|c| c.redeem(code.trim(), switch)).map_err(|f| match f {
            Fail::OtherAccount => CodeFail::OtherAccount,
            Fail::Refused { code, .. } if code == "invalid-code" => CodeFail::Text("That code is not valid.".into()),
            Fail::Wait { .. } => CodeFail::Text("Too many tries. Wait an hour and try again.".into()),
            Fail::Offline(e) => CodeFail::Text(format!("The site could not be reached ({e}).")),
            Fail::Disabled => CodeFail::Text("The account of this code is disabled.".into()),
            Fail::InvalidKey => {
                CodeFail::Text("This PC's key is no longer valid: disconnect this PC, then try again.".into())
            }
            f => CodeFail::Text(f.to_string()),
        })?;
        let mut st = lock(&self.st);
        st.me_wanted = true;
        if st.blocked == Some(Blocked::NoCredits) {
            st.blocked = None;
        }
        drop(st);
        let text = match &r.backfill {
            Some(g) => format!(
                "upload: backfill code added: {} QSOs before {}, {} left",
                g.calls.iter().map(|c| display_call(c)).collect::<Vec<_>>().join(", "),
                utc_date(g.qso_before),
                thousands(g.remaining)
            ),
            None => "upload: this PC is now connected to an account".into(),
        };
        self.log(Level::Info, text);
        self.poke();
        Ok(r)
    }

    /// Revokes this computer's key (if the site can be reached) and forgets it. The next upload
    /// makes a new key, with no account.
    pub fn disconnect(&self) -> anyhow::Result<()> {
        let old = lock(&self.creds).take();
        if let Some(c) = old {
            Client::new(self.agent.clone(), &self.server, &c.key).revoke_self().ok();
        }
        credentials::remove(&self.cred_file)?;
        {
            let mut st = lock(&self.st);
            *st = Inner { enabled: st.enabled, full_free: st.full_free, me_wanted: true, ..Inner::default() };
        }
        self.log(Level::Info, "upload: this PC is disconnected; a new key is made at the next upload".into());
        self.poke();
        Ok(())
    }

    /// A link to the site's page for buying uploads. Afterwards the balance is checked every
    /// couple of minutes for a while, so a purchase shows up soon.
    pub fn buy_link(&self, qsos: Option<u32>) -> Result<String, String> {
        let url = self.client().and_then(|c| c.buy_link(qsos)).map_err(|f| match f {
            Fail::Offline(e) => format!("The site could not be reached ({e})."),
            f => f.to_string(),
        })?;
        lock(&self.st).purchase_until = Some(Instant::now() + self.timing.purchase_for);
        self.poke();
        Ok(url)
    }

    /// The largest file the site takes.
    fn max_bytes(&self) -> u64 {
        lock(&self.st).me.as_ref().and_then(|m| m.max_bytes).unwrap_or(client::MAX_BYTES)
    }

    /// Runs `backfill` on a thread of its own, after a search that is running (the one at start).
    pub fn start_backfill(self: &Arc<Self>, dir: PathBuf) -> Result<(), String> {
        if !self.engine.cfg().upload {
            return Err("Turn uploads on first.".into());
        }
        if !dir.is_dir() {
            return Err(format!("{} is not a folder.", dir.display()));
        }
        let wanted = |me: &Self| !me.stop.load(Ordering::SeqCst);
        self.search(wanted, move |me| {
            if let Err(e) = me.backfill(&dir) {
                me.log(Level::Error, format!("backfill: {e:#}"));
            }
        })
    }

    /// For backfill: the site's answer about these files, with this computer's key.
    pub fn check(&self, items: &[(String, String)]) -> Result<client::Checked, Fail> {
        self.client()?.check(items)
    }
}

/// The time from `now` to `t`, both Unix seconds by the site's clock. Whatever the site says, it is
/// one that can be added to a clock.
fn until(t: i64, now: i64) -> Duration {
    const YEARS: u64 = 10 * 366 * 24 * 3600;
    Duration::from_secs((t.saturating_sub(now).max(0) as u64).min(YEARS))
}

/// Metering is on if the site said so, or its start has passed by the site's clock since.
fn metering_on(me: &Me, me_at: Option<Instant>, now: Instant) -> bool {
    let passed = me_at.is_some_and(|at| now >= at + until(me.metering.starts_at, me.server_time));
    me.metering.on || passed
}

/// Whether the answer to an upload is newer than that of `/v1/me`.
fn left_newer(st: &Inner) -> bool {
    match (st.left_at, st.me_at) {
        (Some(l), Some(m)) => l >= m,
        (l, _) => l.is_some(),
    }
}

fn metering_on_st(st: &Inner, now: Instant) -> bool {
    st.me.as_ref().is_some_and(|me| metering_on(me, st.me_at, now))
}

/// Why a code was not taken.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CodeFail {
    /// A registration code of another account: ask before switching.
    OtherAccount,
    Text(String),
}

/// Whether `/v1/me` shows uploads left for this station (backfill codes included: older
/// recordings in the queue may be covered by one).
fn has_room(me: &Me, left: Option<&Left>, metering: bool) -> bool {
    if !metering || me.account.as_ref().is_some_and(|a| a.paid > 0) || me.backfills.iter().any(|g| g.remaining > 0) {
        return true;
    }
    match left.map(|l| l.call.as_str()).filter(|c| !c.is_empty()) {
        Some(call) => me.free_left(call).is_none_or(|n| n > 0),
        None => me.free.is_empty() || me.free.values().any(|n| *n > 0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use client::{Install, Metering, Pack};

    const JAN_2027: i64 = 1798761600;

    fn me(on: bool, free: &[(&str, u64)], account: Option<Account>) -> Me {
        Me {
            install: Install { connected: account.is_some(), ..Install::default() },
            account,
            free: free.iter().map(|(c, n)| (c.to_string(), *n)).collect(),
            max_bytes: Some(512_000),
            metering: Metering { on, starts_at: JAN_2027 },
            server_time: JAN_2027 - 86400,
            ..Me::default()
        }
    }

    fn left(call: &str, free: u64, paid: u64) -> Left {
        Left { call: call.into(), free, paid, backfill: 0, qrz: false }
    }

    fn lines(me: Option<&Me>, l: Option<&Left>, metering_on: bool) -> (Option<String>, Option<String>) {
        limits(&Seen { me, left: l, left_newer: true, full_free: Some(1000), metering_on })
    }

    #[test]
    fn limits_lines() {
        let pack = Pack { qsos: 2500, remaining: 2500, expires_at: 1804204800 }; // 5 March 2027
        let acct = Account { paid: 2500, packs: vec![pack.clone(), Pack { expires_at: 1900000000, ..pack }] };
        let off = me(false, &[("k3it", 1000)], None);
        let l1000 = left("k3it", 1000, 0);
        // Before metering, the full amount is never shown as a countdown.
        assert_eq!(
            lines(Some(&off), Some(&l1000), false),
            (Some("Unlimited QSO search index uploads until 1 January 2027".into()), None)
        );
        let off_paid = me(false, &[], Some(acct.clone()));
        assert_eq!(
            lines(Some(&off_paid), None, false).1.as_deref(),
            Some("2,500 paid · expires 5 March 2027"),
            "paid uploads bought early are shown"
        );
        // Metering on: free + paid.
        let on = me(true, &[("k3it", 900)], Some(acct));
        assert_eq!(
            lines(Some(&on), Some(&left("k3it", 742, 2500)), true),
            (Some("3,242 left".into()), Some("K3IT: 742 free this year · 2,500 paid · expires 5 March 2027".into()))
        );
        // No upload yet: the smallest free count from /v1/me.
        let two = me(true, &[("k3it", 900), ("k3it-p", 20)], None);
        assert_eq!(lines(Some(&two), None, true), (Some("20 left".into()), Some("20 free this year".into())));
        // A new PC: the map is empty, so the full yearly amount.
        let new = me(true, &[], None);
        assert_eq!(lines(Some(&new), None, true).0.as_deref(), Some("1,000 left"));
        assert_eq!(
            lines(Some(&me(true, &[("w1-k3it", 5)], None)), None, true).1.as_deref(),
            Some("W1/K3IT: 5 free this year")
        );
        // Nothing heard from the site: no guess.
        assert_eq!(lines(None, Some(&l1000), true), (None, None));
    }

    #[test]
    fn a_quick_line_gets_more_uploads_at_once_and_a_slow_one_fewer() {
        let t = Timing::default();
        let s = |n| Some(Duration::from_secs(n));
        assert_eq!(next_at_once(2, 8, s(1), true, &t), 3);
        assert_eq!(next_at_once(8, 8, s(1), true, &t), 8, "the most");
        assert_eq!(next_at_once(3, 8, s(1), false, &t), 3, "no more are needed");
        assert_eq!(next_at_once(3, 8, s(8), true, &t), 3);
        assert_eq!(next_at_once(3, 8, s(20), true, &t), 2);
        assert_eq!(next_at_once(8, 8, None, true, &t), 4, "ran out of time");
        assert_eq!((next_at_once(1, 8, s(20), true, &t), next_at_once(1, 8, None, true, &t)), (1, 1));
    }

    #[test]
    fn metering_follows_the_site_clock() {
        let m = me(false, &[], None);
        let now = Instant::now();
        assert!(!metering_on(&m, Some(now), now));
        assert!(!metering_on(&m, Some(now), now + Duration::from_secs(86399)));
        // A day later by the site's clock, even though the site's answer still says off.
        assert!(metering_on(&m, Some(now), now + Duration::from_secs(86400)));
        assert!(metering_on(&me(true, &[], None), Some(now), now));
        // Nonsense from the site is no reason to crash.
        let never = Me { metering: Metering { on: false, starts_at: i64::MAX }, server_time: i64::MIN, ..m };
        assert!(!metering_on(&never, Some(now), now));
    }

    #[test]
    fn room_after_running_out() {
        let l = left("k3it", 0, 0);
        assert!(!has_room(&me(true, &[("k3it", 0)], None), Some(&l), true));
        assert!(has_room(&me(true, &[("k3it", 0)], None), Some(&l), false), "not metered");
        assert!(has_room(&me(true, &[("k3it", 0)], Some(Account { paid: 100, packs: vec![] })), Some(&l), true));
        assert!(has_room(&me(true, &[("k3it", 1000)], None), Some(&l), true), "a new year");
        assert!(has_room(&me(true, &[], None), Some(&l), true), "not listed: the full amount");
        let capped = Me { free_per_year: Some(1000), free_caps: [("k3it".into(), 0)].into(), ..me(true, &[], None) };
        assert!(!has_room(&capped, Some(&l), true), "a yearly amount of its own");
        let grant = Grant { calls: vec!["k3it".into()], qso_before: JAN_2027, remaining: 5, expires_at: 0 };
        assert!(has_room(&Me { backfills: vec![grant], ..capped }, Some(&l), true), "a backfill code");
    }

    #[test]
    fn formats() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1000), "1,000");
        assert_eq!(thousands(1234567), "1,234,567");
        assert_eq!(utc_date(JAN_2027), "1 January 2027", "midnight UTC is still 1 January");
        assert_eq!(span(Duration::from_secs(45)), "45 s");
        assert_eq!(span(Duration::from_secs(300)), "5 min");
        assert_eq!(span(Duration::from_secs(7200)), "2 h");
        assert_eq!(display_call("k3it-qrp"), "K3IT/QRP");
    }
}
