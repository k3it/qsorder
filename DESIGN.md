# qsorder 4 — design notes

One small cross-platform binary that does what qsorder 2.13 did, plus a local web GUI and an
opt-in uploader to qsorder.hamradiomap.com.

## Decisions
| Topic | Choice | Why |
|---|---|---|
| Language | Rust (stable) | small single exe, memory-safe audio path, good cross-platform crates |
| Audio | `cpal` (WASAPI / ALSA / CoreAudio) | replaces PortAudio; UTF-8 device names |
| Encoding | `mp3lame-encoder` 0.2 (LAME 3.100 linked in), 32 kbps CBR. A clip is written as `<name>.mp3.part` and gets its name when it is complete | no external lame.exe; keeps .mp3 output for N1MM playback; a full disk or a crash leaves no half recording |
| Tags | title: the file name; artist: my call; album: contest; comment: "Qsorder by K3IT", with "Running" or "S&P" before it if the logger sends `IsRunQSO`, and times after it in condensed recordings and hourly files | recordings can be sorted in any player |
| Sample rate | capture at the device rate (any sample format converted to i16); LAME resamples to `-R` (11025) | no resampler code, 2.x file sizes |
| N1MM packets | `roxmltree`; a contact needs call, my call, band, mode and a timestamp (as in 2.x). Edits (`contactreplace`) only rename a recording. Lookups and radio status only tell where a condensed recording begins and ends. Deletes, scores, spots and contacts relayed by another networked computer (`IsOriginal` false) are ignored | only new QSOs logged at this station trigger; TR4W-style look-alikes work |
| Condensed recordings | cut to the QSO by what N1MM tells about its radio, not by the sound; can be made full from the hourly files, and condensed again | N1MM knows exactly when its messages end. In a trial with 3,100 recordings, a simple detector in the audio was no better than chance. An own CW decoder would be a project of its own, and N1MM does not send the text that its decoder reads |
| GUI | local web page (polling JSON) on 127.0.0.1, Host check + `X-Qsorder` header on POSTs; `gui_lan` binds 0.0.0.0. Other computers (or anything relayed by a local proxy) need the secret key (`?key=`, then a cookie), may only GET a short list of paths, and never POST | no GUI toolkit; any OS browser; the Tauri app (`src-tauri/`) shows the same page in its own window |
| Logger light | a dot beside the UDP port (`src/logger.rs`): nothing heard, heard but no QSO yet, QSOs come in, none for 30 min, port not usable. Its tooltip says what to check in N1MM | a logger that is set up wrong must not look like one with nothing to tell yet |
| Web server | `axum` on `hyper`, on one tokio thread (`src/http.rs`); answers are made on threads of their own, since some block; at most 100 connections for this computer and 100 for others; limits on the size and the time of a request (hyper's), and on the time a client takes nothing (`tokio-io-timeout`) | widely used and maintained, and goes on after an accept error; it runs in the recorder's process and may face the internet, so a flood, a stalled client or a lack of file handles must not stop the recording or lock out the local GUI |
| Live listening | `src/live.rs`: Opus (libopus via `opusic-c`, 24/32 kbps, 20 ms) in a WebM stream, sent every 20 ms; the page plays it with Media Source Extensions, which work on plain HTTP (WebCodecs needs HTTPS); about 0.3 s behind; 10 listeners at most; ends after 5 s without audio, so that a listener who left is noticed | any current browser plays it, and a slow link is enough |
| Bugs | a panic unwinds and is caught at the edge of each part (`src/crash.rs`): the listener, the audio input, the continuous recording, the uploader and the GUI start again; a clip, a request or an upload fails alone. A hook writes it to `qsorder-errors.txt` next to the settings | one bad index must not end a contest recording, and the desktop app has no console to show it |
| Settings | JSON in the user's settings folder, read value by value: one that cannot be used goes back to its default, and the old file is kept as `config.json.bad`. A file that cannot be read is never overwritten. Saved through a temporary file. Another file can be chosen in the GUI: its path is in `config-file.txt` next to the default file (not in that file, whose settings do not apply then), and qsorder restarts, since the upload queue, the key and the logs are next to the config file. If the chosen file cannot be opened, the default one is used for that run | a typo, a half-written file or a missing drive must not cost the input device and the output folder just before a contest |
| Two inputs | two copies, each with its own settings folder (`--config`) and a `name` for the titles | the ring, levels, waterfall, live audio and hourly files all follow one stereo input; a second one in the same process would touch all of them |
| Hotkey | `global-hotkey` (default feature); Windows thread with its own message loop, Linux X11; not macOS | macOS needs the main-thread run loop |
| CLI | `clap` derive, same short flags as 2.x where meaning is unchanged | migration is easy for users |
| Release | static C runtime on Windows; universal (arm64 + x86_64) macOS binary | runs without the VC++ redistributable, and on Intel Macs |
| HTTP client | `ureq` 3; on Windows and macOS through the system TLS (SChannel, Secure Transport) and certificate store, elsewhere rustls (aws-lc) with Mozilla's roots | blocking, fits the std-thread design; on Windows and macOS TLS fixes come with OS updates; no OpenSSL on Linux |
| Upload queue | `redb` (pure Rust, embedded) in `upload-queue.redb` next to the settings: jobs by id, and clip path → newest job; only unfinished jobs and the counts in memory | one file instead of one per clip; crash-safe commits; a first run can find tens of thousands of older recordings; recording folders (often synced to cloud storage) get no extra files; a change of output folder does not lose jobs |
| Uploader | one thread decides when to send and hands jobs to upload streams: two at first, then as many as the line is quick enough for, up to one per logical CPU; one with a speed cap | a large backlog goes out in hours, not days, and a slow or capped line is not split among streams until none gets through |
| Upload limits | shown as the server reports them (`GET /v1/me` and each upload's answer) | limits and dates can change without a new release |

## Audio timing (anchored on the N1MM timestamp)
- The capture callback copies samples into one fixed ring of `pre + post + 10 s`, indexed by an
  **absolute frame counter**. With each block it also stores a `(UTC wall clock, frame)` anchor.
- QSO with timestamp `ts` (N1MM's clock, the same PC clock as ours) maps to
  `frame(ts) = anchor.frame + (ts − anchor.time)·rate`.
  When the wall clock passes `ts + post`, the range `[frame(ts−pre), frame(ts+post)]` is
  written. This matches the audio to the log the way N1MM does, and timer lateness has no effect.
- Timestamp parsing is locale-proof: take the six numbers. A 4-digit first number means Y-M-D.
  Otherwise try both M/D/Y and D/M/Y and keep the one closest to now. Any separator works, and
  AM/PM is honored. N1MM's timestamp has 1 s resolution, so sub-second precision is not a goal.
- A QSO is rejected if `|now − ts| > post + 2 s` (2.x used `post`; the slack covers whole-second
  timestamps and small clock differences).
- `src/clock.rs` compares the clocks and warns (log, the GUI's clock, for the first case also a
  notification). QSO times against their arrival: three in a row that are more than 3 s off and
  agree to 2 s mean that the clocks differ. (Times from before the QSO was logged, as WSJT-X gives
  them, vary more.) This PC against the internet: the site's `server_time` in `/v1/me`, and the
  `Date` of GitHub's answer to the daily look for a release unless a proxy had kept it; more than 5 s
  off, whatever time the answer took. No request is made just for this. A clock that is set right is
  seen by its jump against the monotonic clock, so the warning goes at once.
- When the device fails and is reopened at the same rate, the ring is kept and the outage is
  filled with silence, so waiting clips keep their pre-roll and frame numbers keep following the
  clock. Only a new device rate replaces the ring.
- The capture thread also looks at the ring once a second. Without a new frame for 5 s the input
  counts as lost, even if the system reported no error, and is reopened. "Recording again" is only
  said once audio arrives.
- The system's default input on Windows can move to another device under an open stream. So the
  device behind the default is opened by its id. Until the first QSO the thread follows the default
  (the radio may be switched on later); then it stays, and tells once when the default changes. If
  the device is gone for 10 s, it records from the current default and returns when it is back.
  Elsewhere the default stays with its device, or the sound server moves it.
- Urgent messages (`Alert`) have a kind. The desktop app shows them as notifications: always for the
  input, otherwise at most one of a kind per 10 minutes (an hour for silence and the clock). The
  tray tooltip follows only the input. Those raised before the app can show them are kept until then.
- Readers copy out of the ring with plain slice copies, and clips do so a couple of seconds at a
  time, so the capture callback never waits long for the lock.
- Continuous recording is a second reader of the same ring, using its own cursor. It writes
  hourly files. If it falls behind by more than the ring length, the gap is logged and gets silence of the
  same length, so that the time in the file goes on evenly. After a failure
  (a full disk, say) it tries again after 2, 5, 10 and 30 s, then every minute, with the audio that the
  ring still holds, and says so once.
- The comment tag of an hourly file tells when its audio begins, to the millisecond. A new ring, or a clock
  that jumps by more than 2 s against the audio, starts a new file.
- Two clips in the same second (two hotkey presses) get separate files: the second gets `_2`.

## Condensed recordings
- `src/cut.rs` keeps a short history for each radio (address, `StationName`, `RadioNr`) of lookups, own
  messages, frequency changes and QSOs. It holds no audio and no threads. `pre` and `post` stay the outer
  limits, so the ring keeps its size. The anchor stays the log time.
- What real packets showed (a station's N1MM, December 2026; `tests/n1mm-trace-*.txt`):
  - `RadioInfo` comes at once when `IsTransmitting` changes, else every 10 s. It is true only for messages that
    N1MM sends itself, so not for a live mic or a paddle.
  - With ESM the TU starts 10 to 30 ms before the contact packet. If Enter was pressed early, the TU follows the
    exchange without a pause: one transmission in which only `FunctionKeyCaption` changes.
  - `FunctionKeyCaption` stays for minutes after the message, so it counts only while transmitting. A key pressed in S&P
    can be "Qrl?", which counts as a CQ.
  - `lookupinfo` can arrive seconds late, but its `timestamp` is when the call was entered. The call in it is often
    not the one logged later, so the two are never compared. N1MM sends it only in assisted categories.
- **End.** Messages on air at the log entry, or starting up to 2 s after it, joined over pauses of up to 0.5 s. In a run,
  0.5 s after them; if the last one began more than 1 s before the log entry, it is the exchange and not the TU, and `tail` after the
  log entry counts as well. In S&P, `tail` after them. Without messages, `tail` after the log entry. Earlier if
  the next message, a frequency change or the next lookup comes first. A message that does not end by `post` is not
  believed.
- **Beginning.** First the earliest that it can be: `pre` before the log time, or the last QSO, the end of the last CQ or the last change of
  frequency, if later. Those less than 3 s before the log entry do not count: they came after a QSO that was
  logged late. Then `lead` before the first sign. In a run, that is the first lookup or own message, but not the
  last message, which is the TU. In S&P it is the last own message before the exchange, since in a pileup the
  call is sent many times, else the first lookup.
- Every doubt makes a recording longer. If the QSO's time and the packet's arrival are more than 3 s apart, the
  recording gets its normal length.
- The waterfall marks each QSO: when its packet came, and the start and end of the condensed recording once it is written.
  `/api/status` gives them as column numbers, from frame numbers of the ring and not from clock times, which
  would move against the sound by the drift of the sound card. A normal recording has no start and end marks: its
  limits say nothing about the QSO.
- `src/full.rs` makes a recording full and condensed again by copying MP3 frames: no decoder, no loss. The times
  of both versions are in the comment tag (`[part A-B, full C-D, now part, starts S]`, always as long, so it is
  changed in place). No database and no packets are needed later, and the times go along when the file is copied or
  renamed. The short version is a part of the full one, so it can be cut out also when the hourly file is gone.
- The times in the tag are those of the hourly file's own clock (its beginning plus the frames since), not of the PC clock. A sound card
  can drift by tenths of a second in an hour, and the cut must land on the same sound (the tests: within 10 ms).
- MP3 frames borrow bits from the frames before them. So a few frames before the cut are copied too, with their
  sound removed, and there is no noise at the beginning.
- With SO2R the hourly file is stereo. Splitting it would need a decoder, so a full recording has both
  radios.

## Corrections in the log
- N1MM sends an edit as a `contactdelete`, then a `contactreplace` with all fields as they are now, the
  contact's `ID`, and the call and time from before (`oldcall`, `oldtimestamp`). Without the last two it
  is ignored, and so is a delete, also one that no `contactreplace` follows.
- A clip that still waits for its audio is found by the `ID`, or by the old call and time, and gets the
  right name from the start. The audio stays the span around the time first logged.
- A clip on disk is found by its name: `<oldcall>_de_<mycall>_…_<oldtimestamp>Z_…`, among this session's
  clips, else in the contest's folder. It is renamed only if there is exactly one.
- The packets carry no password, and a correction can also remove a copy from the site. So it counts only
  from the address that sent the QSO, or from this computer. For QSOs of earlier sessions, it is the
  address that sent the first QSO of this one. The log tells about others, once a minute at most.
- One thread does the renaming, in the order of the edits: a QSO may be corrected more than once, and
  a rescored log may send thousands. Exit waits for it.
- A renamed MP3 also gets new tags, if it has ours. LAME makes the tag block, and the MP3 frames after
  it are copied as they are. It goes through a `.part` file and keeps its modification time.
  In the Dropbox folder that the site reads, the tags stay: only an unchanged file is seen there as a
  rename, which moves the recording to the right call. With new tags the site would keep the wrong call too.
- The page is told with an event of its own (`corrected`), and changes the recording in its list.

## Shutting down
- Exit and Restart in the GUI (and Exit in the tray menu) wait for the clips that wait at that
  moment. QSOs logged meanwhile are still taken; when the wait is over, their clips are saved with
  the audio so far, so a busy log cannot put off the restart forever. Then no new clips are taken,
  the hourly file ends cleanly and qsorder exits or restarts. A failed restart carries on recording.
- Ctrl+C, closing the console window, logoff or shutdown (and SIGTERM/SIGHUP on Unix) save waiting
  clips at once with the audio captured so far and end the hourly file, within the ~5 s Windows
  allows for a closed console.

## Upload
- `Engine` tells the uploader about each written QSO clip (`ClipNews`), with its final path (`_2`
  names included). Hotkey/Snap clips and continuous files never reach it. A clip that peaks below
  -60 dBFS is silent: it is not queued, and `scans` remembers it as `content: silent`, so it does not
  come back as an older recording. `upload::names::upload_check` is a second
  filter: the `<call>_de_<mycall>_…_<band>MHz.mp3` shape, not `HOTKEY`, not under `AUDIO_<year>/`,
  and only `[a-z0-9._-]` once lower-cased (the server's rule; other names cannot be uploaded). The
  band may have a decimal comma (`3,5MHz`: N1MM on a PC with such settings), and the contest may have
  spaces and apostrophes (`CQ WPX Contest`). Both are sent unchanged because the server finds existing
  copies by name.
- `upload::names::audio_check` compares a file's first 12 bytes with its extension, as the site
  does (`ID3` or a frame sync for MP3, `RIFF…WAVE` for WAV). They are read in the same pass as the
  hash, before queueing, in a scan and again before sending. A valid start with damage later on is
  not noticed.
- The hook hashes the clip (MD5, which the site matches on) and adds a job to the queue. Jobs: `pending`, `uploading`,
  `done`, `conflict`, `rejected`, `replaced`. A job left `uploading` by a crash is `pending` at the next start.
  A file that changed since it was queued goes as it is when its turn comes. A job saved
  without an MD5 (earlier test builds kept a SHA-256) takes the MD5 of the file when it is sent. Pending jobs never
  expire, and finished ones are kept: they stop a clip from going twice, and count the QSOs this
  computer has shared. `uploading` is only ever in memory; each other change is one commit, and
  backfill commits a batch at a time. Only one qsorder can open the queue; a restarting one waits
  up to 5 s for the old one to let go.
- The uploader thread is idle while `upload` is off (re-checked every few seconds, so no restart
  is needed). It creates the install key at the first clip, not before. Order: live clips newest
  first, then backlog oldest first. The backlog waits until `Engine::last_qso` is 10 minutes ago:
  the station may need its internet connection for the contest. A stream claims its job (marked `uploading` under the queue's
  lock), so no two streams send the same clip.
- The number of streams follows the line: one more after an upload that took less than 5 s while
  others wait, one less after one that took more than 12 s, half after one that ran out of time. An
  upload may take 30 s, plus the time its file needs at 4 kB/s.
- A clip renamed after a correction in the log keeps its place in the queue if it is `pending`, under
  its new name. One that was sent, or is being sent, becomes `replaced`: it is queued again under
  its new name, and the old name goes into the `removals` table, in one transaction. Once the site
  has the new one (or will not get it), the old one is removed there (`DELETE /v1/recordings/<name>`;
  404 means it is not there, or not ours), at most ten at a time between uploads. A failure puts off
  the removals only, never the uploads. A name that comes back into the queue leaves `removals`.
- A recording made full, or condensed again, replaces its copy on the site. The site never takes other audio
  under a name that it has (409 `conflict`), so a job has the MD5 of what is to go (`replaces`):
  - A pending job only takes the new hash. If it is being sent, it is looked at again after that. A job that is done becomes
    `replaced`, and a new one goes, so the QSO counts once. If the recording is changed back before that, one
    question tells that nothing needs to be sent.
  - Sending is `DELETE`, then `POST /v1/recordings/check` for the old MD5, then `PUT`. If the old audio is still there, the
    site has it from a Dropbox as well and would refuse the new one: the job is done with the old MD5, and the
    log says so once. Without the question, a station that uses both ways would collect conflicts, and the site makes a
    PC with many of them wait with all of its uploads.
  - Nothing is deleted when no uploads are left, or when the site takes no questions now: then
    only these jobs wait. If the line drops after the `DELETE`, the recording is missing on the site until the next try.
  - `--full` and `--short` run while another qsorder may have the queue open. They write the names to
    `upload-changed.json` next to it, and the uploader takes them from there, at once or at its next start.
- `src/dropbox.rs` tells whether the output folder is one that the site's Dropbox app reads
  (`<Dropbox>/<any folder>/QsoRecording`, by Dropbox's own `info.json`; links are resolved). It is a strong sign, not a
  proof: the folder stays when a station disconnects. Turning uploads on then asks first (409 `dropbox` unless
  the request says `anyway`). Uploads that are on already keep running, with a warning. The warning does not suggest to turn off
  the sync of the folder: Dropbox would remove the folder from the PC.
- Each answer is mapped by its `error` code only: success → `done`; refusals and 409 → final;
  hash/length mismatch → retried twice; 401, 403 `account-disabled` and 402 block the queue until
  `/v1/me` shows the problem is gone (402 with `left.qrz`: the call gets more once it is confirmed on
  QRZ.com, and the page for buying leads there); 429/503 wait for `Retry-After`.
- After a network error, a timeout or another 5xx, `/v1/me` tells whether the site can be reached.
  If not, the whole queue backs off (30 s, 1, 2, 5, 10, then every 15 min, ±20 %; failures in the
  same outage are one step), and `/v1/me` probes the link before the next file. If it can be reached,
  only that file waits (30 s, 2 min, 10 min, then hourly) and the others go on. When three files in
  a row fail like that, it is not the files: the whole queue backs off, and then one file goes at a
  time until one works.
- `/v1/me` is asked at start, after connecting, every 2 min for 30 min after opening the buy page,
  hourly while blocked, and when metering starts or a UTC year begins. Those times use the
  server's clock (`server_time`), plus up to 10 random minutes so stations do not call at once.
- `credentials.json` (mode 0600 on Unix) holds the key. The key is never part of `Config` or
  `/api/status`, which remote viewers can read. A test server (`--upload-server`) gets its own key
  file and queue (`credentials-<host>.json`, `upload-queue-<host>.redb`).
- The debug log never goes below the level "debug", whatever `RUST_LOG` says: `ureq` would write the key.
- The GUI's sharing light (`Status::light`: off, on, live, quiet, waiting, stopped; live dims to
  quiet 30 min after the site last answered, and the site is never asked just for the light) and the shared count
  are all remote viewers get of the upload status.
- Older recordings (`upload::backfill`): while uploads are on, a background scan walks the output
  folder and `upload_folders`, at start, when uploads are turned on and on Rescan. Clips that pass
  `upload_check` and are not queued are hashed, unless the `scans` table of the queue database
  has the file at the same size, mtime and an MD5; the site's answer is kept there too. Unknown files,
  and on Rescan or after a day the missing ones, go to `POST /v1/recordings/check` in batches of
  500, at least 2.1 s apart (below the server's rate limit), waiting out 429s. `present`
  means the site has a copy with the same name and MD5, whoever uploaded it; the scan still
  never marks a job `done` from it. Nothing is queued
  until the user clicks Upload them; `--upload-backfill` scans one folder and queues at once.
- A scan that the user did not ask for (at start, uploads turned on, a folder removed) waits while QSOs
  are being logged, also in the middle. There is one scan at a time: a new one stops the one before and
  drops what that found, and so do other folders and turning uploads off. Hashes are kept.
- Empty and damaged files are counted apart, never sent to the check (its answers are matched by
  name, so a bad copy would hide a good one) and kept in `scans` as `invalid` with
  `content: damaged`, so they are read once. A PUT refused with `bad-magic`,
  `ext-magic-mismatch`, `too-small` or `too-large` is kept there too; other rejections are not. An
  entry without `content` (older versions) is read once more, and keeps its hash.
  A file rejected as missing, after repeated hash or length mismatches, or because the site takes no
  more callsigns from this PC (`too-many-calls`) is counted again and can be queued again unchanged.
- An MP3 is damaged unless its frames follow one another through 90 % of the file, a WAV unless it has
  a format and audio (`names::audio_check`). The site checks the same.
  A file that cannot be read is not kept and is tried again at the next scan.
- After a scan, `POST /v1/backfill/assess` sends the missing count, per call, and the QSO date
  range; its `contact_needed`, `threshold` and `contact` (address, subject, body) decide the
  Contact the author button, so no threshold or wording is in the client. The client's own
  warning: missing clips are matched to backfill grants (base call in `calls`, QSO time from the
  name before `qso_before`, up to `remaining`), the rest to each base call's free uploads left
  (`free`, else `free_caps`, else `free_per_year`) and then the account's paid ones. Base call and
  QSO time follow the server's rules (`names::base_call`, `names::qso_of`).
- Codes: `POST /v1/redeem` takes registration and backfill codes alike. A registration code of
  another account answers 409 `other-account` (told apart from `conflict` by its `error` code);
  the page asks, then repeats it with `"switch": true`. Every field added since the first server
  version is optional, so older servers still work.
- Tests run against a scripted fake server (`tests/support/fake_server.rs`), never a real one.

## Behavior carried over from 2.13
Delay (= post-roll), buffer, device selection (index **or name substring**), port, output path,
SO2R (radio 1 → left channel mono, radio 2 → right channel mono), station/radio filters,
duplicate-packet suppression, hotkey dump, continuous hourly recording, same file and folder
names (N1MM log playback keeps working).
Changed: `-b/--pre` (pre-roll seconds, default 25) replaces `-l` (still accepted, hidden: pre = l − d).
`-i` accepts an index or a unique name substring (cpal indices differ from PortAudio's).
`-R` is now the MP3 output rate. The default output folder is N1MM's `QsoRecording` folder, or
`Documents/qsorder` (never the executable's folder, which an installed copy cannot write to).

## Layout
```
src/main.rs     CLI, port prompt, Ctrl+C / console-close handling
src/app.rs      startup shared by the CLI and the desktop app
src-tauri/      desktop app: window, tray, first-start folder and port dialogs, installers
src/ring.rs     frame ring + clock anchor
src/n1mm.rs     packet + timestamp parsing
src/udp.rs      the logger's UDP port: shared with other programs, but not with another qsorder
src/logger.rs   the light that shows whether the logger is heard
src/clock.rs    whether the clocks of the logger, this PC and the internet agree
src/audio.rs    cpal capture, device listing, reconnect
src/encode.rs   MP3 writer (+ channel selection), tags, renaming
src/cut.rs      where a condensed recording begins and ends
src/full.rs     makes it full from the hourly files, and condensed again
src/dropbox.rs  whether the site gets the recordings through Dropbox too
src/engine.rs   QSO filters and scheduling, hotkey/record-now, continuous writer, shutdown
src/config.rs   settings: defaults < config file < command line; which config file
src/console.rs  what goes to the console, by a thread of its own
src/crash.rs    panics: caught, written to a file, and the part starts again
src/files.rs    renames and reads that try again while another program has the file open
src/waterfall.rs  spectrogram columns for the GUI
src/web.rs      local GUI: pages, API, access rules;  assets/index.html
src/http.rs     the web server under it: axum, with limits on connections and requests
src/hotkey.rs   global Ctrl+Alt+<key>
src/update.rs   daily look for a newer GitHub release (not in Store copies)
src/upload/     uploader thread (mod.rs), API client, queue, name check, key file, backfill
examples/gui_demo.rs  the GUI with synthetic CW and voice
tests/e2e.rs    synthetic audio + real UDP → MP3 on disk, no sound card needed; QSO clips reach a fake upload server
tests/upload.rs the uploader against the fake upload server
tests/n1mm-trace-*.txt  packets from a real N1MM with calls and names replaced, for the tests of src/cut.rs
tests/gui.rs    the GUI's upload API: consent, the key never shown, remote viewers cannot act
.github/workflows/ci.yml   fmt, clippy, test on Linux/Windows/macOS; release binaries on tags
```

## Review notes
Kept from the first review: explicit MP3 output rate and bitrate (LAME's default would have made
files 4× larger); `-R`/`-l` kept for compatibility; a Windows hotkey thread with its own message
loop; device reconnect after failure; per-clip peak dBFS with a SILENT warning; ambiguous device
names refused; 64 KB UDP buffer; LAME pinned to 3.100; the ring lock is never held while encoding;
CBR with no VBR tag, so continuous files play even after a crash.
Rejected: anchoring clips on packet arrival instead of the N1MM timestamp. The owner requires the
timestamp so audio matches the log the way N1MM's own recorder does. Caveat: in multi-PC setups,
station clocks must be synced (N1MM's time sync or NTP).

## Later
Ideas from the last review are in [LATER.md](LATER.md). Besides those: Tauri app: signing, updater,
MSIX for the Microsoft Store; hotkey on macOS; disk-space warning.
