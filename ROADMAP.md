# Roadmap

How to use this: work top to bottom. Take the first unchecked item, finish it, tick it in the same commit, push. Each item says when it's done ("✔") and how to check it. Stop only for:
- ❓ a decision for the owner (record the answer here, then continue)
- 👤 something that needs the owner (password prompts, visual sign-off, changing real data)

Verify without touching real data: read-only runs on this machine, `tests/btrfs-fixture.sh check`, small throwaway test setups in a scratch folder, CI, or GUI screenshots.

## Decisions
- GUI: plain gtk4-rs with Blueprint layouts.
- App ID: `com.chrismin13.Gigamap`. Not for Flathub: ship via GitHub Releases (Flatpak bundle, CLI) and a self-hosted Flatpak repo.
- Regular (non-atomic) distros get basic support.
- Background alerts are essential. They must not duplicate GNOME/KDE low-space warnings: warn earlier or about different things, and stay quiet once the desktop's own warning applies.
- No test VM. Anything that changes the real system is first run by the owner (👤).

## M0 Done
- [x] Report: categories that add up to disk usage, health findings, suggestions, `--json`
- [x] Flatpak, containers, folder drill-down (`inspect`)
- [x] Exact sizes via extent sampling (root), snapshots/hidden storage areas
- [x] Root worker over pkexec; cleanup actions with plan/apply (`clean`)

## M1 CI
- [ ] GitHub Actions on every push and PR: `cargo fmt --check`, `cargo clippy -- -D warnings`, `cargo test`, release build. ✔ Green run on GitHub.
- [ ] CI job running `tests/btrfs-fixture.sh check` (runners have sudo; install btrfs-progs). ✔ Green run.
- [ ] Release workflow on `v*` tags: static musl CLI tarball attached to a GitHub Release. ✔ A test tag produces a release, then delete it.

## M2 CLI/core complete
Every item: a provider in `gigamap-core`, shown in `report`/`inspect`, actions in `cleanup`, plain wording.

Operating system
- [ ] Size of each system version: walk ostree commits (GVariant objects in `/sysroot/ostree/repo`) to find objects only one version uses. ✔ A scratch ostree repo with two commits sharing files gives the exact expected sizes; read-only on this machine once an update leaves a previous version.
- [ ] Actions: remove previous version (`rpm-ostree cleanup -r`), clear update cache (`cleanup -m`), unpin. "Review" risk, with clear wording about losing the way back. 👤 First real run by the owner.
- [ ] `/boot` filling up: warn above 80% with a plain explanation.

Snapshots
- [ ] List snapshots from snapper, Timeshift and btrfs-assistant with name, date and "frees if deleted" (from sampling). ✔ Fixture with a snapper-style layout.
- [ ] Action: delete selected snapshots (`snapper delete` when snapper owns them, otherwise `btrfs subvolume delete`), root, review risk. ✔ Fixture.

Disk health
- [ ] Balance action for the "could report full" problem: filtered balance in steps (dusage 0→5→10→20), progress streamed through the worker, cancellable. ✔ Fixture filled on purpose; unallocated space goes up.
- [ ] Warn when the disk is >90% full or metadata >75%, with what to do.

Safer cleanup
- [ ] Personal data (e.g. leftover app data) goes to the trash instead of being deleted, using the freedesktop trash format directly; caches and temporary files are still deleted. ✔ Fake-home test: item appears in Trash with a valid `.trashinfo`.

Exact numbers everywhere
- [ ] Sampler attributes samples to items (each Flatpak ref, container, top folder) so `inspect` shows exact "frees" with `--root`. ✔ Fixture, and real disk totals add up.

More things that use space
- [ ] Steam: library folders (`libraryfolders.vdf`), per-game sizes from app manifests, shader cache. Action: clear shader caches.
- [ ] Developer caches as named items with actions: cargo, npm/pnpm/bun, pip/uv, go, Homebrew (`brew cleanup`).
- [ ] Virtual machine disks: real vs. apparent size of sparse images; which VM owns each.
- [ ] Docker (rootful and rootless), alongside podman.
- [ ] Crash dumps (`/var/lib/systemd/coredump`), thumbnails, browser caches.
- [ ] Biggest and oldest files anywhere (power users): `gigamap files --largest/--oldest`.

