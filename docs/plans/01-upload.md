# Plan 01 — Upload QSO clips to qsorder.hamradiomap.com (qsorder 3.1)

**What ships.** qsorder 3.1 gets an opt-in uploader. Each finished QSO clip
goes into a durable on-disk queue first; one background thread sends the
queue to the site. Online, the queue empties within seconds; offline, it holds
jobs across restarts and drains by itself when the network returns. 3.0 is
never released; upload ships in 3.1 (decision 12).

Design doc (decisions, rationale, prices):
https://claude.ai/artifact/99JhgEXV8vhXFBvr46L5kT

**Site side.** The API is the `qsorder-upload` Worker at
`https://upload.qsorder.hamradiomap.com`, specified in k3it/qsorder-k3it
`docs/plans/07-upload-worker.md` (endpoints, error codes, the `left` block)
and `08-payments-and-accounts.md` (buy links, codes). Build against those;
the error-code table in Plan 07 Task 2 is the contract.

**Ground rules.** Same style as the rest of qsorder 3: std threads, no async
runtime; a few lines in `src/engine.rs`, the rest in a new module. CI must
stay green on Linux, Windows and macOS (`cargo fmt --check`, `cargo clippy
--all-targets --locked -- -D warnings`, `cargo test --locked`, the universal
macOS build). Tests before code where practical.

---

## Task 1 — Version and dependencies

- `Cargo.toml`: version `3.1.0`.
- `ureq` (current 3.x, its default rustls TLS with bundled webpki roots: no
  system TLS library on any platform) and `sha2`. Check that the
  `x86_64-apple-darwin` cross build in CI still works, and note the release
  binary size before and after in the PR.

## Task 2 — Settings and credentials

`Config` (`src/config.rs`, already `#[serde(default)]`, so old config files
load):
- `upload: bool` (default false)
- `upload_max_kbps: Option<u32>` (default none = no cap; for DXpeditions on
  shared satellite links)
- `upload_consent: Option<String>` (RFC 3339 time the operator confirmed)

`Config::validate`: `upload` true requires `upload_consent`. That stops a
plain `POST /api/config {"upload": true}` from skipping the consent step;
only `/api/upload/enable` (Task 6) sets both. CLI flags (`Args::overrides`):
`--upload` (sets `upload` and `upload_consent = "command line"`),
`--upload-max-kbps <N>`. Neither needs a restart.

`src/upload/credentials.rs`: `credentials.json` next to `config.json`
(`store.file.with_file_name("credentials.json")`), holding `server`, `key`,
`key_id`, `created_at`. Atomic write (temp file + rename, like
`config::write`); mode 0600 on Unix. **The key never goes into `Config`**:
`GET /api/config` returns the whole config and is readable from other
computers when `gui_lan` is on. Test: after connecting, `GET /api/config`
contains no `qsk_`.

## Task 3 — Which files may be uploaded (`src/upload/names.rs`)

`is_qso_clip(path) -> bool`, pure, table-tested:
- the name has the `<DX>_de_<MYCALL>_…_<band>MHz.mp3` shape (an optional
  `_<n>` after `MHz` is fine);
- DX call is not `HOTKEY` (hotkey and Snap clips);
- not inside an `AUDIO_<year>` folder and not `CONTEST_AUDIO_…` (continuous
  recording).

The engine only hands over QSO clips anyway (Task 5); this guards backfill
(Task 8) and is a second line of defence. The server also rejects `hotkey`.

## Task 4 — The queue (`src/upload/queue.rs`)

A folder of small JSON files, one per clip, in the **config folder**:
`<config dir>/upload-queue/`. (The design doc put it in the output folder;
the config folder keeps queue files out of recording folders that some
operators sync to Dropbox, and survives a change of output folder.) Jobs store
the absolute clip path.

Job file `<created_ms>-<sha256 first 12>.json`:

| Field | Purpose |
|---|---|
| `path`, `basename`, `sha256`, `size` | what to send and how to verify it |
| `live` | true for clips from the engine, false for backfill |
| `state` | `pending`, `uploading`, `done`, `conflict`, `rejected` |
| `attempts`, `next_attempt_at`, `last_error` | retry bookkeeping |
| `created_at`, `updated_at` | ordering, status, pruning |

Every change is written to a temp file and renamed. API:

```rust
pub struct Queue { /* dir + in-memory index loaded at start */ }
impl Queue {
    pub fn open(dir: &Path) -> Result<Queue>;            // loads all jobs; `uploading` → `pending` (crash recovery)
    pub fn enqueue(&self, path: &Path, live: bool) -> Result<bool>; // hashes the file; same path + same hash → false
    pub fn next(&self, now: DateTime<Utc>) -> Option<Job>;          // live newest first, then backlog oldest first
    pub fn set(&self, job: &Job, state: State, err: Option<String>) -> Result<()>;
    pub fn counts(&self) -> Counts;                       // pending, live pending, conflict, rejected, done today
    pub fn prune(&self, now: DateTime<Utc>);              // done/conflict/rejected older than 90 days
    pub fn state_of(&self, path: &Path) -> Option<State>; // for the GUI badges
}
```

