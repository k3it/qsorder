//! Where a condensed recording begins and ends, from what the logger tells about its radio: the
//! messages it sends, changes of frequency, calls entered and QSOs logged. No sound is looked at.
//! What is not known makes a recording longer, never shorter.

use crate::{
    config::Config,
    n1mm::{Lookup, RadioInfo},
};
use chrono::{DateTime, TimeDelta, Utc};
use std::{collections::VecDeque, net::IpAddr};

type Time = DateTime<Utc>;

/// The computer that sends the packets, its name, and the number of the radio.
pub type Source = (IpAddr, String, u32);

/// A QSO is not made in less. What happened later than this before the log entry (a CQ, a change of
/// frequency) came after the QSO, which was logged late.
const SHORTEST: TimeDelta = TimeDelta::seconds(3);
/// If the time of a QSO is off by more, there is no telling what belongs to it.
const CLOCKS_AGREE: TimeDelta = TimeDelta::seconds(3);
/// The TU or the exchange may start this long after the log entry.
const SOON: TimeDelta = TimeDelta::seconds(2);
/// Messages with a shorter pause in between are one: the logger may send the TU right behind the
/// exchange. Also what is left at the end of a TU.
const PAUSE: TimeDelta = TimeDelta::milliseconds(500);
/// A message that began earlier than this before the log entry is not the TU.
const TU_BEFORE: TimeDelta = TimeDelta::seconds(1);
/// Another frequency, in units of 10 Hz.
const MOVED: i64 = 20;
/// Kept of each kind, and radios.
const MAX: usize = 1000;
const MAX_RADIOS: usize = 16;

/// A QSO that was logged.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Qso {
    /// Its time in the log, in whole seconds,
    pub log: Time,
    /// and when the logger told about it.
    pub came: Time,
    /// `false` also if the logger does not say.
    pub run: bool,
}

/// What to keep of the audio.
#[derive(Clone, Debug, PartialEq)]
pub struct Cut {
    pub start: Time,
    pub end: Time,
    /// What decided, for the log.
    pub why: String,
    /// The span of a normal recording, if this is less.
    pub full: Option<(Time, Time)>,
}

/// A message that the logger sent.
struct Message {
    start: Time,
    /// `None` while it is on air.
    end: Option<Time>,
    /// A CQ, or another one that belongs to no QSO.
    cq: bool,
}

/// What happened on one radio, oldest first.
#[derive(Default)]
struct Radio {
    messages: VecDeque<Message>,
    /// The last function key, to tell when another message follows without a pause.
    key: String,
    freq: i64,
    moves: VecDeque<Time>,
    lookups: VecDeque<Time>,
    qsos: VecDeque<Qso>,
}

#[derive(Default)]
pub struct History {
    /// The one heard last is at the end.
    radios: Vec<(Source, Radio)>,
}

impl History {
    pub fn radio(&mut self, from: IpAddr, info: &RadioInfo, now: Time) {
        let r = self.of(&(from, info.computer.clone(), info.radio));
        if info.freq != 0 && (info.freq - r.freq).abs() > MOVED {
            if r.freq != 0 {
                push(&mut r.moves, now);
            }
            r.freq = info.freq;
        }
        let key = info.message.to_ascii_uppercase();
        let another = key != r.key;
        if let Some(m) = r.messages.back_mut().filter(|m| m.end.is_none() && (another || !info.sending)) {
            m.end = Some(now);
        }
        if info.sending && r.messages.back().is_none_or(|m| m.end.is_some()) {
            let cq = ["CQ", "QRL", "QRZ"].iter().any(|w| key.contains(w));
            push(&mut r.messages, Message { start: now, end: None, cq });
        }
        r.key = key;
    }

    pub fn lookup(&mut self, from: IpAddr, l: &Lookup) {
        push(&mut self.of(&(from, l.computer.clone(), l.radio)).lookups, l.time);
    }

    pub fn logged(&mut self, source: &Source, qso: Qso) {
        push(&mut self.of(source).qsos, qso);
    }

