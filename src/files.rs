//! File steps that may fail for a moment: on Windows an antivirus program, a cloud sync or an
//! indexer often has a new or changed file open.

use std::{
    io::{ErrorKind, Result},
    path::Path,
    thread,
    time::{Duration, Instant},
};

const PATIENCE: Duration = if cfg!(test) { Duration::from_millis(100) } else { Duration::from_secs(2) };

/// Repeats `f` for a couple of seconds while it fails, unless waiting cannot help.
pub fn patiently<T>(f: impl Fn() -> Result<T>) -> Result<T> {
    let until = Instant::now() + PATIENCE;
    loop {
        match f() {
            Err(e) if !matches!(e.kind(), ErrorKind::NotFound | ErrorKind::StorageFull) && Instant::now() < until => {
                log::debug!("file step failed, trying again: {e}");
                thread::sleep(Duration::from_millis(50));
            }
            r => return r,
        }
    }
}

pub fn remove(path: &Path) -> Result<()> {
    patiently(|| std::fs::remove_file(path))
}

/// Renames a file, replacing `to` if it exists.
pub fn rename(from: &Path, to: &Path) -> Result<()> {
    patiently(|| std::fs::rename(from, to))
}
