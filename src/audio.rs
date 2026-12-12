//! Audio capture into the ring. A dedicated thread owns the stream, reopens it when the device
//! fails (unplugged, driver reset) and switches devices on request.

use crate::{engine::lock, ring::Ring};
use anyhow::{Result, anyhow, bail};
use chrono::Utc;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

/// Names of the input devices, in the order `--device <index>` uses.
pub fn inputs() -> Vec<String> {
    let host = cpal::default_host();
    host.input_devices().map(|d| d.map(|d| d.to_string()).collect()).unwrap_or_default()
}

/// Finds a device by index, case-insensitive name substring, or the system default.
fn find(sel: Option<&str>) -> Result<cpal::Device> {
    let host = cpal::default_host();
    let Some(sel) = sel.filter(|s| !s.is_empty()) else {
        return host.default_input_device().ok_or_else(|| anyhow!("no default input device"));
    };
    let mut devs = host.input_devices()?;
    if let Ok(i) = sel.parse::<usize>() {
        return devs.nth(i).ok_or_else(|| anyhow!("no input device #{i}"));
    }
    let want = sel.to_lowercase();
    let mut hits: Vec<_> = devs.filter(|d| d.to_string().to_lowercase().contains(&want)).collect();
    match hits.len() {
        1 => Ok(hits.remove(0)),
        0 => bail!("no input device matching \"{sel}\" (use -q to list)"),
        _ => bail!("\"{sel}\" matches several devices, use its index (see -q)"),
    }
}

fn open(
    sel: Option<&str>,
    ring: &Arc<Mutex<Ring>>,
    secs: u32,
    failed: mpsc::Sender<Msg>,
) -> Result<(cpal::Stream, String)> {
    let dev = find(sel)?;
    let name = dev.to_string();
    let cfg = dev.default_input_config()?;
    let (rate, ch) = (cfg.sample_rate(), cfg.channels() as usize);
    *lock(ring) = Ring::new(rate, secs);
    let stream = match cfg.sample_format() {
        SampleFormat::I16 => build::<i16>(&dev, cfg.config(), ch, ring, failed),
        SampleFormat::I32 => build::<i32>(&dev, cfg.config(), ch, ring, failed),
        SampleFormat::F32 => build::<f32>(&dev, cfg.config(), ch, ring, failed),
        SampleFormat::U16 => build::<u16>(&dev, cfg.config(), ch, ring, failed),
        f => bail!("unsupported sample format {f}"),
    }?;
    stream.play()?;
    Ok((stream, format!("{name} ({rate} Hz, {ch} ch)")))
}

fn build<T>(
    dev: &cpal::Device,
    cfg: cpal::StreamConfig,
    ch: usize,
    ring: &Arc<Mutex<Ring>>,
    failed: mpsc::Sender<Msg>,
) -> Result<cpal::Stream>
where
    T: SizedSample,
    i16: FromSample<T>,
{
    let ring = Arc::clone(ring);
    let right = ch.min(2) - 1; // mono devices feed both channels
    let stream = dev.build_input_stream(
        cfg,
        move |data: &[T], _: &_| {
            let frames = data.chunks_exact(ch).map(|f| [i16::from_sample(f[0]), i16::from_sample(f[right])]);
            lock(&ring).push(frames, Utc::now());
        },
        move |e| {
            log::warn!("audio stream error: {e}");
            failed.send(Msg::Failed).ok();
        },
        None,
    )?;
    Ok(stream)
}

pub enum Msg {
    /// Switch to another device (index, name substring, or `None` for the default).
    Select(Option<String>),
    Failed,
}

/// Handle to the capture thread.
pub struct Capture {
    pub tx: mpsc::Sender<Msg>,
    /// Current device description, or the last error.
    pub device: Arc<Mutex<String>>,
}

/// Opens the selected device and keeps it open. Fails only if the first open fails.
pub fn spawn(sel: Option<String>, ring: Arc<Mutex<Ring>>, secs: u32) -> Result<Capture> {
    let (tx, rx) = mpsc::channel();
    let (first_tx, first_rx) = mpsc::channel();
    let device = Arc::new(Mutex::new(String::new()));
    let (dev, tx2) = (Arc::clone(&device), tx.clone());
    std::thread::spawn(move || {
        let mut sel = sel;
        let mut first = Some(first_tx);
        let mut stream = None;
        loop {
            match open(sel.as_deref(), &ring, secs, tx2.clone()) {
                Ok((s, name)) => {
                    log::info!("recording from {name}");
                    *lock(&dev) = name;
                    stream = Some(s);
                    first.take().map(|f| f.send(Ok(())));
                }
                Err(e) => {
                    *lock(&dev) = format!("error: {e:#}");
                    if let Some(f) = first.take() {
                        f.send(Err(e)).ok();
                        return;
                    }
                }
            }
            // After a failure retry every 2 s; otherwise wait for a request.
            let msg = if stream.is_some() { rx.recv().ok() } else { rx.recv_timeout(Duration::from_secs(2)).ok() };
            // A failing stream may report several errors; handle everything queued at once.
            for m in msg.into_iter().chain(rx.try_iter()) {
                if let Msg::Select(s) = m {
                    sel = s;
                }
            }
            stream = None; // drops (closes) the old stream before reopening
        }
    });
    first_rx.recv()??;
    Ok(Capture { tx, device })
}
