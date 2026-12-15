//! The upload queue: one small JSON file per clip in `<config folder>/upload-queue/`, so jobs
//! survive restarts and days offline. Every change goes through a temporary file and a rename.
//! Audio files are never moved or deleted, and pending jobs never expire.

use crate::engine::lock;
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    io::Read,
    path::{Path, PathBuf},
    sync::Mutex,
};

/// Finished jobs are forgotten after this long.
const KEEP_DAYS: i64 = 90;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Pending,
    Uploading,
    Done,
    /// The site has a different file under this name. Never retried.
    Conflict,
    /// Refused for good (by the site, or because the file is gone).
    Rejected,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Job {
    /// The job file's name without `.json`: `<created ms>-<first 12 of sha256>`.
    #[serde(skip)]
    pub id: String,
    /// Absolute path of the clip.
    pub path: PathBuf,
    /// The name the site knows it by (lower case).
    pub basename: String,
    /// Lower-case hex.
    pub sha256: String,
    pub size: u64,
    /// A clip just recorded; `false` for older recordings (backfill), which go after live ones.
    pub live: bool,
    pub state: State,
    pub attempts: u32,
    /// Unix ms; not before this.
    pub next_attempt_at: Option<i64>,
    pub last_error: Option<String>,
    /// Unix ms.
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Counts {
    pub pending: usize,
    pub live_pending: usize,
    pub conflict: usize,
    pub rejected: usize,
    pub done_today: usize,
}

#[derive(Default)]
struct Index {
    jobs: HashMap<String, Job>,
    /// The newest job for each clip.
    by_path: HashMap<PathBuf, String>,
    /// The newest job's `created_at`: each new job gets a later one, so jobs never tie.
    last_ms: i64,
}

impl Index {
    fn add(&mut self, job: Job) {
        let key = |j: &Job| (j.created_at, j.id.clone());
        let newer = self.by_path.get(&job.path).and_then(|id| self.jobs.get(id)).is_none_or(|j| key(j) <= key(&job));
        self.last_ms = self.last_ms.max(job.created_at);
        if newer {
            self.by_path.insert(job.path.clone(), job.id.clone());
        }
        self.jobs.insert(job.id.clone(), job);
    }
}

pub struct Queue {
    dir: PathBuf,
    index: Mutex<Index>,
}

/// SHA-256 (lower-case hex) and length of a file.
pub fn sha256_file(path: &Path) -> std::io::Result<(String, u64)> {
    let mut f = std::fs::File::open(path)?;
    let (mut hash, mut buf, mut len) = (Sha256::new(), vec![0u8; 64 * 1024], 0u64);
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
        len += n as u64;
    }
    Ok((hash.finalize().iter().map(|b| format!("{b:02x}")).collect(), len))
}

fn ms(t: DateTime<Utc>) -> i64 {
    t.timestamp_millis()
}

impl Queue {
    /// Loads every job. A job left `uploading` (the program stopped mid-upload) is `pending` again.
    /// Unreadable job files are skipped.
    pub fn open(dir: &Path) -> Result<Queue> {
        std::fs::create_dir_all(dir).with_context(|| format!("upload queue {}", dir.display()))?;
        let q = Queue { dir: dir.to_owned(), index: Mutex::default() };
        let mut index = Index::default();
        for entry in std::fs::read_dir(dir)?.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(id) = name.strip_suffix(".json") else { continue }; // also skips `.json.tmp`
            let job = std::fs::read(entry.path()).ok().and_then(|b| serde_json::from_slice::<Job>(&b).ok());
            let Some(mut job) = job else {
                log::warn!("upload queue: skipped unreadable {name}");
                continue;
            };
            job.id = id.to_owned();
            if job.state == State::Uploading {
                job.state = State::Pending;
                q.write(&job)?;
            }
            index.add(job);
        }
        *lock(&q.index) = index;
        Ok(q)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn file(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    fn write(&self, job: &Job) -> Result<()> {
        let file = self.file(&job.id);
        let tmp = file.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(job)?)?;
        std::fs::rename(&tmp, &file).with_context(|| format!("saving {}", file.display()))
    }

    /// Adds a clip, hashing it now. Returns false if this file, unchanged, is already queued (in
    /// any state). A changed file is a new job, and an older pending job for it is dropped.
    pub fn enqueue(&self, path: &Path, live: bool) -> Result<bool> {
        let path = std::path::absolute(path)?;
        let basename = super::names::site_name(&path).context("the file has no usable name")?;
        let (sha256, size) = sha256_file(&path).with_context(|| format!("reading {}", path.display()))?;
        self.add(path, basename, sha256, size, live, Utc::now())
    }

