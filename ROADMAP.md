# Roadmap

How to use this: work top to bottom. Take the first unchecked item, finish it, tick it in the same commit, push. Each item says when it's done ("✔") and how to check it. Stop only for:
- ❓ a decision for the owner (record the answer here, then continue)
- 👤 something that needs the owner (password prompts, visual sign-off, deleting real data)

Verify without touching real data: read-only runs on this machine, `tests/btrfs-fixture.sh check`, the test VM (M1), or GUI screenshots (M2).

## Decisions
- ❓ GUI structure: plain gtk4-rs + Blueprint (recommended) or Relm4.
- App ID: `com.chrismin13.Gigamap`.
- Regular (non-atomic) distros get basic support.
- Background alerts are essential (M2). They must not duplicate GNOME/KDE low-space warnings: warn earlier or about different things, and stay quiet once the desktop's own warning applies.

## M0 Done
- [x] Report: categories that add up to disk usage, health findings, suggestions, `--json`
- [x] Flatpak, containers, folder drill-down (`inspect`)
- [x] Exact sizes via extent sampling (root), snapshots/hidden storage areas
- [x] Root worker over pkexec; cleanup actions with plan/apply (`clean`)

## M1 CLI/core complete
Every item: a provider in `gigamap-core`, shown in `report`/`inspect`, actions in `cleanup`, plain wording.

Test setup
- [ ] 👤 Test VM: Fedora Silverblue in libvirt (≈3 GB download), with a pinned and a rollback deployment and a snapper config. ✔ `virsh` can start it; agent can ssh in and run `gigamap`.

Operating system
- [ ] Size of each system version: walk ostree commits (GVariant objects in `/sysroot/ostree/repo`) to find objects only one deployment uses. ✔ VM: frees-if-removed of the rollback matches the space freed by `rpm-ostree cleanup -r`.
- [ ] Also read `bootc status --json` when present.
- [ ] Actions: remove previous version (`rpm-ostree cleanup -r`), clear update cache (`cleanup -m`), unpin. All "review" risk with clear wording about losing the way back. ✔ Tested in the VM.
- [ ] `/boot` filling up: warn above 80% with plain explanation.

Snapshots
- [ ] List snapshots from snapper, Timeshift and btrfs-assistant with name, date and "frees if deleted" (from sampling). ✔ Fixture with a snapper-style layout.
- [ ] Action: delete selected snapshots (via `snapper delete` when snapper owns them, otherwise `btrfs subvolume delete`), root, review risk. ✔ Fixture.

Disk health
- [ ] Balance action for the "could report full" problem: run filtered balance in steps (dusage 0→5→10→20), streaming progress through the worker, cancellable. ✔ Fixture made full on purpose; unallocated space goes up.
- [ ] Warn when the disk is >90% full or metadata >75%, with what to do.

Exact numbers everywhere
- [ ] Sampler attributes samples to items (each Flatpak ref, container, top folder) so `inspect` shows exact "frees" with `--root`. ✔ Fixture plus real disk totals add up.
- [ ] Cache the last report (`~/.cache/gigamap`) so front ends open instantly, then refresh.

More things that use space
- [ ] Steam: all library folders (`libraryfolders.vdf`, other drives), per-game sizes from app manifests, shader cache. Action: clear shader caches.
- [ ] Developer caches as named items with actions: cargo, npm/pnpm/bun, pip/uv, go, Homebrew (`brew cleanup`).
- [ ] Virtual machine disks: real vs. apparent size of sparse images; show which VM owns each.
- [ ] Docker (rootful and rootless), alongside podman.
- [ ] Crash dumps (`/var/lib/systemd/coredump`), thumbnails, browser caches.
- [ ] Biggest and oldest files anywhere (power users): `gigamap files --largest/--oldest`.

Reach
- [ ] Regular distros: `/home` paths, non-btrfs disks in walk-only mode. ✔ Run against a Fedora Workstation container or VM.
- [ ] Stable `--json` for every command, documented by example in README.

## M2 GTK app (GTK4 + libadwaita)
- [ ] Dev environment: GTK4/libadwaita headers in the toolbox (`podman exec` as the user), or `flatpak-builder` with GNOME SDK 50. ✔ Hello-window builds.
- [ ] Screenshot harness so agents can see the UI: run the app in a headless compositor (e.g. weston in the toolbox) and capture each page to PNG. ✔ `scripts/screenshot.sh <page>` produces an image.
- [ ] Crate `gigamap-gtk`; scanning on background threads, results to the UI over a channel; never blocks the UI.
- [ ] Overview: disk bar, category list with short explanations, "worth knowing" cards, "could be freed" summary.
- [ ] "Unlock exact sizes" button: starts the worker (pkexec), shows progress, upgrades numbers in place. 👤 Check the prompt.
- [ ] Category pages with drill-down: folder tree, Flatpak runtimes (which apps share them), containers, system versions, snapshots.
- [ ] Folder explorer: treemap or sunburst plus sortable list; open in Files; copy path.
- [ ] Cleanup page: checkable suggestions, preview of exactly what goes, apply, results with space actually freed.
- [ ] "What's this?" help on every advanced term; details panes with exact numbers for power users.
- [ ] Adaptive layout (narrow windows, 1280×800 Steam Deck desktop mode), dark mode, keyboard navigation.
- [ ] 👤 Visual review against GNOME HIG, then fixes.

Alerts
- [ ] Confirm the desktops' own thresholds (GNOME housekeeping: ~5% free unless >2 GB free, again at 1%; KDE free-space notifier: ~5 GiB) and pick defaults that fire earlier, e.g. 10% or 15 GiB free.
- [ ] `gigamap check --notify`: fast (no scan), run by a systemd user timer every 30 min; desktop notifications over D-Bus (portal in the Flatpak); at most one per kind per day; each says what to free and opens the app.
- [ ] Alerts the desktops don't give: "could report full" risk, `/boot` nearly full (breaks updates), sudden growth (e.g. +10 GB in a day).
- [ ] Settings page: on/off per alert, thresholds. ✔ Simulated with a nearly full fixture image.

## M3 Packaging and release
- [ ] Static musl build of the CLI.
- [ ] Flatpak manifest (GNOME runtime + Rust SDK extension). Inside the sandbox, run analysis on the host with `flatpak-spawn --host` (unprivileged) and the worker with `flatpak-spawn --host pkexec`. ✔ Installed Flatpak shows the same report as the CLI.
- [ ] App icon, desktop file, AppStream metainfo with screenshots.
- [ ] GitHub Actions: build, clippy, tests on every push; release builds (Flatpak bundle, CLI tarball) on tags.
- [ ] Self-hosted Flatpak repo (`.flatpakref`) on GitHub Pages.
- [ ] COPR RPM with a polkit policy (clear prompt text instead of the generic one).
- [ ] 👤 First public release.

## M4 Later
- [ ] History: keep small snapshots of reports and show what grew since last week.
- [ ] Find duplicate files; optional reflink dedupe (stores identical files once) for power users.
- [ ] Translations (gettext) and accessibility pass.
- [ ] `ujust` recipe; propose inclusion in Universal Blue images.
