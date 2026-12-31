//! Which recordings may be uploaded: QSO clips only, under names the site accepts.

use crate::full;
use std::{fmt, path::Path};

/// Why a file is not uploaded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Skip {
    /// Not named like a QSO clip (`<call>_de_<mycall>_…_<band>MHz.mp3`).
    NotQso,
    /// A hotkey or Snap clip (`HOTKEY_de_AUDIO_…`).
    Hotkey,
    /// A continuous recording (`AUDIO_<year>/CONTEST_AUDIO_…`).
    Continuous,
    /// The site accepts only letters, digits, `.`, `_` and `-`, a decimal comma in the band, and
    /// spaces and apostrophes in the contest (N1MM contest names may have more).
    BadChars,
    /// The contents are not what the name says: empty, zeroed, cut to pieces, or something else renamed.
    BadAudio,
}

impl fmt::Display for Skip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Skip::NotQso => "not a QSO clip",
            Skip::Hotkey => "hotkey and Snap clips are never uploaded",
            Skip::Continuous => "continuous recordings are never uploaded",
            Skip::BadChars => "name has characters the site doesn't accept",
            Skip::BadAudio => "empty or not a real MP3/WAV file",
        })
    }
}

/// The file's name as the site knows it: lower case.
pub fn site_name(path: &Path) -> Option<String> {
    Some(path.file_name()?.to_str()?.to_lowercase())
}

/// Passes QSO clips whose names the site accepts.
pub fn upload_check(path: &Path) -> Result<(), Skip> {
    let raw = path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
    let in_audio_dir = path.parent().and_then(Path::file_name).map(|d| d.to_string_lossy()).is_some_and(|d| {
        d.get(..6).is_some_and(|p| p.eq_ignore_ascii_case("AUDIO_"))
            && d.len() == 10
            && d[6..].bytes().all(|b| b.is_ascii_digit())
    });
    let name = raw.to_lowercase();
    if name.starts_with("contest_audio_") {
        return Err(Skip::Continuous);
    }
    let Some(stem) = name.strip_suffix(".mp3").or_else(|| name.strip_suffix(".wav")) else {
        return Err(Skip::NotQso);
    };
    // A second clip in the same second ends in `MHz_2`: the fields are read from the end.
    let stem = match stem.rsplit_once('_') {
        Some((head, n)) if head.ends_with("mhz") && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => head,
        _ => stem,
    };
    let Some(fields) = stem.strip_suffix("mhz") else {
        return Err(Skip::NotQso);
    };
    // <dx>, de, <mycall>, <contest…>, <mode>, <date>, <time>Z, <band>
    let parts: Vec<&str> = fields.split('_').collect();
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let n = parts.len();
    if n < 8
        || parts[1] != "de"
        || parts[0].is_empty()
        || !digits(parts[n - 3])
        || !digits(parts[n - 2].trim_end_matches('z'))
        || parts[n - 1].is_empty()
    {
        return Err(Skip::NotQso);
    }
    if parts[0] == "hotkey" {
        return Err(Skip::Hotkey);
    }
    if in_audio_dir {
        return Err(Skip::Continuous);
    }
    // On a PC with a decimal comma, N1MM sends the band as `3,5`. That one comma is fine, and the
    // name is sent as it is: the site finds the copies it has by name.
    let band_comma = parts[n - 1].split_once(',').is_some_and(|(mhz, dial)| digits(mhz) && digits(dial));
    let allowed = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-,".contains(&b);
    // Operators name their own contests in N1MM: `CQ WPX Contest`, `Kubok ''Ataman''`.
    let contest = |i: usize| (3..n - 4).contains(&i);
    let spaced = |b: u8| b == b' ' || b == b'\'';
    let fields_ok = parts.iter().enumerate().all(|(i, p)| p.bytes().all(|b| allowed(b) || (contest(i) && spaced(b))));
    if name.matches(',').count() != usize::from(band_comma) || !fields_ok {
        return Err(Skip::BadChars);
    }
    Ok(())
}

