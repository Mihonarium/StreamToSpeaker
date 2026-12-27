# Stream To Speaker: the app

The Rust program behind Stream To Speaker, `stream-to-speaker.exe`: its
window and the panel by the clock, the speakers' protocols (UPnP, AirPlay,
Sendspin), the stream UPnP speakers fetch, the phone page and the HTTP API.
How to use it is in the [README](../README.md); how it works and how the
driver and the installer are built, in [TECHNICAL.md](../TECHNICAL.md).

> The Rust **library crate** is named `stream_to_speaker`; the **binary** is
> `stream-to-speaker`. User-visible strings say "Stream To Speaker".

## Build

With Rust 1.88 or later:

```powershell
cd service
cargo build --release
```

The program is `target\release\stream-to-speaker.exe`. It reads the sound
through the app's own driver; [TECHNICAL.md](../TECHNICAL.md#building-from-source)
says how to build and install it. Without the driver, the default
`--source auto` falls back to Windows' loopback capture.

## Run

```powershell
# The window and the icon by the clock: the usual way to run it.
.\target\release\stream-to-speaker.exe

# Without a window, for a service or a terminal. In a terminal it offers a
# numbered list of speakers; otherwise it goes on with the place chosen last.
.\target\release\stream-to-speaker.exe --headless
.\target\release\stream-to-speaker.exe --headless --no-interactive

# Play on a particular speaker (any kind), by part of its name or its
# address, as soon as it is found
.\target\release\stream-to-speaker.exe --player "Living Room"
.\target\release\stream-to-speaker.exe --player 192.168.1.50

# Search for speakers, print them and exit
.\target\release\stream-to-speaker.exe --list-speakers

# Read the sound through the driver only (an error if it isn't installed)
.\target\release\stream-to-speaker.exe --source driver

# Loopback capture of a particular Windows output, by part of its name
.\target\release\stream-to-speaker.exe --source wasapi-loopback --device "Speakers"

# A 440 Hz test tone instead of the PC's sound, for testing the network side
.\target\release\stream-to-speaker.exe --source sine

# No search for UPnP or Sendspin speakers. The stream is still served, at
# http://<this PC>:5901/stream.raw, for a player you point at it yourself:
# a player on this PC at any time; a player on another device only while a
# speaker is playing, and not when Settings is set to block other devices
# (a refused player gets a 403).
.\target\release\stream-to-speaker.exe --no-discovery --port 5901
```

Every option: `--help`, or the [README](../README.md#command-line). The HTTP
API: [TECHNICAL.md](../TECHNICAL.md#http-api).
