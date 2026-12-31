//! Makes a condensed recording full again, from the hourly files, and condensed again. The MP3 frames
//! are copied as they are, so nothing is lost in quality. The times that this needs are in the
//! comment of each file: they go along when it is copied or renamed.

use crate::{encode, engine::hourly_dir};
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Datelike, NaiveDateTime, TimeDelta, Utc};
use std::{
    collections::HashMap,
    io::Read,
    path::{Path, PathBuf},
};

type Time = DateTime<Utc>;

/// In UTC, and always as long: a comment is changed in its place.
const TIME: &str = "%Y%m%dT%H%M%S%.3fZ";
const TIME_LEN: usize = "20261229T024632.000Z".len();
/// What may be missing at either end of a full recording, or between two hourly files.
const SLACK: TimeDelta = TimeDelta::seconds(2);
/// How late the end of the audio may get into the hourly file.
const WRITTEN: TimeDelta = TimeDelta::seconds(5);

fn text(t: Time) -> String {
    t.format(TIME).to_string()
}

/// The comment of an hourly file ends with this: when its audio begins.
pub fn starts(t: Time) -> String {
    format!(" [starts {}]", text(t))
}

fn time(s: &str) -> Option<Time> {
    Some(NaiveDateTime::parse_from_str(s, TIME).ok()?.and_utc())
}

/// What the comment of a recording says that was condensed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Mark {
    /// From when to when the condensed recording goes,
    pub part: (Time, Time),
    /// and the full one.
    pub full: (Time, Time),
    /// The file is the full one now.
    pub is_full: bool,
    /// When the audio in the file begins, to the MP3 frame.
    pub starts: Time,
}

impl Mark {
    /// For the end of the comment.
    pub fn text(&self) -> String {
        let span = |(a, b): (Time, Time)| format!("{}-{}", text(a), text(b));
        let now = if self.is_full { "full" } else { "part" };
        format!(" [part {}, full {}, now {now}, starts {}]", span(self.part), span(self.full), text(self.starts))
    }

    fn parse(s: &str) -> Option<Mark> {
        let s = s.strip_prefix(" [part ")?.strip_suffix(']')?;
        let (part, s) = s.split_once(", full ")?;
        let (full, s) = s.split_once(", now ")?;
        let (now, starts) = s.split_once(", starts ")?;
        let span = |s: &str| s.split_once('-').and_then(|(a, b)| Some((time(a)?, time(b)?)));
        let is_full = match now {
            "full" => true,
            "part" => false,
            _ => return None,
        };
        Some(Mark { part: span(part)?, full: span(full)?, is_full, starts: time(starts)? })
    }

    /// The mark in the tags of a recording.
    pub fn of(path: &Path) -> Option<Mark> {
        in_tags(&head(path).ok()?).and_then(|(_, s)| Mark::parse(s))
    }
}

/// The beginning of a file, with all of our tags.
fn head(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut head = vec![];
    std::fs::File::open(path)?.take(4096).read_to_end(&mut head)?;
    Ok(head)
}

/// The times at the end of the comment, and where they are in the file. `head`: at least all of its tags.
pub fn in_tags(head: &[u8]) -> Option<(usize, &str)> {
    let tags = head.get(..encode::tag_len(head))?;
    let ours = encode::OURS.as_bytes();
    let at = tags.windows(ours.len()).position(|w| w == ours)? + ours.len();
    let rest = &tags[at..];
    let end = rest.iter().position(|b| *b == b']').filter(|_| rest.starts_with(b" ["))? + 1;
    Some((at, std::str::from_utf8(&rest[..end]).ok()?))
}

/// The MP3 frames of a file that we made: all of the same kind.
struct Frames {
    data: Vec<u8>,
    /// Where each one begins, and where the last one ends.
    at: Vec<usize>,
    kind: Kind,
}

/// What a frame's header says.
#[derive(Clone, Copy, PartialEq)]
struct Kind {
    rate: u32,
    samples: u32,
    kbps: u32,
    mono: bool,
    /// MPEG 1; else the lower sample rates of MPEG 2 and 2.5.
    one: bool,
}

