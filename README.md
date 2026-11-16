# Gigamap

See where your disk space went and get it back, on atomic Linux (Fedora Silverblue/Kinoite, Bazzite, Universal Blue).

On these systems `df` and `du` miss a lot: snapshots, OS versions, Flatpak runtimes and containers hide or double-count space. Gigamap gives one breakdown that adds up to what the disk really uses, then helps clean up safely.

> Early development: a CLI for now, GTK app planned. See [ROADMAP.md](ROADMAP.md).

## Usage

```sh
cargo build --release
gigamap report            # what's using the disk
gigamap report --root     # asks for your password: exact sizes, snapshots
gigamap inspect <what>    # look inside one category (no argument lists them)
gigamap clean             # what can be freed
gigamap clean <kind>      # preview; add --apply to do it (asks first)
gigamap clean snapshots <ID>… --apply   # delete chosen snapshots (IDs from the preview)
gigamap files [folder]    # biggest and oldest single files (--unused, -n, --min-size)
```

## How it works

- `gigamap-core`: all the logic, no GUI and no C libraries. `gigamap-cli`: the `gigamap` command.
- Exact sizes (root only) come from sampling random disk locations and asking btrfs which files use them, like btdu. This covers compression, shared copies and hidden snapshots.
- Root work happens in `gigamap worker`, started with `pkexec` and spoken to over stdin/stdout. It only accepts a fixed set of typed requests and exits when the app closes.
- Cleanups are typed actions that are re-checked right before running. Your own files are changed as you, never as root. Personal data goes to the Trash instead of being deleted.

## License

GPL-3.0-or-later
