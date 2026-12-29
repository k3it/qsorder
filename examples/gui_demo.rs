//! The GUI with synthetic band audio (two receivers, one in each channel) and fake QSOs, for working on the page without a radio:
//! `cargo run --example gui_demo`, then open http://127.0.0.1:8099/

use chrono::Utc;
use qsorder::{
    audio::Capture,
    config::{Config, Store},
    engine::{Engine, lock},
    ring::Ring,
    web::Gui,
};
use std::{
    f32::consts::TAU,
    sync::{Arc, Mutex, mpsc},
    thread,
    time::Duration,
};

const RATE: u32 = 48000;

/// Keying of `text` in dots: true = key down.
fn morse(text: &str) -> Vec<bool> {
    const CODES: [&str; 36] = [
        ".-", "-...", "-.-.", "-..", ".", "..-.", "--.", "....", "..", ".---", "-.-", ".-..", "--", "-.", "---",
        ".--.", "--.-", ".-.", "...", "-", "..-", "...-", ".--", "-..-", "-.--", "--..", "-----", ".----", "..---",
        "...--", "....-", ".....", "-....", "--...", "---..", "----.",
    ];
    let mut out = Vec::new();
    for c in text.bytes() {
        match c {
            b' ' => out.extend([false; 4]),
            _ => {
                let i = if c.is_ascii_digit() { 26 + c - b'0' } else { c - b'A' };
                for e in CODES[i as usize].bytes() {
                    out.extend(vec![true; if e == b'.' { 1 } else { 3 }]);
                    out.push(false);
                }
                out.extend([false; 2]);
            }
        }
    }
    out
}

fn main() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join("qsorder-gui-demo");
    // QSORDER_DEMO_LAN=1: remote access on, to try the secret link and live listening.
    let lan = std::env::var_os("QSORDER_DEMO_LAN").is_some();
    let remote_key = if lan { qsorder::config::new_key() } else { String::new() };
    let condensed = std::env::var_os("QSORDER_DEMO_CONDENSED").is_some();
    let cfg = Config {
        pre: if condensed { 12 } else { 6 },
        post: if condensed { 8 } else { 2 },
        // QSORDER_DEMO_CONDENSED=1: condensed recordings, and the hourly files to make them full again.
        condensed,
        continuous: condensed,
        dir: dir.join("clips"),
        gui_port: 8099,
        port: 12099,
        gui_lan: lan,
        remote_key: remote_key.clone(),
        ..Config::default()
    };
    let file = dir.join("config.json");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(&file, serde_json::to_vec(&cfg)?)?;
    let ring = Arc::new(Mutex::new(Ring::new(RATE, cfg.buffer_secs())));
    let engine = Engine::new(cfg, Arc::clone(&ring));

    // QSORDER_DEMO_MONO=1: the same audio in both channels, as from a mono input.
    let mono = std::env::var_os("QSORDER_DEMO_MONO").is_some();

    // Pitch (Hz), amplitude, speed (WPM), text; left and right in turn. The voice-like signal is a harmonic series.
    let signals = [
        (620.0, 0.12, 30.0, "CQ TEST K3IT K3IT  "),
        (905.0, 0.02, 25.0, "TU 5NN 05 UA6LV  "),
        (1130.0, 0.006, 36.0, "DL1ABC 5NN 14 14  "),
        (350.0, 0.03, 18.0, "CQ CQ DE W1AW  "),
    ];
    let signals = signals.map(|(hz, amp, wpm, text)| (hz, amp, 1.2 / wpm, morse(text), 0.0f32));
    thread::spawn(move || {
        let (start, mut n, mut seed, mut lp, mut signals) = (Utc::now(), 0u64, 1u32, 0.0f32, signals);
        loop {
            thread::sleep(Duration::from_millis(10));
            let now = Utc::now();
            let target = (now - start).num_milliseconds().max(0) as u64 * RATE as u64 / 1000;
            let block: Vec<_> = (n..target)
                .map(|i| {
                    let t = i as f64 / RATE as f64;
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    lp += 0.3 * ((seed >> 16) as f32 / 32768.0 - 1.0 - lp); // receiver-like noise
                    let mut s = [lp * 0.012, lp * 0.004];
                    for (i, (hz, amp, dot, keys, env)) in signals.iter_mut().enumerate() {
                        let on = keys[(t / *dot) as usize % keys.len()];
                        *env += (if on { *amp } else { 0.0 } - *env) / (0.004 * RATE as f32);
                        s[i % 2] += *env * ((t * *hz).fract() as f32 * TAU).sin();
                    }
                    if t % 24.0 > 14.0 {
                        // A "voice": harmonics of a wandering pitch (phase is its integral).
                        let phase = 140.0 * t - 25.0 / 2.1 * (t * 2.1).cos();
                        let syllable = (t * 11.0).sin().max(0.0) as f32;
                        for h in 3..20 {
                            s[1] += 0.012 * syllable * ((phase * h as f64).fract() as f32 * TAU).sin();
                        }
                    }
                    if mono {
                        s = [s[0] + s[1]; 2];
                    }
                    s.map(|s| (s * 32767.0) as i16)
                })
                .collect();
            n = target;
            lock(&ring).push(block, now);
        }
    });

    let e = Arc::clone(&engine);
    thread::spawn(move || {
        let xml = include_str!("../tests/udp-test-packet.xml").replace("<IsRunQSO>0", "<IsRunQSO>1");
        let radio = |sending: &str, key: &str| {
            let xml = format!(
                "<RadioInfo><StationName>POBEGUNCHIK</StationName><RadioNr>1</RadioNr><Freq>1402500</Freq>\
                 <IsTransmitting>{sending}</IsTransmitting><FunctionKeyCaption>{key}</FunctionKeyCaption></RadioInfo>"
            );
            e.on_packet(xml.as_bytes(), Utc::now());
        };
        for call in ["UT0UM", "DL1ABC", "W1AW/4", "JA1NUT", "G4XYZ"].into_iter().cycle() {
            thread::sleep(Duration::from_secs(3));
            radio("True", "F2 Exch");
            thread::sleep(Duration::from_secs(3));
            radio("True", "F3 Tu");
            let now = Utc::now();
            let ts = now.format("%Y-%m-%d %H:%M:%S").to_string();
            e.on_packet(xml.replace("2016-04-15 02:47:45", &ts).replace("UT0UM", call).as_bytes(), now);
            thread::sleep(Duration::from_secs(2));
            radio("False", "");
            thread::sleep(Duration::from_secs(15));
        }
    });
    let e = Arc::clone(&engine);
    thread::spawn(move || e.serve_udp());
    let e = Arc::clone(&engine);
    thread::spawn(move || e.continuous());

    let (tx, _rx) = mpsc::channel();
    let capture = Capture { tx, device: Arc::new(Mutex::new(format!("Demo receiver ({RATE} Hz, 2 ch)"))) };
    let (store, _) = Store::load(file, serde_json::Map::new());
    let listener = std::net::TcpListener::bind(if lan { "0.0.0.0:8099" } else { "127.0.0.1:8099" })?;
    println!("http://127.0.0.1:8099/");
    if let Some(ip) = lan.then(qsorder::web::lan_ip).flatten() {
        println!("remote: http://{ip}:8099/?key={remote_key}");
    }
    Gui::new(engine, capture, store, None).serve(&listener)
}
