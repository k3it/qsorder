//! The site's upload API (`/v1`): one call per method, each answer mapped to what the uploader
//! should do about it. Only the `error` code of an error answer is acted on, never its text.

use super::queue::Job;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io::Read,
    time::{Duration, Instant},
};

/// The site's upload server.
pub const SERVER: &str = "https://qsorder-upload.hamradiomap.com";
/// The largest file the site takes, until it says otherwise.
pub const MAX_BYTES: u64 = 512_000;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const TIMEOUT: Duration = Duration::from_secs(30);
/// An upload gets the time that its file needs at this speed, in bytes per second.
const SLOWEST: u64 = 4000;
/// Seconds; the site's "try again later" counts up to this, whatever it says.
const LONGEST_WAIT: u64 = 24 * 3600;

/// What is left for this station after an upload, or when it was refused for lack of credits.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Left {
    /// The base callsign the free uploads count against: lower case, `/` written as `-`.
    pub call: String,
    /// Free uploads left this year (UTC) for `call`.
    pub free: u64,
    /// The account's paid uploads; 0 without an account.
    pub paid: u64,
    /// Left in the backfill code covering this QSO (else the call's soonest-expiring one); 0
    /// without one.
    pub backfill: u64,
    /// The call gets more free uploads once it is confirmed on QRZ.com. The page for buying leads there.
    pub qrz: bool,
}

/// A backfill code that applies to this computer: uploads of older QSOs that count against it
/// instead of the yearly free uploads or paid ones.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Grant {
    /// Base calls it covers, lower case with `/` written as `-`.
    pub calls: Vec<String>,
    /// Covers QSOs before this (Unix seconds), by the time in the file name.
    pub qso_before: i64,
    pub remaining: u64,
    /// Unix seconds.
    pub expires_at: i64,
}

impl Grant {
    /// Whether an upload of `call`'s QSO at `qso_time` counts against this code.
    pub fn covers(&self, base_call: &str, qso_time: Option<i64>) -> bool {
        self.calls.iter().any(|c| c == base_call) && qso_time.is_some_and(|t| t < self.qso_before)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Pack {
    pub qsos: u64,
    pub remaining: u64,
    /// Unix seconds.
    pub expires_at: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Account {
    pub paid: u64,
    pub packs: Vec<Pack>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Install {
    pub key_id: String,
    pub label: String,
    /// Connected to an account.
    pub connected: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Metering {
    /// Whether uploads are counted yet.
    pub on: bool,
    /// Unix seconds when counting starts.
    pub starts_at: i64,
}

/// `GET /v1/me`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Me {
    pub install: Install,
    pub account: Option<Account>,
    /// Free uploads left this year per callsign this computer (or its account) has used. A call
    /// not listed has its full yearly amount (`free_caps`, else `free_per_year`).
    pub free: BTreeMap<String, u64>,
    /// The free uploads per callsign per year; `None` from a server that does not say.
    pub free_per_year: Option<u64>,
    /// Calls with a yearly amount of their own.
    pub free_caps: BTreeMap<String, u64>,
    /// Backfill codes that apply to this computer.
    pub backfills: Vec<Grant>,
    pub max_bytes: Option<u64>,
    pub metering: Metering,
    /// Unix seconds.
    pub server_time: i64,
}

impl Me {
    /// The full yearly free amount for a base call.
    pub fn free_cap(&self, call: &str) -> Option<u64> {
        self.free_caps.get(call).copied().or(self.free_per_year)
    }

    /// Free uploads left this year for a base call.
    pub fn free_left(&self, call: &str) -> Option<u64> {
        self.free.get(call).copied().or_else(|| self.free_cap(call))
    }
}

/// `POST /v1/recordings/check`: which of the files the site already has.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Checked {
    /// Lower-case names of files the site already has.
    pub present: Vec<String>,
    /// Names the site has with different contents (older servers only; now their upload is
    /// refused instead).
    pub conflict: Vec<String>,
    pub invalid: Vec<String>,
}

/// `POST /v1/redeem`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Redeemed {
    /// This computer's account afterwards (paid uploads only).
    pub account: Option<Account>,
    /// Set when the code was a backfill code.
    pub backfill: Option<Grant>,
    pub backfills: Vec<Grant>,
}

/// Who to write to for a backfill code, and the prepared message.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Contact {
    pub email: String,
    pub subject: String,
    pub body: String,
}

impl Contact {
    /// A `mailto:` link with the subject and body filled in.
    pub fn mailto(&self) -> String {
        format!(
            "mailto:{}?subject={}&body={}",
            encode_keep(&self.email, b"@"),
            encode(&self.subject),
            encode(&self.body.replace('\n', "\r\n"))
        )
    }
}

/// `POST /v1/backfill/assess`: the site's view of a backlog of older recordings.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Assessed {
    pub threshold: u64,
    pub contact_needed: bool,
    pub contact: Option<Contact>,
}

