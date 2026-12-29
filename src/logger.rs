//! Whether the logger is heard, for the light beside the UDP port in the GUI. Without it, a logger
//! that is set up wrong looks like one that has no QSO to tell of yet.

use crate::n1mm::Packet;
use serde::Serialize;
use std::time::{Duration, Instant};

/// The light dims after this long without a QSO, like the sharing light.
const QUIET: Duration = Duration::from_secs(30 * 60);
/// Where N1MM+ is told what to send.
const SETUP: &str = "Config > Configure Ports > Broadcast Data";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Light {
    /// Nothing has come yet.
    Off,
    /// The logger is heard, but there was no QSO yet.
    On,
    /// QSOs come in.
    Live,
    /// They did, but not for a while.
    Quiet,
    /// The port cannot be used.
    Stopped,
}

/// What the GUI shows.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Status {
    pub light: Light,
    /// What the light means, and what to do about it.
    pub text: String,
    /// The logger tells when it transmits, which condensed recordings need.
    pub radio: bool,
}

/// What has come on the port.
#[derive(Default)]
pub struct Heard {
    port: u16,
    no_port: bool,
    /// The last broadcast that was not about a QSO, and its name.
    other: Option<(Instant, String)>,
    /// The last one about a QSO.
    qso: Option<Instant>,
    /// Whether one told what a radio does.
    radio: bool,
}

impl Heard {
    /// `port` was opened, or could not be.
    pub fn port(&mut self, port: u16, open: bool) {
        if port != self.port {
            *self = Heard { port, ..Heard::default() }; // nothing came on this one yet
        }
        self.no_port = !open;
    }

    pub fn packet(&mut self, p: &Packet, now: Instant) {
        let name = match p {
            Packet::New(_) | Packet::Corrected(_) => {
                self.qso = Some(now);
                return;
            }
            Packet::Lookup(_) => "lookupinfo",
            Packet::Radio(_) => "RadioInfo",
            Packet::Other(name) => name,
        };
        self.radio |= matches!(p, Packet::Radio(_));
        // Whoever sent it chose the name.
        self.other = Some((now, name.chars().take(30).collect()));
    }

    pub fn status(&self, port: u16, now: Instant) -> Status {
        let ago = |t: Instant| match now.saturating_duration_since(t).as_secs() / 60 {
            0 => "less than a minute ago".to_owned(),
            m @ 1..90 => format!("{m} min ago"),
            m => format!("{} h ago", (m + 30) / 60),
        };
        let (light, text) = match (self.qso, &self.other) {
            _ if self.no_port => {
                (Light::Stopped, format!("UDP port {port} cannot be used, so QSOs are not heard: see the log"))
            }
            (Some(t), _) => {
                let light = if now.saturating_duration_since(t) < QUIET { Light::Live } else { Light::Quiet };
                (light, format!("Last QSO from the logger: {}", ago(t)))
            }
            (None, Some((t, name))) => (
                Light::On,
                format!(
                    "The logger is heard ({name}, {}), but no QSO yet. If one was logged, check Contact in N1MM+: {SETUP}",
                    ago(*t)
                ),
            ),
            (None, None) => (
                Light::Off,
                format!(
                    "Nothing heard from the logger yet. In N1MM+, check Contact in {SETUP}, sent to this computer and \
                     port {port}"
                ),
            ),
        };
        Status { light, text, radio: self.radio }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::n1mm::read;
    use chrono::Utc;

    #[test]
    fn the_light_tells_what_is_heard() {
        let start = Instant::now();
        let min = |m: u64| start + Duration::from_secs(m * 60);
        let mut heard = Heard::default();
        let status = |heard: &Heard, now: Instant| {
            let s = heard.status(12060, now);
            (s.light, s.text)
        };
        let (light, text) = status(&heard, start);
        assert_eq!(light, Light::Off);
        assert!(text.contains("check Contact") && text.ends_with("port 12060"), "{text}");

        let packet = |xml: &str| read(xml, Utc::now()).unwrap();
        heard.packet(&packet("<RadioInfo><Freq>1402500</Freq></RadioInfo>"), start);
        let (light, text) = status(&heard, min(5));
        assert_eq!(light, Light::On);
        assert!(text.starts_with("The logger is heard (RadioInfo, 5 min ago), but no QSO yet."), "{text}");
        heard.packet(&packet(&format!("<{0}></{0}>", "x".repeat(5000))), start);
        assert!(status(&heard, start).1.len() < 250);

        heard.packet(&packet(include_str!("../tests/udp-test-packet.xml")), min(6));
        let last = |now| status(&heard, now);
        assert_eq!(last(min(6)), (Light::Live, "Last QSO from the logger: less than a minute ago".into()));
        assert_eq!(last(min(35)).0, Light::Live);
        assert_eq!(last(min(36)), (Light::Quiet, "Last QSO from the logger: 30 min ago".into()));
        assert_eq!(last(min(6 + 200)).1, "Last QSO from the logger: 3 h ago");

        assert!(!heard.status(12060, start).radio, "it did not say whether it transmits");
        let radio = "<RadioInfo><RadioNr>1</RadioNr><IsTransmitting>False</IsTransmitting></RadioInfo>";
        heard.packet(&packet(radio), start);
        assert!(heard.status(12060, start).radio);

        heard.port(12061, false);
        assert_eq!(status(&heard, start).0, Light::Stopped);
        heard.port(12061, true);
        assert_eq!(status(&heard, start).0, Light::Off, "nothing was heard on this port yet");
        heard.packet(&packet(include_str!("../tests/udp-test-packet.xml")), start);
        heard.port(12061, true);
        assert_eq!(status(&heard, start).0, Light::Live, "opened again");
    }
}
