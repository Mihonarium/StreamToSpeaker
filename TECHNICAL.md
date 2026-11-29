# Stream To Speaker — technical documentation

How it works and how to build it. Install and use: [README](README.md).
Flags: [README](README.md#cli-flags). Driver signing pipeline:
[docs/driver-signing.md](docs/driver-signing.md).

## Architecture

```
┌────────────────────────────┐
│ Any Windows audio source   │
│  (Spotify, browser, ...)   │
└──────────────┬─────────────┘
               │ PCM via WASAPI
               ▼
┌────────────────────────────┐
│ Windows audio engine       │   ~1-3 ms
└──────────────┬─────────────┘
               │ WaveRT cyclic buffer + event notification
               ▼
┌────────────────────────────┐
│ Stream To Speaker driver   │   2 ms DPC period
│  (PortCls / WaveRT)        │   - exposes volume node
│                            │   - IOCTL inverted-call to user mode
└──────────────┬─────────────┘
               │ IOCTL_STREAM_TO_SPEAKER_GET_AUDIO_PACKET
               ▼
┌────────────────────────────┐
│ stream-to-speaker.exe      │   silence detect, noise floor,
│  (Rust, MMCSS Pro Audio)   │   rate-fudge, runtime latency adjust,
│                            │   discovery + control plane
└──────────────┬─────────────┘
               │ UPnP: HTTP GET /stream.raw   AirPlay: RTSP + RTP
               ▼
┌────────────────────────────┐
│ Speaker                    │   ~100-300 ms prebuffer (speaker side)
└────────────────────────────┘
```

End-to-end latency on wired ethernet: ~150-300 ms, tuneable at runtime.

## Build prerequisites

- **Driver**: VS 2022 Build Tools (or EWDK) + WDK 10.0.22621+. See
  `driver/README.md`.
- **Service**: Rust 1.88+ stable.
- **Installer** (optional): [Inno Setup 6](https://jrsoftware.org/isdl.php).

## Building from source

A locally built driver is unsigned, so the machine needs test-signing mode
with Secure Boot and HVCI off. Released drivers are Microsoft-signed and
need none of this — [docs/driver-signing.md](docs/driver-signing.md) covers
the pipeline that produces them.

```powershell
bcdedit /set testsigning on
shutdown /r /t 0
# Secure Boot and Core isolation → Memory integrity must both be off.

cd driver
msbuild StreamToSpeaker.sln /p:Configuration=Release /p:Platform=x64
pnputil /add-driver StreamToSpeaker.inf /install

cd ..\service
cargo build --release
.\target\release\stream-to-speaker.exe
```

`pnputil /add-driver` only stages an upgrade, and the driver's control device
keeps the loaded image in memory until Windows restarts, so a new driver binary
only runs after a reboot (disabling and re-enabling the device is not enough).
The installer asks for a restart when the driver Windows has loaded is not the
one it just installed (it compares the loaded image, not the file on disk). The
service log line
`StreamToSpeaker driver opened (proto=1 build=N ...)` confirms which build is
live — `N` bumps on every shipped binary.

### Building the installer

```powershell
.\installer\build-installer.ps1                          # driver + service + installer
.\installer\build-installer.ps1 -SkipDriver              # re-package only
.\installer\build-installer.ps1 -Version 0.1.0-rc.1
```

Output: `installer\out\StreamToSpeakerSetup-<version>.exe`. Needs Inno Setup
6.3 or later. The person chooses the install folder: `C:\Program
Files\Stream To Speaker` by default, on the folder page or with `/DIR=`; an
update goes to the folder the app is in, without the folder page (Inno
Setup's `UsePreviousAppDir`). The uninstaller lives in that folder too. Every
step finds its files by where the app is: Setup's and the uninstaller's
steps run the scripts installed beside the app (only the look for running
copies runs from Setup's own unpacked copy, before any file is in place),
the scripts find the driver and devcon from their own folder, and the app's
Repair runs from the folder its own program is in. Setup:

1. refuses, before changing anything (exit code 7), Windows Server, where the
   driver doesn't run (`/ALLOWSERVER` lets the installer lifecycle test run
   on its Windows Server runners), and a test build on a PC whose Windows
   isn't in test-signing mode, where its driver can't start
   (`/ALLOWTESTBUILD` installs it all the same, for a developer's PC that
   loads test-signed drivers in another way: a kernel debugger, or signature
   enforcement turned off at boot, neither of which Setup can see);
2. once Install is clicked, closes the copies of the app that run from the
   install folder, in any account (a silent install doesn't ask), by
   process; a copy started from anywhere else is left alone
   (`scripts\Find-RunningCopies.ps1`). Afterwards Setup starts the app only
   as the person who uses it, never with administrator rights. It can do
   that when it asked for those rights itself: started the usual way, it
   shows the Windows prompt (an administrator's password there is fine) and
   keeps its first copy, which has no such rights, to start programs as
   that person. Started with administrator rights ("Run as administrator",
   an elevated prompt, a deployment tool) or as SYSTEM, it starts nothing,
   and its last page says to start the app from the Start menu and why.
   Until then no copy runs, and Windows' default output is the one it used
   before;
3. runs `scripts\Install-Driver.ps1`, which installs the driver package and
   reports what happened: an update whose driver is already installed leaves
   the device, its sound output and Windows' audio services alone; a new
   driver goes into the driver store first and then onto the existing device,
   updated in place, so its sound output and Windows' choice of output should
   stay (not yet confirmed on real hardware); the device is created with
   `devcon install` only when there is none; an output that still has an
   early build's cached settings is rebuilt, and so is a working device when
   Windows has no Stream To Speaker output at all although its two sound
   services run (a new device first, the old one removed only once the new
   one works; the new output gets the old one's default-output roles). While
   those services are stopped no output can appear, so a missing output is
   no reason to rebuild then: the step does only what is due otherwise (the
   first device, another driver) and reports that the sound output is
   missing (exit code 20), or that a restart is due (3010). After an update or a
   rebuild that failed, it reads the earlier device back before it reports
   that the device was kept, and removes a device it made itself. With more
   than one device, the one Windows plays to stays. Earlier driver packages,
   and the test certificates only they needed, go once the new driver runs;
   when that takes a restart, they go the next time Setup runs, or at
   uninstall. The decisions
   are plain functions in `scripts\InstallerFunctions.ps1`, tested by
   `scripts\tests\*.Tests.ps1` (Windows PowerShell). The same script repairs
   an installed copy on its own, elevated, from the install folder:
   `powershell -NoProfile -ExecutionPolicy Bypass -File "C:\Program Files\Stream To Speaker\scripts\Install-Driver.ps1"`;
   its last line is `driver-step-result: <result> restart=0|1 ...` and its
   exit code 0 (working), 3010 (working after a restart) or 20-25 (see the
   script). With `-Reinstall` it installs the driver on the device again
   although the device has this one already (the device restarts in place,
   keeps its sound output, and gets back any default-output role Windows
   moved elsewhere meanwhile, as after an update). While the app is running,
   the speaker goes quiet for a moment and sound may play on this PC until
   the app reconnects. Setup offers the same on an update as the task
   "Install the sound driver again", never ticked by itself (`/MERGETASKS=reinstalldriver`
   in a silent run; a later silent run that doesn't name it doesn't do it
   again), and so does the app, at the end of *Can't hear it?* (it runs this
   script through `stream-to-speaker.exe --reinstall-driver <run id>`, with
   administrator approval);
4. adds two inbound Windows Firewall rules for the app
   (`scripts\Set-FirewallRule.ps1`): one for private and work networks,
   from any address (a speaker or Music Assistant can be on another subnet
   of the same home or office), and one for networks Windows treats as
   public, from addresses on this PC's own subnets only (`LocalSubnet`), so
   that a speaker in the same hotel room plays. Everyone else on those
   subnets can reach the app too; which of them gets the sound this PC
   plays is the app's *Let any device on this network listen* setting: with
   it off, only the speaker the sound goes to (and the devices the person
   allows). Windows' own question about the app, answered at home, leaves
   Block rules for public networks, and a Block rule wins over every Allow
   rule: Setup removes those (enabled inbound Block rules for the program,
   one for TCP and one for UDP, for any port and address, in no group) and
   leaves a Block rule made by hand;
5. writes "start at sign-in" for the account that ran Setup, not the
   administrator who approved it;
6. when the person chose another folder than the earlier install's, takes
   over its uninstall entry, shortcuts and start-at-sign-in entries and
   removes from that folder, by name, only the files releases put there and
   the logs of the app's Repair and of installing the driver again (nothing
   in it is run; nothing is deleted through a link or junction); the folder
   goes when it is empty (`scripts\Remove-EarlierInstall.ps1`). A new folder
   inside the earlier one keeps everything in it.

Before it runs an installed script, Setup computes SHA-256 for each file it
installs under `scripts\` and `driver\` and compares it with the packaged
file. Setup writes the hashes and relative paths together to the 64-bit
registry value `HKLM\SOFTWARE\StreamToSpeaker\Setup\FileHashes`, which
requires administrator rights to change. Each update replaces the whole
record. The paths work in any install folder. A build that omits the test
certificate ignores any loose certificate beside the driver. If a local
build omits the catalog named in the INF, its driver step returns 20 before
it submits the package to Windows.

After administrator approval, Repair and *Install the sound driver again*
read the record and hash every named file through an open handle that shares
read access only. They keep the handles until the tools finish. A missing
file, a different hash or a file they cannot lock stops the helper with exit
code 28. Its run log names the affected files. With no record it exits with
29. Both results direct the person to run Setup.

The uninstaller checks each cleanup script, its shared functions and the
driver files that step uses. It skips a step it cannot verify and finishes
the other steps. Its log and final message name the skipped work and explain
how to finish it with the current Setup. If the certificate file is absent,
certificate cleanup uses the thumbprints already recorded in HKLM. An older
installation without file hashes follows its usual cleanup. Uninstall removes
the hash record along with Setup's other records.

Files of the person's in the folder they chose stay theirs. Setup writes its
documents (README.md and the licence files) only where no file of theirs has
the name: at the first install in a folder, a file of one of those names that
is there already is the person's, Setup leaves it as it is and records its
name (`HKLM\SOFTWARE\StreamToSpeaker\Setup`, value `PersonsFiles`), and
updates leave it alone too. Uninstall removes only what Setup wrote and, by
name, what the app's own tools wrote (`logs\install.log`,
`logs\repair-output-<run>.log`, `logs\reinstall-driver-<run>.log`); the
`logs` folder goes only when that leaves it empty.

The Start-menu entry is always made and carries the AppUserModelID
`StreamToSpeaker.App`, which the app must use too when it shows Windows
notifications. Setup's last page says what happened and what to do. Exit
codes besides Inno Setup's own: 20 when Setup couldn't finish setting up the
sound driver, 3010 for a silent install that needs a restart (a silent
install never restarts the PC). The scripts log to `logs\install.log` in the
install directory, not to `%LOCALAPPDATA%`. That file names the Windows
account and the PC, so a report should carry the output of
`scripts\Diagnose.ps1` instead: a report of the driver, the device, the sound
output and the firewall, with names and addresses replaced (it asks, first
and last, to be read through before it is posted); Setup's last page gives
that command when Windows refused the driver. `scripts\Reset-Install.ps1`
clears the driver for a fresh start. Uninstall
closes the app, moves Windows off the app's sound output where the PC has
another output that works, and removes the device, the driver packages, the
test certificates a test-signed build made Windows trust (`LocalMachine\Root`
and `TrustedPublisher`), the firewall rules for the app and the
start-at-sign-in entries of signed-in accounts; its last message names what it
could not remove. Windows' cached entry for a sound output whose device is
gone is deleted where Windows allows it; Windows can refuse, and an entry that
stays does nothing (a new device gets an entry of its own). Run interactively,
the uninstall asks for a restart when the driver was running, or when Windows
removes the device only at the restart (after an update that itself waits for
one); until then the device's sound output stays in Windows' list. The
uninstall leaves each person's own folders, so a reinstall keeps their
speakers and pairings:
`%APPDATA%\StreamToSpeaker` (`config.json`, the settings, and `config.json.bak`,
a second copy the app reads if the first is damaged) and
`%LOCALAPPDATA%\StreamToSpeaker` (the log, `startup.txt`, and
`window-state.ron`, which keeps the window's open sections and zoom). Earlier
versions kept the window's state in `%APPDATA%\Stream To Speaker\data`; the
window moves it on its first start and removes that folder once it is empty.
Files the app sets aside in the settings folder, `config.json.corrupt-<time>` (a
file it couldn't use, kept as it was) and `config.json.before-reset-<time>` (the
file as it was before settings it couldn't read were reset; at most three), hold
whatever settings, pairings and passwords that file held, and can be deleted once
they aren't needed.

### Endpoint named "Internal AUX Jack — Stream To Speaker"

Windows caches an endpoint's display name in the registry on first enrolment
and keeps it across reinstalls, so upgrades over an older install show the
stale name. The installer replaces a name Windows made up ("Speakers (Stream To
Speaker)", "Internal AUX Jack") and keeps one the person chose;
`scripts\Rename-Endpoint.ps1`, run elevated, names the output by hand (`-Name`
sets a custom one).

## Modes

| Flag | Behaviour |
|---|---|
| *(none)* | GUI window + tray. Closing the window minimises to tray. |
| `--no-tray` | GUI only. Closing the window exits. |
| `--headless` | No GUI; the last place, `--player`, or (in a terminal) a prompt. For service installs and SSH; `--web-link` prints the web UI's link. |
| `--web` | Adds the web UI and HTTP/JSON API, behind a secret link ([HTTP API](#http-api)). Combines with any mode; with `--headless` the link is printed once at start, to a console that a service may not have. |
| `--web-link` | Prints the web UI's link and exits (making its key if there is none yet). Run it as the account the app runs under, with the app's `--port` and `--advertise-ip`. |

`/stream.raw` is always served — the speaker pulls from it: to this PC, and to
other devices while streaming is enabled (with privacy mode on, only to the
speaker being played on and its Sonos group). The API is available with either control switch in Settings,
or with `--web` ([HTTP API](#http-api)).

## Speaker selection

The GUI and tray lists update as discovery runs. `--player` names a
speaker of any kind. The app starts anyway and decides once discovery has
had its first look (the first UPnP sweep is published, or 5 s; a speaker
added by address is taken at once), then from whatever is listed when
something first matches, unless someone picks another first. An address
(with or without a port) matches addresses only. A name: the full name
(any letter case), a hidden speaker too; else part of the name of a
speaker the list shows; else part of a room inside a Sonos group; else
part of the device's own description name (such as "Sonos One"). Among
several: shown before hidden, a speaker's UPnP entry before its AirPlay
one, then a speaker used before, then list order. A partial or shared match is logged with what was taken. If
connecting fails, the window says so; it is tried again when it comes back
to the list. `--list-speakers` searches, prints every way to reach each
speaker, including hidden speakers, and exits. At startup the engine
restores the last place. Without `--player`, a headless run in a terminal
also offers a numbered prompt when there is something to choose from
(`r` searches again). The speaker used last time comes first when listed.
Enter takes it. After 15 s without an answer to that offer, the place stays
as it was. When API access is on, switch with
`POST /api/select` with `{"id": "<udn-or-ip>"}` and the API key
([HTTP API](#http-api)). Discovery re-runs every `--ssdp-interval` minutes.

### Sonos groups

Discovery queries the Sonos `ZoneGroupTopology` service (`GetZoneGroupState`,
answered by any player) and folds the zone-group state into the list
(`sonos.rs`): bonded invisible units (stereo-pair slaves, Subs, surrounds —
`Invisible="1"` members and `Satellite` children), BRIDGE/BOOST units
(`IsZoneBridge="1"`), and grouped non-coordinator members are hidden, and
each group appears as its coordinator, named "Living Room + Kitchen" (or
"+ N" beyond two). One topology, from the first of up to three players on
this PC's networks that answers, says which units might be hidden, but a unit is hidden only on its own word:
each unit it would hide is first asked for its own topology, at its own
address, so a device answering discovery can't make other speakers
disappear. A unit that answers when asked is named from its own answer;
the other rows keep the first topology's labels. A unit that can't be
asked keeps its answer from an earlier scan, or stays listed. Members are
hidden because `SetAVTransportURI` *is* Sonos's group-membership mechanism —
`x-rincon:<coordinator-UUID>` joins a zone to a group, so pointing a
member at a normal stream URI changes its membership instead of coexisting
with it (SoCo hard-errors client-side on any transport call to a
non-coordinator for the same reason). `--player`
also matches group member names. Selecting a speaker re-checks topology from
the device itself and redirects to its current coordinator (for a speaker
discovery found, only one on this PC's networks), so a list stale by up to
one discovery interval can't break a group. Group sessions route
volume through `GroupRenderingControl` on the coordinator —
`SetGroupVolume`/`SetGroupMute` scale every member proportionally like the
Sonos app's group slider, and error 701 anywhere else — and subscribe GENA
to its flat `GroupVolume`/`GroupMute` events instead of `RenderingControl`'s
`LastChange`. Both ZoneGroupState shapes are handled (S2 wraps
`<ZoneGroups>` in `<ZoneGroupState>`; pre-10.1 S1 doesn't), and the SOAP
client de-chunks response bodies — Sonos chunks HTTP/1.1 responses, which
small replies survive by accident but a multi-KB `GetZoneGroupState` does
not.

## Latency control

End-to-end latency is `Windows engine + driver buffer + network + speaker
prebuffer`. The first three are O(1) ms; the speaker's prebuffer dominates.
Sonos prebuffers ~150-200 ms and drifts against the host clock.

The GUI and web UI expose:

- **−25 / −100 ms** — drain over ~0.5-2 s, dropping sub-millisecond amounts
  per packet, below the audibility floor.
- **+25 / +100 ms** — pad with duplicated frames, if you overshot.
- **Resync** — stop and restart the session: one brief glitch, minimal
  prebuffer afterwards.

```bash
KEY=...   # the web UI link's key: see HTTP API, below
curl -X POST -H "Authorization: Bearer $KEY" "http://localhost:5901/api/latency/adjust?ms=100"   # trim 100 ms
curl -X POST -H "Authorization: Bearer $KEY" "http://localhost:5901/api/latency/adjust?ms=-25"   # pad 25 ms
curl -X POST -H "Authorization: Bearer $KEY" "http://localhost:5901/api/resync"
```

For *ongoing* drift (typically ±10-100 ppm), set `--rate-fudge-ppm` once at
startup: positive duplicates a frame every `1 000 000 / N` frames (speaker
crystal faster than the host), negative drops one. Start at 0 and tune until
the speaker's buffer level holds steady.

### AirPlay buffer

AirPlay delay is dominated by a buffer the *sender* asks for: each sync
packet tells the speaker "the frame written N samples ago is playing now",
so N is the receiver's buffer depth and most of the audible delay. iTunes
uses 2 s (88200 samples). **Advanced → AirPlay buffer (latency)** sets N in
milliseconds (`airplay_latency_ms` in config.json; default 2000, range
20–3000):

- The receiver's own `Audio-Latency` (stated on SETUP and/or RECORD) is a
  floor: the anchor is `max(configured, advertised)`, so a speaker that
  reports its minimum is never driven below it, and a big-DSP AVR asking
  for more than 2 s still gets it.
- AirPlay 2: the value drives the realtime stream's declared
  `latencyMin/Max` and its sync anchor. Below 1000 ms the buffered stream
  (which holds 1–2 s regardless) is skipped in favour of realtime.
- Realistic floors: a recent Apple TV accepts very small values on a good
  network; AirPort Express and most AirPlay speakers need ~100–350 ms. Any
  Wi-Fi hiccup longer than the buffer is a dropout, so lower it until
  playback stutters, then back off. Applies on the next connect.

### Tuning notes

- `--silence-pace-ms` is wall-clock ms between silence packets while the
  audio engine is paused. Default 10 = real-time; higher under-produces,
  draining the speaker's prebuffer between tracks so post-pause latency is
  smaller. Useful range 12-25; above 30 risks underrun.
- `--latency-adjust-step-frames` caps frames added or dropped per packet
  while adjusting. Default 4 (≈0.09 ms per packet); higher is snappier at the
  cost of audible clicks.
- Silence injection (default on) replaces silent packets with ~|4|-peak white
  noise after 500 ms so the speaker doesn't treat the stream as dead.

## Update check

`src/update_check.rs`. Once a day (first ~20 s after launch, never on the
startup path) the app GETs
`https://api.github.com/repos/Mihonarium/StreamToSpeaker/releases/latest` over
WinHTTP — the OS HTTPS stack, so the system certificate store and proxy
apply and no TLS library is bundled. The request carries only a
`User-Agent` with the app version. If the release tag is newer (strict
semver) a banner offers the release page; nothing is downloaded or installed
automatically. "Skip this version" / "Later" and the on/off switch
(`check_for_updates`, Advanced) persist in `config.json`.

The version compared is the **release tag**, baked in by CI as
`STS_RELEASE_VERSION` on `v*` tag builds (`release_version()` /
`display_version()` in `lib.rs`) — not `CARGO_PKG_VERSION`: the crate
version tracks the release tag (a release bumps it, and CI stamps the tag
into it on tag builds), but only a tag build is a release. A build without
it is a dev build: the label shows the crate version and update checks are
off.

## HTTP API

In Settings, turn on **Let scripts and home automation control this app**
and choose **Copy key**. Send the key in the HTTP authorization header.
**Make a new key** immediately retires the previous scripts key.

**Control from your phone** in Settings, or `--web` at launch, enables the
status page and JSON API using a phone link, `http://<host>:5901/r/<key>/`.
Scan the QR code or choose **Copy link**. A `--headless --web` run prints
the link to standard output once at startup. For a service, run
`stream-to-speaker.exe --web-link` under its Windows account with the same
`--port` and `--advertise-ip` options. **Make a new link** immediately
retires the previous phone link. The phone link and scripts key rotate
independently. Both credentials use 32 random hex digits and are sealed
with DPAPI in the account's `config.json`. Anyone holding an enabled
credential can control the app on this network.

| Endpoint | Method | Effect | Available with |
|---|---|---|---|
| `/stream.raw` | GET | Raw PCM the speaker pulls. | yes |
| `/r/<key>/` | GET | The status page (its script: `/r/<key>/app.js`). | phone control or `--web` |
| `/api/speakers` | GET | Discovered speakers. | scripts, phone control or `--web` |
| `/api/select` | POST | `{"id": "<udn-or-ip>"}` with `Content-Type: application/json` — switch speaker. | scripts, phone control or `--web` |
| `/api/resync` | POST | Restart the session. | scripts, phone control or `--web` |
| `/api/latency/adjust?ms=N` | POST | `N>0` drains, `N<0` pads. | scripts, phone control or `--web` |
| `/healthz` | GET | Returns `ok`. | yes |

With phone and script access both off, API routes return `404` before checking
a key. With either on, send an enabled scripts or phone key in the
`Authorization: Bearer <key>` header. An incorrect or missing key returns
`401` with a JSON `error`.

```bash
KEY=...   # Copy key in Settings, or the 32 hex digits after /r/ in the phone link
curl -H "Authorization: Bearer $KEY" http://localhost:5901/api/speakers
curl -X POST -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \
     -d '{"id":"uuid:RINCON_..."}' http://localhost:5901/api/select
```

With phone control off the page returns `404`. With it on,
`/`, `/app.js` and a link with a wrong key answer `401` with a page saying where to find the link. Pages under `/r/` are sent
with `Referrer-Policy: no-referrer` and `Cache-Control: no-store`, and the key
is replaced by `<key>` wherever a request path is logged.

Requests must also name this machine in `Host` (`localhost`, its computer
name, one of its IP addresses, or `--advertise-ip`), and the `POST` routes
refuse requests a browser marks as coming from another site (`Origin` /
`Sec-Fetch-Site`), even with the key, so a web page can't drive the API or
read the stream through DNS rebinding.

`/stream.raw` and the speakers' event callbacks take no key: speakers can't
send one. The stream follows the streaming switch and privacy mode instead.

## Continuous integration

`build.yml` builds driver + service + installer on every push, PR and tag.
Pushes to `main` also produce an installer bundling the Microsoft-signed
driver whenever one matches the current driver source.

A `v*` tag runs the release chain — build → sign the service binary → package
→ sign the installer — publishing signed binaries with checksums and, on
public repos, build-provenance attestations. Two approval clicks, both in the
signing repository.

`driver-submission.yml`, `driver-attest.yml` and `driver-attested.yml` handle
the driver's Microsoft attestation round-trip:
[docs/driver-signing.md](docs/driver-signing.md).

`installer-lifecycle.yml` installs, repairs, updates and uninstalls the built
installer on a hosted Windows machine, upgrades from earlier releases, and
checks what each step leaves behind; it also removes and disables the
device and has the app's own Repair restore it. `build.yml` calls it on pull
requests that touch the installer, its scripts or Repair, and it can be
started by hand against an earlier build's artifacts. What it cannot see (the name of the sound output, what
happens after a restart) is covered by the scripts' own tests in
`scripts\tests`.

The WDK install and Rust dependencies are cached; a cold build is ~15-20 min,
warm ~5.

## Layout

```
StreamToSpeaker/
├── include/stream_to_speaker_ioctl.h   shared driver↔service ABI
├── driver/                             C++ kernel driver (PortCls / WaveRT)
├── installer/                          Inno Setup script + build-installer.ps1
├── scripts/                            the installer's driver, firewall and uninstall steps; Diagnose
├── docs/                               signing pipeline, specs, plans
└── service/src/
    ├── main.rs          CLI parsing, mode dispatch
    ├── app.rs           central Arc<App> state + actions
    ├── audio_loop.rs    audio loop; silence while Windows plays nothing
    ├── audio_source.rs  source abstraction
    ├── ioctl_source.rs  driver IOCTL consumer (audio + events)
    ├── wasapi_source.rs loopback fallback · sine_source.rs  test tone
    ├── shell/           eframe/egui windows · tray.rs  tray icon + menu
    ├── picker.rs        terminal picker (--headless)
    ├── http_server.rs   /stream.raw + /api/*
    ├── ssdp.rs          discovery · upnp.rs  SOAP + DIDL · gena.rs  events
    ├── airplay/         RAOP + AirPlay 2: pairing, crypto, RTSP, PTP, AAC
    ├── volume_sync.rs   bidirectional volume bridge
    ├── silence.rs       silence detection + noise floor
    ├── now_playing.rs   track metadata · endpoint_name.rs  endpoint rename
    ├── user_config.rs   persisted preferences · qpc.rs  high-res clock
    └── lib.rs           library surface for tests
```

## Formats

UPnP: 16-bit PCM, 44.1 kHz, stereo, which the speaker fetches from this PC
over HTTP as one endless stream (it declares a length of 4,294,967,294
bytes). How the stream is labelled depends on the speaker
(`service/src/stream_profile.rs`):

- A Sonos (IKEA SYMFONISK included) gets a WAV stream, a 44-byte RIFF/WAVE
  header and then little-endian samples, served as `audio/vnd.wave;codec=1`
  at `/stream.raw` and announced as `audio/wav` in its DIDL-Lite metadata.
  This is the original stream, and a Sonos is never offered another.
- Any other renderer is offered the original stream too, or first the
  profile it played last time. Only if it refuses the original stream is it
  asked which types it plays (ConnectionManager `GetProtocolInfo`), and
  offered those, then the rest: the same WAV as `audio/wav`, `audio/x-wav`
  or `audio/wave` (at `/wav/stream.wav`, `/x-wav/stream.wav`,
  `/wave/stream.wav`), or raw big-endian samples without a header as
  `audio/L16;rate=44100;channels=2` (RFC 2586, at `/l16/stream.raw`). Three
  offers at most; the one it takes is remembered for the next connect.
  Except on the original stream, a HEAD or GET of the stream answers with
  the type its metadata names.

AirPlay: ALAC for RAOP. AirPlay 2: AAC-LC for the buffered stream, encoded by
Windows' own Media Foundation encoder; the realtime stream is ALAC (PCM for
HomePods that accept it). Without that encoder the realtime stream is used.
Windows N editions have no Media Foundation unless the Media Feature Pack is
installed, so there AirPlay 2 speakers get the realtime stream.