/// Why a call did not succeed, sorted by what to do about it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fail {
    /// No network, a timeout or a server fault: try again later.
    Offline(String),
    /// An upload ran out of time: the line is slow, or it stopped.
    Slow,
    /// The key is unknown or revoked (401): a new one is needed.
    InvalidKey,
    /// The account this computer is connected to is disabled (403).
    Disabled,
    /// No free or paid uploads left (402).
    NoCredits(Option<Left>),
    /// Try again after this long (429, 503).
    Wait { secs: u64, code: String },
    /// The site has a different file under this name (409).
    Conflict,
    /// A registration code of another account than this computer's (409): only on request.
    OtherAccount,
    /// The file did not arrive as sent (hash or length mismatch): send it again.
    Mismatch(String),
    /// Refused for good, with the site's error code.
    Refused { status: u16, code: String },
}

impl std::fmt::Display for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Fail::Offline(e) => write!(f, "offline ({e})"),
            Fail::Slow => f.write_str("the upload took too long"),
            Fail::InvalidKey => f.write_str("this computer's upload key is no longer valid"),
            Fail::Disabled => f.write_str("this computer's account is disabled"),
            Fail::NoCredits(_) => f.write_str("no uploads left"),
            Fail::Wait { secs, code } => write!(f, "{code}, retry in {secs} s"),
            Fail::Conflict => f.write_str("the site has a different file under this name"),
            Fail::OtherAccount => f.write_str("this PC is connected to another account"),
            Fail::Mismatch(code) | Fail::Refused { code, .. } => f.write_str(code),
        }
    }
}

/// Maps an answer to success (its JSON, `null` if none) or to what to do about it.
pub fn classify(status: u16, body: &str, retry_after: Option<&str>) -> Result<Value, Fail> {
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    if (200..300).contains(&status) {
        return Ok(v);
    }
    let code = v["error"].as_str().unwrap_or_default().to_owned();
    let wait = |default: u64| retry_after.and_then(|s| s.trim().parse().ok()).unwrap_or(default).min(LONGEST_WAIT);
    Err(match (status, code.as_str()) {
        (400, "hash-mismatch" | "length-mismatch") => Fail::Mismatch(code),
        (400 | 411 | 413, _) | (404, "invalid-code") => {
            Fail::Refused { status, code: if code.is_empty() { format!("HTTP {status}") } else { code } }
        }
        (401, _) => Fail::InvalidKey,
        (402, _) => Fail::NoCredits(serde_json::from_value(v["left"].clone()).ok()),
        (403, "account-disabled") => Fail::Disabled,
        (409, "other-account") => Fail::OtherAccount,
        (409, _) => Fail::Conflict,
        (429, _) => Fail::Wait { secs: wait(60), code: if code.is_empty() { "rate-limited".into() } else { code } },
        (503, _) if !code.is_empty() || retry_after.is_some() => {
            let secs = wait(if code == "uploads-paused" { 3600 } else { 30 });
            Fail::Wait { secs, code: if code.is_empty() { "busy".into() } else { code } }
        }
        _ if code.is_empty() => Fail::Offline(format!("HTTP {status}")),
        _ => Fail::Offline(format!("HTTP {status} {code}")),
    })
}

/// One server and, for every call but `create_install`, this computer's key.
#[derive(Clone)]
pub struct Client {
    agent: ureq::Agent,
    server: String,
    key: String,
}

/// An agent with the connect timeout, and with error statuses read as answers.
pub fn agent() -> ureq::Agent {
    let version = env!("CARGO_PKG_VERSION");
    ureq::Agent::config_builder()
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_global(Some(TIMEOUT))
        .http_status_as_error(false)
        .user_agent(format!("qsorder/{version} ({})", std::env::consts::OS))
        .tls_config(tls())
        .build()
        .into()
}

