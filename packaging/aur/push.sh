#!/usr/bin/env bash
# Push a built AUR package directory to aur.archlinux.org (used by .github/workflows/aur.yml).
#
# Usage: push.sh <pkgname> <dir> <commit-message> [--skip-if-only-pkgver]
#   <dir> is the build dir holding the final PKGBUILD and .SRCINFO; the package's other
#   files come from packaging/aur/<pkgname>/. Needs $AUR_SSH_KEY: the private key whose public half is on the AUR
#   account.
#   --skip-if-only-pkgver: don't push when the AUR copy differs only in pkgver/pkgrel. For
#   -git packages, whose pkgver() follows git on the user's machine anyway.
set -euo pipefail

pkg="${1:?pkgname}"
dir="${2:?package dir}"
msg="${3:?commit message}"
skip_pkgver="${4:-}"
dir="$(cd "$dir" && pwd)"
repo="$(cd "$(dirname "$0")/../.." && pwd)"

test -n "${AUR_SSH_KEY:-}" || { echo "::error::The AUR_SSH_KEY secret is not set"; exit 1; }
case "$AUR_SSH_KEY" in
  *"BEGIN OPENSSH PRIVATE KEY"*|*"BEGIN RSA PRIVATE KEY"*|*"BEGIN EC PRIVATE KEY"*) ;;
  *) echo "::error::AUR_SSH_KEY is not a private key (a .pub key, a file path, or a broken paste?). Set it from the file: gh secret set AUR_SSH_KEY < ~/.ssh/<key>"; exit 1 ;;
esac

ssh_dir="${RUNNER_TEMP:-$(mktemp -d)}/ssh"
install -dm700 "$ssh_dir"
printf '%s\n' "$AUR_SSH_KEY" | tr -d '\r' > "$ssh_dir/key"
chmod 600 "$ssh_dir/key"
# Host key checked against the fingerprints published on aur.archlinux.org.
echo 'aur.archlinux.org ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIEuBKrPzbawxA/k2g6NcyV5jmqwJ2s+zpgZGZ7tpLIcN' > "$ssh_dir/known_hosts"
export GIT_SSH_COMMAND="ssh -i $ssh_dir/key -o IdentitiesOnly=yes -o UserKnownHostsFile=$ssh_dir/known_hosts -o StrictHostKeyChecking=yes"

work="$(mktemp -d)"
git clone "ssh://aur@aur.archlinux.org/$pkg.git" "$work/aur"
cd "$work/aur"

if [ "$skip_pkgver" = --skip-if-only-pkgver ] && [ -f PKGBUILD ] &&
   diff -q <(grep -vE '^(pkgver|pkgrel)=' PKGBUILD) <(grep -vE '^(pkgver|pkgrel)=' "$dir/PKGBUILD") >/dev/null; then
  echo "The AUR's $pkg differs only in pkgver/pkgrel; nothing to push"
  exit 0
fi

# PKGBUILD and .SRCINFO come from the build dir (pkgver/checksums filled in there); the
# other files are the template's tracked ones, so downloaded sources and built packages in
# the build dir never reach the AUR.
cp "$dir/PKGBUILD" "$dir/.SRCINFO" .
template="$repo/packaging/aur/$pkg"
find "$template" -maxdepth 1 -type f ! -name PKGBUILD -exec cp {} . \;
git config user.name mruiz42
git config user.email 42258072+mruiz42@users.noreply.github.com
git add -A
if git diff --cached --quiet; then
  echo "The AUR already has this $pkg"
  exit 0
fi
git commit -m "$msg"
git push origin HEAD:master
