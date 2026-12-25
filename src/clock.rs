//! Whether the clocks agree. A recording is cut around the time that the logger gave the QSO, so a
//! difference between the logger's clock and this computer's moves it. And if this computer's clock
//! is wrong, so are the times in the log.

use crate::engine::Level;
use chrono::{DateTime, TimeDelta, Utc};
use std::{collections::VecDeque, time::Instant};

/// Seconds that a QSO's time may differ from its arrival. It has whole seconds, and the logger may
/// need a moment to tell.
const QSO_LIMIT: i64 = 3;
/// So many QSOs in a row must agree on the difference, give or take `SPREAD` seconds: a program like
/// WSJT-X gives QSOs a time from before they were logged, but then the difference varies.
const QSOS: usize = 3;
const SPREAD: i64 = 2;
/// Seconds that this computer's clock may be off.
const PC_LIMIT: i64 = 5;

/// This computer's clock compared with the time on the internet.
struct Off {
    /// Seconds that it is fast; negative: slow.
    secs: i64,
    /// When that was found, by this clock and by one that nobody sets.
    clock: DateTime<Utc>,
    at: Instant,
}

#[derive(Default)]
pub struct Clocks {
    /// Seconds from the last QSOs' times to their arrival, for those that were off.
    late: VecDeque<i64>,
    /// The same, once it is certain that the clocks differ.
    logger: Option<i64>,
    pc: Option<Off>,
}

impl Clocks {
    /// A QSO came `late` seconds after the time it was given. Returns what that tells, if it is new.
    pub fn qso(&mut self, late: i64) -> Option<(Level, String)> {
        if late.abs() <= QSO_LIMIT {
            self.late.clear();
            return self.logger.take().map(|_| (Level::Info, "QSO times match this PC's clock again".into()));
        }
        self.late.push_back(late);
        if self.late.len() > QSOS {
            self.late.pop_front();
        }
        let spread = self.late.iter().max()? - self.late.iter().min()?;
        if self.late.len() < QSOS || spread > SPREAD {
            return None;
        }
        let known = self.logger.replace(late).is_some_and(|l| (l - late).abs() <= SPREAD);
        (!known).then(|| (Level::Warn, logger_text(late)))
    }

    /// A server on the internet told its time, `server` (Unix seconds), in answer to a request made at
    /// `asked` by this computer's clock. Now it is `clock` by that one, and `at`. Returns what that
    /// tells, if it is new.
    pub fn internet(
        &mut self,
        server: i64,
        asked: DateTime<Utc>,
        clock: DateTime<Utc>,
        at: Instant,
    ) -> Option<(Level, String)> {
        // The server's time was right for one second, some time between the two. So this clock is
        // fast by something between these.
        let server = DateTime::from_timestamp(server, 0)?;
        let (least, most) = (asked - server - TimeDelta::seconds(1), clock - server);
        let limit = TimeDelta::seconds(PC_LIMIT);
        if least <= limit && most >= -limit {
            return self.pc.take().map(|_| (Level::Info, "this PC's clock is right again".into()));
        }
        let secs = ((least + most).num_milliseconds() as f64 / 2000.0).round() as i64;
        let known = self.pc.replace(Off { secs, clock, at }).is_some_and(|o| (o.secs - secs).abs() <= PC_LIMIT);
        (!known).then(|| (Level::Warn, pc_text(secs)))
    }

    /// What is wrong now, for the GUI.
    pub fn trouble(&mut self, clock: DateTime<Utc>, at: Instant) -> Option<String> {
        // The internet is asked rarely. That the clock was set right is seen by a jump of it.
        self.pc.take_if(|o| {
            let jump = (clock - o.clock).num_milliseconds() - at.saturating_duration_since(o.at).as_millis() as i64;
            (o.secs * 1000 + jump).abs() <= PC_LIMIT * 1000
        });
        let (logger, pc) = (self.logger.map(logger_text), self.pc.as_ref().map(|o| pc_text(o.secs)));
        logger.into_iter().chain(pc).reduce(|a, b| format!("{a}\n{b}"))
    }
}

