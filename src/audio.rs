//! Audio capture into the ring. A dedicated thread owns the stream, reopens it when the device
//! fails (unplugged, driver reset) and switches devices on request.

use crate::{engine::lock, ring::Ring};
use anyhow::{Result, anyhow, bail};
use chrono::Utc;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{ErrorKind, FromSample, Sample, SampleFormat, SizedSample};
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
    if let Some(i) = hits.iter().position(|d| d.to_string() == sel) {
        return Ok(hits.swap_remove(i)); // a full name wins over names that merely contain it
    }
    match hits.len() {
        1 => Ok(hits.remove(0)),
        0 => bail!("no input device matching \"{sel}\" (use -q to list)"),
        _ => bail!("\"{sel}\" matches several devices, use its index (see -q)"),
    }
}

fn open(sel: Option<&str>, ring: &Arc<Mutex<Ring>>, failed: mpsc::Sender<Msg>) -> Result<(cpal::Stream, String)> {
    let dev = find(sel)?;
    let name = dev.to_string();
    let cfg = dev.default_input_config()?;
    let (rate, ch) = (cfg.sample_rate(), cfg.channels() as usize);
    {
        // Keep the buffered audio (the pre-roll of waiting clips) unless the rate changed.
        let mut ring = lock(ring);
        if ring.rate() == rate {
            ring.fill_gap(Utc::now());
        } else {
            *ring = Ring::new(rate, ring.secs());
        }
    }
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
            // These leave the stream running; reopening would throw away the buffered audio.
            if matches!(e.kind(), ErrorKind::Xrun | ErrorKind::RealtimeDenied | ErrorKind::DeviceChanged) {
                return log::debug!("audio stream: {e}");
            }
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

/// What happened to the audio input while running.
#[derive(Debug, PartialEq)]
pub enum Notice {
    /// Nothing is being recorded: why.
    Lost(String),
    /// Recording again after an interruption, from this device (perhaps another one, when the
    /// system default is used).
    Back(String),
}

/// Turns the results of opening the device into notices: one when the input is lost, not one for
/// each retry, and one when it is back.
#[derive(Default)]
struct Health {
    /// The running stream failed, and has not been reopened yet.
    failed: bool,
    /// Whether the last attempt to open the device failed. `None` before the first.
    lost: Option<bool>,
}

impl Health {
    fn opened(&mut self, name: &str) -> Option<Notice> {
        let back = self.lost == Some(true) || self.failed;
        *self = Self { failed: false, lost: Some(false) };
        back.then(|| Notice::Back(name.into()))
    }

    fn not_opened(&mut self, why: &str) -> Option<Notice> {
        (self.lost.replace(true) == Some(false)).then(|| Notice::Lost(why.into()))
    }
}

/// Handle to the capture thread.
pub struct Capture {
    pub tx: mpsc::Sender<Msg>,
    /// Current device description, or the last error.
    pub device: Arc<Mutex<String>>,
}

/// Opens the selected device and keeps it open, retrying while it fails. Also returns the result
/// of the first attempt.
/// `notice` hears when the input is lost and when recording goes on, but not of the first attempt
/// or of a device switch that worked.
pub fn spawn(
    sel: Option<String>,
    ring: Arc<Mutex<Ring>>,
    notice: impl Fn(Notice) + Send + 'static,
) -> (Capture, Result<()>) {
    let (tx, rx) = mpsc::channel();
    let (first_tx, first_rx) = mpsc::channel();
    let device = Arc::new(Mutex::new(String::new()));
    let (dev, tx2) = (Arc::clone(&device), tx.clone());
    std::thread::spawn(move || {
        let mut sel = sel;
        let mut first = Some(first_tx);
        let mut stream = None;
        let mut health = Health::default();
        loop {
            match open(sel.as_deref(), &ring, tx2.clone()) {
                Ok((s, name)) => {
                    log::info!("recording from {name}");
                    if let Some(n) = health.opened(&name) {
                        notice(n);
                    }
                    *lock(&dev) = name;
                    stream = Some(s);
                    first.take().map(|f| f.send(Ok(())));
                }
                Err(e) => {
                    let text = format!("{e:#}");
                    *lock(&dev) = format!("error: {text}");
                    if let Some(n) = health.not_opened(&text) {
                        notice(n);
                    }
                    if let Some(f) = first.take() {
                        f.send(Err(e)).ok();
                    }
                }
            }
            // After a failure retry every 2 s; otherwise wait for a request.
            let msg = if stream.is_some() { rx.recv().ok() } else { rx.recv_timeout(Duration::from_secs(2)).ok() };
            // A failing stream may report several errors; handle everything queued at once.
            let mut failed = false;
            for m in msg.into_iter().chain(rx.try_iter()) {
                match m {
                    Msg::Select(s) => sel = s,
                    Msg::Failed => failed = true,
                }
            }
            stream = None; // drops (closes) the old stream before reopening
            if failed {
                health.failed = true;
                std::thread::sleep(Duration::from_secs(1)); // a device that keeps failing must not spin
            }
        }
    });
    let first = first_rx.recv().unwrap_or_else(|e| Err(e.into()));
    (Capture { tx, device }, first)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notices_a_lost_input_once() {
        let mut h = Health::default();
        assert_eq!(h.opened("USB"), None);
        assert_eq!(h.opened("USB 2"), None); // switched in the GUI
        h.failed = true;
        assert_eq!(h.not_opened("gone"), Some(Notice::Lost("gone".into())));
        assert_eq!(h.not_opened("gone"), None); // retries
        assert_eq!(h.opened("USB"), Some(Notice::Back("USB".into())));
        assert_eq!(h.opened("USB"), None);
        // A glitch, or the system default moving to another device: open again at once.
        h.failed = true;
        assert_eq!(h.opened("Laptop mic"), Some(Notice::Back("Laptop mic".into())));
    }

    #[test]
    fn no_notice_for_a_bad_input_at_startup() {
        let mut h = Health::default();
        assert_eq!(h.not_opened("none"), None); // reported by the startup itself
        assert_eq!(h.not_opened("none"), None);
        assert_eq!(h.opened("USB"), Some(Notice::Back("USB".into())));
    }
}
