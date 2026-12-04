# tvtunerlink

A fast, native desktop app for watching live TV from an **HDHomeRun** network tuner, on
macOS, Linux and Windows. Type the tuner's IP address, pick a channel, watch.

> **Unofficial.** tvtunerlink is an independent project. It is not affiliated with,
> endorsed by or supported by SiliconDust. HDHomeRun is a trademark of SiliconDust USA,
> Inc., used here only to describe compatibility.

## Features (0.3)
- **Controls** under the picture are two rows. The top row is the current program,
  full width. The bottom row holds the buttons in groups: stop, pause, ±10 seconds and
  a **LIVE** badge (red at live; when behind it reads **−1:05 Go live** and a click
  returns to live), then **CH** up and down with **Last** (the channel you came from),
  then **Record**. Next comes the channel playing and what's on next. On the right are
  **Guide**, **Recordings**, mute, volume, the audio track menu and full screen.
  Settings is a gear in the top right; About and Change tuner are inside it.
- **Now playing** is the top row. It runs from the start of the current program to
  the end, with the title and both clocks. Blue is the part you can watch or rewatch;
  the rest is gray. A line marks where playback is. Click or drag inside the blue to
  seek; it lands on a keyframe.
- **Watching a recording**: the top row becomes the whole recording, with the time
  played on the left and the length on the right. Click or drag anywhere to jump
  there (the time under the pointer shows first); ← / → move 10 seconds and Home goes
  to the start. It reads Paused, Finished, or Indexing… for a moment on an older
  file. The LIVE badge turns into **Back to live**.
- **Guide** (G) opens a drawer above the controls, the width of the window: every
  channel against time from the current half hour, as many hours as fit. Double-click
  a program to watch that channel; right-click it to record once or every week.
  **Recordings** is the drawer's other tab, in three parts: Recording now, Upcoming
  and Finished. Each row has the channel, title, date and time, length, size and
  status. The header shows the count, the space used and the space free. Each state
  has its buttons: **Stop** while it records (the file so far is kept), **Cancel**
  before it starts, and **Play** once it's done. A partly watched show offers
  **Resume 23:10** and **Start over** and shows a thin progress bar. **Delete** asks
  first, then removes the file. Unwatched shows are marked New. Esc or the button
  again closes the drawer.
- **Record** takes the program on now: it is named after the show and stops when the
  guide says the show ends (2 minutes late). With no guide data it records an hour.
- **Resume**: where you stopped is saved every few seconds and when you leave. Near
  the end, the recording counts as watched.
- **Channel list** rows show the number, name, what's on now, HD and a star. The
  codec is in the row's hover text.
- **While recording**: the channel row shows a red dot, and on that channel the
  Record button reads **Stop recording**: one click stops it and keeps the file.
  Closing the window asks before it stops the capture and keeps the file saved so far.
- **Channel scan** lives in Settings. The first time a tuner has no channels, the app
  asks once whether to scan. A scan that is already running shows its percent in the
  top bar.
- **Minimized**: sound keeps playing, and scheduled recordings still start and stop.
  The picture catches up when the window comes back.

## Features (0.2)
- **Pause and rewind** the channel you're watching, up to 30 minutes. The buffer is a
  series of short files; the oldest is deleted when the window is full, so the cap
  holds on any filesystem. Space pauses. Left and Right jump about 10 seconds to the
  preceding keyframe and play from there at normal speed. Live sits about a second
  and a half behind the broadcast. If the buffer fills while paused, it stops and
  says "Buffer full" rather than erasing where you paused. It also stops growing if
  the disk would drop under 1 GB free.
- **Record** while the app is open: the channel you're watching shares that capture;
  another channel needs a free tuner and will not kick you off the one you just
  started. A slot starts 30 seconds early and ends 2 minutes late. Quitting the app
  misses anything that comes due. Finished recordings play from Guide.
- **Program guide** from SiliconDust (about 3 days of listings, no account upgrade).
  The channel row shows what's on now; Guide lists now and upcoming for the selected
  channel, and a program can be scheduled. The guide is cached and only refreshed
  when it's older than 12 hours. If the guide can't be fetched, live TV still works.

## Features (0.1.x)
- **Connect by IP** (or `host:port`): no network discovery needed, so it works over a
  VPN or across subnets. The address is remembered.
- **Channel list** from the tuner, with HD and codec tags, search, and favorites (the
  star is stored on the tuner) with a favorites-only filter.
- **Live playback in the window**: MPEG-2 and H.264 video, AC-3 audio (5.1 mixed down to
  stereo), hardware video decoding where the graphics card supports it, software
  otherwise, and deinterlacing to full field rate (1080i/480i → 59.94 fps).
- **Lip sync**: the picture follows the sound card's clock. An *Audio delay* setting
  helps with Bluetooth or AirPlay speakers.