impl Kind {
    /// Of the frame that begins with `h`, and its length.
    fn of(h: &[u8]) -> Option<(Kind, usize)> {
        let &[0xFF, b, c, d, ..] = h else { return None };
        // Layer 3 without a checksum, as LAME makes them.
        if b & 0xE7 != 0xE3 {
            return None;
        }
        let (one, half) = match b >> 3 & 3 {
            3 => (true, 0),
            2 => (false, 1),
            0 => (false, 2),
            _ => return None,
        };
        let rate = *[44100, 48000, 32000].get((c >> 2 & 3) as usize)? >> half;
        let kbps: [u32; 14] = if one {
            [32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320]
        } else {
            [8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160]
        };
        let kbps = *kbps.get((c >> 4).checked_sub(1)? as usize)?;
        let samples = if one { 1152 } else { 576 };
        let len = samples / 8 * kbps * 1000 / rate + (c >> 1 & 1) as u32;
        Some((Kind { rate, samples, kbps, mono: d >> 6 == 3, one }, len as usize))
    }

    /// The bytes that tell how the sound is packed.
    fn side(self) -> usize {
        match (self.one, self.mono) {
            (true, false) => 32,
            (true, true) | (false, false) => 17,
            (false, true) => 9,
        }
    }

    /// How far back a frame may use room that others left free.
    fn reach(self) -> usize {
        if self.one { 511 } else { 255 }
    }
}

/// Whether an MP3 file is frames from start to end: they go through 90 % of it, and tags may come
/// before and after them.
pub fn is_whole(file: &[u8]) -> bool {
    let start = encode::tag_len(file);
    let mut end = start;
    while let Some((_, len)) = file.get(end..).and_then(Kind::of) {
        end += len;
    }
    end > start && end * 10 >= file.len() * 9
}

impl Frames {
    /// Up to the first thing that is not one, such as the unfinished end of a file that is being written.
    fn read(path: &Path) -> Result<Frames> {
        let data = std::fs::read(path)?;
        let mut at = vec![encode::tag_len(&data)];
        let (kind, _) = data.get(at[0]..).and_then(Kind::of).context("there is no MP3 audio that qsorder made")?;
        loop {
            let last = at[at.len() - 1];
            match data.get(last..).and_then(Kind::of) {
                Some((k, len)) if k == kind && last + len <= data.len() => at.push(last + len),
                _ => break,
            }
        }
        Ok(Frames { data, at, kind })
    }

    fn len(&self) -> usize {
        self.at.len() - 1
    }

    /// How long `n` frames are.
    fn time(&self, n: usize) -> TimeDelta {
        TimeDelta::microseconds(n as i64 * self.kind.samples as i64 * 1_000_000 / self.kind.rate as i64)
    }

    /// The frame at this time after the beginning.
    fn at(&self, t: TimeDelta) -> usize {
        let t = t.num_microseconds().unwrap_or(0).max(0);
        (t * self.kind.rate as i64 / (self.kind.samples as i64 * 1_000_000)) as usize
    }

    /// Copies frames, and before them those that the first ones take data from. These are made silent:
    /// they lack such data themselves. Returns the first one that was copied.
    fn copy(&self, from: usize, to: usize, out: &mut Vec<u8>) -> usize {
        let head = 4 + self.kind.side();
        let room = |n: usize| self.at[n + 1] - self.at[n] - head;
        let (mut first, mut reach) = (from, 0);
        while first > 0 && reach < self.kind.reach() {
            first -= 1;
            reach += room(first);
        }
        let mut before = 0;
        // From the very first frame on, nothing is missing.
        for n in (first..from).filter(|_| first > 0) {
            let at = out.len();
            out.extend(&self.data[self.at[n]..self.at[n + 1]]);
            out[at + 4..at + head].fill(0);
            // It uses none of the data before it, but says that it is there: some players keep no more.
            let back = before.min(self.kind.reach());
            if self.kind.one {
                (out[at + 4], out[at + 5]) = ((back >> 1) as u8, (back << 7) as u8);
            } else {
                out[at + 4] = back as u8;
            }
            before += room(n);
        }
        let whole = if first > 0 { from } else { 0 };
        out.extend(&self.data[self.at[whole]..self.at[to]]);
        first
    }

    /// The frames that hold what was heard from `a` to `b` after the beginning. Encoding and decoding
    /// put all sound off by a tenth of a second or less: two frames more hold the end of it.
    fn between(&self, a: TimeDelta, b: TimeDelta) -> (usize, usize) {
        let to = (self.at(b) + 3).min(self.len());
        (self.at(a).min(to), to)
    }
}

/// Hourly files that were read, for more than one recording.
#[derive(Default)]
pub struct Hours {
    read: HashMap<PathBuf, Frames>,
}

