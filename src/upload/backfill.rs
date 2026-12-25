//! Older recordings: the QSO clips in the output folder (and in folders the user adds) that the
//! site does not have yet. While uploads are on, a scan runs in the background at start, when
//! uploads are turned on and on Rescan. It only finds and counts: nothing is queued until the
//! user agrees. `--upload-backfill <folder>` queues a folder's missing clips at once.
//! While QSOs are being logged, a scan that nobody asked for waits: the disk and the internet
//! connection are for the contest. A new scan (other folders, Rescan) takes the place of a running one.
//!
//! A scan reads each file once: the hash and the site's answer are kept in the queue database
//! and reused while the file keeps its size and modification time. The site is asked again about
//! missing files after a day, or on Rescan.
//!
//! Empty files, and files that do not start like the MP3 or WAV they are named, are only counted:
//! the site is not asked about them, and its answers, matched by name, never mix them up with a
//! good copy in another folder.

use super::{
    Uploader,
    client::{Assessed, Checked, Fail, Me},
    names,
    queue::{Content, New, Scanned, Site, State, modified_ms, read_file, read_head},
    thousands,
};
use crate::{
    crash,
    engine::{Level, lock},
};
use anyhow::{Result, bail};
use chrono::Utc;
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{Arc, atomic::Ordering},
    thread,
    time::{Duration, Instant},
};

/// The site checks this many files per request at most.
const BATCH: usize = 500;
/// How long the site's "missing" stays good; Rescan asks again sooner.
const RECHECK_MS: i64 = 24 * 3600 * 1000;
/// The most calls the site takes in one assessment.
const MAX_CALLS: usize = 50;
/// How often a scan that waits looks whether it may go on.
const NAP: Duration = Duration::from_millis(100);
/// MD5 of no bytes.
const EMPTY_MD5: &str = "d41d8cd98f00b204e9800998ecf8427e";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    /// Queued for upload.
    pub queued: usize,
    /// Already on the site, or already in the queue.
    pub present: usize,
    /// Names the site does not accept.
    pub skipped_name: usize,
    /// Longer than the site takes, or unreadable.
    pub skipped_other: usize,
    /// Empty, not the MP3 or WAV they are named, or refused by the site for their contents.
    pub damaged: usize,
    /// Recorded without sound.
    pub silent: usize,
}

impl std::fmt::Display for Summary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "queued {}, {} already on the site", thousands(self.queued as u64), thousands(self.present as u64))?;
        if self.skipped_name > 0 {
            write!(f, ", {} skipped (name)", thousands(self.skipped_name as u64))?;
        }
        if self.skipped_other > 0 {
            write!(f, ", {} skipped (too long or unreadable)", thousands(self.skipped_other as u64))?;
        }
        if self.damaged > 0 {
            write!(f, ", {} skipped (empty or damaged)", thousands(self.damaged as u64))?;
        }
        if self.silent > 0 {
            write!(f, ", {} skipped (silent)", thousands(self.silent as u64))?;
        }
        Ok(())
    }
}

/// A QSO clip the site does not have.
#[derive(Clone, Debug)]
pub struct Found {
    pub path: PathBuf,
    pub basename: String,
    pub md5: String,
    pub size: u64,
    /// The station's call as in the name (`k3it-p`).
    pub call: String,
    /// The call uploads count against (`k3it`).
    pub base: String,
    /// Unix seconds, from the name.
    pub qso_time: Option<i64>,
}

/// The last scan, kept by the uploader.
#[derive(Default)]
pub(super) struct Older {
    pub found: Vec<Found>,
    pub damaged: usize,
    pub done: bool,
    /// Of the scan that is running, or about to.
    pub progress: Option<String>,
    /// It waits because QSOs are being logged.
    pub waiting: bool,
    pub error: Option<String>,
    pub assessed: Option<Assessed>,
    /// How many the user last sent to the queue.
    pub queued: Option<usize>,
}

