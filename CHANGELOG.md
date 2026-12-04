# Changelog

## 0.3.0 (Unreleased)

The picture controls, the current program on the bar, and a time-grid guide in the
channel list. Recordings that are already running ask before the window closes.

- **Controls**: one row of icon buttons (36×36) with the old words as hover text. The
  keys are unchanged. A gap separates playback from record and the channel buttons.
  Mute, a fixed-width volume slider, the audio menu, and full screen are at the
  right. Settings is a small gear at the top right.
  About and Change tuner moved into Settings.
- **Now playing**: the block between the icons and the volume controls is the
  current program, from its start clock to its end clock, with the title clipped
  inside. Blue is the rewind buffer (what you can watch or rewatch). Gray is the
  rest of the show. A line marks playback: on the right edge of the blue when live,
  inside the blue when behind. Click or drag inside the blue seeks and snaps to the
  preceding keyframe. **Up next** is the following title. Hover says **Live** or
  **Behind 1:05**. Paused, buffer full, and disk almost full stay as a note on the
  block. A recording file says Playing or Paused and does not seek.
- **Guide**: next to Favorites. It widens the channel list into a grid of program
  blocks, from 30 minutes ago through the next two hours. The half-hour ruler stays
  put while the channels scroll, and a line marks now. Click a block or the channel
  name to select; double-click plays. Right-click a block to record it once or every
  week. Finished
  recordings still play from the list at the bottom.
- **Recording**: a red dot sits on the channel being recorded, in the list and on the
  record icon while that channel is on screen. Closing the window during a recording
  asks first. Quitting stops the capture, syncs the partial file, and marks the slot
  done. A recording that has not started does not ask.
- **Minimized**: sound keeps playing when the window is minimized, and a recording
  of the channel on screen keeps growing. Pictures the window is not drawing are
  dropped so the reader keeps moving through the rewind buffer.
- **Scan**: Scan channels is in Settings and still asks before it replaces the lineup.
  The first time a connected tuner has no channels, the app offers to scan; dismissing
  that, or finishing a scan, means it won't ask again. A tuner that already has
  channels is not asked. While a scan is running, the top bar shows the percent.

## 0.2.0 (Unreleased)

Rewind, recording, and a program guide. The app still has to be open for a recording to run.

- **Rewind buffer**: the last 30 minutes of the channel you're watching, as short
  files deleted from the front once the window is full. Space pauses (the buffer
  keeps filling until it's full, then it stops and says so). Left/Right jump about
  10 seconds to the preceding keyframe and play from there at normal speed. Live
  playback stays about 1.5 seconds behind the newest bytes. The buffer is deleted
  when you change channel or stop, and it won't grow if the disk would drop under
  1 GB free.
- **Recording**: record the channel you're watching (one capture), or another channel
  when a tuner is free. A recording never takes the tuner away from a channel you just
  started. Starts 30 seconds early and ends 2 minutes late. The file is
  `{recordings}/{id}.ts` plus a JSON sidecar. Play a finished one from Guide.
  Quit the app and a slot that comes due is marked missed.
- **Guide**: SiliconDust's XMLTV listings (about 3 days; the paid 14-day guide is not
  used), cached and refreshed when older than 12 hours. The channel row shows what's
  on now. Guide lists now and upcoming for the selected channel; pick one to schedule
  it. If the guide request fails, live TV still works.

## 0.1.1 (Unreleased)

Polish for the finished 0.1 watch-and-scan product:

- App window icon (embedded) and packaging icons for macOS `.app` / Linux desktop entries.
- README: 0.1.x framed as the finished watch+scan release (no “coming next” roadmap).
- Windows “not yet tested on real hardware” caveat kept until a smoke pass is recorded.

## 0.1.0 (2026-12-02)

First release: watch live TV.

- Connect to an HDHomeRun tuner by IP address (remembered).
- Channel list with search, favorites (kept on the tuner) and a favorites filter.
- Embedded playback of MPEG-2 and H.264 with AC-3 audio (5.1 to stereo), hardware
  decoding with software fallback, deinterlacing at field rate, and lip sync led by the
  audio clock with an audio-delay setting.
- Audio-track picker (languages, described video), volume, mute, full screen, channel
  up/down, typed channel numbers and the previous-channel key.
- Clear tuning, no-signal, tuners-busy (with automatic retry) and stream-lost states.
- Channel scan: source pick, a confirmation (the scan replaces the lineup), progress and
  channels found, stop, and the list reloaded when it ends.
- macOS, Linux and Windows builds (Windows not hardware-tested); AUR packages
  `tvtunerlink-bin` and `tvtunerlink-git`.

tvtunerlink is unofficial and not affiliated with SiliconDust.
