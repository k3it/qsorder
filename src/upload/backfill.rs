//! Uploading older recordings: finds the QSO clips in a folder that the site does not have yet
//! and queues them behind live clips. Off unless asked for.

use super::{
    Uploader,
    client::Fail,
    names,
    queue::{New, sha256_file},
    thousands,
};
use crate::engine::Level;
use chrono::Utc;
use std::path::{Path, PathBuf};

/// The site checks this many files per request at most.
const BATCH: usize = 500;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    /// Queued for upload.
    pub queued: usize,
    /// Already on the site, or already in the queue.
    pub present: usize,
    /// The site has a different file under the same name.
    pub conflict: usize,
    /// Names the site does not accept.
    pub skipped_name: usize,
    /// Longer than the site takes, or unreadable.
    pub skipped_other: usize,
}

impl std::fmt::Display for Summary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "queued {}, {} already on the site", thousands(self.queued as u64), thousands(self.present as u64))?;
        if self.conflict > 0 {
            write!(f, ", {} differ from the site's copy (not queued)", thousands(self.conflict as u64))?;
        }
        if self.skipped_name > 0 {
            write!(f, ", {} skipped (name)", thousands(self.skipped_name as u64))?;
        }
        if self.skipped_other > 0 {
            write!(f, ", {} skipped (too long or unreadable)", thousands(self.skipped_other as u64))?;
        }
        Ok(())
    }
}

/// Every file under `dir`. Symbolic links to folders are not followed.
fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        match e.file_type() {
            Ok(t) if t.is_dir() => walk(&e.path(), out),
            Ok(_) => out.push(e.path()),
            Err(_) => {}
        }
    }
}

impl Uploader {
    /// Queues the QSO clips under `dir` that the site does not have. Uploads must be on.
    pub fn backfill(&self, dir: &Path) -> anyhow::Result<Summary> {
        anyhow::ensure!(self.engine.cfg().upload, "turn uploads on first");
        anyhow::ensure!(dir.is_dir(), "{} is not a folder", dir.display());
        let dir = std::path::absolute(dir)?;
        let mut files = vec![];
        walk(&dir, &mut files);
        files.sort();
        let mut sum = Summary::default();
        let max = self.max_bytes();
        let mut todo = vec![]; // (path, site name, sha256, size)
        for path in files {
            match names::upload_check(&path) {
                Ok(()) => {}
                Err(names::Skip::BadChars) => {
                    log::debug!("backfill: {} skipped: {}", path.display(), names::Skip::BadChars);
                    sum.skipped_name += 1;
                    continue;
                }
                Err(_) => continue, // not a QSO clip
            }
            if matches!(self.queue.state_of(&path), Some(s) if s != super::queue::State::Rejected) {
                sum.present += 1;
                continue;
            }
            match (names::site_name(&path), sha256_file(&path)) {
                (Some(name), Ok((sha, size))) if size <= max => todo.push((path, name, sha, size)),
                _ => sum.skipped_other += 1,
            }
        }
        let what = if todo.len() == 1 { "recording" } else { "recordings" };
        let count = thousands(todo.len() as u64);
        self.log(Level::Info, format!("backfill: checking {count} {what} in {}", dir.display()));
        for (n, batch) in todo.chunks(BATCH).enumerate() {
            let items: Vec<(String, String)> =
                batch.iter().map(|(_, name, sha, _)| (name.clone(), sha.clone())).collect();
            let answer = self.check(&items).map_err(|f| match f {
                Fail::Offline(e) => anyhow::anyhow!("the site could not be reached ({e}), try again later"),
                f => anyhow::anyhow!("{f}"),
            })?;
            let mut new = vec![];
            for (path, name, sha, size) in batch {
                if answer.present.contains(name) {
                    sum.present += 1;
                } else if answer.conflict.contains(name) {
                    self.log(Level::Warn, format!("backfill: the site has a different {name}, not queued"));
                    sum.conflict += 1;
                } else if answer.invalid.contains(name) {
                    sum.skipped_name += 1;
                } else {
                    let (path, basename, sha256) = (path.clone(), name.clone(), sha.clone());
                    new.push(New { path, basename, sha256, size: *size, live: false });
                }
            }
            for added in self.queue.add_all(new, Utc::now())? {
                if added {
                    sum.queued += 1;
                } else {
                    sum.present += 1;
                }
            }
            if todo.len() > BATCH {
                let done = ((n + 1) * BATCH).min(todo.len());
                self.log(
                    Level::Info,
                    format!("backfill: checked {} of {}", thousands(done as u64), thousands(todo.len() as u64)),
                );
            }
            self.poke();
        }
        self.log(Level::Info, format!("backfill: {sum}"));
        Ok(sum)
    }
}
