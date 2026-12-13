# Gigamap

See where your disk space went and get it back, on atomic Linux (Fedora Silverblue/Kinoite, Bazzite, Universal Blue) and regular distros.

On these systems `df` and `du` miss a lot: snapshots, OS versions, Flatpak runtimes and containers hide or double-count space. Gigamap gives one breakdown that adds up to what the disk really uses, then helps clean up safely.

Early development — see [ROADMAP.md](ROADMAP.md).

## Install

See [gigamap.chrismin13.com](https://gigamap.chrismin13.com):

```sh
flatpak install --system https://gigamap.chrismin13.com/com.chrismin13.Gigamap.flatpakref
```

The website and its Flatpak repository are built by `release.yml` on each `v*` tag (`pages/index.html`, `data/screenshots/`, `scripts/flatpak-repo.sh`); run the workflow by hand to update only the website.

## Run the app

### Build and install as a Flatpak (recommended — includes exact sizes & system cleanups)

```sh
flatpak install flathub org.gnome.Sdk//50 org.freedesktop.Sdk.Extension.rust-stable//25.08 org.flatpak.Builder
scripts/flatpak.sh install         # builds and installs system-wide (asks for your password)
flatpak run com.chrismin13.Gigamap
```

Gigamap must be installed system-wide (`--system`) to unlock exact sizes and system cleanups, because for safety it refuses to ask for your password to run a copy owned by your user (remove any per-user copy with `flatpak uninstall --user com.chrismin13.Gigamap`).

### Run directly from source (quick dev loop)

```sh
flatpak install flathub org.gnome.Sdk//50 org.freedesktop.Sdk.Extension.rust-stable//25.08
scripts/gtk.sh run                     # build and open the app
GIGAMAP_DRY_RUN=1 scripts/gtk.sh run   # same, but cleanups only pretend
```

Unlocking exact sizes from `scripts/gtk.sh run` requires a root-owned CLI (`sudo install -m 755 target/debug/gigamap /usr/local/bin/gigamap` then `GIGAMAP_CLI=/usr/local/bin/gigamap scripts/gtk.sh run`).

## Command line

```sh
cargo build --release
gigamap report            # what's using the disk
gigamap report --root     # asks for your password: exact sizes, snapshots
gigamap inspect <what>    # look inside one category (no argument lists them)
gigamap clean             # what can be freed
gigamap clean <kind>      # preview; add --apply to do it (asks first)
gigamap clean snapshots <ID>… --apply   # delete chosen snapshots (IDs from the preview)
gigamap files [folder]    # biggest and oldest single files (--unused, -n, --min-size)
gigamap duplicates [folder]  # identical files among your own (--min-size, --cross-mounts)
gigamap duplicates --dedupe  # store them once on btrfs/XFS; deletes nothing (--apply does it)
gigamap check [--notify]  # quick disk-space check (no scan); --notify sends desktop alerts
gigamap alerts [enable|disable|set]  # configure alerts and their 30-minute user timer
gigamap history [--days N]  # what grew since last week (from earlier reports)
gigamap report-problem    # text for a GitHub issue: --copy, or -o FILE (nothing is sent)
```

`--root` and root cleanups only ask for your password if `gigamap` is installed where only root can change it (e.g. `sudo install -m 755 target/release/gigamap /usr/local/bin/`). A copy you own is refused: any program could swap it and gain root. `sudo gigamap …` always works.

### JSON output

Every command accepts `--json` (`report`, `inspect`, `clean`, `files`, `duplicates`, `check`, `alerts`, `history`):

```sh
gigamap report --json | jq '{version, used: .filesystems[0].used, free: .filesystems[0].free_estimate}'
gigamap inspect flatpak --json | jq '.suggestions[] | {kind, bytes}'
gigamap clean --json | jq '.suggestions[] | {kind, risk, bytes}'
gigamap files ~/Downloads --largest -n 5 --json | jq '.largest[] | {bytes, path}'
gigamap report --json | jq '.growth.categories[]? | select(.change > 0) | {id, change}'
```

Every output is a JSON object with a top-level `"version"` integer (currently `1`). New fields may be added under the same version; removing or renaming a field, or changing its type, bumps `version`.

## Development

`scripts/check.sh` runs the fast checks (fmt, clippy, unit tests, and the GTK app lints when the GNOME SDK is installed):

```sh
scripts/check.sh
scripts/screenshot.sh overview     # capture a page to target/screenshots/ (no screen needed)
scripts/flatpak.sh                 # build the Flatpak bundle without installing
scripts/flatpak.sh install --user  # per-user test install (cannot elevate for root actions)
```

## How it works

- `gigamap-core`: all the logic, no GUI and no C libraries. `gigamap-cli`: the `gigamap` command. `gigamap-gtk`: the app (gtk4-rs, Blueprint layouts); it runs `gigamap worker` on the host, also from inside a Flatpak (`flatpak-spawn --host`).
- Exact sizes (root only) come from sampling random disk locations and asking btrfs which files use them, like btdu. This covers compression, shared copies and hidden snapshots.
- Root work happens in `gigamap worker`, started with `pkexec` and spoken to over stdin/stdout. It only accepts a fixed set of typed requests and exits when the app closes.
- Second and external drives (USB drives, disks in `/mnt`…, any filesystem) get their own breakdown from the folder walk; Steam libraries on them count as games. Network shares, RAM disks and loop-mounted images are skipped.
- History: each full report saves a small summary (totals, categories, biggest folders) in `~/.local/state/gigamap/history.json`, and the alerts check adds disk totals; thinned out over time, gone after half a year.
- Cleanups are typed actions that are re-checked right before running. Your own files are changed as you, never as root. Personal data goes to the Trash instead of being deleted.

## Privacy

Gigamap runs completely offline on your computer. It collects no telemetry or analytics, makes no network connections, and nothing about your files or disk ever leaves your machine. `report-problem` only puts together text for you to read, edit and paste yourself (sizes, names and paths of what uses space, recent error messages; never what's inside your files).

## License

GPL-3.0-or-later
