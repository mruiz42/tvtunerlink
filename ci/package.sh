#!/usr/bin/env bash
# Build tvtunerlink in release mode against the minimal FFmpeg from ci/ffmpeg/build.sh and
# package it with those libraries:
#   Linux: dist/tvtunerlink-<ver>-linux-<arch>.tar.gz  (binary + lib/, found via $ORIGIN rpath)
#   macOS: dist/tvtunerlink-<ver>-macos-<arch>.zip     (tvtunerlink.app with Frameworks/)
#
# Every library in the prefix is copied (the prefix holds only what build.sh built), then
# the binary's linkage is checked: each FFmpeg library must resolve inside the package.
#
# Usage: ci/package.sh <ffmpeg-prefix> [out-dir]
set -euo pipefail

FF="$(cd "${1:?usage: package.sh <ffmpeg-prefix> [out-dir]}" && pwd)"
OUT="${2:-dist}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"

VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
ARCH="$(uname -m)"
[ "$ARCH" = "aarch64" ] && ARCH=arm64

export FFMPEG_DIR="$FF"
export CARGO_TARGET_DIR="$ROOT/target/dist"
# Keep local paths (home directory, checkout location) out of the binary.
REMAP="--remap-path-prefix=$HOME=~ --remap-path-prefix=$ROOT=tvtunerlink"

sha() { if command -v sha256sum >/dev/null; then sha256sum "$@"; else shasum -a 256 "$@"; fi; }
fail() { echo "package: $*" >&2; exit 1; }
docs=(LICENSE README.md NOTICE.md CHANGELOG.md)

case "$(uname -s)" in
Linux)
    export RUSTFLAGS="$REMAP -C link-arg=-Wl,-rpath,\$ORIGIN/lib"
    cargo build --release --locked -p tvtunerlink
    name="tvtunerlink-$VERSION-linux-$ARCH"
    dir="$OUT/$name"
    rm -rf "$dir"
    mkdir -p "$dir/lib"
    cp "$CARGO_TARGET_DIR/release/tvtunerlink" "$dir/"
    cp -P "$FF"/lib/lib*.so* "$dir/lib/"
    cp "${docs[@]}" "$dir/"
    # Linkage: every libav*/libsw* must come from the package's lib/, not the system.
    deps="$(LD_LIBRARY_PATH= ldd "$dir/tvtunerlink")"
    echo "$deps" | grep -E 'lib(av|sw)' || fail "the binary links no FFmpeg library?"
    bad="$(echo "$deps" | grep -E 'lib(av|sw)' | grep -v "=> $dir/lib/" || true)"
    [ -z "$bad" ] || fail "FFmpeg libraries resolved outside the package: $bad"
    for l in "$dir"/lib/lib*.so.*; do
        miss="$(LD_LIBRARY_PATH="$dir/lib" ldd "$l" | grep 'not found' || true)"
        [ -z "$miss" ] || fail "$(basename "$l") misses: $miss"
    done
    tar czf "$OUT/$name.tar.gz" -C "$OUT" "$name"
    (cd "$OUT" && sha "$name.tar.gz" > "$name.tar.gz.sha256")
    echo "$OUT/$name.tar.gz"
    ;;
Darwin)
    export RUSTFLAGS="$REMAP -C link-arg=-Wl,-rpath,@executable_path/../Frameworks"
    cargo build --release --locked -p tvtunerlink
    name="tvtunerlink-$VERSION-macos-$ARCH"
    app="$OUT/tvtunerlink.app"
    rm -rf "$app"
    mkdir -p "$app/Contents/MacOS" "$app/Contents/Frameworks" "$app/Contents/Resources"
    cp "$CARGO_TARGET_DIR/release/tvtunerlink" "$app/Contents/MacOS/"
    cp -P "$FF"/lib/lib*.dylib "$app/Contents/Frameworks/"
    cp "${docs[@]}" "$app/Contents/Resources/"
    # Linkage: FFmpeg only through @rpath, each one present in Frameworks/ (the binary's
    # and the libraries' own dependencies on each other).
    for f in "$app/Contents/MacOS/tvtunerlink" "$app"/Contents/Frameworks/lib*.*.*.dylib; do
        deps="$(otool -L "$f" | tail -n +2 | awk '{print $1}')"
        bad="$(echo "$deps" | grep -E 'lib(av|sw)' | grep -v '^@rpath/' || true)"
        [ -z "$bad" ] || fail "$(basename "$f") links FFmpeg outside the bundle: $bad"
        for d in $(echo "$deps" | grep '^@rpath/lib' || true); do
            [ -e "$app/Contents/Frameworks/${d#@rpath/}" ] || fail "$(basename "$f") needs missing ${d#@rpath/}"
        done
    done
    cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>tvtunerlink</string>
    <key>CFBundleDisplayName</key><string>tvtunerlink</string>
    <key>CFBundleIdentifier</key><string>io.github.mruiz42.tvtunerlink</string>
    <key>CFBundleVersion</key><string>$VERSION</string>
    <key>CFBundleShortVersionString</key><string>$VERSION</string>
    <key>CFBundleExecutable</key><string>tvtunerlink</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>LSMinimumSystemVersion</key><string>11.0</string>
    <key>NSHighResolutionCapable</key><true/>
    <key>NSLocalNetworkUsageDescription</key><string>tvtunerlink connects to your TV tuner on your local network.</string>
</dict>
</plist>
PLIST
    plutil -lint "$app/Contents/Info.plist" >/dev/null || fail "Info.plist is invalid"
    # Ad-hoc signature (no Apple developer ID): Gatekeeper will still warn on first launch.
    codesign --force --deep --sign - "$app"
    (cd "$OUT" && rm -f "$name.zip" && ditto -c -k --norsrc --noextattr --keepParent tvtunerlink.app "$name.zip" && sha "$name.zip" > "$name.zip.sha256")
    echo "$OUT/$name.zip"
    ;;
*)
    echo "use ci/package.ps1 on Windows" >&2
    exit 1
    ;;
esac
