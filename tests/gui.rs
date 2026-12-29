//! The GUI's upload API: what it shows, and who may act.

mod support;

use chrono::Utc;
use qsorder::{
    audio::Capture,
    config::Store,
    engine::{Clip, Engine, Level, lock},
    ring::Ring,
    upload::{Options, Timing, Uploader},
    web::Gui,
};
use serde_json::{Map, Value, json};
use std::{
    net::TcpListener,
    path::PathBuf,
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};
use support::fake_server::{Answer, FakeServer};

struct Setup {
    dir: PathBuf,
    engine: Arc<Engine>,
    url: String,
    uploader: Arc<Uploader>,
    server: FakeServer,
    agent: ureq::Agent,
    _rx: mpsc::Receiver<qsorder::audio::Msg>,
}

impl Drop for Setup {
    fn drop(&mut self) {
        self.uploader.stop();
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

fn setup(name: &str) -> Setup {
    let dir = std::env::temp_dir().join(format!("qsorder-gui-{name}-{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    let file = dir.join("config.json");
    let (store, _) = Store::load(file.clone(), Map::new());
    let patch = json!({ "dir": dir.join("rec"), "remote_key": "remotekey123" });
    store.update(patch.as_object().unwrap()).unwrap();
    let engine = Engine::new(store.effective().unwrap(), Arc::new(Mutex::new(Ring::new(8000, 60))));
    let server = FakeServer::start();
    let timing = Timing { idle: Duration::from_millis(20), ..Timing::default() };
    let opts = Options { server: server.url.clone(), timing, ..Options::default() };
    let uploader = Uploader::spawn(Arc::clone(&engine), &file, opts).unwrap();
    let (tx, rx) = mpsc::channel();
    let capture = Capture { tx, device: Arc::new(Mutex::new("test input".into())) };
    let gui = Gui::new(Arc::clone(&engine), capture, store, Some(Arc::clone(&uploader)));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    thread::spawn(move || gui.serve(&listener));
    let agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();
    Setup { dir, engine, url, uploader, server, agent, _rx: rx }
}

impl Setup {
    fn get(&self, path: &str) -> String {
        self.agent.get(format!("{}{path}", self.url)).call().unwrap().body_mut().read_to_string().unwrap()
    }

    fn post(&self, path: &str, body: Value) -> (u16, String) {
        let mut r =
            self.agent.post(format!("{}{path}", self.url)).header("X-Qsorder", "1").send(body.to_string()).unwrap();
        (r.status().as_u16(), r.body_mut().read_to_string().unwrap_or_default())
    }

    fn status(&self) -> Value {
        serde_json::from_str(&self.get("/api/status")).unwrap()
    }

    /// What another computer with the secret link gets.
    fn remote(&self, path: &str) -> Value {
        let r = self.agent.get(format!("{}{path}?key=remotekey123", self.url)).header("X-Forwarded-For", "192.0.2.7");
        serde_json::from_str(&r.call().unwrap().body_mut().read_to_string().unwrap()).unwrap()
    }
}

fn until(what: &str, f: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !f() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn turning_uploads_on_needs_the_confirmation() {
    let s = setup("consent");
    let (status, text) = s.post("/api/config", json!({ "upload": true }));
    assert_eq!(status, 400, "{text}");
    let (status, _) = s.post("/api/config", json!({ "upload": true, "upload_consent": "sneaky" }));
    assert_eq!(status, 400);

    let (status, _) = s.post("/api/upload/enable", json!({}));
    assert_eq!(status, 200);
    let cfg: Value = serde_json::from_str(&s.get("/api/config")).unwrap();
    assert_eq!(cfg["config"]["upload"], true);
    assert!(cfg["config"]["upload_consent"].as_str().unwrap().starts_with("20"));
    until("the uploader to notice", || s.status()["upload"]["enabled"] == true);

    let (status, _) = s.post("/api/upload/disable", json!({}));
    assert_eq!(status, 200);
    until("the uploader to stop", || s.status()["upload"]["state"] == "Off");
    // Turning them off keeps the confirmation, so the next tick needs no new one.
    let (status, _) = s.post("/api/config", json!({ "upload": true }));
    assert_eq!(status, 200);
}

#[test]
fn the_logger_light_shows_what_comes_in() {
    let s = setup("logger");
    let light = |v: Value| v["logger"]["light"].as_str().unwrap().to_owned();
    assert_eq!(light(s.status()), "off");
    let now = chrono::Utc::now();
    s.engine.on_packet(b"not from a logger", now);
    assert_eq!(light(s.status()), "off");
    s.engine.on_packet(b"<RadioInfo><app>N1MM</app></RadioInfo>", now);
    let v = s.status();
    assert!(v["logger"]["text"].as_str().unwrap().contains("RadioInfo"), "{v}");
    assert_eq!(light(v), "on");
    let packet = include_str!("udp-test-packet.xml");
    s.engine.on_packet(packet.as_bytes(), now);
    assert_eq!(light(s.status()), "live", "also with a QSO that is not recorded");
    assert_eq!(light(s.remote("/api/status")), "live", "on other computers too");
}

#[test]
fn a_wrong_clock_shows() {
    let s = setup("clock");
    assert_eq!(s.status()["clock"], Value::Null);
    s.server.state().clock = 100;
    s.post("/api/upload/enable", json!({}));
    s.post("/api/upload/connect", json!({ "code": "qso-aaaa-bbbb-cccc" }));
    until("the site's answer", || s.status()["clock"].is_string());
    let text = s.status()["clock"].as_str().unwrap().to_owned();
    assert!(text.starts_with("PC clock is ") && text.contains(" s slow"), "{text}");
    assert_eq!(s.remote("/api/status")["clock"], Value::Null, "nothing that a visitor could do about it");
}

#[test]
fn the_key_never_reaches_the_gui() {
    let s = setup("key");
    s.post("/api/upload/enable", json!({}));
    let (status, text) = s.post("/api/upload/connect", json!({ "code": "qso-aaaa-bbbb-cccc" }));
    assert_eq!((status, text.as_str()), (200, r#"{"backfill":null,"paid":2500}"#));
    assert_eq!(s.server.seen("redeem")[0].body, br#"{"code":"qso-aaaa-bbbb-cccc"}"#);
    let saved = std::fs::read_dir(&s.dir)
        .unwrap()
        .flatten()
        .find(|e| e.file_name().to_string_lossy().starts_with("credentials"));
    assert!(std::fs::read_to_string(saved.unwrap().path()).unwrap().contains("qsk_"));
    until("the account", || s.status()["upload"]["connected"] == true);
    for path in ["/api/config", "/api/status", "/api/status?since=0"] {
        assert!(!s.get(path).contains("qsk_"), "{path}");
    }

    let (status, text) = s.post("/api/upload/connect", json!({ "code": " " }));
    assert_eq!((status, text.as_str()), (400, "Enter a code."));
    let (status, text) = s.post("/api/upload/connect", json!({ "code": "QSO-NOPE" }));
    assert_eq!((status, text.as_str()), (400, "That code is not valid."));
}

#[test]
fn codes_switch_accounts_only_when_asked_and_add_backfill() {
    let s = setup("codes");
    s.post("/api/upload/enable", json!({}));
    assert_eq!(s.post("/api/upload/connect", json!({ "code": "QSO-AAAA-BBBB-CCCC" })).0, 200);
    // Another account's code: the page asks first, then sends it again with `switch`.
    let (status, text) = s.post("/api/upload/connect", json!({ "code": "QSO-OTHR-ACCT-0001" }));
    assert_eq!((status, text.as_str()), (409, "other-account"));
    assert_eq!(s.server.state().account.as_deref(), Some("first"), "nothing changed");
    let (status, text) = s.post("/api/upload/connect", json!({ "code": "QSO-OTHR-ACCT-0001", "switch": true }));
    assert_eq!((status, text.as_str()), (200, r#"{"backfill":null,"paid":100}"#));
    assert_eq!(s.server.seen("redeem").last().unwrap().body, br#"{"code":"QSO-OTHR-ACCT-0001","switch":true}"#);

    // A backfill code joins the PC's codes; the account stays.
    let (status, text) = s.post("/api/upload/connect", json!({ "code": "QSO-BACK-FILL-0001" }));
    assert_eq!(status, 200, "{text}");
    let r: Value = serde_json::from_str(&text).unwrap();
    assert_eq!((r["paid"].as_u64(), r["backfill"]["remaining"].as_u64()), (Some(100), Some(50_000)));
    assert_eq!(s.server.state().account.as_deref(), Some("second"));
    until("the code in the status", || s.status()["upload"]["backfills"].as_array().is_some_and(|b| b.len() == 1));
    assert_eq!(s.status()["upload"]["backfills"][0]["calls"], json!(["k3it"]));
}

#[test]
fn other_computers_cannot_act() {
    let s = setup("remote");
    for action in ["enable", "disable", "connect", "disconnect", "buy", "rescan", "queue-older", "contact"] {
        let r = s
            .agent
            .post(format!("{}/api/upload/{action}?key=remotekey123", s.url))
            .header("X-Forwarded-For", "192.0.2.7")
            .send("{}")
            .unwrap();
        assert_eq!(r.status().as_u16(), 403, "{action}");
    }
    // They may watch: the sharing light and the count, nothing about the account.
    assert_eq!(s.remote("/api/status")["upload"], json!({ "enabled": false, "light": "off", "shared": 0 }));
    assert_eq!(s.status()["upload"]["light"], "off", "this computer sees it all");
    assert!(s.status()["upload"]["limits"].is_null());
    assert!(s.server.state().seen.is_empty(), "nothing reached the site");
}

#[test]
fn other_computers_see_no_folders_and_no_settings() {
    let s = setup("folders");
    s.post("/api/upload/enable", json!({}));
    s.engine.log(Level::Error, format!("could not write {}: disk full", s.dir.join("rec").display()), None);
    s.engine.log(Level::Warn, format!("old file is {}", s.dir.join("config.json").display()), None);
    let folder = s.dir.to_string_lossy();
    // Windows paths have their backslashes doubled in JSON.
    let folder = serde_json::to_string(&folder).unwrap().trim_matches('"').to_owned();

    assert!(s.status()["events"].to_string().contains(&folder), "this computer sees them");
    let events = s.remote("/api/status")["events"].to_string();
    assert!(!events.contains(&folder), "{events}");
    assert!(events.contains("could not write …: disk full") && events.contains("old file is …"), "{events}");

    let config = s.remote("/api/config");
    assert_eq!(config, json!({ "config": { "port": 12060 }, "defaults": {}, "locked": [] }));
}

#[test]
fn a_player_can_seek_in_a_recording() {
    let s = setup("seek");
    let path = s.dir.join("a.mp3");
    std::fs::write(&path, "0123456789").unwrap();
    let word = String::new;
    let (call, band, mode, contest) = ("DL1ABC".into(), word(), word(), word());
    s.engine.log(
        Level::Info,
        "saved".into(),
        Some(Clip { call, band, mode, contest, secs: Some(1.0), peak_db: Some(0.0), path }),
    );
    let id = s.engine.events_since(0)[0].id;
    let get = |range: &str| {
        let mut r = s.agent.get(format!("{}/clip/{id}", s.url)).header("Range", range).call().unwrap();
        let part = r.headers().get("Content-Range").map(|v| v.to_str().unwrap().to_owned()).unwrap_or_default();
        assert_eq!(r.headers()["Content-Type"], "audio/mpeg");
        (r.status().as_u16(), part, r.body_mut().read_to_string().unwrap())
    };
    let part = |status, range: &str, text: &str| (status, range.to_owned(), text.to_owned());
    assert_eq!(get("bytes=0-"), part(206, "bytes 0-9/10", "0123456789"));
    assert_eq!(get("bytes=2-4"), part(206, "bytes 2-4/10", "234"));
    assert_eq!(get("bytes=-3"), part(206, "bytes 7-9/10", "789"));
    let past = s.agent.get(format!("{}/clip/{id}", s.url)).header("Range", "bytes=50-").call().unwrap();
    assert_eq!(past.status().as_u16(), 416);
    let whole = s.agent.get(format!("{}/clip/{id}", s.url)).call().unwrap();
    assert_eq!((whole.status().as_u16(), &whole.headers()["Accept-Ranges"]), (200, &"bytes".parse().unwrap()));
    let r = s.agent.get(format!("{}/clip/{}", s.url, id + 1)).call().unwrap();
    assert_eq!(r.status().as_u16(), 404);
}

#[test]
fn no_update_notice_in_a_copy_that_does_not_look() {
    // As in a Microsoft Store copy: no notice, and the page hides the setting.
    let s = setup("updates");
    assert_eq!(s.status()["update"], Value::Null);
    let info: Value = serde_json::from_str(&s.get("/api/config")).unwrap();
    assert_eq!((&info["updates"], &info["config"]["check_updates"]), (&json!(false), &json!(true)));
}

/// An older recording in `folder` of the test's directory.
fn older_clip(s: &Setup, folder: &str, call: &str) {
    let dir = s.dir.join(folder).join("TEST_2025");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(format!("{call}_de_K3IT_TEST_CW_20251215_101010Z_14MHz.mp3")), format!("ID3{call:9999}"))
        .unwrap();
}

#[test]
fn turning_uploads_on_in_a_contest_does_not_look_for_older_recordings_yet() {
    let s = setup("contest");
    older_clip(&s, "rec", "W1AW");
    let now = chrono::Utc::now();
    let stamp = now.format("%Y-%m-%d %H:%M:%S").to_string();
    s.engine.on_packet(include_str!("udp-test-packet.xml").replace("2016-04-15 02:47:45", &stamp).as_bytes(), now);
    assert_eq!(s.post("/api/upload/enable", json!({})).0, 200);
    let older = || s.status()["upload"]["older"].clone();
    until("the wait", || older()["waiting"] == true);
    thread::sleep(Duration::from_millis(300));
    assert_eq!((&older()["waiting"], &older()["done"]), (&json!(true), &json!(false)));
    assert!(s.server.seen("check").is_empty());
    assert_eq!(s.post("/api/upload/queue-older", json!({})).0, 400);

    // Whoever asks for it gets it at once.
    assert_eq!(s.post("/api/upload/rescan", json!({})).0, 200);
    until("the scan", || older()["done"] == true);
    let o = older();
    assert_eq!((&o["missing"], &o["waiting"], &o["scanning"]), (&json!(1), &json!(false), &json!(false)));
}

#[test]
fn a_removed_folder_is_not_looked_through_any_more() {
    let s = setup("removed-folder");
    older_clip(&s, "rec", "W1AW");
    older_clip(&s, "more", "K1EL");
    // The first question to the site keeps the scan busy for a minute.
    let busy = || s.server.script("check", [Answer::error(429, "rate-limited").header("retry-after", "60")]);
    let folders = |f: Value| assert_eq!(s.post("/api/config", json!({ "upload_folders": f })).0, 200);
    let older = || s.status()["upload"]["older"].clone();
    let stuck = || older()["progress"].as_str().is_some_and(|p| p.starts_with("The site asked to wait"));
    folders(json!([s.dir.join("more")]));
    busy();
    s.post("/api/upload/enable", json!({}));
    until("the first scan", stuck);
    folders(json!([]));
    until("the next scan", || older()["done"] == true);
    assert_eq!((&older()["missing"], &older()["calls"]), (&json!(1), &json!({ "K3IT": 1 })));
    let asked: Value = serde_json::from_slice(&s.server.seen("check").last().unwrap().body).unwrap();
    assert_eq!(asked["items"].as_array().unwrap().len(), 1, "{asked}");

    // Turning uploads off stops it too.
    busy();
    s.post("/api/upload/rescan", json!({}));
    until("the third scan", stuck);
    s.post("/api/upload/disable", json!({}));
    until("the end", || older()["scanning"] == false);
    assert_eq!((&older()["done"], &older()["error"]), (&json!(false), &Value::Null));
}

#[test]
fn channels_are_shown_apart() {
    let s = setup("stereo");
    let tone = |i: i32| if i / 8 % 2 == 0 { 16384 } else { -16384 };
    lock(&s.engine.ring).push((0..8000).map(|i| [tone(i), 0]), Utc::now());
    let levels = s.status()["levels_db"].clone();
    assert!((levels[0].as_f64().unwrap() + 6.0).abs() < 0.1 && levels[1].as_f64().unwrap() < -90.0, "{levels}");

    let get = |ch: &str| {
        let mut r = s.agent.get(format!("{}/api/waterfall?ch={ch}", s.url)).call().unwrap();
        r.body_mut().read_to_vec().unwrap()
    };
    let (both, left, right) = (get("stereo"), get("left"), get("right"));
    assert_eq!(both[..12], left[..12], "the same columns and bins");
    let bins = u32::from_le_bytes(both[4..8].try_into().unwrap()) as usize;
    assert!(both.len() > 12);
    for (i, col) in both[12..].chunks(2 * bins).enumerate() {
        let at = 12 + i * bins;
        assert_eq!((&col[..bins], &col[bins..]), (&left[at..at + bins], &right[at..at + bins]));
    }
}