    /// The part to keep of a QSO that was `logged`; `None` as long as its end is not known. The later
    /// `now` is, the more is known: at `qso.log + cfg.post` it always is.
    pub fn cut(&self, source: &Source, qso: &Qso, cfg: &Config, now: Time) -> Option<Cut> {
        let secs = |s: u32| TimeDelta::seconds(s as i64);
        let (first, last) = (qso.log - secs(cfg.pre), qso.log + secs(cfg.post));
        if (qso.came - qso.log).abs() > CLOCKS_AGREE {
            return (now >= last).then(|| Cut {
                start: first,
                end: last,
                why: "not condensed, its time is off".into(),
                full: None,
            });
        }
        if now < (qso.came + SOON).min(last) {
            return None;
        }
        let nothing = Radio::default();
        let r = self.radios.iter().find(|(s, _)| s == source).map_or(&nothing, |(_, r)| r);
        let sent = r.sent_at(qso);
        // One that never ends: its end was missed, so the messages tell nothing here.
        let endless = sent.as_ref().is_some_and(|s| s.end.is_none());
        if endless && now < last {
            return None;
        }
        let messages = if endless { &nothing.messages } else { &r.messages };
        let sent = sent.filter(|_| !endless);

        let tail = qso.log + secs(cfg.tail);
        let (after, mut end, mut to) = match sent.as_ref().and_then(|s| Some((s.last, s.end?))) {
            Some((_, end)) if !qso.run => (end, end + secs(cfg.tail), "after the exchange"),
            Some((began, end)) if began > qso.came - TU_BEFORE => (end, end + PAUSE, "end of TU"),
            // The exchange: the TU is still to come, by hand.
            Some((_, end)) => (end, tail.max(end + PAUSE), "after the log entry"),
            None => (qso.came, tail, "after the log entry"),
        };
        // A CQ that was on air when the QSO was logged came after the QSO.
        let next = messages.iter().filter(|m| m.start > after || m.cq && m.end.is_none_or(|e| e > after));
        for (t, why) in [
            (next.map(|m| m.start.max(after)).min(), "next message"),
            (r.moves.iter().copied().find(|t| *t > after), "frequency change"),
            (r.lookups.iter().copied().filter(|t| *t > after).min(), "next call"),
            (Some(last), "limit"),
        ] {
            if let Some(t) = t.filter(|t| *t < end) {
                (end, to) = (t, why);
            }
        }
        if now < end {
            return None; // something may still come before
        }

        // The earliest that it can begin:
        let mut start = (first, "limit");
        let mut not_before = |t: Option<Time>, why| {
            if let Some(t) = t.filter(|t| *t > start.0) {
                start = (t, why);
            }
        };
        let known = qso.came - SHORTEST;
        let before = r.qsos.iter().rfind(|q| q.came < qso.came && q.came <= known);
        not_before(before.map(|q| q.log), "last QSO");
        let tu = before.filter(|q| q.run).and_then(|q| r.sent_at(q)?.end);
        not_before(tu.filter(|t| *t <= known), "last QSO");
        not_before(messages.iter().filter(|m| m.cq).filter_map(|m| m.end).rfind(|t| *t <= known), "CQ");
        not_before(r.moves.iter().copied().rfind(|t| *t <= known), "frequency change");

        // Then the first sign of it. The other station was heard just before that.
        let (from, mut why) = start;
        let own: Vec<_> = messages.iter().filter(|m| !m.cq && m.start >= from && m.start <= qso.came + SOON).collect();
        let until = sent.as_ref().map_or(own.len(), |s| own.iter().filter(|m| m.start <= s.last).count());
        let own = &own[..until];
        // The last message is the TU, or in S&P the exchange, and not a sign of the beginning: what came
        // before may have been spoken, or sent with a paddle. In S&P, my call is sent until it is heard.
        let own = own.split_last().map_or(&[][..], |(_, before)| before);
        let own =
            if qso.run { own.first() } else { own.iter().rfind(|m| sent.as_ref().is_none_or(|s| m.start < s.first)) };
        let own = own.map(|m| (m.start, "own message"));
        let lookup = r.lookups.iter().copied().filter(|t| *t >= from && *t <= qso.came).min().map(|t| (t, "lookup"));
        let sign = if qso.run { own.into_iter().chain(lookup).min_by_key(|(t, _)| *t) } else { own.or(lookup) };
        let mut start = from;
        if let Some((t, sign)) = sign.filter(|(t, _)| *t - secs(cfg.lead) > from) {
            (start, why) = (t - secs(cfg.lead), sign);
        }
        Some(Cut { start, end, why: format!("from {why} to {to}"), full: Some((first, last)) })
    }

