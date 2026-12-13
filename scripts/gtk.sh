#!/bin/sh
# Build, check or run the GTK app inside the GNOME SDK, which brings GTK,
# libadwaita, Blueprint and Rust. Nothing needs installing on the host besides
# Flatpak, the SDK and its Rust extension:
#   flatpak install flathub org.gnome.Sdk//50 org.freedesktop.Sdk.Extension.rust-stable//25.08
#
#   scripts/gtk.sh               build the app
#   scripts/gtk.sh check         clippy with warnings as errors
#   scripts/gtk.sh run [args]    build and run it (the gigamap command it uses
#                                is built on the host and run there, or set
#                                GIGAMAP_CLI=/path/to/gigamap to override)
#   scripts/gtk.sh cargo ...     any cargo command
#   scripts/gtk.sh exec cmd ...  any command in the same environment
#   scripts/gtk.sh offline cmd ...  same, without network access: the command
#                                gets its own private network (screenshots
#                                use this so nothing is reachable from outside)
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
# Its own cargo home: ~/.cargo/bin holds rustup's tools, which would shadow
# the SDK's.
cargo_home=${XDG_CACHE_HOME:-$HOME/.cache}/gigamap/sdk-cargo
mkdir -p "$cargo_home"

# Use the desktop's session bus (flatpak-spawn needs it to run the gigamap
# command on the host). Without one, flatpak would start a second bus whose
# portals interfere with the desktop's. Building works without a bus.
if [ -z "${DBUS_SESSION_BUS_ADDRESS:-}" ]; then
    bus=${XDG_RUNTIME_DIR:-/run/user/$(id -u)}/bus
    if [ -S "$bus" ]; then
        export DBUS_SESSION_BUS_ADDRESS="unix:path=$bus"
    elif [ "${1:-build}" = run ]; then
        echo "no session bus at $bus; run this from a desktop session" >&2
        exit 1
    fi
fi

network=--share=network
case "${1:-build}" in
    build) set -- cargo build -p gigamap-gtk ;;
    check) set -- cargo clippy -q --no-deps -p gigamap-gtk --all-targets -- -D warnings ;;
    run)
        shift
        if [ -z "${GIGAMAP_CLI:-}" ]; then
            (cd "$root" && cargo build -q -p gigamap-cli)
        fi
        set -- cargo run -p gigamap-gtk -- "$@"
        ;;
    cargo) ;;
    exec) shift ;;
    offline)
        shift
        network=--unshare=network
        ;;
    *)
        echo "usage: $0 [build|check|run|cargo ...|exec ...|offline ...]" >&2
        exit 2
        ;;
esac
cmd=$1
shift
exec flatpak run --no-documents-portal \
    "$network" --share=ipc \
    --socket=wayland --socket=fallback-x11 --device=dri \
    --talk-name=org.freedesktop.Flatpak --own-name=com.chrismin13.Gigamap \
    --filesystem="$root" --filesystem="$cargo_home" \
    --env=CARGO_HOME="$cargo_home" \
    --env=CARGO_TARGET_DIR="$root/target/sdk" \
    --env=PATH=/usr/lib/sdk/rust-stable/bin:/usr/bin \
    --env=GIGAMAP_CLI="${GIGAMAP_CLI:-$root/target/debug/gigamap}" \
    --cwd="$root" \
    --command="$cmd" org.gnome.Sdk//50 "$@"