/// The system's TLS and certificate store on Windows and macOS.
#[cfg(any(windows, target_os = "macos"))]
fn tls() -> ureq::tls::TlsConfig {
    use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
    TlsConfig::builder().provider(TlsProvider::NativeTls).root_certs(RootCerts::PlatformVerifier).build()
}

/// rustls with Mozilla's root certificates everywhere else.
#[cfg(not(any(windows, target_os = "macos")))]
fn tls() -> ureq::tls::TlsConfig {
    ureq::tls::TlsConfig::default()
}

fn read<T: DeserializeOwned>(v: Value) -> Result<T, Fail> {
    serde_json::from_value(v).map_err(|e| Fail::Offline(format!("unexpected answer: {e}")))
}

/// Percent-encodes everything but unreserved characters, for a path segment.
fn encode(s: &str) -> String {
    encode_keep(s, b"")
}

/// `encode`, also keeping these characters.
fn encode_keep(s: &str, keep: &[u8]) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => (b as char).to_string(),
            b if keep.contains(&b) => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

type Answer = Result<ureq::http::Response<ureq::Body>, ureq::Error>;

fn finish(r: Answer) -> Result<Value, Fail> {
    let mut resp = r.map_err(|e| Fail::Offline(e.to_string()))?;
    let status = resp.status().as_u16();
    let retry = resp.headers().get("retry-after").and_then(|h| h.to_str().ok()).map(str::to_owned);
    let body = resp.body_mut().read_to_string().unwrap_or_default();
    classify(status, &body, retry.as_deref())
}

/// Asks the site for a new upload key for this computer: `(key, key_id)`.
pub fn create_install(agent: &ureq::Agent, server: &str, label: &str) -> Result<(String, String), Fail> {
    let body = json!({ "label": label, "client_version": env!("CARGO_PKG_VERSION") });
    let v = finish(
        agent
            .post(format!("{server}/v1/installs"))
            .header("X-Qsorder-Version", env!("CARGO_PKG_VERSION"))
            .header("Content-Type", "application/json")
            .send(body.to_string()),
    )?;
    match (v["key"].as_str(), v["key_id"].as_str()) {
        (Some(k), Some(id)) => Ok((k.to_owned(), id.to_owned())),
        _ => Err(Fail::Offline("unexpected answer to a new key".into())),
    }
}

/// Paces reads to `bytes_per_sec`.
struct Throttled<R> {
    inner: R,
    bytes_per_sec: u64,
    sent: u64,
    start: Instant,
}

impl<R: Read> Read for Throttled<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let due = Duration::from_secs_f64(self.sent as f64 / self.bytes_per_sec as f64);
        if let Some(wait) = due.checked_sub(self.start.elapsed()) {
            std::thread::sleep(wait);
        }
        // A tenth of a second's worth at a time keeps the pace even.
        let chunk = ((self.bytes_per_sec / 10).max(512) as usize).min(buf.len());
        let n = self.inner.read(&mut buf[..chunk])?;
        self.sent += n as u64;
        Ok(n)
    }
}

/// Reads a file that is to have `left` more bytes. If it has fewer, that is an error: the site would wait
/// for the rest of them.
struct Whole<R> {
    inner: R,
    left: u64,
    short: bool,
}

impl<R: Read> Read for Whole<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n == 0 && self.left > 0 && !buf.is_empty() {
            self.short = true;
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        self.left = self.left.saturating_sub(n as u64);
        Ok(n)
    }
}

impl Client {
    pub fn new(agent: ureq::Agent, server: &str, key: &str) -> Client {
        Client { agent, server: server.trim_end_matches('/').to_owned(), key: key.to_owned() }
    }

    fn with_auth<B>(&self, r: ureq::RequestBuilder<B>) -> ureq::RequestBuilder<B> {
        r.header("Authorization", &format!("Bearer {}", self.key))
            .header("X-Qsorder-Version", env!("CARGO_PKG_VERSION"))
    }

    fn get(&self, path: &str) -> Result<Value, Fail> {
        finish(self.with_auth(self.agent.get(format!("{}{path}", self.server))).call())
    }

