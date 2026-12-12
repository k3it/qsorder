# qsorder 3 — Rust rewrite plan

Goal: one small cross-platform binary that does what qsorder 2.13 does, plus a local
web GUI, which opens by default (`-n` for console only). Upload to hamradiomap is out of scope for now.

## Decisions
| Topic | Choice | Why |
|---|---|---|
| Language | Rust (stable) | small single exe, memory-safe audio path, good cross-platform crates |
| Audio | `cpal` (WASAPI / ALSA / CoreAudio) | replaces PortAudio; UTF-8 device names |
| Encoding | `mp3lame-encoder` 0.2 (LAME 3.100 linked in), 32 kbps CBR | no external lame.exe; keeps .mp3 output for N1MM playback |
| Sample rate | capture at the device rate (any sample format converted to i16); LAME resamples to `-R` (11025) | no resampler code, 2.x file sizes |
| N1MM packets | `roxmltree`; any packet with call+timestamp except `contactreplace`/`contactdelete` | edits/deletes never trigger; TR4W-style look-alikes work |
| GUI | local web page (`tiny_http`, polling JSON) on 127.0.0.1, Host check + `X-Qsorder` header on POSTs | no GUI toolkit; any OS browser; Tauri wrapper possible later |
| Hotkey | `global-hotkey` (default feature); Windows thread with its own message loop, Linux X11; not macOS | macOS needs the main-thread run loop |
| CLI | `clap` derive, same short flags as 2.x where meaning is unchanged | migration is easy for users |

## Audio timing (anchored on the N1MM timestamp)
- The capture callback copies samples into one fixed ring of `pre + post + 10 s`, indexed by an
  **absolute frame counter**. With each block it also stores a `(UTC wall clock, frame)` anchor.
- QSO with timestamp `ts` (N1MM's clock, the same PC clock as ours) maps to
  `frame(ts) = anchor.frame + (ts − anchor.time)·rate`.
  When the wall clock passes `ts + post`, the range `[frame(ts−pre), frame(ts+post)]` is
  written. This matches the audio to the log the way N1MM does, and timer lateness has no effect.
- Timestamp parsing is locale-proof: take the six numbers. A 4-digit first number means Y-M-D.
  Otherwise try both M/D/Y and D/M/Y and keep the one closest to now. Any separator works
  (this fixes the HH.MM.SS issue in BUGS.txt). N1MM's timestamp has 1 s resolution, so
  sub-second precision is not a goal.
- A QSO is rejected if `|now − ts| > post` (same rule as 2.x), or if its window has already
  left the ring.
- Continuous recording is a second reader of the same ring, using its own cursor. It writes
  hourly files. If it falls behind by more than the ring length, the gap is logged.

## Behaviour carried over from 2.13
Delay (= post-roll), buffer, device selection (index **or name substring**), port, output path,
SO2R (radio 1 → left channel mono, radio 2 → right channel mono), station/radio filters,
duplicate-packet suppression, hotkey dump, continuous hourly recording, same file and folder
names (N1MM log playback keeps working).
Changed: `-b/--pre` (pre-roll seconds, default 25) replaces `-l` (still accepted, hidden: pre = l − d).
`-i` accepts an index or a unique name substring (cpal indices differ from PortAudio's).
`-R` is now the MP3 output rate.

## Layout (target ≲1000 lines of Rust plus tests)
```
src/main.rs     CLI, wiring
src/ring.rs     frame ring + clock anchor
src/n1mm.rs     packet + timestamp parsing, filters
src/audio.rs    cpal capture, device listing
src/encode.rs   MP3 writer (+ channel selection)
src/engine.rs   QSO scheduling, hotkey/record-now, continuous writer, status
src/config.rs   settings: defaults < config file < command line
src/waterfall.rs  spectrogram columns for the GUI
src/web.rs      local GUI server;  assets/index.html
examples/gui_demo.rs  the GUI with synthetic CW and voice
tests/e2e.rs    synthetic audio + real UDP → MP3 on disk, no sound card needed
.github/workflows/ci.yml   fmt, clippy, test on Linux/Windows/macOS; release binaries on tags
```

## Contrarian review (applied)
Applied: explicit MP3 output rate and bitrate (LAME's default would have made files 4× larger); `-R`/`-l`
kept for compatibility; a Windows hotkey thread with its own message loop; device reconnect after
failure; per-clip peak dBFS with a SILENT warning; ambiguous device names refused; TR4W-style packets
accepted; 64 KB UDP buffer; LAME pinned to 3.100; the ring lock is never held while encoding; CBR with
no VBR tag, so continuous files play even after a crash.
Rejected: anchoring clips on packet arrival instead of the N1MM timestamp. The owner requires the
timestamp so audio matches the log the way N1MM's own recorder does. Caveat: in multi-PC setups,
station clocks must be synced (N1MM's time sync or NTP).

## Later
Upload to qsorder.hamradiomap.com; Tauri wrapper with tray icon and installers; hotkey on macOS;
disk-space warning.

## Progress
- [x] Plan, scheduled auto-resume
- [x] Contrarian review, plan amended
- [x] Core: ring, n1mm, encode (+ unit tests)
- [x] Audio capture + engine + CLI (console parity)
- [x] Web GUI
- [x] e2e test, CI workflow
- [x] README section, fix the two bugs in legacy Python (missing write, buffer copy)
- [x] Final review, push
- [x] OS/2-style GUI: waterfall, player, config console with saved settings