- **Audio tracks**: switch language or described video (key `A`).
- Clear messages for *tuning*, *no signal*, *both tuners in use* (with what each tuner is
  showing, retried automatically) and *stream lost* (retried).
- **Channel scan** (Settings → *Scan channels*): pick Antenna or Cable, confirm, and watch
  progress and channels found; stop it if needed; the list reloads at the end. A scan
  replaces the tuner's lineup and stops everything playing on the tuner, so the app asks
  first. The first time a tuner has no channels, the app offers to scan.
- Launch opens the channel list; nothing plays until you pick a channel, so no tuner is
  taken that a recording elsewhere might need.

Captions, discovery across the LAN, a background recording service, series passes,
the paid 14-day guide, and copy-protected channels are not in this release.

## Keys
| Key | Action |
|---|---|
| ↑ / ↓, PgUp / PgDn | channel up / down (through the list as shown) |
| Enter, double-click | play the selected channel |
| digits, `.`, Enter | tune a channel number, e.g. `7` `.` `1` ⏎ |
| Backspace | back to the previous channel |
| Space | pause / resume |
| ← / → | jump about 10 seconds back / forward (live TV and recordings) |
| Home | start of the recording |
| M, + / − | mute, volume |
| A | next audio track |
| F, double-click the picture | full screen (Esc leaves) |
| S | stop |
| G | guide (Esc closes) |
| Ctrl/⌘ + F | search |

## Install
Downloads are on the [releases page](https://github.com/mruiz42/tvtunerlink/releases).

- **macOS** (Apple Silicon): unzip, move `tvtunerlink.app` to Applications. The app is
  ad-hoc signed, so the first launch needs right-click → Open. macOS asks for **Local
  Network** access the first time; allow it, or the app can't reach the tuner (System
  Settings → Privacy & Security → Local Network).
- **Linux** (x86-64): unpack the `.tar.gz` and run `tvtunerlink` (its FFmpeg libraries are
  in `lib/` beside it). Arch Linux: `tvtunerlink-bin` or `tvtunerlink-git` from the AUR.
  Hardware decoding uses VA-API (`intel-media-driver`, `libva-mesa-driver` or
  `libva-nvidia-driver`).
- **Windows** (x86-64): unzip and run `tvtunerlink.exe`. Windows builds are made by CI
  but **not yet tested on real hardware**; reports are welcome.

## Logs
Each launch writes a log (the last one is kept as `tvtunerlink.prev.log`):
`~/Library/Logs/tvtunerlink` (macOS), `~/.local/state/tvtunerlink` (Linux),
`%LOCALAPPDATA%\tvtunerlink\logs` (Windows). **Logs contain your tuner's address**;
check before attaching one to an issue. If playback stutters, start the app with
`TVTUNERLINK_STATS=1` set. The log then gets a line every 10 s with the UI frame time
and the pictures shown, late and skipped, which shows where the time goes.

Recordings and the guide cache live beside that, in the app data folder:
`~/Library/Application Support/tvtunerlink` (macOS), `~/.local/state/tvtunerlink` (Linux),
`%LOCALAPPDATA%\tvtunerlink` (Windows). Each recording is a `.ts` file plus a `.json`
sidecar and a `.idx` keyframe index (rebuilt if it is missing or out of date). `TVTUNERLINK_STATE` overrides the folder.

## Building
Rust 1.95+, and FFmpeg 9.x development files (headers and shared libraries; LGPL builds
are enough).

```sh
cargo build --release -p tvtunerlink
# or against the same minimal LGPL FFmpeg the releases bundle:
ci/ffmpeg/build.sh ffmpeg-dist && FFMPEG_DIR=$PWD/ffmpeg-dist cargo build --release
```

Debug switches: `TVTUNERLINK_HWACCEL=vaapi|cuda|videotoolbox|d3d11va|dxva2|none`,
`TVTUNERLINK_DEINTERLACE=off`, `RUST_LOG=debug`.

### Tests
Everything runs against an in-repo fake tuner (`crates/fake-tuner`), never a real one.

```sh
ci/make-test-clips.sh testdata/clips      # needs an ffmpeg CLI with libx264
TVTUNERLINK_REQUIRE_CLIPS=1 cargo test --workspace
ci/e2e.sh                                 # the GUI against the fake tuner (needs a display)
```

## Layout
- `crates/core`: the tuner's HTTP API and the live stream client (no GUI, no FFmpeg)
- `crates/video`: MPEG-TS demux, decoding, deinterlacing, A/V sync, the player
- `crates/app`: the GUI (eframe/egui with a wgpu NV12 renderer, rodio for sound)
- `crates/fake-tuner`: the test fixture

## License
GNU Affero General Public License v3.0 or later (`LICENSE`). Third-party notices,
including the bundled FFmpeg (LGPL-2.1-or-later) and fonts, are in `NOTICE.md`.
