//! Fixed-size stereo audio ring indexed by an absolute frame counter, with a wall-clock anchor
//! that maps UTC time to frame numbers.

use chrono::{DateTime, TimeDelta, Utc};
use std::sync::atomic::{AtomicU64, Ordering};

pub type Frame = [i16; 2];

pub struct Ring {
    buf: Vec<Frame>,
    written: u64,
    rate: u32,
    secs: u32,
    /// First frame number that holds audio (only `grow` moves it).
    floor: u64,
    anchor: Option<(DateTime<Utc>, u64)>,
    id: u64,
}

impl Ring {
    pub fn new(rate: u32, secs: u32) -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let len = (rate as usize * secs as usize).max(1);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        Self { buf: vec![[0; 2]; len], written: 0, rate, secs, floor: 0, anchor: None, id }
    }

    /// Differs between rings, so a reader can tell that the ring was replaced (new device rate).
    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    pub fn secs(&self) -> u32 {
        self.secs
    }

    /// A buffer for `secs` seconds at `rate`, with its memory already touched so that `grow_into`
    /// is quick. Allocate it before taking the ring's lock.
    pub fn buffer(rate: u32, secs: u32) -> Vec<Frame> {
        let mut buf = Vec::new();
        buf.resize((rate as usize * secs as usize).max(1), [0; 2]);
        buf
    }

    /// Makes room for `secs` seconds, keeping the audio and frame numbers. Never shrinks, so clips
    /// that are still waiting to be written keep their audio.
    pub fn grow(&mut self, secs: u32) {
        self.grow_into(Vec::new(), secs);
    }

    /// `grow`, using `buf` from `Ring::buffer` (replaced if it does not fit this ring).
    pub fn grow_into(&mut self, mut buf: Vec<Frame>, secs: u32) {
        if secs <= self.secs {
            return;
        }
        if buf.len() != (self.rate as usize * secs as usize).max(1) {
            buf = Self::buffer(self.rate, secs);
        }
        self.floor = self.oldest();
        let (a, b) = self.slices(self.floor, self.written);
        let len = buf.len();
        let at = (self.floor % len as u64) as usize;
        copy_in(&mut buf, at, a);
        copy_in(&mut buf, (at + a.len()) % len, b);
        (self.buf, self.secs) = (buf, secs);
    }

    /// Total frames ever written (the frame number of the next write).
    pub fn written(&self) -> u64 {
        self.written
    }

    /// Oldest frame number still held.
    pub fn oldest(&self) -> u64 {
        self.written.saturating_sub(self.buf.len() as u64).max(self.floor)
    }

    /// Appends frames. `now` is the time the last frame was captured, and becomes the clock anchor.
    pub fn push(&mut self, frames: impl IntoIterator<Item = Frame>, now: DateTime<Utc>) {
        let len = self.buf.len() as u64;
        for f in frames {
            self.buf[(self.written % len) as usize] = f;
            self.written += 1;
        }
        self.anchor = Some((now, self.written));
    }

    /// After an outage (the device was reopened), fills the time since the last block with
    /// silence, so frame numbers keep following the clock and older audio stays where it was.
    pub fn fill_gap(&mut self, now: DateTime<Utc>) {
        let Some((at, _)) = self.anchor else { return };
        let missing = (now - at).num_milliseconds().max(0) as u64 * self.rate as u64 / 1000;
        self.push(std::iter::repeat_n([0; 2], missing.min(self.buf.len() as u64) as usize), now);
    }

    /// Frame number that was (or will be) captured at wall-clock time `t`; times before the
    /// first frame map to 0. `None` until audio has arrived.
    pub fn frame_at(&self, t: DateTime<Utc>) -> Option<u64> {
        let (at, frame) = self.anchor?;
        let delta = (t - at).num_milliseconds() * self.rate as i64 / 1000;
        Some((frame as i64 + delta).max(0) as u64)
    }

    /// When a frame was (or will be) captured. `None` until audio has arrived.
    pub fn time_at(&self, frame: u64) -> Option<DateTime<Utc>> {
        let (at, anchor) = self.anchor?;
        Some(at + frames_to_time(frame as i64 - anchor as i64, self.rate))
    }

    /// Copies frames `[from, to)`, clamped to what the ring holds.
    pub fn read(&self, from: u64, to: u64) -> Vec<Frame> {
        let (from, to) = (from.max(self.oldest()), to.min(self.written));
        if from >= to {
            return Vec::new();
        }
        let (a, b) = self.slices(from, to);
        [a, b].concat()
    }

    /// Frames `[from, to)`, which must be held, as the two contiguous pieces of the buffer.
    fn slices(&self, from: u64, to: u64) -> (&[Frame], &[Frame]) {
        let (start, n) = ((from % self.buf.len() as u64) as usize, (to - from) as usize);
        match self.buf[start..].split_at_checked(n) {
            Some((a, _)) => (a, &[]),
            None => (&self.buf[start..], &self.buf[..start + n - self.buf.len()]),
        }
    }

    /// Peak levels (left, right) of the last `frames` frames in dBFS, or silence if they are old:
    /// the input gives nothing more.
    pub fn levels(&self, frames: u64, now: DateTime<Utc>) -> [f32; 2] {
        let old = self.anchor.is_none_or(|(at, _)| (now - at).num_milliseconds() > 1000);
        let from = self.written.saturating_sub(if old { 0 } else { frames });
        let frames = self.read(from, self.written);
        [0, 1].map(|ch| peak_db(frames.iter().map(|f| &f[ch])))
    }
}