fn logger_text(late: i64) -> String {
    let (side, cut) = if late > 0 { ("behind", "early") } else { ("ahead of", "late") };
    let secs = late.abs();
    format!(
        "QSO times are {secs} s {side} this PC's clock, so recordings start and end {secs} s too {cut}: \
         check the clocks of this PC and the logger's"
    )
}

fn pc_text(fast: i64) -> String {
    let side = if fast > 0 { "fast" } else { "slow" };
    let how = if cfg!(windows) { " (Settings > Time & language > Date & time > Sync now)" } else { "" };
    let secs = fast.abs();
    format!("PC clock is {secs} s {side}, compared with the time on the internet: set it{how}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn qso_times_that_differ_by_the_same_are_a_clock() {
        let now = || (Utc::now(), Instant::now());
        let mut c = Clocks::default();
        let news = |c: &mut Clocks, late: &[i64]| -> Vec<String> {
            late.iter().filter_map(|l| c.qso(*l)).map(|(_, text)| text).collect()
        };
        assert!(news(&mut c, &[0, 1, 2, 3, 0, -1, 9, 9, 1, 9, 9]).is_empty(), "never three in a row");
        assert_eq!(c.trouble(now().0, now().1), None);
        let warned = news(&mut c, &[0, 10, 10, 9, 10, 11]);
        assert_eq!(warned.len(), 1, "told once: {warned:?}");
        assert!(warned[0].starts_with("QSO times are 9 s behind this PC's clock, so recordings start and end 9 s too"));
        assert!(warned[0].contains("too early"));
        assert!(c.trouble(now().0, now().1).unwrap().starts_with("QSO times are 11 s behind"));
        assert_eq!(news(&mut c, &[25, 24, 25]).len(), 1, "it changed");
        assert_eq!(news(&mut c, &[1, 0]), ["QSO times match this PC's clock again"]);
        assert_eq!(c.trouble(now().0, now().1), None);

        let warned = news(&mut c, &[-5, -5, -5]);
        assert!(warned[0].starts_with("QSO times are 5 s ahead of this PC's clock") && warned[0].contains("too late"));

        // Not a clock, but times from before the QSO was logged, or old QSOs typed in.
        let mut c = Clocks::default();
        assert!(news(&mut c, &[7, 14, 5, 11, 4, 16, 9, 4, 3600, 3500, 3400, -8, 8]).is_empty());
    }

    #[test]
    fn a_wrong_pc_clock_shows_until_it_is_set() {
        let (right, at) = (DateTime::from_timestamp(1_798_135_509, 400_000_000).unwrap(), Instant::now());
        let secs = |s: f64| TimeDelta::milliseconds((s * 1000.0) as i64);
        let mut c = Clocks::default();
        // The clock is `fast`, and the answer took `took` seconds.
        let ask = |c: &mut Clocks, fast: f64, took: f64| {
            let asked = right + secs(fast);
            c.internet((right + secs(took / 2.0)).timestamp(), asked, asked + secs(took), at).map(|(_, text)| text)
        };
        for (fast, took) in [(0.0, 0.1), (4.9, 0.1), (-4.9, 0.1), (3.0, 30.0), (12.0, 30.0)] {
            assert_eq!(ask(&mut c, fast, took), None, "{fast} s fast, {took} s for the answer");
        }
        let text = ask(&mut c, 9.0, 0.2).unwrap();
        assert!(text.starts_with("PC clock is 9 s fast, compared with"), "{text}");
        assert_eq!(ask(&mut c, 9.5, 0.2), None, "told once");
        assert!(ask(&mut c, -30.0, 0.2).unwrap().contains("30 s slow"));
        assert_eq!(ask(&mut c, 0.0, 0.2).as_deref(), Some("this PC's clock is right again"));

        // It is set without asking the internet again.
        ask(&mut c, 9.0, 0.2).unwrap();
        let hour = Duration::from_secs(3600);
        let clock = right + secs(9.2) + hour;
        assert!(c.trouble(clock, at + hour).is_some());
        assert!(c.trouble(clock + hour, at + hour).is_some(), "the PC slept");
        assert_eq!(c.trouble(clock - secs(9.0), at + hour), None);
        assert_eq!(c.trouble(clock, at + hour), None);
    }
}
