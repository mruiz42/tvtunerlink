# AUR packages

| Package | What it installs | Updated |
|---|---|---|
| `tvtunerlink-bin` | The Linux release archive: binary + bundled FFmpeg in `/opt/tvtunerlink`, `/usr/bin/tvtunerlink` symlink | Every release |
| `tvtunerlink-git` | Built from `main` against Arch's own `ffmpeg` (9.x) | Only when the PKGBUILD itself changes; `pkgver()` follows git |

Both install a desktop entry (and `tvtunerlink.png` under `/usr/share/pixmaps/`) and
conflict with each other (`provides=tvtunerlink`).

## Publishing needs `AUR_SSH_KEY`
The GitHub Actions workflow `.github/workflows/aur.yml` pushes `tvtunerlink-bin` over
SSH. That only works when the repository secret **`AUR_SSH_KEY`** is set (a private key
used only for this, with its public half listed on the AUR account). The **v0.1.0** AUR
push **failed because that secret was missing**; set it, then re-run the `aur` workflow
for the tag you want published. Without the secret, the rest of the release (GitHub
artifacts) still succeeds — only the AUR step fails.

## tvtunerlink-bin: new release
**Automatic:** publishing a GitHub release runs `.github/workflows/aur.yml`, which points
the PKGBUILD at the release (`update-bin.sh`), builds it in an Arch container and pushes
to the AUR when `AUR_SSH_KEY` is set. Re-run it for any tag from the Actions tab ("aur" →
Run workflow). The PKGBUILD in this repo is only the template; it may lag behind the
AUR's `pkgver`.

**By hand:**
1. `packaging/aur/update-bin.sh <version>` (sets `pkgver`, `pkgrel=1` and the checksum
   from the release's `.sha256` file).
2. `cd packaging/aur/tvtunerlink-bin`
3. `makepkg -f` to test (`makepkg -si` to also install).
4. `makepkg --printsrcinfo > .SRCINFO`
5. Copy `PKGBUILD`, `.SRCINFO`, `tvtunerlink.desktop` and `tvtunerlink.png` into a clone
   of `ssh://aur@aur.archlinux.org/tvtunerlink-bin.git`; commit and push.

## tvtunerlink-git
Same steps 3–5 in `tvtunerlink-git/` with `ssh://aur@aur.archlinux.org/tvtunerlink-git.git`.
Users get new commits by rebuilding (`yay -S tvtunerlink-git` or `yay -Syu --devel`), so the
AUR copy only needs a push when dependencies or build steps change.
