# Developing tvtunerlink

Notes for building, testing, and finding files. The [README](README.md) is the
guide for people using the app.

## Building

Rust 1.95 or newer, and FFmpeg 9.x development files (headers and shared libraries).
An LGPL build of FFmpeg is enough.

```sh
cargo build --release -p tvtunerlink
```

To link the same minimal LGPL FFmpeg the releases bundle:

```sh
ci/ffmpeg/build.sh ffmpeg-dist && FFMPEG_DIR=$PWD/ffmpeg-dist cargo build --release
```

Debug switches:

- `TVTUNERLINK_HWACCEL=vaapi|cuda|videotoolbox|d3d11va|dxva2|none`
- `TVTUNERLINK_DEINTERLACE=off`
- `RUST_LOG=debug`
- `TVTUNERLINK_STATS=1` logs UI frame time, pictures shown, late and skipped, and
  audio underruns every 10 seconds

Playback uses MPEG-2 and H.264 video, and AC-3 audio mixed down to stereo.
Hardware video decoding is used when the graphics card supports it, and software
decoding otherwise. Interlaced channels (1080i and 480i) are deinterlaced to full
field rate. The picture follows the sound card's clock. **Audio delay** in Settings
is there for Bluetooth and AirPlay speakers.

On Linux, hardware decoding uses VA-API (`intel-media-driver`, `libva-mesa-driver`,
or `libva-nvidia-driver`).

## Tests

Tests run against the in-repo fake tuner (`crates/fake-tuner`), never a real one.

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

## Logs and saved files

Each launch writes a log, and keeps the previous one as `tvtunerlink.prev.log`:

- macOS: `~/Library/Logs/tvtunerlink`
- Linux: `~/.local/state/tvtunerlink`
- Windows: `%LOCALAPPDATA%\tvtunerlink\logs`

Logs contain the tuner's address.

Recordings and the guide cache live in the app data folder:

- macOS: `~/Library/Application Support/tvtunerlink`
- Linux: `~/.local/state/tvtunerlink`
- Windows: `%LOCALAPPDATA%\tvtunerlink`

Each recording is a `.ts` file plus a `.json` sidecar and a `.idx` keyframe index.
The index is rebuilt if it is missing or out of date. `TVTUNERLINK_STATE` overrides
the data folder.

The rewind buffer is a series of short files. The oldest is deleted when the window
is full (about 30 minutes), so the cap holds on any filesystem. It is deleted when
you change channel or stop, and it will not grow if the disk would drop under 1 GB
free. Live playback stays about a second and a half behind the newest bytes, so a
burst from the tuner has somewhere to land. Seeks land on a keyframe.
