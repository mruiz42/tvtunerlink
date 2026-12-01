#!/usr/bin/env bash
# Build the minimal, LGPL-only, shared FFmpeg that tvtunerlink ships with:
#   - MPEG-TS demuxing (fed by the app through custom I/O, so no network or protocols)
#   - MPEG-2 / H.264 video and AC-3 / E-AC-3 / AAC audio decoding
#   - the bwdif deinterlacer (libavfilter) with the few filters around it
#   - the platform's hardware decoder (VA-API on Linux, VideoToolbox on macOS)
# Windows uses a prebuilt LGPL build instead (see .github/workflows/build.yml).
#
# Never add --enable-gpl or --enable-nonfree here: the shipped libraries must stay LGPL.
#
# Usage: ci/ffmpeg/build.sh <install-prefix>
# Env:   FFMPEG_WORK=<dir>  reuse a download/build directory (default: a temp dir)
set -euo pipefail

VERSION=9.1
# ffmpeg-9.1.tar.xz, verified against FFmpeg's release signing key
# (FCF9 86EA 15E6 E293 A564 4F10 B432 2F04 D676 58D8).
SHA256=1a4d394ae63d190a526cd052eb4415c156b5c5e2df37efab41a7de0b8fde2433

PREFIX="${1:?usage: build.sh <install-prefix>}"
mkdir -p "$PREFIX"
PREFIX="$(cd "$PREFIX" && pwd)"
WORK="${FFMPEG_WORK:-$(mktemp -d)}"
mkdir -p "$WORK"
cd "$WORK"

tarball="ffmpeg-$VERSION.tar.xz"
[ -f "$tarball" ] || curl -sSfLO "https://ffmpeg.org/releases/$tarball"
if command -v sha256sum >/dev/null; then
    echo "$SHA256  $tarball" | sha256sum -c -
else
    echo "$SHA256  $tarball" | shasum -a 256 -c -
fi
rm -rf "ffmpeg-$VERSION"
tar xf "$tarball"
cd "ffmpeg-$VERSION"

# FFmpeg embeds its configure line (including --prefix) in the libraries, so configure
# with a neutral prefix and stage the install: no local build path ends up in a release.
NEUTRAL_PREFIX=/opt/tvtunerlink/ffmpeg
args=(
    --prefix="$NEUTRAL_PREFIX"
    --enable-shared --disable-static
    --disable-programs --disable-doc --disable-debug --disable-network
    # Only what we ask for below: no external libraries, so the result stays LGPL and small.
    --disable-autodetect --disable-everything
    # libavfilter is needed for bwdif; swresample isn't (the AC-3 decoder downmixes itself).
    --disable-avdevice --disable-swresample
    --enable-decoder=mpeg2video,h264,ac3,eac3,aac
    --enable-parser=mpegvideo,h264,ac3,aac
    --enable-demuxer=mpegts
    # bwdif only takes planar YUV: `format` + `scale` convert hardware NV12 frames first.
    --enable-filter=buffer,buffersink,format,scale,bwdif
)
case "$(uname -s)" in
    Linux)
        # MPEG-2 tries VA-API first too (falls back to software when the GPU lacks it).
        args+=(--enable-vaapi --enable-hwaccel=h264_vaapi,mpeg2_vaapi)
        jobs="$(nproc)"
        ;;
    Darwin)
        # No mpeg2_videotoolbox: Apple Silicon has no MPEG-2 hardware decoder.
        args+=(--enable-videotoolbox --enable-hwaccel=h264_videotoolbox
               --install-name-dir=@rpath)
        jobs="$(sysctl -n hw.ncpu)"
        ;;
    *)
        echo "unsupported OS: $(uname -s)" >&2
        exit 1
        ;;
esac
if [ "$(uname -m)" = "x86_64" ] && ! command -v nasm >/dev/null; then
    echo "warning: nasm not found; building without assembly (slower software decoding)" >&2
    args+=(--disable-x86asm)
fi

./configure "${args[@]}"
make -j"$jobs"
stage="$WORK/stage"
rm -rf "$stage"
make install DESTDIR="$stage"
cp -R "$stage$NEUTRAL_PREFIX"/. "$PREFIX"/
echo "FFmpeg $VERSION installed to $PREFIX"
