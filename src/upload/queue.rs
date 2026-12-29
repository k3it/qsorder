//! The upload queue: a small database (`upload-queue.redb` next to the settings) with a row for
//! each clip waiting or sent, so jobs survive restarts and days offline. Audio files are never
//! moved or deleted. Pending jobs never expire, and sent ones are kept: they are how a clip
//! already sent is never sent twice, and how many QSOs this computer has shared.
//!
//! Only unfinished jobs and the counts are held in memory; finished jobs stay on disk.

use super::names::HEAD_BYTES;
use crate::engine::lock;
use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDate, Utc};
use md5::{Digest, Md5};
use redb::{CompactionMode, Database, DatabaseError, ReadableDatabase, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::Metadata,
    io::Read,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant, UNIX_EPOCH},
};

/// Job id → the job as JSON.
const JOBS: TableDefinition<u64, &[u8]> = TableDefinition::new("jobs");
/// Clip path → its newest job.
const PATHS: TableDefinition<&[u8], u64> = TableDefinition::new("paths");
/// Older recordings looked at: path → `Scanned` as JSON.
const SCANS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("scans");
/// Names to remove from the site, because the QSOs were corrected in the log → their new names.
const REMOVALS: TableDefinition<&str, &str> = TableDefinition::new("removals");
/// The database's page cache; the file itself may grow larger.
const CACHE_BYTES: usize = 4 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Pending,
    /// Being sent now. Only ever in memory: after a restart the job is pending again.
    Uploading,
    Done,
    /// The site has a different file under this name. Never retried.
    Conflict,
    /// Refused for good (by the site, or because the file is gone).
    Rejected,
    /// Was finished, but the QSO was corrected in the log, so it goes again under its new name, or the
    /// recording was cut anew, so it goes again as it is now.
    Replaced,
}

impl State {
    fn finished(self) -> bool {
        matches!(self, State::Done | State::Conflict | State::Rejected | State::Replaced)
    }
}

/// `last_error` of a job whose file could not be read when its turn came.
pub const FILE_MISSING: &str = "file missing";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Job {
    /// The row's key: later jobs have larger ids.
    #[serde(skip)]
    pub id: u64,
    /// Absolute path of the clip.
    pub path: PathBuf,
    /// The name the site knows it by (lower case).
    pub basename: String,
    /// MD5 of the file, lower-case hex; empty in a job saved before uploads used MD5.
    #[serde(default)]
    pub md5: String,
    pub size: u64,
    /// MD5 of the audio that the site may have under this name from this computer, which this job is to
    /// replace; empty if there is none.
    #[serde(default)]
    pub replaces: String,
    /// A clip just recorded; `false` for older recordings (backfill), which go after live ones.
    pub live: bool,
    pub state: State,
    /// Times the file did not arrive as sent.
    pub attempts: u32,
    /// Times an upload failed though the site could be reached.
    #[serde(default)]
    pub fails: u32,
    /// Unix ms; not before this.
    pub next_attempt_at: Option<i64>,
    pub last_error: Option<String>,
    /// Unix ms.
    pub created_at: i64,
    pub updated_at: i64,
}

impl Job {
    fn new(id: u64, n: New, now: i64) -> Job {
        Job {
            id,
            path: n.path,
            basename: n.basename,
            md5: n.md5,
            size: n.size,
            replaces: String::new(),
            live: n.live,
            state: State::Pending,
            attempts: 0,
            fails: 0,
            next_attempt_at: None,
            last_error: None,
            created_at: now,
            updated_at: now,
        }
    }

    /// Whether the same file may be queued again: it was rejected for something that may have passed
    /// (a network drive that was offline, a transfer garbled on the way), or it had another name for
    /// a while.
    fn may_try_again(&self) -> bool {
        let passing = [FILE_MISSING, "hash-mismatch", "length-mismatch"];
        match self.state {
            State::Rejected => self.last_error.as_deref().is_some_and(|e| passing.contains(&e)),
            State::Replaced => true,
            _ => false,
        }
    }
}

/// What a scan of older recordings learned about a file, so the next scan needs neither to read
/// it again nor to ask the site again (while the file stays the same size and age).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scanned {
    pub size: u64,
    /// Modification time, Unix ms.
    pub modified: i64,
    /// Empty in a scan saved before uploads used MD5: such a file is read and asked about again.
    #[serde(default)]
    pub md5: String,
    pub site: Option<Site>,
    /// When the site was asked, Unix ms.
    pub checked_at: i64,
    /// `None` in a scan saved before contents were checked.
    #[serde(default)]
    pub content: Option<Content>,
}

/// What a file holds, by its first bytes or by the site's refusal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Content {
    Good,
    /// Empty, or not the MP3 or WAV its name says.
    Damaged,
    /// Refused by the site as too large.
    TooLong,
    /// No sound in it, as found when it was recorded.
    Silent,
}

/// The site's answer about a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Site {
    /// On the site already.
    Present,
    /// Not on the site.
    Missing,
    /// Not a name or a file the site takes.
    Invalid,
}

/// A clip to add, hashed already.
#[derive(Clone)]
pub struct New {
    pub path: PathBuf,
    pub basename: String,
    pub md5: String,
    pub size: u64,
    pub live: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Counts {
    pub pending: usize,
    pub live_pending: usize,
    pub conflict: usize,
    pub rejected: usize,
    pub done_today: usize,
    /// Every clip this queue has sent.
    pub done: usize,
}

#[derive(Default)]
struct Mem {
    /// Pending and uploading jobs.
    open: HashMap<u64, Job>,
    last_id: u64,
    /// The newest job's `created_at`: each new job gets a later one, so jobs never tie.
    last_ms: i64,
    conflict: usize,
    rejected: usize,
    done: usize,
    /// Jobs finished on this UTC day.
    done_on: Option<(NaiveDate, usize)>,
    /// What is in `REMOVALS`.
    removals: BTreeMap<String, String>,
    /// Jobs whose files were cut anew while they were being sent.
    changed: HashSet<u64>,
}

impl Mem {
    /// Takes back a finished job, which is `Replaced` now.
    fn take_back(&mut self, job: &Job) {
        match job.state {
            State::Conflict => self.conflict -= 1,
            State::Rejected => self.rejected -= 1,
            State::Done => self.not_done(job),
            _ => {}
        }
    }

