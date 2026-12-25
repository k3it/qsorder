//! N1MM Logger+ UDP packets: `<contactinfo>` for a new contact, `<contactreplace>` for an edited one.

use chrono::{DateTime, NaiveDate, Utc};
use std::path::{Path, PathBuf};

/// Where N1MM+ looks for recordings when a QSO is played from its log window: the "QsoRecording"
/// folder in N1MM's user files folder (Documents\N1MM Logger+). `None` when N1MM+ is not
/// installed for this user, or keeps its user files somewhere else.
pub fn recording_dir() -> Option<PathBuf> {
    recording_dir_in(&dirs::document_dir()?)
}

fn recording_dir_in(documents: &Path) -> Option<PathBuf> {
    let user_files = documents.join("N1MM Logger+");
    user_files.is_dir().then(|| user_files.join("QsoRecording"))
}

/// Whether `dir` is the folder that 4.x betas offered by default, "Contest Recordings" next to
/// "QsoRecording", where N1MM+ does not find the recordings.
pub fn is_old_default(dir: &Path) -> bool {
    recording_dir().is_some_and(|d| dir == d.with_file_name("Contest Recordings"))
}

#[derive(Debug, Clone, PartialEq)]
pub struct Contact {
    /// N1MM's own id of the contact; empty from loggers without one.
    pub id: String,
    pub call: String,
    pub mycall: String,
    pub mode: String,
    pub band: String,
    pub contest: String,
    pub station: u32,
    pub radio: u32,
    pub time: DateTime<Utc>,
    /// False when another networked N1MM computer relays a contact logged elsewhere.
    pub original: bool,
    /// Logged while running (calling CQ), or in search and pounce; `None` if the logger does not say.
    pub run: Option<bool>,
}

/// A contact that was edited in the log.
#[derive(Debug, Clone, PartialEq)]
pub struct Correction {
    /// As it is now,
    pub contact: Contact,
    /// and what it had before.
    pub old_call: String,
    pub old_time: DateTime<Utc>,
}

impl Correction {
    /// Whether this is about `c`, a contact logged earlier.
    pub fn is_about(&self, c: &Contact) -> bool {
        (!c.id.is_empty() && c.id == self.contact.id) || (c.call == self.old_call && c.time == self.old_time)
    }
}

/// N1MM broadcasts that are not new contacts. Some of them (call lookups, score reports)
/// also carry a call and a timestamp.
const NOT_CONTACTS: [&str; 7] =
    ["contactreplace", "contactdelete", "lookupinfo", "dynamicresults", "spot", "radioinfo", "appinfo"];

/// A broadcast of the logger.
#[derive(Debug, Clone, PartialEq)]
pub enum Packet {
    /// A new contact: N1MM's `<contactinfo>` or a look-alike from another logger. Like 2.x, it needs a
    /// call, my call, band, mode and a timestamp.
    New(Contact),
    /// N1MM's `<contactreplace>`, if it has the old call and time: without them there is no telling
    /// which contact it is about.
    Corrected(Correction),
    /// Anything else, with its name: deletes, lookups, scores, spots, radio info...
    Other(String),
}

/// Reads a packet; `None` for junk.
pub fn read(xml: &str, now: DateTime<Utc>) -> Option<Packet> {
    let doc = roxmltree::Document::parse(xml.trim_start_matches('\u{feff}')).ok()?;
    let root = doc.root_element();
    let name = root.tag_name().name();
    let known = if name.eq_ignore_ascii_case("contactreplace") {
        correction(root, now).map(Packet::Corrected)
    } else if NOT_CONTACTS.iter().any(|t| name.eq_ignore_ascii_case(t)) {
        None
    } else {
        contact(root, now).map(Packet::New)
    };
    Some(known.unwrap_or_else(|| Packet::Other(name.into())))
}

/// The contact in a packet about a new one.
#[cfg(test)]
pub fn parse(xml: &str, now: DateTime<Utc>) -> Option<Contact> {
    if let Packet::New(c) = read(xml, now)? { Some(c) } else { None }
}

