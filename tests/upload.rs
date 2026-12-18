//! The uploader against a fake upload server: what it sends, and what it does with each answer.

mod support;

use qsorder::{
    config::Config,
    engine::Engine,
    ring::Ring,
    upload::{Blocked, Light, Options, Status, Timing, Uploader, queue::State},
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
        self.uploader_with(Some(4))
    }

    fn uploader_with(&self, streams: Option<usize>) -> Arc<Uploader> {
        let timing = Timing {
            backoff: vec![Duration::from_millis(50), Duration::from_millis(100)],
            idle: Duration::from_millis(20),
            blocked_check: Duration::from_millis(100),
            purchase_every: Duration::from_millis(50),
            purchase_for: Duration::from_secs(1),
            switch_jitter: Duration::from_millis(50),
            live_for: Duration::from_secs(1),
            check_every: Duration::ZERO,
        };
        let opts = Options { server: self.server.url.clone(), timing, streams, ..Options::default() };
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
    assert_eq!(p.headers["x-content-md5"], p.body_md5);
    assert_eq!(p.headers["x-qsorder-version"], env!("CARGO_PKG_VERSION"));
    assert!(p.headers["user-agent"].starts_with(&format!("qsorder/{} (", env!("CARGO_PKG_VERSION"))));

    until("the status", || status(&u).left.is_some());
    let st = status(&u);
    assert_eq!(st.left.as_ref().map(|l| (l.call.as_str(), l.free, l.paid)), Some(("k3it", 1000, 0)));
    assert_eq!((st.queued, st.done_today, st.shared, st.state.as_str()), (0, 1, 1, "All uploaded"));
    assert_eq!(st.light, Light::Live);
    until("the light dims when nothing goes to the site", || status(&u).light == Light::Quiet);
    let asked = s.server.seen("me").len();
    thread::sleep(Duration::from_millis(300));
    assert_eq!(s.server.seen("me").len(), asked, "the site is not asked to keep the light on");
    assert_eq!(st.metering_on, Some(false));
    assert!(st.limits.unwrap().starts_with("Unlimited QSO search index uploads until "));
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
    assert_eq!(status(&u).light, Light::Stopped);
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
    assert_eq!(puts[0].headers["x-content-md5"], puts[1].headers["x-content-md5"]);
    assert_eq!(puts[1].headers["x-content-md5"], puts[1].body_md5);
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
    let u = s.uploader_with(Some(1));
    let clips: Vec<PathBuf> = ["A1", "B2", "C3", "D4", "E5", "F6"].iter().map(|c| s.clip(c)).collect();
    for c in &clips {
        u.enqueue(c, true);
    }
    until("two uploads", || s.server.seen("put").len() >= 2);
    u.stop();
    drop(u);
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

#[test]
fn backfill_queues_only_what_the_site_lacks() {
    let s = Station::new("backfill");
    let u = s.uploader();
    let on_site = s.clip("ONSITE");
    u.enqueue(&on_site, true);
    until("the first upload", || done(&u, &on_site));
    // The site has it from another computer: the local queue does not know.
    u.stop();
    drop(u);
    std::fs::remove_file(s.dir.join(format!("upload-queue-{}.redb", host(&s.server.url)))).unwrap();
    let u = s.uploader();

    let old: Vec<PathBuf> = ["OLD1", "OLD2"].iter().map(|c| s.clip(c)).collect();
    let audio = s.dir.join("TEST_2026").join("AUDIO_2026");
    std::fs::create_dir_all(&audio).unwrap();
    for name in ["HOTKEY_de_AUDIO_AUDIO_RF_20261215_101010Z_0MHz.mp3", "CONTEST_AUDIO_20261215_1000Z.mp3"] {
        std::fs::write(audio.join(name), b"ID3 never sent").unwrap();
    }
    let bad = s.dir.join("TEST_2026").join("OK1ABC_de_K3IT_MY CONTEST_CW_20261215_101010Z_14MHz.mp3");
    std::fs::write(&bad, b"ID3 a space in the name").unwrap();
    std::fs::write(s.dir.join("TEST_2026").join("notes.txt"), b"not audio").unwrap();

    let sum = u.backfill(&s.dir.join("TEST_2026")).unwrap();
    assert_eq!((sum.queued, sum.present, sum.skipped_name), (2, 1, 1), "{sum}");
    until("the old recordings", || old.iter().all(|p| done(&u, p)));
    let names: Vec<String> = s.server.seen("put").iter().map(|p| p.path.clone()).collect();
    assert!(
        names.iter().all(|n| !n.contains("hotkey") && !n.contains("contest_audio") && !n.contains("my")),
        "{names:?}"
    );
    assert_eq!(names.len(), 3, "ONSITE once (before), then the two old ones");
    let checked = s.server.seen("check");
    assert_eq!(checked.len(), 1);
    let items: serde_json::Value = serde_json::from_slice(&checked[0].body).unwrap();
    assert_eq!(items["items"].as_array().unwrap().len(), 3);

    let again = u.backfill(&s.dir.join("TEST_2026")).unwrap();
    assert_eq!((again.queued, again.present), (0, 3), "{again}");
    let log: Vec<String> = s.engine.events_since(0).into_iter().map(|e| e.text).collect();
    assert!(log.iter().any(|t| t == "backfill: queued 2, 1 already on the site, 1 skipped (name)"), "{log:?}");
    u.stop();
}

#[test]
fn backfill_needs_uploads_on_and_keeps_live_clips_first() {
    let s = Station::new("backfill-order");
    let u = s.uploader_with(Some(1));
    let mut cfg = s.engine.cfg();
    cfg.upload = false;
    s.engine.set_cfg(cfg.clone());
    assert!(u.backfill(&s.dir).unwrap_err().to_string().contains("turn uploads on"));
    cfg.upload = true;
    s.engine.set_cfg(cfg);

    s.server.state().put_delay = Duration::from_millis(50);
    let old: Vec<PathBuf> = ["OLD1", "OLD2", "OLD3"].iter().map(|c| s.clip(c)).collect();
    u.backfill(&s.dir.join("TEST_2026")).unwrap();
    let live = s.clip("LIVE");
    u.enqueue(&live, true);
    until("everything", || old.iter().chain([&live]).all(|p| done(&u, p)));
    let order: Vec<String> = s.server.seen("put").iter().map(|p| p.path[15..19].to_owned()).collect();
    assert!(order.iter().position(|n| n == "live").unwrap() <= 1, "the live clip overtakes the backlog: {order:?}");
    u.stop();
}

#[test]
fn the_backlog_goes_out_on_several_streams_unless_capped() {
    let s = Station::new("streams");
    let delay = Duration::from_millis(300);
    s.server.state().put_delay = delay;
    let u = s.uploader_with(Some(4));
    let clips: Vec<PathBuf> = ["A1", "B2", "C3", "D4", "E5", "F6", "G7", "H8"].iter().map(|c| s.clip(c)).collect();
    u.backfill(&s.dir.join("TEST_2026")).unwrap();
    until("the backlog", || clips.iter().all(|c| done(&u, c)));
    let at: Vec<Instant> = s.server.seen("put").iter().map(|p| p.at).collect();
    assert_eq!(at.len(), 8, "each clip once");
    assert!(at[3] - at[0] < delay / 2, "four at a time: {:?}", at[3] - at[0]);
    assert!(at[4] - at[0] >= delay - Duration::from_millis(20), "never more than four");

    // With a speed cap, one at a time.
    let mut cfg = s.engine.cfg();
    cfg.upload_max_kbps = Some(100_000);
    s.engine.set_cfg(cfg);
    let more: Vec<PathBuf> = ["J1", "K2", "L3"].iter().map(|c| s.clip(c)).collect();
    u.backfill(&s.dir.join("TEST_2026")).unwrap();
    until("the rest", || more.iter().all(|c| done(&u, c)));
    let at: Vec<Instant> = s.server.seen("put").iter().skip(8).map(|p| p.at).collect();
    assert!(at.windows(2).all(|w| w[1] - w[0] >= delay - Duration::from_millis(20)), "one at a time");
    u.stop();
}

#[test]
fn older_recordings_are_found_and_queued_only_on_request() {
    let s = Station::new("older");
    let start = unix_now() - 10;
    {
        let mut st = s.server.state();
        st.me = me(true, start, json!({ "k3it": 1 }), serde_json::Value::Null);
        st.me["free_caps"] = json!({ "k3it": 1 });
        st.threshold = 2;
    }
    // Three in the output folder, one of them on the site already, and two in an added folder.
    let out = s.dir.join("rec").join("CQWW_2025");
    let extra = s.dir.join("old");
    std::fs::create_dir_all(&out).unwrap();
    std::fs::create_dir_all(&extra).unwrap();
    let clip = |dir: &PathBuf, call: &str| {
        let p = dir.join(format!("{call}_de_K3IT_CQWW_CW_20251129_101010Z_14MHz.mp3"));
        std::fs::write(&p, format!("ID3 {call}")).unwrap();
        p
    };
    let on_site = clip(&out, "ONSITE");
    let older = [clip(&out, "OLD1"), clip(&out, "OLD2"), clip(&extra, "OLD3"), clip(&extra, "OLD4")];
    let md5 = qsorder::upload::queue::md5_file(&on_site).unwrap().0;
    s.server.state().files.insert("onsite_de_k3it_cqww_cw_20251129_101010z_14mhz.mp3".into(), md5);
    let mut cfg = s.engine.cfg();
    cfg.dir = s.dir.join("rec");
    cfg.upload_folders = vec![extra.clone()];
    s.engine.set_cfg(cfg);
    // The site is busy at first: the scan waits as asked.
    s.server.script("check", [Answer::error(429, "rate-limited").header("Retry-After", "1")]);

    let u = s.uploader();
    until("the first scan", || status(&u).older.done);
    let o = status(&u).older;
    assert_eq!((o.missing, o.covered, o.over), (4, 0, Some(3)), "one free upload left for 4: {o:?}");
    assert_eq!(o.calls["K3IT"], 4);
    assert!(o.contact_needed && o.threshold == Some(2));
    assert_eq!((status(&u).free_call.as_deref(), status(&u).free_cap), (Some("K3IT"), Some(1)), "an amount of its own");
    let checks = s.server.seen("check");
    assert_eq!(checks.len(), 2);
    assert!(checks[1].at - checks[0].at >= Duration::from_millis(950), "waited for Retry-After");
    let assess: serde_json::Value = serde_json::from_slice(&s.server.seen("assess")[0].body).unwrap();
    assert_eq!((assess["missing"].as_u64(), &assess["calls"]), (Some(4), &json!({ "k3it": 4 })));
    assert_eq!(assess["oldest"], 1764411010);
    assert!(
        u.contact_link().unwrap().starts_with("mailto:author@example.test?subject=Backfill%20code&body=Hello%2C%0D%0A")
    );
    assert!(s.server.seen("put").is_empty(), "nothing is queued until the user says so");

    // A backfill code for these QSOs covers them.
    u.connect("QSO-BACK-FILL-0001", false).unwrap();
    until("the code", || status(&u).older.covered > 0);
    let o = status(&u).older;
    assert_eq!((o.covered, o.over), (4, Some(0)), "{o:?}");

    // Looking again reads nothing new from the site.
    u.start_scan(false).unwrap();
    until("the second scan", || !status(&u).older.scanning);
    assert_eq!(s.server.seen("check").len(), 2, "answers are remembered");
    assert_eq!(status(&u).older.missing, 4);

    assert_eq!(u.queue_older().unwrap(), 4);
    until("the uploads", || older.iter().all(|p| done(&u, p)));
    assert!(!done(&u, &on_site));
    u.start_scan(true).unwrap();
    until("the last scan", || !status(&u).older.scanning);
    assert_eq!(status(&u).older.missing, 0);
    u.stop();
}

#[test]
fn a_job_queued_before_md5_goes_out_with_the_md5_of_the_file() {
    use qsorder::upload::{client, names, queue::Queue};
    let s = Station::new("legacy");
    let clip = s.clip("UT0UM");
    {
        // As a job from a build that kept a SHA-256 reads now: without an MD5.
        let file = s.dir.join(format!("upload-queue{}.redb", client::suffix(&s.server.url)));
        let q = Queue::open(&file, Duration::ZERO).unwrap();
        let size = std::fs::metadata(&clip).unwrap().len();
        q.add(clip.clone(), names::site_name(&clip).unwrap(), String::new(), size, true, chrono::Utc::now()).unwrap();
    }
    let u = s.uploader();
    until("the upload", || done(&u, &clip));
    let puts = s.server.seen("put");
    assert_eq!(puts.len(), 1, "sent once, not queued again as a changed file");
    assert_eq!(puts[0].headers["x-content-md5"], puts[0].body_md5);
    u.stop();
}
