//! End to end without a sound card: a feeder thread plays the capture callback's role, real UDP
//! packets go to the engine, MP3 files must appear with real audio in them, and the QSO clips
//! (only those) reach a fake upload server.

mod support;

use chrono::{TimeDelta, Utc};
use qsorder::{
    config::Config,
    engine::Engine,
    ring::Ring,
    upload::{Options, Timing, Uploader},
};
use std::{
    net::UdpSocket,
    path::PathBuf,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use support::fake_server::FakeServer;

const RATE: u32 = 16000;
const PACKET: &str = include_str!("udp-test-packet.xml");

fn packet(ts: chrono::DateTime<Utc>, call: &str) -> String {
    PACKET.replace("2016-04-15 02:47:45", &ts.format("%Y-%m-%d %H:%M:%S").to_string()).replace("UT0UM", call)
}

/// Pushes a 440 Hz tone at the true wall-clock rate, as an audio device would. Each wake-up
/// delivers exactly the frames that should exist by `now`, back-filling any the OS overslept
/// through, so `written` tracks the clock even on a loaded runner where `sleep` overshoots.
fn feeder(ring: Arc<Mutex<Ring>>) {
    thread::spawn(move || {
        let start = Utc::now();
        let mut n = 0u64;
        loop {
            thread::sleep(Duration::from_millis(20));
            let now = Utc::now();
            let target = (now - start).num_milliseconds().max(0) as u64 * RATE as u64 / 1000;
            let block = (n..target).map(|_| {
                n += 1;
                let s = ((n as f32 * 440.0 * std::f32::consts::TAU / RATE as f32).sin() * 10000.0) as i16;
                [s, s / 2]
            });
            ring.lock().unwrap().push(block, now);
        }
    });
}

/// Waits until `done`; false if that takes more than `secs`.
fn within(secs: u64, done: impl Fn() -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(secs);
    while !done() && Instant::now() < end {
        thread::sleep(Duration::from_millis(20));
    }
    done()
}

#[test]
fn condensed_recordings_end_with_the_tu() {
    let dir = std::env::temp_dir().join(format!("qsorder-e2e-condensed-{}", std::process::id()));
    let cfg = Config { condensed: true, lead: 1, tail: 1, dir: dir.clone(), ..Config::default() };
    let ring = Arc::new(Mutex::new(Ring::new(RATE, cfg.buffer_secs())));
    feeder(Arc::clone(&ring));
    let engine = Engine::new(cfg, ring);
    let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = sock.local_addr().unwrap();
    let e = Arc::clone(&engine);
    thread::spawn(move || e.listen(&sock, None));
    let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
    let send = |p: String| tx.send_to(p.as_bytes(), addr).unwrap();
    // The name of the computer is that of the contact packet.
    let radio = |sending: &str, key: &str| {
        send(format!(
            "<RadioInfo><app>N1MM</app><StationName>POBEGUNCHIK</StationName><RadioNr>1</RadioNr><Freq>1402500</Freq>\
             <IsTransmitting>{sending}</IsTransmitting><FunctionKeyCaption>{key}</FunctionKeyCaption></RadioInfo>"
        ))
    };
    let qso = |call: &str, run: &str| {
        send(packet(Utc::now(), call).replace("<IsRunQSO>0", &format!("<IsRunQSO>{run}")));
    };
    let clips = || -> Vec<_> { engine.events_since(0).into_iter().filter_map(|e| Some((e.clip?, e.text))).collect() };
    let nap = |ms| thread::sleep(Duration::from_millis(ms));
    nap(3000);

    // The exchange, and the TU behind it without a pause.
    radio("True", "F2 Exch");
    nap(1200);
    radio("True", "F3 Tu");
    nap(20);
    qso("UT0UM", "1");
    nap(700);
    radio("False", "");
    assert!(within(3, || clips().len() == 1), "not saved soon after the TU: {}", engine.pending());
    let (clip, text) = clips().remove(0);
    // 1 s before the exchange, 1.2 + 0.7 s of messages, 0.5 s after the TU.
    let secs = clip.secs.unwrap();
    assert!((3.2..3.9).contains(&secs), "{text}");
    assert!(text.contains(" (from own message to end of TU) peak "), "{text}");
    // 32 kbps are 4 kB a second.
    let size = std::fs::metadata(&clip.path).unwrap().len() as f32;
    assert!((size / 4000.0 - secs).abs() < 0.5, "{size} bytes for {secs} s");

    // The next one with a microphone: from the last TU to 1 s after its log entry, in whole seconds.
    nap(2000);
    qso("G4XYZ", "1");
    assert!(within(5, || clips().len() == 2), "{:?}", clips());
    let (clip, text) = clips().remove(1);
    assert!(text.contains(" (from last QSO to after the log entry) "), "{text}");
    assert!((3.0..6.5).contains(&clip.secs.unwrap()), "{text}");

    // Quitting saves one that waits at once, with what is known.
    qso("DL1ABC", "1");
    assert!(within(2, || engine.pending() == 1));
    let quit = Instant::now();
    engine.shutdown(true);
    assert!(quit.elapsed() < Duration::from_secs(1) && clips().len() == 3, "{:?}", clips());
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn records_qsos_from_udp() {
    let dir = std::env::temp_dir().join(format!("qsorder-e2e-{}", std::process::id()));
    let cfg = Config {
        pre: 1,
        post: 1,
        so2r: true,
        continuous: true,
        dir: dir.clone(),
        upload: true,
        upload_consent: Some("test".into()),
        ..Config::default()
    };
    let ring = Arc::new(Mutex::new(Ring::new(RATE, cfg.buffer_secs())));
    feeder(Arc::clone(&ring));
    let engine = Engine::new(cfg, ring);
    let server = FakeServer::start();
    let timing = Timing { idle: Duration::from_millis(20), ..Timing::default() };
    let opts = Options { server: server.url.clone(), timing, ..Options::default() };
    let uploader = Uploader::spawn(Arc::clone(&engine), &dir.join("config.json"), opts).unwrap();
    let u = Arc::clone(&uploader);
    engine.set_on_qso_clip(move |news| u.on_clip(news));

    let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = sock.local_addr().unwrap();
    let e = Arc::clone(&engine);
    thread::spawn(move || e.listen(&sock, None));
    let e = Arc::clone(&engine);
    thread::spawn(move || e.continuous());
    thread::sleep(Duration::from_millis(1500)); // build up pre-roll

    let now = Utc::now();
    let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
    let send = |p: String| tx.send_to(p.as_bytes(), addr).unwrap();
    send(packet(now, "UT0UM"));
    send(packet(now, "UT0UM")); // duplicate broadcast: ignored
    send(packet(now, "DL1ABC").replace("contactinfo", "contactreplace")); // edit: ignored
    send(packet(now - TimeDelta::minutes(5), "OLD1")); // stale: ignored
    send(packet(now, "RELAY").replace("<IsOriginal>True", "<IsOriginal>False")); // another station's: ignored
    send(packet(now, "G4XYZ").replace("<radionr>1", "<radionr>2"));
    engine.record_now();
    engine.record_now(); // same second: a file of its own
    thread::sleep(Duration::from_millis(3000));

    let year_dir = |d: &str| dir.join(format!("{d}_{}", now.format("%Y")));
    let stamp = now.format("%Y%m%d_%H%M%S");
    let expect = [
        year_dir("OKOMDX_DX").join(format!("UT0UM_de_K3IT_OKOMDX_DX_CW_{stamp}Z_14MHz.mp3")),
        year_dir("OKOMDX_DX").join(format!("G4XYZ_de_K3IT_OKOMDX_DX_CW_{stamp}Z_14MHz.mp3")),
    ];
    for f in &expect {
        let size = std::fs::metadata(f).map(|m| m.len()).unwrap_or(0);
        // 2 s of 32 kbps audio is ~8 kB; an empty file is just the ID3 tag.
        assert!(size > 6000, "{} is {size} bytes", f.display());
    }
    let files = |d: PathBuf, prefix: &str| {
        let names = std::fs::read_dir(d).into_iter().flatten().flatten().map(|e| e.file_name());
        names.filter(|n| n.to_string_lossy().starts_with(prefix)).count()
    };
    assert_eq!(files(year_dir("OKOMDX_DX"), ""), 2, "only the two valid QSOs are recorded");
    assert_eq!(files(year_dir("AUDIO"), "HOTKEY"), 2, "each record_now writes a clip");

    let clips: Vec<_> = engine.events_since(0).into_iter().filter_map(|e| e.clip).collect();
    assert_eq!(clips.iter().filter(|c| c.secs.is_some()).count(), 4);
    assert!(clips.iter().filter(|c| c.secs.is_some()).all(|c| c.path.is_file() && c.secs.unwrap() > 1.0));
    assert_eq!(engine.pending(), 0);

    // A call corrected in the log, as N1MM sends it: the recording gets the right name.
    let fixed = expect[0].with_file_name(format!("UT0UN_de_K3IT_OKOMDX_DX_CW_{stamp}Z_14MHz.mp3"));
    let old = format!("<oldtimestamp>{}</oldtimestamp><oldcall>UT0UM</oldcall>", now.format("%Y-%m-%d %H:%M:%S"));
    send(packet(now, "UT0UM").replace("contactinfo", "contactdelete"));
    send(packet(now, "UT0UN").replace("</contactinfo>", &format!("{old}</contactinfo>")).replace("info>", "replace>"));
    within(10, || !expect[0].exists());
    assert!(fixed.is_file() && expect[1].is_file());
    assert_eq!(files(year_dir("OKOMDX_DX"), ""), 2, "still one file for each QSO");

    // Quitting ends the hourly file cleanly; about 6 s of 32 kbps audio is ~24 kB.
    engine.shutdown(true);
    let hourly: Vec<_> = clips.iter().filter(|c| c.secs.is_none()).map(|c| c.path.clone()).collect();
    assert_eq!(hourly.len(), 1, "{clips:?}");
    let size = std::fs::metadata(&hourly[0]).map(|m| m.len()).unwrap_or(0);
    assert!(size > 16000, "{} is {size} bytes", hourly[0].display());

    let log: Vec<String> = engine.events_since(0).into_iter().map(|e| e.text).collect();
    assert!(log.iter().any(|t| t.contains("OLD1") && t.contains("ignored")), "{log:?}");
    assert!(log.iter().any(|t| t.contains("RELAY") && t.contains("relayed")), "{log:?}");
    assert!(log.iter().any(|t| t == "continuous: stopped"), "{log:?}");
    assert!(!log.iter().any(|t| t.contains("SILENT") || t.contains("FAILED") || t.contains("lost")), "{log:?}");

    // The two QSO clips reach the site, one of them again after the correction; the hotkey clips
    // never do.
    let lower = |p: &PathBuf| p.file_name().unwrap().to_string_lossy().to_lowercase();
    let want = [lower(&expect[1]), lower(&fixed)]; // G4XYZ sorts first
    within(10, || server.files() == want);
    thread::sleep(Duration::from_millis(200));
    assert_eq!(server.files(), want);
    let puts = server.seen("put");
    assert_eq!(puts.len(), 3, "{:?}", puts.iter().map(|p| &p.path).collect::<Vec<_>>());
    assert!(puts.iter().all(|p| !p.path.contains("hotkey")));
    uploader.stop();
    std::fs::remove_dir_all(dir).ok();
}
