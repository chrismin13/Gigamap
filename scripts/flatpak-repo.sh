#!/bin/sh
# Build the website: a static Flatpak repository (OSTree repo + .flatpakref +
# .flatpakrepo) from a .flatpak bundle, plus pages/index.html and the
# screenshots in data/screenshots.
#
#   scripts/flatpak-repo.sh <bundle.flatpak> <out-dir> <site-url>
#
# Optional GPG signing: set FLATPAK_GPG_KEY_ID and FLATPAK_GPG_HOMEDIR.
set -eu
bundle=${1:?usage: $0 <bundle.flatpak> <out-dir> <site-url>}
out=${2:?usage: $0 <bundle.flatpak> <out-dir> <site-url>}
url=${3:?usage: $0 <bundle.flatpak> <out-dir> <site-url>}
url=${url%/}
root=$(cd "$(dirname "$0")/.." && pwd)

rm -rf "$out"
mkdir -p "$out/repo"
touch "$out/.nojekyll"

ostree init --mode=archive --repo="$out/repo"

gpg_args=""
gpg_line=""
if [ -n "${FLATPAK_GPG_KEY_ID:-}" ]; then
    gpg_args="--gpg-sign=$FLATPAK_GPG_KEY_ID"
    if [ -n "${FLATPAK_GPG_HOMEDIR:-}" ]; then
        gpg_args="$gpg_args --gpg-homedir=$FLATPAK_GPG_HOMEDIR"
        pubkey=$(gpg --homedir "$FLATPAK_GPG_HOMEDIR" --export "$FLATPAK_GPG_KEY_ID" | base64 | tr -d '\n')
    else
        pubkey=$(gpg --export "$FLATPAK_GPG_KEY_ID" | base64 | tr -d '\n')
    fi
    gpg_line="GPGKey=$pubkey"
fi

# shellcheck disable=SC2086
flatpak build-import-bundle --update-appstream $gpg_args "$out/repo" "$bundle"
# No summary index: installs from GitHub Pages fail with "Need more input"
# when flatpak gunzips summaries/*.gz; without summary.idx it reads the plain
# summary instead.
# shellcheck disable=SC2086
flatpak build-update-repo --no-summary-index --generate-static-deltas --title=Gigamap \
    --default-branch=stable $gpg_args "$out/repo"

cp "$root/data/icons/hicolor/scalable/apps/com.chrismin13.Gigamap.svg" "$out/icon.svg"
cp -r "$root/data/screenshots" "$out/screenshots"
sed "s|@SITE_URL@|$url|g" "$root/pages/index.html" >"$out/index.html"

cat >"$out/gigamap.flatpakrepo" <<EOF
[Flatpak Repo]
Version=1
Title=Gigamap
Url=$url/repo/
DefaultBranch=stable
Homepage=$url/
Comment=See where your disk space went and get it back
Icon=$url/icon.svg
EOF
if [ -n "$gpg_line" ]; then
    printf '%s\n' "$gpg_line" >>"$out/gigamap.flatpakrepo"
fi

cat >"$out/com.chrismin13.Gigamap.flatpakref" <<EOF
[Flatpak Ref]
Version=1
Title=Gigamap
Name=com.chrismin13.Gigamap
Branch=stable
Url=$url/repo/
SuggestRemoteName=gigamap
RuntimeRepo=https://dl.flathub.org/repo/flathub.flatpakrepo
IsRuntime=false
Homepage=$url/
Icon=$url/icon.svg
EOF
if [ -n "$gpg_line" ]; then
    printf '%s\n' "$gpg_line" >>"$out/com.chrismin13.Gigamap.flatpakref"
fi
