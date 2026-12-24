//! Live listening for remote visitors: Opus encoded from the audio ring as it fills, in a WebM
//! stream written straight to the listener's connection every 20 ms.
//!
//! WebM rather than bare Opus packets because the page plays it with Media Source Extensions:
//! browsers offer their Opus decoder to plain-HTTP pages only that way (WebCodecs needs HTTPS).

use crate::{
    engine::{Engine, lock},
    ring::Frame,
};
use anyhow::{Result, anyhow};
use opusic_c::{Application, Bandwidth, Bitrate, Channels, Encoder, SampleRate};
use std::{
    io::{self, Write},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

/// Most listeners at once: each one costs an encoder, a thread and upload bandwidth.
pub const MAX_LISTENERS: usize = 10;
static LISTENERS: AtomicUsize = AtomicUsize::new(0);

/// Rates Opus takes directly; any other input rate is resampled to 48 kHz.
const OPUS_RATES: [u32; 5] = [8000, 12000, 16000, 24000, 48000];
/// Audio sent from before "now" when a listener joins, so playback can start at once.
const START_MS: u64 = 100;
/// A listener this far behind (a slow connection) skips ahead to stay live.
const MAX_BEHIND_MS: u64 = 1000;
const PACKET_MS: u64 = 20;
/// A stream ends when the input gives no audio for this long: with nothing to send, nobody would
/// notice that the listener left. The page connects again.
const NO_AUDIO: Duration = Duration::from_millis(if cfg!(test) { 100 } else { 5000 });

pub const CONTENT_TYPE: &str = "audio/webm";

/// One listener's place among `MAX_LISTENERS`; frees it when dropped.
pub struct Slot(());

impl Slot {
    pub fn take() -> Option<Self> {
        if LISTENERS.fetch_add(1, Ordering::SeqCst) < MAX_LISTENERS {
            Some(Slot(()))
        } else {
            LISTENERS.fetch_sub(1, Ordering::SeqCst);
            None
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        LISTENERS.fetch_sub(1, Ordering::SeqCst);
    }
}

pub struct Live {
    engine: Arc<Engine>,
    enc: Encoder,
    /// Opus input rate and channel count of this stream; fixed for its whole life.
    rate: u32,
    channels: usize,
    ring_id: u64,
    in_rate: u32,
    cursor: u64,
    resample: Resampler,
    /// Samples at `rate`, interleaved, waiting for a whole 20 ms frame.
    pending: Vec<f32>,
    /// Packets sent so far: the stream's clock.
    sent: u64,
}

impl Live {
    /// A stream starting now. SO2R stations send stereo (radio 1 left, radio 2 right), others
    /// a mono mix.
    pub fn new(engine: Arc<Engine>) -> Result<Self> {
        let (ring_id, in_rate, written) = {
            let ring = lock(&engine.ring);
            (ring.id(), ring.rate(), ring.written())
        };
        let channels = if engine.cfg().so2r { 2 } else { 1 };
        let rate = if OPUS_RATES.contains(&in_rate) { in_rate } else { 48000 };
        let err = |e| anyhow!("opus encoder: {e:?}");
        let sample_rate = match rate {
            8000 => SampleRate::Hz8000,
            12000 => SampleRate::Hz12000,
            16000 => SampleRate::Hz16000,
            24000 => SampleRate::Hz24000,
            _ => SampleRate::Hz48000,
        };
        let ch = if channels == 2 { Channels::Stereo } else { Channels::Mono };
        let mut enc = Encoder::new(ch, sample_rate, Application::Audio).map_err(err)?;
        enc.set_bitrate(Bitrate::Value(if channels == 2 { 32000 } else { 24000 })).map_err(err)?;
        // Radio audio stays under 3 kHz; 8 kHz also keeps the operator's voice natural.
        enc.set_max_bandwidth(Bandwidth::Wide).map_err(err)?;
        let start = written.saturating_sub(in_rate as u64 * START_MS / 1000);
        Ok(Self {
            engine,
            enc,
            rate,
            channels,
            ring_id,
            in_rate,
            cursor: start,
            resample: Resampler::new(in_rate, rate),
            pending: Vec::new(),
            sent: 0,
        })
    }

    /// Sends the stream to `out` until writing fails (the listener left), or the audio input
    /// stops or changes its rate (the page then reconnects).
    pub fn run(mut self, out: &mut impl Write) -> io::Result<()> {
        // The encoder's look-ahead, in the 48 kHz samples OpusHead counts.
        let pre_skip = (self.enc.get_look_ahead().unwrap_or(0) as u64 * 48000 / self.rate as u64) as u16;
        out.write_all(&webm::header(self.rate, self.channels as u8, pre_skip))?;
        out.flush()?;
        let mut heard = Instant::now();
        loop {
            thread::sleep(Duration::from_millis(PACKET_MS));
            let frames = {
                let ring = lock(&self.engine.ring);
                if ring.id() != self.ring_id {
                    return Ok(());
                }
                let written = ring.written();
                let behind = written.saturating_sub(self.cursor) * 1000 / self.in_rate as u64;
                if self.cursor < ring.oldest() || behind > MAX_BEHIND_MS {
                    self.cursor = written.saturating_sub(self.in_rate as u64 * START_MS / 1000);
                }
                ring.read(self.cursor, written)
            };
            if !frames.is_empty() {
                heard = Instant::now();
            } else if heard.elapsed() > NO_AUDIO {
                return Ok(());
            }
            self.cursor += frames.len() as u64;
            let packets = self.encode(&frames).map_err(io::Error::other)?;
            if !packets.is_empty() {
                out.write_all(&webm::cluster(self.sent * PACKET_MS, &packets, PACKET_MS as i16))?;
                out.flush()?;
                self.sent += packets.len() as u64;
            }
        }
    }

    /// Encodes whatever whole 20 ms frames `frames` completes.
    fn encode(&mut self, frames: &[Frame]) -> Result<Vec<Vec<u8>>> {
        let mono = self.channels == 1;
        let input = frames.iter().map(|f| {
            let (l, r) = (f[0] as f32 / 32768.0, f[1] as f32 / 32768.0);
            if mono { [(l + r) / 2.0, 0.0] } else { [l, r] }
        });
        for s in self.resample.run(input) {
            self.pending.extend_from_slice(&s[..self.channels]);
        }
        let frame = (self.rate as u64 * PACKET_MS / 1000) as usize * self.channels;
        let mut packets = Vec::new();
        let mut buf = [0u8; 1500];
        let mut used = 0;
        while self.pending.len() - used >= frame {
            let n = self
                .enc
                .encode_float_to_slice(&self.pending[used..used + frame], &mut buf)
                .map_err(|e| anyhow!("opus encode: {e:?}"))?;
            packets.push(buf[..n].to_vec());
            used += frame;
        }
        self.pending.drain(..used);
        Ok(packets)
    }
}

/// The few WebM (Matroska) elements a live Opus stream needs.
mod webm {
    /// An element: ID, size as an EBML variable-length integer, body.
    fn el(id: &[u8], body: &[u8]) -> Vec<u8> {
        let mut out = id.to_vec();
        out.extend(size(body.len() as u64));
        out.extend_from_slice(body);
        out
    }

    fn size(n: u64) -> Vec<u8> {
        // The shortest length whose all-ones value (reserved for "unknown") stays above n.
        let len = (1..=8u32).find(|&l| n < (1u64 << (7 * l)) - 1).unwrap_or(8);
        let v = n | (1u64 << (7 * len));
        v.to_be_bytes()[8 - len as usize..].to_vec()
    }

    fn uint(id: &[u8], v: u64) -> Vec<u8> {
        let bytes = v.to_be_bytes();
        let skip = bytes.iter().take_while(|&&b| b == 0).count().min(7);
        el(id, &bytes[skip..])
    }

    /// EBML header, and the start of a Segment of unknown length with its track: what a
    /// listener needs before the first audio.
    pub fn header(rate: u32, channels: u8, pre_skip: u16) -> Vec<u8> {
        let ebml = [
            uint(&[0x42, 0x86], 1),     // EBMLVersion
            uint(&[0x42, 0xF7], 1),     // EBMLReadVersion
            uint(&[0x42, 0xF2], 4),     // EBMLMaxIDLength
            uint(&[0x42, 0xF3], 8),     // EBMLMaxSizeLength
            el(&[0x42, 0x82], b"webm"), // DocType
            uint(&[0x42, 0x87], 4),     // DocTypeVersion
            uint(&[0x42, 0x85], 2),     // DocTypeReadVersion
        ]
        .concat();
        let info = [
            uint(&[0x2A, 0xD7, 0xB1], 1_000_000), // TimestampScale: milliseconds
            el(&[0x4D, 0x80], b"qsorder"),        // MuxingApp
            el(&[0x57, 0x41], b"qsorder"),        // WritingApp
        ]
        .concat();
        // OpusHead (RFC 7845): the decoder's setup.
        let mut head = b"OpusHead".to_vec();
        head.push(1);
        head.push(channels);
        head.extend(pre_skip.to_le_bytes());
        head.extend(rate.to_le_bytes());
        head.extend([0, 0, 0]); // output gain, channel mapping family 0
        let audio = [
            el(&[0xB5], &48000f64.to_be_bytes()), // SamplingFrequency: Opus always decodes at 48 kHz
            uint(&[0x9F], channels as u64),       // Channels
        ]
        .concat();
        let track = [
            uint(&[0xD7], 1),                                             // TrackNumber
            uint(&[0x73, 0xC5], 1),                                       // TrackUID
            uint(&[0x83], 2),                                             // TrackType: audio
            el(&[0x86], b"A_OPUS"),                                       // CodecID
            el(&[0x63, 0xA2], &head),                                     // CodecPrivate
            uint(&[0x56, 0xAA], pre_skip as u64 * 1_000_000_000 / 48000), // CodecDelay (ns)
            uint(&[0x56, 0xBB], 80_000_000),                              // SeekPreRoll (ns)
            el(&[0xE1], &audio),
        ]
        .concat();
        let mut out = el(&[0x1A, 0x45, 0xDF, 0xA3], &ebml);
        out.extend([0x18, 0x53, 0x80, 0x67, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]); // Segment, unknown size
        out.extend(el(&[0x15, 0x49, 0xA9, 0x66], &info));
        out.extend(el(&[0x16, 0x54, 0xAE, 0x6B], &el(&[0xAE], &track)));
        out
    }

    /// A Cluster starting at `ms` with one SimpleBlock per packet, `step_ms` apart.
    pub fn cluster(ms: u64, packets: &[Vec<u8>], step_ms: i16) -> Vec<u8> {
        let mut body = uint(&[0xE7], ms); // Timestamp
        for (i, p) in packets.iter().enumerate() {
            let mut block = vec![0x81]; // track 1
            block.extend((i as i16 * step_ms).to_be_bytes());
            block.push(0x80); // keyframe: every Opus packet decodes on its own
            block.extend_from_slice(p);
            body.extend(el(&[0xA3], &block));
        }
        el(&[0x1F, 0x43, 0xB6, 0x75], &body)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn sizes_are_ebml_varints() {
            assert_eq!(size(0), [0x80]);
            assert_eq!(size(126), [0xFE]);
            assert_eq!(size(127), [0x40, 0x7F]); // 0xFF would mean "unknown"
            assert_eq!(size(300), [0x41, 0x2C]);
        }

        #[test]
        fn header_and_cluster_shape() {
            let h = header(48000, 1, 312);
            assert!(h.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]));
            assert!(h.windows(6).any(|w| w == b"A_OPUS"));
            assert!(h.windows(8).any(|w| w == b"OpusHead"));
            let c = cluster(40, &[vec![1, 2, 3], vec![4, 5]], 20);
            assert!(c.starts_with(&[0x1F, 0x43, 0xB6, 0x75]));
            // Two SimpleBlocks: ID, size, track, timestamp 0 then 20, keyframe flag.
            assert!(c.windows(5).any(|w| w == [0xA3, 0x87, 0x81, 0, 0]));
            assert!(c.windows(5).any(|w| w == [0xA3, 0x86, 0x81, 0, 20]));
        }
    }
}