The uploader never deletes or moves audio files. Pending jobs never expire.
If counts ever reach tens of thousands, SQLite via rusqlite is the fallback;
not needed for 3.1 (the busiest station on record uploaded 18,798 clips in a
year).

Tests (temp dirs): enqueue/dedupe; a changed file (new hash) is a new job;
ordering; a job left `uploading` comes back `pending` after `open`; a
half-written temp file is ignored; prune keeps pending jobs forever.

## Task 5 — Engine hook (`src/engine.rs`)

- `Engine::clip` gets a `qso: bool` parameter. `on_packet` passes true;
  `record_now` (hotkey and Snap) passes false. Continuous recording does not
  go through `clip`.
- `Engine` gets `on_qso_clip: OnceLock<Box<dyn Fn(&Path) + Send + Sync>>`
  and `pub fn set_on_qso_clip(&self, f: …)`, so the engine does not depend on
  the upload module.
- In the clip thread, after `write_clip` returns `Ok` and only when `qso`:
  call the hook with the final path (after `claim`, so a `_2` name is what is
  queued).

Test: in `src/engine.rs` tests, a hook that records paths sees QSO clips and
never the `record_now` clips.

## Task 6 — Client and uploader thread (`src/upload/client.rs`, `src/upload/mod.rs`)

**Client.** One `ureq` agent; connect timeout 10 s, overall timeout 30 s plus
the time the file needs at the configured cap; error statuses read as bodies,
not errors. Every call sends `User-Agent: qsorder/<version> (<os>)` and
`X-Qsorder-Version`. Calls: `create_install(label)`, `me()`,
`put(job, max_kbps)`, `check(items)`, `redeem(code)`, `revoke_self()`,
`buy_link(qsos)`. `put` sends the raw file with `Content-Type: audio/mpeg`,
`Content-Length`, `X-Content-SHA256`; with a cap, the body goes through a
throttled reader with `Content-Length` still set explicitly.

Map each response to an outcome, table-tested, using the server's `error`
code only:

| Answer | Job | Queue |
|---|---|---|
| 201, 200 | `done` | next job; store `left` for the GUI |
| network error, timeout, other 5xx | `pending` | back off the whole queue: 30 s, 1, 2, 5, 10 min, then every 15 min, ±20% jitter; reset on the first success |
| 429 `rate-limited`, 503 `uploads-paused` | `pending` | pause until `Retry-After` |
| 401 `invalid-key`, 403 `account-disabled` | `pending` | block; ask once in the GUI to reconnect; recording carries on |
| 402 `no-credits` | `pending` | block; show Buy; re-check `GET /v1/me` hourly and resume when `left` shows room |
| 409 `conflict` | `conflict` | never retried; logged; file kept |
| 400 (any), 411, 413 | `rejected` | never retried; logged with the reason |

While backing off, probe with `GET /v1/me`, not a file, so a flapping link
does not burn bandwidth.

**Uploader** (`pub struct Uploader`, `pub fn spawn(engine, store_dir) ->
Arc<Uploader>`), one thread:
1. Idle while `engine.cfg().upload` is false (re-checked every few seconds;
   toggling needs no restart).
2. **Install key, lazily.** No credentials yet → `POST /v1/installs` with
   the computer name as label, save `credentials.json`. Offline at that
   moment is fine: it is just another retry, so ticking the box works offline.
3. On start, log callsign(s), uploads left and queue depth from `GET /v1/me`
   via `Engine::log`.
4. Loop: take `queue.next()`, skip a file that vanished (`rejected`, "file
   missing"), skip a file over `max_bytes` from `/v1/me` (default 512,000;
   `rejected`, "longer than about 2 minutes, not uploaded"), send, apply the
   outcome. Wake early on `enqueue` (condvar).
5. Log results through `Engine::log`, e.g. `uploaded
   UT0UM_de_K3IT_…_14MHz.mp3 (12 queued)`.
6. `prune` once a day.

Shutdown does not wait for uploads: `Engine::shutdown` has about 2 s when the
console is closed, so an upload in flight is dropped and its job is
`pending` again at the next start (Task 4 crash recovery).

`Uploader::status()` returns a snapshot for the GUI: enabled, connected to an
account, queued (live and backlog), conflict and rejected counts, blocked
reason, paused-until, last error, and the last `left` (`call`, `free`,
`paid`).

**Wiring** (`src/main.rs`): after `Engine::new`, `Uploader::spawn(...)`, then
`engine.set_on_qso_clip(move |p| uploader.enqueue(p, true))`. Pass the
uploader to `Gui::new`.

**Command line:** `--registration-code <CODE>` (redeem once at start, never
stored), `--upload-backfill <DIR>` (Task 8, then keep running), and a hidden
`--upload-server <URL>` for testing against a local or staging server (saved
in `credentials.json` so a key always matches its server).

## Task 7 — GUI (`src/web.rs`, `assets/index.html`)

