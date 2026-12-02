#!/bin/sh
# Build a static Flatpak repository site (OSTree repo + .flatpakref +
# .flatpakrepo + index.html) from a .flatpak bundle.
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
# shellcheck disable=SC2086
flatpak build-update-repo --generate-static-deltas $gpg_args "$out/repo"

cp "$root/data/icons/hicolor/scalable/apps/com.chrismin13.Gigamap.svg" \
    "$out/com.chrismin13.Gigamap.svg"

cat >"$out/gigamap.flatpakrepo" <<EOF
[Flatpak Repo]
Title=Gigamap
Url=$url/repo/
Homepage=https://github.com/chrismin13/Gigamap
Comment=See where your disk space went and get it back
Icon=$url/com.chrismin13.Gigamap.svg
EOF
if [ -n "$gpg_line" ]; then
    printf '%s\n' "$gpg_line" >>"$out/gigamap.flatpakrepo"
fi

cat >"$out/com.chrismin13.Gigamap.flatpakref" <<EOF
[Flatpak Ref]
Title=Gigamap
Name=com.chrismin13.Gigamap
Branch=stable
Url=$url/repo/
SuggestRemoteName=gigamap
RuntimeRepo=https://dl.flathub.org/repo/flathub.flatpakrepo
IsRuntime=false
Icon=$url/com.chrismin13.Gigamap.svg
EOF
if [ -n "$gpg_line" ]; then
    printf '%s\n' "$gpg_line" >>"$out/com.chrismin13.Gigamap.flatpakref"
fi

cat >"$out/index.html" <<EOF
<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>Gigamap Flatpak repository</title>
  <style>
    body { font: 16px/1.6 system-ui, sans-serif; max-width: 42rem; margin: 3rem auto; padding: 0 1.25rem; color: #222; }
    @media (prefers-color-scheme: dark) { body { background: #1e1e1e; color: #eee; } pre { background: #2d2d2d; } a { color: #78aeed; } }
    header { display: flex; align-items: center; gap: 1rem; margin-bottom: 1.5rem; }
    pre { background: #f3f3f3; padding: 0.9rem 1rem; border-radius: 8px; overflow-x: auto; }
    .btn { display: inline-block; background: #3584e4; color: #fff; text-decoration: none; padding: 0.6rem 1.1rem; border-radius: 8px; font-weight: 600; }
  </style>
</head>
<body>
  <header>
    <img src="com.chrismin13.Gigamap.svg" width="64" height="64" alt="">
    <div>
      <h1 style="margin:0">Gigamap</h1>
      <p style="margin:0.2rem 0 0">See where your disk space went and get it back.</p>
    </div>
  </header>
  <p>Install system-wide so Gigamap can safely ask for your password when unlocking exact sizes and system cleanups:</p>
  <pre><code>flatpak install --system $url/com.chrismin13.Gigamap.flatpakref</code></pre>
  <p><a class="btn" href="com.chrismin13.Gigamap.flatpakref">Download .flatpakref</a> &nbsp; <a href="gigamap.flatpakrepo">Repository file (.flatpakrepo)</a></p>
  <p>After installing, normal <code>flatpak update</code> keeps Gigamap up to date. Source and releases live on <a href="https://github.com/chrismin13/Gigamap">GitHub</a>.</p>
</body>
</html>
EOF
