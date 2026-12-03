# Changelog

## 0.1.1 (Unreleased)

Polish for the finished 0.1 watch-and-scan product:

- App window icon (embedded) and packaging icons for macOS `.app` / Linux desktop entries.
- README: 0.1.x framed as the finished watch+scan release (no “coming next” roadmap); AUR
  publish notes (`AUR_SSH_KEY`; v0.1.0 push failed without it).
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
