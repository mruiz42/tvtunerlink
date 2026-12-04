# Changelog

## 0.2.0 (2026-12-04)

The first release after 0.1.0: rewind, recording, and a program guide. Draft notes
for 0.1.1 and 0.3.0 were never released on their own, so they ship here. The app
still has to be open for a recording to run.

- **Rewind**: the last 30 minutes of the channel you're watching, as short files
  deleted from the front once the window is full. Space pauses (the buffer keeps
  filling until it's full, then it stops and says so). Left and Right jump about
  10 seconds to the preceding keyframe and play from there at normal speed. Live
  playback stays about 1.5 seconds behind the newest bytes. The buffer is deleted
  when you change channel or stop, and it won't grow if the disk would drop under
  1 GB free.
- **Minimized**: sound keeps playing when the window is minimized, and a recording
  of the channel on screen keeps growing. A picture the window hasn't taken for
  250 ms, or one already late on the sound, is dropped so the reader keeps moving
  through the rewind buffer (never while paused). When the window comes back, the
  pictures from while it was hidden are dropped as late, and the sound isn't cut.
  The schedule, playback and progress saves run in eframe's logic step, which keeps
  going while the window is hidden, so a scheduled recording starts and stops on
  time.
- **Controls**: two rows. The top row is the current program, full width, from its
  start clock to its end clock, with the title inside. Blue is the rewind buffer
  (what you can watch or rewatch); gray is the rest of the show. A line marks
  playback. Click or drag inside the blue to seek; it lands on a keyframe. Paused,
  buffer full, and disk almost full show as a note on it. The bottom row is grouped
  with dividers: stop, pause, ±10 seconds, and a **LIVE** badge (red at live,
  **−1:05 Go live** when behind, and a click jumps back). Then **CH** up and down
  with **Last** (labelled with the channel it returns to), and **Record**. Then the
  channel playing and what's on next. On the right: **Guide**, **Recordings**, mute,
  volume, the audio menu, and full screen. The LIVE badge keeps one width so nothing
  after it moves. Settings is a gear at the top right; About and Change tuner are
  inside it. Toasts sit above the controls on one line.
- **Guide** (G): SiliconDust's XMLTV listings (about 3 days; the paid 14-day guide
  is not used), cached and refreshed when older than 12 hours. It opens as a drawer
  above the controls, the width of the window, so the video keeps its width. Every
  channel from the current half hour, as many half hours as fit (90 minutes to 6
  hours), with a line at now. The ruler stays put while the channels scroll. Click
  a block or a channel name to select; double-click plays. Right-click a block to
  record it once or every week. Esc closes the drawer. If the guide request fails,
  live TV still works.
- **Recording**: Record uses the guide's current program for the name and the end
  time (2 minutes late). Without guide data it records an hour named after the
  channel. The channel you're watching shares that capture; another channel needs a
  free tuner and will not take the tuner away from a channel you just started. A
  scheduled slot starts 30 seconds early. On the channel being recorded, Record
  reads **Stop recording**: one click stops it and keeps the file so far, and a
  weekly recording still comes back next week. A red dot sits on that channel in
  the list. Closing the window during a recording asks first. Quitting stops the
  capture, syncs the partial file, and marks the slot done. A recording that has
  not started does not ask. Quit the app and a slot that comes due is marked missed.
  The file is `{recordings}/{id}.ts` plus a JSON sidecar.
- **Recordings**: the drawer's other tab, in Recording now, Upcoming, and Finished.
  Columns are channel, title, date and time, length, size, and status (New, Playing,
  Stopped at, Watched, Missed, or Failed), and the header shows the count, total
  size, and free space. A finished file gets a keyframe index, built in the
  background and cached as `<id>.idx`, so it has a real length and can be seeked.
  While it plays, the top row covers the whole file: click or drag anywhere, ← / →
  move 10 seconds, and Home goes to the start. The end reads Finished and holds the
  last frame. The LIVE badge becomes **Back to live**. Where you stopped is saved
  (every 10 seconds, on stop, on switching, and on quit); a row offers **Resume**
  and **Start over**, and the last tenth (at most 2 minutes) counts as watched.
  Delete asks first, then removes the `.ts`, `.json`, and `.idx`. An older
  `schedule.json` still loads.
- **Channel list**: the title is truncated before the HD badge and the star. The
  codec moved to the row's hover text.
- **Scan**: Scan channels is in Settings and asks before it replaces the lineup.
  The first time a connected tuner has no channels, the app offers to scan;
  dismissing that, or finishing a scan, means it won't ask again. While a scan is
  running, the top bar shows the percent.
- **Window**: an embedded app icon, and packaging icons for the macOS `.app` and
  Linux desktop entries.
- **Smooth playback**: guide lookups use a per-channel index built on first use.
  The list, the bar and the guide drawer ask on every frame, and scanning all three
  days of listings each time cost milliseconds per frame with a full lineup (with
  80 channels, 2.4 ms for the list alone; now 15 µs). The decoder retries a full
  picture queue every 3 ms instead of 30 ms.
- **No sound device**: the sound is consumed silently in real time, so the picture
  still plays (it used to freeze after the first second).
- `TVTUNERLINK_STATS=1` logs, every 10 s while playing, UI frame time (p50, p95,
  max), pictures shown, late and skipped, and how often the sound ran dry. It's also
  logged at debug level.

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
