![Stream To Speaker — play your PC's sound on AirPlay, Sonos, and UPnP speakers](assets/banner.gif)

[![Build installer](https://github.com/Mihonarium/StreamToSpeaker/actions/workflows/build.yml/badge.svg)](https://github.com/Mihonarium/StreamToSpeaker/actions/workflows/build.yml)
[![Source: MPL-2.0](https://img.shields.io/badge/source-MPL--2.0-blue)](LICENSE)
[![Binaries: all rights reserved](https://img.shields.io/badge/binaries-all%20rights%20reserved-orange)](LICENSE-BINARIES.md)

Stream To Speaker plays your Windows PC's sound on a speaker on your network:
a Sonos or another UPnP (DLNA) speaker, a HomePod, an Apple TV or another
AirPlay speaker. Pick the speaker from the app's icon in the system tray on the taskbar,
and music, videos and games play there; Windows' volume keys set its volume.

**[Download the installer](https://github.com/Mihonarium/StreamToSpeaker/releases/latest/download/StreamToSpeakerSetup.exe)**
(free) for Windows 10 (version 1809 or later) and Windows 11 on x64 PCs, or
get it from the Microsoft Store:

<a href="https://apps.microsoft.com/detail/xpfm3gjl2tdg30?referrer=appbadge&mode=full"><img src="https://get.microsoft.com/images/en-us%20dark.svg" width="150" alt="Get it from Microsoft"></a>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/window-playing-on-kitchen-dark.png">
    <img src="docs/window-playing-on-kitchen.png" width="424" alt="The app's window: Kitchen plays this PC's sound at volume 32. Below it, the list of This PC and five speakers, then Kitchen's delay controls and the links Can't hear it?, Speaker missing? and Settings.">
  </picture>
</p>

## Install

Run the installer. It installs the app and its sound driver, which adds
the Stream To Speaker output device to Windows: that is how the app gets the
PC's sound. Microsoft has certified the driver. Setup asks for administrator
approval, and at the end offers to start the app. It doesn't run on ARM64
PCs or on Windows Server.

To update, run a newer installer over the old one; Setup asks for a restart
when an update replaces the sound driver. Uninstalling removes the app and
its driver but keeps your settings, so a later install still knows your
speakers and their pairings.

## Speakers it plays on

- **Sonos** (IKEA SYMFONISK too) and other speakers and players that play
  over **UPnP** (DLNA), such as KEF, Denon HEOS, Volumio and moOde. Speakers
  grouped in the Sonos app show as one entry, such as "Living Room + Dining
  Room": the sound plays on the whole group, and the volume slider sets the
  whole group's volume. To play on one speaker of a group, ungroup it in the
  Sonos app.
- **AirPlay** speakers, older ones and AirPlay 2 alike: HomePods, Apple TVs,
  AirPort Express, shairport-sync and other AirPlay receivers. The first
  time you pick an Apple TV it asks for the 4-digit code it shows, and a
  speaker with an AirPlay password asks for the password; the app remembers
  both. Two HomePods set up as a stereo pair show as one speaker; the app
  plays to the pair, but that hasn't been tested on real HomePods yet.
- A speaker that has both, such as a Sonos with AirPlay, is listed once, and
  you choose which way the sound goes (see [Everyday use](#everyday-use)).
- **Sendspin** speakers and **Music Assistant**, both experimental: see
  [Music Assistant and Sendspin speakers](#music-assistant-and-sendspin-speakers-experimental).

The sound plays on one speaker (or one Sonos group) at a time. It doesn't
play on Chromecast or other Google Cast speakers. A Bluetooth speaker paired
with the PC is one of the PC's own outputs: choose it under This PC, or in
Windows. Sonos and other UPnP speakers get the sound uncompressed, at CD
quality (16-bit, 44.1 kHz stereo); AirPlay speakers get it lossless (ALAC),
except on an AirPlay 2 speaker's buffered stream, which is AAC.

## Getting started

The first time the app opens, it asks where this PC's sound should play and
lists the speakers it finds on your network. Click one: the app plays a short
chime on it and asks whether you heard it. Choose **I heard it**, and this
PC's sound plays there. If the speaker can't play the sound, it moves to this
PC and the app tells you why. The last step offers **Start when I sign in
to Windows**. If no speaker shows up, **Speaker missing?**
under the list helps.

<p align="center">
  <img src="docs/first-run-did-you-hear-the-chime.png" width="424" alt="The first start: Did you hear the chime on Kitchen? If you did, this PC's sound will play on Kitchen. Buttons: I heard it, I didn't hear it. A slider for the volume on Kitchen, and the buttons Play it again and Use Kitchen without checking.">
</p>

**I didn't hear it** opens **Can't hear it?** for that speaker (see
[When it doesn't work](#when-it-doesnt-work)). **Settings → About → Show the
welcome steps again** runs these steps again.

## Everyday use

The app's icon sits in the system tray on the taskbar, or under its **^** arrow (Show hidden icons). Click it to
open the panel:

- **At the top**: where the sound plays now, whether something is playing,
  and the volume there.
- **The list**: This PC, then your speakers. Click a speaker to move the sound
  there, or **This PC** to bring it back. When this PC has several output devices,
  such as speakers and headphones, each is listed under **This PC**. Click one
  to move the sound there.
  A speaker's gear opens its page. A speaker the app can't find right now
  says **Not found**, and **Why?** next to it opens **Speaker missing?**.
- **The delay.** A speaker plays the sound a moment after the PC, so a
  video's sound can trail its picture; the panel shows about how much.
  *Sound lags the video?* **Less delay** takes off 25 or 100 ms. *Sound cutting out?*
  **More delay** adds some back. Where there is a choice, *How this PC sends sound to …*
  lists the ways to reach the speaker, each with its delay: a Sonos with
  AirPlay plays over either, and an AirPlay speaker offers **Less delay**
  (about 0.3 s) or **Steadier** (about 2 s, and it breaks up less).
- **Can't hear it?**, **Speaker missing?** and **Settings**.

Opening the app from the Start menu shows the same controls in a window.
Closing the window doesn't stop the sound. A right click on the icon opens a
menu to switch speakers, open Settings or quit. Quitting returns the usual
sound output to this PC. Apps set to the Stream To Speaker output device go
silent.

The sound stays on a speaker until you switch it. If the speaker can't play
it (it stopped responding, someone else started playing on it, or this PC
moved to another network), the app moves the sound to this PC and says why.
It never moves the sound to a speaker by itself. When you send all sound to a speaker,
connecting headphones moves the sound to them even if Windows hasn't already
switched. When they disconnect, the sound stays on this PC.

Windows' volume keys and slider set the speaker's volume. On Sonos and other
UPnP speakers it works the other way too: the speaker's own buttons move
Windows' slider. In Windows' sound settings, the Stream To Speaker output device carries the
speaker's name, such as "Kitchen (Stream To Speaker)".

**A speaker's page** has a test chime, an exact delay, tone controls (bass
and treble, or ten bands with presets), a volume limit, song titles on
speakers that can show them, the name the app uses for the speaker, and
**Hide from the list**.

## When it doesn't work

Two pages, linked at the bottom of the panel, look for the problem:

- **Can't hear it?** follows the sound step by step: something playing on
  this PC, Windows sending it to the Stream To Speaker output device, the connection, the
  speaker getting the sound, its volume. It stops at the first step that
  fails, says why and offers the fix, and updates by itself as things change.
- **Speaker missing?** shows which networks the app searches. You can search
  again or add a speaker of any kind by its address (its IP address, or
  its `.local` name), which the speaker's own app or your router's list of
  devices shows. Speakers you hid are listed there too.

<p align="center">
  <img src="docs/cant-hear-it-public-network.png" width="422" alt="Can't hear it?, checking step by step: something is playing on this PC, Windows sends it to the Stream To Speaker output device, connected to Kitchen. Then a failed step: Kitchen is connected but isn't getting the sound, with Try Kitchen again. Under it: Windows treats HomeNet as a public network, which may stop Kitchen, with Open network settings.">
</p>

The usual causes:

- **The speaker is on another network.** A speaker shows up when it is
  switched on and on the same network as this PC. Guest Wi-Fi usually keeps
  devices apart, and a VPN can keep the PC from reaching your speakers.
- **Windows treats your network as public.** Windows Firewall may then keep
  speakers from reaching this PC. If it is your home network, open its
  properties in Windows' network settings and choose **Private network**.
- **A firewall stops the app.** In Windows Security, open Firewall & network
  protection → Allow an app through firewall, and make sure Stream To
  Speaker is selected.
- **The Stream To Speaker output device is missing or turned off.** The panel
  says so and offers **Repair**. Putting back a missing output device needs
  administrator approval.

If that doesn't help, **Settings → Report a problem** puts together a report
you can read first. Choose what goes in it, then copy it, save it as a file,
or open a GitHub issue with it: nothing is sent until you do. The app's log
is `%LOCALAPPDATA%\StreamToSpeaker\stream-to-speaker.log`.

## Settings

Each of these is off until you turn it on, except the pop-ups:

- **Keyboard shortcuts for the delay**: Ctrl+Win+Comma gives 25 ms less delay and
  Ctrl+Win+Period 25 ms more, in any app; with Shift held too, the step is 100 ms. **Change…** sets other keys.
- **Control from your phone**: scan the QR code with your phone, or copy the
  link. The page it opens shows where the sound plays, switches between
  speakers, and sets the volume and the delay. Anyone on your network who has
  the link can control the app; **Make a new link** stops the old one
  working.
- **Use the speaker as the default communication device** moves the output
  device Windows uses for calls. Even with this off, a browser or call app
  using the usual output device plays on the speaker when you select it.
- **Send only selected apps to the speaker** keeps the rest on this PC.
  Play sound in an app, then use **Select apps in Windows…** to choose the
  output device with "Stream To Speaker" in its name. Settings lists the apps
  Windows sees using that device now. To undo an app's choice, set its output
  device to Default in Windows. Turning off this switch keeps those choices.
  Selected apps are silent whenever Stream To Speaker isn't running. Turn on
  **Start when I sign in to Windows** to have it open for them at sign-in.
- **Start when I sign in to Windows**: the app starts in the system tray without
  opening its window.
- **Switch back to this PC after 30 minutes with nothing playing.**
- **Show pop-ups about where the sound is playing** (on).
  Pop-ups about a failure or in response to an action still appear. A pop-up
  stays while the pointer rests on it. A speaker failure stays visible until
  you dismiss it, open the panel, or the situation changes. When Windows
  asks for quiet, including during a full-screen game or a
  presentation, the panel keeps the latest pop-up. When Windows accepts
  pop-ups again, one that still applies can appear. A “Playing on” reminder
  stays on the panel if the moment has passed.
- **Let Music Assistant play this PC's sound**: see below.
- **Let scripts and home automation control this app**: see
  [Phone, scripts and the command line](#phone-scripts-and-the-command-line).

**Advanced settings**, at the bottom of Settings, has delay and AirPlay
options for speakers that don’t play right with the usual settings. Expand
it to see which values have changed or to reset them. You can undo the reset
until you change an advanced setting or leave Settings.

**About** shows the version and the daily update check. When you can update
from the panel, it says what installation interrupts. Choose **Update now**
to start the download and see its progress in **About**. If Setup is already
downloaded and ready, **Install** starts it.

## Music Assistant and Sendspin speakers (experimental)

Music Assistant is a music server, often run with Home Assistant, that plays
on many kinds of speakers; Sendspin is its way of streaming to them.

**Sendspin speakers**, such as ESPHome speakers that play from Music
Assistant: turn on **Search for Sendspin speakers** under **Speaker missing?**.
This PC then plays to them directly, without Music Assistant. A speaker that
asks to be paired shows or says a code: type it when the app asks. The
pairing is remembered.

**Music Assistant** can take this PC's sound as a line-in and play it on
any speaker it controls. Turn on **Let Music Assistant play this PC's sound**
in Settings and follow the three steps on the page that opens:

1. Music Assistant finds this PC by itself when both are on the same network,
   and lists it among its players. This needs its Sendspin Source plugin.
2. In Music Assistant, open Settings → Players → this PC and press **Start
   setup**, then type in the 6-digit code that Stream To Speaker shows.
3. Choose where it plays: a speaker under **Automatically play line-in on**
   in this PC's player settings, or select a speaker, open Browse and play
   this PC's input.

Music Assistant then appears in your speaker list. Pick it there to send this
PC's sound; it gets nothing otherwise. Music Assistant sets each of its
speakers' volume and delay. While Music Assistant isn't connected to this PC,
it can't be picked, and if its connection ends while it plays, the sound
goes on from this PC and a note says so.

If Music Assistant runs on another network (another VLAN or subnet), it
can't find the PC by itself: add the PC's address under **Manual IP
addresses for discovery** in its Sendspin settings. It then connects to port
8928 on the PC, so that port must be free, and a firewall between the
networks must let the connection through.

## Phone, scripts and the command line

**From a phone**: turn on **Control from your phone** in Settings and scan
the QR code. To scan it again later, choose **Show the code and link**.
The page is the panel on your phone. First comes what plays
now: where the sound is, its volume, and the delay, with buttons such as **25 ms less delay**
and **25 ms more delay**, how this PC sends sound to the speaker where there's a
choice, and an exact delay to type in; or what the app has to say instead,
with its buttons, such as **Cancel** while a speaker connects. Below that, tap
a speaker or a PC output device to move the sound there. The page keeps itself up to date and
says when it can't reach the PC. When its link stops working (**Control from your phone** turned
off, or a new link made), it says where to get the link, tries again every half minute and has
**Reload**. A page left open while the app updated from version 0.2.0 or earlier says its link
no longer works: reload it in the browser. For what only the PC does, such as
answering the app's questions, pairing and Settings, it says what to choose
there.

**From scripts and home automation**: turn on **Let scripts and home
automation control this app** in Settings. It shows the **API address** and
has **Copy key**. The key goes in each request's `Authorization` header;
this lists the speakers:

```
curl.exe -H "Authorization: Bearer PASTE-THE-KEY-HERE" http://192.168.1.23:5901/api/speakers
```

Put the API address from Settings in place of `http://192.168.1.23:5901/api`:
it is this PC's address and the port the app listens on, which is 5901
unless another program had that port. `GET /api/status` gives what the panel shows: where the sound
plays and its volume, This PC and the speakers with their `id`s, and the
delay. When the PC has several output devices, each has an entry in `places`
with an ID starting with `pc-output:`. Send its full ID to `POST /api/select`
to play there.
A speaker ID selects that speaker, and `this-pc` brings the sound back to This PC.
`POST /api/volume` sets the volume;
`POST /api/delay` removes, adds or sets delay; and `POST /api/act` presses a
button the status offers. Home Assistant, for one, can send these with its
RESTful Command integration. The scripts API requires the key from **Copy key**.
If a script used your phone link’s key, replace it with the scripts key. Every call, with examples:
[TECHNICAL.md](TECHNICAL.md#http-api).

### Command line

These options are for running the app as a service, from scripts, or on
unusual networks; most people never need them.

The program is `stream-to-speaker.exe` in the folder Setup installed it to,
`C:\Program Files\Stream To Speaker` unless you chose another. In
PowerShell, for example:

```powershell
& "C:\Program Files\Stream To Speaker\stream-to-speaker.exe" --list-speakers
```

`--help` lists the options.

Running it:

- `--list-speakers`: search the network, print every speaker found and each
  way to reach it, hidden ones too, and exit. Works while the app runs.
- `--player <name-or-address>`: play on this speaker: its address, its full
  name, or part of its name. The app starts anyway. After its first search
  (a few seconds) it takes the best match; if nothing matches yet, the first
  speaker that does later.
- `--headless`: run without the window and the system tray icon, as a
  service or in a terminal, where Ctrl+C quits. Without `--player`, a
  terminal offers a numbered list of speakers (`--no-interactive` skips it).
  It can't run beside the app's window on the same `--port`.
- `--no-tray`: no icon in the system tray. The window opens at start, and closing
  it quits.

The phone page and the API:

- `--web`: turn on **Control from your phone** for this run. With
  `--headless`, the link is printed once at start.
- `--web-link`: print the phone page's link and exit, making one if there is
  none yet. Run it as the Windows account the app runs under, with the app's
  `--port` and `--advertise-ip`.
- `--port <number>`: the port for the phone page, the API and the stream
  that UPnP speakers fetch. Default 5901.
- `--bind <address>`: the address that port listens on. Default 0.0.0.0,
  every network. With 127.0.0.1 only a speaker running on this PC can fetch
  the stream, and it has to be added by its address.
- `--advertise-ip <address>`: the PC's address to give speakers, to search
  from and to put in the phone link. By default, for each speaker the
  address the PC reaches it from; searches go out on every network.

Finding speakers:

- `--no-discovery`: don't search for UPnP or Sendspin speakers. Speakers
  added by address still play, and AirPlay speakers are still found.
- `--no-airplay`: don't search for AirPlay speakers.
- `--no-sendspin`: no Sendspin speakers and no Music Assistant input.
- `--sendspin-source`: offer this PC's sound to Music Assistant for this run,
  even when that is off in Settings.
- `--ssdp-interval <minutes>`: how often to search for UPnP speakers again.
  Default 5; 0 counts as 1.

The sound:

- `--source <auto|driver|wasapi-loopback|sine>`: where the sound comes from.
  `auto` (the default) gets it through the app's driver, or, without the
  driver, through Windows' loopback capture; `sine` is a 440 Hz test tone.
- `--device <name>`: when the sound comes through loopback capture, the
  output to capture, by part of its name. Without it, the Stream To Speaker output device,
  or Windows' default one when that device is missing.
- `--no-silence-injection`: send plain silence while nothing plays, instead
  of a faint noise that keeps speakers from treating the stream as ended.
- `--silence-packets-threshold <count>`: how many silent packets in a row
  count as silence. Default 50, about half a second.
- `--silence-pace-ms <ms>`, `--rate-fudge-ppm <ppm>`,
  `--latency-adjust-step-frames <frames>`: fine tuning of the delay; see
  [TECHNICAL.md](TECHNICAL.md#tuning-notes). The controls in **Advanced
  settings** change these values for the current run.
- `--log-level <error|warn|info|debug|trace>`: how much goes in the log.
  Default `info` (`warn` for `--list-speakers` and `--web-link`).

## Privacy and your network

- Sonos and other UPnP speakers fetch sound from this PC over HTTP. By
  default the picked speaker, confirmed members of its group and this PC can
  fetch it while the speaker plays. When the sound is on **This PC**, nobody
  can fetch it. **Settings** lists devices that asked and lets you allow them.
  When a device asks, you can allow just that device with the current speaker.
  **Let any device on this network get this PC's sound** allows every device on the
  network to get the sound without asking, whenever the app runs. It applies
  to every speaker and stays on until you turn it off in Settings. The panel
  offers **Undo** for either choice. When a speaker lists the device as part
  of its group, the panel says so. Allow a device only if you
  recognize it as part of that speaker. You can stop allowing an individual
  device on the speaker’s page.
- The phone link and the scripts key each let whoever has them control the
  app on your network. They are kept with the speakers' passwords and
  pairings in `%APPDATA%\StreamToSpeaker\config.json`, encrypted for your
  Windows account.
- Once a day the app asks GitHub whether there is a newer release, sending
  only its version, and tells you in Settings and About when there is one.
  Nothing is downloaded or installed by itself. **Check for updates once a
  day**, in Settings → About, turns the check off.

## Verifying a download

With GitHub's command-line tool, `gh`:

```
gh attestation verify StreamToSpeakerSetup.exe -R Mihonarium/StreamToSpeaker
```

proves the file was built by this repository's CI from a specific commit.
Offline, add `--bundle` with the `.sigstore.json` file attached to the
release (`StreamToSpeakerSetup-<version>.exe.sigstore.json`).

The driver is [certified by Microsoft](https://partner.microsoft.com/en-us/dashboard/hardware/Driver/DownloadCertificationReport/95342530/13928634707663450/1152921505702104817).
The [Driver reproducibility](.github/workflows/driver-reproducibility.yml)
workflow rebuilds it from this source and checks that the Microsoft-signed
driver inside a release installer is that build. A release installer is
signed, and the release published, only after the check passes. Of earlier
releases, the installers of v0.1.6, v0.1.9 and v0.1.10 have passed it too.
Each installer build
records which driver package it bundled. Pre-releases built with the
test-signed driver, which needs Windows' test-signing mode, skip the check.

## Building from source

How the app is built and how it works, including the HTTP API:
[TECHNICAL.md](TECHNICAL.md). The driver's signing pipeline:
[docs/driver-signing.md](docs/driver-signing.md).

## License

Source [MPL-2.0](LICENSE). Released binaries: free to install and use,
no redistribution or modification — [LICENSE-BINARIES.md](LICENSE-BINARIES.md).

Driver scaffold derives from Microsoft's sysvad sample (MIT); UPnP/SSDP
patterns from [swyh-rs](https://github.com/dheijl/swyh-rs) (MIT).
