# qsorder 3 — Rust rewrite plan

Goal: one small cross-platform binary that does what qsorder 2.13 does, plus a local
web GUI. The console mode stays the default. Upload to hamradiomap is out of scope for now.

## Decisions
| Topic | Choice | Why |
|---|---|---|
| Language | Rust (stable) | small single exe, memory-safe audio path, good cross-platform crates |
| Audio | `cpal` (WASAPI / ALSA / CoreAudio) | replaces PortAudio; UTF-8 device names |
| Encoding | `mp3lame-encoder` (LAME linked in) | no external lame.exe; keeps .mp3 output for N1MM playback |
| Sample rate | device native, mono/stereo i16; LAME picks the output rate | no resampler code |
| N1MM packets | `roxmltree`, `<contactinfo>` only | edits/deletes (contactreplace/delete) never trigger a recording |
| GUI | local web page (`tiny_http`, polling JSON), HTML embedded in the binary | no GUI toolkit; any OS browser; Tauri wrapper possible later |
| Hotkey | `global-hotkey`, behind a cargo feature | console-safe; Linux X11 only |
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
Changed: `-l/--buffer-length` is replaced by `-b/--pre` (pre-roll seconds, default 25).
`-R` sample rate is dropped: the device's native rate is used and LAME downsamples.

## Layout (target ≲1000 lines of Rust plus tests)
```
src/main.rs     CLI, wiring
src/ring.rs     frame ring + clock anchor
src/n1mm.rs     packet + timestamp parsing, filters
src/audio.rs    cpal capture, device listing
src/encode.rs   MP3 writer (+ channel selection)
src/engine.rs   QSO scheduling, hotkey/record-now, continuous writer, status
src/web.rs      local GUI server;  assets/index.html
tests/e2e.rs    synthetic audio + real UDP → MP3 on disk, no sound card needed
.github/workflows/ci.yml   fmt, clippy, test on Linux/Windows/macOS; release binaries on tags
```

## Progress
- [x] Plan, scheduled auto-resume
- [ ] Contrarian review, plan amended
- [ ] Core: ring, n1mm, encode (+ unit tests)
- [ ] Audio capture + engine + CLI (console parity)
- [ ] Web GUI
- [ ] e2e test, CI workflow
- [ ] README section, fix the two bugs in legacy Python (missing write, buffer copy)
- [ ] Final review, push
