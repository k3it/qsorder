//! A stand-in for the site's upload API (`/v1`) on 127.0.0.1. Each test scripts the answers it
//! needs per route; otherwise the server answers like the real one. Every request is recorded.
//! Plain HTTP/1.1 over TCP, one request per connection, so it can hang up mid-request.

use md5::{Digest, Md5};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::{BufRead, BufReader, Read, Write},
    net::{Shutdown, TcpListener, TcpStream},
    sync::{Arc, Mutex, MutexGuard},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// A scripted answer.
#[derive(Clone, Debug)]
pub struct Answer {
    pub status: u16,
    pub body: Value,
    pub headers: Vec<(String, String)>,
    /// Read part of the body, then close the connection without answering.
    pub drop: bool,
}

impl Answer {
    pub fn new(status: u16, body: Value) -> Answer {
        Answer { status, body, headers: vec![], drop: false }
    }

    /// An error answer as the site sends it.
    pub fn error(status: u16, code: &str) -> Answer {
        Answer::new(status, json!({ "error": code, "detail": "free text, never acted on" }))
    }

    pub fn header(mut self, name: &str, value: &str) -> Answer {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn dropped() -> Answer {
        Answer { drop: true, ..Answer::new(0, Value::Null) }
    }
}

/// A request the server got.
#[derive(Clone, Debug)]
pub struct Seen {
    pub method: String,
    /// `installs`, `me`, `put`, `delete`, `check`, `assess`, `redeem`, `buy`, `revoke` or `other`.
    pub route: &'static str,
    pub path: String,
    /// Lower-case names.
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
    pub body_md5: String,
    pub at: Instant,
    /// The status answered (0: the connection was dropped).
    pub status: u16,
}

#[derive(Default)]
pub struct State {
    pub script: HashMap<&'static str, VecDeque<Answer>>,
    /// Answer to `GET /v1/me` once the script is used up.
    pub me: Value,
    /// What `left` says after an upload.
    pub left: Value,
    /// Wait this long before answering an upload.
    pub put_delay: Duration,
    /// Uploads get no answer while this is set. So a test can do any number of things during one, however
    /// slow the machine is.
    pub hold: bool,
    /// Uploads that are here in full and wait for the end of `hold`.
    pub held: usize,
    /// Uploads of files with this in their name fail with a server error.
    pub broken: Option<String>,
    pub seen: Vec<Seen>,
    /// Valid keys; clear it to revoke them all.
    pub keys: HashSet<String>,
    next_key: u32,
    /// Files the site holds from this PC: name → md5.
    pub files: HashMap<String, String>,
    /// Files it holds from elsewhere, a Dropbox say: this PC cannot remove them.
    pub others: HashMap<String, String>,
    /// Codes the site knows: `Code::account` for a registration code, else a backfill grant.
    pub codes: HashMap<String, Code>,
    /// The account this PC is on, by the codes' account names.
    pub account: Option<String>,
    /// Backlogs larger than this get `contact_needed` (with metering on).
    pub threshold: u64,
    /// Seconds that the site's clock is ahead.
    pub clock: i64,
}

#[derive(Clone, Debug)]
pub enum Code {
    Account { name: String, paid: u64 },
    Backfill(Value),
}

/// A backfill grant as the site shows it.
pub fn grant(calls: &[&str], qso_before: i64, remaining: u64) -> Value {
    json!({ "calls": calls, "qso_before": qso_before, "remaining": remaining, "expires_at": unix_now() + 90 * 86400 })
}

pub struct FakeServer {
    pub url: String,
    state: Arc<Mutex<State>>,
}

pub fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64
}

/// `GET /v1/me` as the site answers it.
pub fn me(on: bool, starts_at: i64, free: Value, account: Value) -> Value {
    json!({
        "install": { "key_id": "k", "label": "TEST-PC", "connected": !account.is_null() },
        "account": account,
        "free": free,
        "free_per_year": 1000,
        "free_caps": {},
        "backfills": [],
        "max_bytes": 512000,
        "metering": { "on": on, "starts_at": starts_at },
        "server_time": unix_now(),
    })
}

fn hex(bytes: &[u8]) -> String {
    Md5::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

fn route(method: &str, path: &str) -> &'static str {
    match (method, path) {
        ("POST", "/v1/installs") => "installs",
        ("GET", "/v1/me") => "me",
        ("POST", "/v1/recordings/check") => "check",
        ("POST", "/v1/backfill/assess") => "assess",
        ("PUT", p) if p.starts_with("/v1/recordings/") => "put",
        ("DELETE", p) if p.starts_with("/v1/recordings/") => "delete",
        ("POST", "/v1/redeem") => "redeem",
        ("POST", "/v1/buy-link") => "buy",
        ("DELETE", "/v1/keys/self") => "revoke",
        _ => "other",
    }
}

