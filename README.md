<p align="center">

  <img width="930" height="543" alt="image" src="https://github.com/user-attachments/assets/733b1263-69e7-4a78-bc17-b35e83e0f304" />

</p>

# qsorder 4

[![CI](https://github.com/k3it/qsorder/actions/workflows/ci.yml/badge.svg)](https://github.com/k3it/qsorder/actions/workflows/ci.yml)
[![codecov](https://codecov.io/gh/k3it/qsorder/branch/master/graph/badge.svg)](https://codecov.io/gh/k3it/qsorder)
[![License: GPL-3.0](https://img.shields.io/badge/license-GPL--3.0-blue.svg)](LICENSE)

Contest QSO audio recorder for **N1MM Logger+** (also TR4W, and similar). A small executable for
Windows, Linux and macOS.  Rust programming language has replaced the original Python based prototype.  

qsorder keeps a ring buffer of the TRX audio and listens for the "Contact" UDP
broadcasts N1MM sends when you log a QSO. Each N1MM Logger contact triggers an MP3 clip cut around
**logged QSO's timestamp**.  The ring buffer allows capture of the pre- and post-roll delay to include the full QSO in the "clip" .  
This idea was borrowed from the TV/Radio industry "blip button" implementation for live broadcasts (see https://en.wikipedia.org/wiki/Broadcast_delay).   

## Install

Download it from [Releases](https://github.com/k3it/qsorder/releases). 

- The **desktop app** (recommended) installer for Windows (`-setup.exe` or `.msi`), macOS (`.dmg`,
  Apple Silicon) or Linux (`.deb`, `.AppImage`). See [Desktop app](#desktop-app).
- The portable **console program**: one executable in a `.zip`, with the command-line options below.

  The installer packages make it easier to upgrade to the new versions.

`SHA256SUMS.txt` has the signatures to verify the download. You can
also [build from source](#building-from-source).

**New versions.** Starting with 4.1.228 once a day qsorder asks GitHub for the latest release, and shows a link at the top
of the window when it is newer than yours. It does not download or upgrade anything by itself. 

## Usage

```
qsorder                 # console + web GUI; system default input, N1MM on UDP 12060
qsorder -q              # list input devices
qsorder -i 2            # record from input #2
qsorder -i "USB Audio" -S -C   # input by name, SO2R, plus continuous hourly files
qsorder --help
```

Settings changed in the GUI are saved and used from then on. Options given on the command line
override them for that run.

| option | default | |
|---|---|---|
| `-b, --pre` | 25 | seconds before the QSO (replaces 2.x `-l`, which still works) |
| `-d, --delay` | 20 | seconds after the QSO |
| `--condensed` | off | detect the start and end of each QSO and make the recording shorter when possible (see [Condensed recordings](#condensed-recordings)); `--pre` and `--delay` are then the limits |
| `--lead` | 4 | short clip lead: seconds kept before the start of the QSO |
| `--tail` | 5 | short clip tail: seconds kept after the log entry; a TU sent by the logger ends the tail |
| `-i, --device` | system default | input index or part of its name |
| `-q, --query-inputs` | — | list input devices and exit |
| `-R, --sample-rate` | 11025 | MP3 sample rate (32 kbps CBR); [higher is not better](#sampling-rate) |
| `-S, --so2r` | off | radio 1 = left channel, radio 2 = right channel |
| `-s / -r` | all | only this network station / radio number |
| `-C, --continuous` | off | also record hourly files in `AUDIO_<year>/`. Turned on in the GUI, it can turn itself off after a while |
| `-k, --hot-key` | O | Ctrl+Alt+key saves the buffer now (Windows, Linux/X11) |
| `-P, --port` | 12060 | UDP port the logger broadcasts to |
| `-p, --path` | see below | output directory: on first run, N1MM's `QsoRecording` folder (in `Documents\N1MM Logger+`) if N1MM+ is installed, otherwise `Documents\qsorder`; saved, change it in Config |
| `--gui-port` | 8873 | web GUI at http://127.0.0.1:8873 (next free port if taken; `0` disables it) |
| `--gui-lan` | off | let other computers open the GUI with the secret link, to watch and listen (see [Remote listening](#remote-listening)) |
| `--config` | see [Config file](#config-file) | config file for this run; to run several copies, give each one its own folder (see [Two radios on separate inputs](#two-radios-on-separate-inputs)) |
| `--name` | — | name of this copy, shown in the window title, the browser tab and the top bar |
| `-D, --debug` | off | write a debug log to `qsorder-debug-log.txt`, next to the config file |
| `--upload` | off | upload each QSO clip to qsorder.hamradiomap.com (see [Upload](#upload-to-qsorderhamradiomapcom)) |
| `--upload-max-kbps` | no cap | cap the upload speed, for shared links |
| `--registration-code` | — | enter a registration or backfill code, once (never saved) |
| `--upload-backfill` | — | queue the older QSO recordings in this folder that the site does not have, without asking |
| `--full`, `--short` | — | make condensed recordings full, or condensed again, and exit: a file, or a folder with all in it |

How it works: audio goes into a rolling buffer. For each `<contactinfo>` packet the clip
`[timestamp - pre, timestamp + delay]` is cut and written as MP3 once the delay has passed. The
delay captures the tail end of a contact after it was entered into the log. The MP3 tags hold your
callsign (artist), the contest (album) and, if the logger tells, whether you were running or in S&P
(comment). Edits, deletions, call lookups, radio status, score reports and spots never trigger a recording. Pressing the hotkey
(default Ctrl+Alt+O) saves the current buffer immediately into `AUDIO_<year>/` — use it whenever
you hear something interesting, even when N1MM is not running.

**Corrections.** When you correct a QSO in the N1MM log (the call or the time, for example), its
recording gets the new name and tags as well, during the contest or later, so N1MM still finds it.
The audio stays as it is. If the recording was uploaded, it goes to the site again under its new
name, and then the copy with the old name is removed there. Deleting a QSO from the log does not delete
its recording.

Corrections count only if they come from the computer that sent the QSO, or from the one that qsorder
runs on. If N1MM runs on another computer, recordings from before qsorder was started can be corrected once it
has sent a new QSO.

### Condensed recordings

In a good run, 45 seconds around each QSO also hold parts of the QSOs before and after it. With
**Condensed** checked in Config, or `--condensed`, qsorder cuts each recording to its own QSO. It does
not look for this in the audio: N1MM tells when it transmits, when the radio changes frequency and, in assisted
categories, when a call is entered. So check **Radio** in N1MM's Broadcast Data as well (see
[Set up N1MM+](#set-up-n1mm-to-broadcast-contacts)). Without it, a recording begins at the log entry of the QSO
before, but at most `--pre` seconds before its own, and ends 5 seconds after its own.

- **The beginning** is 4 seconds (`--lead`) before the first sign of the QSO: your first message to the
  station, or its call being entered. It is never before the end of the last CQ or QSO, or the last change of
  frequency.
- **The end** is half a second after your TU, if N1MM sends it (a function key or ESM, in CW or as a
  recorded voice message). In S&P it is 5 seconds (`--tail`) after your exchange, for the other
  station's TU.
- **With a live mic or a paddle**, N1MM does not know when you transmit. The recording then ends 5 seconds
  after the log entry, so log the QSO as you say TU, or choose a longer tail.
- When the time of a QSO is more than 3 seconds off, or a message never seems to end, the
  recording is not cut that tightly. `--pre` and `--delay` stay the limits in any case.

The log tells for each recording what set its beginning and end, for example
`saved 14s (from own message to end of TU)`.

**Making one full again.** If something was cut off, the full recording can be brought back when
**Continuous** is on, because the hourly files have all of the audio. Recordings that were condensed have an
icon beside their length in the player: arrows pointing in mean condensed, pointing out mean full. Click it to switch,
as often as you like. After the contest, the command line does it for a file or for a whole folder:

```
qsorder --full "C:\...\QsoRecording\CQWW_2026"
qsorder --short "C:\...\QsoRecording\CQWW_2026"
```

There is one file for each QSO, under the same name, so N1MM plays the version that is there now. Nothing is lost by
switching: the times of both versions are in the tags of the file, and the sound is copied as it is, not
encoded again. Without its hourly file a recording cannot be made full, but a full one can always be
condensed again. Hourly files made before this version cannot be used, because they do not say to the second when they begin.
With SO2R, a recording made full has both radios, one on each side.

### Sampling rate

Keep the default 11025 Hz. It records audio up to 5.5 kHz, while the filters usually pass 3 kHz or
less, and 500 Hz or less on CW. The extra room is for the local operator's voice, which can be a
little wider than the DX station's. Setting a higher sampling rate will probably only raise the noise floor and make the files bigger.

### Audio input

If the input stops giving audio, qsorder says that it is not recording, and opens the input again
until audio arrives.

With the system default input on Windows, qsorder follows Windows when another input becomes the
default, but only until the first QSO is logged: the radio is often switched on later than the
computer. From then on it stays with the input it has, so a headset or a webcam plugged in during
the contest changes nothing. Only when that input disappears for more than 10 seconds does it
record from the default one, until the usual input is back. The log tells about each of these.

### Clocks

Recordings are cut around the time that the logger gives a QSO. If QSO times keep differing from this
PC's clock by the same few seconds, for example because the logger runs on another PC, qsorder says so
in the log, and the clock in the top bar of the GUI gets a warning sign: hold the mouse over it for
the details. A QSO that is off by more than the `--delay` seconds is not recorded at all.

It also tells when this PC's clock is more than 5 seconds off the time on the internet. It takes that
time from answers it gets anyway: from GitHub when it looks for a new version, and from
qsorder.hamradiomap.com when sharing is on.

## Web GUI

qsorder always runs a console and serves a local web GUI at `http://127.0.0.1:8873`, printing the
clickable link at startup and opening it as a tab in your default browser. Closing the tab does not
stop the recorder; closing the console window or pressing Ctrl+C does. Recordings still waiting for
the post-roll are then saved with the audio captured so far, and the hourly file is closed
properly. Set `--gui-port 0` to turn the GUI off.

- The main view: a waterfall of the input (time runs left to right, pitch bottom to top,
  up to half the sampling rate), the input device, **Snap buffer**, a player for this session's
  recordings, and the log. The waterfall is mostly for monitoring the recording level, but sometimes
  CW can be read by eye. The left channel is drawn in blue and the right in orange, white where both
  have a signal; when both are the same (a mono input) it keeps its normal colors. **Channel** shows
  one of them, or the mix. The peak level below is given for each channel. Recordings that look
  silent are flagged. A dashed line marks when each QSO was logged. With
  [condensed recordings](#condensed-recordings), two more lines show where the recording starts and ends;
  they appear once it is saved, if that part is still on the screen.
- The light beside the UDP port in the top bar shows whether the logger is heard: gray while nothing
  has come, blue when N1MM is heard but there was no QSO yet, green when QSOs come in (dark green
  after half an hour without one), and red when the port cannot be used. Hold the mouse over it to see
  what to check.
- **Config** (the gear in the top bar): every setting. Most apply as soon as they are saved; the
  name, hotkey, GUI port, remote access and debug log need a restart, which the GUI offers. It waits for
  unfinished clips first; a QSO logged meanwhile is saved with the audio recorded by then.
- **Share QSOs** (the sharing light in the top bar): [uploading](#upload-to-qsorderhamradiomapcom)
  on and off, uploads left, the account and older recordings. The light shows whether sharing is
  off, live (bright green; dark green after half an hour with nothing sent), waiting for the network
  or stopped, with how many QSOs this PC has shared.

#### Config file

Settings are saved in `%APPDATA%\qsorder\config.json` on Windows, `~/.config/qsorder/config.json` on
Linux and `~/Library/Application Support/qsorder/config.json` on macOS. A
value in it that cannot be used goes back to its default, and a damaged file means defaults for
all. The log says so, and the old file is kept as `config.json.bad`.

To use another file, enter it under **Config file** in Config, or browse to its folder. If the file does not
exist yet, it is created with your current settings. qsorder then restarts, and uses that file from now
on. Leave the field empty to go back to the default file. `--config` does the same for one run, and the field is
locked then. If the file you chose cannot be opened at startup, for example because its drive is not connected,
qsorder uses the default file and says so in the log; the next start tries yours again.

The upload key, the upload queue and the debug log are in the same folder as the config file. With a file in
another folder, uploads start over with a new key, so enter your registration code again in Share QSOs.
Recordings that were still waiting to upload stay in the old queue; **Rescan** in Share QSOs finds them again.

If a part of qsorder fails because of a bug, that part starts again and the recording goes on;
`qsorder-errors.txt` next to the settings says what happened. Please send it along with a bug
report.

### Remote listening

Start with `--gui-lan`, or check **Remote access** in Config and restart, to open the GUI
from another computer, for example so the team lead can replay a recent QSO or listen in. Other
computers need the **secret link**: the address with a key at the end, such as
`http://192.168.1.5:8873/?key=k7f3q9…`. qsorder prints it at startup, and **Copy link** in the top
bar copies it. The key is made once and kept in the settings; check **New link** beside Remote access
in Config and restart to replace it, and the old link stops working. A visitor's browser keeps the key
in a cookie, so it can drop it from the address afterwards. Allow qsorder through the Windows
Firewall if asked.

Remote visitors see a **REMOTE VIEW** label, the waterfall and the log, can play this session's
recordings, and can **Listen live**. Live listening is Opus at about 24 kbps (32 kbps with SO2R)
and runs about a third of a second behind the radio, so it keeps up with the waterfall. Up to 10
people can listen at once. Recording, settings, restart and exit work only on the recording
computer itself.

To listen from outside your network, forward the GUI port (TCP 8873) on your router and pass on
the secret link with your public address or DDNS name. Know what that means:

- There is no encryption (plain HTTP). Someone watching the network between you and a listener,
  such as on public Wi-Fi, can see the key and hear the audio.
- Anyone who has the link can listen, see the log and download this session's recordings. If the
  link leaks, make a new one (**New link** in Config).
- Without the key, visitors get a "secret link needed" page and nothing else. A determined attacker
  can still keep other listeners out with a flood of connections. Their number is limited, so
  recording and the GUI on that computer go on. Turn remote access off when nobody needs it.

To work on the GUI without a radio: `cargo run --example gui_demo`.

If the UDP port is already taken at startup (usually by another qsorder), qsorder asks whether to
run on the next free port for this run, or to exit. N1MM must then also send contacts to that port.
Other programs can use the same port as qsorder, see
[Sharing the port with other programs](#sharing-the-port-with-other-programs).

## Upload to qsorder.hamradiomap.com

qsorder can upload each QSO clip to [qsorder.hamradiomap.com](https://qsorder.hamradiomap.com),
where the station you worked can find and play it. Uploading is off until you check
**Share QSO recordings on qsorder.hamradiomap.com** in the Share QSOs window (click the sharing
light in the top bar), or start with `--upload`.

**What is shared, and what never is.** Each QSO clip is public as soon as it is uploaded: anyone
can find it by the DX callsign, the station you worked. A search for your own callsign does not
list your recordings. Hotkey and Snap buffer clips and continuous recordings never leave
your computer. Silent clips, which usually mean a wrong input device, stay there too. Clips whose
names have characters the site does not accept are skipped and logged: `+`, `&` and accented letters, for
example, which can come from an N1MM contest name. Spaces and apostrophes in the contest name are
fine.
qsorder never deletes your recordings. It renames one only when you correct its QSO in the log, and
changes its length only when you make it full or condensed.

**Free and paid uploads.** Every callsign gets a number of free uploads each year. They count
against the home call, so K3IT/P and W1/K3IT use K3IT's. Share QSOs shows how many are
left, or the date until which uploads are unlimited. For busy contest seasons, **Buy more uploads**
opens the site's buy page in your browser. Uploads bought there show up in qsorder a few minutes
later, and the soonest expiry date is shown next to them.

**Registration codes.** Buying from a PC connects that PC to your account. The site also gives
you a registration code. Enter it under **Account and codes** in Share QSOs, or start once with
`--registration-code QSO-XXXX-XXXX-XXXX`, to connect another PC (a second operating position, a
new computer) to the same account. A PC is on one account at a time: a code of another account
asks before switching. **Disconnect this PC** removes the connection; the PC then uploads with
free uploads only, under a new key.

**Backfill codes.** For a large archive of older recordings, the author can give you a backfill
code. Enter it in the same field. It covers older QSOs of the calls it names, logged before the
code was issued, up to a number of uploads, and does not change the PC's account. Share QSOs
lists the account and each code with what is left. Codes entered on a PC must be entered again
after **Disconnect this PC**.

**Condensed or full.** The site gets each recording as it is. When you make one full, or
condensed again, the copy on the site is replaced soon after, and the QSO counts once. After `--full` or
`--short`, that happens while qsorder runs with uploads on. The site answers a limited number of requests, so for a
whole contest it can take some hours; new recordings do not wait for it.

**Dropbox.** The site can also fetch recordings from a station's Dropbox, from the folder
`Apps\QsoRecording`. Use that or uploads from qsorder, not both. If the output folder is in that Dropbox folder,
qsorder asks before it turns uploads on, and shows a warning when they are on already. To upload with qsorder,
choose another output folder in Config. Do not turn off Dropbox's sync for the folder: that removes the folder from this PC.
If you do use both, connect this PC and the Dropbox to the same account on the site. In any case:

- The site keeps the first version that it fetched from a Dropbox, also when you make the recording full or
  condensed later.
- When a QSO is corrected in the log, a recording in that folder gets its new name but keeps its old tags.
  That way the site sees that it is the same recording, and moves it to the right call.

**Offline.** Every QSO clip goes into a queue on disk first, and is sent from there, newest first.
On a quick line several clips go at once, on a slow one fewer. Without a network, clips wait in the
queue, across restarts too, and go out by themselves once the network is back; recording never waits
for uploads. `--upload-max-kbps` caps the speed, for a satellite link shared with others, for
example; clips then go one at a time.

**Older recordings.** While sharing is on, qsorder looks through the output folder, and any
folders you add under **Older recordings** in Share QSOs, for QSO clips the site does not have
yet: at start, when sharing is turned on, and on **Rescan**. It shows how many it found and
whether your uploads and backfill codes cover them, and queues nothing until you click **Upload
them**; they then go after new clips. While you are operating, both the search and these uploads
wait, and go on once no QSO has been logged for 10 minutes, so that the contest has the disk and the
internet connection for itself. **Rescan** and **Add folder** search at once. For a very
large archive it suggests asking for a backfill code, and **Contact the author** opens an email
ready to send. `--upload-backfill <folder>` queues a folder's missing clips without asking.
Nothing is ever sent twice.
Files that are empty or not really MP3 or WAV are skipped and counted separately: many of them can
mean that a copy of the recordings failed.

**Files.** Two things live next to the config file:

- `credentials.json` holds this PC's upload key. It is never shown in the GUI, also not to remote
  viewers. Keep it private: whoever has it can upload as this PC. If it is deleted, the PC
  starts over with a new key and no account.
- `upload-queue.redb` lists the clips waiting and those sent, and what qsorder learned about
  older recordings (so they are read only once). Deleting it loses the waiting clips and the
  count of QSOs shared; the next look for older recordings finds again what is not on the site.

## Desktop app

The desktop app is the same recorder (built with Tauri 2, in `src-tauri/`). It uses the same web
GUI, shown in a window of its own, with a tray icon: Show, Snap buffer, Open recordings folder,
Exit. Closing the window keeps recording. If the audio input is lost, for example because the sound
card was unplugged, a system notification says so, and another one when recording goes on.
Notifications also tell about recordings that are silent or could not be saved, about QSOs that do
not match the PC clock, and when the logger's port is taken, but not again and again. On first
start it asks where to save recordings, and the same port check is a dialog. The installers are
NSIS/MSI on Windows, .dmg on macOS, and .deb/AppImage on Linux. CI builds them for every pull
request (but the .dmg only after the merge), and attaches them to each release.

```
cargo install tauri-cli --version "^2" --locked
cd src-tauri
cargo tauri dev      # run it
cargo tauri build    # installers in src-tauri/target/release/bundle/
```

On Linux it needs `libwebkit2gtk-4.1-dev libayatana-appindicator3-dev librsvg2-dev libxdo-dev`.

### Microsoft Store package

`src-tauri/msix/pack.ps1` packs the Windows app as an MSIX for the Microsoft Store, after
`cargo tauri build` (it needs the Windows SDK for `makeappx`). CI builds it as the
`qsorder-store-msix` artifact. It is not signed, because the Store signs it, so it is not attached
to releases. Its identity comes from Partner Center (Product management > Product identity),
through the repository variables `MSIX_IDENTITY_NAME`, `MSIX_PUBLISHER`,
`MSIX_PUBLISHER_DISPLAY_NAME` and `MSIX_DISPLAY_NAME`; without them it is a test package. To try a
package before uploading it, turn on Developer Mode and run
`Add-AppxPackage -Register src-tauri\target\release\msix\layout\AppxManifest.xml`.

## Set up N1MM+ to broadcast contacts

qsorder listens for N1MM's local "Contact" UDP broadcast on port 12060. Configure it in the N1MM+
GUI:

1. Launch N1MM+.
2. On the entry window choose **Config → Configure Ports, Mode Control, Audio, Other…**
3. Open the **Broadcast Data** tab.
4. Check the **Contact** box.
5. For [condensed recordings](#condensed-recordings), check **Radio** too. **External Callsign Lookup**
   makes their beginning more exact, but N1MM offers it only in assisted categories; leave it if it is gray.
   Both go to the same address as Contact.

Equivalent `[ExternalBroadcast]` section in `N1MM Logger.ini`:

```
[ExternalBroadcast]
DestinationIPs=127.0.0.1
DestinationPort=12060
IsBroadcastContact=True
```

and for condensed recordings also:

```
BroadcastRadioAddr=127.0.0.1:12060
IsBroadcastRadio=True
BroadcastExternalLookupAddr=127.0.0.1:12060
IsBroadcastExternalLookup=True
```

The light beside the UDP port in qsorder's top bar turns green with the first QSO.

If prompted by the Windows Firewall, allow local network communication. For playback from the N1MM+
log window, recordings must be in `…\Documents\N1MM Logger+\QsoRecording`, which is the default
output folder when N1MM+ is installed. Early 4.x betas used `Contest Recordings` instead: if yours is
still set to that, change it in Config. See also the
[N1MM third-party software notes](https://n1mmwp.hamdocs.com/appendices/third-party-software/#qsorder-by-vasily-k3it).

### Sharing the port with other programs

qsorder opens the UDP port with `SO_REUSEADDR`, so another program can listen on the same port if it
does so too.

**N1MM's destination matters.** Both programs get every contact only if N1MM sends to a broadcast
address, for example `192.168.1.255:12060` when the computer's address is 192.168.1.x. With
`127.0.0.1`, only one of them gets each packet, and qsorder shows no error if it is the one missing
out. Its QSOs are not recorded, and the only sign is the light beside the UDP port: it never turns
green, or stops being green half an hour after the last QSO that qsorder got.

If the other program does not share the port, give each one its own, with a space between them:
`127.0.0.1:12060 127.0.0.1:12061`.

### Multi-station setups

Give each networked station its own UDP port (Station 0 → 12060, Station 1 → 12061, …) and start
qsorder with the matching `--port`, or run one port and filter with `--station-nr` / `--radio-nr`.
Contacts that a networked N1MM computer passes on from another station (`IsOriginal` false) are
skipped, so each qsorder records only QSOs logged on its own computer.

### Two radios on separate inputs

`--so2r` needs both radios on one stereo input. If each radio has an input of its own, as with a
FlexRadio (DAX RX 1, DAX RX 2), run two copies of qsorder, each with its own settings folder, UDP port
and name:

```
qsorder --name "Radio 1" --config C:\qsorder\r1\config.json -i "DAX RX 1" -r 1 -P 12060 --gui-port 8873 -k O
qsorder --name "Radio 2" --config C:\qsorder\r2\config.json -i "DAX RX 2" -r 2 -P 12061 --gui-port 8874 -k P
```

In N1MM, send contacts to both: `127.0.0.1:12060 127.0.0.1:12061`.

The **desktop app** takes only `--config`; the rest is set in the Config window of each copy. Make two
shortcuts to it, and add `--config C:\qsorder\r1\config.json` to the target of one and
`--config C:\qsorder\r2\config.json` to the other. Set up one copy at a time, and exit it before you
start the other: while a copy has port 12060, another one that is not set up yet cannot save a port of
its own.

With **Continuous**, also give each copy its own output folder: the names of the hourly files do not
tell which copy made them.

## Building from source

```
cargo build --release      # Linux also needs libasound2-dev
cargo test                 # tests need no sound card
```

Pushing a `v*` tag builds release binaries for all three platforms in GitHub Actions and puts them
(with checksums) in a draft GitHub Release. Edit its text on the Releases page, then click **Publish
release**: only then can others see it and are subscribers notified. The text starts with
`.github/release-notes.md`, followed by the list of merged pull requests. A tag with a hyphen
(`v4.2.240-beta.1`) becomes a pre-release. Running the release job again replaces the edited text.

## Hardware notes

When possible use an isolation transformer (one salvaged from an old modem works) on the audio
input; for a mic-in recording use an attenuator to prevent hiss and clipping.

> _WB0TEV:_ With a TS-590SG passing audio over its USB CODEC I initially got only RX audio, not my
> own mic. The fix is Menu 75 (*Mixing Beep Tones for ACC2/USB Audio Output*) set to ON — on
> non-SG TS-590 models it's a different menu number. With an IC-7300 + microHam interface, the
> USB CODEC audio feed found via `qsorder -q` carried both RX and TX audio.

## Acknowledgments

The waterfall display follows the techniques Alex Shovkoplyas **VE3NEA** describes for CW Skimmer
and SkyRoof — a tracked noise-floor reference, dynamic-range compression that lifts weak signals,
and a palette that spends its brightest steps just above the noise so faint CW stands out.

## Legacy 2.x (Python)

The original Python 2.x implementation lives on the [`legacy/python-2.x`](https://github.com/k3it/qsorder/tree/legacy/python-2.x)
branch, and the last Windows build of it is the [v2.13 release](https://github.com/k3it/qsorder/releases/tag/v2.13).
It is no longer maintained — qsorder 4 replaces it. (The Python builds went up to 3.2, so the
Rust version starts at 4.)

73! Vasiliy K3IT
<p align="center">
  <img src="qsorder-mark.png" alt="qsorder — QSO Recorder (K3IT)" width="150">
</p>
