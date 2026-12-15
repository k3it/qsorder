//! Spectrogram columns for the GUI, computed from the ring on request.
//!
//! One setting serves CW and SSB: a 46 ms Blackman-Harris window. Its ~-92 dB sidelobes keep a
//! strong signal (a loud contest station) from splattering into a vertical smear across the
//! display, the way a Hann window's -31 dB sidelobes would, and its tight central taper localises
//! the keying in time so CW dits and the gaps between them stay crisp. The main lobe is still
//! narrow enough (~-3 dB at ~40 Hz) to separate CW signals and voice harmonics. The FFT is
//! zero-padded to bins of 12 Hz or less, with 100 columns a second.

use crate::{
    engine::lock,
    ring::{Frame, Ring},
};
use std::{f32::consts::TAU, sync::Mutex};

const COLS_PER_SEC: u32 = 100;
const WINDOW_MS: usize = 46;
const MAX_BIN_HZ: u32 = 12;
/// A client that is further behind than this (or new) gets only the latest columns.
const MAX_COLS: u64 = 1500;

pub struct Columns {
    /// Number of the column after the last one returned; pass it as `from` next time.
    pub next: u64,
    pub bins: usize,
    pub bin_hz: f32,
    /// `bins` bytes per column, lowest frequency first, in 0.5 dB steps from -120 dBFS.
    pub data: Vec<u8>,
}

/// Columns `from..` up to now, for 0 to `max_hz`.
pub fn columns(ring: &Mutex<Ring>, from: u64, max_hz: f32, pick: fn(&Frame) -> f32) -> Columns {
    let (frames, rate, first, next, hop, win) = {
        let ring = lock(ring);
        let rate = ring.rate();
        let (hop, win) = ((rate / COLS_PER_SEC) as u64, rate as usize * WINDOW_MS / 1000);
        let next = (ring.written() + hop).saturating_sub(win as u64) / hop;
        let from = if from > next { 0 } else { from }; // the ring was replaced (device switch)
        let first = from.max(ring.oldest().div_ceil(hop)).max(next.saturating_sub(MAX_COLS)).min(next);
        let end = if first == next { first * hop } else { (next - 1) * hop + win as u64 };
        (ring.read(first * hop, end), rate, first, next, hop as usize, win)
    };
    let n = (rate.div_ceil(MAX_BIN_HZ) as usize).next_power_of_two();
    let bin_hz = rate as f32 / n as f32;
    let bins = ((max_hz / bin_hz) as usize).clamp(1, n / 2);
    // Blackman-Harris 4-term (periodic form), for low sidelobes and a tight central taper.
    let window: Vec<f32> = (0..win)
        .map(|i| {
            let t = TAU * i as f32 / win as f32;
            0.35875 - 0.48829 * t.cos() + 0.14128 * (2.0 * t).cos() - 0.01168 * (3.0 * t).cos()
        })
        .collect();
    let scale = 2.0 / window.iter().sum::<f32>() / 32768.0; // full-scale sine = 0 dB
    let twiddles: Vec<(f32, f32)> = (0..n / 2).map(|i| (-TAU * i as f32 / n as f32).sin_cos()).collect();

    let mut data = Vec::with_capacity((next - first) as usize * bins);
    let mut x = vec![(0.0, 0.0); n];
    for col in 0..(next - first) as usize {
        let block = &frames[col * hop..][..win];
        x.fill((0.0, 0.0));
        for ((x, f), w) in x.iter_mut().zip(block).zip(&window) {
            x.0 = pick(f) * w * scale;
        }
        fft(&mut x, &twiddles);
        data.extend(x[..bins].iter().map(|(re, im)| {
            let db = 10.0 * (re * re + im * im).max(1e-12).log10();
            ((db + 120.0) * 2.0) as u8 // saturates
        }));
    }
    Columns { next, bins, bin_hz, data }
}

/// In-place radix-2 FFT of `(re, im)` pairs; `twiddles[i]` is `(sin, cos)` of `-2πi/n`.
fn fft(x: &mut [(f32, f32)], twiddles: &[(f32, f32)]) {
    let n = x.len();
    for i in 1..n {
        let j = i.reverse_bits() >> (usize::BITS - n.trailing_zeros());
        if i < j {
            x.swap(i, j);
        }
    }
    let mut half = 1;
    while half < n {
        let step = n / 2 / half;
        for block in x.chunks_exact_mut(half * 2) {
            let (lo, hi) = block.split_at_mut(half);
            for (i, (a, b)) in lo.iter_mut().zip(hi).enumerate() {
                let (s, c) = twiddles[i * step];
                let t = (b.0 * c - b.1 * s, b.0 * s + b.1 * c);
                *b = (a.0 - t.0, a.1 - t.1);
                *a = (a.0 + t.0, a.1 + t.1);
            }
        }
        half *= 2;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn left(f: &Frame) -> f32 {
        f[0] as f32
    }

    #[test]
    fn keyed_tone_shows_at_its_frequency_and_time() {
        for rate in [8000, 11025, 44100, 48000, 96000] {
            // 600 Hz dots at 30 WPM: 40 ms on, 40 ms off.
            let dots = (0..rate).map(|i| {
                let on = (i / (rate / 25)) % 2 == 0;
                let s = (TAU * 600.0 * i as f32 / rate as f32).sin() * 16384.0;
                [if on { s as i16 } else { 0 }, 0]
            });
            let mut ring = Ring::new(rate, 2);
            ring.push(dots, Utc::now());
            let ring = Mutex::new(ring);
            let c = columns(&ring, 0, 3000.0, left);
            assert!((94..=97).contains(&c.next), "{rate}: {}", c.next);
            assert_eq!(c.data.len(), c.next as usize * c.bins);

            let tone: Vec<u8> = c.data.chunks(c.bins).map(|col| col[(600.0 / c.bin_hz).round() as usize]).collect();
            let peak = *tone.iter().max().unwrap();
            assert!((222..=230).contains(&peak), "{rate}: -6 dBFS expected, got byte {peak}");
            // Every gap is at least 10 dB below the dots around it, so the keying is readable.
            let dips = tone.windows(3).filter(|w| w[1] + 20 < peak && w[1] <= w[0] && w[1] < w[2]).count();
            assert!(dips >= 10, "{rate}: {dips} gaps in {tone:?}");
            let col = c.data.chunks(c.bins).max_by_key(|c| c.iter().max().unwrap().to_owned()).unwrap();
            let at = col.iter().enumerate().max_by_key(|(_, v)| **v).unwrap().0;
            assert!((at as f32 * c.bin_hz - 600.0).abs() < 15.0, "{rate}");

            // Polling continues where it stopped, and a stale cursor starts over.
            assert_eq!(columns(&ring, c.next, 3000.0, left).data.len(), 0);
            assert_eq!(columns(&ring, c.next - 3, 3000.0, left).data, c.data[c.data.len() - 3 * c.bins..]);
            assert_eq!(columns(&ring, 1 << 40, 3000.0, left).data, c.data);
        }
        let empty = columns(&Mutex::new(Ring::new(48000, 1)), 0, 3000.0, left);
        assert_eq!((empty.next, empty.data.len()), (0, 0));
    }
}