/// Linear-interpolation resampler, for the odd input rates Opus does not take (44.1 kHz, and
/// 11025/22050 Hz devices). Radio audio sits far below either Nyquist limit, so this is clean
/// enough; at a rate Opus takes it passes samples straight through.
struct Resampler {
    step: f64,
    /// Input position of the next output sample, relative to `prev`.
    pos: f64,
    prev: [f32; 2],
}

impl Resampler {
    fn new(from: u32, to: u32) -> Self {
        Self { step: from as f64 / to as f64, pos: 1.0, prev: [0.0; 2] }
    }

    fn run(&mut self, input: impl Iterator<Item = [f32; 2]>) -> Vec<[f32; 2]> {
        let mut out = Vec::new();
        if self.step == 1.0 {
            out.extend(input);
            return out;
        }
        for x in input {
            // Output samples falling between `prev` (position 0) and `x` (position 1).
            while self.pos <= 1.0 {
                let t = self.pos as f32;
                out.push([self.prev[0] + (x[0] - self.prev[0]) * t, self.prev[1] + (x[1] - self.prev[1]) * t]);
                self.pos += self.step;
            }
            self.pos -= 1.0;
            self.prev = x;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resampler_keeps_the_rate_ratio() {
        let mut r = Resampler::new(44100, 48000);
        let out = r.run((0..44100).map(|i| [i as f32, 0.0]));
        assert!((out.len() as i64 - 48000).abs() <= 1, "{}", out.len());
        // Monotonic input stays monotonic.
        assert!(out.windows(2).all(|w| w[1][0] >= w[0][0]));
        let mut same = Resampler::new(48000, 48000);
        assert_eq!(same.run((0..10).map(|i| [i as f32, 0.0])).len(), 10);
    }

    #[test]
    fn encodes_20ms_packets() {
        for (rate, so2r) in [(48000, false), (44100, true)] {
            let ring = Arc::new(std::sync::Mutex::new(crate::ring::Ring::new(rate, 5)));
            let cfg = crate::config::Config { so2r, ..Default::default() };
            let mut live = Live::new(Engine::new(cfg, ring)).unwrap();
            assert_eq!((live.rate, live.channels), (48000, if so2r { 2 } else { 1 }));
            let tone: Vec<Frame> = (0..rate).map(|i| [((i as f32 * 0.06).sin() * 8000.0) as i16, 0]).collect();
            let packets = live.encode(&tone).unwrap();
            // One second is 50 packets of 20 ms; resampling may hold the last one back a sample.
            assert!((49..=50).contains(&packets.len()), "{rate} Hz: {} packets", packets.len());
            // 24-32 kbps: about 3-4 kB per second.
            let bytes: usize = packets.iter().map(Vec::len).sum();
            assert!((1500..6000).contains(&bytes), "{bytes} bytes");
        }
    }

    #[test]
    fn a_stream_without_audio_ends() {
        let ring = Arc::new(std::sync::Mutex::new(crate::ring::Ring::new(48000, 5)));
        lock(&ring).push([[0; 2]; 4800], chrono::Utc::now());
        let live = Live::new(Engine::new(crate::config::Config::default(), ring)).unwrap();
        let mut out = Vec::new();
        live.run(&mut out).unwrap();
        assert!(out.windows(4).any(|w| w == [0x1F, 0x43, 0xB6, 0x75]), "the audio before the end was sent");
    }

    #[test]
    fn slots_are_limited() {
        let held: Vec<_> = std::iter::from_fn(Slot::take).take(MAX_LISTENERS + 5).collect();
        assert_eq!(held.len(), MAX_LISTENERS);
        drop(held);
        assert!(Slot::take().is_some());
    }
}
