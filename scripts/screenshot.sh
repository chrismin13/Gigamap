#!/bin/sh
# Capture one page of the GTK app to a PNG without a screen: the app runs on
# GTK's Broadway backend inside the GNOME SDK and renders itself to a file.
# It scans this computer like the real app (unprivileged).
#
#   scripts/screenshot.sh <page> [out.png] [WIDTHxHEIGHT]
#
# Pages: scanning, overview, unlock (tries to unlock exact sizes and shows
# the result), cleanup, settings… (`PAGES` in gigamap-gtk). Default output: target/screenshots/<page>.png; default width
# 960. Long pages are captured whole: the window grows instead of scrolling
# (set GIGAMAP_SCREENSHOT_FULL=0 to keep the requested window height).
# The desktop's style is ignored so screenshots look the same everywhere; set
# ADW_DEBUG_COLOR_SCHEME=prefer-dark to see dark mode, and
# GIGAMAP_SCREENSHOT_EXPAND=1 to open every expandable row.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
page=${1:?usage: $0 <page> [out.png] [WIDTHxHEIGHT]}
out=${2:-$root/target/screenshots/$page.png}
size=${3:-960x760}
mkdir -p "$(dirname "$out")" "$root/target/screenshots"
# The SDK sandbox can only write inside the repository.
tmp=$root/target/screenshots/.$page.$$.png
trap 'rm -f "$tmp"' EXIT

(cd "$root" && cargo build -q -p gigamap-cli)
"$root/scripts/gtk.sh" cargo build -q -p gigamap-gtk
if [ "${GIGAMAP_SCREENSHOT_FULL:-1}" != 0 ]; then
    export GIGAMAP_SCREENSHOT_FULL=1
else
    unset GIGAMAP_SCREENSHOT_FULL
fi
ADW_DISABLE_PORTAL=1 GDK_DEBUG=no-portals \
    "$root/scripts/gtk.sh" offline sh -c '
    # broadwayd serves the app over HTTP on every network interface (port
    # 8080 + display): "offline" keeps that private to this run. Its socket
    # is in a folder shared by all runs, so each run uses its own display.
    gtk4-broadwayd ":$4" >/dev/null 2>&1 &
    daemon=$!
    i=0
    until [ -S "$XDG_RUNTIME_DIR/broadway$(($4 + 1)).socket" ]; do
        i=$((i + 1))
        [ $i -lt 100 ] || { echo "gtk4-broadwayd did not start" >&2; exit 1; }
        sleep 0.05
    done
    GDK_BACKEND=broadway BROADWAY_DISPLAY=":$4" GTK_A11Y=none \
        "$CARGO_TARGET_DIR/debug/gigamap-gtk" --screenshot "$1" "$2" "$3"
    status=$?
    kill $daemon
    exit $status
' sh "$page" "$tmp" "$size" $(($$ % 30000 + 100))
mv "$tmp" "$out"
echo "$out"
