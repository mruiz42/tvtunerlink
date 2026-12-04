# Changelog

## 0.3.0 (Unreleased)

The picture controls, the current program on the bar, and a time-grid guide in the
channel list. Recordings that are already running ask before the window closes.

- **Controls**: two rows. The current program runs full width on top. Below it are
  the buttons in groups with dividers: playback and a **LIVE** badge (red at live,
  **−1:05 Go live** when behind, a click jumps back), **CH** up and down with **Last**
  (labelled with the channel it returns to), and **Record** (a red dot; it reads
  Recording while it runs). Then comes the channel playing with what's on next, and on
  the right **Guide**, **Recordings**, mute, volume, the audio menu, and full screen.
  The LIVE badge keeps one width so nothing after it moves. The keys are unchanged.
  Settings is a small gear at the top right; About and Change tuner moved into it.
- **Now playing**: the top row is the current program, from its start clock to its
  end clock, with the title inside. Blue is the rewind buffer (what you can watch or
  rewatch). Gray is the rest of the show. A line marks playback. Click or drag inside
  the blue seeks and snaps to the preceding keyframe. Paused, buffer full, and disk
  almost full show as a note on it.
- **Recordings seek**: a finished recording gets a keyframe index, built in the
  background and cached as `<id>.idx`. It gives the real length and makes the file
  seekable. While a recording plays, the top row covers the whole file, with elapsed
  time and length; click or drag anywhere (a tooltip shows the time under the pointer).
  ← / → move 10 seconds and Home goes to the start. A file that restarts its
  timestamps partway (a splice) still adds up to one timeline, and 33-bit PTS
  wraparound is handled. The end of the file reads Finished and holds the last frame
  instead of reporting a lost stream; Play starts it again. The LIVE badge becomes
  **Back to live**. The ring buffer and the file index now share one keyframe scanner.
- **Resume and watched**: the place you stopped is saved (every 10 s, on stop, on
  switching, on quit). Rows offer **Resume 0:12** and **Start over**. In the last
  tenth (at most 2 minutes) a recording counts as watched.
- **Recordings table**: Recording now, Upcoming and Finished sections. Columns are
  channel (number and name), title, date and time range, length, size, and status
  (New, Playing, Stopped at, Watched, Missed or Failed, with a progress bar). The
  header shows the count, total size and free space.
- **Delete** a finished, missed or failed recording after a confirmation. This removes
  the `.ts`, `.json` and `.idx`, and stops it first if it is playing.
- **Record the show**: Record uses the guide's current program for the name and the
  end time. Without guide data it records an hour named after the channel.
- `schedule.json` gains `channel_name`, `duration_secs`, `size_bytes`, `resume_secs`
  and `watched`. Older files still load.
- **Guide** (G): a drawer above the controls, the width of the window, so the video
  keeps its width. It shows every channel from the current half hour, as many half
  hours as fit (90 minutes to 6 hours), with a line at now. The ruler stays put while
  the channels scroll. Click a block or a channel name to select; double-click plays.
  Right-click a block to record it once or every week. **Recordings** is the
  drawer's other tab: a table of what's scheduled, recording, done, missed or failed,
  newest first. Each row has the button for its state: **■ Stop** while recording
  (keeps the file so far; a weekly one still comes back next week), **Cancel**
  before it starts, **▶ Play** when done (see Recordings table below). Esc closes the drawer.
- **Stop a recording**: on the channel being recorded, Record reads **Stop
  recording**. Before, a capture only ended at its end time or when the app quit.
- **Toasts** sit above the controls on one line instead of covering the buttons.
- **Channel list**: the title is truncated before the HD badge and the star, so they
  no longer draw over it. The codec moved to the row's hover text.
- **Recording**: a red dot sits on the channel being recorded, in the list and on the
  record icon while that channel is on screen. Closing the window during a recording
  asks first. Quitting stops the capture, syncs the partial file, and marks the slot
  done. A recording that has not started does not ask.
- **Scan**: Scan channels is in Settings and still asks before it replaces the lineup.
  The first time a connected tuner has no channels, the app offers to scan; dismissing
  that, or finishing a scan, means it won't ask again. A tuner that already has
  channels is not asked. While a scan is running, the top bar shows the percent.

### Fixed
- **Choppy picture**: the channel list, the bar and the guide drawer looked up the
  guide by scanning and sorting all three days of listings, for every channel, on
  every frame. With a full lineup that took milliseconds per frame on the UI thread,
  and the picture judders when frames are missed. With 80 channels the list's
  "on now" alone took 2.4 ms per frame; a per-channel index built on first use takes
  15 µs.
- **Choppy picture**: live TV (through the rewind buffer) and recordings decoded a
  picture, then waited for the window to take it, retrying only every 30 ms. That's
  nearly two frames at 60 fps, which used up the half second of decoded pictures held
  ahead. It now retries every 3 ms.
- **Sound stops when minimized**: a minimized window takes no pictures. The decoder
  waited for it, so the demuxer and the sound stopped too. Now a picture that is
  already late, or that nothing has taken for 250 ms, is skipped (not while paused),
  so sound and the stream go on. The pictures left from while it was hidden are
  dropped on return instead of being taken for a timestamp jump, which flushed the
  sound.
- **Recordings while minimized**: the schedule, playback and progress saves ran only
  while the window drew. They now run in eframe's logic step, which keeps going (about
  10 times a second) while the window is minimized or hidden. A scheduled recording
  starts and stops on time either way.
- **No sound device**: nothing drained the sound, so disk-backed playback filled its
  buffer and froze on the first second of picture. Without a device the sound is now
  consumed silently in real time, and the picture plays.
- `TVTUNERLINK_STATS=1` logs, every 10 s while playing, UI frame time (p50, p95, max),
  pictures shown, late and skipped, and how often the sound ran dry. It's also logged
  at debug level.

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
