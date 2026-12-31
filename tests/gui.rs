//! The GUI's upload API: what it shows, and who may act.

mod support;

use chrono::Utc;
use qsorder::{
    audio::Capture,
    config::Store,
    dropbox::Dropbox,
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
    gui: Arc<Gui>,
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
    let (store, _) = Store::open_chosen(file.clone(), Map::new());
    let patch = json!({ "dir": dir.join("rec"), "remote_key": "remotekey123", "name": "Radio 1" });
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
    let g = Arc::clone(&gui);
    thread::spawn(move || g.serve(&listener));
    let agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();
    Setup { dir, engine, url, uploader, server, agent, gui, _rx: rx }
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
    // Turning them off keeps the confirmation, so the next time needs no new one.
    let (status, _) = s.post("/api/config", json!({ "upload": true }));
    assert_eq!(status, 200);
}

#[test]
fn turning_uploads_on_asks_about_dropbox_first() {
    let s = setup("dropbox");
    let (inside, outside) = (s.dir.join("Dropbox/Apps/QsoRecording"), s.dir.join("rec"));
    std::fs::create_dir_all(&inside).unwrap();
    let info = s.dir.join("info.json");
    std::fs::write(&info, json!({ "personal": { "path": s.dir.join("Dropbox") } }).to_string()).unwrap();
    s.engine.dropbox.set(Dropbox::at(info)).ok().unwrap();
    let set = |patch: Value| s.post("/api/config", patch).0;
    let config = || -> Value { serde_json::from_str(&s.get("/api/config")).unwrap() };
    let told = || s.engine.events_since(0).iter().filter(|e| e.text.contains("the Dropbox folder")).count();
    assert_eq!(config()["dropbox"], false);

    assert_eq!(set(json!({ "dir": inside })), 200);
    assert_eq!(config()["dropbox"], true);
    let (status, text) = s.post("/api/upload/enable", json!({}));
    assert_eq!((status, text.as_str()), (409, "dropbox"));
    assert_eq!((config()["config"]["upload"].clone(), told()), (json!(false), 0));

    // Another folder, or turned on all the same.
    assert_eq!(set(json!({ "dir": outside })), 200);
    assert_eq!(s.post("/api/upload/enable", json!({})).0, 200);
    s.post("/api/upload/disable", json!({}));
    assert_eq!(set(json!({ "dir": inside })), 200);
    assert_eq!(set(json!({ "upload": true })), 400, "no way around the question");
    assert_eq!(s.post("/api/upload/enable", json!({ "anyway": true })).0, 200);
    assert_eq!(config()["config"]["upload"], true);

    // Uploads that are on stay on, and the log tells once.
    for dir in [&outside, &inside, &outside, &inside] {
        assert_eq!(set(json!({ "dir": dir })), 200);
        assert_eq!(config()["config"]["upload"], true);
    }
    assert_eq!(told(), 1);
    let log = s.remote("/api/status")["events"].to_string();
    assert!(!log.contains(&*s.dir.to_string_lossy()), "{log}");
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
    let uploads = ["enable", "disable", "connect", "disconnect", "buy", "rescan", "queue-older", "contact"];
    for action in
        uploads.map(|a| format!("upload/{a}")).into_iter().chain(["clip/1/full".into(), "clip/1/short".into()])
    {
        let r = s
            .agent
            .post(format!("{}/api/{action}?key=remotekey123", s.url))
            .header("X-Forwarded-For", "192.0.2.7")
            .send("{}")
            .unwrap();
        assert_eq!(r.status().as_u16(), 403, "{action}");
    }
    // They may watch: the sharing light and the count, nothing about the account.
    assert_eq!(s.remote("/api/status")["upload"], json!({ "enabled": false, "light": "off", "shared": 0 }));
    assert_eq!(s.status()["upload"]["light"], "off", "this computer sees it all");
    // Which copy it is, if there are several.
    assert_eq!((&s.status()["name"], &s.remote("/api/status")["name"]), (&json!("Radio 1"), &json!("Radio 1")));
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
        Some(Clip { call, band, mode, contest, secs: Some(1.0), peak_db: Some(0.0), full: None, path }),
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
fn a_recording_that_cannot_be_made_full_says_why() {
    let s = setup("switch");
    let path = s.dir.join("a.mp3");
    std::fs::write(&path, "0123456789").unwrap();
    let word = String::new;
    let (call, band, mode, contest) = ("DL1ABC".into(), word(), word(), word());
    let clip = Clip { call, band, mode, contest, secs: Some(1.0), peak_db: Some(0.0), full: None, path: path.clone() };
    s.engine.log(Level::Info, "saved".into(), Some(clip));
    assert_eq!(s.status()["events"][0]["clip"]["full"], Value::Null, "the page shows no icon");
    let post = |what: &str| s.post(&format!("/api/clip/{what}"), json!({}));
    assert_eq!(post("1/full"), (409, "this recording was never condensed".into()));
    assert_eq!(post("2/short"), (409, "this recording is not in the list any more".into()));
    for nonsense in ["1/longer", "1", "x/full", "1/full/2"] {
        assert_eq!(post(nonsense).0, 404, "{nonsense}");
    }
    assert_eq!(std::fs::read(&path).unwrap(), b"0123456789");
}

#[test]
fn no_update_notice_in_a_copy_that_does_not_look() {
    // As in a Microsoft Store copy.
    let s = setup("updates");
    assert_eq!(s.status()["update"], Value::Null);
}

#[test]
fn another_config_file_is_looked_at_before_the_restart() {
    let s = setup("config-file");
    let info = || -> Value { serde_json::from_str(&s.get("/api/config")).unwrap() };
    let look = |file: &str| {
        let (status, text) = s.post("/api/config-file", json!({ "file": file }));
        (status, serde_json::from_str::<Value>(&text).unwrap_or(text.into()))
    };
    let (usual, note) = (s.dir.join("config.json"), s.dir.join("config-file.txt"));
    assert_eq!((&info()["file"], &info()["file_locked"]), (&json!(usual), &json!(false)));

    let (status, found) = look(s.dir.join("contest").to_str().unwrap());
    assert_eq!(status, 200);
    let file = s.dir.join("contest").join("config.json");
    assert_eq!(found, json!({ "file": file, "exists": false, "in_use": false, "new_key": false }));
    assert!(!file.exists() && !note.exists(), "only a question so far");

    // The file in use needs no question, however it is written.
    for same in ["", s.dir.to_str().unwrap(), usual.to_str().unwrap()] {
        assert_eq!(look(same), (200, json!({ "file": usual, "exists": true, "in_use": true })), "{same}");
    }
    std::fs::write(s.dir.join("log.txt"), "73").unwrap();
    let (status, why) = look(s.dir.join("log.txt").to_str().unwrap());
    assert!(status == 400 && why.as_str().unwrap().ends_with("is not a qsorder config file"), "{why}");
    assert_eq!(std::fs::read(s.dir.join("log.txt")).unwrap(), b"73");

    // Not from other computers.
    let r = s.agent.post(format!("{}/api/config-file?key=remotekey123", s.url)).header("X-Qsorder", "1");
    let r = r.header("X-Forwarded-For", "192.0.2.7").send(json!({ "file": "" }).to_string()).unwrap();
    assert_eq!(r.status().as_u16(), 403);
}

/// An older recording in `folder` of the test's directory.
fn older_clip(s: &Setup, folder: &str, call: &str) {
    let dir = s.dir.join(folder).join("TEST_2025");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(format!("{call}_de_K3IT_TEST_CW_20251215_101010Z_14MHz.mp3")),
        [&b"\xff\xfb\x90\x64"[..], call.as_bytes()].concat(),
    )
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

#[test]
fn qsos_are_marked_on_the_waterfall() {
    let s = setup("marks");
    let push = |secs: usize| lock(&s.engine.ring).push(vec![[1000; 2]; secs * 8000], Utc::now());
    let now = Utc::now();
    let time = now.format("%Y-%m-%d %H:%M:%S").to_string();
    let packet = include_str!("udp-test-packet.xml").replace("2016-04-15 02:47:45", &time);
    s.engine.on_packet(packet.as_bytes(), now);
    assert_eq!(s.status()["marks"], json!([]), "there is no audio yet");

    push(5);
    let packet = packet.replace("UT0UM", "DL1ABC");
    s.engine.on_packet(packet.as_bytes(), Utc::now());
    let marks = s.status()["marks"].clone();
    assert_eq!(marks.as_array().unwrap().len(), 1, "{marks}");
    // Logged right after the 5 s of audio. Only a condensed recording has a start and an end of the QSO.
    let logged = marks[0]["logged"].as_u64().unwrap();
    assert!((500..600).contains(&logged), "{marks}");
    assert_eq!(marks[0], json!({ "call": "DL1ABC", "logged": logged, "start": null, "end": null }));

    // Corrected in the log.
    let old = format!("<oldtimestamp>{time}</oldtimestamp><oldcall>DL1ABC</oldcall></contactreplace>");
    let edit = packet.replace("DL1ABC", "DL1ABD").replace("<contactinfo>", "<contactreplace>");
    s.engine.on_packet(edit.replace("</contactinfo>", &old).as_bytes(), Utc::now());
    assert_eq!(s.status()["marks"][0]["call"], "DL1ABD");
    assert_eq!(s.remote("/api/status")["marks"][0]["call"], "DL1ABD");

    push(50);
    assert_eq!(s.status()["marks"], json!([]), "long gone from the screen");

    // Another sound card rate: the columns are counted from 0 again.
    s.engine.on_packet(packet.replace("DL1ABC", "K1ABC").as_bytes(), Utc::now());
    assert_eq!(s.status()["marks"][0]["call"], "K1ABC");
    let mut other = Ring::new(16000, 60);
    other.push(vec![[1000; 2]; 16000], Utc::now());
    *lock(&s.engine.ring) = other;
    assert_eq!(s.status()["marks"], json!([]));
}

#[test]
fn continuous_turns_off_when_its_time_is_up() {
    let s = setup("timer");
    let past = Utc::now().timestamp() - 1;
    let (status, text) = s.post("/api/config", json!({ "continuous": true, "continuous_until": past }));
    assert_eq!(status, 200, "{text}");
    assert_eq!(s.status()["continuous"], true);

    let gui = Arc::clone(&s.gui);
    thread::spawn(move || gui.continuous_timer());
    until("it to turn off", || s.status()["continuous"] == false);
    let saved: Value = serde_json::from_slice(&std::fs::read(s.dir.join("config.json")).unwrap()).unwrap();
    assert_eq!((&saved["continuous"], &saved["continuous_until"]), (&json!(false), &Value::Null));
}
