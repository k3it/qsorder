//! A bug that stops one part of qsorder must not stop the others, least of all the recording: the
//! part starts again, and what happened is written to a file next to the settings.

use crate::{
    console,
    engine::{Alert, Engine, Level},
};
use anyhow::anyhow;
use chrono::Utc;
use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// Longest wait before a part that keeps failing starts again.
const LONGEST: Duration = Duration::from_secs(60);
/// The file starts over at this size.
const MAX_FILE: u64 = 200_000;

static FILE: OnceLock<PathBuf> = OnceLock::new();

/// From now on, panics are also written to `file`. The desktop app has no console to show them.
pub fn write_to(file: PathBuf) {
    if FILE.set(file.clone()).is_err() {
        return;
    }
    std::panic::set_hook(Box::new(move |info| {
        let thread = thread::current();
        let text = info.to_string().replace('\n', " ");
        let line = format!(
            "{} qsorder {} [{}] {text}\n",
            Utc::now().format("%Y-%m-%d %H:%M:%SZ"),
            env!("CARGO_PKG_VERSION"),
            thread.name().unwrap_or("?")
        );
        console::Stderr.write_all(line.as_bytes()).ok();
        append(&file, &line).ok();
    }));
}

fn append(file: &Path, line: &str) -> io::Result<()> {
    if fs::metadata(file).is_ok_and(|m| m.len() > MAX_FILE) {
        fs::remove_file(file)?;
    }
    OpenOptions::new().create(true).append(true).open(file)?.write_all(line.as_bytes())
}

/// Runs `f`; a panic in it becomes an error.
pub fn catch<T>(f: impl FnOnce() -> T) -> anyhow::Result<T> {
    catch_unwind(AssertUnwindSafe(f)).map_err(|e| {
        let text = e.downcast_ref::<String>().map(String::as_str).or_else(|| e.downcast_ref::<&str>().copied());
        let see = FILE.get().map(|f| format!(", see {}", f.display())).unwrap_or_default();
        anyhow!("a bug in qsorder ({}{see})", text.unwrap_or("unknown"))
    })
}

/// Runs `f`, one of the parts of qsorder (`what`), on a thread of its own until it returns. When it
/// panics, it starts again: at once, or later if it keeps failing.
pub fn keep_running(engine: &Arc<Engine>, what: &'static str, f: impl Fn() + Send + 'static) -> JoinHandle<()> {
    let engine = Arc::clone(engine);
    let run = move || {
        let mut wait = Duration::ZERO;
        loop {
            let started = Instant::now();
            let Err(e) = catch(&f) else { return };
            engine.alert(Alert::Bug, Level::Error, format!("{what} stopped and starts again: {e:#}"));
            if started.elapsed() > LONGEST {
                wait = Duration::ZERO;
            }
            thread::sleep(wait);
            wait = (wait * 2).clamp(Duration::from_secs(1), LONGEST);
        }
    };
    thread::Builder::new().name(what.into()).spawn(run).expect("a thread can be started")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Config, ring::Ring};
    use std::sync::{
        Mutex,
        atomic::{AtomicU32, Ordering},
    };

    #[test]
    fn a_part_that_panics_starts_again() {
        let engine = Engine::new(Config::default(), Arc::new(Mutex::new(Ring::new(8000, 1))));
        let runs = Arc::new(AtomicU32::new(0));
        let r = Arc::clone(&runs);
        let part = keep_running(&engine, "the test", move || {
            if r.fetch_add(1, Ordering::SeqCst) == 0 {
                panic!("on purpose, {}", 1);
            }
        });
        part.join().unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 2, "once more, and then it returned");
        let log = engine.events_since(0);
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].text, "the test stopped and starts again: a bug in qsorder (on purpose, 1)");
    }

    #[test]
    fn the_file_does_not_grow_forever() {
        let file = std::env::temp_dir().join(format!("qsorder-errors-{}.txt", std::process::id()));
        fs::remove_file(&file).ok();
        append(&file, "one\n").unwrap();
        append(&file, "two\n").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "one\ntwo\n");
        fs::write(&file, vec![b'x'; MAX_FILE as usize + 1]).unwrap();
        append(&file, "three\n").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "three\n");
        fs::remove_file(&file).ok();
    }
}