/// Older recordings, for the GUI.
#[derive(Clone, Debug, Default, Serialize)]
pub struct OlderView {
    pub scanning: bool,
    /// The scan waits because QSOs are being logged.
    pub waiting: bool,
    /// "Reading 1,200 of 40,000 files".
    pub progress: Option<String>,
    /// A scan has finished.
    pub done: bool,
    /// QSO clips not on the site yet (nothing queued until the user says so).
    pub missing: usize,
    /// Files named like QSO clips that are empty or damaged; not in `missing`.
    pub damaged: usize,
    /// Missing clips per station call, upper case.
    pub calls: BTreeMap<String, usize>,
    /// QSO times of the oldest and newest missing clip, Unix seconds.
    pub oldest: Option<i64>,
    pub newest: Option<i64>,
    /// Of `missing`, how many the backfill codes cover.
    pub covered: u64,
    /// Of `missing`, how many go beyond the uploads available now; `None` while uploads are
    /// unlimited.
    pub over: Option<u64>,
    /// The site suggests asking for a backfill code, above `threshold` older QSOs.
    pub contact_needed: bool,
    pub threshold: Option<u64>,
    pub error: Option<String>,
    /// How many the user last sent to the queue.
    pub queued: Option<usize>,
}

/// What a scan tells, and asks, on its way.
struct Look<'a> {
    progress: &'a dyn Fn(String),
    /// Whether to go on; an error if not. May wait.
    go_on: &'a dyn Fn() -> Result<()>,
}

impl Look<'_> {
    /// Waits, unless the scan is to stop.
    fn pause(&self, d: Duration) -> Result<()> {
        let until = Instant::now() + d;
        while Instant::now() < until {
            (self.go_on)()?;
            thread::sleep(until.saturating_duration_since(Instant::now()).min(NAP));
        }
        Ok(())
    }
}

/// Every file under `dir`. Symbolic links to folders are not followed.
fn walk(dir: &Path, look: &Look, out: &mut Vec<PathBuf>) -> Result<()> {
    (look.go_on)()?;
    let Ok(entries) = std::fs::read_dir(dir) else { return Ok(()) };
    for e in entries.flatten() {
        match e.file_type() {
            Ok(t) if t.is_dir() => walk(&e.path(), look, out)?,
            Ok(_) => out.push(e.path()),
            Err(_) => {}
        }
    }
    Ok(())
}

/// How many of `found` the backfill codes cover, and how many are beyond the free and paid
/// uploads left.
pub fn room(found: &[Found], me: &Me, full_free: Option<u64>) -> (u64, u64) {
    let mut left: Vec<u64> = me.backfills.iter().map(|g| g.remaining).collect();
    let (mut covered, mut need) = (0, BTreeMap::<&str, u64>::new());
    for f in found {
        let grant = me.backfills.iter().enumerate().find(|(i, g)| left[*i] > 0 && g.covers(&f.base, f.qso_time));
        match grant {
            Some((i, _)) => {
                left[i] -= 1;
                covered += 1;
            }
            None => *need.entry(&f.base).or_default() += 1,
        }
    }
    let beyond_free: u64 = need.iter().map(|(c, n)| n.saturating_sub(me.free_left(c).or(full_free).unwrap_or(0))).sum();
    (covered, beyond_free.saturating_sub(me.account.as_ref().map_or(0, |a| a.paid)))
}