    /// `enqueue` with the hash already known.
    pub fn add(
        &self,
        path: PathBuf,
        basename: String,
        sha256: String,
        size: u64,
        live: bool,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        let mut index = lock(&self.index);
        let same = |j: &&Job| j.path == path;
        let older: Vec<Job> = index.jobs.values().filter(same).cloned().collect();
        if older.iter().any(|j| j.sha256 == sha256) {
            return Ok(false);
        }
        for mut j in older.into_iter().filter(|j| j.state == State::Pending) {
            j.state = State::Rejected;
            j.last_error = Some("the file changed, sent again as a new job".into());
            j.updated_at = ms(now);
            self.write(&j)?;
            index.add(j);
        }
        let created = ms(now).max(index.last_ms + 1);
        let id = format!("{created}-{}", &sha256[..12]);
        let job = Job {
            id,
            path,
            basename,
            sha256,
            size,
            live,
            state: State::Pending,
            attempts: 0,
            next_attempt_at: None,
            last_error: None,
            created_at: created,
            updated_at: created,
        };
        self.write(&job)?;
        index.add(job);
        Ok(true)
    }

    /// The next job to send: live clips newest first, then older recordings oldest first.
    pub fn next(&self, now: DateTime<Utc>) -> Option<Job> {
        let index = lock(&self.index);
        let due = |j: &&Job| j.state == State::Pending && j.next_attempt_at.is_none_or(|t| t <= ms(now));
        let order = |a: &&Job, b: &&Job| (a.created_at, &a.id).cmp(&(b.created_at, &b.id));
        let live = index.jobs.values().filter(due).filter(|j| j.live).max_by(order);
        let first = live.or_else(|| index.jobs.values().filter(due).min_by(order));
        first.cloned()
    }

    /// Saves `job` (its attempts and retry time as given) in `state`.
    pub fn set(&self, job: &Job, state: State, err: Option<String>) -> Result<()> {
        let mut job = job.clone();
        job.state = state;
        job.last_error = err;
        job.updated_at = ms(Utc::now());
        let mut index = lock(&self.index);
        self.write(&job)?;
        index.add(job);
        Ok(())
    }

    pub fn counts(&self) -> Counts {
        let today = Utc::now().date_naive();
        let mut c = Counts::default();
        for j in lock(&self.index).jobs.values() {
            match j.state {
                State::Pending | State::Uploading => {
                    c.pending += 1;
                    c.live_pending += j.live as usize;
                }
                State::Conflict => c.conflict += 1,
                State::Rejected => c.rejected += 1,
                State::Done => {
                    let day = DateTime::from_timestamp_millis(j.updated_at).map(|t| t.date_naive());
                    c.done_today += (day == Some(today)) as usize;
                }
            }
        }
        c
    }

    /// Forgets finished jobs older than 90 days. Pending ones stay however old they are.
    pub fn prune(&self, now: DateTime<Utc>) {
        let cutoff = ms(now) - KEEP_DAYS * 24 * 3600 * 1000;
        let mut index = lock(&self.index);
        let old: Vec<String> = index
            .jobs
            .values()
            .filter(|j| matches!(j.state, State::Done | State::Conflict | State::Rejected) && j.updated_at < cutoff)
            .map(|j| j.id.clone())
            .collect();
        for id in old {
            if std::fs::remove_file(self.file(&id)).is_ok()
                && let Some(job) = index.jobs.remove(&id)
                && index.by_path.get(&job.path) == Some(&id)
            {
                index.by_path.remove(&job.path);
            }
        }
    }

