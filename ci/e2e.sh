#!/usr/bin/env bash
# GUI end-to-end checks: the real app against the fake tuner, judged by its screenshot
# and the JSON sidecar `--screenshot` writes. Local only (needs a display and a GPU);
# CI runs the headless player tests instead.
#
#   ci/e2e.sh [list|play|controls|errors|all]      (default: all)
#
# Uses the debug build; set TVTUNERLINK_BIN to test another binary (e.g. the packaged
# app: TVTUNERLINK_BIN=dist/tvtunerlink.app/Contents/MacOS/tvtunerlink).
set -euo pipefail
cd "$(dirname "$0")/.."

mode="${1:-all}"
out=target/e2e
mkdir -p "$out"
cargo build -q -p tvtunerlink -p fake-tuner
ci/make-test-clips.sh testdata/clips >/dev/null
app="${TVTUNERLINK_BIN:-target/debug/tvtunerlink}"
fake=target/debug/fake-tuner

fake_pid=""
stop_fake() { [ -n "$fake_pid" ] && kill "$fake_pid" 2>/dev/null; fake_pid=""; }
trap stop_fake EXIT

# start_fake [serve options…]: sets $api and $stream.
start_fake() {
    stop_fake
    rm -f "$out/ports.json"
    "$fake" serve --clips testdata/clips --port-file "$out/ports.json" "$@" 2>"$out/fake.log" &
    fake_pid=$!
    for _ in $(seq 100); do [ -s "$out/ports.json" ] && break; sleep 0.05; done
    api=$(sed -E 's/.*"api":([0-9]+).*/\1/' "$out/ports.json")
    stream=$(sed -E 's/.*"stream":([0-9]+).*/\1/' "$out/ports.json")
}

# shot NAME SECONDS [app options…]: run the app until its screenshot.
shot() {
    local name="$1" after="$2"
    shift 2
    rm -f "$out/$name.ppm" "$out/$name.json"
    "$app" --fresh --host "127.0.0.1:$api" --screenshot "$out/$name.ppm" \
        --screenshot-after "$after" "$@" 2>>"$out/app.log"
}

check() { "$fake" check-shot "$out/$1.json" "${@:2}"; }

run_list() {
    echo "== list"
    start_fake
    shot list 3
    check list --expect-state list --expect-channels 9 --expect channels_total=9
}

case "$mode" in
    list) run_list ;;
    all) run_list ;;
    *) echo "unknown mode $mode" >&2; exit 2 ;;
esac
echo "e2e $mode: OK"
