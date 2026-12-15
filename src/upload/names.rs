//! Which recordings may be uploaded: QSO clips only, under names the site accepts.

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
    /// The site accepts only letters, digits, `.`, `_` and `-` (N1MM contest names may have more).
    BadChars,
}

impl fmt::Display for Skip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Skip::NotQso => "not a QSO clip",
            Skip::Hotkey => "hotkey and Snap clips are never uploaded",
            Skip::Continuous => "continuous recordings are never uploaded",
            Skip::BadChars => "name has characters the site doesn't accept",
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
    if !name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b)) {
        return Err(Skip::BadChars);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decides_what_may_be_uploaded() {
        let qso = "UT0UM_de_K3IT_OKOMDX_DX_CW_20160415_024745Z_14MHz.mp3";
        let cases: &[(&str, Result<(), Skip>)] = &[
            (qso, Ok(())),
            ("OKOMDX_DX_2016/UT0UM_de_K3IT_OKOMDX_DX_CW_20160415_024745Z_14MHz.mp3", Ok(())),
            ("CQ-WW-CW_2026/UT0UM_de_K3IT_CQ-WW-CW_CW_20261128_000102Z_3.5MHz_2.mp3", Ok(())),
            ("ARRL_2026/W1AW-P_de_K3IT-QRP_ARRL-DX_SSB_20260301_120000Z_28MHz_12.mp3", Ok(())),
            ("DX_2026/ut0um_de_k3it_dx_cw_20260101_000000z_7mhz.wav", Ok(())),
            ("AUDIO_2026/HOTKEY_de_AUDIO_AUDIO_RF_20261215_101010Z_0MHz.mp3", Err(Skip::Hotkey)),
            ("AUDIO_2026/HOTKEY_de_AUDIO_AUDIO_RF_20261215_101010Z_0MHz_2.mp3", Err(Skip::Hotkey)),
            ("AUDIO_2026/CONTEST_AUDIO_20261215_1000Z.mp3", Err(Skip::Continuous)),
            ("CONTEST_AUDIO_20261215_100000Z.mp3", Err(Skip::Continuous)),
            ("AUDIO_2026/UT0UM_de_K3IT_AUDIO_CW_20261215_101010Z_14MHz.mp3", Err(Skip::Continuous)),
            ("My Contest_2026/UT0UM_de_K3IT_My Contest_CW_20261215_101010Z_14MHz.mp3", Err(Skip::BadChars)),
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