    /// The history of a radio. The number of them is limited: anybody on the network could make up more.
    fn of(&mut self, source: &Source) -> &mut Radio {
        let radio = match self.radios.iter().position(|(s, _)| s == source) {
            Some(n) => self.radios.remove(n),
            None => (source.clone(), Radio::default()),
        };
        if self.radios.len() == MAX_RADIOS {
            self.radios.remove(0);
        }
        self.radios.push(radio);
        &mut self.radios.last_mut().expect("just added").1
    }
}

/// What was on air when a QSO was logged, or right after: one message, or more without a pause.
struct Sent {
    /// When the first message and the last one began.
    first: Time,
    last: Time,
    end: Option<Time>,
}

impl Radio {
    fn sent_at(&self, qso: &Qso) -> Option<Sent> {
        let at_log = |m: &&Message| !m.cq && m.start <= qso.came + SOON && m.end.is_none_or(|e| e >= qso.came);
        let mut messages = self.messages.iter().skip_while(|m| !at_log(m));
        let m = messages.next()?;
        let mut sent = Sent { first: m.start, last: m.start, end: m.end };
        for m in messages {
            if m.cq || sent.end.is_none_or(|e| m.start - e > PAUSE) {
                break;
            }
            (sent.last, sent.end) = (m.start, m.end);
        }
        Some(sent)
    }
}