fn correction(packet: roxmltree::Node, now: DateTime<Utc>) -> Option<Correction> {
    let old_call = Some(text(packet, "oldcall")).filter(|c| !c.is_empty())?;
    let old_time = parse_time(&text(packet, "oldtimestamp"), now)?;
    Some(Correction { contact: contact(packet, now)?, old_call, old_time })
}

/// The text of a field; empty if there is none.
fn text(packet: roxmltree::Node, tag: &str) -> String {
    let field = packet.children().find(|n| n.has_tag_name(tag));
    field.and_then(|n| n.text()).map(str::trim).unwrap_or_default().to_string()
}

fn contact(packet: roxmltree::Node, now: DateTime<Utc>) -> Option<Contact> {
    let get = |tag: &str| text(packet, tag);
    let num = |tag: &str| get(tag).parse().unwrap_or(0);
    let (call, mycall, mode, band) = (get("call"), get("mycall"), get("mode"), get("band"));
    if [&call, &mycall, &mode, &band].iter().any(|v| v.is_empty()) {
        return None;
    }
    Some(Contact {
        id: get("ID"),
        call,
        mycall,
        mode,
        band,
        contest: get("contestname"),
        station: num("NetworkedCompNr"),
        radio: num("radionr"),
        time: parse_time(&get("timestamp"), now)?,
        original: !get("IsOriginal").eq_ignore_ascii_case("false"),
        run: match get("IsRunQSO").to_ascii_lowercase().as_str() {
            "1" | "true" => Some(true),
            "0" | "false" => Some(false),
            _ => None,
        },
    })
}

