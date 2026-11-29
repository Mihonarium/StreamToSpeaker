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
pnputil /add-driver StreamToSpeaker.inf /install

cd ..\service
cargo build --release
.\target\release\stream-to-speaker.exe
```

`pnputil /add-driver` only stages an upgrade, and the driver's control device
keeps the loaded image in memory until Windows restarts, so a new driver binary
only runs after a reboot (disabling and re-enabling the device is not enough).
The installer asks for a restart when an upgrade replaces the driver binary
that was installed before. The service log line
`StreamToSpeaker driver opened (proto=1 build=N ...)` confirms which build is
live — `N` bumps on every shipped binary.

### Building the installer

```powershell
.\installer\build-installer.ps1                          # driver + service + installer
.\installer\build-installer.ps1 -SkipDriver              # re-package only
.\installer\build-installer.ps1 -Version 0.1.0-rc.1
```

Output: `installer\out\StreamToSpeakerSetup-<version>.exe`. It installs the
service to `Program Files`, stages the driver with `pnputil /add-driver
/install`, runs `scripts\Rename-Endpoint.ps1`, and optionally adds Start Menu,
desktop and autostart entries. `Pre-Install.ps1` and `Rename-Endpoint.ps1`
log to `logs\install.log` in the install directory, not to
`%LOCALAPPDATA%`; `scripts\Diagnose.ps1` prints its tail. Uninstall removes the driver
via `Uninstall-Driver.ps1`, removes the test-signing certificate a test-signed
build imported into `LocalMachine\Root` and `TrustedPublisher`
(`Remove-TestCertificate.ps1`; an upgrade removes the replaced build's
certificate when it differs), and deletes the install directory. It leaves
each person's own folders, so a reinstall keeps their speakers and pairings:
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
stale name. `scripts\Rename-Endpoint.ps1`, run elevated, overwrites it
(`-Name` sets a custom one). The installer does this automatically. While
the app runs, it names the output after the speaker it plays on ("Kitchen
(Stream To Speaker)"), and quitting names it "Stream To Speaker (not
running)" (`endpoint_name.rs`).

## Modes

| Flag | Behaviour |
|---|---|
| *(none)* | The window and the icon by the clock (the panel opens from the icon). Started by the sign-in entry (`--startup`), only the icon. Closing the window leaves the app running; Quit, in Settings or the icon's menu, ends it. |
| `--no-tray` | No icon by the clock: the window opens at start, and closing it quits. |
| `--headless` | No window and no icon; the last place, `--player`, or (in a terminal) a prompt. For service installs and SSH; `--web-link` prints the phone page's link. |
| `--web` | Turns on *Control from your phone* for this run: the phone page and the HTTP/JSON API, behind a secret link ([HTTP API](#http-api)). Combines with any mode; with `--headless` the link is printed once at start, to a console that a service may not have. |
| `--web-link` | Prints the phone page's link and exits (making its key if there is none yet). Run it as the account the app runs under, with the app's `--port` and `--advertise-ip`. |

`/stream.raw` is always served — the speaker pulls from it: to this PC, and to
other devices while the app runs (with *Let any device on this network
listen* turned off in Lab, only to the speaker being played on and its Sonos
group). The API is available with either switch in Settings, *Control from
your phone* or *Let scripts and home automation control this app*, or with
`--web` ([HTTP API](#http-api)).

## Speaker selection

The panel's list and the icon's menu update as discovery runs. `--player` names a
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

## Delay

End-to-end delay is `Windows engine + driver buffer + network + speaker
buffer`. The first three are O(1) ms; the speaker's buffer dominates. Sonos
prebuffers ~150-200 ms and drifts against the host clock; AirPlay delay is
mostly a buffer the *sender* asks for (each sync packet tells the speaker
"the frame written N samples ago is playing now").

The panel says about how far behind the picture a speaker plays, and changes
it: *Sound behind the picture?* **Remove** 25 or 100 ms, *Sound breaking
up?* **Add** 25 or 100 ms. A speaker's page also takes an exact value, and
Settings has keyboard shortcuts. What was removed or added is kept for each
speaker, more exactly for each way of reaching it (a Sonos played over
AirPlay has its own), and applies every time it plays (`service/src/delay/`).
How a change reaches the speaker depends on how it is reached:

| Speaker | Its own delay | Range | A change applies |
|---|---|---|---|
| Sonos and other UPnP speakers | 200 ms (the speaker's prebuffer, ~150-200 ms) | up to 200 ms removed, 1000 ms added | while it plays: the stream drops or repeats single frames, a few per packet, without a gap (Lab: or at once, with a short skip) |
| AirPlay, **Less delay** | 300 ms | the speaker's own minimum (20 ms at least) to 999 ms | by connecting again: a few seconds of silence |
| AirPlay speaker or HomePod, **Steadier** | 2000 ms | 1000–3000 ms | by connecting again; over the AirPlay 2 buffered stream the speaker keeps its own delay (~2 s), which nothing here changes |
| HomePod on **Less delay**, or a HomePod stereo pair | 200 ms | 20–2000 ms | by connecting again |
| Sendspin speaker | what it reports (500 ms until it does) | up to 2000 ms added | by connecting again |
| Music Assistant | set in Music Assistant | — | — |

Over AirPlay:

- The receiver's own `Audio-Latency` (stated on SETUP and/or RECORD) is a
  floor: a speaker that reports its minimum is never asked for less, and a
  big-DSP AVR asking for more than 2 s still gets it.
- An AirPlay 2 speaker plays **Less delay** over the realtime stream, and
  **Steadier** over the buffered stream where it offers one. Lab's *AirPlay 2
  stream* → *Realtime* (`prefer_realtime_airplay`) keeps every AirPlay 2
  speaker on the realtime stream.
- Realistic floors on **Less delay**: a recent Apple TV accepts very small
  values on a good network; AirPort Express and most AirPlay speakers need
  ~100–350 ms. Any Wi-Fi hiccup longer than the buffer is a dropout.

Scripts change a speaker's delay with `POST /api/delay`: `{"remove_ms": N}`
or `{"add_ms": N}` as the panel's buttons do, `{"delay_ms": N}` to set the
delay itself, `{"use_default": true}` for the speaker's own delay. The older
`POST /api/latency/adjust?ms=N` ([HTTP API](#http-api)) changes the playing
speaker's: a positive `N` removes that much, a negative one adds it, within
the speaker's range.

```bash
API=...   # the API address in Settings, such as http://192.168.1.23:5901/api
KEY=...   # Copy key in Settings, or the 32 hex digits after /r/ in the phone link
curl -X POST -H "Authorization: Bearer $KEY" "$API/latency/adjust?ms=100"   # remove 100 ms
curl -X POST -H "Authorization: Bearer $KEY" "$API/latency/adjust?ms=-25"   # add 25 ms
curl -X POST -H "Authorization: Bearer $KEY" "$API/resync"                  # reconnect
```

### Settings from earlier versions

Earlier versions had one AirPlay buffer for every AirPlay speaker
(`airplay_latency_ms`, default 2000), a HomePod delay
(`airplay_homepod_latency_ms`, default 200), and a switch that sent single
HomePods the buffered stream (`airplay_homepod_buffered`). An AirPlay
speaker or HomePod whose delay hasn't been changed in this version still
gets its delay from them. While any of them differs from its default, Lab
lists them under *Carried over from an earlier version*, with *Use the
defaults*.

### Tuning notes

Lab (Settings → About → *Show Lab*) changes the first three of these while
the app runs, until it quits.

- `--latency-adjust-step-frames` caps frames added or dropped per packet
  while a change applies on a UPnP speaker (Lab: *Catch-up step*). Default 4
  (≈0.09 ms per packet); higher is snappier at the cost of audible clicks.
- For *ongoing* drift (typically ±10-100 ppm), `--rate-fudge-ppm` (Lab:
  *Clock drift*): positive duplicates a frame every `1 000 000 / N` frames
  (speaker crystal faster than the host), negative drops one. Start at 0 and
  tune until the speaker's buffer level holds steady.
- `--silence-pace-ms` is wall-clock ms between silence packets while the
  audio engine is paused (Lab: *Silence pacing*). Default 10 = real-time;
  higher under-produces, draining the speaker's prebuffer between tracks so
  the delay after a pause is smaller. Useful range 12-25; above 30 risks
  underrun.
- Silence injection (default on; `--no-silence-injection` turns it off)
  replaces silent packets with ~|4|-peak white noise after 500 ms so the
  speaker doesn't treat the stream as dead.

## Update check

`src/update_check.rs`. About 20 s after launch (never on the startup path),
then at most once every 24 hours, the app GETs
`https://api.github.com/repos/Mihonarium/StreamToSpeaker/releases/latest` over
WinHTTP — the OS HTTPS stack, so the system certificate store and proxy
apply and no TLS library is bundled. The request carries only a
`User-Agent` with the app version. If the release tag is newer (strict
semver), Settings and About say which version is available, with a button
that opens its release page; nothing is downloaded or installed
automatically. About also has *Check now*, *Skip this version* and the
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
phone page and JSON API using a phone link, `http://<host>:<port>/r/<key>/`.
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
| `/stream.raw` | GET | The sound, as the stream a UPnP speaker fetches ([Formats](#formats)). | yes |
| `/r/<key>/` | GET | The phone page (its script: `/r/<key>/app.js`): the panel on a phone, drawn from `/api/status`, which it asks about once a second, changing in place. What plays now comes first (the place, its volume, then its delay control or what the app says about it, with the app's buttons), then the list. What only the PC does, the page names: *On the PC, choose “Enter the code…”.* When the PC can't be reached it says so and its controls stop; when the link no longer works, it says where to get a new one. | phone control or `--web` |
| `/api/status` | GET | What the panel shows, in its words: the `place` (its `id`, `name`, `state`, `volume` and `offers`), the `delay` (its `text`, the `ways` to choose from, two `columns` of `buttons`, a `line`, and `exact`: the delay in use for typing in) or a `message` (with its `offers`), the `places` (This PC first, then every speaker, each with its `id`, `name`, `state`, `current` and `can_switch`), `search`, and a `version` that changes whenever any of it does. `offers` hold the app's `buttons`, each with the `act` that `/api/act` takes, and `on_pc`, the sentence for what only the PC does. | scripts, phone control or `--web` |
| `/api/speakers` | GET | The speakers: `{"speakers": [{"id", "name", "ip", "active", "manual"}]}`. | scripts, phone control or `--web` |
| `/api/select` | POST | `{"id": "<id>"}` with `Content-Type: application/json` — switch to that speaker (an `id` from `/api/speakers` or `/api/status`), or with `"this-pc"` to This PC. Answers `{"ok": true}` once it plays, else an `error`. | scripts, phone control or `--web` |
| `/api/volume` | POST | `{"level": N}` (0–100) and/or `{"muted": true}` (or `false`) — the place's volume, within its limit. With `"place"` (an `id` from `/api/status`), nothing changes once that isn't the place any more. | scripts, phone control or `--web` |
| `/api/delay` | POST | One of `{"remove_ms": N}` and `{"add_ms": N}` (1 ≤ `N` ≤ 5000), `{"delay_ms": N}` (the delay itself, 0 ≤ `N` ≤ 60000) and `{"use_default": true}` (the speaker's own delay again) — on the place's speaker, or on `"speaker"` (an `id`), within its range. | scripts, phone control or `--web` |
| `/api/act` | POST | `{"act": "<act>"}` — do what a button in `/api/status` does (*Cancel*, *Try Kitchen again*, a way to the speaker, *Use the default: 150 ms*), while it is offered. | scripts, phone control or `--web` |
| `/api/resync` | POST | Reconnect the speaker that plays. | scripts, phone control or `--web` |
| `/api/latency/adjust?ms=N` | POST | Remove `N` ms of the playing speaker's delay (`N<0` adds), −5000 ≤ `N` ≤ 5000. Answers `{"ok": true, "pending_frames": F}`: what is still to apply, in 44.1 kHz frames. | scripts, phone control or `--web` |
| `/healthz` | GET | Returns `ok`. | yes |

With phone and script access both off, API routes return `404` before checking
a key. With either on, send an enabled scripts or phone key in the
`Authorization: Bearer <key>` header. An incorrect or missing key returns
`401` with a JSON `error`. `/api/select`, `/api/volume`, `/api/delay` and
`/api/act` answer a request the app refuses in its current state with `409`
and the app's words in `error`: no speaker delay to change, a switch the app
asks about first (which only its own window makes), a button that is no
longer offered. A switch that was tried and didn't happen, or a request the
app couldn't be asked, answers `500` with the reason. The routes that take a
JSON body answer `415` without `Content-Type: application/json`, and `400`
for a body that isn't what they take.

```bash
API=...   # the API address in Settings, such as http://192.168.1.23:5901/api
KEY=...   # Copy key in Settings, or the 32 hex digits after /r/ in the phone link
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
send one. Who may fetch the stream is decided by the app instead
(`stream_gate.rs`): this PC always; other devices while the app runs, and
with *Let any device on this network listen* turned off in Lab, only the
speaker that plays and its Sonos group.

## Continuous integration

`build.yml` builds driver + service + installer on pushes to `main`, pull
requests, `v*` tags and manual runs. Pushes to `main` also produce an
installer bundling the Microsoft-signed driver whenever one matches the
current driver source.

A `v*` tag runs the release chain — build → sign the service binary → package
→ sign the installer — publishing signed binaries with checksums and, on
public repos, build-provenance attestations. Two approval clicks, both in the
signing repository.

`driver-submission.yml`, `driver-attest.yml` and `driver-attested.yml` handle
the driver's Microsoft attestation round-trip:
[docs/driver-signing.md](docs/driver-signing.md).

The WDK install and Rust dependencies are cached; a cold build is ~15-20 min,
warm ~5.

## Layout

```
StreamToSpeaker/
├── include/stream_to_speaker_ioctl.h   shared driver↔service ABI
├── driver/                             C++ kernel driver (PortCls / WaveRT)
├── installer/                          Inno Setup script + build-installer.ps1
├── scripts/                            endpoint rename, driver uninstall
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
    │                    Speaker missing?, Music Assistant, About, Lab
    ├── platform/        what Windows does for the engine: outputs, apps,
    │                    players, networks, power
    ├── delay/           each speaker's delay and how a change applies
    ├── audio_loop.rs    audio loop; silence while Windows plays nothing
    ├── audio_source.rs  source abstraction
    ├── ioctl_source.rs  driver IOCTL consumer (audio + events)
    ├── wasapi_source.rs loopback fallback · sine_source.rs  test tone
    ├── shell/           eframe/egui windows, the panel by the clock,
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
Windows' own Media Foundation encoder; the realtime stream is ALAC (PCM for
HomePods that accept it). Without that encoder the realtime stream is used.
Windows N editions have no Media Foundation unless the Media Feature Pack is
installed, so there AirPlay 2 speakers get the realtime stream.
