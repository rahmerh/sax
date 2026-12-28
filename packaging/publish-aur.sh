#!/usr/bin/env bash
# Publishes packaging/aur/<package>/PKGBUILD to the AUR with its version, and for a release its
# checksum, filled in. Run by the publish workflows on a GitHub runner: it writes to ~/.ssh.
# Needs AUR_SSH_PRIVATE_KEY in the environment, and docker to make .SRCINFO.
set -euo pipefail

if (($# < 3 || $# > 4)); then
  echo "usage: $0 <sax|sax-git> <pkgver> <commit message> [sha256]" >&2
  exit 1
fi

package="$1"
pkgver="$2"
message="$3"
sha256="${4:-}"

if [[ -z ${AUR_SSH_PRIVATE_KEY:-} ]]; then
  echo "AUR_SSH_PRIVATE_KEY is not set" >&2
  exit 1
fi

cd "$(dirname "$0")/.."

mkdir -p ~/.ssh
chmod 700 ~/.ssh
(umask 077 && printf '%s\n' "$AUR_SSH_PRIVATE_KEY" >~/.ssh/aur)
ssh-keyscan aur.archlinux.org >>~/.ssh/known_hosts
cat >>~/.ssh/config <<'EOF'
Host aur.archlinux.org
  User aur
  IdentityFile ~/.ssh/aur
  IdentitiesOnly yes
EOF

git clone "ssh://aur@aur.archlinux.org/$package.git" aur-repo
cp "packaging/aur/$package/PKGBUILD" aur-repo/PKGBUILD
sed -i "s/^pkgver=.*/pkgver=$pkgver/" aur-repo/PKGBUILD
if [[ -n $sha256 ]]; then
  sed -i "s/^sha256sums=.*/sha256sums=('$sha256')/" aur-repo/PKGBUILD
fi

# makepkg only exists on Arch and refuses to run as root.
# shellcheck disable=SC2016 # HOST_UID and HOST_GID expand inside the container
docker run --rm \
  -e HOST_UID="$(id -u)" \
  -e HOST_GID="$(id -g)" \
  -v "$PWD/aur-repo:/pkg" \
  -w /pkg \
  archlinux:base-devel \
  bash -lc 'useradd -m builder && chown -R builder:builder /pkg && su builder -c "cd /pkg && makepkg --printsrcinfo > .SRCINFO" && chown -R "$HOST_UID:$HOST_GID" /pkg'

git -C aur-repo config user.name "github-actions[bot]"
git -C aur-repo config user.email "41898282+github-actions[bot]@users.noreply.github.com"
git -C aur-repo add PKGBUILD .SRCINFO

if git -C aur-repo diff --cached --quiet; then
  echo "AUR package is already up to date."
  exit 0
fi

git -C aur-repo commit -m "$message"
git -C aur-repo push
