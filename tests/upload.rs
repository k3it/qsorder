//! The uploader against a fake upload server: what it sends, and what it does with each answer.

mod support;

use qsorder::{
    config::Config,
    engine::{ClipNews, Engine},
    ring::Ring,
    upload::{
        Blocked, Light, Options, Status, Timing, Uploader,
        backfill::OlderView,
        queue::{Content, Queue, Scanned, Site, State},
        tell_changed,
    },
};
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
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
        self.uploader_timed(streams, |_| {})
    }

    fn uploader_timed(&self, streams: Option<usize>, change: impl Fn(&mut Timing)) -> Arc<Uploader> {
        let mut timing = Timing {
            backoff: vec![Duration::from_millis(50), Duration::from_millis(100)],
            file_backoff: vec![Duration::from_millis(50), Duration::from_millis(100), Duration::from_millis(200)],
            idle: Duration::from_millis(20),
            blocked_check: Duration::from_millis(100),
            purchase_every: Duration::from_millis(50),
            purchase_for: Duration::from_secs(1),
            switch_jitter: Duration::from_millis(50),
            live_for: Duration::from_secs(1),
            check_every: Duration::ZERO,
            ..Timing::default()
        };
        change(&mut timing);
        let opts = Options { server: self.server.url.clone(), timing, streams, ..Options::default() };
        Uploader::spawn(Arc::clone(&self.engine), &self.dir.join("config.json"), opts).unwrap()
    }

    /// A QSO clip with contents of its own.
    fn clip(&self, call: &str) -> PathBuf {
        let p = self.dir.join("TEST_2026").join(format!("{call}_de_K3IT_TEST_CW_20261215_101010Z_14MHz.mp3"));
        std::fs::write(&p, clip_body(call)).unwrap();
        p
    }
}

