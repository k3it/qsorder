//! Audio capture into the ring. A dedicated thread owns the stream. It opens the input again when
//! the device fails (unplugged, driver reset) or gives no more audio, and switches devices on
//! request.
//!
//! The system's default input can change at any time on Windows, for example to a headset that was
//! just plugged in. Until the first QSO is logged, the recording moves along: the radio is often
//! switched on after qsorder. From then on it stays with the device it has.

use crate::{crash, engine::lock, ring::Ring};
use anyhow::{Context, Result, anyhow, bail};
use chrono::Utc;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{ErrorKind, FromSample, Sample, SampleFormat, SizedSample};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

/// How often the capture thread looks at its input.
const TICK: Duration = secs(1);
/// After this many looks without new audio the input counts as lost, whatever the system says.
const NO_AUDIO: u32 = 5;
/// Between two tries to open an input.
const RETRY: Duration = secs(2);
/// After a stream failed: a device that keeps failing must not spin.
const COOL_DOWN: Duration = secs(1);
/// How long the device that recording began with may be gone before the system's default takes
/// over, and how often to look whether it is back (less often if it then cannot be opened).
const PATIENCE: Duration = secs(10);
const LOOK: Duration = secs(5);
const LONGEST_LOOK: Duration = secs(300);

/// Tests run faster.
const fn secs(n: u64) -> Duration {
    Duration::from_millis(n * if cfg!(test) { 25 } else { 1000 })
}

/// Names of the input devices, in the order `--device <index>` uses.
pub fn inputs() -> Vec<String> {
    let host = cpal::default_host();
    host.input_devices().map(|d| d.map(|d| d.to_string()).collect()).unwrap_or_default()
}

/// Which input to open.
enum Which<'a, Id> {
    /// Index or name substring.
    Named(&'a str),
    /// The system's default.
    Default,
    This(&'a Id),
}

/// The sound system, as far as the capture thread needs it. The tests have one of their own.
trait Inputs {
    type Stream;
    type Id: Clone + PartialEq;

    /// The device that is the system's default now, where that can change while it is in use.
    fn default(&self) -> Option<(Self::Id, String)>;

    fn is_there(&self, id: &Self::Id) -> bool;

    /// Opens an input, which fills `ring` from then on and calls `failed` when it breaks. Also
    /// returns its description.
    fn open(
        &self,
        which: Which<Self::Id>,
        ring: &Arc<Mutex<Ring>>,
        failed: impl Fn() + Send + 'static,
    ) -> Result<(Self::Stream, String)>;
}

struct Cpal;

impl Inputs for Cpal {
    type Stream = cpal::Stream;
    type Id = cpal::DeviceId;

    fn default(&self) -> Option<(cpal::DeviceId, String)> {
        // Elsewhere a stream stays with its device, or the sound server does this.
        let dev = cfg!(windows).then(|| cpal::default_host().default_input_device()).flatten()?;
        Some((dev.id().ok()?, dev.to_string()))
    }

    fn is_there(&self, id: &cpal::DeviceId) -> bool {
        cpal::default_host().device_by_id(id).is_some()
    }

    fn open(
        &self,
        which: Which<cpal::DeviceId>,
        ring: &Arc<Mutex<Ring>>,
        failed: impl Fn() + Send + 'static,
    ) -> Result<(cpal::Stream, String)> {
        let dev = match which {
            Which::Named(sel) => find(Some(sel)),
            Which::Default => find(None),
            Which::This(id) => cpal::default_host().device_by_id(id).context("the device is gone"),
        }?;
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
        Ok((stream, format!("{dev} ({rate} Hz, {ch} ch)")))
    }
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

fn build<T>(
    dev: &cpal::Device,
    cfg: cpal::StreamConfig,
    ch: usize,
    ring: &Arc<Mutex<Ring>>,
    failed: impl Fn() + Send + 'static,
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
            failed();
        },
        None,
    )?;
    Ok(stream)
}

pub enum Msg {
    /// Switch to another device (index, name substring, or `None` for the default).
    Select(Option<String>),
    /// The stream with this number broke.
    Failed(u64),
}

