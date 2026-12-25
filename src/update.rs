//! Looks once a day whether GitHub has a newer release, and tells the user. It only tells:
//! nothing is downloaded or installed.

use crate::{
    crash,
    engine::{Engine, Level, lock},
};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use std::{
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

const LATEST: &str = "https://api.github.com/repos/k3it/qsorder/releases/latest";
/// Where the user gets the new version.
pub const PAGE: &str = "https://github.com/k3it/qsorder/releases/latest";

/// Not in the middle of starting up.
const FIRST: Duration = Duration::from_secs(15);
const DAILY: Duration = Duration::from_secs(24 * 3600);
/// After a failure, such as no network.
const RETRY: Duration = Duration::from_secs(3600);

type Version = [u32; 3];

/// The daily look for a newer release.
#[derive(Default)]
pub struct Updates {
    newer: Mutex<Option<Version>>,
}

impl Updates {
    /// Starts looking, while `check_updates` is on. `None` where it makes no sense: the Microsoft
    /// Store updates its own copies, and a build without a CI build number is a developer's.
    pub fn spawn(engine: Arc<Engine>) -> Option<Arc<Self>> {
        let this = parse(env!("CARGO_PKG_VERSION")).filter(|v| v[2] != 0)?;
        if from_store() {
            return None;
        }
        let me = Arc::new(Self::default());
        let updates = Arc::clone(&me);
        crash::keep_running(&Arc::clone(&engine), "looking for a newer release", move || {
            let agent = crate::upload::client::agent();
            let mut next = Instant::now() + FIRST;
            loop {
                thread::sleep(Duration::from_secs(5)); // so that turning it on or off needs no restart
                if !engine.cfg().check_updates || Instant::now() < next {
                    continue;
                }
                next = Instant::now()
                    + match latest(&agent, &engine) {
                        Ok(v) => {
                            updates.found(&engine, this, v);
                            DAILY
                        }
                        Err(e) => {
                            log::debug!("update check: {e:#}");
                            RETRY
                        }
                    };
            }
        });
        Some(me)
    }

    /// The newer version, if there is one.
    pub fn newer(&self) -> Option<String> {
        lock(&self.newer).map(text)
    }

    /// Remembers the latest release, and logs it the first time it is seen to be newer.
    fn found(&self, engine: &Engine, this: Version, latest: Version) {
        let new = (latest > this).then_some(latest);
        let old = std::mem::replace(&mut *lock(&self.newer), new);
        if let Some(v) = new.filter(|_| new != old) {
            engine.log(Level::Info, format!("qsorder {} is available: {PAGE}", text(v)), None);
        }
    }
}

fn text([a, b, c]: Version) -> String {
    format!("{a}.{b}.{c}")
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
}

/// The latest release. The answer also tells whether this computer's clock is right.
fn latest(agent: &ureq::Agent, engine: &Engine) -> Result<Version> {
    let asked = Utc::now();
    let mut r = agent.get(LATEST).header("Accept", "application/vnd.github+json").call()?;
    if let Some(t) = time_of(r.headers()) {
        engine.internet_time(t, asked);
    }
    ensure!(r.status().is_success(), "HTTP {}", r.status());
    version_of(&r.body_mut().read_to_string()?)
}

/// The server's time in its answer, in Unix seconds. One that a proxy had kept tells an old time.
fn time_of(headers: &ureq::http::HeaderMap) -> Option<i64> {
    let get = |name| headers.get(name)?.to_str().ok();
    if get("age").is_some_and(|a| a != "0") {
        return None;
    }
    DateTime::parse_from_rfc2822(get("date")?).ok().map(|t| t.timestamp())
}

/// The version of a release: from its installers (`qsorder_4.2.228_x64-setup.exe`), which carry
/// the version they were built with, or else from its tag, which is typed by hand.
fn version_of(json: &str) -> Result<Version> {
    let r: Release = serde_json::from_str(json)?;
    let built = r.assets.iter().filter_map(|a| parse(a.name.strip_prefix("qsorder_")?.split('_').next()?)).max();
    built.or_else(|| parse(&r.tag_name)).with_context(|| format!("no version in release {}", r.tag_name))
}

/// `4.2.228`, `v4.2.228` or `v4.2.228-beta.1`.
fn parse(s: &str) -> Option<Version> {
    let s = s.strip_prefix('v').unwrap_or(s).split('-').next()?;
    let n = s.split('.').map(|n| n.parse().ok()).collect::<Option<Vec<u32>>>()?;
    n.try_into().ok()
}

/// Whether this copy was installed as a Microsoft Store package: only those have a package
/// identity. Asked at run time, because the package holds the same program as the installers.
#[cfg(windows)]
fn from_store() -> bool {
    use windows_sys::Win32::{
        Foundation::APPMODEL_ERROR_NO_PACKAGE, Storage::Packaging::Appx::GetCurrentPackageFullName,
    };
    let mut len = 0;
    // SAFETY: with a length of 0 only the needed length is written; no name buffer is used.
    unsafe { GetCurrentPackageFullName(&mut len, std::ptr::null_mut()) != APPMODEL_ERROR_NO_PACKAGE }
}

#[cfg(not(windows))]
fn from_store() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Config, ring::Ring};

    #[test]
    fn reads_versions() {
        assert_eq!(parse("4.2.228"), Some([4, 2, 228]));
        assert_eq!(parse("v4.2.228-beta.1"), Some([4, 2, 228]));
        for bad in ["v3.2a", "2.10", "", "v4.2.3.4", "x64"] {
            assert_eq!(parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_installers_name_the_version() {
        let json = r#"{"tag_name":"v4.2.240","assets":[{"name":"qsorder-Linux.zip"},{"name":"SHA256SUMS.txt"},
            {"name":"qsorder_4.2.239_x64-setup.exe"},{"name":"qsorder_4.2.239_amd64.deb"}]}"#;
        assert_eq!(version_of(json).unwrap(), [4, 2, 239]);
        assert_eq!(version_of(r#"{"tag_name":"v4.3.250-beta.1"}"#).unwrap(), [4, 3, 250]);
        assert!(version_of(r#"{"tag_name":"v2.13","assets":[]}"#).is_err());
        assert!(version_of(r#"{"message":"API rate limit exceeded"}"#).is_err());
    }

    #[test]
    fn answers_tell_the_time() {
        let mut h = ureq::http::HeaderMap::new();
        assert_eq!(time_of(&h), None);
        h.insert("Date", "Thu, 24 Dec 2026 18:05:09 GMT".parse().unwrap());
        assert_eq!(time_of(&h), Some(1798135509));
        h.insert("Age", "0".parse().unwrap());
        assert!(time_of(&h).is_some());
        h.insert("Age", "42".parse().unwrap());
        assert_eq!(time_of(&h), None, "kept by a proxy");
        h.remove("Age");
        h.insert("Date", "yesterday".parse().unwrap());
        assert_eq!(time_of(&h), None);
    }

    #[test]
    fn tells_once_about_a_newer_version() {
        let engine = Engine::new(Config::default(), Arc::new(Mutex::new(Ring::new(8000, 1))));
        let u = Updates::default();
        let this = [4, 2, 228];
        for same_or_older in [[4, 2, 228], [4, 2, 99], [3, 9, 999]] {
            u.found(&engine, this, same_or_older);
            assert_eq!(u.newer(), None);
        }
        u.found(&engine, this, [4, 2, 1000]);
        u.found(&engine, this, [4, 2, 1000]); // the next day
        assert_eq!(u.newer().as_deref(), Some("4.2.1000"));
        assert_eq!(engine.events_since(0).len(), 1);
    }
}