impl Drop for Station {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

/// A frame that is cut off, as at the end of an MP3 file.
fn mp3(text: &str) -> Vec<u8> {
    [&b"\xff\xfb\x90\x64"[..], text.as_bytes()].concat()
}

/// Whole frames, 3 kB.
fn clip_body(call: &str) -> Vec<u8> {
    mp3(call).into_iter().chain(call.bytes().cycle()).take(417).collect::<Vec<u8>>().repeat(7)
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
fn one_file_that_always_fails_does_not_hold_up_the_others() {
    let s = Station::new("bad-file");
    s.server.state().broken = Some("bad".into());
    let long = Duration::from_secs(3); // much longer than four uploads take on a slow disk
    let u = s.uploader_timed(Some(1), |t| {
        t.file_backoff = vec![Duration::from_millis(50), Duration::from_millis(50), long];
        t.backoff = vec![long];
    });
    let bad = s.clip("BAD");
    u.enqueue(&bad, true);
    until("the third failure", || s.server.seen("put").len() == 3);
    until("the wait", || status(&u).rest_secs.is_some());
    assert!(status(&u).state.starts_with("1 queued, trying again in "), "{}", status(&u).state);
    let more = ["A1", "B2", "C3", "D4"].map(|c| s.clip(c));
    let start = Instant::now();
    for c in &more {
        u.enqueue(c, true);
    }
    until("the others", || more.iter().all(|c| done(&u, c)));
    assert!(start.elapsed() < long / 2, "they wait for nothing: {:?}", start.elapsed());
    assert_eq!(u.state_of(&bad), Some(State::Pending));
    assert_eq!((s.log_has("offline"), s.log_has("BAD_de_K3IT")), (0, 2), "told at first and when it goes on");
    s.server.state().broken = None;
    until("the bad one", || done(&u, &bad));
    assert_eq!(status(&u).state, "All uploaded");
    u.stop();
}

#[test]
fn when_every_upload_fails_all_of_them_wait() {
    let s = Station::new("all-fail");
    s.server.state().broken = Some("_de_".into());
    let u = s.uploader_timed(Some(4), |t| {
        t.backoff = vec![Duration::from_millis(400)];
        // Long enough that, on a slow disk, the first files are not due again before a third one fails.
        t.file_backoff = vec![Duration::from_secs(1)];
    });
    let clips: Vec<PathBuf> = (0..10).map(|n| s.clip(&format!("A{n}"))).collect();
    u.backfill(&s.dir.join("TEST_2026")).unwrap();
    until("the wait", || status(&u).retry_secs.is_some());
    assert!(status(&u).state.starts_with("The site takes no uploads now, retrying in "));
    until("three more tries", || s.server.seen("put").len() >= 6);
    let at: Vec<Instant> = s.server.seen("put").iter().map(|p| p.at).collect();
    assert!(at[5] - at[4] >= Duration::from_millis(300), "one at a time: {:?}", at[5] - at[4]);
    s.server.state().broken = None;
    until("the uploads", || clips.iter().all(|c| done(&u, c)));
    assert_eq!((s.log_has("all uploads fail (HTTP 500 internal)"), s.log_has("uploads work again")), (1, 1));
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
    assert!(!status(&u).left.unwrap().qrz);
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
fn the_site_can_ask_to_confirm_the_call_instead() {
    let s = Station::new("confirm");
    let left = json!({ "error": "no-credits", "left": { "call": "k3it-p", "free": 0, "paid": 0, "qrz": true } });
    s.server.state().me = me(true, unix_now() - 10, json!({ "k3it-p": 0 }), serde_json::Value::Null);
    s.server.script("put", [Answer::new(402, left)]);
    let u = s.uploader();
    let clip = s.clip("UT0UM");
    u.enqueue(&clip, true);
    until("the block", || status(&u).blocked == Some(Blocked::NoCredits));
    assert_eq!(status(&u).state, "Out of uploads: confirm K3IT/P on QRZ.com for more");
    s.server.state().me = me(true, unix_now() - 10, json!({ "k3it-p": 20000 }), serde_json::Value::Null);
    until("the upload after confirming", || done(&u, &clip));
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
        std::fs::write(audio.join(name), b"\xff\xfb\x90\x64 never sent").unwrap();
    }
    let bad = s.dir.join("TEST_2026").join("OK1ABC_de_K3IT_MY+CONTEST_CW_20261215_101010Z_14MHz.mp3");
    std::fs::write(&bad, b"\xff\xfb\x90\x64 a plus in the name").unwrap();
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
fn a_backfill_asked_for_at_start_waits_for_the_first_search() {
    let s = Station::new("backfill-start");
    s.write("CQWW_2025", &clip_name("FOUND"), b"\xff\xfb\x90\x64 in the output folder");
    let old = s.clip("OLD");
    s.server.script("check", [Answer::error(429, "rate-limited").header("Retry-After", "1")]);
    let u = s.uploader();
    until("the search at start", || status(&u).older.scanning);
    u.start_backfill(s.dir.join("TEST_2026")).unwrap();
    until("the older one", || done(&u, &old));
    assert_eq!(status(&u).older.missing, 1, "the search at start came to its end");
    assert_eq!(s.server.seen("put").len(), 1, "only what was asked for is sent");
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

    s.server.state().hold = true;
    let old: Vec<PathBuf> = ["OLD1", "OLD2", "OLD3"].iter().map(|c| s.clip(c)).collect();
    u.backfill(&s.dir.join("TEST_2026")).unwrap();
    until("the first upload", || s.server.state().held == 1);
    let live = s.clip("LIVE");
    u.enqueue(&live, true);
    s.server.state().hold = false;
    until("everything", || old.iter().chain([&live]).all(|p| done(&u, p)));
    let order: Vec<String> = s.server.seen("put").iter().map(|p| p.path[15..19].to_owned()).collect();
    assert_eq!(order.iter().position(|n| n == "live"), Some(1), "the live clip overtakes the backlog: {order:?}");
    u.stop();
}

#[test]
fn older_recordings_wait_while_qsos_are_logged() {
    let s = Station::new("contest");
    let quiet = Duration::from_secs(2); // long enough to see the wait on a slow machine
    let u = s.uploader_timed(Some(4), |t| t.contest = quiet);
    until("the scan at start", || status(&u).older.done);
    log_qso(&s);
    let start = Instant::now();
    let old = s.clip("OLD");
    u.backfill(&s.dir.join("TEST_2026")).unwrap();
    let live = s.clip("LIVE");
    u.enqueue(&live, true);
    until("the live clip", || done(&u, &live));
    assert_eq!(u.state_of(&old), Some(State::Pending));
    until("the wait", || status(&u).state == "1 queued, older recordings wait while QSOs are logged");
    assert!(status(&u).older_wait);
    until("the older one", || done(&u, &old));
    assert!(start.elapsed() >= quiet, "{:?}", start.elapsed());
    assert!(!status(&u).older_wait);
    u.stop();
}

#[test]
fn a_scan_pauses_while_qsos_are_logged() {
    let s = Station::new("scan-pause");
    let quiet = Duration::from_millis(700);
    s.write("CQWW_2025", &clip_name("OLD"), b"\xff\xfb\x90\x64 an older one");
    // The site lets it wait a second, and QSOs are logged meanwhile.
    s.server.script("check", [Answer::error(429, "rate-limited").header("retry-after", "1")]);
    let u = s.uploader_timed(Some(4), |t| t.contest = quiet * 2);
    until("the first question", || s.server.seen("check").len() == 1);
    log_qso(&s);
    let start = Instant::now();
    until("the pause", || status(&u).older.waiting);
    until("the end", || status(&u).older.done);
    assert!(start.elapsed() >= quiet * 2, "{:?}", start.elapsed());
    let o = status(&u).older;
    assert_eq!((o.missing, o.waiting, o.scanning), (1, false, false));
    u.stop();
}

#[test]
fn the_backlog_goes_out_on_several_streams_unless_capped() {
    let s = Station::new("streams");
    let delay = Duration::from_secs(1); // half of it is for a slow machine to start four
    s.server.state().put_delay = delay;
    let u = s.uploader_with(Some(4));
    let clips: Vec<PathBuf> = ["A1", "B2", "C3", "D4", "E5", "F6", "G7", "H8"].iter().map(|c| s.clip(c)).collect();
    u.backfill(&s.dir.join("TEST_2026")).unwrap();
    until("the backlog", || clips.iter().all(|c| done(&u, c)));
    let at: Vec<Instant> = s.server.seen("put").iter().map(|p| p.at).collect();
    assert_eq!(at.len(), 8, "each clip once");
    assert!(at[2] - at[0] >= delay - Duration::from_millis(20), "two at first: {:?}", at[2] - at[0]);
    assert!(at[5] - at[2] < delay / 2, "then four: {:?}", at[5] - at[2]);
    assert!(at[6] - at[2] >= delay - Duration::from_millis(20), "never more than four");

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
fn an_upload_that_takes_too_long_is_sent_again() {
    let s = Station::new("slow");
    // The clips have 3 kB: 0.75 s for sending, and 0.1 s for the answer.
    s.server.state().put_delay = Duration::from_millis(1500);
    let u = s.uploader_timed(Some(4), |t| t.answer = Duration::from_millis(100));
    let clips = ["A1", "B2", "C3"].map(|c| s.clip(c));
    u.backfill(&s.dir.join("TEST_2026")).unwrap();
    until("the timeouts", || s.server.seen("put").len() == 2);
    assert!(s.log_has("the upload took too long") > 0);
    // The line is quick again.
    s.server.state().put_delay = Duration::from_millis(100);
    until("the uploads", || clips.iter().all(|c| done(&u, c)));
    assert_eq!(s.server.files().len(), 3);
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
        std::fs::write(&p, mp3(call)).unwrap();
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
    use qsorder::upload::{client, names};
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

const MP3: &[u8] = b"\xff\xfb\x90\x64 a bare frame sync";
const WAV: &[u8] = b"RIFF\x24\0\0\0WAVEfmt \x04\0\0\0monodata\0\0\0\0";

/// Logs a QSO, as N1MM does. (There is no audio, so it leaves no clip.)
fn log_qso(s: &Station) {
    let now = chrono::Utc::now();
    let time = now.format("%Y-%m-%d %H:%M:%S").to_string();
    let packet = include_str!("udp-test-packet.xml").replace("2016-04-15 02:47:45", &time);
    s.engine.on_packet(packet.as_bytes(), now);
}

/// Gives a clip the name (and new tags) that its QSO has after a correction in the log.
fn correct(u: &Uploader, from: &Path, call: &str) -> PathBuf {
    let name = from.file_name().unwrap().to_string_lossy().into_owned();
    let to = from.with_file_name(format!("{call}{}", &name[name.find('_').unwrap()..]));
    let mut body = std::fs::read(from).unwrap();
    body.extend(call.bytes());
    std::fs::write(&to, body).unwrap();
    std::fs::remove_file(from).unwrap();
    u.on_clip(ClipNews::Renamed { from, to: &to });
    to
}

#[test]
fn corrections_in_the_log_reach_the_site() {
    let s = Station::new("corrected");
    let u = s.uploader_with(Some(1));
    let sent = s.clip("W1AW");
    u.enqueue(&sent, true);
    until("the upload", || done(&u, &sent));

    // One more is on its way, and one waits.
    s.server.state().hold = true;
    let (going, waiting) = (s.clip("G3AAA"), s.clip("OK1ABC"));
    u.enqueue(&going, true);
    until("the next upload", || s.server.state().held == 1);
    u.enqueue(&waiting, true);
    let fixed = [correct(&u, &sent, "W1AX"), correct(&u, &going, "G3AAB"), correct(&u, &waiting, "OK1ABD")];
    s.server.state().hold = false;
    until("the new names", || fixed.iter().all(|c| done(&u, c)));
    let name = |call: &str| format!("{call}_de_k3it_test_cw_20261215_101010z_14mhz.mp3");
    until("the old ones are gone", || s.server.files() == ["g3aab", "ok1abd", "w1ax"].map(name));
    let puts: Vec<String> = s.server.seen("put").iter().map(|p| p.path["/v1/recordings/".len()..].into()).collect();
    assert!(!puts.contains(&name("ok1abc")), "it never went under its old name: {puts:?}");
    let old = puts.iter().filter(|p| [name("w1aw"), name("g3aaa")].contains(p)).count();
    assert_eq!((puts.len(), old), (5, 2), "{puts:?}");
    until("both answers", || s.log_has("removed from the site, it was corrected") == 2);
    assert_eq!(s.server.seen("delete").len(), 2);
    assert_eq!((status(&u).shared, status(&u).queued, status(&u).rejected), (3, 0, 0));
    assert_eq!(s.log_has("the file is gone"), 0);

    // And back again.
    let sent = correct(&u, &fixed[0], "W1AW");
    until("the first name", || done(&u, &sent));
    until("the other is gone", || s.server.files() == ["g3aab", "ok1abd", "w1aw"].map(name));
    u.stop();
}

#[test]
fn the_old_name_stays_on_the_site_until_the_new_one_is_there() {
    let s = Station::new("corrected-order");
    let u = s.uploader();
    let sent: Vec<PathBuf> = (0..25).map(|n| s.clip(&format!("OLD{n}"))).collect();
    for c in &sent {
        u.enqueue(c, true);
    }
    until("the uploads", || sent.iter().all(|c| done(&u, c)));

    // No uploads left: what is there stays.
    s.server.state().me = me(true, unix_now() - 10, json!({ "k3it": 0 }), serde_json::Value::Null);
    let left = json!({ "error": "no-credits", "left": { "call": "k3it", "free": 0, "paid": 0 } });
    s.server.script("put", (0..4).map(|_| Answer::new(402, left.clone())));
    let fixed: Vec<PathBuf> = (0..25).map(|n| correct(&u, &sent[n], &format!("NEW{n}"))).collect();
    until("the block", || status(&u).blocked == Some(Blocked::NoCredits));
    thread::sleep(Duration::from_millis(300));
    let have = |what: &str| s.server.files().iter().filter(|f| f.starts_with(what)).count();
    assert_eq!((have("old"), have("new")), (25, 0));
    assert_eq!(status(&u).queued, 25);

    s.server.state().me = me(true, unix_now() - 10, json!({ "k3it": 0 }), json!({ "paid": 100, "packs": [] }));
    until("the new names", || fixed.iter().all(|c| done(&u, c)));
    until("the old ones are gone", || have("old") == 0);
    assert_eq!((have("new"), status(&u).shared), (25, 25));
    let at =
        |route: &str, name: &str| s.server.seen(route).iter().filter(|r| r.path.contains(name)).map(|r| r.at).max();
    for n in 0..25 {
        assert!(at("delete", &format!("old{n}_")) > at("put", &format!("new{n}_")), "{n}");
    }
    u.stop();
}

#[test]
fn a_name_that_cannot_be_removed_holds_up_nothing() {
    let s = Station::new("corrected-late");
    let u = s.uploader();
    let sent = s.clip("W1AW");
    u.enqueue(&sent, true);
    until("the upload", || done(&u, &sent));
    s.server.script("delete", (0..4).map(|_| Answer::error(500, "internal")));
    let fixed = correct(&u, &sent, "W1AX");
    let more = ["A1", "B2", "C3"].map(|c| s.clip(c));
    for c in &more {
        u.enqueue(c, true);
    }
    until("the uploads", || more.iter().chain([&fixed]).all(|c| done(&u, c)));
    assert_eq!((status(&u).retry_secs, s.log_has("offline"), s.log_has("fail")), (None, 0, 0));
    until("the fifth try", || s.server.files().len() == 4);
    assert_eq!(s.server.seen("delete").len(), 5);

    // One that the site does not have, or that another station sent, is left alone.
    let gone = correct(&u, &fixed, "W1AY");
    s.server.state().files.remove("w1ax_de_k3it_test_cw_20261215_101010z_14mhz.mp3");
    until("the upload", || done(&u, &gone));
    until("the question", || s.server.seen("delete").len() == 6);
    thread::sleep(Duration::from_millis(300));
    assert_eq!(s.server.seen("delete").len(), 6, "asked once");
    u.stop();
}

#[test]
fn corrections_queue_nothing_that_was_not_queued() {
    let s = Station::new("corrected-off");
    let set = |upload: bool| {
        let cfg = Config { upload, ..s.engine.cfg() };
        s.engine.set_cfg(cfg);
    };
    set(false);
    let u = s.uploader();
    let clip = s.write("CQWW_2025", &clip_name("W1AW"), b"\xff\xfb\x90\x64 recorded with uploads off");
    u.on_clip(ClipNews::Saved { path: &clip, silent: false });
    let silent = s.write("CQWW_2025", &clip_name("SILENT"), b"\xff\xfb\x90\x64 silent");
    u.on_clip(ClipNews::Saved { path: &silent, silent: true });
    set(true);
    let o = scan(&u, false);
    assert_eq!((o.missing, s.asked()), (1, vec![clip_name("W1AW").to_lowercase()]));
    let clip = correct(&u, &clip, "W1AX");
    correct(&u, &silent, "SILENCE");
    thread::sleep(Duration::from_millis(200));
    assert_eq!(status(&u).queued, 0);
    assert!(s.server.seen("put").is_empty() && s.server.seen("delete").is_empty());

    // What the search found is uploaded under its new name.
    u.queue_older().unwrap();
    until("the upload", || done(&u, &clip));
    assert_eq!(s.server.files(), [clip_name("W1AX").to_lowercase()]);
    assert_eq!(scan(&u, false).missing, 0, "the silent one is still known as silent");
    u.stop();
}

/// Files named like QSO clips that hold no usable audio.
const DAMAGED: [(&str, &[u8]); 4] = [
    ("EMPTY_de_K3IT_CQWW_CW_20251129_101010Z_14MHz.mp3", b""),
    ("ZEROS_de_K3IT_CQWW_CW_20251129_101010Z_14MHz.mp3", &[0; 3000]),
    ("TEXT_de_K3IT_CQWW_CW_20251129_101010Z_14MHz.mp3", b"just some text, renamed"),
    ("WAVE_de_K3IT_CQWW_CW_20251129_101010Z_14MHz.mp3", WAV),
];

fn clip_name(call: &str) -> String {
    format!("{call}_de_K3IT_CQWW_CW_20251129_101010Z_14MHz.mp3")
}

impl Station {
    /// Writes a file into a subfolder of the output folder.
    fn write(&self, sub: &str, name: &str, body: &[u8]) -> PathBuf {
        let dir = self.dir.join("rec").join(sub);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(name), body).unwrap();
        dir.join(name)
    }

    /// The queue database, for while no uploader is running.
    fn queue(&self) -> Queue {
        let file = self.dir.join(format!("upload-queue-{}.redb", host(&self.server.url)));
        Queue::open(&file, Duration::from_secs(5)).unwrap()
    }

    fn log_has(&self, text: &str) -> usize {
        self.engine.events_since(0).iter().filter(|e| e.text.contains(text)).count()
    }

    /// The names in all requests that asked the site what it has.
    fn asked(&self) -> Vec<String> {
        let mut names = vec![];
        for c in self.server.seen("check") {
            let v: serde_json::Value = serde_json::from_slice(&c.body).unwrap();
            names.extend(v["items"].as_array().unwrap().iter().map(|i| i["basename"].as_str().unwrap().to_owned()));
        }
        names
    }
}

/// Looks through the folders once more and returns what was found.
fn scan(u: &Arc<Uploader>, recheck: bool) -> OlderView {
    until("a free scanner", || u.start_scan(recheck).is_ok());
    until("the scan", || !status(u).older.scanning);
    let o = status(u).older;
    assert_eq!(o.error, None);
    o
}

fn mtime(p: &Path) -> SystemTime {
    std::fs::metadata(p).unwrap().modified().unwrap()
}

/// Rewrites a file and sets its modification time.
fn rewrite(p: &Path, body: &[u8], modified: SystemTime) {
    std::fs::write(p, body).unwrap();
    std::fs::File::options().write(true).open(p).unwrap().set_modified(modified).unwrap();
}

#[test]
fn damaged_files_are_not_counted_asked_about_or_queued() {
    let s = Station::new("damaged");
    for (name, body) in DAMAGED {
        s.write("CQWW_2025", name, body);
    }
    s.write("CQWW_2025", &clip_name("TAGGED"), b"ID3\x03\0\0\0\0\0\x05a tag\xff\xfb\x90\x64 and a frame");
    s.write("CQWW_2025", &clip_name("SYNC"), MP3);
    s.write("CQWW_2025", &clip_name("RIFF").replace(".mp3", ".wav"), WAV);
    let u = s.uploader();
    let o = scan(&u, false);
    assert_eq!((o.missing, o.damaged), (3, 4), "{o:?}");
    let mut asked = s.asked();
    asked.sort();
    asked.dedup();
    let calls: Vec<&str> = asked.iter().map(|n| n.split('_').next().unwrap()).collect();
    assert_eq!(calls, ["riff", "sync", "tagged"]);
    assert!(s.log_has("4 files skipped: empty or damaged") >= 1);
    assert_eq!(s.log_has("EMPTY_de"), 0, "one line per scan, not per file");

    let sum = u.backfill(&s.dir.join("rec")).unwrap();
    assert_eq!((sum.queued, sum.damaged, sum.skipped_name, sum.skipped_other), (3, 4, 0, 0), "{sum}");
    assert!(sum.to_string().ends_with(", 4 skipped (empty or damaged)"), "{sum}");
    until("the uploads", || status(&u).shared == 3);
    assert_eq!(s.server.seen("put").len(), 3);
    assert_eq!(status(&u).rejected, 0);
    u.stop();
}

#[test]
fn an_empty_copy_does_not_hide_a_good_one() {
    let s = Station::new("copies");
    let name = clip_name("UT0UM");
    // One copy sorts before the good one, the other after it.
    s.write("A_2025", &name, b"");
    let good = s.write("B_2025", &name, b"\xff\xfb\x90\x64 good");
    s.write("C_2025", &name, b"");
    let u = s.uploader();
    let o = scan(&u, false);
    assert_eq!((o.missing, o.damaged), (1, 2), "{o:?}");
    assert_eq!(u.queue_older().unwrap(), 1);
    until("the upload", || done(&u, &good));
    let o = scan(&u, true);
    assert_eq!((o.missing, o.damaged), (0, 2), "{o:?}");
    assert_eq!(s.server.seen("put").len(), 1);
    u.stop();
}

#[test]
fn unchanged_damaged_files_are_read_once_and_repaired_ones_picked_up() {
    let s = Station::new("repair");
    let bad = s.write("CQWW_2025", &clip_name("TEXT"), b"not audio");
    let empty = s.write("CQWW_2025", &clip_name("EMPTY"), b"");
    let u = s.uploader();
    assert_eq!(scan(&u, false).damaged, 2);
    // Good contents at the same size and time: seen only if the file were read again.
    let at = mtime(&bad);
    rewrite(&bad, b"\xff\xfb\x90\x64audio", at);
    let o = scan(&u, true);
    assert_eq!((o.missing, o.damaged), (0, 2), "not read again: {o:?}");
    rewrite(&bad, b"\xff\xfb\x90\x64audio", at + Duration::from_secs(5));
    rewrite(&empty, b"\xff\xfb\x90\x64 repaired", at);
    let o = scan(&u, false);
    assert_eq!((o.missing, o.damaged), (2, 0), "{o:?}");
    assert_eq!(u.queue_older().unwrap(), 2);
    until("the uploads", || done(&u, &bad) && done(&u, &empty));
    u.stop();
}

#[test]
fn answers_saved_by_older_versions_are_checked_once() {
    let s = Station::new("old-cache");
    let now = chrono::Utc::now().timestamp_millis();
    let good = s.write("CQWW_2025", &clip_name("GOOD"), b"\xff\xfb\x90\x64 good");
    let bad = s.write("CQWW_2025", &clip_name("TEXT"), b"not audio");
    // The site's answer about an empty copy was applied to this one too.
    let hidden = s.write("CQWW_2025", &clip_name("HIDDEN"), b"\xff\xfb\x90\x64 hidden");
    let md5 = "0123456789abcdef0123456789abcdef"; // not the real one: shows whether a file is hashed again
    let old = |p: &Path, site| {
        let meta = std::fs::metadata(p).unwrap();
        let modified = mtime(p).duration_since(UNIX_EPOCH).unwrap().as_millis() as i64;
        let s =
            Scanned { size: meta.len(), modified, md5: md5.into(), site: Some(site), checked_at: now, content: None };
        (p.to_owned(), s)
    };
    s.queue()
        .save_scanned(&[old(&good, Site::Missing), old(&bad, Site::Missing), old(&hidden, Site::Invalid)])
        .unwrap();
    let u = s.uploader();
    until("the first scan", || status(&u).older.done);
    let o = status(&u).older;
    assert_eq!((o.missing, o.damaged), (2, 1), "{o:?}");
    assert_eq!(s.asked(), [clip_name("HIDDEN").to_lowercase()], "a recent answer is still good");
    u.stop();
    drop(u);
    let q = s.queue();
    let of = |p: &Path| q.scanned(p).map(|s| (s.md5, s.site, s.content)).unwrap();
    assert_eq!(of(&good), (md5.into(), Some(Site::Missing), Some(Content::Good)));
    assert_eq!(of(&bad), (md5.into(), Some(Site::Invalid), Some(Content::Damaged)));
}

#[cfg(unix)]
#[test]
fn an_unreadable_file_is_tried_again() {
    let s = Station::new("unreadable");
    // A link to a folder: opening it works, reading it is an error.
    std::fs::create_dir_all(s.dir.join("rec")).unwrap();
    let p = s.dir.join("rec").join(clip_name("UT0UM"));
    std::os::unix::fs::symlink(&s.dir, &p).unwrap();
    let u = s.uploader();
    let o = scan(&u, false);
    assert_eq!((o.missing, o.damaged), (0, 0), "not called damaged: {o:?}");
    u.stop();
    drop(u);
    assert_eq!(s.queue().scanned(&p), None, "not remembered");
}

#[test]
fn files_refused_for_their_content_are_not_counted_again() {
    let s = Station::new("refused");
    let u = s.uploader_with(Some(1));
    until("the scan at start", || status(&u).older.done);
    for (i, code) in ["bad-magic", "ext-magic-mismatch", "too-small", "too-large"].into_iter().enumerate() {
        let clip = s.write("CQWW_2025", &clip_name(&format!("BAD{i}")), &mp3(&i.to_string()));
        s.server.script("put", [Answer::error(if code == "too-large" { 413 } else { 400 }, code)]);
        u.enqueue(&clip, true);
        until("the refusal", || u.state_of(&clip) == Some(State::Rejected));
    }
    let o = scan(&u, true);
    assert_eq!((o.missing, o.damaged), (0, 3), "too long is not damaged: {o:?}");
    assert!(s.asked().is_empty());

    // Other refusals say nothing about the contents.
    let clip = s.write("CQWW_2025", &clip_name("OTHER"), b"\xff\xfb\x90\x64 other");
    s.server.script("put", [Answer::error(400, "not-a-qso")]);
    u.enqueue(&clip, true);
    until("the refusal", || u.state_of(&clip) == Some(State::Rejected));
    assert_eq!(scan(&u, true).missing, 1);
    u.stop();
}

#[test]
fn a_file_missing_for_a_while_is_counted_again() {
    let s = Station::new("gone");
    let clip = s.write("CQWW_2025", &clip_name("UT0UM"), b"\xff\xfb\x90\x64 on a network drive");
    let u = s.uploader();
    assert_eq!(scan(&u, false).missing, 1);
    let away = s.dir.join("away");
    std::fs::rename(&clip, &away).unwrap();
    assert_eq!(u.queue_older().unwrap(), 1);
    until("the rejection", || u.state_of(&clip) == Some(State::Rejected));
    std::fs::rename(&away, &clip).unwrap();
    assert_eq!(scan(&u, false).missing, 1);
    assert_eq!(u.queue_older().unwrap(), 1, "queued again, though unchanged");
    until("the upload", || done(&u, &clip));
    assert_eq!(scan(&u, true).missing, 0);
    u.stop();
}

#[test]
fn damaged_live_clips_are_not_queued() {
    let s = Station::new("live-damaged");
    let u = s.uploader();
    for (name, body) in DAMAGED {
        let p = s.write("CQWW_2025", name, body);
        u.enqueue(&p, true);
        assert_eq!(u.state_of(&p), None, "{name}");
        assert_eq!(s.log_has(&format!("{name} not uploaded: empty or not a real MP3/WAV file")), 1);
    }
    u.stop();
}

#[test]
fn silent_clips_are_not_uploaded() {
    let s = Station::new("silent");
    let u = s.uploader();
    until("the scan at start", || status(&u).older.done);
    let saved = |call: &str, silent| {
        let path = s.write("CQWW_2025", &clip_name(call), &mp3(call));
        u.on_clip(ClipNews::Saved { path: &path, silent });
        path
    };
    let quiet = saved("QUIET", true);
    let good = saved("GOOD", false);
    until("the other one", || done(&u, &good));
    assert_eq!((u.state_of(&quiet), s.log_has("QUIET_de_K3IT")), (None, 1), "told once");

    // Nor later, as an older recording, also if uploads were off then.
    let mut cfg = s.engine.cfg();
    cfg.upload = false;
    s.engine.set_cfg(cfg.clone());
    saved("HUSH", true);
    assert_eq!(s.log_has("HUSH_de_K3IT"), 0);
    cfg.upload = true;
    s.engine.set_cfg(cfg);
    assert_eq!(scan(&u, true).missing, 0);
    let sum = u.backfill(&s.dir.join("rec")).unwrap();
    assert_eq!((sum.queued, sum.present, sum.silent), (0, 1, 2), "{sum}");
    assert_eq!(s.server.seen("put").len(), 1);
    u.stop();
}

#[test]
fn a_damaged_file_queued_by_an_older_version_is_not_sent() {
    let s = Station::new("old-queue");
    let clip = s.write("CQWW_2025", &clip_name("EMPTY"), b"");
    // Good when it was queued, damaged since.
    let since = s.write("CQWW_2025", &clip_name("SINCE"), b"\xff\xfb\x90\x64 good");
    {
        let q = s.queue();
        assert!(q.enqueue(&clip, false).unwrap() && q.enqueue(&since, true).unwrap());
    }
    std::fs::write(&since, b"zeroed").unwrap();
    let u = s.uploader();
    until("the rejections", || [&clip, &since].iter().all(|p| u.state_of(p) == Some(State::Rejected)));
    let o = scan(&u, true);
    assert_eq!((o.missing, o.damaged), (0, 2), "{o:?}");
    assert_eq!((status(&u).queued, status(&u).rejected), (0, 2));
    assert!(s.server.seen("put").is_empty());
    // Put back as it was: a new job.
    std::fs::write(&since, b"\xff\xfb\x90\x64 good").unwrap();
    u.enqueue(&since, true);
    until("the upload", || done(&u, &since));
    u.stop();
}

#[test]
fn a_refusal_during_a_scan_is_kept() {
    let s = Station::new("refused-during-scan");
    let clip = s.write("CQWW_2025", &clip_name("UT0UM"), b"\xff\xfb\x90\x64 refused");
    // The scan at start has read the file and waits for the site's answer.
    s.server.script("check", [Answer::error(429, "rate-limited").header("Retry-After", "1")]);
    s.server.script("put", [Answer::error(400, "bad-magic")]);
    let u = s.uploader();
    until("the question", || !s.server.seen("check").is_empty());
    u.enqueue(&clip, true);
    until("the refusal", || u.state_of(&clip) == Some(State::Rejected));
    assert!(status(&u).older.scanning, "refused before the scan ended");
    until("the scan", || status(&u).older.done);
    for o in [status(&u).older, scan(&u, true)] {
        assert_eq!((o.missing, o.damaged), (0, 1), "{o:?}");
    }
    u.stop();
}

#[test]
fn a_file_garbled_on_the_way_can_be_queued_again() {
    let s = Station::new("garbled");
    let clip = s.write("CQWW_2025", &clip_name("UT0UM"), b"\xff\xfb\x90\x64 garbled");
    s.server.script("put", (0..3).map(|_| Answer::error(400, "hash-mismatch")));
    let u = s.uploader();
    assert_eq!(scan(&u, false).missing, 1);
    assert_eq!(u.queue_older().unwrap(), 1);
    until("the third mismatch", || u.state_of(&clip) == Some(State::Rejected));
    assert_eq!(scan(&u, false).missing, 1);
    // The same when this PC had too many callsigns: the site may take more later.
    s.server.script("put", [Answer::error(400, "too-many-calls")]);
    assert_eq!(u.queue_older().unwrap(), 1);
    until("the refusal", || u.state_of(&clip) == Some(State::Rejected));
    assert_eq!(scan(&u, false).missing, 1);
    assert_eq!(u.queue_older().unwrap(), 1);
    until("the upload", || done(&u, &clip));
    u.stop();
}

#[test]
fn a_decimal_comma_in_the_band_goes_out_as_it_is() {
    let s = Station::new("comma");
    // An older recording, and one the site has already.
    let old =
        s.write("CQWWSSB_2016", "UY5AR_de_LY4OO_CQWWSSB_LSB_20161030_044115Z_3,5MHz.mp3", b"\xff\xfb\x90\x64 old");
    let have =
        s.write("CQWWSSB_2016", "UT0UM_de_LY4OO_CQWWSSB_LSB_20161030_044215Z_1,8MHz.mp3", b"\xff\xfb\x90\x64 have");
    let md5 = qsorder::upload::queue::md5_file(&have).unwrap().0;
    s.server.state().files.insert("ut0um_de_ly4oo_cqwwssb_lsb_20161030_044215z_1,8mhz.mp3".into(), md5);
    let u = s.uploader();
    let o = scan(&u, false);
    assert_eq!((o.missing, o.calls["LY4OO"]), (1, 1), "{o:?}");
    assert_eq!(u.queue_older().unwrap(), 1);
    until("the older one", || done(&u, &old));
    let live = s.write("CQWW_2025", "UT0UM_de_LY4OO_CQWW_CW_20251129_101010Z_1,8MHz.mp3", b"\xff\xfb\x90\x64 live");
    u.enqueue(&live, true);
    until("the live one", || done(&u, &live));
    let sent: Vec<String> = s.server.seen("put").into_iter().map(|p| p.path.replace("%2C", ",")).collect();
    assert_eq!(
        sent,
        [
            "/v1/recordings/uy5ar_de_ly4oo_cqwwssb_lsb_20161030_044115z_3,5mhz.mp3",
            "/v1/recordings/ut0um_de_ly4oo_cqww_cw_20251129_101010z_1,8mhz.mp3"
        ]
    );
    u.stop();
}

#[test]
fn spaces_and_apostrophes_in_the_contest_go_out_as_they_are() {
    let s = Station::new("spaces");
    // An older recording, and one the site has already.
    let old = s.write(
        "Kubok ''Ataman''_2017",
        "D1WA_de_R9CD_Kubok ''Ataman''_CW_20170317_193559Z_3.516848MHz.mp3",
        b"\xff\xfb\x90\x64 old",
    );
    let have =
        s.write("AFRICA DX_2016", "7R7W_de_PD8DX_AFRICA DX_USB_20160917_184344Z_14MHz.mp3", b"\xff\xfb\x90\x64 have");
    let md5 = qsorder::upload::queue::md5_file(&have).unwrap().0;
    s.server.state().files.insert("7r7w_de_pd8dx_africa dx_usb_20160917_184344z_14mhz.mp3".into(), md5);
    let u = s.uploader();
    let o = scan(&u, false);
    assert_eq!((o.missing, o.calls["R9CD"]), (1, 1), "{o:?}");
    assert_eq!(u.queue_older().unwrap(), 1);
    until("the older one", || done(&u, &old));
    let live = s.write(
        "CQ WPX Contest_2026",
        "OM9AA_de_R9CD_CQ WPX Contest_CW_20260530_112333Z_14MHz.mp3",
        b"\xff\xfb\x90\x64 live",
    );
    u.enqueue(&live, true);
    until("the live one", || done(&u, &live));
    let sent: Vec<String> = s.server.seen("put").into_iter().map(|p| p.path).collect();
    assert_eq!(
        sent,
        [
            "/v1/recordings/d1wa_de_r9cd_kubok%20%27%27ataman%27%27_cw_20170317_193559z_3.516848mhz.mp3",
            "/v1/recordings/om9aa_de_r9cd_cq%20wpx%20contest_cw_20260530_112333z_14mhz.mp3"
        ]
    );
    u.stop();
}

/// Makes a recording full or condensed, so that it has other audio.
fn recut(u: &Uploader, path: &Path, how: &str) {
    // As qsorder does it: there is a whole file at any time.
    let part = path.with_extension("part");
    std::fs::write(&part, mp3(&format!("{how} {}", path.display()))).unwrap();
    qsorder::files::rename(&part, path).unwrap();
    u.on_clip(ClipNews::Changed { path });
}

fn md5(path: &Path) -> String {
    qsorder::upload::queue::md5_file(path).unwrap().0
}

fn on_site(s: &Station, path: &Path) -> Option<String> {
    s.server.state().files.get(&path.file_name().unwrap().to_string_lossy().to_lowercase()).cloned()
}

/// The requests about one recording, in their order.
fn requests(s: &Station, path: &Path) -> Vec<&'static str> {
    let name = path.file_name().unwrap().to_string_lossy().to_lowercase();
    let about = |r: &support::fake_server::Seen| {
        r.path.ends_with(&name) || (r.route == "check" && String::from_utf8_lossy(&r.body).contains(&name))
    };
    s.server.state().seen.iter().filter(|r| about(r)).map(|r| r.route).collect()
}

#[test]
fn the_site_has_each_recording_as_it_is_now() {
    let s = Station::new("recut");
    let u = s.uploader();
    let clip = s.clip("UT0UM");
    u.on_clip(ClipNews::Saved { path: &clip, silent: false });
    until("the upload", || done(&u, &clip));
    for how in ["full", "condensed again"] {
        recut(&u, &clip, how);
        until(how, || done(&u, &clip) && on_site(&s, &clip) == Some(md5(&clip)));
    }
    let again = ["delete", "check", "put"];
    assert_eq!(requests(&s, &clip), [&["put"], &again[..], &again[..]].concat());
    let st = status(&u);
    assert_eq!((st.shared, st.done_today, st.queued, st.conflict, st.rejected), (1, 1, 0, 0, 0), "one QSO");
    // Nothing has changed.
    u.on_clip(ClipNews::Changed { path: &clip });
    // One that never was in the queue is not sent because of this.
    recut(&u, &s.clip("NEVER"), "full");
    thread::sleep(Duration::from_millis(200));
    assert_eq!((requests(&s, &clip).len(), s.server.seen("put").len()), (7, 3));
    u.stop();
}

#[test]
fn a_recording_changed_before_or_while_it_is_sent() {
    let s = Station::new("recut-early");
    let u = s.uploader_with(Some(1));
    let sent = s.clip("W1AW");
    u.enqueue(&sent, true);
    until("the upload", || done(&u, &sent));
    let first = md5(&sent);

    s.server.state().hold = true;
    let (going, waiting, back) = (s.clip("G3AAA"), s.clip("OK1ABC"), sent);
    u.enqueue(&going, true);
    until("the next upload", || s.server.state().held == 1); // it has been read
    u.enqueue(&waiting, true);
    for how in ["full", "condensed", "full again"] {
        for clip in [&going, &waiting, &back] {
            recut(&u, clip, how);
        }
    }
    // Back to what it was when it was sent.
    std::fs::write(&back, clip_body("W1AW")).unwrap();
    u.on_clip(ClipNews::Changed { path: &back });
    assert_eq!(md5(&back), first);
    s.server.state().hold = false;
    let all = [&going, &waiting, &back];
    until("all of them", || all.iter().all(|c| done(&u, c) && on_site(&s, c) == Some(md5(c))));
    assert_eq!(requests(&s, &going), ["put", "delete", "check", "put"]);
    assert_eq!(requests(&s, &waiting), ["put"], "only the last version");
    assert_eq!(requests(&s, &back), ["put", "check"], "the site has it already");
    let st = status(&u);
    assert_eq!((st.shared, st.queued, st.conflict, st.rejected), (3, 0, 0, 0));
    u.stop();
}

#[test]
fn a_copy_from_elsewhere_stays_on_the_site() {
    let s = Station::new("recut-dropbox");
    let u = s.uploader();
    let clips = ["W1AW", "G3AAA"].map(|c| s.clip(c));
    for c in &clips {
        u.enqueue(c, true);
    }
    until("the uploads", || clips.iter().all(|c| done(&u, c)));
    // The site fetches both from the station's Dropbox too; one of them only from there.
    {
        let mut st = s.server.state();
        st.others = st.files.clone();
        st.files.retain(|name, _| name.starts_with("w1aw"));
    }
    let before = clips.each_ref().map(|c| std::fs::read(c).unwrap());
    for c in &clips {
        recut(&u, c, "full");
    }
    until("the answers", || s.server.seen("check").len() == 2 && status(&u).queued == 0);
    for c in &clips {
        assert_eq!(requests(&s, c), ["put", "delete", "check"], "not sent, so nothing is refused");
    }
    assert_eq!(s.log_has("the site keeps the version that it got first"), 1, "told once");
    let is_shared = || (status(&u).shared, status(&u).queued, status(&u).conflict) == (2, 0, 0);
    assert!(is_shared(), "the QSOs are on the site");
    for (c, body) in clips.iter().zip(&before) {
        std::fs::write(c, body).unwrap();
        u.on_clip(ClipNews::Changed { path: c });
    }
    thread::sleep(Duration::from_millis(200));
    assert_eq!((s.server.seen("put").len(), s.server.seen("delete").len()), (2, 2), "the site has these");
    assert!(is_shared());
    recut(&u, &clips[0], "full");
    until("the answer", || s.server.seen("check").len() == 3 && is_shared());
    assert_eq!(s.server.seen("put").len(), 2);

    // Refused at first: the site has a recording of another station under this name.
    let other = s.clip("OK1ABC");
    let name = other.file_name().unwrap().to_string_lossy().to_lowercase();
    s.server.state().others.insert(name, "0123456789abcdef0123456789abcdef".into());
    u.enqueue(&other, true);
    until("the conflict", || u.state_of(&other) == Some(State::Conflict));
    recut(&u, &other, "full");
    thread::sleep(Duration::from_millis(200));
    assert_eq!(requests(&s, &other), ["put"], "that one is left alone");
    u.stop();
}

#[test]
fn a_line_lost_between_removing_and_sending() {
    let s = Station::new("recut-lost");
    let u = s.uploader();
    let clip = s.clip("UT0UM");
    u.enqueue(&clip, true);
    until("the upload", || done(&u, &clip));
    s.server.script("put", [Answer::dropped()]);
    recut(&u, &clip, "full");
    until("the next try", || done(&u, &clip));
    assert_eq!(on_site(&s, &clip), Some(md5(&clip)));

    // And qsorder ends before the next try.
    s.server.state().broken = Some("ut0um".into());
    recut(&u, &clip, "condensed");
    until("the failed upload", || s.server.seen("put").iter().any(|p| p.body_md5 == md5(&clip)));
    assert_eq!(on_site(&s, &clip), None);
    u.stop();
    drop(u);
    s.server.state().broken = None;
    let u = s.uploader();
    until("the upload after the start", || done(&u, &clip));
    assert_eq!((on_site(&s, &clip), status(&u).shared), (Some(md5(&clip)), 1));
    u.stop();
}

#[test]
fn a_recording_stays_on_the_site_until_there_is_room_for_the_new_one() {
    let s = Station::new("recut-room");
    let u = s.uploader();
    let clip = s.clip("UT0UM");
    u.enqueue(&clip, true);
    until("the upload", || done(&u, &clip));
    let set = |upload: bool| {
        let cfg = Config { upload, ..s.engine.cfg() };
        s.engine.set_cfg(cfg);
    };

    // With uploads off nothing is sent, also not later.
    set(false);
    recut(&u, &clip, "full");
    set(true);
    thread::sleep(Duration::from_millis(200));
    assert_eq!(requests(&s, &clip), ["put"]);
    u.stop();
    drop(u);

    s.server.state().me = me(true, unix_now() - 10, json!({ "k3it": 0 }), serde_json::Value::Null);
    let u = s.uploader();
    recut(&u, &clip, "condensed");
    until("the block", || status(&u).blocked == Some(Blocked::NoCredits));
    thread::sleep(Duration::from_millis(200));
    assert_eq!(requests(&s, &clip), ["put"]);
    assert!(on_site(&s, &clip).is_some());
    s.server.state().me = me(true, unix_now() - 10, json!({ "k3it": 0 }), json!({ "paid": 100, "packs": [] }));
    until("the new one", || done(&u, &clip));
    assert_eq!(on_site(&s, &clip), Some(md5(&clip)));
    u.stop();
}

#[test]
fn recordings_to_be_replaced_wait_when_the_site_wants_no_questions() {
    let s = Station::new("recut-limit");
    let u = s.uploader_with(Some(1));
    until("the scan at start", || status(&u).older.done);
    let clips = ["W1AW", "G3AAA"].map(|c| s.clip(c));
    for c in &clips {
        u.enqueue(c, true);
    }
    until("the uploads", || clips.iter().all(|c| done(&u, c)));
    s.server.script("check", [Answer::error(429, "rate-limited").header("Retry-After", "3600")]);
    recut(&u, &clips[0], "full");
    // Its old version was gone already, so the new one goes all the same.
    until("the first", || on_site(&s, &clips[0]) == Some(md5(&clips[0])));
    recut(&u, &clips[1], "full");
    let live = s.clip("OK1ABC");
    u.enqueue(&live, true);
    until("the live one", || done(&u, &live));
    until("the wait", || status(&u).rest_secs.is_some_and(|s| s > 3000));
    assert_eq!(requests(&s, &clips[1]), ["put"], "still there");
    assert_eq!((status(&u).queued, status(&u).paused_secs, s.log_has("busy")), (1, None, 0));
    u.stop();
}

#[test]
fn recordings_changed_from_the_command_line() {
    let s = Station::new("recut-told");
    let config = s.dir.join("config.json");
    let clips = ["W1AW", "G3AAA"].map(|c| s.write("CQWW_2025", &clip_name(c), c.as_bytes()));
    let tell = |files: &[PathBuf]| tell_changed(&config, Some(&s.server.url), files).unwrap();
    assert!(!tell(&clips), "nothing was ever uploaded");
    for c in &clips {
        std::fs::write(c, b"\xff\xfb\x90\x64 condensed").unwrap();
    }
    let u = s.uploader();
    for c in &clips {
        u.enqueue(c, true);
    }
    until("the uploads", || clips.iter().all(|c| done(&u, c)));
    std::fs::write(&clips[0], b"\xff\xfb\x90\x64 full").unwrap();
    // The folder can be written in another way.
    #[cfg(unix)]
    let named = {
        std::os::unix::fs::symlink(s.dir.join("rec"), s.dir.join("link")).unwrap();
        s.dir.join("link").join("CQWW_2025").join(clip_name("W1AW"))
    };
    #[cfg(not(unix))]
    let named = clips[0].clone();
    assert!(!tell(&[]) && tell(&[named]));
    until("the first", || on_site(&s, &clips[0]) == Some(md5(&clips[0])));
    u.stop();
    drop(u);

    // While qsorder does not run, one after the other.
    for (c, how) in clips.iter().zip([mp3("condensed again"), mp3("full too")]) {
        std::fs::write(c, how).unwrap();
        assert!(tell(std::slice::from_ref(c)));
    }
    let u = s.uploader();
    until("both", || clips.iter().all(|c| done(&u, c) && on_site(&s, c) == Some(md5(c))));
    until("nothing left to tell", || {
        !std::fs::read_dir(&s.dir)
            .unwrap()
            .any(|f| f.unwrap().file_name().to_string_lossy().starts_with("upload-changed"))
    });
    u.stop();
}

#[test]
fn a_recording_changed_and_corrected() {
    let s = Station::new("recut-corrected");
    // A clip that gets shorter just when it is sent keeps its stream waiting for an answer.
    let u = s.uploader_timed(Some(4), |t| t.answer = Duration::from_secs(2));
    let clips = ["W1AW", "G3AAA"].map(|c| s.clip(c));
    for c in &clips {
        u.enqueue(c, true);
    }
    until("the uploads", || clips.iter().all(|c| done(&u, c)));
    // Both changes before anything can be sent.
    s.server.state().put_delay = Duration::from_millis(300);
    s.server.state().broken = Some("_de_".into());
    recut(&u, &clips[0], "full");
    let fixed = correct(&u, &clips[0], "W1AX");
    // The other way round, and back to its name.
    let wrong = correct(&u, &clips[1], "G3AAB");
    recut(&u, &wrong, "full");
    let right = correct(&u, &wrong, "G3AAA");
    s.server.state().broken = None;
    until("both", || [&fixed, &right].iter().all(|c| done(&u, c) && on_site(&s, c) == Some(md5(c))));
    until("only these", || s.server.files().len() == 2);
    until("an empty queue", || status(&u).queued == 0);
    let st = status(&u);
    assert_eq!((st.shared, st.queued, st.conflict, st.rejected), (2, 0, 0, 0));
    u.stop();
}

#[test]
fn a_clip_that_gets_shorter_while_it_is_sent_goes_again_at_once() {
    let s = Station::new("shorter");
    let mut cfg = s.engine.cfg();
    cfg.upload_max_kbps = Some(8); // 3000 bytes take 3 s
    s.engine.set_cfg(cfg);
    let u = s.uploader();
    let clip = s.clip("W1AW");
    let start = Instant::now();
    u.enqueue(&clip, true);
    until("the start", || u.state_of(&clip) == Some(State::Uploading));
    thread::sleep(Duration::from_millis(300));
    std::fs::write(&clip, mp3("a shorter one")).unwrap();
    u.on_clip(ClipNews::Changed { path: &clip });
    until("the new one", || done(&u, &clip) && on_site(&s, &clip) == Some(md5(&clip)));
    // Not after the 30 s that the site has to answer.
    assert!(start.elapsed() < Duration::from_secs(8), "{:?}", start.elapsed());
    assert_eq!((status(&u).queued, status(&u).rejected), (0, 0));
    u.stop();
}

#[test]
fn a_clip_whose_new_name_is_not_known_yet_is_not_missing() {
    let s = Station::new("name-later");
    s.server.state().broken = Some("w1aw".into());
    let u = s.uploader();
    let old = s.clip("W1AW");
    u.enqueue(&old, true);
    until("a try", || !s.server.seen("put").is_empty());
    // It has its new name for a moment before the uploads are told.
    let new = s.clip("W1AX");
    std::fs::remove_file(&old).unwrap();
    thread::sleep(Duration::from_millis(250));
    u.on_clip(ClipNews::Renamed { from: &old, to: &new });
    until("the new name", || done(&u, &new) && status(&u).queued == 0);
    assert_eq!((status(&u).rejected, s.log_has("the file is gone")), (0, 0));
    // Without news it is missing after all.
    let gone = s.clip("G3AAA");
    s.server.state().broken = Some("g3aaa".into());
    u.enqueue(&gone, true);
    until("a try", || s.server.seen("put").iter().any(|p| p.path.contains("g3aaa")));
    std::fs::remove_file(&gone).unwrap();
    until("the end", || u.state_of(&gone) == Some(State::Rejected));
    until("the message", || s.log_has("the file is gone") == 1);
    u.stop();
}