fn push<T>(list: &mut VecDeque<T>, new: T) {
    if list.len() == MAX {
        list.pop_front();
    }
    list.push_back(new);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::n1mm::{self, Packet};
    use std::net::Ipv4Addr;

    /// In the order of time.
    type Packets = Vec<(Time, Packet)>;
    /// A cut, and when it was known.
    type Known = (Cut, Time);

    const HOME: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

    fn at(secs: f64) -> Time {
        let start: Time = "2026-12-29T02:00:00Z".parse().unwrap();
        start + TimeDelta::milliseconds((secs * 1000.0).round() as i64)
    }

    fn secs(t: Time) -> f64 {
        (t - at(0.0)).num_milliseconds() as f64 / 1000.0
    }

    /// Plays packets in the order of time, and asks for the cut of each QSO every tenth of a second, as
    /// the recorder does. Gives the cuts, and when each one was known.
    fn play(cfg: &Config, packets: &[(Time, Packet)]) -> Vec<Known> {
        let mut history = History::default();
        let mut qsos: Vec<(Source, Qso, Option<Known>)> = vec![];
        let (mut now, end) = (packets[0].0, packets.last().unwrap().0 + TimeDelta::seconds(cfg.post as i64 + 1));
        let mut left = packets.iter().peekable();
        while now <= end {
            while let Some((t, p)) = left.next_if(|(t, _)| *t <= now) {
                match p {
                    Packet::Radio(r) => history.radio(HOME, r, *t),
                    Packet::Lookup(l) => history.lookup(HOME, l),
                    Packet::New(c) => {
                        let source = (HOME, c.computer.clone(), c.radio);
                        let qso = Qso { log: c.time, came: *t, run: c.run == Some(true) };
                        history.logged(&source, qso);
                        qsos.push((source, qso, None));
                    }
                    _ => panic!("{p:?}"),
                }
            }
            for (source, qso, cut) in qsos.iter_mut().filter(|q| q.2.is_none()) {
                *cut = history.cut(source, qso, cfg, now).map(|c| (c, now));
            }
            now += TimeDelta::milliseconds(100);
        }
        qsos.into_iter().map(|q| q.2.expect("a cut for each QSO")).collect()
    }

    #[derive(Clone, Copy)]
    enum Do {
        /// A message goes on air, and off.
        Send(&'static str, f64),
        /// The radio tells the key that was pressed last, but nothing goes on air.
        Key(&'static str),
        Tune(i64),
        /// A call is entered, and the logger tells it that much later.
        Enter(f64),
        /// A QSO is logged.
        Run,
        SandP,
    }
    use Do::*;

    fn packets(events: &[(f64, Do)], radio: u32) -> Packets {
        let computer = || "SHACK".to_owned();
        let mut freq = 0;
        let mut out = vec![];
        for (t, what) in events {
            let info = |freq, sending, message: &str| {
                Packet::Radio(RadioInfo { computer: computer(), radio, freq, sending, message: message.into() })
            };
            // The time of the logger has whole seconds.
            let whole = |t: f64| at(t.floor());
            match *what {
                Send(key, long) => {
                    out.push((at(*t), info(freq, true, key)));
                    out.push((at(t + long), info(freq, false, "")));
                }
                Key(key) => out.push((at(*t), info(freq, false, key))),
                Tune(f) => {
                    if freq == 0 {
                        out.push((at(t - 1.0), info(1402500, false, ""))); // where it was before
                    }
                    freq = f;
                    out.push((at(*t), info(freq, false, "")));
                }
                Enter(late) => {
                    let l = Lookup { computer: computer(), radio, time: whole(*t) };
                    out.push((at(t + late), Packet::Lookup(l)));
                }
                Run | SandP => {
                    let mut c = n1mm::parse(include_str!("../tests/udp-test-packet.xml"), at(0.0)).unwrap();
                    let run = matches!(what, Run);
                    (c.time, c.run, c.computer, c.radio) = (whole(*t), Some(run), computer(), radio);
                    out.push((at(*t), Packet::New(c)));
                }
            }
        }
        // A message that follows without a pause: the one before does not go off air in between.
        out.sort_by_key(|(t, _)| *t);
        out
    }

    fn cfg() -> Config {
        Config { condensed: true, ..Config::default() }
    }

    /// The cuts of the QSOs, each as "start end why".
    fn cuts(events: &[(f64, Do)]) -> Vec<String> {
        let cuts = play(&cfg(), &packets(events, 1));
        cuts.iter().map(|(c, _)| format!("{} {} {}", secs(c.start), secs(c.end), c.why)).collect()
    }

    /// The same without the calls entered: unassisted categories do not tell them.
    fn unassisted(events: &[(f64, Do)]) -> Vec<String> {
        let events: Vec<_> = events.iter().copied().filter(|(_, e)| !matches!(e, Enter(_))).collect();
        cuts(&events)
    }

    #[test]
    fn a_run_with_function_keys() {
        let qso = [
            (100.0, Send("F1 Cq", 4.3)),
            (107.0, Enter(0.5)),
            (107.5, Send("F5 His Call+F2 Exch", 2.7)),
            (114.0, Send("F3 Tu", 1.9)),
            (114.03, Run),
            (117.0, Send("F1 Cq", 4.3)),
        ];
        // The lead would go back into the CQ.
        assert_eq!(cuts(&qso), ["104.3 116.4 from CQ to end of TU"]);
        let slow = qso.map(|(t, e)| if t > 105.0 { (t + 5.0, e) } else { (t, e) });
        assert_eq!(cuts(&slow), ["108 121.4 from lookup to end of TU"]);
        assert_eq!(unassisted(&slow), ["108.5 121.4 from own message to end of TU"]);
        // The TU starts just after the log entry, or a little later by hand.
        for late in [0.02, 1.9] {
            let tu = [(107.5, Send("F2 Exch", 2.7)), (114.0, Run), (114.0 + late, Send("F3 Tu", 1.9))];
            assert_eq!(cuts(&tu)[0], format!("103.5 {} from own message to end of TU", secs(at(116.4 + late))));
        }
        let (_, known) = &play(&cfg(), &packets(&qso, 1))[0];
        assert!(secs(*known) < 116.6, "known as soon as the TU has ended");
    }

    #[test]
    fn a_tu_queued_behind_the_exchange() {
        // Logged while the exchange is on air; the logger changes only the key.
        let qso = [(107.5, Send("F2 Exch", 2.7)), (109.0, Run), (110.2, Send("F3 Tu", 1.8))];
        assert_eq!(cuts(&qso), ["103.5 112.5 from own message to end of TU"]);
        // A keyer may leave a short pause.
        let qso = [(107.5, Send("F2 Exch", 2.7)), (109.0, Run), (110.5, Send("F3 Tu", 1.8))];
        assert_eq!(cuts(&qso), ["103.5 112.8 from own message to end of TU"]);
        // The TU is sent with a paddle: the exchange is not the end.
        let qso = [(107.5, Send("F2 Exch", 2.7)), (109.0, Run)];
        assert_eq!(cuts(&qso), ["84 114 from limit to after the log entry"]);
        // The next CQ right behind the TU, on one key.
        let qso = [(107.5, Send("F2 Exch", 2.7)), (112.0, Send("F3 Tu", 1.5)), (112.02, Run), (113.5, Send("Cq", 4.0))];
        assert_eq!(cuts(&qso), ["103.5 113.5 from own message to next message"]);
    }

    #[test]
    fn a_fast_run() {
        // 8 s apart, each caller right after the TU before.
        let events: Vec<_> = (0..4)
            .flat_map(|n| {
                let t = 100.0 + 8.0 * n as f64;
                [(t, Enter(2.0)), (t + 0.5, Send("F2 Exch", 2.5)), (t + 5.5, Send("F3 Tu", 1.0)), (t + 5.52, Run)]
            })
            .collect();
        for all in [cuts(&events), unassisted(&events)] {
            assert_eq!(
                all[1..],
                [
                    "106.5 115 from last QSO to end of TU",
                    "114.5 123 from last QSO to end of TU",
                    "122.5 131 from last QSO to end of TU",
                ]
            );
        }
    }

    #[test]
    fn a_microphone() {
        // Only the QSO is told, and in assisted categories the call.
        let qsos = [(90.0, Run), (97.0, Enter(3.0)), (103.0, Run), (106.0, Enter(0.0)), (112.0, SandP)];
        let log = cuts(&qsos);
        assert_eq!(log[1..], ["93 106 from lookup to next call", "103 117 from last QSO to after the log entry"]);
        assert_eq!(
            unassisted(&qsos)[1..],
            ["90 108 from last QSO to after the log entry", "103 117 from last QSO to after the log entry",]
        );
        // The CQ and the TU are recorded, the exchange is spoken: the TU is no sign of the beginning.
        let qso = [(80.0, Send("F1 Cq", 5.0)), (100.0, Send("F3 Tu", 1.0)), (100.01, Run)];
        assert_eq!(cuts(&qso), ["85 101.5 from CQ to end of TU"]);
    }

    #[test]
    fn search_and_pounce() {
        // My call twice in a pileup: he came back to the second one. Then his TU is still to come.
        let qso = [
            (80.0, Tune(1403500)),
            (92.0, Enter(8.0)),
            (92.0, Send("F4 K3IT", 1.2)),
            (99.0, Send("F4 K3IT", 1.2)),
            (104.3, Send("F2 Exch", 1.0)),
            (104.33, SandP),
        ];
        assert_eq!(cuts(&qso), ["95 110.3 from own message to after the exchange"]);
        assert_eq!(unassisted(&qso), cuts(&qso));
        // Logged later, when the exchange is over.
        let late = [&qso[..5], &[(107.0, SandP)]].concat();
        assert_eq!(cuts(&late), ["95 112 from own message to after the log entry"]);
        // On to the next one.
        let moved = [&qso[..], &[(107.0, Tune(1404000))]].concat();
        assert_eq!(cuts(&moved), ["95 107 from own message to frequency change"]);
        // Called with a paddle: the exchange alone does not tell where it began, he was heard before it.
        let paddle = [qso[0], qso[4], qso[5]];
        assert_eq!(cuts(&paddle), ["80 110.3 from frequency change to after the exchange"]);
        let assisted = [qso[0], qso[1], qso[4], qso[5]];
        assert_eq!(cuts(&assisted), ["88 110.3 from lookup to after the exchange"]);
    }

    #[test]
    fn tuning_and_small_steps() {
        // Slow tuning ends within 200 Hz of the last step that counts; RIT-like steps are none.
        let mut events: Vec<_> = (0..50).map(|n| (80.0 + n as f64 * 0.1, Tune(1402500 + n * 5))).collect();
        events.extend([(95.0, Tune(1402735)), (100.0, SandP)]);
        let cut = &cuts(&events)[0];
        assert!(cut.ends_with(" 105 from frequency change to after the log entry"), "{cut}");
        let start: f64 = cut.split(' ').next().unwrap().parse().unwrap();
        assert!((84.0..85.0).contains(&start), "{cut}");
    }

    #[test]
    fn a_qso_that_is_logged_late() {
        // The TU ended 4.5 s before.
        let qso = [(100.0, Send("F2 Exch", 1.8)), (101.8, Send("F3 Tu", 1.9)), (108.2, Run)];
        assert_eq!(cuts(&qso), ["96 113 from own message to after the log entry"]);
        // During the next CQ, or right after it: this CQ is not the one before the QSO.
        let qso = [(80.0, Send("F1 Cq", 4.0)), (90.0, Send("F2 Exch", 2.0)), (96.0, Send("F3 Tu", 1.0))];
        let late = [&qso[..], &[(100.0, Send("F1 Cq", 4.0)), (102.5, Run)]].concat();
        assert_eq!(cuts(&late), ["86 102.5 from own message to next message"]);
        let later = [&qso[..], &[(100.0, Send("F1 Cq", 4.0)), (105.0, Run)]].concat();
        assert_eq!(cuts(&later), ["86 110 from own message to after the log entry"]);
        // Two at once.
        let two = [(100.0, Run), (101.0, Run)];
        assert_eq!(cuts(&two)[1], "76 106 from limit to after the log entry");
    }

    #[test]
    fn what_cannot_be_trusted() {
        // The end of the TU was missed: there is no end to wait for.
        let mut qso = packets(&[(107.5, Send("F2 Exch", 2.7)), (114.0, Send("F3 Tu", 1.9)), (114.03, Run)], 1);
        qso.pop_if(|(_, p)| matches!(p, Packet::Radio(_))).unwrap();
        let (cut, known) = &play(&cfg(), &qso)[0];
        assert_eq!((secs(cut.start), secs(cut.end), secs(*known)), (89.0, 119.0, 134.0));
        // A key without a keyer: it stays on the radio's packet, and nothing was sent.
        let qso = [(95.0, Key("F1 Cq")), (99.0, Key("F1 Cq")), (110.0, Run)];
        assert_eq!(cuts(&qso), ["85 115 from limit to after the log entry"]);
        // The clocks differ.
        let mut qso = packets(&[(107.5, Send("F2 Exch", 2.7)), (114.0, Send("F3 Tu", 1.9)), (114.03, Run)], 1);
        for (_, p) in &mut qso {
            if let Packet::New(c) = p {
                c.time -= TimeDelta::seconds(4);
            }
        }
        let cut = &play(&cfg(), &qso)[0].0;
        assert_eq!((secs(cut.start), secs(cut.end)), (85.0, 130.0), "{}", cut.why);
        assert!(cut.why.starts_with("not condensed"));
    }

    #[test]
    fn only_the_radio_of_the_qso_counts() {
        // SO2R: a CQ on the other radio, in the middle of the QSO.
        let mut both = packets(&[(100.0, Send("F2 Exch", 1.0)), (106.0, Send("F3 Tu", 1.0)), (106.02, Run)], 1);
        let one = play(&cfg(), &both)[0].0.clone();
        both.extend(packets(&[(102.0, Send("F1 Cq", 3.5)), (103.0, Enter(0.0)), (106.5, Tune(2102500))], 2));
        both.sort_by_key(|(t, _)| *t);
        assert_eq!(play(&cfg(), &both)[0].0, one);
        // Any number of made-up radios leaves room for the real one.
        let mut history = History::default();
        for radio in 0..1000 {
            history.lookup(HOME, &Lookup { computer: "X".into(), radio, time: at(0.0) });
            history.lookup(HOME, &Lookup { computer: "SHACK".into(), radio: 1, time: at(radio as f64) });
        }
        assert_eq!(history.radios.len(), MAX_RADIOS);
        assert_eq!(history.of(&(HOME, "SHACK".into(), 1)).lookups.len(), 1000);
    }

    #[test]
    fn never_longer_than_a_normal_recording() {
        let cfg = Config { pre: 6, post: 3, ..cfg() };
        let qso = [(100.0, Send("F2 Exch", 1.0)), (112.0, Send("F3 Tu", 1.0)), (112.02, Run)];
        let cut = |events: &[(f64, Do)]| play(&cfg, &packets(events, 1))[0].0.clone();
        let (c, mic) = (cut(&qso), cut(&[(112.0, Run)]));
        assert_eq!((secs(c.start), secs(c.end)), (106.0, 113.5));
        assert_eq!((secs(mic.start), secs(mic.end), &*mic.why), (106.0, 115.0, "from limit to limit"));
        let long = [(112.0, Send("F3 Tu", 9.0)), (112.02, Run)];
        assert_eq!((secs(cut(&long).start), secs(cut(&long).end)), (106.0, 115.0));
    }

    /// What N1MM+ sent in a session, with other calls: `HH:MM:SS.mmm <packet>`.
    fn trace(text: &str, assisted: bool) -> (Packets, Vec<Known>) {
        let day = |line: &str| if line.starts_with("02") { "2026-12-29" } else { "2026-12-28" };
        let packets: Vec<_> = text
            .lines()
            .map(|l| {
                let (t, xml) = l.split_once(' ').unwrap();
                let t = format!("{}T{t}Z", day(l)).parse().unwrap();
                (t, n1mm::read(xml, t).unwrap())
            })
            .filter(|(_, p)| assisted || !matches!(p, Packet::Lookup(_)))
            .collect();
        let cuts = play(&cfg(), &packets);
        (packets, cuts)
    }

    #[test]
    fn a_session_with_messages_from_n1mm() {
        let text = include_str!("../tests/n1mm-trace-esm.txt");
        for (assisted, lengths) in [(true, [17.3, 13.5, 13.0, 10.7, 11.3]), (false, [9.4, 12.0, 13.0, 12.3, 11.3])] {
            let (packets, cuts) = trace(text, assisted);
            let got: Vec<f64> =
                cuts.iter().map(|(c, _)| (c.end - c.start).num_milliseconds() as f64 / 1000.0).collect();
            for ((got, want), (cut, _)) in got.iter().zip(lengths).zip(&cuts) {
                assert!((got - want).abs() < 0.06, "assisted {assisted}: {got} s, not {want}: {}", cut.why);
            }
            // Whatever was sent in a QSO is all in, up to the TU.
            let on: Vec<Time> = packets
                .iter()
                .filter(|(_, p)| matches!(p, Packet::Radio(r) if r.sending && !r.message.contains("Cq")))
                .map(|(t, _)| *t)
                .collect();
            let inside = |t: &&Time| cuts.iter().any(|(c, _)| c.start < **t && c.end > **t);
            // All but my call in the pileup, the first time.
            assert_eq!(on.len() - on.iter().filter(inside).count(), 1, "assisted {assisted}");
        }
    }

    #[test]
    fn a_session_without_a_keyer() {
        // N1MM sent only the first TU, 7 s after the log entry. The calls are what is left.
        let text = include_str!("../tests/n1mm-trace-no-keyer.txt");
        for (assisted, shortest, longest) in [(true, 12.0, 18.0), (false, 25.0, 30.0)] {
            for (cut, _) in trace(text, assisted).1 {
                let secs = (cut.end - cut.start).num_milliseconds() as f64 / 1000.0;
                assert!((shortest..=longest).contains(&secs), "assisted {assisted}: {secs} s, {}", cut.why);
            }
        }
    }
}
