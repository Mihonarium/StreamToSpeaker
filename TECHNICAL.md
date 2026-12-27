# Stream To Speaker — technical documentation

How it works and how to build it. Install and use: [README](README.md).
Flags: [README](README.md#command-line). Driver signing pipeline:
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
# Only on a PC that has no Stream To Speaker output device yet: create it
# (devcon.exe comes with the WDK). Run this once: each run adds a device.
devcon install StreamToSpeaker.inf Root\StreamToSpeaker
# On a PC that has the device, put the new driver on it:
pnputil /add-driver StreamToSpeaker.inf /install

cd ..\service
cargo build --release
.\target\release\stream-to-speaker.exe
```

`devcon install` creates the device, and with it the Stream To Speaker output
device in Windows; `pnputil` alone creates none. Each run of `devcon install`
adds a device: after a second run Windows shows two Stream To Speaker output
devices, and only one of them plays.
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
   the device, its output device and Windows' audio services alone; a new
   driver goes into the driver store first and then onto the existing device,
   updated in place, so its output device and Windows' choice of output should
   stay (not yet confirmed on real hardware); the device is created with
   `devcon install` only when there is none; an output device that still has an
   early build's cached settings is rebuilt, and so is a working device when
   Windows has no Stream To Speaker output device at all although its two sound
   services run (a new device first, the old one removed only once the new
   one works; the new output device gets the old one's default-output roles). While
   those services are stopped no output can appear, so a missing output device is
   no reason to rebuild then: the step does only what is due otherwise (the
   first device, another driver) and reports that the output device is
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
   script). With `-Reinstall` it reinstalls the driver on the device
   although the device has this one already (the device restarts in place,
   keeps its output device, and gets back any default-output role Windows
   moved elsewhere meanwhile, as after an update). While the app is running,
   the speaker goes quiet for a moment and sound may play on this PC until
   the app reconnects. Setup offers the same on an update as the task
   "Reinstall the sound driver", never ticked by itself (`/MERGETASKS=reinstalldriver`
   in a silent run; a later silent run that doesn't name it doesn't do it
   again). In the app, *Can't hear it?* offers a reinstall if Windows didn't
   switch the output device, if the app can't get this PC's sound, or if all
   playback checks passed and the speaker is still silent. It runs this script
   through `stream-to-speaker.exe --reinstall-driver <run id>` with administrator
   approval.
4. adds two inbound Windows Firewall rules for the app
   (`scripts\Set-FirewallRule.ps1`): one for private and work networks,
   from any address (a speaker or Music Assistant can be on another subnet
   of the same home or office), and one for networks Windows treats as
   public, from addresses on this PC's own subnets only (`LocalSubnet`), so
   that a speaker in the same hotel room plays. Everyone else on those
   subnets can reach the app too. The
   *When a device you didn’t pick plays the stream* setting controls
   how the app handles other devices during a speaker session. Windows' own question
   about the app, answered at home, leaves
   Block rules for public networks, and a Block rule wins over every Allow
   rule: Setup removes those (enabled inbound Block rules for the program,
   one for TCP and one for UDP, for any port and address, in no group) and
   leaves a Block rule made by hand;
5. writes "start at sign-in" for the account that ran Setup, not the
   administrator who approved it;
6. when the person chose another folder than the earlier install's, takes
   over its uninstall entry, shortcuts and start-at-sign-in entries and
   removes from that folder, by name, only the files releases put there and
   the logs of the app's Repair and of reinstalling the driver (nothing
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

After administrator approval, Repair and *Reinstall the sound driver*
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
name, what the app's own tools wrote (`logs\install.log`, `logs\setup-problem.txt`,
`logs\repair-output-<run>.log`, `logs\reinstall-driver-<run>.log`); the
`logs` folder goes only when that leaves it empty.

The Start-menu entry is always made and carries the AppUserModelID
`StreamToSpeaker.App`, which the app must use too when it shows Windows
notifications. Setup's last page says what happened and what to do. Exit
codes besides Inno Setup's own: 20 when Setup couldn't finish setting up the
sound driver, 3010 for a silent install that needs a restart (a silent
install never restarts the PC). The scripts log to `logs\install.log` in the
install directory, not to `%LOCALAPPDATA%`. That log names the Windows
account and the PC. When the driver step returns a failure, Setup tries to save
`logs\setup-problem.txt` with the Setup version, time, Windows build and driver outcome. It records the
build and restart flags, and includes the device action, problem code, previous
driver status and driver tool exit code when available. This works in silent installs.
When Setup can open programs as the signed-in user, the finished page offers the saved report and a new GitHub issue.
For a separate report, `scripts\Diagnose.ps1` prints the status of the sound driver,
the sound device, the Stream To Speaker output device and the firewall, with names
and addresses replaced. Read it before sharing. `scripts\Reset-Install.ps1`
clears the driver for a fresh start. Uninstall
closes the app, moves Windows off the Stream To Speaker output device where the PC has
another output that works, and removes the device, the driver packages, the
test certificates a test-signed build made Windows trust (`LocalMachine\Root`
and `TrustedPublisher`), the firewall rules for the app and the
start-at-sign-in entries of signed-in accounts; its last message names what it
could not remove. Windows' cached entry for an output device whose Device Manager entry is
gone is deleted where Windows allows it; Windows can refuse, and an entry that
stays does nothing (a new device gets an entry of its own). Run interactively,
the uninstall asks for a restart when the driver was running, or when Windows
removes the device only at the restart (after an update that itself waits for
one); until then the Stream To Speaker output device stays in Windows' list. The
uninstall leaves each person's own folders, so a reinstall keeps their
speakers and pairings:
`%APPDATA%\StreamToSpeaker` (`config.json`, the settings, and `config.json.bak`,
a second copy the app reads if the first is damaged) and
`%LOCALAPPDATA%\StreamToSpeaker` (the log and `startup.txt`).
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
`scripts\Rename-Endpoint.ps1`, run elevated, names the Stream To Speaker output device by hand (`-Name`
sets a custom one). While the app runs, it names the output device after the speaker
it plays on ("Kitchen (Stream To Speaker)"), and quitting names it "Stream To
Speaker (not running)" (`endpoint_name.rs`).

## Modes

| Flag | Behaviour |
|---|---|
| *(none)* | The window and the icon in the system tray on the taskbar (the panel opens from the icon). Started by the sign-in entry (`--startup`), only the icon. Closing the window leaves the app running; Quit, in Settings or the icon's menu, ends it. |
| `--no-tray` | No icon in the system tray: the window opens at start, and closing it quits. |
| `--headless` | No window and no icon; the last place, `--player`, or (in a terminal) a prompt. For service installs and SSH; `--web-link` prints the phone page's link. |
| `--web` | Turns on *Control from your phone* for this run and opens access through the phone link ([HTTP API](#http-api)). Combines with any mode; with `--headless` the link is printed once at start, to a console that a service may not have. |
| `--web-link` | Prints the phone page's link and exits (making its key if there is none yet). Run it as the account the app runs under, with the app's `--port` and `--advertise-ip`. |

A remote fetch of any stream profile needs streaming enabled and a live
speaker grant, including the setup handshake. This PC can always fetch.
The gate checks explicitly blocked addresses before the speaker’s addresses,
group rooms and per-speaker permissions. A report on the playing room’s own
Sonos subscription adds member addresses to its grant for the session.
Following a new coordinator carries those addresses and the original speaker’s
revocable permissions forward. A group change
never prunes open streams.

For other devices, *Let it play and tell me* admits the fetch and offers
Stop and Allow. *Always let it play* admits it silently. *Always block it*
returns 403 and offers Allow. Stop saves the address for all speakers and
prunes open streams immediately. The same gate checks new and open streams.
The scripts API is available with *Let scripts and home automation control this app*
in Settings ([HTTP API](#http-api)).

The desktop windows combine the saved keyboard zoom with Windows’ text size and
display scaling. Window placement uses that combined scale to fit the monitor’s
work area. When a Windows contrast theme is active, the app reads its colours
with `GetSysColor`, including the colours for links, buttons and the system tray icon.

## Speaker selection

The panel and welcome lists keep their order during a press or while the
pointer is moving over them. After a one-second rest they show the latest
discovery results. A row that moves under the pointer waits for more than
three points of movement before accepting a click. The system tray menu
includes each listed speaker and its current status. Unavailable speakers are
disabled.

`--player` names a speaker of any kind. The app starts anyway and decides
after the first speaker search (the first UPnP sweep is published, or 5 s; a speaker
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
restores the last place. On the first start after a 0.1.x update, a saved
speaker starts as the place only if reconnect at launch was on and This PC
wasn't selected. The speaker stays available in the list.
Without `--player`, a headless run in a terminal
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

## Delay

End-to-end delay is `Windows engine + driver buffer + network + speaker
buffer`. The first three are O(1) ms; the speaker's buffer dominates. Sonos
prebuffers ~150-200 ms and drifts against the host clock; AirPlay delay is
mostly a buffer the *sender* asks for (each sync packet tells the speaker
"the frame written N samples ago is playing now").

The panel shows the engine’s delay for each way, including the receiver’s own delay. It says *about* until a listener measures that speaker and way.
*Sound lags the video?* **Less delay** takes off 25 or 100 ms.
*Sound cutting out?* **More delay** adds 25 or 100 ms. A speaker's page also takes an exact value, and
Settings has keyboard shortcuts. What was removed or added is kept for each
speaker, more exactly for each way of reaching it (a Sonos played over
AirPlay has its own), and applies every time it plays (`service/src/delay/`).
The panel names the native UPnP connection **Sonos**, the maker’s name, or **UPnP**
when the maker is unknown. How a delay change applies depends on the connection.

| Speaker and way | Delay before adjustments | Range for a new setting | A change applies |
|---|---|---|---|
| Sonos and other UPnP speakers | 200 ms (the speaker's prebuffer, ~150-200 ms) | up to 200 ms removed, 1000 ms added | while it plays: the stream drops or repeats single frames, a few per packet, without a gap (choose *At once* in Advanced settings for a short skip) |
| **AirPlay · Real time** | 300 ms before applying the receiver’s floor | 20–999 ms, subject to the receiver’s floor | by connecting again |
| AirPlay speaker or HomePod, **AirPlay · Buffered** | 2000 ms | 1000–3000 ms on the general realtime stream, subject to the receiver’s floor | by connecting again on realtime, fixed at 2 s on the AirPlay 2 buffered stream |
| HomePod on **AirPlay · Real time**, or a HomePod stereo pair | 200 ms | the HomePod’s floor to 2000 ms | by connecting again |
| Sendspin speaker | what it reports (500 ms until it does); a stream that runs keeps its delay when the speaker then reports less, until the speaker connects again | up to 2000 ms added | by connecting again |
| Music Assistant | set in Music Assistant | — | — |

Over AirPlay:

With fresh settings, the following figures give the sync depth sent and the delay shown, in milliseconds, when the receiver’s floor fits the target.

| Receiver on a realtime stream | Starting way | Sync depth sent | Delay shown |
|---|---|---:|---:|
| HomePod or HomePod stereo pair, pinned profile | AirPlay · Real time | 200 | 200 |
| Apple TV, AirPort Express or other Apple receiver | AirPlay · Buffered | 1750 | 2000 |
| shairport-sync, AirPlay 1 only | AirPlay · Real time | 50 | 300 |
| shairport-sync announcing AirPlay 2 | AirPlay · Buffered | 1750 | 2000 |
| Sonos over AirPlay, other makers’ AirPlay 1 or 2 speakers, or unknown receiver | AirPlay · Buffered | 2000 | 2000 |
| Other maker’s AirPlay 1 speaker reporting 50 ms of latency | AirPlay · Buffered | 1950 | 2000 |

- A RAOP `Audio-Latency` report sets a floor on the displayed delay and replaces
  the family offset, even when the report is zero.
  On a general realtime stream with a 250 ms offset, an older setting of 300 ms
  sends 300 ms and shows 550 ms. A saved heard-delay target of 300 ms sends
  50 ms and shows 300 ms.
- On AirPlay 2, **AirPlay · Real time** uses the realtime stream. **AirPlay · Buffered** uses
  the buffered stream where available. An Apple TV with fresh settings or
  AirPlay 1 support plays **AirPlay · Buffered** over realtime at the same delay.
  A speaker that refused buffered SETUP, or every anchor while its clock
  reached this PC, also uses realtime from the next connection for a week
  or until its firmware changes. *Never use AirPlay 2’s buffered stream*
  in Advanced settings (`prefer_realtime_airplay`) keeps every AirPlay 2
  speaker on the realtime stream.
- Apple TVs and HomePods that offer AirPlay 2 are tried over AirPlay 2
  first, with AirPlay 1 after an error; other speakers that offer both get
  AirPlay 1 first.
- On **AirPlay · Real time**, a Sonos using AirPlay 1 has a provisional 200 ms floor
  until it reports a positive latency. A pinned HomePod uses its reported
  render time plus 50 ms, or an estimate of 120 ms for a mini and 135 ms
  for other HomePods. A pair uses the larger member floor.
  Any Wi-Fi hiccup longer than the buffer is a dropout.

Scripts change a speaker's delay with `POST /api/delay`: `{"remove_ms": N}`
or `{"add_ms": N}` as the panel's buttons do, `{"delay_ms": N}` to set the
delay itself, `{"use_default": true}` for the speaker's default delay. The older
`POST /api/latency/adjust?ms=N` ([HTTP API](#http-api)) changes the playing
speaker's: a positive `N` removes that much, a negative one adds it, within
the speaker's range.

```bash
API=...   # the API address in Settings, such as http://192.168.1.23:5901/api
KEY=...   # Copy key in Settings
curl -X POST -H "Authorization: Bearer $KEY" "$API/latency/adjust?ms=100"   # remove 100 ms
curl -X POST -H "Authorization: Bearer $KEY" "$API/latency/adjust?ms=-25"   # add 25 ms
curl -X POST -H "Authorization: Bearer $KEY" "$API/resync"                  # reconnect
```

### Settings from earlier versions

Earlier versions had one AirPlay buffer for every AirPlay speaker
(`airplay_latency_ms`, default 2000), a HomePod delay
(`airplay_homepod_latency_ms`, default 200), and a switch that sent single
HomePods the buffered stream (`airplay_homepod_buffered`). A speaker keeps
its earlier delay setting if one was changed. Otherwise it starts on the
way and delay shown in the table above. While any of them differs from its default, Advanced settings
lists them under *Kept from an earlier version*, with *Use the
defaults*.

### Tuning notes

Under Settings → *Advanced settings*, the three controls in *Until Stream To
Speaker quits* apply for the current run.

- `--latency-adjust-step-frames` caps frames added or dropped per packet
  while a change applies on a UPnP speaker (*Catch-up step*). Default 4
  (≈0.09 ms per packet); higher is snappier at the cost of audible clicks.
- For *ongoing* drift (typically ±10-100 ppm), `--rate-fudge-ppm` (*Clock
  drift correction*): positive duplicates a frame every `1 000 000 / N` frames
  (speaker crystal faster than the host), negative drops one. Start at 0 and
  tune until the speaker's buffer level holds steady.
- `--silence-pace-ms` is wall-clock ms between silence packets while the
  audio engine is paused (*Silence pacing*). Default 10 = real-time;
  higher under-produces, draining the speaker's prebuffer between tracks so
  the delay after a pause is smaller. Useful range 12-25; above 30 risks
  underrun.
- Silence injection (default on; `--no-silence-injection` turns it off)
  replaces packets of digital silence with ~|4|-peak white noise after
  500 ms so the speaker doesn't treat the stream as dead. Faint sound is
  sent as it is.

## Update check

`src/update_check.rs`. About 20 s after launch (never on the startup path),
then at most once every 24 hours, the app GETs
`https://api.github.com/repos/Mihonarium/StreamToSpeaker/releases/latest` over
WinHTTP — the OS HTTPS stack, so the system certificate store and proxy
apply and no TLS library is bundled. The request carries only a
`User-Agent` with the app version. If the release tag is newer (strict
semver), the panel announces the version. For an in-place update, the panel
says what installation interrupts. *Update now* starts the download and opens
About to show progress. Windows checks Setup's signature. Settings and About
explain when Setup starts and what it interrupts. Setup starts if preparation
takes less than a minute and the app is in the foreground.
Otherwise *Install* starts it when the person is ready. Copies without
in-place installation offer the download page. About also has *Check now*,
*Skip this version* and the
switch *Check for updates once a day* (`check_for_updates`); the skipped
version and the switch persist in `config.json`.

The version compared is the **release tag**, baked in by CI as
`STS_RELEASE_VERSION` on `v*` tag builds (`release_version()` /
`display_version()` in `lib.rs`) — not `CARGO_PKG_VERSION`: the crate
version tracks the release tag (a release bumps it, and CI stamps the tag
into it on tag builds), but only a tag build is a release. A build without
it is a dev build: the label shows the crate version and update checks are
off.

## HTTP API

In Settings, turn on **Let scripts and home automation control this app**.
Settings then shows the **API address** (this PC's address and the port the
app listens on: 5901 unless another program had that port) and has
**Copy key**. Send the key in the HTTP authorization header.
**Make a new key** immediately retires the previous scripts key.

**Control from your phone** in Settings, or `--web` at launch, enables the
phone page using a phone link, `http://<host>:<port>/r/<key>/`.
Scan the QR code or choose **Copy link**. On a later visit, **Show the code and link**
reveals the code again. A `--headless --web` run prints
the link to standard output once at startup. For a service, run
`stream-to-speaker.exe --web-link` under its Windows account with the same
`--port` and `--advertise-ip` options. **Make a new link** immediately
retires the previous phone link. The phone link and scripts key rotate
independently. Both credentials use 32 random hex digits and are sealed
with DPAPI in the account's `config.json`. Anyone holding an enabled
credential can control the app on this network.

| Endpoint | Method | Effect | Available with |
|---|---|---|---|
| `/stream.raw` | GET | The sound, as the stream a UPnP speaker fetches ([Formats](#formats)). | yes |
| `/r/<key>/` | GET | The phone page loads `/r/<key>/app.js` and polls `/phone/status` about once a second while connected. What plays now comes first (the place, its volume, then its delay control or what the app says about it, with the app's buttons), then the list. What only the PC does, the page names: *On the PC, choose “Enter the code…”.* When the PC can't be reached it says so and its controls stop; when the link no longer works, it says where to get a new one, asks again every 30 seconds (it comes back by itself when phone control is turned on again) and offers **Reload**. The pages that say a link is off or was replaced are laid out for a phone and load their address again every 30 seconds: the phone page is back by itself once the link works. | phone control or `--web` |
| `/api/status` | GET | Returns `place`, either `delay` or `message` when available, `places`, `search` and a `version` that changes with the panel. The current `place` includes its `id`, `name`, `state`, `volume` and `offers`. The `delay` includes its `text`, `ways`, two `columns` of `buttons`, a `line` and the `exact` delay control. The `places` list starts with This PC or its individual output devices, followed by the speakers. Each entry has an `id`, `name`, `state`, `current` and `can_switch`, and `on_pc` where its help is on the PC. `offers` hold the app's `buttons`, each with the `act` that `/api/act` takes, and `on_pc`, the sentence for what only the PC does. | scripts |
| `/api/speakers` | GET | The speakers: `{"speakers": [{"id", "name", "ip", "active", "manual"}]}`. | scripts |
| `/api/select` | POST | `{"id": "<id>"}` with `Content-Type: application/json` — switch to a speaker with its ID from `/api/speakers` or `/api/status`, to a PC output device with its full `pc-output:<id>` from `places`, or to This PC with `"this-pc"`. For a speaker, the call waits for the connection, and answers once `/api/status` shows how it ended: the next call finds the speaker as the place, with its volume as soon as the speaker has said what it is, or the `error` is the reason the status names (*Kitchen didn’t respond*). For This PC or one of its output devices, it waits for the app to accept the switch. The response is `{"ok": true}` or an `error`. | scripts |
| `/api/volume` | POST | `{"level": N}` (0–100) and/or `{"muted": true}` (or `false`) — the place's volume, within its limit. With `"place"` (an `id` from `/api/status`), nothing changes once that isn't the place any more. | scripts |
| `/api/delay` | POST | One of `{"remove_ms": N}` and `{"add_ms": N}` (1 ≤ `N` ≤ 5000), `{"delay_ms": N}` (the delay itself, 0 ≤ `N` ≤ 60000) and `{"use_default": true}` (the speaker's default delay again) — on the place's speaker, or on `"speaker"` (an `id`), within its range. | scripts |
| `/api/act` | POST | `{"act": "<act>"}` — do what a button in `/api/status` does (*Cancel*, *Try Kitchen again*, a way to the speaker, *Use the default: 150 ms*), while it is offered. | scripts |
| `/api/resync` | POST | Reconnect the speaker that plays. | scripts |
| `/api/latency/adjust?ms=N` | POST | Remove `N` ms of the playing speaker's delay (`N<0` adds), −5000 ≤ `N` ≤ 5000. Answers `{"ok": true, "pending_frames": F}`: what is still to apply, in 44.1 kHz frames. With no speaker's delay to change, it answers as `/api/delay` does. | scripts |
| `/healthz` | GET | Returns `ok`. | yes |

With script access off, `/api/` routes return `404`. With it on, send the scripts key in the
`Authorization: Bearer <key>` header. An incorrect or missing key returns
`401` with a JSON `error`. `/api/select`, `/api/volume`, `/api/delay`,
`/api/latency/adjust` and `/api/act` answer a request the app refuses in its
current state with `409`
and the app's words in `error`: no speaker delay to change, a switch the app
asks about first (which only its own window makes), a button that is no
longer offered. A switch that was tried and didn't happen, or a request the
app couldn't be asked, answers `500` with the reason. The routes that take a
JSON body answer `415` without `Content-Type: application/json`, and `400`
for a body that isn't what they take.

```bash
API=...   # the API address in Settings, such as http://192.168.1.23:5901/api
KEY=...   # Copy key in Settings
curl -H "Authorization: Bearer $KEY" "$API/status"
curl -X POST -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \
     -d '{"id":"uuid:RINCON_..."}' "$API/select"
curl -X POST -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \
     -d '{"id":"this-pc"}' "$API/select"
curl -X POST -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \
     -d '{"level":30}' "$API/volume"
curl -X POST -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \
     -d '{"remove_ms":25}' "$API/delay"
curl -X POST -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \
     -d '{"delay_ms":180}' "$API/delay"
```

The phone page uses its own key for status, select, volume, delay and act under `/phone/`.
With phone control off, the page and those routes return `404`. With it on,
`/`, `/app.js` and a link with a wrong key answer `401` with a page saying where to find the link. Pages under `/r/` are sent
with `Referrer-Policy: no-referrer` and `Cache-Control: no-store`, and the key
is replaced by `<key>` wherever a request path is logged.

Requests must also name this machine in `Host` (`localhost`, its computer
name, one of its IP addresses, or `--advertise-ip`), and the `POST` routes
refuse requests a browser marks as coming from another site (`Origin` /
`Sec-Fetch-Site`), even with the key, so a web page can't drive the API or
read the stream through DNS rebinding.

`/stream.raw` and the speakers' event callbacks take no key: speakers can't
send one. The stream gate requires a live speaker grant for all remote
readers. Settings controls how it handles other devices during that session.

## Continuous integration

`build.yml` builds driver + service + installer on pushes to `main`, pull
requests, `v*` tags and manual runs. Pushes to `main` also produce an
installer bundling the Microsoft-signed driver whenever one matches the
current driver source.

The service's tests run in a job of their own beside the build, so the
installer and its lifecycle test don't wait for them.

A `v*` tag runs the release chain — build and the service's tests → sign the
service binary → package → sign the installer — publishing signed binaries
with checksums and, on public repos, build-provenance attestations. Nothing
is signed unless the tests passed. Two approval clicks, both in the signing
repository.

`driver-submission.yml`, `driver-attest.yml` and `driver-attested.yml` handle
the driver's Microsoft attestation round-trip:
[docs/driver-signing.md](docs/driver-signing.md).

`installer-lifecycle.yml` installs, repairs, updates and uninstalls the built
installer on hosted Windows machines (three chains of steps at once, each
on a machine of its own from start to end), upgrades from earlier
releases, and checks what each step leaves behind; it also removes and
disables the
device and has the app's own Repair restore it. `build.yml` calls it on pull
requests that touch the installer, its scripts or Repair, and it can be
started by hand against an earlier build's artifacts. What it cannot see (the name of the output device, what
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
├── docs/                               signing pipeline, the README's pictures
└── service/src/
    ├── main.rs          CLI parsing, mode dispatch
    ├── app.rs           central Arc<App> state + actions
    ├── engine/          where the sound plays: the rules (place/) and the
    │                    part that runs them against Windows and speakers
    ├── model/           what people see: every sentence (text.rs), the
    │                    panel, notes, tray menu and pop-ups
    ├── surface/         drawing the panel · ui/  look and controls
    ├── settings/        the pages: a speaker's, Settings, Can't hear it?,
    │                    Speaker missing?, Music Assistant, About
    ├── platform/        what Windows does for the engine: outputs, apps,
    │                    players, networks, power
    ├── delay/           each speaker's delay and how a change applies
    ├── audio_loop.rs    audio loop; silence while Windows plays nothing
    ├── audio_source.rs  source abstraction
    ├── ioctl_source.rs  driver IOCTL consumer (audio + events)
    ├── wasapi_source.rs loopback fallback · sine_source.rs  test tone
    ├── shell/           eframe/egui windows, the system tray panel,
    │                    dialogs · tray.rs  icon + menu
    ├── picker.rs        terminal picker (--headless)
    ├── http_server.rs   /stream.raw + /api/*
    ├── ssdp.rs          discovery · upnp.rs  SOAP + DIDL · gena.rs  events
    ├── airplay/         RAOP + AirPlay 2: pairing, crypto, RTSP, PTP, AAC
    ├── sendspin/        Sendspin speakers and the Music Assistant input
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
Windows' own Media Foundation encoder; the realtime stream is ALAC, or PCM
to a receiver whose codec list has PCM and no ALAC. Without that encoder the
realtime stream is used.
Windows N editions have no Media Foundation unless the Media Feature Pack is
installed, so there AirPlay 2 speakers get the realtime stream.
