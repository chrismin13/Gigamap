#!/bin/sh
# Build the Flatpak app with flatpak-builder (from Flathub:
# `flatpak install flathub org.flatpak.Builder`, or a host flatpak-builder).
#
#   scripts/flatpak.sh                  build into target/flatpak/repo and
#                                       write target/flatpak/gigamap.flatpak
#   scripts/flatpak.sh install [--user|--system]
#                                       build and install the bundle
#
# The app runs its `gigamap` command on the host, so that's the static musl
# build (as in the release tarball), made first with the pinned toolchain.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
out=$root/target/flatpak
cd "$root"

cargo build -q --release --locked --target x86_64-unknown-linux-musl -p gigamap-cli

if command -v flatpak-builder >/dev/null; then
    builder=flatpak-builder
else
    builder="flatpak run --filesystem=$root org.flatpak.Builder"
fi
$builder --force-clean --default-branch=stable --state-dir="$out/state" --repo="$out/repo" \
    ${FLATPAK_BUILDER_ARGS:-} "$out/build" flatpak/com.chrismin13.Gigamap.yml
flatpak build-bundle "$out/repo" "$out/gigamap.flatpak" com.chrismin13.Gigamap stable \
    --runtime-repo=https://dl.flathub.org/repo/flathub.flatpakrepo
echo "$out/gigamap.flatpak"

if [ "${1:-}" = install ]; then
    flatpak install -y --noninteractive "${2:---user}" --bundle "$out/gigamap.flatpak"
fi