/// What happened to the audio input.
#[derive(Clone, Debug, PartialEq)]
pub enum Notice {
    /// Nothing is being recorded: why.
    Lost(String),
    /// Recording again after an interruption, from this device.
    Back(String),
    /// The system's default input is another one now, and the recording has moved to it.
    Moved(String),
    /// The system's default input is another one now, but the recording stays where it is.
    Stays { default: String, input: String },
    /// The device that recording began with is gone: recording from the system's default until it
    /// is back.
    Away { from: String, input: String },
}

/// Handle to the capture thread.
pub struct Capture {
    pub tx: mpsc::Sender<Msg>,
    /// Current device description, or the last error.
    pub device: Arc<Mutex<String>>,
}

/// Opens the selected device and keeps it open, retrying while it fails. Also returns the result
/// of the first attempt.
/// `logging` tells whether QSOs have been logged: from then on the system's default input stays
/// the device it is. `notice` hears what happens to the input, but not of a start or a device
/// switch that worked.
pub fn spawn(
    sel: Option<String>,
    ring: Arc<Mutex<Ring>>,
    logging: impl Fn() -> bool + Send + 'static,
    notice: impl Fn(Notice) + Send + 'static,
) -> (Capture, Result<()>) {
    let (first_tx, first_rx) = mpsc::channel();
    let capture = Input::spawn(Cpal, sel, ring, logging, notice, first_tx);
    let first = first_rx.recv().unwrap_or_else(|e| Err(e.into()));
    (capture, first)
}

/// The capture thread's state.
struct Input<I: Inputs> {
    inputs: I,
    ring: Arc<Mutex<Ring>>,
    tx: mpsc::Sender<Msg>,
    rx: mpsc::Receiver<Msg>,
    device: Arc<Mutex<String>>,
    logging: Box<dyn Fn() -> bool + Send>,
    notice: Box<dyn Fn(Notice) + Send>,
    /// Hears the result of the first attempt.
    first: Option<mpsc::Sender<Result<()>>>,
    /// What the settings ask for; `None` for the system's default.
    sel: Option<String>,
    /// With the system's default, where it can change: the device it was when recording began.
    home: Option<(I::Id, String)>,
    /// `home` cannot be opened, since then.
    gone: Option<Instant>,
    /// Recording from another device than `home`, and how often to look for it.
    away: bool,
    look: Duration,
    /// The changed default that `Notice::Stays` told about.
    told: Option<I::Id>,
    /// Of the current stream; messages about older ones do not count.
    number: u64,
    /// Nothing is being recorded, and `notice` knows.
    lost: bool,
    /// The recording was interrupted, and `notice` will hear when it is back.
    interrupted: bool,
    /// To tell once audio arrives, instead of `Notice::Back`.
    news: Option<Notice>,
}

