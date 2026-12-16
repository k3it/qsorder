//! The GUI's upload API: what it shows, and who may act.

mod support;

use qsorder::{
    audio::Capture,
    config::Store,
    engine::Engine,
    ring::Ring,
    upload::{Options, Timing, Uploader},
    web::Gui,
};
use serde_json::{Map, Value, json};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};
use support::fake_server::FakeServer;
use tiny_http::Server;

struct Setup {
    dir: PathBuf,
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
    let gui = Gui::new(engine, capture, store, Some(Arc::clone(&uploader)));
    let http = Server::http("127.0.0.1:0").unwrap();
    let url = format!("http://{}", http.server_addr().to_ip().unwrap());
    thread::spawn(move || gui.serve(http));
    let agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();
    Setup { dir, url, uploader, server, agent, _rx: rx }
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
fn the_key_never_reaches_the_gui() {
    let s = setup("key");
    s.post("/api/upload/enable", json!({}));
    let (status, text) = s.post("/api/upload/connect", json!({ "code": "qso-aaaa-bbbb-cccc" }));
    assert_eq!((status, text.as_str()), (200, r#"{"paid":2500}"#));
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
    assert_eq!((status, text.as_str()), (400, "Enter the registration code."));
    s.server.script("redeem", [support::fake_server::Answer::error(404, "invalid-code")]);
    let (status, text) = s.post("/api/upload/connect", json!({ "code": "QSO-NOPE" }));
    assert_eq!((status, text.as_str()), (400, "That code is not valid."));
}

#[test]
fn other_computers_cannot_act() {
    let s = setup("remote");
    for action in ["enable", "disable", "connect", "disconnect", "buy", "backfill"] {
        let r = s
            .agent
            .post(format!("{}/api/upload/{action}?key=remotekey123", s.url))
            .header("X-Forwarded-For", "192.0.2.7")
            .send("{}")
            .unwrap();
        assert_eq!(r.status().as_u16(), 403, "{action}");
    }
    // They may watch: the sharing light and the count, nothing about the account.
    let r = s.agent.get(format!("{}/api/status?key=remotekey123", s.url)).header("X-Forwarded-For", "192.0.2.7").call();
    let body: Value = serde_json::from_str(&r.unwrap().body_mut().read_to_string().unwrap()).unwrap();
    assert_eq!(body["upload"], json!({ "enabled": false, "light": "off", "shared": 0 }));
    assert_eq!(s.status()["upload"]["light"], "off", "this computer sees it all");
    assert!(s.status()["upload"]["limits"].is_null());
    assert!(s.server.state().seen.is_empty(), "nothing reached the site");
}