fn content_of(path: &Path, head: &[u8]) -> Content {
    if names::audio_check(path, head).is_ok() { Content::Good } else { Content::Damaged }
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

impl Uploader {
    /// Whether the scan with this number is still the one that is wanted.
    fn wanted(&self, scan: u64) -> bool {
        !self.stop.load(Ordering::SeqCst) && self.scan_no.load(Ordering::SeqCst) == scan && self.engine.cfg().upload
    }

    /// An error if the scan is not wanted any more. If nobody `asked` for it, waits while QSOs are
    /// being logged.
    fn scan_goes_on(&self, scan: u64, asked: bool) -> Result<()> {
        let mut waited = false;
        loop {
            if !self.wanted(scan) {
                bail!("stopped");
            }
            let wait = !asked && self.live_only();
            if wait != waited {
                lock(&self.older).waiting = wait;
                waited = wait;
            }
            if !wait {
                return Ok(());
            }
            thread::sleep(NAP);
        }
    }

    /// Asks the site about files, no faster than it allows, waiting out its "try later".
    fn check_paced(&self, items: &[(String, String)], look: &Look) -> Result<Checked> {
        loop {
            let last = *lock(&self.last_check);
            let wait = last.map(|t| (t + self.timing.check_every).saturating_duration_since(Instant::now()));
            look.pause(wait.unwrap_or_default())?;
            (look.go_on)()?;
            *lock(&self.last_check) = Some(Instant::now());
            match self.check(items) {
                Ok(c) => return Ok(c),
                Err(Fail::Wait { secs, .. }) => {
                    (look.progress)(format!(
                        "The site asked to wait; going on in {}",
                        super::span(Duration::from_secs(secs))
                    ));
                    look.pause(Duration::from_secs(secs))?;
                }
                Err(Fail::Offline(e)) => bail!("the site could not be reached ({e}), try again later"),
                Err(f) => bail!("{f}"),
            }
        }
    }

    /// Finds the QSO clips under `dirs` that are neither queued nor on the site. `recheck` asks
    /// the site again about every file it lacked.
    fn scan(&self, dirs: &[PathBuf], recheck: bool, look: &Look) -> Result<(Vec<Found>, Summary)> {
        let mut files = vec![];
        for d in dirs {
            walk(d, look, &mut files)?;
        }
        let files: BTreeSet<PathBuf> = files.into_iter().filter_map(|p| std::path::absolute(p).ok()).collect();
        let (max, now, total) = (self.max_bytes(), now_ms(), thousands(files.len() as u64));
        let mut sum = Summary::default();
        let (mut known, mut ask, mut save) = (vec![], vec![], vec![]);
        for (i, path) in files.iter().enumerate() {
            (look.go_on)()?;
            if i % 200 == 0 {
                (look.progress)(format!("Reading {} of {total} files", thousands(i as u64)));
            }
            match names::upload_check(path) {
                Ok(()) => {}
                Err(names::Skip::BadChars) => {
                    log::debug!("backfill: {} skipped: {}", path.display(), names::Skip::BadChars);
                    sum.skipped_name += 1;
                    continue;
                }
                Err(_) => continue, // not a QSO clip
            }
            if self.queue.state_of(path).is_some_and(|s| !matches!(s, State::Rejected | State::Replaced)) {
                sum.present += 1;
                continue;
            }
            let (Ok(meta), Some(basename)) = (std::fs::metadata(path), names::site_name(path)) else {
                sum.skipped_other += 1;
                continue;
            };
            let (size, modified) = (meta.len(), modified_ms(&meta));
            if size > max {
                sum.skipped_other += 1;
                continue;
            }
            let cached =
                self.queue.scanned(path).filter(|s| s.size == size && s.modified == modified && !s.md5.is_empty());
            let (mut entry, mut changed) = match cached {
                Some(c) if size > 0 || c.content == Some(Content::Damaged) => (c, false),
                _ if size == 0 => {
                    let content = Some(Content::Damaged);
                    let md5 = EMPTY_MD5.into();
                    (Scanned { size, modified, md5, site: Some(Site::Invalid), checked_at: now, content }, true)
                }
                _ => match read_file(path) {
                    Ok(c) => {
                        let content = Some(content_of(path, &c.head));
                        (Scanned { size, modified, md5: c.md5, site: None, checked_at: 0, content }, true)
                    }
                    Err(_) => {
                        sum.skipped_other += 1;
                        continue;
                    }
                },
            };
            // Saved before contents were checked. The site's "invalid" may have been meant for a
            // damaged copy with the same name, so a good file is asked about again.
            if entry.content.is_none() && entry.site != Some(Site::Present) {
                let Ok(head) = read_head(path) else {
                    sum.skipped_other += 1;
                    continue;
                };
                entry.content = Some(content_of(path, &head));
                entry.site = entry.site.filter(|s| *s != Site::Invalid);
                changed = true;
            }
            if entry.content == Some(Content::Damaged) {
                entry.site = Some(Site::Invalid);
            }
            // Also without the site's answer: a scan that is stopped need not read the file again.
            if changed {
                save.push((path.clone(), entry.clone()));
                if save.len() >= BATCH {
                    self.queue.save_scanned(&std::mem::take(&mut save))?;
                }
            }
            match entry.content {
                Some(Content::Damaged) => {
                    log::debug!("backfill: {} skipped: {}", path.display(), names::Skip::BadAudio);
                    sum.damaged += 1;
                    continue;
                }
                Some(Content::TooLong) => {
                    sum.skipped_other += 1;
                    continue;
                }
                Some(Content::Silent) => {
                    sum.silent += 1;
                    continue;
                }
                _ => {}
            }
            let (call, qso_time) = names::qso_of(&basename).unwrap_or_default();
            let base = names::base_call(&call);
            let found = Found { path: path.clone(), basename, md5: entry.md5.clone(), size, call, base, qso_time };
            let fresh = match entry.site {
                Some(Site::Present | Site::Invalid) => true,
                Some(Site::Missing) => !recheck && now - entry.checked_at < RECHECK_MS,
                None => false,
            };
            if fresh { known.push((found, entry)) } else { ask.push((found, entry)) }
        }
        if !save.is_empty() {
            self.queue.save_scanned(&save)?;
        }
        let asking = thousands(ask.len() as u64);
        for (n, batch) in ask.chunks_mut(BATCH).enumerate() {
            (look.progress)(format!("Asking the site about {} of {asking} files", thousands((n * BATCH) as u64)));
            let items: Vec<(String, String)> = batch.iter().map(|(f, _)| (f.basename.clone(), f.md5.clone())).collect();
            let answer = self.check_paced(&items, look)?;
            let now = now_ms();
            for (f, e) in batch.iter_mut() {
                // Found to be of no use while the site was being asked: that stays.
                let refused = |s: &Scanned| {
                    matches!(s.content, Some(Content::Damaged | Content::TooLong | Content::Silent))
                        && (s.size, s.modified) == (e.size, e.modified)
                };
                if let Some(s) = self.queue.scanned(&f.path).filter(refused) {
                    *e = s;
                    continue;
                }
                // A name the site holds with other contents (older servers say so) is not missing:
                // its upload would be refused.
                let on_site = answer.present.contains(&f.basename) || answer.conflict.contains(&f.basename);
                let invalid = answer.invalid.contains(&f.basename);
                e.site = Some(if on_site {
                    Site::Present
                } else if invalid {
                    Site::Invalid
                } else {
                    Site::Missing
                });
                e.checked_at = now;
            }
            let save: Vec<(PathBuf, Scanned)> = batch.iter().map(|(f, e)| (f.path.clone(), e.clone())).collect();
            self.queue.save_scanned(&save)?;
        }
        let mut found = vec![];
        for (f, e) in known.into_iter().chain(ask) {
            match e.site {
                _ if e.content == Some(Content::Damaged) => sum.damaged += 1,
                _ if e.content == Some(Content::TooLong) => sum.skipped_other += 1,
                _ if e.content == Some(Content::Silent) => sum.silent += 1,
                Some(Site::Present) => sum.present += 1,
                Some(Site::Invalid) => sum.skipped_name += 1,
                _ => found.push(f),
            }
        }
        Ok((found, sum))
    }

    /// Queues found clips behind live ones, a batch at a time. Returns how many were added.
    fn queue_found(&self, found: Vec<Found>) -> Result<usize> {
        let mut added = 0;
        let mut found = found.into_iter().peekable();
        while found.peek().is_some() {
            let batch: Vec<New> = found
                .by_ref()
                .take(BATCH)
                .map(|f| New { path: f.path, basename: f.basename, md5: f.md5, size: f.size, live: false })
                .collect();
            added += self.queue.add_all(batch, Utc::now())?.into_iter().filter(|a| *a).count();
            self.poke();
        }
        Ok(added)
    }

    /// Queues the QSO clips under `dir` that the site does not have yet, behind live clips.
    pub fn backfill(&self, dir: &Path) -> Result<Summary> {
        if !self.engine.cfg().upload {
            bail!("turn uploads on first");
        }
        self.log(Level::Info, format!("backfill: checking {}", dir.display()));
        let progress = |p: String| log::debug!("backfill: {p}");
        let go_on = || if self.stop.load(Ordering::SeqCst) { bail!("stopped") } else { Ok(()) };
        let look = Look { progress: &progress, go_on: &go_on };
        let (found, mut sum) = self.scan(&[dir.to_owned()], true, &look)?;
        let count = found.len();
        sum.queued = self.queue_found(found)?;
        sum.present += count - sum.queued;
        self.log(Level::Info, format!("backfill: {sum}"));
        Ok(sum)
    }

    /// Looks for older recordings in the output folder and the added folders, on a thread of its
    /// own, in place of a scan that is running. With `asked` the user wants it: it starts at once, and
    /// asks the site again about every file it lacked. Otherwise it waits while QSOs are being logged.
    pub fn start_scan(self: &Arc<Self>, asked: bool) -> Result<(), String> {
        let cfg = self.engine.cfg();
        if !cfg.upload {
            return Err("Turn uploads on first.".into());
        }
        let dirs: Vec<PathBuf> = std::iter::once(cfg.dir.clone()).chain(cfg.upload_folders.iter().cloned()).collect();
        // What the last one found may be in folders that are not looked through any more.
        let scan = {
            let mut o = lock(&self.older);
            *o = Older { progress: Some("Starting".into()), queued: o.queued, ..Older::default() };
            self.scan_no.fetch_add(1, Ordering::SeqCst) + 1
        };
        let started = self.search(
            move |me| me.wanted(scan),
            move |me| {
                let progress = |p: String| {
                    let mut o = lock(&me.older);
                    if me.wanted(scan) {
                        o.progress = Some(p);
                    }
                };
                let go_on = || me.scan_goes_on(scan, asked);
                let look = Look { progress: &progress, go_on: &go_on };
                let result = me.scan(&dirs, asked, &look).map(|(found, sum)| {
                    let assessed = me.assess(&found);
                    (found, sum.damaged, assessed)
                });
                let mut o = lock(&me.older);
                if me.scan_no.load(Ordering::SeqCst) != scan {
                    return; // the next one tells about itself
                }
                (o.progress, o.waiting) = (None, false);
                match result {
                    Ok((found, damaged, assessed)) => {
                        let n = found.len();
                        o.found = found;
                        o.damaged = damaged;
                        o.assessed = assessed;
                        o.done = true;
                        drop(o);
                        if n > 0 {
                            let what = if n == 1 { "recording is" } else { "recordings are" };
                            me.log(
                                Level::Info,
                                format!("upload: {} older QSO {what} not on the site yet", thousands(n as u64)),
                            );
                        }
                        if damaged > 0 {
                            let files = if damaged == 1 { "file" } else { "files" };
                            let n = thousands(damaged as u64);
                            me.log(Level::Warn, format!("upload: {n} {files} skipped: empty or damaged"));
                        }
                    }
                    Err(e) if e.to_string() == "stopped" => {}
                    Err(e) => {
                        o.error = Some(format!("{e:#}"));
                        drop(o);
                        me.log(Level::Warn, format!("upload: looking for older recordings: {e:#}"));
                    }
                }
            },
        );
        if started.is_err() {
            lock(&self.older).progress = None;
        }
        started
    }

    /// Runs `f`, which looks for older recordings, on a thread of its own, after the search that is
    /// running now; or not at all, if it is not `wanted` any more by then.
    pub(super) fn search(
        self: &Arc<Self>,
        wanted: impl Fn(&Self) -> bool + Send + 'static,
        f: impl FnOnce(&Self) + Send + 'static,
    ) -> Result<(), String> {
        let me = Arc::clone(self);
        let first = !self.backfilling.swap(true, Ordering::SeqCst);
        let started = thread::Builder::new().name("older recordings".into()).spawn(move || {
            while !first && me.backfilling.swap(true, Ordering::SeqCst) {
                if !wanted(&me) {
                    return;
                }
                thread::sleep(NAP / 5);
            }
            if let Err(e) = crash::catch(|| f(&me)) {
                me.log(Level::Error, format!("upload: looking for older recordings: {e:#}"));
                if wanted(&me) {
                    let mut o = lock(&me.older);
                    (o.progress, o.waiting) = (None, false);
                    o.error = Some(format!("{e:#}"));
                }
            }
            me.backfilling.store(false, Ordering::SeqCst);
        });
        started.map(drop).map_err(|e| {
            if first {
                self.backfilling.store(false, Ordering::SeqCst);
            }
            e.to_string()
        })
    }

    /// Tells the site about the backlog; it answers whether to ask for a backfill code.
    fn assess(&self, found: &[Found]) -> Option<Assessed> {
        if found.is_empty() {
            return None;
        }
        let mut calls = BTreeMap::<String, u64>::new();
        for f in found.iter().filter(|f| !f.call.is_empty()) {
            *calls.entry(f.call.clone()).or_default() += 1;
        }
        if calls.len() > MAX_CALLS {
            let mut most: Vec<(String, u64)> = calls.into_iter().collect();
            most.sort_by_key(|c| std::cmp::Reverse(c.1));
            calls = most.into_iter().take(MAX_CALLS).collect();
        }
        let oldest = found.iter().filter_map(|f| f.qso_time).min();
        let newest = found.iter().filter_map(|f| f.qso_time).max();
        match self.client().and_then(|c| c.assess(found.len() as u64, &calls, oldest, newest)) {
            Ok(a) => a,
            Err(f) => {
                log::debug!("upload: no assessment: {f}");
                None
            }
        }
    }

    /// Queues what the last scan found, behind live clips. Returns how many were added.
    pub fn queue_older(&self) -> Result<usize, String> {
        if !self.engine.cfg().upload {
            return Err("Turn uploads on first.".into());
        }
        let found = {
            let mut o = lock(&self.older);
            if o.progress.is_some() || self.backfilling.load(Ordering::SeqCst) {
                return Err("Still looking for older recordings; try again when it is done.".into());
            }
            std::mem::take(&mut o.found)
        };
        let n = self.queue_found(found).map_err(|e| format!("{e:#}"))?;
        let mut o = lock(&self.older);
        o.queued = Some(n);
        o.assessed = None;
        drop(o);
        self.log(Level::Info, format!("upload: {} older QSO recordings queued", thousands(n as u64)));
        Ok(n)
    }

    /// A `mailto:` link to ask for a backfill code, prepared by the site.
    pub fn contact_link(&self) -> Option<String> {
        lock(&self.older).assessed.as_ref().and_then(|a| a.contact.as_ref()).map(|c| c.mailto())
    }

    /// The last scan, with what the uploads available now cover.
    pub(super) fn older_view(&self, me: Option<&Me>, metering_on: bool, full_free: Option<u64>) -> OlderView {
        let o = lock(&self.older);
        let mut calls = BTreeMap::new();
        for f in &o.found {
            *calls.entry(super::display_call(&f.call)).or_default() += 1;
        }
        let (covered, over) = me.map(|m| room(&o.found, m, full_free)).unwrap_or_default();
        OlderView {
            scanning: o.progress.is_some() || self.backfilling.load(Ordering::SeqCst),
            waiting: o.waiting,
            progress: o.progress.clone(),
            done: o.done,
            missing: o.found.len(),
            damaged: o.damaged,
            calls,
            oldest: o.found.iter().filter_map(|f| f.qso_time).min(),
            newest: o.found.iter().filter_map(|f| f.qso_time).max(),
            covered,
            over: (metering_on && me.is_some()).then_some(over),
            contact_needed: o.assessed.as_ref().is_some_and(|a| a.contact_needed),
            threshold: o.assessed.as_ref().map(|a| a.threshold),
            error: o.error.clone(),
            queued: o.queued,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::upload::client::{Account, Grant};

    fn found(base: &str, qso_time: i64) -> Found {
        Found {
            path: PathBuf::new(),
            basename: String::new(),
            md5: String::new(),
            size: 0,
            call: base.into(),
            base: base.into(),
            qso_time: Some(qso_time),
        }
    }

    #[test]
    fn codes_then_free_then_paid() {
        let backlog: Vec<Found> = (0..100).map(|i| found("k3it", i)).chain((0..30).map(|i| found("w1aw", i))).collect();
        let me = Me { free_per_year: Some(20), ..Me::default() };
        assert_eq!(room(&backlog, &me, None), (0, 80 + 10), "20 free for each call");
        // A code for K3IT's QSOs before time 60: 60 of them.
        let grant = Grant { calls: vec!["k3it".into()], qso_before: 60, remaining: 1000, expires_at: 0 };
        let me = Me { backfills: vec![grant.clone()], ..me };
        assert_eq!(room(&backlog, &me, None), (60, 20 + 10));
        let me = Me { account: Some(Account { paid: 25, packs: vec![] }), ..me };
        assert_eq!(room(&backlog, &me, None), (60, 5));
        // A code with little left covers only that many.
        let small = Me { backfills: vec![Grant { remaining: 10, ..grant }], ..me.clone() };
        assert_eq!(room(&backlog, &small, None), (10, 70 + 10 - 25));
        // Used free uploads and calls with an amount of their own.
        let used = Me { free: [("k3it".into(), 0)].into(), free_caps: [("w1aw".into(), 100)].into(), ..me };
        assert_eq!(room(&backlog, &used, None), (60, 40 - 25));
    }
}