impl<I: Inputs + Send + 'static> Input<I>
where
    I::Id: Send,
{
    fn spawn(
        inputs: I,
        sel: Option<String>,
        ring: Arc<Mutex<Ring>>,
        logging: impl Fn() -> bool + Send + 'static,
        notice: impl Fn(Notice) + Send + 'static,
        first: mpsc::Sender<Result<()>>,
    ) -> Capture {
        let (tx, rx) = mpsc::channel();
        let device = Arc::new(Mutex::new(String::new()));
        let capture = Capture { tx: tx.clone(), device: Arc::clone(&device) };
        let mut input = Input {
            inputs,
            ring,
            tx,
            rx,
            device,
            logging: Box::new(logging),
            notice: Box::new(notice),
            first: Some(first),
            sel,
            home: None,
            gone: None,
            away: false,
            look: LOOK,
            told: None,
            number: 0,
            lost: false,
            interrupted: false,
            news: None,
        };
        let run = move || {
            while let Err(e) = crash::catch(|| input.run()) {
                input.lose(format!("{e:#}"));
                std::thread::sleep(RETRY);
            }
        };
        std::thread::Builder::new().name("audio input".into()).spawn(run).expect("a thread can be started");
        capture
    }

    fn run(&mut self) {
        loop {
            match self.open() {
                // The stream closes at the end of this arm, before the next one opens.
                Ok((_stream, name, id)) => self.record(&name, id),
                Err(e) => {
                    let why = format!("{e:#}");
                    if let Some(f) = self.first.take() {
                        f.send(Err(e)).ok();
                    }
                    self.lose(why);
                    if let Ok(m) = self.rx.recv_timeout(RETRY) {
                        self.hear(m);
                    }
                }
            }
        }
    }

    /// Opens the input to record from now. Also returns its description, and which device it is
    /// where that matters.
    fn open(&mut self) -> Result<(I::Stream, String, Option<I::Id>)> {
        self.number += 1;
        self.news = None;
        let start = |which| {
            let (tx, number) = (self.tx.clone(), self.number);
            self.inputs.open(which, &self.ring, move || drop(tx.send(Msg::Failed(number))))
        };
        if let Some(sel) = &self.sel {
            return start(Which::Named(sel)).map(|(stream, name)| (stream, name, None));
        }
        let default = self.inputs.default();
        let Some((home, home_name)) = self.home.clone().filter(|_| (self.logging)()) else {
            let Some((id, _)) = default else {
                return start(Which::Default).map(|(stream, name)| (stream, name, None));
            };
            let (stream, name) = start(Which::This(&id))?;
            if !self.lost && !self.interrupted && self.home.as_ref().is_some_and(|(old, _)| *old != id) {
                self.news = Some(Notice::Moved(name.clone()));
            }
            self.home = Some((id.clone(), name.clone()));
            return Ok((stream, name, Some(id)));
        };
        match start(Which::This(&home)) {
            Ok((stream, name)) => {
                (self.gone, self.look) = (None, LOOK);
                self.interrupted |= std::mem::take(&mut self.away);
                Ok((stream, name, Some(home)))
            }
            Err(e) => {
                let since = *self.gone.get_or_insert_with(Instant::now);
                let Some((id, _)) = default.filter(|(id, _)| *id != home && since.elapsed() > PATIENCE) else {
                    return Err(e.context(home_name));
                };
                let (stream, name) = start(Which::This(&id))?;
                if !std::mem::replace(&mut self.away, true) {
                    self.news = Some(Notice::Away { from: home_name, input: name.clone() });
                }
                Ok((stream, name, Some(id)))
            }
        }
    }

    /// Watches the open stream, and returns when the input must be opened again.
    fn record(&mut self, name: &str, id: Option<I::Id>) {
        log::info!("recording from {name}");
        if let Some(f) = self.first.take() {
            f.send(Ok(())).ok();
        }
        if !self.lost {
            *lock(&self.device) = name.to_owned();
        }
        let (mut seen, mut quiet, mut arrived) = (lock(&self.ring).written(), 0, false);
        let mut looked = Instant::now();
        loop {
            if let Ok(m) = self.rx.recv_timeout(TICK)
                && self.hear(m)
            {
                return;
            }
            let written = lock(&self.ring).written();
            if written != seen {
                (seen, quiet) = (written, 0);
                if !std::mem::replace(&mut arrived, true) {
                    self.arrived(name);
                }
            } else {
                quiet += 1;
                if quiet > NO_AUDIO {
                    return self.lose(format!("no audio arrives from {name}"));
                }
            }
            let Some((home, _)) = &self.home else { continue };
            if self.away {
                if looked.elapsed() > self.look {
                    looked = Instant::now();
                    if self.inputs.is_there(home) {
                        self.look = (self.look * 2).min(LONGEST_LOOK);
                        return;
                    }
                }
                continue;
            }
            match self.inputs.default() {
                Some((default, _)) if Some(&default) != id.as_ref() && !(self.logging)() => return,
                Some((default, default_name)) if Some(&default) != id.as_ref() => {
                    if self.told.as_ref() != Some(&default) {
                        (self.notice)(Notice::Stays { default: default_name, input: name.to_owned() });
                        self.told = Some(default);
                    }
                }
                _ => self.told = None,
            }
        }
    }

    /// Takes in a message, and those behind it. Whether the input must be opened again.
    fn hear(&mut self, first: Msg) -> bool {
        let (mut again, mut failed) = (false, false);
        // A failing stream may report several errors.
        for m in std::iter::once(first).chain(self.rx.try_iter().collect::<Vec<_>>()) {
            match m {
                Msg::Select(sel) => {
                    (self.sel, self.home, self.gone, self.away, self.told) = (sel, None, None, false, None);
                    again = true;
                }
                Msg::Failed(number) => failed |= number == self.number,
            }
        }
        if failed {
            self.interrupted = true;
            std::thread::sleep(COOL_DOWN);
        }
        again || failed
    }

    /// Audio arrives from the input.
    fn arrived(&mut self, name: &str) {
        *lock(&self.device) = name.to_owned();
        let back = std::mem::take(&mut self.lost) | std::mem::take(&mut self.interrupted);
        if let Some(n) = self.news.take().or(back.then(|| Notice::Back(name.to_owned()))) {
            (self.notice)(n);
        }
    }

    /// Nothing is being recorded. Tells it once, not for each try.
    fn lose(&mut self, why: String) {
        *lock(&self.device) = format!("error: {why}");
        if !std::mem::replace(&mut self.lost, true) {
            (self.notice)(Notice::Lost(why));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A sound system with made-up devices, which the tests plug in and out.
    #[derive(Clone, Default)]
    struct Fake(Arc<Mutex<Devices>>);

    #[derive(Default)]
    struct Devices {
        /// Those that are there, and whether audio comes from them.
        there: Vec<(&'static str, bool)>,
        /// The default that can change, as on Windows.
        default: Option<&'static str>,
        opened: Vec<&'static str>,
        /// Break the streams opened so far.
        fail: Vec<Box<dyn Fn() + Send>>,
    }

    /// Brings audio until it is dropped.
    struct Stream(Arc<AtomicBool>);

    impl Drop for Stream {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    impl Inputs for Fake {
        type Stream = Stream;
        type Id = &'static str;

        fn default(&self) -> Option<(&'static str, String)> {
            lock(&self.0).default.map(|d| (d, d.to_owned()))
        }

        fn is_there(&self, id: &&'static str) -> bool {
            lock(&self.0).there.iter().any(|(d, _)| d == id)
        }

        fn open(
            &self,
            which: Which<&'static str>,
            ring: &Arc<Mutex<Ring>>,
            failed: impl Fn() + Send + 'static,
        ) -> Result<(Stream, String)> {
            let want = match which {
                Which::Named(name) => name,
                Which::This(id) => *id,
                Which::Default => "USB",
            };
            let mut devices = lock(&self.0);
            let name = devices.there.iter().map(|d| d.0).find(|d| *d == want).with_context(|| format!("no {want}"))?;
            devices.opened.push(name);
            devices.fail.push(Box::new(failed));
            let stop = Arc::new(AtomicBool::new(false));
            let (me, ring, stopped) = (self.clone(), Arc::clone(ring), Arc::clone(&stop));
            std::thread::spawn(move || {
                while !stopped.load(Ordering::SeqCst) {
                    if lock(&me.0).there.contains(&(name, true)) {
                        lock(&ring).push([[1, 1]; 8], Utc::now());
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            });
            Ok((Stream(stop), name.to_owned()))
        }
    }

    struct Rig {
        fake: Fake,
        capture: Capture,
        first: Result<()>,
        logging: Arc<AtomicBool>,
        notices: Arc<Mutex<Vec<Notice>>>,
    }

    /// Starts the capture thread. `default`: the system's default is used, and can change.
    fn start(there: &[&'static str], default: Option<&'static str>) -> Rig {
        let there = there.iter().map(|d| (*d, true)).collect();
        let fake = Fake(Arc::new(Mutex::new(Devices { there, default, ..Default::default() })));
        let (logging, notices) = (Arc::new(AtomicBool::new(false)), Arc::new(Mutex::new(Vec::new())));
        let (l, n) = (Arc::clone(&logging), Arc::clone(&notices));
        let (tx, rx) = mpsc::channel();
        let sel = default.is_none().then(|| "USB".to_owned());
        let ring = Arc::new(Mutex::new(Ring::new(8000, 1)));
        let logging_now = move || l.load(Ordering::SeqCst);
        let capture = Input::spawn(fake.clone(), sel, ring, logging_now, move |x| lock(&n).push(x), tx);
        let first = rx.recv().unwrap();
        Rig { fake, capture, first, logging, notices }
    }

    impl Rig {
        fn set(&self, f: impl FnOnce(&mut Devices)) {
            f(&mut lock(&self.fake.0));
        }

        /// Breaks the current stream.
        fn fail(&self) {
            lock(&self.fake.0).fail.last().unwrap()();
        }

        /// Waits for the next notices, and a while longer for any that should not come.
        #[track_caller]
        fn told(&self, want: &[Notice]) {
            let until = Instant::now() + Duration::from_secs(10);
            while lock(&self.notices).len() < want.len() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(TICK * 3);
            assert_eq!(std::mem::take(&mut *lock(&self.notices)), want);
        }

        fn shown(&self) -> String {
            lock(&self.capture.device).clone()
        }
    }

    fn lost(why: &str) -> Notice {
        Notice::Lost(why.into())
    }

    fn back(name: &str) -> Notice {
        Notice::Back(name.into())
    }

    #[test]
    fn a_lost_input_is_told_once_and_opened_again() {
        let r = start(&["USB"], None);
        assert!(r.first.is_ok());
        r.told(&[]);
        assert_eq!(r.shown(), "USB");

        r.set(|d| d.there.clear());
        r.fail();
        r.told(&[lost("no USB")]);
        assert_eq!(r.shown(), "error: no USB");
        std::thread::sleep(RETRY * 3);
        r.told(&[]);
        r.set(|d| d.there.push(("USB", true)));
        r.told(&[back("USB")]);
        assert_eq!(r.shown(), "USB");
        // A glitch: open again at once.
        r.fail();
        r.told(&[back("USB")]);
    }

    #[test]
    fn an_input_that_gives_no_audio_counts_as_lost() {
        let r = start(&["USB"], None);
        r.told(&[]);
        r.set(|d| d.there[0].1 = false);
        r.told(&[lost("no audio arrives from USB")]);
        assert_eq!(r.shown(), "error: no audio arrives from USB");
        std::thread::sleep(TICK * (NO_AUDIO + 3));
        assert!(lock(&r.fake.0).opened.len() > 1, "it was opened again");
        r.told(&[]);
        r.set(|d| d.there[0].1 = true);
        r.told(&[back("USB")]);
    }

    #[test]
    fn a_bad_input_at_start_is_told_and_another_one_can_be_chosen() {
        let r = start(&["Line In"], None);
        assert_eq!(r.first.as_ref().unwrap_err().to_string(), "no USB");
        r.told(&[lost("no USB")]);
        r.capture.tx.send(Msg::Select(Some("Line In".into()))).unwrap();
        r.told(&[back("Line In")]);
        r.set(|d| d.there.push(("USB", true)));
        r.capture.tx.send(Msg::Select(Some("USB".into()))).unwrap();
        r.told(&[]);
        assert_eq!(r.shown(), "USB");
        // The stream that was closed for this one fails only now.
        let opened = lock(&r.fake.0).opened.len();
        lock(&r.fake.0).fail[0]();
        r.told(&[]);
        assert_eq!(lock(&r.fake.0).opened.len(), opened);
    }

    #[test]
    fn the_default_input_is_followed_until_the_first_qso() {
        let r = start(&["Mic", "USB"], Some("Mic"));
        r.told(&[]);
        assert_eq!(r.shown(), "Mic");
        // The radio is switched on.
        r.set(|d| d.default = Some("USB"));
        r.told(&[Notice::Moved("USB".into())]);
        assert_eq!(r.shown(), "USB");

        // A headset is plugged in after the first QSO.
        r.logging.store(true, Ordering::SeqCst);
        r.set(|d| {
            d.there.push(("Headset", true));
            d.default = Some("Headset");
        });
        r.told(&[Notice::Stays { default: "Headset".into(), input: "USB".into() }]);
        assert_eq!(r.shown(), "USB");

        // The radio is switched off, and on again.
        r.set(|d| d.there.retain(|(name, _)| *name != "USB"));
        r.fail();
        r.told(&[lost("USB: no USB"), Notice::Away { from: "USB".into(), input: "Headset".into() }]);
        assert_eq!(r.shown(), "Headset");
        r.set(|d| d.there.push(("USB", true)));
        r.told(&[back("USB")]);
        assert_eq!(r.shown(), "USB");
    }
}