impl FakeServer {
    pub fn start() -> FakeServer {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(State {
            me: me(false, unix_now() + 30 * 86400, json!({}), Value::Null),
            left: json!({ "call": "k3it", "free": 1000, "paid": 0, "backfill": 0 }),
            codes: HashMap::from([
                ("QSO-AAAA-BBBB-CCCC".into(), Code::Account { name: "first".into(), paid: 2500 }),
                ("QSO-OTHR-ACCT-0001".into(), Code::Account { name: "second".into(), paid: 100 }),
                ("QSO-BACK-FILL-0001".into(), Code::Backfill(grant(&["k3it"], unix_now(), 50_000))),
            ]),
            threshold: 20_000,
            ..State::default()
        }));
        let st = Arc::clone(&state);
        let base = url.clone();
        thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                let st = Arc::clone(&st);
                let base = base.clone();
                thread::spawn(move || handle(conn, &st, &base));
            }
        });
        FakeServer { url, state }
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// Queues answers for a route, used before the default ones.
    pub fn script(&self, route: &'static str, answers: impl IntoIterator<Item = Answer>) {
        self.state().script.entry(route).or_default().extend(answers);
    }

    pub fn seen(&self, route: &str) -> Vec<Seen> {
        self.state().seen.iter().filter(|s| s.route == route).cloned().collect()
    }

    /// Names of the files the site holds.
    pub fn files(&self) -> Vec<String> {
        let mut f: Vec<String> = self.state().files.keys().cloned().collect();
        f.sort();
        f
    }
}

fn handle(conn: TcpStream, st: &Mutex<State>, base: &str) {
    let mut reader = BufReader::new(conn.try_clone().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).ok();
    let mut words = line.split_whitespace();
    let (method, path) = (words.next().unwrap_or_default().to_owned(), words.next().unwrap_or_default().to_owned());
    let mut headers = HashMap::new();
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).unwrap_or(0) == 0 || h.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    let route = route(&method, &path);
    let scripted = st.lock().unwrap().script.get_mut(route).and_then(VecDeque::pop_front);
    let len: usize = headers.get("content-length").and_then(|l| l.parse().ok()).unwrap_or(0);
    let mut body = Vec::new();
    if scripted.as_ref().is_some_and(|a| a.drop) {
        // Take a little of the body, then hang up.
        let mut part = vec![0u8; len.min(100)];
        reader.read_exact(&mut part).ok();
        record(&mut st.lock().unwrap(), &method, route, &path, headers, part, 0);
        conn.shutdown(Shutdown::Both).ok();
        return;
    }
    let no_length = headers.contains_key("transfer-encoding");
    if !no_length {
        reader.by_ref().take(len as u64).read_to_end(&mut body).ok();
        if route == "put" {
            let delay = st.lock().unwrap().put_delay;
            thread::sleep(delay);
            st.lock().unwrap().held += 1;
            while st.lock().unwrap().hold {
                thread::sleep(Duration::from_millis(5));
            }
            st.lock().unwrap().held -= 1;
        }
    }
    // In one step: a test that sees what a request did finds the request in `seen` too.
    let answer = {
        let mut s = st.lock().unwrap();
        let answer = if no_length {
            Answer::error(411, "length-required")
        } else {
            scripted.unwrap_or_else(|| default_answer(&mut s, route, &path, &headers, &body, base))
        };
        if route == "put" && answer.status / 100 == 2 {
            let name = path["/v1/recordings/".len()..].to_ascii_lowercase();
            s.files.insert(name, hex(&body));
        }
        record(&mut s, &method, route, &path, headers, body, answer.status);
        answer
    };
    let text = if answer.body.is_null() { String::new() } else { answer.body.to_string() };
    let mut head = format!(
        "HTTP/1.1 {} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        answer.status,
        text.len()
    );
    for (k, v) in &answer.headers {
        head += &format!("{k}: {v}\r\n");
    }
    let mut out = &conn;
    out.write_all(format!("{head}\r\n{text}").as_bytes()).ok();
    conn.shutdown(Shutdown::Write).ok();
}

fn record(
    s: &mut State,
    method: &str,
    route: &'static str,
    path: &str,
    headers: HashMap<String, String>,
    body: Vec<u8>,
    status: u16,
) {
    let body_md5 = hex(&body);
    let seen = Seen {
        method: method.to_string(),
        route,
        path: path.into(),
        headers,
        body,
        body_md5,
        at: Instant::now(),
        status,
    };
    s.seen.push(seen);
}

