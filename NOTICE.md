# Notices

tvtunerlink is licensed under the GNU Affero General Public License v3.0 or later
(see `LICENSE`).

tvtunerlink is an independent, unofficial project. It is not affiliated with, endorsed
by or supported by SiliconDust. "HDHomeRun" is a trademark of SiliconDust USA, Inc., and
is used here only to describe compatibility.

## Third-party code

### FFmpeg (shipped as shared libraries in release builds)

Release builds include FFmpeg libraries (`libavcodec`, `libavformat`, `libavfilter`,
`libavutil`, `libswscale`; on Windows every DLL of the build below), licensed under the
**GNU Lesser General Public License v2.1 or later**. They are dynamically linked and can
be replaced with your own build.

- **Linux and macOS:** FFmpeg 9.1, built from the official source release
  <https://ffmpeg.org/releases/ffmpeg-9.1.tar.xz> (SHA-256
  `1a4d394ae63d190a526cd052eb4415c156b5c5e2df37efab41a7de0b8fde2433`) by
  `ci/ffmpeg/build.sh`. That script contains the exact configuration used. No GPL or
  non-free components are enabled.
- **Windows:** the LGPL shared build `ffmpeg-n9.0.2-39-g7adfbe40dc-win64-lgpl-shared-9.0`
  from <https://github.com/BtbN/FFmpeg-Builds> (release `autobuild-2026-10-31-12-59`).
  Its license file is included as `FFMPEG-LICENSE.txt`, and its source is available from
  that project and from <https://git.ffmpeg.org/ffmpeg.git>.
- **AUR `tvtunerlink-git`:** builds against Arch Linux's own `ffmpeg` package, which is
  licensed GPL-3.0 (it enables GPL components). The combination is distributed by
  nobody: it is built on the user's machine. AGPL-3.0 and GPL-3.0 are compatible.

### Fonts (built into the binary by egui)

- **Ubuntu Light**: Ubuntu Font Licence 1.0 (Canonical Ltd.)
- **Hack**: MIT License, with parts under the Bitstream Vera License
- **emoji-icon-font**: MIT License
- **egui-icons**: MIT License

The license texts ship with the `epaint_default_fonts` crate 0.37.0.

### Rust crates

Other dependencies are Rust crates under their own licenses (mostly MIT / Apache-2.0;
`ffmpeg-next` is WTFPL), listed in `Cargo.lock`.
