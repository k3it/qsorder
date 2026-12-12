//! End to end without a sound card: a feeder thread plays the capture callback's role, real UDP
//! packets go to the engine, and MP3 files must appear with real audio in them.

use chrono::{TimeDelta, Utc};
use qsorder::{config::Config, engine::Engine, ring::Ring};
use std::{
    net::UdpSocket,
    path::PathBuf,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

const RATE: u32 = 16000;
const PACKET: &str = include_str!("../test/udp-test-packet.xml");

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

#[test]
fn records_qsos_from_udp() {
    let dir = std::env::temp_dir().join(format!("qsorder-e2e-{}", std::process::id()));
    let cfg = Config { pre: 1, post: 1, so2r: true, dir: dir.clone(), ..Config::default() };
    let ring = Arc::new(Mutex::new(Ring::new(RATE, cfg.buffer_secs())));
    feeder(Arc::clone(&ring));
    let engine = Engine::new(cfg, ring);

    let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = sock.local_addr().unwrap();
    let e = Arc::clone(&engine);
    thread::spawn(move || e.listen(&sock, None));
    thread::sleep(Duration::from_millis(1500)); // build up pre-roll

    let now = Utc::now();
    let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
    let send = |p: String| tx.send_to(p.as_bytes(), addr).unwrap();
    send(packet(now, "UT0UM"));
    send(packet(now, "UT0UM")); // duplicate broadcast: ignored
    send(packet(now, "DL1ABC").replace("contactinfo", "contactreplace")); // edit: ignored
    send(packet(now - TimeDelta::minutes(5), "OLD1")); // stale: ignored
    send(packet(now, "G4XYZ").replace("<radionr>1", "<radionr>2"));
    engine.record_now();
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
    let files = |d: PathBuf| std::fs::read_dir(d).map(|r| r.count()).unwrap_or(0);
    assert_eq!(files(year_dir("OKOMDX_DX")), 2, "only the two valid QSOs are recorded");
    assert_eq!(files(year_dir("AUDIO")), 1, "record_now writes one HOTKEY clip");

    let clips: Vec<_> = engine.events_since(0).into_iter().filter_map(|e| e.clip).collect();
    assert_eq!(clips.len(), 3);
    assert!(clips.iter().all(|c| c.path.is_file() && c.secs.is_some_and(|s| s > 1.0)));
    assert_eq!(engine.pending(), 0);

    let log: Vec<String> = engine.events_since(0).into_iter().map(|e| e.text).collect();
    assert!(log.iter().any(|t| t.contains("OLD1") && t.contains("ignored")), "{log:?}");
    assert!(!log.iter().any(|t| t.contains("SILENT") || t.contains("FAILED")), "{log:?}");
    std::fs::remove_dir_all(dir).ok();
}
