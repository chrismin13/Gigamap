# Gigamap

Find out where your disk space went, and get it back, on atomic Linux
(Fedora Silverblue/Kinoite, Bazzite, Universal Blue and friends).

On these systems `df` and `du` don't tell the whole story: btrfs subvolumes and
snapshots, ostree/bootc deployments, composefs, Flatpak runtimes and container
storage all hide or double-count space. Gigamap explains it in one breakdown
that adds up to what the disk actually uses, then helps clean up safely.

> Early development. Currently a CLI that reports usage and suggests what
> could be freed; nothing is deleted yet.

## Usage

```sh
cargo build --release
./target/release/gigamap report          # what your user can see
./target/release/gigamap report --root   # asks for admin rights: exact sizes, snapshots
./target/release/gigamap report --json   # machine-readable
./target/release/gigamap inspect flatpak # drill into a category (run without one to list)
```

## Layout

- `crates/gigamap-core`: analysis library (no GUI, no C dependencies)
- `crates/gigamap-cli`: the `gigamap` command, which is also the privileged
  worker (`gigamap worker`) that front ends start through `pkexec`

## License

GPL-3.0-or-later