API (every new action is a POST, so `gui_lan` viewers can watch the status
but the existing guard refuses their actions):
- `GET /api/status` gains `upload: Uploader::status()` and per-clip states
  for the clips in the event list (by path), for the badges.
- `POST /api/upload/enable`: sets `upload = true` and `upload_consent = now`
  through `Store::update`.
- `POST /api/upload/disable`: `upload = false`. The queue is kept.
- `POST /api/upload/connect {code}`: `POST /v1/redeem`; answers the account
  summary or the error.
- `POST /api/upload/disconnect`: `DELETE /v1/keys/self` (best effort) and
  delete `credentials.json`. The next upload creates a fresh anonymous key.
- `POST /api/upload/buy`: `POST /v1/buy-link` → `{url}`; the page opens it
  in a new tab. After a buy, the uploader re-checks `GET /v1/me` every 2
  minutes for 30 minutes instead of hourly, so a purchase unblocks quickly.
- `POST /api/upload/backfill {dir}`: Task 8; the folder picker is the
  existing `/api/browse`.

Page, one Upload panel:
- Checkbox **Upload QSOs to qsorder.hamradiomap.com**, with the uploads left
  right next to it ("742 left": free for the current call plus paid). The
  count comes from upload responses and `GET /v1/me` at start-up, after a
  purchase, and at most hourly while idle, so it costs no extra API calls.
- First tick opens a confirmation: "Each QSO clip will be public: anyone can
  find it by either callsign on qsorder.hamradiomap.com. Hotkey, Snap buffer
  and continuous recordings never leave this computer." [Turn on] [Cancel].
- A status line: "All uploaded", "Uploading, 12 queued", "Offline, retrying
  in 5 min", "Out of uploads: Buy more", "Reconnect needed".
- **Buy more uploads** button with the line "Replaces Dropbox. 1,000 QSOs a
  year free, then $2 per 1,000."
- **Connect to an account**: code field + button; **Disconnect this PC**.
- **Upload older recordings…** (Task 8), with the note "Older recordings
  count against this year's free 1,000."
- Uploaded / Queued / Failed badge on each clip in the event list.
- No delete in the GUI (decision 11).

Tests (`src/web.rs`): `/api/config` never contains the key; `POST
/api/config {"upload": true}` without consent → 400; the upload POSTs from a
non-loopback address → 403 (existing guard, one case to lock it in).

## Task 8 — Backfill (`src/upload/backfill.rs`)

Off unless asked (decision 10). Runs on its own thread: walk the folder,
keep `is_qso_clip` files, hash them, ask `POST /v1/recordings/check` in
batches of 500, enqueue only the missing ones as backlog (`live = false`).
Log progress and the result ("queued 1,240, 3,102 already on the site").
Backlog uploads after live clips and counts against this year's allowance
(counting is by upload date).

Tests with the fake server (Task 9): only missing files are queued; hotkey
and continuous files are never queued; a second run queues nothing.

## Task 9 — Tests against a fake server

A fake `/v1` server on `tiny_http` (already a dependency), in
`tests/support/fake_server.rs`, scripted per test: a queue of responses per
route, and a record of every request (path, headers, body hash).

`tests/upload.rs`:
- 201 → `done`, `left` reaches `status()`.
- 500, then 201 → retried after backoff (make the backoff schedule
  injectable so tests run in milliseconds).
- 402 → blocked; `/v1/me` later shows room → resumes by itself.
- 401 → blocked until reconnect.
- 409 → `conflict`, no retry; 400 → `rejected`.
- 429 and 503 with `Retry-After` → nothing sent before it.
- Server drops the connection mid-body → job `pending`, sent again, and the
  server sees the same SHA-256 twice (idempotent by design).
- Install key created lazily on the first job; offline at first, works later.
- Restart mid-queue (drop the uploader, open a new one on the same dir) →
  every clip arrives exactly once.

`tests/e2e.rs`: point an uploader at the fake server, keep the existing UDP
script, and assert the two QSO clips (`UT0UM`, `G4XYZ`) reach the server
exactly once and neither `HOTKEY` clip does.

## Task 10 — Docs and release

- README: an "Upload to qsorder.hamradiomap.com" section (what is shared,
  free 1,000 per callsign per year, buying, codes, offline behaviour,
  `credentials.json`, the queue folder).
- DESIGN.md: move upload out of "Later", add a Decisions row (ureq + rustls,
  file-per-clip queue, one uploader thread) and a short Upload section.
- Beta builds use the real host with Stripe in sandbox mode; beta stations
  get admin-issued codes (site Plan 08). Tag `v3.1.0` only once site Plans
  07–09 are live.

**Offline drill before release** (design doc): run a beta station through a
simulated contest with the network unplugged for several hours, kill the
process mid-upload once, then reconnect. Pass = every clip on the site exactly
once and the credits match.

## Order of work

1 → 2 → 3 → 4 → 5 → 6 → 9 (alongside 6) → 7 → 8 → 10. One commit per task,
CI green on all three platforms.