/// Answers the way the site does.
fn default_answer(
    s: &mut State,
    route: &str,
    path: &str,
    headers: &HashMap<String, String>,
    body: &[u8],
    base: &str,
) -> Answer {
    if route == "installs" {
        s.next_key += 1;
        let id = format!("id{}", s.next_key);
        let key = format!("qsk_{id}_secret{}", s.next_key);
        s.keys.insert(key.clone());
        return Answer::new(201, json!({ "key": key, "key_id": id }));
    }
    let key = headers.get("authorization").and_then(|a| a.strip_prefix("Bearer ")).unwrap_or_default();
    if !s.keys.contains(key) {
        return Answer::error(401, "invalid-key");
    }
    match route {
        "me" => {
            let mut me = s.me.clone();
            me["server_time"] = json!(unix_now() + s.clock);
            Answer::new(200, me)
        }
        "put" => {
            let name = path["/v1/recordings/".len()..].to_ascii_lowercase();
            if s.broken.as_ref().is_some_and(|b| name.contains(b)) {
                return Answer::error(500, "internal");
            }
            let md5 = hex(body);
            let want_len: Option<usize> = headers.get("content-length").and_then(|l| l.parse().ok());
            if want_len != Some(body.len()) {
                return Answer::error(400, "length-mismatch");
            }
            if headers.get("x-content-md5") != Some(&md5) {
                return Answer::error(400, "hash-mismatch");
            }
            let counted = if s.me["metering"]["on"] == true { "free" } else { "none" };
            match s.files.get(&name).or(s.others.get(&name)) {
                Some(have) if *have == md5 => Answer::new(
                    200,
                    json!({ "status": "already-indexed", "basename": name, "counted": "none", "left": s.left }),
                ),
                Some(_) => Answer::error(409, "conflict"),
                None => Answer::new(
                    201,
                    json!({ "status": "indexed", "basename": name, "counted": counted, "left": s.left }),
                ),
            }
        }
        "delete" => match s.files.remove(&path["/v1/recordings/".len()..]) {
            Some(_) => Answer::new(204, Value::Null),
            None => Answer::error(404, "not-found"),
        },
        "check" => {
            // Present only with the same contents; another file under the name is in no list.
            let v: Value = serde_json::from_slice(body).unwrap_or_default();
            let (mut present, mut invalid) = (vec![], vec![]);
            for item in v["items"].as_array().into_iter().flatten() {
                let name = item["basename"].as_str().unwrap_or_default().to_ascii_lowercase();
                let md5 = item["md5"].as_str().unwrap_or_default();
                if md5.len() != 32 || !md5.bytes().all(|b| b.is_ascii_hexdigit()) {
                    invalid.push(name);
                } else if [&s.files, &s.others].iter().any(|f| f.get(&name).is_some_and(|h| h == md5)) {
                    present.push(name);
                }
            }
            Answer::new(200, json!({ "present": present, "conflict": [], "invalid": invalid }))
        }
        "assess" => {
            let v: Value = serde_json::from_slice(body).unwrap_or_default();
            let missing = v["missing"].as_u64().unwrap_or_default();
            let needed = s.me["metering"]["on"] == true && missing > s.threshold;
            let contact =
                json!({ "email": "author@example.test", "subject": "Backfill code", "body": "Hello,\nplease." });
            Answer::new(200, json!({ "threshold": s.threshold, "contact_needed": needed, "contact": contact }))
        }
        "redeem" => {
            let v: Value = serde_json::from_slice(body).unwrap_or_default();
            let code = v["code"].as_str().unwrap_or_default().trim().to_ascii_uppercase();
            let switch = v["switch"] == true;
            match s.codes.get(&code).cloned() {
                None => Answer::error(404, "invalid-code"),
                Some(Code::Account { name, .. }) if s.account.as_ref().is_some_and(|a| *a != name) && !switch => {
                    Answer::error(409, "other-account")
                }
                Some(Code::Account { name, paid }) => {
                    s.account = Some(name);
                    s.me["account"] = json!({ "paid": paid, "packs": [] });
                    s.me["install"]["connected"] = json!(true);
                    Answer::new(200, json!({ "account": { "paid": paid }, "backfills": s.me["backfills"] }))
                }
                Some(Code::Backfill(g)) => {
                    s.me["backfills"].as_array_mut().unwrap().push(g.clone());
                    let account = if s.me["account"].is_null() {
                        Value::Null
                    } else {
                        json!({ "paid": s.me["account"]["paid"] })
                    };
                    Answer::new(200, json!({ "account": account, "backfill": g, "backfills": s.me["backfills"] }))
                }
            }
        }
        "buy" => Answer::new(200, json!({ "url": format!("{base}/buy?t=token") })),
        "revoke" => {
            s.keys.remove(key);
            Answer::new(204, Value::Null)
        }
        _ => Answer::error(404, "not-found"),
    }
}
