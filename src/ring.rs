//! Fixed-size stereo audio ring indexed by an absolute frame counter, with a wall-clock anchor
//! that maps UTC time to frame numbers.

use chrono::{DateTime, Utc};

pub type Frame = [i16; 2];

pub struct Ring {
    buf: Vec<Frame>,
    written: u64,
    rate: u32,
    secs: u32,
    /// First frame number that holds audio (only `grow` moves it).
    floor: u64,
    anchor: Option<(DateTime<Utc>, u64)>,
}

impl Ring {
    pub fn new(rate: u32, secs: u32) -> Self {
        let len = (rate as usize * secs as usize).max(1);
        Self { buf: vec![[0; 2]; len], written: 0, rate, secs, floor: 0, anchor: None }
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    pub fn secs(&self) -> u32 {
        self.secs
    }

    /// Makes room for `secs` seconds, keeping the audio and frame numbers. Never shrinks, so clips
    /// that are still waiting to be written keep their audio.
    pub fn grow(&mut self, secs: u32) {
        if secs <= self.secs {
            return;
        }
        let mut new = Ring::new(self.rate, secs);
        let len = new.buf.len() as u64;
        self.floor = self.oldest();
        for (i, f) in (self.floor..).zip(self.read(self.floor, self.written)) {
            new.buf[(i % len) as usize] = f;
        }
        (self.buf, self.secs) = (new.buf, secs);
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

    /// Frame number that was (or will be) captured at wall-clock time `t`; times before the
    /// first frame map to 0. `None` until audio has arrived.
    pub fn frame_at(&self, t: DateTime<Utc>) -> Option<u64> {
        let (at, frame) = self.anchor?;
        let delta = (t - at).num_milliseconds() * self.rate as i64 / 1000;
        Some((frame as i64 + delta).max(0) as u64)
    }

    /// Copies frames `[from, to)`, clamped to what the ring holds.
    pub fn read(&self, from: u64, to: u64) -> Vec<Frame> {
        let len = self.buf.len() as u64;
        (from.max(self.oldest())..to.min(self.written)).map(|i| self.buf[(i % len) as usize]).collect()
    }

    /// Peak level of the last `frames` frames in dBFS.
    pub fn level(&self, frames: u64) -> f32 {
        peak_db(&self.read(self.written.saturating_sub(frames), self.written))
    }
}

/// Peak level in dBFS (-96 for digital silence).
pub fn peak_db(frames: &[Frame]) -> f32 {
    let peak = frames.iter().flatten().map(|s| s.unsigned_abs()).max().unwrap_or(0).max(1);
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
        let mut r = Ring::new(100, 1);
        r.push([[0, 0], [i16::MIN, 5], [0, 0]], Utc::now());
        assert_eq!(r.level(3), 0.0);
        assert!(r.level(1) < -90.0);
    }
}