/// An hourly file, and when it begins.
type Hour = (Time, PathBuf);

/// The recordings that were condensed in `path`: a file, or a folder with all of its folders.
pub fn condensed_in(path: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut found = vec![];
    if path.is_file() {
        found.push(path.to_owned());
        return Ok(found);
    }
    for file in std::fs::read_dir(path)? {
        let file = file?;
        if file.file_type()?.is_dir() {
            found.extend(condensed_in(&file.path())?);
        } else if file.file_name().to_string_lossy().ends_with(".mp3") && Mark::of(&file.path()).is_some() {
            found.push(file.path());
        }
    }
    found.sort();
    Ok(found)
}

impl Hours {
    /// Makes a recording full, or condensed again. Returns its length in seconds, or `None` if it is
    /// that already. One that cannot be made stays as it is, and the error says why.
    pub fn switch(&mut self, path: &Path, full: bool) -> Result<Option<f32>> {
        let mark = Mark::of(path).context("this recording was never condensed")?;
        if mark.is_full == full {
            return Ok(None);
        }
        let old = Frames::read(path)?;
        let mut audio = vec![];
        let starts = if full {
            self.collect(path, mark.full, &mut audio)?
        } else {
            let (a, b) = mark.part;
            let (from, to) = old.between(a - mark.starts, b - mark.starts);
            ensure!(from + 1 < to, "it does not hold the audio of the condensed one");
            mark.starts + old.time(old.copy(from, to, &mut audio))
        };
        let secs = audio.len() as f32 * 8.0 / (old.kind.kbps as f32 * 1000.0);
        let mut new = old.data[..old.at[0]].to_vec();
        let (at, before) = in_tags(&old.data).context("it has no times")?;
        let now = Mark { is_full: full, starts, ..mark }.text();
        ensure!(now.len() == before.len(), "the times in it are damaged");
        new[at..at + now.len()].copy_from_slice(now.as_bytes());
        new.extend(audio);
        encode::write_as(path, &new, path)?;
        Ok(Some(secs))
    }

    /// Copies the audio of this time out of the hourly files. Returns when it begins, to the frame.
    fn collect(&mut self, clip: &Path, (start, end): (Time, Time), out: &mut Vec<u8>) -> Result<Time> {
        // `<folder>/<contest>_<year>/<recording>`, and the hourly files are in `<folder>/AUDIO_<year>`.
        let folder = clip.parent().and_then(Path::parent).context("it is in no folder")?;
        let hours = find(folder, start, end)?;
        self.read.retain(|p, _| hours.iter().any(|(_, h)| h == p));
        let (mut begins, mut t, mut kind) = (None, start, None);
        for (from, path) in hours {
            if t >= end {
                break;
            }
            // Again if it has grown.
            let size = std::fs::metadata(&path)?.len();
            if self.read.get(&path).is_none_or(|f| f.data.len() as u64 != size) {
                let read = Frames::read(&path).with_context(|| format!("{}", path.display()))?;
                self.read.insert(path.clone(), read);
            }
            let frames = &self.read[&path];
            let until = from + frames.time(frames.len());
            if until <= t {
                continue;
            }
            if from > t + SLACK {
                break; // there is a hole
            }
            ensure!(kind.is_none_or(|k| k == frames.kind), "the hourly files differ in their sample rate");
            kind = Some(frames.kind);
            let (a, b) = frames.between(t - from, end - from);
            let first = frames.copy(a, b, out);
            begins.get_or_insert(from + frames.time(first));
            t = until;
        }
        match begins {
            _ if t < end && Utc::now() < end + WRITTEN => {
                bail!("the hourly file does not have all of it yet: try again in a few seconds")
            }
            None => bail!("no hourly file has the audio of that time"),
            Some(_) if t + SLACK < end => bail!("the hourly files have only a part of the audio of that time"),
            Some(begins) => Ok(begins),
        }
    }
}