/// How long this many frames take.
pub fn frames_to_time(frames: i64, rate: u32) -> TimeDelta {
    TimeDelta::microseconds(frames * 1_000_000 / rate as i64)
}

/// Copies `src` into `buf` from index `at`, wrapping around; `src` must fit.
fn copy_in(buf: &mut [Frame], at: usize, src: &[Frame]) {
    let (head, tail) = src.split_at(src.len().min(buf.len() - at));
    buf[at..at + head.len()].copy_from_slice(head);
    buf[..tail.len()].copy_from_slice(tail);
}

/// Peak level in dBFS (about -90 for digital silence).
pub fn peak_db<'a>(samples: impl Iterator<Item = &'a i16>) -> f32 {
    let peak = samples.map(|s| s.unsigned_abs()).max().unwrap_or(0).max(1);
    20.0 * (peak as f32 / 32768.0).log10()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;

    fn ramp(n: i16) -> impl Iterator<Item = Frame> {
        (0..n).map(|i| [i, -i])
    }

    #[test]
    fn wraps_and_clamps() {
        let mut r = Ring::new(10, 1); // 10 frames
        r.push(ramp(25), Utc::now());
        assert_eq!((r.oldest(), r.written()), (15, 25));
        let got = r.read(0, 100);
        assert_eq!(got.len(), 10);
        assert_eq!(got[0], [15, -15]);
        assert_eq!(got[9], [24, -24]);
        assert_eq!(r.read(20, 22), vec![[20, -20], [21, -21]]);
    }

    #[test]
    fn grows_without_losing_audio() {
        let mut r = Ring::new(10, 1);
        r.push(ramp(25), Utc::now());
        r.grow(3);
        assert_eq!((r.oldest(), r.written(), r.secs()), (15, 25, 3));
        assert_eq!(r.read(0, 100)[0], [15, -15]);
        r.push(ramp(22), Utc::now());
        assert_eq!((r.oldest(), r.written()), (17, 47));
        assert_eq!(r.read(0, 26), [17, 18, 19, 20, 21, 22, 23, 24, 0].map(|i| [i, -i]));
        r.grow(1);
        assert_eq!(r.secs(), 3);
        // Grow again while the data wraps around the end of the buffer.
        r.grow(7);
        let want: Vec<_> = (17..25).chain(0..22).map(|i| [i, -i]).collect();
        assert_eq!((r.oldest(), r.written(), r.read(0, 100)), (17, 47, want));
        // 70 frames now: the old 30 and 40 new ones, the oldest from before both grows.
        r.push(ramp(40), Utc::now());
        let want: Vec<_> = (17..25).chain(0..22).chain(0..40).map(|i| [i, -i]).collect();
        assert_eq!((r.oldest(), r.read(0, 100)), (17, want));
    }

    #[test]
    fn fills_an_outage_with_silence() {
        let t = Utc::now();
        let mut r = Ring::new(100, 10);
        r.fill_gap(t); // nothing to fill before the first block
        assert_eq!(r.written(), 0);
        r.push(ramp(50), t);
        r.fill_gap(t + TimeDelta::seconds(2));
        assert_eq!((r.written(), r.frame_at(t + TimeDelta::seconds(2))), (250, Some(250)));
        assert_eq!(r.read(49, 51), [[49, -49], [0, 0]]);
        assert_eq!(r.frame_at(t), Some(50), "older audio keeps its time");
        // A very long outage fills at most one buffer.
        r.fill_gap(t + TimeDelta::hours(1));
        assert_eq!(r.written(), 1250);
    }

    #[test]
    fn maps_time_to_frames() {
        let mut r = Ring::new(1000, 5);
        assert_eq!(r.frame_at(Utc::now()), None);
        let t = Utc::now();
        r.push(ramp(3000), t);
        assert_eq!(r.frame_at(t), Some(3000));
        assert_eq!(r.frame_at(t - TimeDelta::seconds(2)), Some(1000));
        assert_eq!(r.frame_at(t + TimeDelta::milliseconds(500)), Some(3500));
        assert_eq!(r.frame_at(t - TimeDelta::seconds(10)), Some(0));
    }

    #[test]
    fn peak_level() {
        let (mut r, t) = (Ring::new(100, 1), Utc::now());
        r.push([[0, 0], [i16::MIN, 5], [0, 0]], t);
        let [left, right] = r.levels(3, t);
        assert_eq!(left, 0.0);
        assert!((-77.0..-76.0).contains(&right), "each channel has its own level: {right}");
        assert!(r.levels(1, t).iter().all(|db| *db < -90.0));
        let later = r.levels(3, t + TimeDelta::seconds(2));
        assert!(later.iter().all(|db| *db < -90.0), "the input has stopped");
    }
}
