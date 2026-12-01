#!/usr/bin/env bash
# Fail if private data is about to enter the repository: LAN IPv4 addresses (10/8,
# 172.16/12, 192.168/16) or a DeviceAuth value. Use 192.0.2.x / 198.51.100.x (RFC 5737)
# and placeholders in code, tests and docs instead.
#
#   ci/pii-check.sh            the staged diff (run before each commit)
#   ci/pii-check.sh --all      every tracked file in the working tree
#   ci/pii-check.sh --history  every commit's diff
set -euo pipefail
cd "$(dirname "$0")/.."

ip='(^|[^0-9.])(10\.[0-9]{1,3}|172\.(1[6-9]|2[0-9]|3[01])|192\.168)\.[0-9]{1,3}\.[0-9]{1,3}([^0-9]|$)'
auth='DeviceAuth"?[[:space:]]*[:=][[:space:]]*"[A-Za-z0-9+/]{8,}'
pattern="$ip|$auth"

case "${1:-}" in
    "") input="$(git diff --cached -U0 | grep '^+' || true)" ;;
    --all) input="$(git ls-files -z | xargs -0 grep -nIE "$pattern" -- 2>/dev/null || true)" ;;
    --history) input="$(git log -p -U0 --all | grep '^+' || true)" ;;
    *) echo "usage: $0 [--all|--history]" >&2; exit 2 ;;
esac
# The pattern itself lives in this file; don't flag it.
hits="$(printf '%s\n' "$input" | grep -E "$pattern" | grep -v 'ci/pii-check.sh' | grep -vE "^\+?(ip|auth)=" | grep -v "\"placeholder\"" || true)"
if [ -n "$hits" ]; then
    echo "Possible private data (LAN IP or DeviceAuth):" >&2
    printf '%s\n' "$hits" >&2
    exit 1
fi
