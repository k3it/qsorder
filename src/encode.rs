//! Streaming MP3 writer.

use crate::{files, ring::Frame};
use anyhow::{Context, Result, anyhow};
use mp3lame_encoder::{Bitrate, Builder, DualPcm, Encoder, FlushNoGap, Id3Tag, Mode, MonoPcm};
use std::{fs::File, io::Write, num::NonZeroU32, path::Path};

/// Which input channels go into the file. SO2R uses one channel per radio.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Channels {
    Stereo,
    Left,
    Right,
}

impl Channels {
    /// The samples of `frame` that go into the file.
    pub fn of(self, frame: &Frame) -> &[i16] {
        match self {
            Channels::Stereo => frame,
            Channels::Left => &frame[..1],
            Channels::Right => &frame[1..],
        }
    }
}

/// ID3 fields written at the start of the file.
pub struct Tags<'a> {
    pub title: &'a str,
    pub artist: &'a str,
    pub album: &'a str,
    pub year: &'a str,
    /// Running or search and pounce, if known: goes into the comment.
    pub run: Option<bool>,
}

/// Artist of recordings that are not of a logged contact.
pub const DEFAULT_ARTIST: &str = "QSO Audio";

pub struct Mp3 {
    enc: Encoder,
    file: File,
    ch: Channels,
    buf: Vec<u8>,
}

impl Mp3 {
    /// `rate` is the input rate; LAME resamples to `out_rate` (11025 Hz keeps 2.x file sizes).
    pub fn create(path: &Path, rate: u32, out_rate: u32, ch: Channels, tags: &Tags) -> Result<Self> {
        let err = |e| anyhow!("mp3 encoder: {e:?}");
        let mut b = Builder::new().ok_or_else(|| anyhow!("mp3 encoder unavailable"))?;
        b.set_sample_rate(rate).map_err(err)?;
        b.set_num_channels(if ch == Channels::Stereo { 2 } else { 1 }).map_err(err)?;
        b.set_mode(if ch == Channels::Stereo { Mode::JointStereo } else { Mode::Mono }).map_err(err)?;
        b.set_output_sample_rate(NonZeroU32::new(out_rate)).map_err(err)?;
        b.set_brate(Bitrate::Kbps32).map_err(err)?;
        b.set_to_write_vbr_tag(false).map_err(err)?; // CBR, playable even if never finished
        let comment = match tags.run {
            Some(true) => "Running, Qsorder by K3IT",
            Some(false) => "S&P, Qsorder by K3IT",
            None => "Qsorder by K3IT",
        };
        b.set_id3_tag(Id3Tag {
            title: tags.title.as_bytes(),
            artist: tags.artist.as_bytes(),
            album: tags.album.as_bytes(),
            album_art: b"",
            year: tags.year.as_bytes(),
            comment: comment.as_bytes(),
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

/// Writes a complete clip in one go. It gets its name once it is on the disk, so neither a full
/// disk nor a crash leaves half a recording that looks like a whole one.
pub fn write_clip(path: &Path, rate: u32, out_rate: u32, ch: Channels, frames: &[Frame], tags: &Tags) -> Result<()> {
    let part = path.with_extension("mp3.part");
    let written = Mp3::create(&part, rate, out_rate, ch, tags).and_then(|mut mp3| {
        frames.chunks(rate as usize).try_for_each(|chunk| mp3.write(chunk))?;
        mp3.finish()
    });
    if written.is_err() {
        std::fs::remove_file(&part).ok();
        return written;
    }
    files::rename(&part, path).with_context(|| format!("the recording is in {}", part.display()))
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
        let cases = [
            (Channels::Stereo, None, "Qsorder by K3IT"),
            (Channels::Left, Some(true), "Running, Qsorder by K3IT"),
            (Channels::Right, Some(false), "S&P, Qsorder by K3IT"),
        ];
        for (ch, run, comment) in cases {
            let path = dir.join(format!("{ch:?}.mp3"));
            let tags = Tags { title: "TEST", artist: "K3IT", album: "CQWWCW", year: "2026", run };
            write_clip(&path, 48000, 11025, ch, &tone(48000), &tags).unwrap();
            let data = std::fs::read(&path).unwrap();
            assert!(data.starts_with(b"ID3"), "{ch:?}: no ID3 tag");
            let has = |s: &[u8]| data.windows(s.len()).any(|w| w == s);
            assert!(has(b"K3IT") && has(b"CQWWCW"), "{ch:?}: artist/album missing");
            assert!(has(format!("\0{comment}").as_bytes()), "{ch:?}: comment");
            // 1 s at 32 kbps is ~4 kB of audio frames on top of the tag.
            assert!(data.len() > 3000, "{ch:?}: only {} bytes", data.len());
        }
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 3, "nothing else is left");
        std::fs::remove_dir_all(dir).ok();
    }

    /// Everything written to /dev/full fails as on a full disk.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_full_disk_leaves_no_broken_clip() {
        let dir = std::env::temp_dir().join(format!("qsorder-enc-full-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink("/dev/full", dir.join("a.mp3.part")).unwrap();
        let tags = Tags { title: "", artist: "", album: "", year: "", run: None };
        let write = || write_clip(&dir.join("a.mp3"), 8000, 11025, Channels::Stereo, &tone(8000), &tags);
        let e = format!("{:#}", write().unwrap_err());
        assert!(e.contains("No space left"), "{e}");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        write().unwrap();
        std::fs::remove_dir_all(dir).ok();
    }
}