Reach
- [ ] Regular distros: `/home` paths; non-btrfs main disk in walk-only mode. ✔ Run inside a Fedora Workstation container.
- [ ] Stable `--json` for every command, shown by example in README.

## M3 GTK app (GTK4 + libadwaita)
Build and ship pipeline first
- [ ] Dev environment: GTK4/libadwaita in the toolbox (`podman exec` as the user) or `flatpak-builder` with GNOME SDK 50. Crate `gigamap-gtk` opens a window. ✔ Builds and runs.
- [ ] Flatpak manifest (GNOME runtime + Rust SDK extension), bundling the static CLI. Inside the sandbox, analysis runs on the host via `flatpak-spawn --host`, the worker via `flatpak-spawn --host pkexec`. ✔ Installed bundle shows the same report as the CLI.
- [ ] CI builds the Flatpak bundle on every push (downloadable artifact) and attaches it to the GitHub Release on tags. ✔ Green run; bundle installs.
- [ ] Screenshot harness so agents can see the UI: app in a headless compositor (e.g. weston in the toolbox), each page captured to PNG. ✔ `scripts/screenshot.sh <page>` produces an image.

Pages
- [ ] Scanning runs in the background with live progress and can be cancelled; the window never freezes. Results stay while the app is open and refresh when you return to it; every new launch rescans.
- [ ] Overview: disk bar, categories with short explanations, "worth knowing" cards, "could be freed" summary.
- [ ] "Unlock exact sizes" button: starts the worker (pkexec), shows progress, upgrades numbers in place. 👤 Check the prompt.
- [ ] Category pages with drill-down: folder tree, Flatpak runtimes (which apps share them), containers, system versions, snapshots.
- [ ] Folder explorer: treemap or sunburst plus sortable list; open in Files; copy path.
- [ ] Cleanup page: checkable suggestions, preview of exactly what goes, apply, results with space actually freed.
- [ ] "What's this?" help on every advanced term; details panes with exact numbers for power users.
- [ ] Adaptive layout (narrow windows, 1280×800), dark mode, keyboard navigation.
- [ ] 👤 Visual review against GNOME HIG, then fixes.

Alerts
- [ ] Confirm the desktops' own thresholds (GNOME housekeeping: ~5% free unless >2 GB free, again at 1%; KDE free-space notifier: ~5 GiB) and pick defaults that fire earlier, e.g. 10% or 15 GiB free.
- [ ] `gigamap check --notify`: fast (no scan), run by a systemd user timer every 30 min; desktop notifications over D-Bus (portal in the Flatpak); at most one per kind per day; each says what to free and opens the app.
- [ ] Alerts the desktops don't give: "could report full" risk, `/boot` nearly full (breaks updates), sudden growth (e.g. +10 GB in a day).
- [ ] Settings page: on/off per alert, thresholds. ✔ Simulated with a nearly full fixture image.

## M4 Release
- [ ] App icon, desktop file, AppStream metainfo with screenshots.
- [ ] Privacy statement in README and metainfo: no telemetry, nothing leaves the machine.
- [ ] Self-hosted Flatpak repo (`.flatpakref`) on GitHub Pages, updated by the release workflow.
- [ ] COPR RPM with a polkit policy (clear prompt text instead of the generic one).
- [ ] Security review of the worker and cleanup code; fix findings.
- [ ] 👤 First public release.

## M5 Later
- [ ] History: keep small snapshots of reports and show what grew since last week.
- [ ] Second and external drives (e.g. Steam libraries on ext4/NTFS) in the breakdown.
- [ ] Bazzite Game Mode: alerts aren't visible there; show missed alerts on return to Desktop Mode.
- [ ] bootc/composefs layout changes as Fedora adopts them.
- [ ] Find duplicate files; optional reflink dedupe (stores identical files once) for power users.
- [ ] Translations (gettext) and accessibility pass.
- [ ] `ujust` recipe; propose inclusion in Universal Blue images.