    /// The state of the newest job for this clip.
    pub fn state_of(&self, path: &Path) -> Option<State> {
        let index = lock(&self.index);
        let path = std::path::absolute(path).ok()?;
        index.by_path.get(&path).and_then(|id| index.jobs.get(id)).map(|j| j.state)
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
            Queue::open(&self.0.join("upload-queue")).unwrap()
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    #[test]
    fn enqueue_dedupes_and_a_changed_file_is_a_new_job() {
        let t = Tmp::new("dedupe");
        let q = t.queue();
        let a = t.clip("UT0UM", "one");
        assert!(q.enqueue(&a, true).unwrap());
        assert!(!q.enqueue(&a, true).unwrap(), "same file, same contents");
        let job = q.next(Utc::now()).unwrap();
        assert_eq!(job.basename, "ut0um_de_k3it_test_cw_20261215_101010z_14mhz.mp3");
        // sha256("one")
        assert_eq!(job.sha256, "7692c3ad3540bb803c020b3aee66cd8887123234ea0c6e7143c0add73ff431ed");
        assert_eq!((job.size, job.state, job.live), (3, State::Pending, true));
        q.set(&job, State::Done, None).unwrap();
        assert!(!q.enqueue(&a, true).unwrap(), "already uploaded");

        std::fs::write(&a, "two").unwrap();
        assert!(q.enqueue(&a, true).unwrap(), "changed contents");
        assert_eq!(q.state_of(&a), Some(State::Pending));
        std::fs::write(&a, "three").unwrap();
        assert!(q.enqueue(&a, true).unwrap());
        let c = q.counts();
        assert_eq!((c.pending, c.rejected, c.done_today), (1, 1, 1), "the stale pending job is dropped");
        assert_eq!(q.next(Utc::now()).unwrap().size, 5);
    }

    #[test]
    fn live_newest_first_then_backlog_oldest_first() {
        let t = Tmp::new("order");
        let q = t.queue();
        let now = Utc::now();
        let add = |call: &str, live: bool, secs: i64| {
            let p = t.clip(call, call);
            let (sha, size) = sha256_file(&p).unwrap();
            let name = super::super::names::site_name(&p).unwrap();
            q.add(p, name, sha, size, live, now + TimeDelta::seconds(secs)).unwrap();
        };
        add("OLD1", false, 0);
        add("OLD2", false, 1);
        add("LIVE1", true, 2);
        add("LIVE2", true, 3);
        let mut order = vec![];
        let later = now + TimeDelta::minutes(1);
        while let Some(job) = q.next(later) {
            order.push(job.basename[..job.basename.find('_').unwrap()].to_owned());
            q.set(&job, State::Done, None).unwrap();
        }
        assert_eq!(order, ["live2", "live1", "old1", "old2"]);

        // A job waiting for its retry time is not due yet.
        add("WAIT", true, 4);
        let mut job = q.next(later).unwrap();
        job.next_attempt_at = Some(ms(later + TimeDelta::minutes(5)));
        q.set(&job, State::Pending, Some("hash-mismatch".into())).unwrap();
        assert!(q.next(later).is_none());
        assert!(q.next(later + TimeDelta::minutes(5)).is_some());
    }

    #[test]
    fn survives_a_restart() {
        let t = Tmp::new("restart");
        let q = t.queue();
        let a = t.clip("UT0UM", "one");
        let b = t.clip("G4XYZ", "two");
        q.enqueue(&a, true).unwrap();
        q.enqueue(&b, false).unwrap();
        let job = q.next(Utc::now()).unwrap();
        q.set(&job, State::Uploading, None).unwrap();
        drop(q);
        // Leftovers of a crash while writing: ignored.
        std::fs::write(t.0.join("upload-queue/123-abc.json.tmp"), "{ half").unwrap();
        std::fs::write(t.0.join("upload-queue/124-abc.json"), "{ half").unwrap();

        let q = t.queue();
        assert_eq!(q.state_of(&a), Some(State::Pending), "the interrupted upload is pending again");
        assert_eq!(q.state_of(&b), Some(State::Pending));
        let c = q.counts();
        assert_eq!((c.pending, c.live_pending), (2, 1));
        assert!(!q.enqueue(&a, true).unwrap());
    }

    #[test]
    fn prune_keeps_pending_jobs_forever() {
        let t = Tmp::new("prune");
        let q = t.queue();
        let long_ago = Utc::now() - TimeDelta::days(400);
        for (call, state) in [("DONE", State::Done), ("CONF", State::Conflict), ("REJ", State::Rejected)] {
            let p = t.clip(call, call);
            let (sha, size) = sha256_file(&p).unwrap();
            q.add(p.clone(), call.into(), sha, size, true, long_ago).unwrap();
            let mut job = q.next(Utc::now()).unwrap();
            job.updated_at = ms(long_ago);
            // `set` stamps the time now, so write the old time directly.
            job.state = state;
            q.write(&job).unwrap();
            lock(&q.index).add(job);
        }
        let p = t.clip("WAIT", "wait");
        let (sha, size) = sha256_file(&p).unwrap();
        q.add(p.clone(), "wait".into(), sha, size, true, long_ago).unwrap();
        let recent = t.clip("NEW", "new");
        q.enqueue(&recent, true).unwrap();
        let job = q.next(Utc::now()).unwrap();
        q.set(&job, State::Done, None).unwrap();

        let q = t.queue();
        q.prune(Utc::now());
        let files = std::fs::read_dir(q.dir()).unwrap().count();
        assert_eq!(files, 2, "the old pending job and the recent upload stay");
        assert_eq!(q.state_of(&p), Some(State::Pending));
        assert_eq!(q.state_of(&recent), Some(State::Done));
        assert_eq!(q.state_of(&t.0.join("clips/DONE_de_K3IT_TEST_CW_20261215_101010Z_14MHz.mp3")), None);
    }
}
