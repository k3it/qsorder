# qsorder 4 — design notes

One small cross-platform binary that does what qsorder 2.13 did, plus a local web GUI. Upload to
hamradiomap is out of scope for now.

## Decisions
| Topic | Choice | Why |
|---|---|---|
| Language | Rust (stable) | small single exe, memory-safe audio path, good cross-platform crates |
| Audio | `cpal` (WASAPI / ALSA / CoreAudio) | replaces PortAudio; UTF-8 device names |
| Encoding | `mp3lame-encoder` 0.2 (LAME 3.100 linked in), 32 kbps CBR | no external lame.exe; keeps .mp3 output for N1MM playback |
| Sample rate | capture at the device rate (any sample format converted to i16); LAME resamples to `-R` (11025) | no resampler code, 2.x file sizes |
| N1MM packets | `roxmltree`; a contact needs call, my call, band, mode and a timestamp (as in 2.x). Edits, deletes, lookups, scores, spots and contacts relayed by another networked computer (`IsOriginal` false) are ignored | only new QSOs logged at this station trigger; TR4W-style look-alikes work |
| GUI | local web page (`tiny_http`, polling JSON) on 127.0.0.1, Host check + `X-Qsorder` header on POSTs; `gui_lan` binds 0.0.0.0. Other computers (or anything relayed by a local proxy) need the secret key (`?key=`, then a cookie), may only GET a short list of paths, and never POST; at most 64 requests at once |
| Live listening | `src/live.rs`: Opus (libopus via `opusic-c`, 24/32 kbps, 20 ms) in a WebM stream written straight to the socket; the page plays it with Media Source Extensions, which work on plain HTTP (WebCodecs needs HTTPS); about 0.3 s behind; 10 listeners at most | no GUI toolkit; any OS browser; the Tauri app (`src-tauri/`) shows the same page in its own window |
| Hotkey | `global-hotkey` (default feature); Windows thread with its own message loop, Linux X11; not macOS | macOS needs the main-thread run loop |
| CLI | `clap` derive, same short flags as 2.x where meaning is unchanged | migration is easy for users |
| Release | static C runtime on Windows; universal (arm64 + x86_64) macOS binary | runs without the VC++ redistributable, and on Intel Macs |

## Audio timing (anchored on the N1MM timestamp)
- The capture callback copies samples into one fixed ring of `pre + post + 10 s`, indexed by an
  **absolute frame counter**. With each block it also stores a `(UTC wall clock, frame)` anchor.
- QSO with timestamp `ts` (N1MM's clock, the same PC clock as ours) maps to
  `frame(ts) = anchor.frame + (ts − anchor.time)·rate`.
  When the wall clock passes `ts + post`, the range `[frame(ts−pre), frame(ts+post)]` is
  written. This matches the audio to the log the way N1MM does, and timer lateness has no effect.
- Timestamp parsing is locale-proof: take the six numbers. A 4-digit first number means Y-M-D.
  Otherwise try both M/D/Y and D/M/Y and keep the one closest to now. Any separator works, and
  AM/PM is honoured. N1MM's timestamp has 1 s resolution, so sub-second precision is not a goal.
- A QSO is rejected if `|now − ts| > post + 2 s` (2.x used `post`; the slack covers whole-second
  timestamps and small clock differences).
- When the device fails and is reopened at the same rate, the ring is kept and the outage is
  filled with silence, so waiting clips keep their pre-roll and frame numbers keep following the
  clock. Only a new device rate replaces the ring.
- Readers copy out of the ring with plain slice copies, and clips do so a couple of seconds at a
  time, so the capture callback never waits long for the lock.
- Continuous recording is a second reader of the same ring, using its own cursor. It writes
  hourly files. If it falls behind by more than the ring length, the gap is logged.
- Two clips in the same second (two hotkey presses) get separate files: the second gets `_2`.

## Shutting down
- Exit and Restart in the GUI stop taking new clips, wait for the waiting ones, end the hourly
  file cleanly, then exit or restart. A failed restart carries on recording.
- Ctrl+C, closing the console window, logoff or shutdown (and SIGTERM/SIGHUP on Unix) save waiting
  clips at once with the audio captured so far and end the hourly file, within the ~5 s Windows
  allows for a closed console.

## Behaviour carried over from 2.13
Delay (= post-roll), buffer, device selection (index **or name substring**), port, output path,
SO2R (radio 1 → left channel mono, radio 2 → right channel mono), station/radio filters,
duplicate-packet suppression, hotkey dump, continuous hourly recording, same file and folder
names (N1MM log playback keeps working).
Changed: `-b/--pre` (pre-roll seconds, default 25) replaces `-l` (still accepted, hidden: pre = l − d).
`-i` accepts an index or a unique name substring (cpal indices differ from PortAudio's).
`-R` is now the MP3 output rate. The default output folder is N1MM's `Contest Recordings` folder, or
`Documents/qsorder` (never the executable's folder, which an installed copy cannot write to).

## Layout
```
src/main.rs     CLI, port prompt, Ctrl+C / console-close handling
src/app.rs      startup shared by the CLI and the desktop app
src-tauri/      desktop app: window, tray, first-start folder and port dialogs, installers
src/ring.rs     frame ring + clock anchor
src/n1mm.rs     packet + timestamp parsing
src/audio.rs    cpal capture, device listing, reconnect
src/encode.rs   MP3 writer (+ channel selection)
src/engine.rs   QSO filters and scheduling, hotkey/record-now, continuous writer, shutdown
src/config.rs   settings: defaults < config file < command line
src/waterfall.rs  spectrogram columns for the GUI
src/web.rs      local GUI server;  assets/index.html
src/hotkey.rs   global Ctrl+Alt+<key>
examples/gui_demo.rs  the GUI with synthetic CW and voice
tests/e2e.rs    synthetic audio + real UDP → MP3 on disk, no sound card needed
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
Upload to qsorder.hamradiomap.com; Tauri app: signing, updater, MSIX for the Microsoft Store; hotkey on macOS;
disk-space warning.
