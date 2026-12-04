<div align="center">

<img src="assets/tvtunerlink.png" width="88" alt="tvtunerlink icon">

# tvtunerlink

Live TV from your HDHomeRun, right on your computer.

Pick a channel and you're watching. Pause, jump back, open the guide,
or record the show that's on.

[![Latest release](https://img.shields.io/github/v/release/mruiz42/tvtunerlink?label=release&color=2ea44f)](https://github.com/mruiz42/tvtunerlink/releases)
[![License: AGPL-3.0](https://img.shields.io/badge/license-AGPL--3.0-blue)](LICENSE)
[![macOS](https://img.shields.io/badge/macOS-Apple%20Silicon-111111)](https://github.com/mruiz42/tvtunerlink/releases)
[![Linux](https://img.shields.io/badge/Linux-x86__64-f05a28)](https://github.com/mruiz42/tvtunerlink/releases)
[![Windows](https://img.shields.io/badge/Windows-x86__64-0078d4)](https://github.com/mruiz42/tvtunerlink/releases)

</div>

> **Unofficial.** tvtunerlink is an independent project. It is not affiliated with,
> endorsed by, or supported by SiliconDust. HDHomeRun is a trademark of SiliconDust USA,
> Inc., used here only to say which tuners the app works with.

<p align="center">
  <img src="assets/readme/watching.png" width="920" alt="tvtunerlink playing a channel. The channel list is on the left, the picture fills the window, and the show on now sits in the bar underneath.">
  <br>
  <em>Your channels come from your tuner. The photos are public domain.</em>
</p>

<p align="center">
  <img src="assets/readme/guide.png" width="920" alt="The guide open under the picture: each channel has a row of shows across the next few hours, with a red line at the current time.">
</p>

The photos are public domain ([CC0](https://creativecommons.org/publicdomain/zero/1.0/)): a [surfer inside a wave](https://commons.wikimedia.org/wiki/File:Surfer_under_a_wave_(Unsplash).jpg) by Jeremy Bishop, and a [night match](https://commons.wikimedia.org/wiki/File:Soccer_at_night_(Unsplash).jpg) by Abigail Keenan.

## Get started

1. [Download](https://github.com/mruiz42/tvtunerlink/releases) the app for your computer.
2. Type the tuner's address. That's the IP address on the tuner's screen, or in the
   SiliconDust app. The address is remembered.
3. Pick a channel. Nothing plays until you do, so the app won't take a tuner that
   something else might need.

It works on a normal home network, and also when you type an address on another
subnet or over a VPN.

## Watch

- The list shows the channel number, the name, and what's on right now. Star a
  channel to keep it as a favorite. The star is saved on the tuner. **Favorites**
  shows only those.
- Search the list by number or name.
- Pause with the button or the Space bar. Left and Right jump about 10 seconds.
  You can go back through roughly the last 30 minutes of the channel you're on.
- The bar under the picture is the show that's on. Blue is the part you can still
  watch. Click or drag inside the blue to jump back.
- The red **LIVE** badge means you're caught up. When you're behind, it shows how
  far, and a click returns you to live.
- **Last** goes back to the channel you came from. The up and down arrows move
  through the list.
- Switch the audio language from the menu on the right, or press A.
- Sound keeps playing if you minimize the window. A recording of the channel you're
  watching keeps going, and a scheduled recording still starts and stops.
- If both tuners are already in use, the app tells you what each one is doing and
  tries again on its own. A weak signal and a lost stream are explained the same way.
- A channel the tuner marks as copy-protected is shown, and won't play.
- The first time a tuner has no channels, the app asks if you want to scan. You can
  also scan later from Settings.

## Guide

Press **Guide**, or the G key. Every channel lines up against the clock, starting
from the current half hour.

Double-click a show to watch that channel. Right-click it to record it once, or
every week. The listings cover about the next three days and refresh on their own.
You don't need an account. If the guide can't be loaded, live TV still works.

Esc, or the Guide button again, closes it.

## Record

**Record** takes the show that's on now, names it after the show, and stops when
the guide says the show ends. On that channel the button changes to **Stop
recording**, and the channel row gets a red dot. One click stops it and keeps
what was recorded.

**Recordings**, the other tab in the same drawer, is split into what's recording
now, what's coming up, and what's finished.

- Stop a recording that's in progress. The file so far is kept.
- Cancel one that hasn't started.
- Play a finished one. If you left partway through, **Resume** picks up there, and
  **Start over** begins at the beginning.
- While a recording plays, the bar covers the whole file. Click or drag to jump.
  **Back to live** returns you to the tuner.
- Delete asks first.

The app has to be running for a recording to start. Minimizing the window is fine:
a scheduled recording still starts and stops. Quitting misses one that hasn't
started. Closing the window while something is recording asks first, and keeps the
file saved so far.

Recordings are saved on this computer:

- macOS: `~/Library/Application Support/tvtunerlink`
- Linux: `~/.local/state/tvtunerlink`
- Windows: `%LOCALAPPDATA%\tvtunerlink`

## Keys

| Key | What it does |
|---|---|
| ↑ / ↓, Page Up / Page Down | Channel up and down |
| Enter, or double-click | Play the selected channel |
| Digits, then Enter | Tune a number, such as `7` `.` `1` |
| Backspace | Previous channel |
| Space | Pause and resume |
| ← / → | Jump about 10 seconds |
| Home | Start of a recording |
| M, + / − | Mute and volume |
| A | Next audio track |
| F, or double-click the picture | Full screen. Esc leaves it |
| S | Stop |
| G | Guide. Esc closes it |
| Ctrl or ⌘ + F | Search channels |

## Download

Builds are on the [releases page](https://github.com/mruiz42/tvtunerlink/releases).

**Mac** (Apple Silicon). Unzip, and move `tvtunerlink.app` to Applications. The
first time, right-click the app and choose Open. macOS will also ask for Local
Network access. Allow it, or the app can't reach the tuner. That's under System
Settings → Privacy & Security → Local Network.

**Linux** (64-bit). Unpack the archive and run `tvtunerlink`. On Arch Linux,
`tvtunerlink-bin` and `tvtunerlink-git` are in the AUR.

**Windows** (64-bit). Unzip and run `tvtunerlink.exe`. These builds are produced
automatically and have not been tried on a Windows PC yet. Reports are welcome.

## If something looks wrong

The app keeps a log from the last couple of launches, next to your recordings.
The log includes your tuner's address, so glance at it before you post it with a
bug report. The exact folders, and how to build the app yourself, are in
[DEVELOPMENT.md](DEVELOPMENT.md).

Captions, finding tuners on the network by itself, recording after you quit, the
longer paid guide, and playing copy-protected channels are not in this version.

## Building it yourself

See [DEVELOPMENT.md](DEVELOPMENT.md) for how to build, run the tests, and where the
code lives.

## License

[GNU Affero General Public License v3.0](LICENSE) or later. Third-party notices,
including FFmpeg and the fonts, are in [NOTICE.md](NOTICE.md).