/// The hourly files that may hold audio of this time, the earliest first.
fn find(folder: &Path, start: Time, end: Time) -> Result<Vec<Hour>> {
    let (mut hours, mut old) = (vec![], false);
    let mut years = vec![start.year(), end.year()];
    years.dedup();
    for year in years {
        for file in std::fs::read_dir(hourly_dir(folder, year)).into_iter().flatten().flatten() {
            let name = file.file_name().to_string_lossy().into_owned();
            // The name tells the minute when it was begun, at least, and that is within the hour.
            let digits: String = name.chars().filter(char::is_ascii_digit).take(12).collect();
            let named = NaiveDateTime::parse_from_str(&digits, "%Y%m%d%H%M").map(|t| t.and_utc());
            let may = |t: Time| t < end + TimeDelta::minutes(1) && t > start - TimeDelta::minutes(63);
            if !name.starts_with("CONTEST_AUDIO_") || !name.ends_with(".mp3") || !named.is_ok_and(may) {
                continue;
            }
            let path = file.path();
            let head = head(&path)?;
            match in_tags(&head).and_then(|(_, s)| time(s.strip_prefix(" [starts ")?.get(..TIME_LEN)?)) {
                Some(t) => hours.push((t, path)),
                None => old = true,
            }
        }
    }
    ensure!(!old || !hours.is_empty(), "the hourly file was made by an older qsorder, and does not say when it begins");
    hours.sort();
    Ok(hours)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::{
        encode::{Channels, Tags, write_clip},
        ring::Frame,
    };

    /// The sound in an MP3 file, left and right.
    pub fn decode(path: &Path) -> (Vec<Frame>, u32) {
        // The decoder keeps its output in one place for all threads.
        static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _one = crate::engine::lock(&ONE_AT_A_TIME);
        let mut data = std::fs::read(path).unwrap();
        let tags = encode::tag_len(&data);
        let rate = Kind::of(&data[tags..]).unwrap().0.rate;
        let (mut left, mut right) = ([0i16; 1152 * 2], [0i16; 1152 * 2]);
        let (mut out, mut len, mut empty) = (vec![], data.len() - tags, 0);
        // SAFETY: the buffers hold more than a frame, and the decoder is not used after it is closed.
        unsafe {
            let hip = mp3lame_sys::hip_decode_init();
            loop {
                let from = data[tags..].as_mut_ptr();
                let n = mp3lame_sys::hip_decode1(hip, from, len, left.as_mut_ptr(), right.as_mut_ptr());
                len = 0; // it has the rest
                assert!(n >= 0, "{}: damaged", path.display());
                // It says so before the first frame too.
                empty = if n == 0 { empty + 1 } else { 0 };
                if empty == 3 {
                    break;
                }
                out.extend((0..n as usize).map(|i| [left[i], right[i]]));
            }
            mp3lame_sys::hip_decode_exit(hip);
        }
        (out, rate)
    }

    /// A quiet hum, and a loud beep at each full second: `t` in seconds.
    pub fn sound(t: f64) -> i16 {
        let beep = if t.rem_euclid(1.0) < 0.05 { 9000.0 * (t * 1000.0 * std::f64::consts::TAU).sin() } else { 0.0 };
        (1000.0 * (t * 200.0 * std::f64::consts::TAU).sin() + beep) as i16
    }

    /// When the beeps begin in a file, in seconds, and the loudest sound before the first one.
    pub fn beeps(path: &Path) -> (Vec<f64>, i16) {
        let (sound, rate) = decode(path);
        let (mut at, mut loud) = (vec![], -1.0);
        for (n, [s, _]) in sound.iter().enumerate() {
            let t = n as f64 / rate as f64;
            if s.unsigned_abs() > 4000 {
                if t - loud > 0.5 {
                    at.push(t);
                }
                loud = t;
            }
        }
        // Encoding lets a beep be heard a moment early.
        let quiet = ((at[0] - 0.05) * rate as f64).max(0.0) as usize;
        let before = sound[..quiet].iter().map(|[s, _]| s.saturating_abs()).max();
        (at, before.unwrap_or(0))
    }

    struct Station {
        dir: PathBuf,
        /// A full second. The times in the tests are seconds after this one.
        zero: Time,
        rate: u32,
    }

    impl Drop for Station {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.dir).ok();
        }
    }

    impl Station {
        fn new(name: &str, rate: u32, zero: Time) -> Station {
            let dir = std::env::temp_dir().join(format!("qsorder-full-{name}-{}", std::process::id()));
            std::fs::remove_dir_all(&dir).ok();
            Station { dir, zero: DateTime::from_timestamp(zero.timestamp(), 0).unwrap(), rate }
        }

        fn at(&self, secs: f64) -> Time {
            self.zero + TimeDelta::milliseconds((secs * 1000.0).round() as i64)
        }

        fn write(&self, path: &Path, (a, b): (f64, f64), ch: Channels, times: &str) {
            let rate = 16000;
            let frames: Vec<Frame> = ((a * rate as f64) as i64..(b * rate as f64) as i64)
                .map(|n| [sound(n as f64 / rate as f64), sound(n as f64 / rate as f64) / 2])
                .collect();
            let tags = Tags { title: "W1AW", artist: "K3IT", album: "CQWWCW", year: "2026", run: Some(false), times };
            write_clip(path, rate, self.rate, ch, &frames, &tags).unwrap();
        }

        /// The hourly file of this time.
        fn hour(&self, a: f64, b: f64) -> PathBuf {
            let start = self.at(a);
            let name = format!("CONTEST_AUDIO_{}Z.mp3", start.format("%Y%m%d_%H%M%S"));
            let path = hourly_dir(&self.dir, start.year()).join(name);
            self.write(&path, (a, b), Channels::Stereo, &starts(start));
            path
        }

        /// A condensed recording.
        fn clip(&self, part: (f64, f64), full: (f64, f64)) -> PathBuf {
            let path = self.dir.join("CQWWCW_2026").join("W1AW_de_K3IT.mp3");
            let span = |(a, b)| (self.at(a), self.at(b));
            let mark = Mark { part: span(part), full: span(full), is_full: false, starts: self.at(part.0) };
            self.write(&path, part, Channels::Left, &mark.text());
            assert_eq!(Mark::of(&path), Some(mark));
            path
        }

        /// The seconds that beep in a recording, and how far they are off their time, at most.
        fn heard(&self, path: &Path) -> (Vec<i64>, f64) {
            let starts = (Mark::of(path).unwrap().starts - self.zero).num_milliseconds() as f64 / 1000.0;
            let (at, before) = beeps(path);
            assert!(before < 1600, "a click of {before} at the beginning");
            let seconds: Vec<i64> = at.iter().map(|t| (t + starts).floor() as i64).collect();
            let off = at.iter().zip(&seconds).map(|(t, n)| t + starts - *n as f64).fold(0.0, f64::max);
            (seconds, off)
        }
    }

    fn earlier() -> Time {
        Utc::now() - TimeDelta::hours(5)
    }

    #[test]
    fn full_and_condensed_again() {
        // MPEG 2.5, 2 and 1: their frames differ.
        let check = |rate| {
            let s = Station::new(&format!("switch-{rate}"), rate, earlier());
            s.hour(0.123, 100.0);
            let path = s.clip((50.25, 62.5), (29.5, 74.5));
            let date = std::fs::metadata(&path).unwrap().modified().unwrap();
            let (native, off) = s.heard(&path);
            assert_eq!(native, (51..=62).collect::<Vec<_>>(), "{rate}");
            // Encoding and decoding put all sound off by the same.
            assert!((0.02..0.2).contains(&off), "{rate}: {off}");

            let mut hours = Hours::default();
            let secs = hours.switch(&path, true).unwrap().unwrap();
            assert!((45.0..46.0).contains(&secs), "{rate}: {secs}");
            let (full, full_off) = s.heard(&path);
            assert_eq!(full, (30..=74).collect::<Vec<_>>(), "{rate}");
            assert!((full_off - off).abs() < 0.01, "{rate}: {full_off}, not {off}");
            assert_eq!(hours.switch(&path, true).unwrap(), None, "it is full already");

            // The hourly file is not needed to go back.
            std::fs::rename(hourly_dir(&s.dir, s.zero.year()), s.dir.join("away")).unwrap();
            let secs = hours.switch(&path, false).unwrap().unwrap();
            assert!((12.2..13.0).contains(&secs), "{rate}: {secs}");
            let (again, again_off) = s.heard(&path);
            assert_eq!(again, native, "{rate}");
            assert!((again_off - off).abs() < 0.01, "{rate}: {again_off}, not {off}");
            let e = format!("{:#}", hours.switch(&path, true).unwrap_err());
            assert_eq!(e, "no hourly file has the audio of that time");

            // Any number of times.
            std::fs::rename(s.dir.join("away"), hourly_dir(&s.dir, s.zero.year())).unwrap();
            for _ in 0..2 {
                hours.switch(&path, true).unwrap().unwrap();
                assert_eq!(s.heard(&path).0, full, "{rate}");
                hours.switch(&path, false).unwrap().unwrap();
                assert_eq!(s.heard(&path).0, again, "{rate}");
            }
            assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), date);
            let data = std::fs::read(&path).unwrap();
            let has = |s: &str| data.windows(s.len()).any(|w| w == s.as_bytes());
            assert!(has("W1AW") && has("CQWWCW") && has("S&P, Qsorder by K3IT [part "), "the other tags stay");
            assert_eq!(std::fs::read_dir(path.parent().unwrap()).unwrap().count(), 1, "one file for a QSO");
        };
        std::thread::scope(|s| [8000, 11025, 24000, 48000].map(|rate| s.spawn(move || check(rate))).map(|_| ()));
    }

    #[test]
    fn across_the_hour() {
        let s = Station::new("across", 11025, earlier());
        s.hour(0.0, 60.7);
        s.hour(60.7, 120.0);
        let path = s.clip((55.5, 66.5), (40.5, 85.5));
        let native = s.heard(&path).0;
        Hours::default().switch(&path, true).unwrap().unwrap();
        let (full, off) = s.heard(&path);
        assert_eq!(full, (41..=85).collect::<Vec<_>>());
        assert!(off < 0.4, "{off}");
        Hours::default().switch(&path, false).unwrap().unwrap();
        assert_eq!(s.heard(&path).0, native);
        // At the very beginning and end of the files.
        let path = s.clip((2.0, 10.0), (0.0, 19.5));
        Hours::default().switch(&path, true).unwrap().unwrap();
        assert_eq!(s.heard(&path).0, (0..20).collect::<Vec<_>>());
    }

    #[test]
    fn what_is_missing_leaves_the_recording_as_it_is() {
        let s = Station::new("missing", 11025, earlier());
        let refused = |s: &Station, part, full, why: &str| {
            let path = s.clip(part, full);
            let before = std::fs::read(&path).unwrap();
            let e = format!("{:#}", Hours::default().switch(&path, true).unwrap_err());
            assert!(e.contains(why), "{e}");
            assert!(std::fs::read(&path).unwrap() == before);
        };
        let part = "have only a part";
        s.hour(0.0, 50.0);
        refused(&s, (30.0, 40.0), (10.0, 55.0), part);
        refused(&s, (80.0, 90.0), (70.0, 115.0), "no hourly file");
        s.hour(60.0, 100.0); // with a hole before it
        refused(&s, (45.0, 49.0), (30.0, 75.0), part);
        refused(&s, (62.0, 70.0), (52.0, 90.0), "no hourly file");
        // One from an older qsorder.
        let old = Station::new("old", 11025, earlier());
        std::fs::rename(old.hour(0.0, 50.0), old.dir.join("new.mp3")).unwrap();
        let name = format!("CONTEST_AUDIO_{}Z.mp3", old.zero.format("%Y%m%d_%H%M"));
        old.write(&hourly_dir(&old.dir, old.zero.year()).join(name), (0.0, 50.0), Channels::Stereo, "");
        refused(&old, (30.0, 40.0), (10.0, 45.0), "older qsorder");
        // Right after the QSO.
        let now = Station::new("now", 11025, Utc::now() - TimeDelta::seconds(60));
        now.hour(0.0, 50.0);
        refused(&now, (30.0, 40.0), (18.0, 63.0), "try again in a few seconds");
        // Not a recording that was condensed, not even one of ours.
        let other = s.dir.join("CQWWCW_2026").join("other.mp3");
        s.write(&other, (0.0, 3.0), Channels::Left, "");
        assert!(Hours::default().switch(&other, true).is_err());
        std::fs::write(&other, b"ID3\x03\0\0\0\0\0\x20Qsorder by K3IT [part x] and so on").unwrap();
        assert!(Hours::default().switch(&other, true).is_err());
    }

    #[test]
    fn an_hourly_file_that_is_still_being_written() {
        let s = Station::new("growing", 11025, earlier());
        let path = s.hour(0.0, 50.0);
        let whole = std::fs::read(&path).unwrap();
        // It ends in the middle of a frame.
        std::fs::write(&path, &whole[..whole.len() * 3 / 4 + 1]).unwrap();
        let clip = s.clip((20.0, 25.0), (10.0, 35.0));
        let mut hours = Hours::default();
        hours.switch(&clip, true).unwrap().unwrap();
        assert_eq!(s.heard(&clip).0, (10..=35).collect::<Vec<_>>());
        let later = s.clip((30.0, 35.0), (20.0, 45.0));
        assert!(hours.switch(&later, true).is_err());
        std::fs::write(&path, &whole).unwrap();
        hours.switch(&later, true).unwrap().unwrap();
        assert_eq!(s.heard(&later).0, (20..=45).collect::<Vec<_>>());
    }
}
