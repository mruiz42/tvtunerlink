# tvtunerlink

A fast, native desktop app for watching live TV from an **HDHomeRun** network tuner, on
macOS, Linux and Windows. Type the tuner's IP address, pick a channel, watch.

> **Unofficial.** tvtunerlink is an independent project. It is not affiliated with,
> endorsed by or supported by SiliconDust. HDHomeRun is a trademark of SiliconDust USA,
> Inc., used here only to describe compatibility.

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
- **Channel scan** (top bar → *Scan channels*): pick Antenna or Cable, confirm, and watch
  progress and channels found; stop it if needed; the list reloads at the end. A scan
  replaces the tuner's lineup and stops everything playing on the tuner, so the app asks
  first.
- Launch opens the channel list; nothing plays until you pick a channel, so no tuner is
  taken that a recording elsewhere might need.

0.1.x is the finished watch-and-scan release. Larger ideas (program guide, recording, live
pause/rewind, captions) are not part of this line.

## Keys
| Key | Action |
|---|---|
| ↑ / ↓, PgUp / PgDn | channel up / down (through the list as shown) |
| Enter, double-click | play the selected channel |
| digits, `.`, Enter | tune a channel number, e.g. `7` `.` `1` ⏎ |
| Backspace | back to the previous channel |
| M, + / − | mute, volume |
| A | next audio track |
| F, double-click the picture | full screen (Esc leaves) |
| S | stop |
| Ctrl/⌘ + F | search |

## Install
Downloads are on the [releases page](https://github.com/mruiz42/tvtunerlink/releases).

- **macOS** (Apple Silicon): unzip, move `tvtunerlink.app` to Applications. The app is
  ad-hoc signed, so the first launch needs right-click → Open. macOS asks for **Local
  Network** access the first time; allow it, or the app can't reach the tuner (System
  Settings → Privacy & Security → Local Network).
- **Linux** (x86-64): unpack the `.tar.gz` and run `tvtunerlink` (its FFmpeg libraries are
  in `lib/` beside it). Arch Linux: `tvtunerlink-bin` or `tvtunerlink-git` from the AUR
  (publishing `tvtunerlink-bin` needs the repo secret `AUR_SSH_KEY`; the v0.1.0 AUR push
  failed without it — see `packaging/aur/README.md`). Hardware decoding uses VA-API
  (`intel-media-driver`, `libva-mesa-driver` or `libva-nvidia-driver`).
- **Windows** (x86-64): unzip and run `tvtunerlink.exe`. Windows builds are made by CI
  but **not yet tested on real hardware**; reports are welcome.

## Logs
Each launch writes a log (the last one is kept as `tvtunerlink.prev.log`):
`~/Library/Logs/tvtunerlink` (macOS), `~/.local/state/tvtunerlink` (Linux),
`%LOCALAPPDATA%\tvtunerlink\logs` (Windows). **Logs contain your tuner's address**;
check before attaching one to an issue.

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
