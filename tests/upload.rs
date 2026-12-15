//! The uploader against a fake upload server: what it sends, and what it does with each answer.

mod support;

use qsorder::{
    config::Config,
    engine::Engine,
    ring::Ring,
    upload::{Blocked, Options, Status, Timing, Uploader, queue::State},
};
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use support::fake_server::{Answer, FakeServer, me, unix_now};

/// A temporary folder with a config file, recordings and an engine with uploads on.
struct Station {
    dir: PathBuf,
    engine: Arc<Engine>,
    server: FakeServer,
}

impl Station {
    fn new(name: &str) -> Station {
        let dir = std::env::temp_dir().join(format!("qsorder-upload-{name}-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(dir.join("TEST_2026")).unwrap();
        let cfg =
            Config { upload: true, upload_consent: Some("test".into()), dir: dir.join("rec"), ..Config::default() };
        let engine = Engine::new(cfg, Arc::new(Mutex::new(Ring::new(8000, 60))));
        Station { dir, engine, server: FakeServer::start() }
    }

    fn uploader(&self) -> Arc<Uploader> {
        let timing = Timing {
            backoff: vec![Duration::from_millis(50), Duration::from_millis(100)],
            idle: Duration::from_millis(20),
            blocked_check: Duration::from_millis(100),
            purchase_every: Duration::from_millis(50),
            purchase_for: Duration::from_secs(1),
            switch_jitter: Duration::from_millis(50),
        };
        let opts = Options { server: self.server.url.clone(), timing };
        Uploader::spawn(Arc::clone(&self.engine), &self.dir.join("config.json"), opts).unwrap()
    }

    /// A QSO clip with contents of its own.
    fn clip(&self, call: &str) -> PathBuf {
        let p = self.dir.join("TEST_2026").join(format!("{call}_de_K3IT_TEST_CW_20261215_101010Z_14MHz.mp3"));
        let body: Vec<u8> = b"ID3".iter().copied().chain(call.bytes().cycle().take(3000)).collect();
        std::fs::write(&p, body).unwrap();
        p
    }
}

impl Drop for Station {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

/// Waits up to 10 s for `f`.
fn until(what: &str, f: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !f() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

fn status(u: &Uploader) -> Status {
    u.status()
}

fn done(u: &Uploader, p: &Path) -> bool {
    u.state_of(p) == Some(State::Done)
}

#[test]
fn uploads_a_clip_and_reports_what_is_left() {
    let s = Station::new("ok");
    let u = s.uploader();
    let clip = s.clip("UT0UM");
    u.enqueue(&clip, true);
    until("the upload", || done(&u, &clip));

    let puts = s.server.seen("put");
    assert_eq!(puts.len(), 1);
    let p = &puts[0];
    let size = std::fs::metadata(&clip).unwrap().len().to_string();
    assert_eq!(p.path, "/v1/recordings/ut0um_de_k3it_test_cw_20261215_101010z_14mhz.mp3");
    assert!(p.headers["authorization"].starts_with("Bearer qsk_"));
    assert_eq!(p.headers["content-type"], "audio/mpeg");
    assert_eq!(p.headers["content-length"], size);
    assert!(!p.headers.contains_key("transfer-encoding"));
    assert_eq!(p.headers["x-content-sha256"], p.body_sha256);
    assert_eq!(p.headers["x-qsorder-version"], env!("CARGO_PKG_VERSION"));
    assert!(p.headers["user-agent"].starts_with(&format!("qsorder/{} (", env!("CARGO_PKG_VERSION"))));

    until("the status", || status(&u).left.is_some());
    let st = status(&u);
    assert_eq!(st.left.as_ref().map(|l| (l.call.as_str(), l.free, l.paid)), Some(("k3it", 1000, 0)));
    assert_eq!((st.queued, st.done_today, st.state.as_str()), (0, 1, "All uploaded"));
    assert_eq!(st.metering_on, Some(false));
    assert!(st.limits.unwrap().starts_with("Unlimited until "));
    assert!(!serde_json::to_string(&status(&u)).unwrap().contains("qsk_"), "the key never reaches the status");
    let log: Vec<String> = s.engine.events_since(0).into_iter().map(|e| e.text).collect();
    assert!(log.iter().any(|t| t == "uploaded UT0UM_de_K3IT_TEST_CW_20261215_101010Z_14MHz.mp3 (0 queued)"), "{log:?}");
    u.stop();
}

#[test]
fn retries_after_a_server_error_probing_first() {
    let s = Station::new("retry");
    s.server.script("put", [Answer::error(500, "internal")]);
    let u = s.uploader();
    let clip = s.clip("UT0UM");
    u.enqueue(&clip, true);
    until("the retry", || done(&u, &clip));
    let puts = s.server.seen("put");
    assert_eq!(puts.len(), 2);
    assert!(puts[1].at - puts[0].at >= Duration::from_millis(40), "waited for the backoff");
    let probe = s.server.seen("me").into_iter().any(|m| m.at > puts[0].at && m.at < puts[1].at);
    assert!(probe, "a small request checks the link before the file is sent again");
    u.stop();
}

#[test]
fn out_of_uploads_blocks_until_the_site_shows_room() {
    let s = Station::new("credits");
    s.server.state().me = me(true, unix_now() - 10, json!({ "k3it": 0 }), serde_json::Value::Null);
    let left = json!({ "error": "no-credits", "left": { "call": "k3it", "free": 0, "paid": 0 } });
    s.server.script("put", [Answer::new(402, left)]);
    let u = s.uploader();
    let clip = s.clip("UT0UM");
    u.enqueue(&clip, true);
    until("the block", || status(&u).blocked == Some(Blocked::NoCredits));
    assert_eq!(status(&u).state, "Out of uploads: Buy more");
    assert_eq!(status(&u).limits.as_deref(), Some("0 left"));
    thread::sleep(Duration::from_millis(300));
    assert_eq!(s.server.seen("put").len(), 1, "nothing is sent while blocked");
    assert!(s.server.seen("me").len() >= 2, "the site is asked again");

    s.server.state().me = me(true, unix_now() - 10, json!({ "k3it": 0 }), json!({ "paid": 100, "packs": [] }));
    until("the upload after buying", || done(&u, &clip));
    assert_eq!(status(&u).blocked, None);
    u.stop();
}

#[test]
fn an_invalid_key_blocks_until_reconnected() {
    let s = Station::new("key");
    let u = s.uploader();
    let first = s.clip("FIRST");
    u.enqueue(&first, true);
    until("the first upload", || done(&u, &first));
    s.server.state().keys.clear(); // revoked on the site

    let clip = s.clip("UT0UM");
    u.enqueue(&clip, true);
    until("the block", || status(&u).blocked == Some(Blocked::Reconnect));
    assert_eq!(status(&u).state, "Reconnect needed");
    thread::sleep(Duration::from_millis(300));
    assert_eq!(s.server.seen("put").len(), 2, "nothing more is sent while blocked");
    assert!(s.server.seen("me").len() >= 2, "the site is asked again now and then");

    u.disconnect().unwrap();
    until("the upload with a new key", || done(&u, &clip));
    assert_eq!(s.server.seen("installs").len(), 2);
    assert_eq!(s.server.seen("revoke").len(), 1);
    let keys: Vec<String> = s.server.seen("put").iter().map(|p| p.headers["authorization"].clone()).collect();
    assert_ne!(keys[0], keys[2]);
    u.stop();
}

#[test]
fn conflicts_and_refusals_are_final_mismatches_are_retried_twice() {
    let s = Station::new("final");
    let u = s.uploader();
    let (a, b, c) = (s.clip("AAA"), s.clip("BBB"), s.clip("CCC"));

    s.server.script("put", [Answer::error(409, "conflict")]);
    u.enqueue(&a, true);
    until("the conflict", || u.state_of(&a) == Some(State::Conflict));

    s.server.script("put", [Answer::error(400, "bad-magic")]);
    u.enqueue(&b, true);
    until("the refusal", || u.state_of(&b) == Some(State::Rejected));

    s.server.script("put", (0..3).map(|_| Answer::error(400, "hash-mismatch")));
    u.enqueue(&c, true);
    until("the third mismatch", || u.state_of(&c) == Some(State::Rejected));

    thread::sleep(Duration::from_millis(200));
    let sent = |call: &str| s.server.seen("put").iter().filter(|p| p.path.contains(&call.to_lowercase())).count();
    assert_eq!((sent("AAA"), sent("BBB"), sent("CCC")), (1, 1, 3));
    let st = status(&u);
    assert_eq!((st.conflict, st.rejected, st.queued), (1, 2, 0));
    u.stop();
}

#[test]
fn waits_as_long_as_the_site_asks() {
    let s = Station::new("wait");
    let u = s.uploader();
    for (call, answer) in [
        ("RATE", Answer::error(429, "rate-limited").header("Retry-After", "1")),
        ("BUSY", Answer::error(503, "busy").header("Retry-After", "1")),
    ] {
        s.server.script("put", [answer]);
        let clip = s.clip(call);
        u.enqueue(&clip, true);
        until("the upload", || done(&u, &clip));
        let puts: Vec<_> = s.server.seen("put").into_iter().filter(|p| p.path.contains(&call.to_lowercase())).collect();
        assert_eq!(puts.len(), 2);
        assert!(puts[1].at - puts[0].at >= Duration::from_millis(950), "{call}: sent again too soon");
    }
    u.stop();
}

#[test]
fn a_dropped_connection_sends_the_same_file_again() {
    let s = Station::new("drop");
    s.server.script("put", [Answer::dropped()]);
    let u = s.uploader();
    let clip = s.clip("UT0UM");
    u.enqueue(&clip, true);
    until("the upload", || done(&u, &clip));
    let puts = s.server.seen("put");
    assert_eq!(puts.len(), 2);
    assert_eq!(puts[0].status, 0);
    assert_eq!(puts[0].headers["x-content-sha256"], puts[1].headers["x-content-sha256"]);
    assert_eq!(puts[1].headers["x-content-sha256"], puts[1].body_sha256);
    u.stop();
}

#[test]
fn the_key_is_made_at_the_first_clip_even_if_offline_at_first() {
    let s = Station::new("lazy");
    let u = s.uploader();
    thread::sleep(Duration::from_millis(200));
    assert!(s.server.state().seen.is_empty(), "nothing is sent before there is a clip");
    assert!(!status(&u).has_key);

    s.server.script("installs", [Answer::dropped(), Answer::new(502, serde_json::Value::Null)]);
    let clip = s.clip("UT0UM");
    u.enqueue(&clip, true);
    until("the upload", || done(&u, &clip));
    assert_eq!(s.server.seen("installs").len(), 3);
    let saved = std::fs::read_to_string(s.dir.join(format!("credentials-{}.json", host(&s.server.url)))).unwrap();
    assert!(saved.contains("qsk_"));
    assert!(!s.dir.join("credentials.json").exists(), "the real key file is never touched by a test server");
    u.stop();
}

fn host(url: &str) -> String {
    url.trim_start_matches("http://").replace(':', "_")
}

#[test]
fn a_restart_mid_queue_sends_every_clip_once() {
    let s = Station::new("restart");
    s.server.state().put_delay = Duration::from_millis(100);
    let u = s.uploader();
    let clips: Vec<PathBuf> = ["A1", "B2", "C3", "D4", "E5", "F6"].iter().map(|c| s.clip(c)).collect();
    for c in &clips {
        u.enqueue(c, true);
    }
    until("two uploads", || s.server.seen("put").len() >= 2);
    u.stop();
    let first = s.server.seen("put").len();
    assert!(first < clips.len());

    let u = s.uploader();
    until("the rest", || clips.iter().all(|c| done(&u, c)));
    let puts = s.server.seen("put");
    assert_eq!(puts.len(), clips.len(), "each clip once");
    assert!(puts.iter().all(|p| p.status == 201));
    assert_eq!(s.server.files().len(), clips.len());
    u.stop();
}

#[test]
fn metering_starts_without_a_restart() {
    let s = Station::new("metering");
    let start = unix_now() + 2;
    s.server.state().me = me(false, start, json!({}), serde_json::Value::Null);
    let u = s.uploader();
    let clip = s.clip("UT0UM");
    u.enqueue(&clip, true);
    until("the upload", || done(&u, &clip));
    until("the first answer", || status(&u).metering_on.is_some());
    assert_eq!(status(&u).metering_on, Some(false));
    let before = s.server.seen("me").len();

    let l = json!({ "call": "k3it", "free": 999, "paid": 0 });
    {
        let mut st = s.server.state();
        st.me = me(true, start, json!({ "k3it": 999 }), serde_json::Value::Null);
        st.left = l;
    }
    until("metering on", || status(&u).metering_on == Some(true));
    assert!(unix_now() >= start - 1, "not before the start by the site's clock");
    until("the new answer", || s.server.seen("me").len() > before);
    let last = s.server.seen("me").pop().unwrap();
    assert!(last.at.elapsed() < Duration::from_secs(3));
    u.stop();
}