/// Passes files that are what their name says, an MP3 or a WAV, with the audio in them from start to
/// end, as the site requires.
pub fn audio_check(path: &Path, file: &[u8]) -> Result<(), Skip> {
    let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    let ok = match ext.as_str() {
        "mp3" => full::is_whole(file),
        "wav" => wav_is_whole(file),
        _ => false,
    };
    if ok { Ok(()) } else { Err(Skip::BadAudio) }
}

/// The format of the audio, and then the audio.
fn wav_is_whole(file: &[u8]) -> bool {
    let Some(mut rest) = file.strip_prefix(b"RIFF").and_then(|f| f.get(4..)?.strip_prefix(b"WAVE")) else {
        return false;
    };
    let mut format = false;
    while let Some((h, more)) = rest.split_first_chunk::<8>() {
        match &h[..4] {
            b"data" => return format,
            b"fmt " => format = true,
            _ => {}
        }
        let len = u32::from_le_bytes([h[4], h[5], h[6], h[7]]) as usize;
        rest = more.get(len.saturating_add(len % 2)..).unwrap_or_default();
    }
    false
}

/// The station's call and the QSO time (Unix seconds, UTC) of a clip, from its site name. The
/// call is as written in the name (`k3it-p`); the time needs seconds in the name, else `None`.
pub fn qso_of(site_name: &str) -> Option<(String, Option<i64>)> {
    let stem = site_name.strip_suffix(".mp3").or_else(|| site_name.strip_suffix(".wav"))?;
    let stem = match stem.rsplit_once('_') {
        Some((head, n)) if head.ends_with("mhz") && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => head,
        _ => stem,
    };
    let parts: Vec<&str> = stem.strip_suffix("mhz")?.split('_').collect();
    let n = parts.len();
    if n < 8 || parts[1] != "de" {
        return None;
    }
    let digits: String = format!("{}{}", parts[n - 3], parts[n - 2]).chars().filter(char::is_ascii_digit).collect();
    let time = (digits.len() >= 14)
        .then(|| chrono::NaiveDateTime::parse_from_str(&digits[..14], "%Y%m%d%H%M%S").ok())
        .flatten()
        .map(|t| t.and_utc().timestamp());
    Some((parts[2].to_owned(), time))
}

