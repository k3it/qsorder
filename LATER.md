# Ideas for later

What is left of the review of December 2026: nothing here is urgent. The most useful ones come
first.

1. **Show the audio input before the first upload.** On a new PC the system default input is often a
   webcam or headset microphone, so with sharing on, the shack is recorded instead of the radio, and
   made public. Silence is noticed, a wrong microphone is not. The question that turns sharing on
   could name the input, and the desktop app could ask for it at the first start, along with the
   folder.
2. **The Recordings list ends early in a big contest.** It shares its 500 lines with the log, and
   each QSO takes two or three of them. After about 200 QSOs, the older recordings of the session
   can no longer be played in the GUI (the files are fine). They need a list of their own.
3. **Keep the audio when the output folder cannot be written.** If a network drive is gone or a disk
   is full, qsorder says so, but the clips of that time are lost. They could go to a folder next to
   the settings and move to their place later.
4. **Cut missed QSOs out of the hourly files.** With `--continuous`, the audio of every QSO is
   there, also of those missed because of a wrong port or clock. A command could cut them out with
   the times in the contest's log. The hourly files say when they begin, and `src/full.rs` cuts
   recordings out of them already, for those that were condensed.
5. **The clock is set while a QSO waits for its last seconds.** Its recording is then cut that much
   too early or too late, or is lost after a big step. The ring could keep a few older time marks
   and use the one that fits.
6. **QSOs deleted from the log.** Their recordings stay, on disk and on the site. If a deleted QSO
   should disappear from the site, that is a small addition to the way corrections work, but N1MM
   also sends a delete with every edit, so it has to wait a moment to see what follows.
7. **Overloaded recordings.** A clip that is clipped for much of its length could get a badge like
   the one for silence. The audio is measured anyway when it is saved.
8. **Speed cap in the Share QSOs window.** Now there is only the command-line option
   `--upload-max-kbps`.
9. **Easier bug reports.** A small log that is always written (the debug log is off by default), and
   a way to copy it together with the version and the settings, without the keys. On Windows, the
   system can also be asked to start the desktop app again after a crash.
10. **CI.** The actions that are not GitHub's own are used by tag or branch (`rust-toolchain`,
    `rust-cache`, `install-action`, `codecov-action`, `action-gh-release`), and the last one may
    write releases. Commit hashes would be safer, with Dependabot to keep them current. A weekly
    check of the crates against the RustSec list would tell about problems in between; now it only
    calls `chrono` and a few crates of the desktop app unmaintained.
