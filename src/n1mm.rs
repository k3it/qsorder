//! N1MM Logger+ `<contactinfo>` UDP packets.

use chrono::{DateTime, NaiveDate, Utc};

#[derive(Debug, Clone, PartialEq)]
pub struct Contact {
    pub call: String,
    pub mycall: String,
    pub mode: String,
    pub band: String,
    pub contest: String,
    pub station: u32,
    pub radio: u32,
    pub time: DateTime<Utc>,
}

/// Parses a new-contact packet: N1MM's `<contactinfo>` or a look-alike from another logger.
/// Edits, deletes, radio info and junk yield `None`.
pub fn parse(xml: &str, now: DateTime<Utc>) -> Option<Contact> {
    let doc = roxmltree::Document::parse(xml.trim_start_matches('\u{feff}')).ok()?;
    let root = doc.root_element();
    if ["contactreplace", "contactdelete"].contains(&root.tag_name().name()) {
        return None;
    }
    let get = |tag: &str| {
        root.children()
            .find(|n| n.has_tag_name(tag))
            .and_then(|n| n.text())
            .map(str::trim)
            .unwrap_or_default()
            .to_string()
    };
    let num = |tag: &str| get(tag).parse().unwrap_or(0);
    let call = get("call");
    if call.is_empty() {
        return None;
    }
    Some(Contact {
        call,
        mycall: get("mycall"),
        mode: get("mode"),
        band: get("band"),
        contest: get("contestname"),
        station: num("NetworkedCompNr"),
        radio: num("radionr"),
        time: parse_time(&get("timestamp"), now)?,
    })
}

/// Parses N1MM timestamps whatever the Windows locale: `2016-04-15 02:47:45`,
/// `15.04.2016 02.47.45`, `4/15/16 2:47:45`... Ambiguous day/month orders resolve to the
/// candidate closest to `now`. Timestamps are UTC.
pub fn parse_time(s: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let n: Vec<u32> = s
        .split(|c: char| !c.is_ascii_digit())
        .filter(|p| !p.is_empty())
        .map(|p| p.parse().ok())
        .collect::<Option<_>>()?;
    let [a, b, c, h, m, sec] = n[..] else { return None };
    let year = |y: u32| if y < 100 { y + 2000 } else { y } as i32;
    let candidates = if a > 999 {
        vec![(year(a), b, c)]
    } else {
        vec![(year(c), a, b), (year(c), b, a)]
    };
    candidates
        .into_iter()
        .filter_map(|(y, mo, d)| NaiveDate::from_ymd_opt(y, mo, d)?.and_hms_opt(h, m, sec))
        .map(|t| t.and_utc())
        .min_by_key(|t| (*t - now).abs())
}

/// Remembers recently seen packets so duplicates (multiple broadcast targets, resends) are skipped.
#[derive(Default)]
pub struct Dedup(std::collections::VecDeque<u64>);

impl Dedup {
    pub fn is_new(&mut self, data: &[u8]) -> bool {
        use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};
        let h = BuildHasherDefault::<DefaultHasher>::default().hash_one(data);
        if self.0.contains(&h) {
            return false;
        }
        if self.0.len() == 256 {
            self.0.pop_front();
        }
        self.0.push_back(h);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PACKET: &str = include_str!("../test/udp-test-packet.xml");

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().to_utc()
    }

    #[test]
    fn parses_contactinfo() {
        let c = parse(PACKET, Utc::now()).unwrap();
        assert_eq!((c.call.as_str(), c.mycall.as_str()), ("UT0UM", "K3IT"));
        assert_eq!((c.mode.as_str(), c.band.as_str()), ("CW", "14"));
        assert_eq!((c.contest.as_str(), c.station, c.radio), ("OKOMDX_DX", 0, 1));
        assert_eq!(c.time, at("2016-04-15T02:47:45Z"));
    }

    #[test]
    fn rejects_other_packets() {
        let now = Utc::now();
        assert!(parse(&PACKET.replace("contactinfo", "contactreplace"), now).is_none());
        assert!(parse("<RadioInfo><Freq>1</Freq></RadioInfo>", now).is_none());
        assert!(parse("garbage", now).is_none());
        assert!(parse(&PACKET.replace("2016-04-15 02:47:45", "blah"), now).is_none());
    }

    #[test]
    fn timestamp_locales() {
        let now = at("2024-03-05T12:00:00Z");
        let want = at("2024-03-05T11:59:30Z");
        for s in ["2024-03-05 11:59:30", "05.03.2024 11.59.30", "3/5/2024 11:59:30", "05/03/24 11:59:30"] {
            assert_eq!(parse_time(s, now), Some(want), "{s}");
        }
        assert_eq!(parse_time("13/5/2024 1:2:3", now), Some(at("2024-05-13T01:02:03Z")));
        assert_eq!(parse_time("2024-03-05", now), None);
    }

    #[test]
    fn dedup() {
        let mut d = Dedup::default();
        assert!(d.is_new(b"a"));
        assert!(!d.is_new(b"a"));
        assert!(d.is_new(b"b"));
    }
}