/// The call free uploads and backfill codes count against: `k3it-p`, `w1-k3it` → `k3it`. Drops
/// portable suffixes and single digits, then keeps the longest part (the later one on a tie).
pub fn base_call(call: &str) -> String {
    const SUFFIXES: [&str; 8] = ["p", "m", "mm", "am", "qrp", "a", "lh", "r"];
    let keep = |p: &&str| !p.is_empty() && !SUFFIXES.contains(p) && !(p.len() == 1 && p.as_bytes()[0].is_ascii_digit());
    let parts: Vec<&str> = call.split('-').filter(keep).collect();
    match parts.iter().copied().reduce(|best, p| if p.len() >= best.len() { p } else { best }) {
        Some(b) => b.to_owned(),
        None => call.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calls_and_times_from_names() {
        let t = |s: &str| chrono::DateTime::parse_from_rfc3339(s).unwrap().timestamp();
        assert_eq!(
            qso_of("ut0um_de_k3it_okomdx_dx_cw_20160415_024745z_14mhz.mp3"),
            Some(("k3it".into(), Some(t("2016-04-15T02:47:45Z"))))
        );
        assert_eq!(
            qso_of("w1aw-p_de_k3it-qrp_arrl-dx_ssb_20260301_120000z_28mhz_12.mp3"),
            Some(("k3it-qrp".into(), Some(t("2026-03-01T12:00:00Z"))))
        );
        assert_eq!(qso_of("ut0um_de_k3it_dx_cw_20260101_0000z_7mhz.mp3"), Some(("k3it".into(), None)), "no seconds");
        assert_eq!(
            qso_of("uy5ar_de_ly4oo_cqwwssb_lsb_20161030_044115z_3,5mhz.mp3"),
            Some(("ly4oo".into(), Some(t("2016-10-30T04:41:15Z")))),
            "a decimal comma"
        );
        assert_eq!(qso_of("notes.mp3"), None);
        for (call, base) in [
            ("k3it", "k3it"),
            ("k3it-p", "k3it"),
            ("w1-k3it", "k3it"),
            ("k3it-qrp", "k3it"),
            ("dl-k3it-mm", "k3it"),
            ("ea8-dl1abc", "dl1abc"),
            ("k3it-2", "k3it"),
            ("p", "p"),
        ] {
            assert_eq!(base_call(call), base, "{call}");
        }
    }

    #[test]
    fn contents_match_the_extension() {
        // Frames of 104 bytes: 32 kbit/s at 44.1 kHz, and at 22.05 kHz.
        let frame = |head: &[u8]| [head, &[7; 100]].concat();
        let (mpeg1, mpeg2) = (frame(b"\xff\xfb\x10\x00"), frame(b"\xff\xf3\x40\xc0"));
        let tag = b"ID3\x03\0\0\0\0\0\x04tags";
        let wav = b"RIFF\x24\0\0\0WAVEfmt \x03\0\0\0abc\0data\0\0\0\0";
        let cases: &[(&str, &[u8], bool)] = &[
            ("a.mp3", &mpeg1.repeat(9), true),
            ("a.MP3", &[&tag[..], &mpeg2.repeat(9)].concat(), true),
            ("a.mp3", &[&mpeg1.repeat(20)[..], b"TAG", &[0; 125]].concat(), true),
            ("a.mp3", &mpeg1.repeat(9)[..900], true), // the last frame is cut off
            ("a.mp3", &[&mpeg1.repeat(9)[..], &[0; 200]].concat(), false),
            ("a.mp3", tag, false),
            ("a.mp3", b"ID3\x03\0\0\x7f\x7f\x7f\x7fa tag longer than the file", false),
            ("a.mp3", b"\xff\xe0", false),
            ("a.mp3", b"\xff", false),
            ("a.mp3", b"", false),
            ("a.mp3", &[0; 3000], false),
            ("a.mp3", b"some text...", false),
            ("a.mp3", wav, false),
            ("a.wav", wav, true),
            ("a.WAV", wav, true),
            ("a.wav", &wav[..24], false), // no audio
            ("a.wav", b"RIFF\x24\0\0\0WAVEdata\0\0\0\0", false),
            ("a.wav", b"RIFF\x24\0\0\0AVI fmt \0\0\0\0data\0\0\0\0", false),
            ("a.wav", &mpeg1.repeat(9), false),
            ("a.wav", b"", false),
        ];
        for (name, file, good) in cases {
            assert_eq!(audio_check(Path::new(name), file).is_ok(), *good, "{name} {file:?}");
        }
    }

    #[test]
    fn decides_what_may_be_uploaded() {
        let qso = "UT0UM_de_K3IT_OKOMDX_DX_CW_20160415_024745Z_14MHz.mp3";
        let cases: &[(&str, Result<(), Skip>)] = &[
            (qso, Ok(())),
            ("OKOMDX_DX_2016/UT0UM_de_K3IT_OKOMDX_DX_CW_20160415_024745Z_14MHz.mp3", Ok(())),
            ("CQ-WW-CW_2026/UT0UM_de_K3IT_CQ-WW-CW_CW_20261128_000102Z_3.5MHz_2.mp3", Ok(())),
            ("ARRL_2026/W1AW-P_de_K3IT-QRP_ARRL-DX_SSB_20260301_120000Z_28MHz_12.mp3", Ok(())),
            ("DX_2026/ut0um_de_k3it_dx_cw_20260101_000000z_7mhz.wav", Ok(())),
            ("CQWWSSB_2016/UY5AR_de_LY4OO_CQWWSSB_LSB_20161030_044115Z_3,5MHz.mp3", Ok(())),
            ("X_2026/UT0UM_de_K3IT_X_CW_20261215_101010Z_1,8MHz_2.wav", Ok(())),
            ("X_2026/UT0UM_de_K3IT_X_CW_20261215_101010Z_3,MHz.mp3", Err(Skip::BadChars)),
            ("X_2026/UT0UM_de_K3IT_X_CW_20261215_101010Z_,5MHz.mp3", Err(Skip::BadChars)),
            ("X_2026/UT0UM_de_K3IT_X_CW_20261215_101010Z_3,5,1MHz.mp3", Err(Skip::BadChars)),
            ("X_2026/UT0UM_de_K3IT_A,B_CW_20261215_101010Z_3,5MHz.mp3", Err(Skip::BadChars)),
            ("X_2026/UT0UM_de_K3IT_3,5MHZ_CW_20261215_101010Z_3,5MHz.mp3", Err(Skip::BadChars)),
            ("X_2026/UT0UM_de_K3IT_1,2_CW_20261215_101010Z_14MHz.mp3", Err(Skip::BadChars)),
            ("AUDIO_2026/HOTKEY_de_AUDIO_AUDIO_RF_20261215_101010Z_0MHz.mp3", Err(Skip::Hotkey)),
            ("AUDIO_2026/HOTKEY_de_AUDIO_AUDIO_RF_20261215_101010Z_0MHz_2.mp3", Err(Skip::Hotkey)),
            ("AUDIO_2026/CONTEST_AUDIO_20261215_1000Z.mp3", Err(Skip::Continuous)),
            ("CONTEST_AUDIO_20261215_100000Z.mp3", Err(Skip::Continuous)),
            ("AUDIO_2026/UT0UM_de_K3IT_AUDIO_CW_20261215_101010Z_14MHz.mp3", Err(Skip::Continuous)),
            ("My Contest_2026/UT0UM_de_K3IT_My Contest_CW_20261215_101010Z_14MHz.mp3", Ok(())),
            ("X_2017/D1WA_de_R9CD_Kubok ''Ataman''_CW_20170317_193559Z_3.516848MHz.mp3", Ok(())),
            ("X_2026/UT0UM_de_K3IT-P_My_Own Contest_X_SSB_20261215_101010Z_3,5MHz_2.mp3", Ok(())),
            ("X_2026/UT 0UM_de_K3IT_My Contest_CW_20261215_101010Z_14MHz.mp3", Err(Skip::BadChars)),
            ("X_2026/UT0UM_de_K3'IT_My Contest_CW_20261215_101010Z_14MHz.mp3", Err(Skip::BadChars)),
            ("X_2026/UT0UM_de_K3IT_My Contest_C W_20261215_101010Z_14MHz.mp3", Err(Skip::BadChars)),
            ("X_2026/UT0UM_de_K3IT_My Contest_CW_20261215_101010Z_14 MHz.mp3", Err(Skip::BadChars)),
            ("X_2026/UT0UM_de_K3IT_My+Contest 1_CW_20261215_101010Z_14MHz.mp3", Err(Skip::BadChars)),
            ("X_2026/UT0UM_de_K3IT_My Contest_CW_20261215_101010Z_14MHz (1).mp3", Err(Skip::NotQso)),
            ("X_2026/UT0UM_de_K3IT_RÉGION+1_CW_20261215_101010Z_14MHz.mp3", Err(Skip::BadChars)),
            ("X_2026/OK1'A_de_K3IT_X_CW_20261215_101010Z_14MHz.mp3", Err(Skip::BadChars)),
            ("UT0UM_de_K3IT_OKOMDX_DX_CW_20160415_024745Z_14MHz.ogg", Err(Skip::NotQso)),
            ("UT0UM_K3IT_OKOMDX_DX_CW_20160415_024745Z_14MHz.mp3", Err(Skip::NotQso)),
            ("UT0UM_de_K3IT_OKOMDX_DX_CW_20160415_024745Z.mp3", Err(Skip::NotQso)),
            ("UT0UM_de_K3IT_CW_14MHz.mp3", Err(Skip::NotQso)),
            ("_de_K3IT_OKOMDX_DX_CW_20160415_024745Z_14MHz.mp3", Err(Skip::NotQso)),
            ("notes.txt", Err(Skip::NotQso)),
            ("", Err(Skip::NotQso)),
        ];
        for (path, want) in cases {
            assert_eq!(upload_check(Path::new(path)), *want, "{path}");
        }
        assert_eq!(site_name(Path::new("DX_2026").join(qso).as_path()).unwrap(), qso.to_lowercase());
    }
}
