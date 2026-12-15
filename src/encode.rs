//! Streaming MP3 writer.

use crate::ring::Frame;
use anyhow::{Result, anyhow};
use mp3lame_encoder::{Bitrate, Builder, DualPcm, Encoder, FlushNoGap, Id3Tag, Mode, MonoPcm};
use std::{fs::File, io::Write, num::NonZeroU32, path::Path};

/// Which input channels go into the file. SO2R uses one channel per radio.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Channels {
    Stereo,
    Left,
    Right,
}

pub struct Mp3 {
    enc: Encoder,
    file: File,
    ch: Channels,
    buf: Vec<u8>,
}

impl Mp3 {
    /// `rate` is the input rate; LAME resamples to `out_rate` (11025 Hz keeps 2.x file sizes).
    pub fn create(path: &Path, rate: u32, out_rate: u32, ch: Channels, title: &str, year: &str) -> Result<Self> {
        let err = |e| anyhow!("mp3 encoder: {e:?}");
        let mut b = Builder::new().ok_or_else(|| anyhow!("mp3 encoder unavailable"))?;
        b.set_sample_rate(rate).map_err(err)?;
        b.set_num_channels(if ch == Channels::Stereo { 2 } else { 1 }).map_err(err)?;
        b.set_mode(if ch == Channels::Stereo { Mode::JointStereo } else { Mode::Mono }).map_err(err)?;
        b.set_output_sample_rate(NonZeroU32::new(out_rate)).map_err(err)?;
        b.set_brate(Bitrate::Kbps32).map_err(err)?;
        b.set_to_write_vbr_tag(false).map_err(err)?; // CBR, playable even if never finished
        b.set_id3_tag(Id3Tag {
            title: title.as_bytes(),
            artist: b"QSO Audio",
            album: b"",
            album_art: b"",
            year: year.as_bytes(),
            comment: b"qsorder",
        })
        .map_err(|e| anyhow!("id3: {e:?}"))?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        Ok(Self { enc: b.build().map_err(err)?, file: File::create(path)?, ch, buf: Vec::new() })
    }

    pub fn write(&mut self, frames: &[Frame]) -> Result<()> {
        self.buf.clear();
        self.buf.reserve(mp3lame_encoder::max_required_buffer_size(frames.len()));
        let pick = |i: usize| frames.iter().map(|f| f[i]).collect::<Vec<_>>();
        let res = match self.ch {
            Channels::Stereo => {
                let (l, r) = (pick(0), pick(1));
                self.enc.encode_to_vec(DualPcm { left: &l, right: &r }, &mut self.buf)
            }
            Channels::Left => self.enc.encode_to_vec(MonoPcm(&pick(0)), &mut self.buf),
            Channels::Right => self.enc.encode_to_vec(MonoPcm(&pick(1)), &mut self.buf),
        };
        res.map_err(|e| anyhow!("mp3 encode: {e:?}"))?;
        Ok(self.file.write_all(&self.buf)?)
    }

    pub fn finish(mut self) -> Result<()> {
        self.buf.clear();
        self.buf.reserve(7200);
        self.enc.flush_to_vec::<FlushNoGap>(&mut self.buf).map_err(|e| anyhow!("mp3 flush: {e:?}"))?;
        self.file.write_all(&self.buf)?;
        Ok(self.file.sync_all()?)
    }
}

/// Writes a complete clip in one go.
pub fn write_clip(
    path: &Path,
    rate: u32,
    out_rate: u32,
    ch: Channels,
    frames: &[Frame],
    title: &str,
    year: &str,
) -> Result<()> {
    let mut mp3 = Mp3::create(path, rate, out_rate, ch, title, year)?;
    for chunk in frames.chunks(rate as usize) {
        mp3.write(chunk)?;
    }
    mp3.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One second of a 600 Hz tone on the left channel, silence on the right.
    fn tone(rate: u32) -> Vec<Frame> {
        (0..rate)
            .map(|i| [((i as f32 * 600.0 * std::f32::consts::TAU / rate as f32).sin() * 8000.0) as i16, 0])
            .collect()
    }

    #[test]
    fn writes_valid_mp3() {
        let dir = std::env::temp_dir().join(format!("qsorder-enc-{}", std::process::id()));
        for ch in [Channels::Stereo, Channels::Left, Channels::Right] {
            let path = dir.join(format!("{ch:?}.mp3"));
            write_clip(&path, 48000, 11025, ch, &tone(48000), "TEST", "2026").unwrap();
            let data = std::fs::read(&path).unwrap();
            assert!(data.starts_with(b"ID3"), "{ch:?}: no ID3 tag");
            // 1 s at 32 kbps is ~4 kB of audio frames on top of the tag.
            assert!(data.len() > 3000, "{ch:?}: only {} bytes", data.len());
        }
        std::fs::remove_dir_all(dir).ok();
    }
}