    fn not_done(&mut self, job: &Job) {
        self.done -= 1;
        let day = DateTime::from_timestamp_millis(job.updated_at).map(|t| t.date_naive());
        if let Some((d, n)) = &mut self.done_on
            && Some(*d) == day
        {
            *n -= 1;
        }
    }

    /// Takes in a new or changed job. Finished jobs never change again, but for `Replaced`.
    fn put(&mut self, job: Job) {
        self.last_id = self.last_id.max(job.id);
        self.last_ms = self.last_ms.max(job.created_at);
        if !job.state.finished() {
            self.open.insert(job.id, job);
            return;
        }
        self.open.remove(&job.id);
        match job.state {
            State::Conflict => self.conflict += 1,
            State::Rejected => self.rejected += 1,
            State::Replaced => {}
            _ => {
                self.done += 1;
                if let Some(day) = DateTime::from_timestamp_millis(job.updated_at).map(|t| t.date_naive()) {
                    match &mut self.done_on {
                        Some((d, n)) if *d == day => *n += 1,
                        Some((d, _)) if *d > day => {}
                        on => *on = Some((day, 1)),
                    }
                }
            }
        }
    }
}

pub struct Queue {
    db: Database,
    file: PathBuf,
    mem: Mutex<Mem>,
}

/// A file as read once from start to end.
pub struct Contents {
    /// Lower-case hex.
    pub md5: String,
    pub size: u64,
    /// Modification time before reading, Unix ms.
    pub modified: i64,
    /// The first `names::HEAD_BYTES`, or all of a shorter file.
    pub head: Vec<u8>,
}

/// A file's modification time, Unix ms (0 if there is none).
pub fn modified_ms(meta: &Metadata) -> i64 {
    let since = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok());
    since.map_or(0, |d| d.as_millis() as i64)
}

pub fn read_file(path: &Path) -> std::io::Result<Contents> {
    let mut f = std::fs::File::open(path)?;
    let modified = modified_ms(&f.metadata()?);
    let (mut hash, mut buf, mut size, mut head) = (Md5::new(), vec![0u8; 64 * 1024], 0u64, vec![]);
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        head.extend(buf[..n].iter().take(HEAD_BYTES - head.len()));
        hash.update(&buf[..n]);
        size += n as u64;
    }
    let md5 = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    Ok(Contents { md5, size, modified, head })
}

/// Only the first `names::HEAD_BYTES` of a file.
pub fn read_head(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut head = vec![];
    std::fs::File::open(path)?.take(HEAD_BYTES as u64).read_to_end(&mut head)?;
    Ok(head)
}

/// MD5 (lower-case hex) and length of a file.
pub fn md5_file(path: &Path) -> std::io::Result<(String, u64)> {
    read_file(path).map(|c| (c.md5, c.size))
}

fn ms(t: DateTime<Utc>) -> i64 {
    t.timestamp_millis()
}

fn path_key(path: &Path) -> &[u8] {
    path.as_os_str().as_encoded_bytes()
}

fn decode(id: u64, bytes: &[u8]) -> Option<Job> {
    let mut job: Job = serde_json::from_slice(bytes).ok()?;
    job.id = id;
    Some(job)
}

