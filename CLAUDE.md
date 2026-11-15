# Gigamap

Disk usage analyzer + cleaner for atomic Linux (Silverblue, Bazzite, uBlue).
Rust workspace; a GTK4/libadwaita GUI is planned.

## Architecture

- `gigamap-core` is the library everything uses. Keep it free of GTK and of C
  libraries (libostree, libflatpak, libbtrfsutil) so the CLI can build as a
  static musl binary that runs on any host.
- `gigamap-cli` (`gigamap`) is usable on its own and is also the privileged
  worker: `gigamap worker` speaks newline-delimited JSON on stdin/stdout
  (`core::worker`), started via `pkexec` (`--root` in the CLI). Requests are a
  closed set of typed operations; never add one that runs commands or acts on
  client-chosen paths without validation. Bump `worker::PROTOCOL` on breaking
  changes. The worker exits when stdin closes.
- The GUI will link `core` directly for unprivileged work.
- Read state directly (sysfs, procfs, on-disk formats); make changes through
  each system's own tool (`flatpak`, `rpm-ostree`, `podman`, `journalctl`).
- Open host paths through `host::Host` so the code works inside a Flatpak.

## Safety rules for cleanup code

- Cleanups are named, typed actions with a risk level and a dry-run preview;
  never "delete arbitrary path" from the UI. CLI defaults to dry-run; `--apply` acts.
- Distroboxes, deployments and snapshots are things in use, never "junk".
- Never run destructive actions against the dev machine without asking the
  user. Test btrfs code on a loopback image, ostree cleanups in a VM.

## Dev notes

- The dev machine is Bazzite; Claude's shell runs as root. Build as the user
  (`sudo -u chrismin13 bash -lc 'cd ~/Code/Gigamap && cargo …'`) so `target/`
  isn't root-owned; run `chown -R chrismin13:chrismin13` after writing files as root.
- `cargo test` for unit tests; `gigamap report` as user and as root to sanity
  check against the real disk.
- Exact btrfs numbers come from `sample.rs` (btdu-style extent sampling, root
  only). It mounts the top-level subvolume read-only in a private mount
  namespace on a throwaway thread and detaches it immediately. Check it
  against ground truth with the fixture: `sudo tests/btrfs-fixture.sh up <dir>`,
  build `cargo test -p gigamap-core --test sampler_fixture --no-run` as the
  user, run the printed binary as root with `--ignored`, then `down <dir>`.
  Put `<dir>` in the scratchpad (tmpfs).