/// Parses N1MM timestamps whatever the Windows locale: `2016-04-15 02:47:45`,
/// `15.04.2016 02.47.45`, `4/15/16 2:47:45 PM`... Ambiguous day/month orders resolve to the
/// candidate closest to `now`. Timestamps are UTC.
pub fn parse_time(s: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let n: Vec<u32> = s
        .split(|c: char| !c.is_ascii_digit())
        .filter(|p| !p.is_empty())
        .map(|p| p.parse().ok())
        .collect::<Option<_>>()?;
    let [a, b, c, h, m, sec] = n[..] else { return None };
    // 12-hour clocks: `2:47:45 PM`, `2:47:45 p.m.`
    let letters: String = s.chars().filter(char::is_ascii_alphabetic).collect::<String>().to_ascii_lowercase();
    let h = match (h, letters.as_str()) {
        (1..=11, "pm") => h + 12,
        (12, "am") => 0,
        _ => h,
    };
    let year = |y: u32| if y < 100 { y + 2000 } else { y } as i32;
    let candidates = if a > 999 { vec![(year(a), b, c)] } else { vec![(year(c), a, b), (year(c), b, a)] };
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
    #[test]
    fn recording_dir_only_when_n1mm_is_installed() {
        let docs = std::env::temp_dir().join(format!("qsorder-docs-{}", std::process::id()));
        std::fs::create_dir_all(&docs).unwrap();
        assert_eq!(super::recording_dir_in(&docs), None);
        std::fs::create_dir_all(docs.join("N1MM Logger+")).unwrap();
        assert_eq!(super::recording_dir_in(&docs), Some(docs.join("N1MM Logger+").join("QsoRecording")));
        std::fs::remove_dir_all(&docs).ok();
    }

    use super::*;

    const PACKET: &str = include_str!("../tests/udp-test-packet.xml");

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
        assert!(c.original);
        assert_eq!(c.run, Some(false));
        let run = |v: &str| parse(&PACKET.replace("<IsRunQSO>0<", &format!("<IsRunQSO>{v}<")), Utc::now()).unwrap().run;
        assert_eq!((run("1"), run("True"), run("False"), run("")), (Some(true), Some(true), Some(false), None));
        let relayed = parse(&PACKET.replace("<IsOriginal>True", "<IsOriginal>False"), Utc::now()).unwrap();
        assert!(!relayed.original);
    }

    #[test]
    fn rejects_other_packets() {
        let now = Utc::now();
        for root in ["contactreplace", "contactdelete", "lookupinfo", "dynamicresults"] {
            assert!(parse(&PACKET.replace("contactinfo", root), now).is_none(), "{root}");
        }
        // N1MM's score report carries the station's own call and a timestamp.
        let score = "<dynamicresults><contest>CQ-WW-CW</contest><call>K3IT</call><ops>K3IT</ops>\
                     <score>1234</score><timestamp>2016-04-15 02:47:45</timestamp></dynamicresults>";
        assert!(parse(score, now).is_none());
        assert!(parse(&score.replace("dynamicresults", "scorereport"), now).is_none(), "needs mycall, band, mode");
        assert_eq!(read("<RadioInfo><Freq>1</Freq></RadioInfo>", now), Some(Packet::Other("RadioInfo".into())));
        assert_eq!(read("garbage", now), None);
        assert!(parse(&PACKET.replace("2016-04-15 02:47:45", "blah"), now).is_none());
        assert!(parse(&PACKET.replace("<mycall>K3IT</mycall>", "<mycall></mycall>"), now).is_none());
    }

    #[test]
    fn parses_corrections() {
        let now = at("2016-04-15T02:50:00Z");
        let was = parse(PACKET, now).unwrap();
        let edit = |old: &str, id: &str| {
            let new = PACKET.replace("UT0UM", "UT0UN").replace("02:47:45", "02:48:00");
            let fields = format!("{old}<ID>{id}</ID></contactreplace>");
            new.replace("<contactinfo>", "<contactreplace>").replace("</contactinfo>", &fields)
        };
        let old = "<oldtimestamp>15.04.2016 02:47:45</oldtimestamp><oldcall>UT0UM</oldcall>";
        let corrected = |xml: &str| match read(xml, now) {
            Some(Packet::Corrected(c)) => Some(c),
            _ => None,
        };
        let c = corrected(&edit(old, "ab12")).unwrap();
        assert_eq!((c.old_call.as_str(), c.old_time), ("UT0UM", was.time));
        assert_eq!((c.contact.call.as_str(), c.contact.time), ("UT0UN", at("2016-04-15T02:48:00Z")));
        assert_eq!(c.contact.id, "ab12");
        assert!(c.is_about(&was), "by the old call and time");
        assert!(!c.is_about(&Contact { call: "UT0UN".into(), ..was.clone() }));
        let known = Contact { id: "ab12".into(), call: "UT0UO".into(), ..was.clone() };
        assert!(c.is_about(&known), "by its id, whatever the call was");
        assert!(!corrected(&edit(old, "")).unwrap().is_about(&Contact { call: "X".into(), ..was }), "no id");

        assert!(corrected(&edit("", "ab12")).is_none(), "nothing about before");
        assert!(corrected(&edit("<oldcall>UT0UM</oldcall>", "ab12")).is_none());
        assert!(corrected(PACKET).is_none(), "a new contact");
    }

    #[test]
    fn timestamp_locales() {
        let now = at("2024-03-05T12:00:00Z");
        let want = at("2024-03-05T11:59:30Z");
        for s in ["2024-03-05 11:59:30", "05.03.2024 11.59.30", "3/5/2024 11:59:30", "05/03/24 11:59:30"] {
            assert_eq!(parse_time(s, now), Some(want), "{s}");
        }
        assert_eq!(parse_time("13/5/2024 1:2:3", now), Some(at("2024-05-13T01:02:03Z")));
        for (s, want) in [
            ("3/5/2024 11:59:30 AM", "2024-03-05T11:59:30Z"),
            ("3/5/2024 1:02:03 PM", "2024-03-05T13:02:03Z"),
            ("3/5/2024 12:00:00 p.m.", "2024-03-05T12:00:00Z"),
            ("3/5/2024 12:30:00 AM", "2024-03-05T00:30:00Z"),
        ] {
            assert_eq!(parse_time(s, now), Some(at(want)), "{s}");
        }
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