impl Queue {
    /// Opens the queue, made if missing. Only one program can have it open at a time: while
    /// another has it, tries again for up to `wait` (a restarting qsorder is still closing).
    pub fn open(file: &Path, wait: Duration) -> Result<Queue> {
        let what = || format!("upload queue {}", file.display());
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir).with_context(what)?;
        }
        let until = Instant::now() + wait;
        let mut db = loop {
            match Database::builder().set_cache_size(CACHE_BYTES).create(file) {
                Err(DatabaseError::DatabaseAlreadyOpen) if Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(200))
                }
                Err(DatabaseError::DatabaseAlreadyOpen) => {
                    anyhow::bail!("{} is in use by another qsorder", file.display())
                }
                r => break r.with_context(what)?,
            }
        };
        // Gives back the space finished writes left behind: quick, and rarely much.
        if let Err(e) = db.compact(CompactionMode::Balanced) {
            log::warn!("upload queue: not compacted: {e}");
        }
        let tx = db.begin_write()?;
        tx.open_table(JOBS)?;
        tx.open_table(PATHS)?;
        tx.open_table(SCANS)?;
        tx.open_table(REMOVALS)?;
        tx.commit()?;
        let mut mem = Mem::default();
        let tx = db.begin_read()?;
        for row in tx.open_table(REMOVALS)?.iter()? {
            let (old, new) = row?;
            mem.removals.insert(old.value().to_owned(), new.value().to_owned());
        }
        for row in tx.open_table(JOBS)?.iter()? {
            let (id, bytes) = row?;
            let Some(mut job) = decode(id.value(), bytes.value()) else {
                log::warn!("upload queue: skipped unreadable job {}", id.value());
                mem.last_id = mem.last_id.max(id.value());
                continue;
            };
            if job.state == State::Uploading {
                job.state = State::Pending;
            }
            mem.put(job);
        }
        Ok(Queue { db, file: file.to_owned(), mem: Mutex::new(mem) })
    }

    pub fn file(&self) -> &Path {
        &self.file
    }

    /// Adds a clip, hashing it now. Returns false if this file, unchanged, is already queued (in
    /// any state, unless it was rejected for something that may have passed). A changed file is a
    /// new job, and an older pending job for it is dropped.
    pub fn enqueue(&self, path: &Path, live: bool) -> Result<bool> {
        let path = std::path::absolute(path)?;
        let basename = super::names::site_name(&path).context("the file has no usable name")?;
        let (md5, size) = md5_file(&path).with_context(|| format!("reading {}", path.display()))?;
        self.add(path, basename, md5, size, live, Utc::now())
    }

    /// `enqueue` with the hash already known.
    pub fn add(
        &self,
        path: PathBuf,
        basename: String,
        md5: String,
        size: u64,
        live: bool,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        Ok(self.add_all(vec![New { path, basename, md5, size, live }], now)?[0])
    }

    /// Adds clips in one write to disk; for each, whether it was added.
    pub fn add_all(&self, items: Vec<New>, now: DateTime<Utc>) -> Result<Vec<bool>> {
        let mut mem = lock(&self.mem);
        let (mut last_id, mut last_ms) = (mem.last_id, mem.last_ms);
        let (mut added, mut changed) = (vec![], vec![]);
        let tx = self.db.begin_write()?;
        {
            let mut jobs = tx.open_table(JOBS)?;
            let mut paths = tx.open_table(PATHS)?;
            let mut removals = tx.open_table(REMOVALS)?;
            for n in items {
                let newest_id = paths.get(path_key(&n.path))?.map(|g| g.value());
                let newest = match newest_id {
                    Some(id) => jobs.get(id)?.and_then(|b| decode(id, b.value())),
                    None => None,
                };
                if newest.as_ref().is_some_and(|j| j.md5 == n.md5 && !j.may_try_again()) {
                    added.push(false);
                    continue;
                }
                // What the site has from a job that could not replace it is still to be replaced.
                let left = newest.as_ref().filter(|j| matches!(j.state, State::Pending | State::Rejected));
                let replaces = left.map(|j| j.replaces.clone()).unwrap_or_default();
                // Not one being sent right now: that one finishes as it is.
                if let Some(mut old) = newest.filter(|j| mem.open.get(&j.id).is_some_and(|o| o.state == State::Pending))
                {
                    old.state = State::Rejected;
                    old.last_error = Some("the file changed, sent again as a new job".into());
                    old.updated_at = ms(now);
                    jobs.insert(old.id, serde_json::to_vec(&old)?.as_slice())?;
                    changed.push(old);
                }
                last_id += 1;
                last_ms = ms(now).max(last_ms + 1);
                let job = Job { replaces, ..Job::new(last_id, n, last_ms) };
                // Corrected back to what it was.
                if mem.removals.contains_key(&job.basename) {
                    removals.remove(job.basename.as_str())?;
                }
                jobs.insert(job.id, serde_json::to_vec(&job)?.as_slice())?;
                paths.insert(path_key(&job.path), job.id)?;
                changed.push(job);
                added.push(true);
            }
        }
        tx.commit().context("saving the upload queue")?;
        for job in changed {
            if job.state == State::Pending {
                mem.removals.remove(&job.basename);
            }
            mem.put(job);
        }
        Ok(added)
    }

    /// A clip that was in the queue is `new` now, under another name. One still waiting goes out
    /// under the new name. If the site has it already, or is getting it, the old name is to be removed
    /// there. `again`: it is to be sent under the new name then (`live` is as before).
    pub fn renamed(&self, from: &Path, new: New, again: bool, now: DateTime<Utc>) -> Result<()> {
        let mut mem = lock(&self.mem);
        let mut removals = mem.removals.clone();
        let tx = self.db.begin_write()?;
        let (old, finished, job) = {
            let mut jobs = tx.open_table(JOBS)?;
            let mut paths = tx.open_table(PATHS)?;
            let mut table = tx.open_table(REMOVALS)?;
            let Some(id) = paths.get(path_key(from))?.map(|g| g.value()) else { return Ok(()) };
            let Some(old) = jobs.get(id)?.and_then(|b| decode(id, b.value())) else { return Ok(()) };
            // That it is being sent is only known in memory.
            let state = mem.open.get(&id).map_or(old.state, |j| j.state);
            let new = New { live: old.live, ..new };
            // Its turn may have come just when the file got its new name.
            let missed = state == State::Rejected && old.last_error.as_deref() == Some(FILE_MISSING);
            let finished = state == State::Done || missed;
            // Names that it had before wait for this one now.
            let there = matches!(state, State::Uploading | State::Done) || !old.replaces.is_empty();
            if there && old.basename != new.basename {
                removals.insert(old.basename.clone(), new.basename.clone());
            }
            removals.values_mut().filter(|n| **n == old.basename).for_each(|n| n.clone_from(&new.basename));
            let mut job = if state == State::Pending {
                paths.remove(path_key(from))?;
                let (created_at, replaces) = (old.created_at, old.replaces.clone());
                Some(Job { created_at, replaces, ..Job::new(id, new, ms(now)) })
            } else {
                again.then(|| Job::new(mem.last_id + 1, new, ms(now).max(mem.last_ms + 1)))
            };
            if finished {
                let replaced = Job { state: State::Replaced, ..old.clone() };
                jobs.insert(id, serde_json::to_vec(&replaced)?.as_slice())?;
            }
            if let Some(job) = &mut job {
                // Corrected back to what it was. If it was cut anew meanwhile, the site has other audio.
                if removals.remove(&job.basename).is_some()
                    && job.replaces.is_empty()
                    && let Some(id) = paths.get(path_key(&job.path))?.map(|g| g.value())
                    && let Some(sent) = jobs.get(id)?.and_then(|b| decode(id, b.value()))
                    && sent.md5 != job.md5
                {
                    job.replaces = sent.md5;
                }
                jobs.insert(job.id, serde_json::to_vec(job)?.as_slice())?;
                paths.insert(path_key(&job.path), job.id)?;
            }
            table.retain(|name, _| removals.contains_key(name))?;
            for (name, new) in &removals {
                if mem.removals.get(name) != Some(new) {
                    table.insert(name.as_str(), new.as_str())?;
                }
            }
            (old, finished, job)
        };
        tx.commit().context("saving the upload queue")?;
        mem.removals = removals;
        if finished {
            mem.take_back(&old);
        }
        if let Some(job) = job {
            mem.put(job);
        }
        Ok(())
    }

    /// The clip at `path`, if it was in the queue, has other audio now, with this MD5 and size. One still
    /// waiting goes out as it is now. One that the site has goes again, to replace that. One being sent is
    /// only noted: see `changed_meanwhile`. Returns whether there is something to send.
    pub fn changed(&self, path: &Path, md5: String, size: u64, now: DateTime<Utc>) -> Result<bool> {
        let mut mem = lock(&self.mem);
        let tx = self.db.begin_write()?;
        let (old, job) = {
            let mut jobs = tx.open_table(JOBS)?;
            let mut paths = tx.open_table(PATHS)?;
            let Some(id) = paths.get(path_key(path))?.map(|g| g.value()) else { return Ok(false) };
            let Some(old) = jobs.get(id)?.and_then(|b| decode(id, b.value())) else { return Ok(false) };
            // That it is being sent is only known in memory.
            let old = mem.open.get(&id).cloned().unwrap_or(old);
            if old.state == State::Uploading {
                mem.changed.insert(id);
                return Ok(false);
            }
            if old.md5 == md5 {
                return Ok(false);
            }
            let job = if old.state == State::Pending {
                // A try that failed may have reached the site all the same.
                let tried = old.replaces.is_empty() && old.last_error.is_some();
                let replaces = if tried { old.md5.clone() } else { old.replaces.clone() };
                Job { md5, size, replaces, attempts: 0, updated_at: ms(now), ..old.clone() }
            } else {
                let replaces = match old.state {
                    State::Conflict | State::Rejected => old.replaces.clone(),
                    _ => old.md5.clone(),
                };
                if old.state == State::Conflict && replaces.is_empty() {
                    return Ok(false); // the site has the recording of another station
                }
                let new = New { path: old.path.clone(), basename: old.basename.clone(), md5, size, live: old.live };
                let replaced = Job { state: State::Replaced, ..old.clone() };
                jobs.insert(id, serde_json::to_vec(&replaced)?.as_slice())?;
                Job { replaces, ..Job::new(mem.last_id + 1, new, ms(now).max(mem.last_ms + 1)) }
            };
            jobs.insert(job.id, serde_json::to_vec(&job)?.as_slice())?;
            paths.insert(path_key(&job.path), job.id)?;
            (old, job)
        };
        tx.commit().context("saving the upload queue")?;
        mem.take_back(&old);
        mem.put(job);
        Ok(true)
    }

    /// Whether the file of this job was cut anew while it was being sent. Says so once.
    pub fn changed_meanwhile(&self, id: u64) -> bool {
        lock(&self.mem).changed.remove(&id)
    }

    /// Names to remove from the site, at most `most`: those that are not on their way there now,
    /// and whose clips no longer wait to go there under their new names. So the site always has one.
    pub fn removals(&self, most: usize) -> Vec<String> {
        let mem = lock(&self.mem);
        if mem.removals.is_empty() {
            return vec![];
        }
        let open: HashSet<&str> = mem.open.values().map(|j| j.basename.as_str()).collect();
        let is_open = |name: &String| open.contains(name.as_str());
        let ready = mem.removals.iter().filter(|(old, new)| !is_open(old) && !is_open(new));
        ready.map(|(old, _)| old.clone()).take(most).collect()
    }

    /// Whether this name is to be removed from the site.
    pub fn to_be_removed(&self, basename: &str) -> bool {
        lock(&self.mem).removals.contains_key(basename)
    }

    /// The site does not have this name any more.
    pub fn removed(&self, basename: &str) -> Result<()> {
        let mut mem = lock(&self.mem);
        let tx = self.db.begin_write()?;
        tx.open_table(REMOVALS)?.remove(basename)?;
        tx.commit().context("saving the upload queue")?;
        mem.removals.remove(basename);
        Ok(())
    }

    /// The next job to send: live clips newest first, then (unless `live_only`) older recordings
    /// oldest first.
    pub fn next(&self, now: DateTime<Utc>, live_only: bool) -> Option<Job> {
        let mem = lock(&self.mem);
        let due = |j: &&Job| j.state == State::Pending && j.next_attempt_at.is_none_or(|t| t <= ms(now));
        let order = |a: &&Job, b: &&Job| (a.created_at, a.id).cmp(&(b.created_at, b.id));
        let live = mem.open.values().filter(due).filter(|j| j.live).max_by(order);
        let first = live.or_else(|| mem.open.values().filter(|_| !live_only).filter(due).min_by(order));
        first.cloned()
    }

    /// With nothing going out and no job due: how long until one is.
    pub fn rest(&self, now: DateTime<Utc>) -> Option<Duration> {
        let mem = lock(&self.mem);
        let wait = |j: &Job| match j.state {
            State::Pending => j.next_attempt_at.map_or(0, |t| t - ms(now)),
            _ => 0,
        };
        mem.open.values().map(wait).min().filter(|w| *w > 0).map(|w| Duration::from_millis(w as u64))
    }

    /// Takes the next job to send, marking it uploading, so no other stream takes it too.
    pub fn claim(&self, now: DateTime<Utc>, live_only: bool) -> Option<Job> {
        let job = self.next(now, live_only)?;
        let mut mem = lock(&self.mem);
        let open = mem.open.get_mut(&job.id).filter(|j| j.state == State::Pending)?;
        open.state = State::Uploading;
        open.updated_at = ms(now);
        Some(open.clone())
    }

    /// Saves an unfinished `job` (its attempts and retry time as given) in `state`. Returns its state, which
    /// is `Replaced` for one that has another name meanwhile.
    pub fn set(&self, job: &Job, state: State, err: Option<String>) -> Result<State> {
        let mut mem = lock(&self.mem);
        anyhow::ensure!(mem.open.contains_key(&job.id), "upload job {} is finished already", job.id);
        let mut job = job.clone();
        // Corrected in the log while it was on its way, or before its file was opened.
        let missing = state == State::Rejected && err.as_deref() == Some(FILE_MISSING);
        let replaced = (state == State::Done || missing) && mem.removals.contains_key(&job.basename);
        job.state = if replaced { State::Replaced } else { state };
        job.last_error = err.filter(|_| !replaced);
        job.updated_at = ms(Utc::now());
        if state != State::Uploading {
            let tx = self.db.begin_write()?;
            tx.open_table(JOBS)?.insert(job.id, serde_json::to_vec(&job)?.as_slice())?;
            tx.commit().context("saving the upload queue")?;
        }
        let state = job.state;
        mem.put(job);
        Ok(state)
    }

    pub fn counts(&self) -> Counts {
        let today = Utc::now().date_naive();
        let mem = lock(&self.mem);
        let live_pending = mem.open.values().filter(|j| j.live).count();
        Counts {
            pending: mem.open.len(),
            live_pending,
            conflict: mem.conflict,
            rejected: mem.rejected,
            done_today: mem.done_on.filter(|(d, _)| *d == today).map_or(0, |(_, n)| n),
            done: mem.done,
        }
    }

    /// What the last scan learned about a file.
    pub fn scanned(&self, path: &Path) -> Option<Scanned> {
        let read = || -> Result<Option<Scanned>> {
            let tx = self.db.begin_read()?;
            let table = tx.open_table(SCANS)?;
            let row = table.get(path_key(path))?;
            Ok(row.and_then(|b| serde_json::from_slice(b.value()).ok()))
        };
        read().unwrap_or_else(|e| {
            log::warn!("upload queue: {e:#}");
            None
        })
    }

    /// Saves what a scan learned, in one write.
    pub fn save_scanned(&self, items: &[(PathBuf, Scanned)]) -> Result<()> {
        let tx = self.db.begin_write()?;
        {
            let mut t = tx.open_table(SCANS)?;
            for (path, s) in items {
                t.insert(path_key(path), serde_json::to_vec(s)?.as_slice())?;
            }
        }
        tx.commit().context("saving the upload queue")
    }

    /// The state of the newest job for this clip.
    pub fn state_of(&self, path: &Path) -> Option<State> {
        let path = std::path::absolute(path).ok()?;
        let read = || -> Result<Option<State>> {
            let tx = self.db.begin_read()?;
            let Some(id) = tx.open_table(PATHS)?.get(path_key(&path))?.map(|g| g.value()) else { return Ok(None) };
            if let Some(j) = lock(&self.mem).open.get(&id) {
                return Ok(Some(j.state));
            }
            Ok(tx.open_table(JOBS)?.get(id)?.and_then(|b| decode(id, b.value())).map(|j| j.state))
        };
        read().unwrap_or_else(|e| {
            log::warn!("upload queue: {e:#}");
            None
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;

    struct Tmp(PathBuf);
    impl Tmp {
        fn new(name: &str) -> Tmp {
            let d = std::env::temp_dir().join(format!("qsorder-queue-{name}-{}", std::process::id()));
            std::fs::remove_dir_all(&d).ok();
            std::fs::create_dir_all(d.join("clips")).unwrap();
            Tmp(d)
        }
        fn clip(&self, call: &str, body: &str) -> PathBuf {
            let p = self.0.join("clips").join(format!("{call}_de_K3IT_TEST_CW_20261215_101010Z_14MHz.mp3"));
            std::fs::write(&p, body).unwrap();
            p
        }
        fn queue(&self) -> Queue {
            Queue::open(&self.0.join("upload-queue.redb"), Duration::ZERO).unwrap()
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    fn new(p: &Path, live: bool) -> New {
        let (md5, size) = md5_file(p).unwrap();
        New { path: p.to_owned(), basename: super::super::names::site_name(p).unwrap(), md5, size, live }
    }

    #[test]
    fn enqueue_dedupes_and_a_changed_file_is_a_new_job() {
        let t = Tmp::new("dedupe");
        let q = t.queue();
        let a = t.clip("UT0UM", "one");
        assert!(q.enqueue(&a, true).unwrap());
        assert!(!q.enqueue(&a, true).unwrap(), "same file, same contents");
        let job = q.next(Utc::now(), false).unwrap();
        assert_eq!(job.basename, "ut0um_de_k3it_test_cw_20261215_101010z_14mhz.mp3");
        // md5("one")
        assert_eq!(job.md5, "f97c5d29941bfb1b2fdab0874906ab82");
        assert_eq!((job.size, job.state, job.live), (3, State::Pending, true));
        q.set(&job, State::Done, None).unwrap();
        assert!(!q.enqueue(&a, true).unwrap(), "already uploaded");
        assert!(q.set(&job, State::Pending, None).is_err(), "a finished job stays finished");

        std::fs::write(&a, "two").unwrap();
        assert!(q.enqueue(&a, true).unwrap(), "changed contents");
        assert_eq!(q.state_of(&a), Some(State::Pending));
        std::fs::write(&a, "three").unwrap();
        assert!(q.enqueue(&a, true).unwrap());
        let c = q.counts();
        assert_eq!((c.pending, c.rejected, c.done_today, c.done), (1, 1, 1, 1), "the stale pending job is dropped");
        assert_eq!(q.next(Utc::now(), false).unwrap().size, 5);
    }

    #[test]
    fn live_newest_first_then_backlog_oldest_first() {
        let t = Tmp::new("order");
        let q = t.queue();
        let now = Utc::now();
        let add = |call: &str, live: bool, secs: i64| {
            let n = new(&t.clip(call, call), live);
            q.add(n.path, n.basename, n.md5, n.size, n.live, now + TimeDelta::seconds(secs)).unwrap();
        };
        add("OLD1", false, 0);
        add("OLD2", false, 1);
        let later = now + TimeDelta::minutes(1);
        assert!(q.next(later, true).is_none() && q.claim(later, true).is_none(), "only older ones");
        add("LIVE1", true, 2);
        add("LIVE2", true, 3);
        let mut order = vec![];
        while let Some(job) = q.next(later, false) {
            order.push(job.basename[..job.basename.find('_').unwrap()].to_owned());
            q.set(&job, State::Done, None).unwrap();
        }
        assert_eq!(order, ["live2", "live1", "old1", "old2"]);

        // A job waiting for its retry time is not due yet.
        add("WAIT", true, 4);
        let mut job = q.next(later, false).unwrap();
        job.next_attempt_at = Some(ms(later + TimeDelta::minutes(5)));
        q.set(&job, State::Pending, Some("hash-mismatch".into())).unwrap();
        assert!(q.next(later, false).is_none());
        assert_eq!(q.rest(later), Some(Duration::from_secs(300)));
        assert!(q.next(later + TimeDelta::minutes(5), false).is_some());
        assert_eq!(q.rest(later + TimeDelta::minutes(5)), None);
        add("DUE", true, 5);
        assert_eq!(q.rest(later), None);
    }

    #[test]
    fn a_batch_is_added_at_once() {
        let t = Tmp::new("batch");
        let q = t.queue();
        let a = t.clip("UT0UM", "one");
        q.enqueue(&a, true).unwrap();
        let items = ["G4XYZ", "OK1ABC", "UT0UM"].map(|c| new(&t.clip(c, if c == "UT0UM" { "one" } else { c }), false));
        assert_eq!(q.add_all(items.into(), Utc::now()).unwrap(), [true, true, false]);
        assert_eq!(q.counts().pending, 3);
    }

    #[test]
    fn scans_are_remembered() {
        let t = Tmp::new("scans");
        let q = t.queue();
        let a = t.clip("UT0UM", "one");
        assert_eq!(q.scanned(&a), None);
        let (md5, site, content) = ("ab".into(), Some(Site::Missing), Some(Content::Good));
        let s = Scanned { size: 3, modified: 5, md5, site, checked_at: 7, content };
        q.save_scanned(&[(a.clone(), s.clone())]).unwrap();
        let file = q.file().to_owned();
        drop(q);
        assert_eq!(Queue::open(&file, Duration::ZERO).unwrap().scanned(&a), Some(s));

        // Saved before uploads used MD5: no hash, so the scan reads the file and asks again.
        let old = r#"{"size":3,"modified":5,"sha256":"ab","site":"present","checked_at":7}"#;
        assert_eq!(serde_json::from_str::<Scanned>(old).unwrap().md5, "");
        // Saved before contents were checked.
        let old = r#"{"size":3,"modified":5,"md5":"ab","site":"missing","checked_at":7}"#;
        assert_eq!(serde_json::from_str::<Scanned>(old).unwrap().content, None);
    }

    /// The clip of `from` is one of `to` now. `again`: it is to be sent under that name.
    fn correct(t: &Tmp, q: &Queue, from: &str, to: &str, again: bool) {
        let old = t.clip(from, from);
        std::fs::remove_file(&old).unwrap();
        q.renamed(&old, new(&t.clip(to, to), true), again, Utc::now()).unwrap();
    }

    /// Checks the queue now and after a restart.
    fn twice(t: &Tmp, q: Queue, check: impl Fn(&Queue)) -> Queue {
        check(&q);
        drop(q);
        let q = t.queue();
        check(&q);
        q
    }

    fn site_name(call: &str) -> String {
        format!("{}_de_k3it_test_cw_20261215_101010z_14mhz.mp3", call.to_lowercase())
    }

    /// The calls of the clips waiting (in the order they go), and of the names to remove now.
    fn waiting(q: &Queue) -> (Vec<String>, Vec<String>) {
        let call = |name: &String| name[..name.find('_').unwrap()].to_uppercase();
        let mut jobs: Vec<Job> = lock(&q.mem).open.values().cloned().collect();
        jobs.sort_by_key(|j| (!j.live, j.created_at));
        (jobs.iter().map(|j| call(&j.basename)).collect(), q.removals(9).iter().map(call).collect())
    }

    /// The next clip in line is sent.
    fn send(q: &Queue) {
        q.set(&q.next(Utc::now() + TimeDelta::minutes(1), false).unwrap(), State::Done, None).unwrap();
    }

    #[test]
    fn a_waiting_clip_goes_under_its_new_name() {
        let t = Tmp::new("renamed-waiting");
        let q = t.queue();
        q.add_all(["OLD1", "OLD2"].map(|c| new(&t.clip(c, c), false)).into(), Utc::now()).unwrap();
        // Also with uploads off meanwhile.
        for (from, to, again) in [("OLD1", "NEW1", true), ("NEW1", "NEWER1", false), ("NEVER", "HEARD", true)] {
            correct(&t, &q, from, to, again);
        }
        twice(&t, q, |q| {
            assert_eq!(waiting(q), (vec!["NEWER1".into(), "OLD2".into()], vec![]), "the same place in the line");
            let job = q.next(Utc::now() + TimeDelta::minutes(1), false).unwrap();
            assert!(job.path.is_file());
            assert_eq!((job.id, job.live, job.size, job.basename), (1, false, 6, site_name("NEWER1")));
            assert_eq!(q.state_of(&t.clip("NEWER1", "NEWER1")), Some(State::Pending));
            assert_eq!(q.state_of(&t.clip("OLD1", "OLD1")), None);
        });
    }

    #[test]
    fn a_sent_clip_goes_again_and_then_its_old_name_is_removed() {
        let t = Tmp::new("renamed-sent");
        let q = t.queue();
        let names = |calls: &[&str]| -> Vec<String> { calls.iter().map(|c| c.to_string()).collect() };
        let is = |q: &Queue, jobs: &[&str], remove: &[&str], done: usize| {
            assert_eq!((waiting(q), q.counts().done), ((names(jobs), names(remove)), done));
            assert_eq!(q.counts().done_today, done);
        };
        q.enqueue(&t.clip("W1AW", "W1AW"), true).unwrap();
        send(&q);
        correct(&t, &q, "W1AW", "W1AX", true);
        let q = twice(&t, q, |q| {
            is(q, &["W1AX"], &[], 0);
            assert!(q.to_be_removed(&site_name("W1AW")));
            assert_eq!(q.state_of(&t.clip("W1AW", "W1AW")), Some(State::Replaced));
        });
        // Changed back before it went: the site keeps what it has.
        correct(&t, &q, "W1AX", "W1AW", true);
        let q = twice(&t, q, |q| is(q, &["W1AW"], &[], 0));
        assert!(!q.to_be_removed(&site_name("W1AW")));
        send(&q);

        // Twice in a row: the first name waits for the last one.
        correct(&t, &q, "W1AW", "W1AX", true);
        correct(&t, &q, "W1AX", "W1AY", true);
        let q = twice(&t, q, |q| is(q, &["W1AY"], &[], 0));
        send(&q);
        let q = twice(&t, q, |q| is(q, &[], &["W1AW"], 1));
        // Again before that one is removed. Then all the way back.
        correct(&t, &q, "W1AY", "W1AZ", true);
        is(&q, &["W1AZ"], &[], 0);
        send(&q);
        is(&q, &[], &["W1AW", "W1AY"], 1);
        correct(&t, &q, "W1AZ", "W1AW", true);
        let q = twice(&t, q, |q| is(q, &["W1AW"], &[], 0));
        send(&q);
        let q = twice(&t, q, |q| is(q, &[], &["W1AY", "W1AZ"], 1));
        for call in ["W1AY", "W1AZ"] {
            q.removed(&site_name(call)).unwrap();
        }
        // A name whose removal is done already.
        correct(&t, &q, "W1AW", "W1AZ", true);
        send(&q);
        let q = twice(&t, q, |q| is(q, &[], &["W1AW"], 1));

        // Not sent again, with uploads off or a name the site does not take: removed all the same.
        correct(&t, &q, "W1AZ", "W1AX", false);
        let q = twice(&t, q, |q| is(q, &[], &["W1AW", "W1AZ"], 0));
        // Later it is uploaded after all, as an older recording.
        assert!(q.enqueue(&t.clip("W1AX", "W1AX"), false).unwrap());
        is(&q, &["W1AX"], &[], 0);
        // A file that had another name meanwhile can be queued again.
        assert!(q.enqueue(&t.clip("W1AW", "W1AW"), false).unwrap());
        assert!(!q.to_be_removed(&site_name("W1AW")));
    }

    #[test]
    fn a_clip_cut_anew_goes_again() {
        let t = Tmp::new("changed");
        let q = t.queue();
        let a = t.clip("W1AW", "one");
        let mut later = Utc::now();
        // The clip is `body` now.
        let mut cut = |q: &Queue, body: &str| {
            later += TimeDelta::seconds(1);
            let (md5, size) = md5_file(&t.clip("W1AW", body)).unwrap();
            q.changed(&a, md5, size, later).unwrap()
        };
        let md5 = |body: &str| Md5::digest(body).iter().map(|b| format!("{b:02x}")).collect::<String>();
        let next = |q: &Queue| q.next(Utc::now() + TimeDelta::minutes(1), false).unwrap();
        let counts = |q: &Queue| {
            let c = q.counts();
            (c.pending, c.done, c.done_today, c.conflict, c.rejected)
        };
        assert!(!cut(&q, "one"), "never queued");
        q.enqueue(&a, false).unwrap();
        // Waiting: it goes as it is now, in the same place.
        assert!(!cut(&q, "one") && cut(&q, "three"));
        let q = twice(&t, q, |q| {
            let j = next(q);
            assert_eq!((j.id, j.md5, j.size, j.replaces.as_str(), j.live), (1, md5("three"), 5, "", false));
        });
        // One try failed, but the site may have it.
        q.set(&next(&q), State::Pending, Some("offline".into())).unwrap();
        assert!(cut(&q, "one") && cut(&q, "four"));
        assert_eq!((next(&q).id, next(&q).md5, next(&q).replaces), (1, md5("four"), md5("three")));

        // Being sent: noted for later.
        let job = q.claim(Utc::now() + TimeDelta::minutes(1), false).unwrap();
        assert!(!cut(&q, "five5"));
        q.set(&job, State::Done, None).unwrap();
        assert!(q.changed_meanwhile(1) && !q.changed_meanwhile(1));
        assert_eq!(counts(&q), (0, 1, 1, 0, 0));
        // Sent: a new job, and the QSO counts once.
        assert!(cut(&q, "five5"));
        let q = twice(&t, q, |q| {
            assert_eq!((next(q).id, next(q).replaces, counts(q)), (2, md5("four"), (1, 0, 0, 0, 0)));
        });
        assert!(!q.enqueue(&a, true).unwrap(), "it is in the queue already");
        // Too long, say: the site still has what it had.
        q.set(&next(&q), State::Rejected, Some("too long".into())).unwrap();
        assert!(cut(&q, "four"));
        let q = twice(&t, q, |q| assert_eq!((next(q).replaces, counts(q)), (md5("four"), (1, 0, 0, 0, 0))));
        // It has the old one from elsewhere too.
        q.set(&next(&q), State::Conflict, None).unwrap();
        assert!(cut(&q, "six"));
        assert_eq!((next(&q).replaces, counts(&q)), (md5("four"), (1, 0, 0, 0, 0)));

        // Under a new name the old one is removed, and what it has does not matter there. Back again, it does.
        correct(&t, &q, "W1AW", "W1AX", true);
        assert!(q.to_be_removed(&site_name("W1AW")));
        correct(&t, &q, "W1AX", "W1AW", true);
        let q = twice(&t, q, |q| {
            assert_eq!((next(q).basename, next(q).replaces), (site_name("W1AW"), md5("four")));
            assert!(!q.to_be_removed(&site_name("W1AW")));
        });
        q.set(&next(&q), State::Done, None).unwrap();
        // Cut anew while it had another name.
        correct(&t, &q, "W1AW", "W1AY", true);
        let y = t.clip("W1AY", "seven");
        assert!(q.changed(&y, md5("seven"), 5, Utc::now()).unwrap());
        assert_eq!(next(&q).replaces, "");
        std::fs::remove_file(&y).unwrap();
        q.renamed(&y, new(&t.clip("W1AW", "seven"), true), true, Utc::now()).unwrap();
        assert_eq!(next(&q).replaces, md5("W1AW"), "what was sent under this name");

        // The site has the recording of another station.
        q.set(&next(&q), State::Done, None).unwrap();
        let b = t.clip("G4XYZ", "one");
        q.enqueue(&b, true).unwrap();
        q.set(&next(&q), State::Conflict, None).unwrap();
        assert!(!q.changed(&b, md5("two"), 3, Utc::now()).unwrap());
        assert_eq!(counts(&q), (0, 1, 1, 1, 0));

        // Saved by an older version.
        let mut old = serde_json::to_value(Job::new(1, new(&b, true), 7)).unwrap();
        old.as_object_mut().unwrap().remove("replaces").unwrap();
        assert_eq!(serde_json::from_value::<Job>(old).unwrap().replaces, "");
    }

    #[test]
    fn a_clip_corrected_while_it_is_sent_is_removed_afterwards() {
        let t = Tmp::new("renamed-sending");
        let q = t.queue();
        q.enqueue(&t.clip("W1AW", "W1AW"), true).unwrap();
        let job = q.claim(Utc::now() + TimeDelta::minutes(1), false).unwrap();
        correct(&t, &q, "W1AW", "W1AX", true);
        assert_eq!(waiting(&q).1, [""; 0]);
        let next = q.claim(Utc::now() + TimeDelta::minutes(1), false).unwrap();
        assert_eq!(next.basename, site_name("W1AX"));
        q.set(&next, State::Done, None).unwrap();
        assert_eq!(waiting(&q).1, [""; 0], "not while it is on its way");
        q.set(&job, State::Done, None).unwrap();
        twice(&t, q, |q| {
            assert_eq!((waiting(q), q.counts().done), ((vec![], vec!["W1AW".into()]), 1), "it does not count");
        });
    }

    #[test]
    fn a_clip_corrected_while_it_is_looked_for_is_not_missing() {
        let t = Tmp::new("renamed-missing");
        let q = t.queue();
        q.enqueue(&t.clip("W1AW", "W1AW"), true).unwrap();
        let job = q.claim(Utc::now() + TimeDelta::minutes(1), false).unwrap();
        correct(&t, &q, "W1AW", "W1AX", true);
        let state = q.set(&job, State::Rejected, Some(FILE_MISSING.into())).unwrap();
        assert_eq!((state, q.counts().rejected), (State::Replaced, 0));
        let job = q.claim(Utc::now() + TimeDelta::minutes(1), false).unwrap();
        assert_eq!(job.basename, site_name("W1AX"));
        // One that nobody gave another name.
        let state = q.set(&job, State::Rejected, Some(FILE_MISSING.into())).unwrap();
        twice(&t, q, |q| assert_eq!((state, q.counts().rejected), (State::Rejected, 1)));
    }

    #[test]
    fn survives_a_restart() {
        let t = Tmp::new("restart");
        let q = t.queue();
        let a = t.clip("UT0UM", "one");
        let b = t.clip("G4XYZ", "two");
        let c = t.clip("OK1ABC", "three");
        q.enqueue(&a, true).unwrap();
        q.enqueue(&b, false).unwrap();
        q.enqueue(&c, true).unwrap();
        let job = q.next(Utc::now(), false).unwrap();
        q.set(&job, State::Done, None).unwrap();
        let job = q.next(Utc::now(), false).unwrap();
        q.set(&job, State::Uploading, None).unwrap();
        assert_eq!(q.state_of(&a), Some(State::Uploading));
        let e = Queue::open(q.file(), Duration::from_millis(300)).err().unwrap();
        assert!(e.to_string().contains("in use by another qsorder"), "{e}");
        let file = q.file().to_owned();
        let closing = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(q);
        });
        // Waits for the other one to close.
        let q = Queue::open(&file, Duration::from_secs(10)).unwrap();
        closing.join().unwrap();
        drop(q);

        let q = t.queue();
        assert_eq!(q.state_of(&c), Some(State::Done));
        assert_eq!(q.state_of(&a), Some(State::Pending), "the interrupted upload is pending again");
        assert_eq!(q.state_of(&b), Some(State::Pending));
        assert_eq!(q.state_of(&t.0.join("clips/NOPE_de_K3IT_TEST_CW_20261215_101010Z_14MHz.mp3")), None);
        let n = q.counts();
        assert_eq!((n.pending, n.live_pending, n.done, n.done_today), (2, 1, 1, 1));
        assert!(!q.enqueue(&a, true).unwrap());
        assert!(!q.enqueue(&c, true).unwrap(), "sent ones are remembered");
        // Ids keep growing after a restart.
        let d = t.clip("DL1ABC", "four");
        q.enqueue(&d, true).unwrap();
        assert_eq!(q.next(Utc::now(), false).unwrap().id, 4);
    }
}