    fn post(&self, path: &str, body: Value) -> Result<Value, Fail> {
        let r = self.with_auth(self.agent.post(format!("{}{path}", self.server)));
        finish(r.header("Content-Type", "application/json").send(body.to_string()))
    }

    pub fn me(&self) -> Result<Me, Fail> {
        read(self.get("/v1/me")?)
    }

    /// Sends a clip, at most `max_kbps` fast. The site has `answer` to reply, besides the time for
    /// sending the file. Returns what is left afterwards. A file that is gone or shorter now is a
    /// `Mismatch`, so it is looked at again at once.
    pub fn put(&self, job: &Job, max_kbps: Option<u32>, answer: Duration) -> Result<Option<Left>, Fail> {
        let changed = || Fail::Mismatch("length-mismatch".into());
        let file = std::fs::File::open(&job.path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => changed(),
            _ => Fail::Offline(format!("{}: {e}", job.path.display())),
        })?;
        let mut slowest = SLOWEST;
        let mut body: Box<dyn Read> = Box::new(file);
        if let Some(kbps) = max_kbps.filter(|k| *k > 0) {
            let bytes_per_sec = kbps as u64 * 1000 / 8;
            slowest = slowest.min(bytes_per_sec);
            body = Box::new(Throttled { inner: body, bytes_per_sec, sent: 0, start: Instant::now() });
        }
        let timeout = answer + Duration::from_secs_f64(job.size as f64 / slowest as f64);
        let url = format!("{}/v1/recordings/{}", self.server, encode(&job.basename));
        let r = self
            .with_auth(self.agent.put(url))
            .config()
            .timeout_global(Some(timeout))
            .build()
            .header("Content-Type", "audio/mpeg")
            .header("Content-Length", &job.size.to_string())
            .header("X-Content-MD5", &job.md5);
        let mut body = Whole { inner: body, left: job.size, short: false };
        let r = r.send(ureq::SendBody::from_reader(&mut body));
        if r.is_err() && body.short {
            return Err(changed());
        }
        if let Err(ureq::Error::Timeout(ureq::Timeout::Global)) = r {
            return Err(Fail::Slow);
        }
        let v = finish(r)?;
        Ok(serde_json::from_value(v["left"].clone()).ok())
    }

    /// Removes a recording that this computer (or its account) uploaded. False if there is none.
    pub fn remove(&self, basename: &str) -> Result<bool, Fail> {
        let url = format!("{}/v1/recordings/{}", self.server, encode(basename));
        match finish(self.with_auth(self.agent.delete(url)).call()) {
            Ok(_) => Ok(true),
            Err(Fail::Offline(e)) if e.starts_with("HTTP 404") => Ok(false),
            Err(f) => Err(f),
        }
    }

    /// Asks which of these `(basename, md5)` the site already has (500 at most).
    pub fn check(&self, items: &[(String, String)]) -> Result<Checked, Fail> {
        let items: Vec<Value> = items.iter().map(|(b, h)| json!({ "basename": b, "md5": h })).collect();
        read(self.post("/v1/recordings/check", json!({ "items": items }))?)
    }

    /// Enters a registration code (this computer joins its account; `switch` to leave another
    /// account for it) or a backfill code (added to this computer).
    pub fn redeem(&self, code: &str, switch: bool) -> Result<Redeemed, Fail> {
        let body = if switch { json!({ "code": code, "switch": true }) } else { json!({ "code": code }) };
        read(self.post("/v1/redeem", body)?)
    }

    /// Tells the site about a backlog of older recordings. `None` from a server without this.
    pub fn assess(
        &self,
        missing: u64,
        calls: &BTreeMap<String, u64>,
        oldest: Option<i64>,
        newest: Option<i64>,
    ) -> Result<Option<Assessed>, Fail> {
        let body = json!({ "missing": missing, "calls": calls, "oldest": oldest, "newest": newest });
        match self.post("/v1/backfill/assess", body) {
            Ok(v) => read(v).map(Some),
            Err(Fail::Offline(e)) if e.starts_with("HTTP 404") => Ok(None),
            Err(f) => Err(f),
        }
    }

    /// Revokes this computer's key.
    pub fn revoke_self(&self) -> Result<(), Fail> {
        let r = self.with_auth(self.agent.delete(format!("{}/v1/keys/self", self.server)));
        finish(r.call()).map(drop)
    }

    /// A link to the site's page for buying uploads, valid for an hour.
    pub fn buy_link(&self, qsos: Option<u32>) -> Result<String, Fail> {
        let body = qsos.map_or(json!({}), |n| json!({ "qsos": n }));
        let v = self.post("/v1/buy-link", body)?;
        v["url"].as_str().map(str::to_owned).ok_or_else(|| Fail::Offline("unexpected answer to a buy link".into()))
    }
}

