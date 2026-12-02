#!/usr/bin/env bash
# Fast local checks (seconds on a warm build). Slow tests are #[ignore]d and
# run in CI: `cargo test -- --include-ignored`.
#
# Plain cargo skips the GTK app (it needs GTK's development files). It's
# checked here too when the GNOME SDK is installed (see scripts/gtk.sh).
set -euo pipefail
cd "$(dirname "$0")/.."
cargo fmt --all --check
cargo clippy -q --all-targets -- -D warnings
cargo test -q
if flatpak info org.gnome.Sdk//50 >/dev/null 2>&1 &&
    flatpak info org.freedesktop.Sdk.Extension.rust-stable//25.08 >/dev/null 2>&1; then
    scripts/gtk.sh check
    scripts/gtk.sh cargo test -q -p gigamap-gtk
    scripts/gtk.sh exec desktop-file-validate data/com.chrismin13.Gigamap.desktop
    scripts/gtk.sh exec appstreamcli validate --no-net data/com.chrismin13.Gigamap.metainfo.xml >/dev/null
else
    echo "GNOME SDK 50 not installed: skipped the GTK app (see scripts/gtk.sh)" >&2
fi