/// True if `server` is the site's own server (not a test server).
pub fn is_default(server: &str) -> bool {
    server.trim_end_matches('/') == SERVER
}

/// A file name for things kept per test server: `-<host>_<port>`; nothing for the site's own.
pub fn suffix(server: &str) -> String {
    if is_default(server) {
        return String::new();
    }
    let host = server.split("://").nth(1).unwrap_or(server).trim_end_matches('/');
    let safe: String = host.chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' { c } else { '_' }).collect();
    format!("-{safe}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err(_status: u16, code: &str) -> String {
        json!({ "error": code, "detail": "the words are never acted on" }).to_string()
    }

    #[test]
    fn answers_map_to_actions() {
        let left = r#"{"error":"no-credits","left":{"call":"k3it","free":0,"paid":0}}"#;
        type Case<'a> = (u16, String, Option<&'a str>, Result<Value, Fail>);
        let cases: Vec<Case> = vec![
            (
                201,
                r#"{"status":"indexed","left":{"call":"k3it","free":9,"paid":0}}"#.into(),
                None,
                Ok(json!({"status":"indexed","left":{"call":"k3it","free":9,"paid":0}})),
            ),
            (204, String::new(), None, Ok(Value::Null)),
            (400, err(400, "bad-magic"), None, Err(Fail::Refused { status: 400, code: "bad-magic".into() })),
            (400, err(400, "not-a-qso"), None, Err(Fail::Refused { status: 400, code: "not-a-qso".into() })),
            (400, err(400, "hash-mismatch"), None, Err(Fail::Mismatch("hash-mismatch".into()))),
            (400, err(400, "length-mismatch"), None, Err(Fail::Mismatch("length-mismatch".into()))),
            (
                411,
                err(411, "length-required"),
                None,
                Err(Fail::Refused { status: 411, code: "length-required".into() }),
            ),
            (413, err(413, "too-large"), None, Err(Fail::Refused { status: 413, code: "too-large".into() })),
            (413, "<html>too big</html>".into(), None, Err(Fail::Refused { status: 413, code: "HTTP 413".into() })),
            (404, err(404, "invalid-code"), None, Err(Fail::Refused { status: 404, code: "invalid-code".into() })),
            (409, err(409, "conflict"), None, Err(Fail::Conflict)),
            (409, err(409, "other-account"), None, Err(Fail::OtherAccount)),
            (401, err(401, "invalid-key"), None, Err(Fail::InvalidKey)),
            (403, err(403, "account-disabled"), None, Err(Fail::Disabled)),
            (402, left.into(), None, Err(Fail::NoCredits(Some(Left { call: "k3it".into(), ..Left::default() })))),
            (429, err(429, "rate-limited"), Some("7"), Err(Fail::Wait { secs: 7, code: "rate-limited".into() })),
            (429, String::new(), None, Err(Fail::Wait { secs: 60, code: "rate-limited".into() })),
            (
                503,
                err(503, "uploads-paused"),
                Some("3600"),
                Err(Fail::Wait { secs: 3600, code: "uploads-paused".into() }),
            ),
            (503, err(503, "uploads-paused"), None, Err(Fail::Wait { secs: 3600, code: "uploads-paused".into() })),
            (503, err(503, "busy"), Some("5"), Err(Fail::Wait { secs: 5, code: "busy".into() })),
            (
                503,
                err(503, "busy"),
                Some("18446744073709551615"),
                Err(Fail::Wait { secs: LONGEST_WAIT, code: "busy".into() }),
            ),
            (503, "<html>down</html>".into(), None, Err(Fail::Offline("HTTP 503".into()))),
            (500, err(500, "internal"), None, Err(Fail::Offline("HTTP 500 internal".into()))),
            (502, "bad gateway".into(), None, Err(Fail::Offline("HTTP 502".into()))),
            (403, "<html>proxy says no</html>".into(), None, Err(Fail::Offline("HTTP 403".into()))),
        ];
        for (status, body, retry, want) in cases {
            assert_eq!(classify(status, &body, retry), want, "{status} {body}");
        }
    }

    #[test]
    fn older_and_newer_answers_both_read() {
        let old = json!({ "install": {"connected": false}, "account": null, "free": {"k3it": 900},
            "metering": {"on": true, "starts_at": 1}, "server_time": 2 });
        let me: Me = serde_json::from_value(old).unwrap();
        assert_eq!(
            (me.free_per_year, me.backfills.len(), me.free_left("k3it"), me.free_left("w1aw")),
            (None, 0, Some(900), None)
        );
        let new = json!({ "free": {"k3it": 900}, "free_per_year": 1000, "free_caps": {"n1mm": 5000},
            "backfills": [{"calls": ["k3it"], "qso_before": 100, "remaining": 7, "expires_at": 200}] });
        let me: Me = serde_json::from_value(new).unwrap();
        assert_eq!(
            (me.free_left("k3it"), me.free_left("n1mm"), me.free_left("w1aw")),
            (Some(900), Some(5000), Some(1000))
        );
        assert!(me.backfills[0].covers("k3it", Some(99)) && !me.backfills[0].covers("k3it", Some(100)));
        assert!(!me.backfills[0].covers("k3it", None) && !me.backfills[0].covers("w1aw", Some(1)));
        let l: Left = serde_json::from_str(r#"{"call":"k3it","free":3,"paid":0}"#).unwrap();
        assert_eq!(l.backfill, 0, "missing fields mean none");
    }

    #[test]
    fn names_are_encoded_and_test_servers_kept_apart() {
        assert_eq!(
            encode("ut0um_de_k3it_x_cw_20260101_000000z_3.5mhz_2.mp3"),
            "ut0um_de_k3it_x_cw_20260101_000000z_3.5mhz_2.mp3"
        );
        assert_eq!(encode("a b/c+é"), "a%20b%2Fc%2B%C3%A9");
        let c =
            Contact { email: "a@b.test".into(), subject: "Code: K3IT, 2 QSOs".into(), body: "Hi,\nme & you".into() };
        assert_eq!(c.mailto(), "mailto:a@b.test?subject=Code%3A%20K3IT%2C%202%20QSOs&body=Hi%2C%0D%0Ame%20%26%20you");
        assert_eq!(suffix(SERVER), "");
        assert_eq!(suffix("https://qsorder-upload.hamradiomap.com/"), "");
        assert_eq!(suffix("http://localhost:8787"), "-localhost_8787");
        assert_eq!(suffix("http://127.0.0.1:9/"), "-127.0.0.1_9");
    }

    #[test]
    fn a_file_that_is_gone_or_shorter_is_looked_at_again() {
        let dir = std::env::temp_dir().join(format!("qsorder-put-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.mp3");
        let job = json!({ "path": path, "basename": "a.mp3", "size": 1000, "live": true, "state": "pending",
            "attempts": 0, "created_at": 0, "updated_at": 0 });
        let job: Job = serde_json::from_value(job).unwrap();
        // It takes connections, and never answers.
        let site = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = Client::new(agent(), &format!("http://{}", site.local_addr().unwrap()), "key");
        let again = Err(Fail::Mismatch("length-mismatch".into()));
        assert_eq!(client.put(&job, None, Duration::from_secs(5)), again, "gone");
        std::fs::write(&path, "ID3 shorter").unwrap();
        assert_eq!(client.put(&job, None, Duration::from_secs(5)), again, "shorter");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn throttle_paces_the_body() {
        let mut r = Throttled { inner: &[7u8; 3000][..], bytes_per_sec: 10_000, sent: 0, start: Instant::now() };
        let mut out = Vec::new();
        r.read_to_end(&mut out).unwrap();
        assert_eq!(out.len(), 3000);
        // 3000 bytes at 10 kB/s: at least 0.2 s (the last chunk is not waited for).
        assert!(r.start.elapsed() >= Duration::from_millis(190), "{:?}", r.start.elapsed());
    }
}
