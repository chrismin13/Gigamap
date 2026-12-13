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
- Low-space alert defaults: warn when free (space normal users can write) < clamp(10% of size, 10 GiB, 50 GiB); again when free halves; at most once a day per filesystem; watch the filesystems behind /var and /home (skip the read-only root); go quiet below 1 GiB free (GNOME's own warning: <5% and <1 GiB; KDE's: <5% and <200 MiB, both checked every minute).
- Trash: always `~/.local/share/Trash` (not `$XDG_DATA_HOME`, which Flatpak points into the sandbox). Items on another filesystem go to its `.Trash/$uid` or `.Trash-$uid`; if neither works nothing is moved (no copying). `directorysizes` isn't written (optional cache, file managers rebuild it).
- System versions: unpinning is part of "remove older versions" (unpin, then `rpm-ostree cleanup -r`) so the preview lists exactly what goes. Clearing rpm-ostree's package lists (`cleanup -m`) is "safe" (re-downloaded); removing versions is "review".
- Snapshots: snapper's are deleted with `snapper --no-dbus -c <config> delete <n>` (runs inside the worker without snapperd, so the fixture can test it); all others (Timeshift, Btrfs Assistant restore backups, plain ones) with `btrfs subvolume delete --subvolid`. Timeshift's small record folder (`info.json`) stays behind; switch to `timeshift --delete` once that can be tested. Deleting needs chosen IDs (or `all`).

## M0 Done
- [x] Report: categories that add up to disk usage, health findings, suggestions, `--json`
- [x] Flatpak, containers, folder drill-down (`inspect`)
- [x] Exact sizes via extent sampling (root), snapshots/hidden storage areas
- [x] Root worker over pkexec; cleanup actions with plan/apply (`clean`)

## M1 CI
Local checks must stay fast (seconds): fmt, clippy, unit tests. Everything slow runs only in CI.
- [x] `scripts/check.sh`: the fast local checks. Slow tests (e.g. the worker test that scans the real disk) are `#[ignore]` locally and run in CI with `--include-ignored`. ✔ Runs in a few seconds on a warm build.
- [x] Pin the Rust toolchain (`rust-toolchain.toml`) so local and CI builds match.
- [x] GitHub Actions on every push and PR: fmt, `clippy -D warnings`, all tests, release build, `cargo deny` (known vulnerabilities, GPL-compatible licenses). ✔ Green run on GitHub.
- [x] CI job running `tests/btrfs-fixture.sh check` (runners have sudo; install btrfs-progs). ✔ Green run.
- [x] Release workflow on `v*` tags: static musl CLI tarball attached to a GitHub Release. ✔ A test tag produces a release, then delete it.

## M2 CLI/core complete
Every item: a provider in `gigamap-core`, shown in `report`/`inspect`, actions in `cleanup`, plain wording.

Operating system
- [x] Size of each system version: walk ostree commits (GVariant objects in `/sysroot/ostree/repo`) to find objects only one version uses. ✔ A scratch ostree repo with two commits sharing files gives the exact expected sizes; read-only on this machine once an update leaves a previous version.
- [ ] Actions: remove previous version (`rpm-ostree cleanup -r`), clear update cache (`cleanup -m`), unpin. "Review" risk, with clear wording about losing the way back. Built (`clean os-previous`, `os-pinned`, `os-update-cache`); previews checked. 👤 First real run by the owner.
- [x] `/boot` filling up: warn above 80% with a plain explanation.
- [ ] Action: remove a leftover `rpmostree/live-apply` ref (rpm-ostree never drops it if the running version wasn't live-changed; 10 GB here). Needs `/sysroot` writable in a private mount namespace, then `rpm-ostree cleanup -b`. Built (`clean os-live-apply`); preview checked. 👤 First real run by the owner.

Snapshots
- [x] List snapshots from snapper, Timeshift and btrfs-assistant with name, date and "frees if deleted" (from sampling). ✔ Fixture with a snapper-style layout.
- [x] Action: delete selected snapshots (`snapper delete` when snapper owns them, otherwise `btrfs subvolume delete`), root, review risk. ✔ Fixture.

Disk health
- [x] Balance action for the "could report full" problem: filtered balance in steps (dusage 0→5→10→20), progress streamed through the worker, cancellable. ✔ Fixture filled on purpose; unallocated space goes up.
- [x] Warn when the disk is >90% full or metadata >75%, with what to do.

Safer cleanup
- [x] Personal data (e.g. leftover app data) goes to the trash instead of being deleted, using the freedesktop trash format directly; caches and temporary files are still deleted. ✔ Fake-home test: item appears in Trash with a valid `.trashinfo`.

Exact numbers everywhere
- [ ] Sampler attributes samples to items (each Flatpak ref, container, top folder) so `inspect` shows exact "frees" with `--root`. ✔ Fixture, and real disk totals add up. (Built for top folders, Flatpak refs, Podman/Docker containers, images and volumes, Steam games, dev caches, VM disks, named caches and OS versions; checked by unit tests and `btrfs-fixture.sh`. 👤 Check on the real disk with `--root` that totals add up.)

More things that use space
- [x] Steam: library folders (`libraryfolders.vdf`), per-game sizes from app manifests, shader cache. Action: clear shader caches.
- [x] Developer caches as named items with actions: cargo, npm/pnpm/bun, pip/uv, go, Homebrew (`brew cleanup`).
- [x] Virtual machine disks: real vs. apparent size of sparse images; which VM owns each.
- [x] Docker (rootful and rootless), alongside podman.
- [x] Crash dumps (`/var/lib/systemd/coredump`), thumbnails, browser caches.
- [x] Biggest and oldest files anywhere (power users): `gigamap files --largest/--oldest`.

Reach
- [x] Regular distros: `/home` paths; non-btrfs main disk in walk-only mode. ✔ Run inside a Fedora Workstation container.
- [x] Stable `--json` for every command, shown by example in README.

## M3 GTK app (GTK4 + libadwaita)
Build and ship pipeline first
- [x] Dev environment: GTK4/libadwaita in the toolbox (`podman exec` as the user) or `flatpak-builder` with GNOME SDK 50. Crate `gigamap-gtk` opens a window. ✔ Builds and runs. (`scripts/gtk.sh`, GNOME SDK 50; `scripts/check.sh` lints it when the SDK is installed.)
- [x] Flatpak manifest (GNOME runtime + Rust SDK extension), bundling the static CLI. Inside the sandbox, analysis runs on the host via `flatpak-spawn --host`, the worker via `flatpak-spawn --host pkexec`. The worker launcher refuses to elevate a binary a normal user can write to (a per-user install would let any program swap it and gain root); the app steers to a system-wide install. ✔ Installed bundle shows the same report as the CLI; a user-writable copy is refused. (`flatpak/com.chrismin13.Gigamap.yml`, `scripts/flatpak.sh`. Checked with a `--user` install: category totals match the CLI's; unlocking is refused with the system-wide install hint. 👤 Unlock from a system-wide install, which needs your password.)
- [x] CI builds the Flatpak bundle on every push (downloadable artifact) and attaches it to the GitHub Release on tags. ✔ Green run; bundle installs. (`.github/workflows/flatpak.yml`, called from `ci.yml` and `release.yml`; also lints `gigamap-gtk` and validates desktop/AppStream metadata. Checked: CI run green and artifact bundle installs; release tag attached `gigamap-<tag>-x86_64.flatpak`.)
- [x] Screenshot harness so agents can see the UI: app in a headless compositor (e.g. weston in the toolbox), each page captured to PNG. ✔ `scripts/screenshot.sh <page>` produces an image. (GTK's Broadway backend in the GNOME SDK, offline; pages: scanning, overview, unlock.)

Pages
- [x] Scanning runs in the background with live progress and can be cancelled; the window never freezes. Results stay while the app is open and refresh when you return to it; every new launch rescans.
- [x] Overview: disk bar, categories with short explanations, "worth knowing" cards, "could be freed" summary.
- [ ] "Unlock exact sizes" button: starts the worker (pkexec), shows progress, upgrades numbers in place. (Built: shared root worker, in-place progress bar, cancel, refusal dialog.) 👤 Check the prompt.
- [x] Category pages with drill-down: folder tree, Flatpak runtimes (which apps share them), containers, system versions, snapshots.
- [x] Folder explorer: treemap or sunburst plus sortable list; open in Files; copy path; Move to Trash with undo and Delete Permanently (confirmed), from the ⋮ menu, right-click, long-press or Delete/Shift+Delete. (Checked through the worker on scratch files and by the owner in the app.)
- [ ] Cleanup page: checkable suggestions, preview of exactly what goes, apply, results with space actually freed. (Built: snapshots chosen one by one, dry-run preview, your files cleaned as you and system-wide ones through the administrator worker, free space measured before and after. Checked with a real worker on a fake home (bwrap) and `GIGAMAP_DRY_RUN=1`.) 👤 First real apply from the GUI, including one system-wide action (password prompt).
- [x] "What's this?" help on every advanced term; details panes with exact numbers for power users.
- [ ] Adaptive layout (narrow windows, 1280×800), dark mode, keyboard navigation.
- [ ] 👤 Visual review against GNOME HIG, then fixes.

Alerts
- [x] Confirm the desktops' own thresholds (GNOME housekeeping: ~5% free unless >2 GB free, again at 1%; KDE free-space notifier: ~5 GiB) and pick defaults that fire earlier, e.g. 10% or 15 GiB free.
- [x] `gigamap check --notify`: fast (no scan), every 30 min; at most one alert per kind per day; each says what to free and opens the app. Flatpak: background portal (ask once to run at login, then a small idle process) and notification portal. CLI/RPM installs: systemd user timer and D-Bus notifications.
- [x] Alerts the desktops don't give: "could report full" risk, `/boot` nearly full (breaks updates), sudden growth (e.g. +10 GB in a day).
- [ ] Settings page: on/off per alert, thresholds. ✔ Simulated with a nearly full fixture image. (Done: `~/.config/gigamap/alerts.json`, `gigamap alerts set`, and nearly-full fixture check in `tests/btrfs-fixture.sh`. Left: GTK Settings page UI.)

## M4 Release
- [x] App icon, desktop file, AppStream metainfo with screenshots. (`data/icons/`, `data/com.chrismin13.Gigamap.desktop`, `data/com.chrismin13.Gigamap.metainfo.xml`, `data/screenshots/overview{,-dark}.png`; validated with `desktop-file-validate` and `appstreamcli validate --no-net` and installed in the Flatpak.)
- [x] Privacy statement in README and metainfo: no telemetry, nothing leaves the machine.
- [x] Self-hosted Flatpak repo (`.flatpakref`) on GitHub Pages, updated by the release workflow. (`scripts/flatpak-repo.sh`, `flatpak-pages` job in `release.yml`, GitHub Pages at `https://gigamap.chrismin13.com` with the install page `pages/index.html`; 👤 set the custom domain in the repo's Pages settings. Checked with throwaway tag `v0.0.0-flatpaktest` — live `.flatpakref` installed cleanly — then deleted the test release and tag. Signed with the `FLATPAK_GPG_KEY` secret (required: system installs refuse unsigned repos); the key is in the owner's GPG keyring as "Gigamap Flatpak repository" — losing it breaks updates for existing installs.)
- [ ] COPR RPM with a polkit policy (clear prompt text instead of the generic one). Spec (`packaging/rpm/gigamap.spec`), `.copr/Makefile` (offline vendored SRPM), and polkit policy (`data/com.chrismin13.Gigamap.policy`, DTD-validated) built and checked via `rpmbuild --rebuild` in a Fedora 45 container. 👤 Create the COPR project on copr.fedorainfracloud.org pointing to this repo (method: Make srpm) and enable GitHub webhook rebuilds.
- [x] "Report a problem": copies the report and recent errors for pasting into a GitHub issue (no telemetry). (`gigamap report-problem`; `gigamap_core::problem` for the app's button; errors kept in `~/.local/state/gigamap/errors.jsonl`.)
- [x] Security review of the worker and cleanup code; fix findings. (Findings and fixes in the commit message.)
- [ ] 👤 Beta: a few people on other atomic systems (Silverblue, Bluefin, Aurora) send `gigamap report --json`; fix what differs from expectations.
- [x] 👤 First public release. (v0.1.1: GitHub Release with the CLI tarball and Flatpak bundle; website and Flatpak repo updated.)

## M5 Later
- [x] History: keep small snapshots of reports and show what grew since last week. (`gigamap history [--days N]`, a "Grew since last week" section and `growth` in `report --json`. Summaries in `~/.local/state/gigamap/history.json`: reports (CLI, and the app's unprivileged ones via the worker) add totals, categories and the biggest folders; the alerts check adds disk totals. Hourly for 2 days, daily for 2 weeks, weekly for 26 weeks. Checked on this machine with a scratch state folder. Left: show it in the GTK app; the app's unlocked (root) reports aren't recorded yet.)
- [x] Second and external drives (e.g. Steam libraries on ext4/NTFS) in the breakdown. (Any non-system disk partition gets its own breakdown, marked `drive: second|external` (USB/memory card from sysfs); files on it count as "Your files", Steam libraries anywhere as games. Boot partitions, network shares, RAM disks and loop images skipped. Checked read-only here (no extra drives: unchanged) and with a scratch-folder host in `report::tests`. 👤 Check with a real USB drive or games disk.)
- [ ] Bazzite Game Mode: alerts aren't visible there; show missed alerts on return to Desktop Mode.
- [ ] bootc/composefs layout changes as Fedora adopts them.
- [x] Find duplicate files; optional reflink dedupe (stores identical files once) for power users. (`gigamap duplicates`: size, then BLAKE3 of both ends, then of everything; hard links once; copies already sharing storage recognized via FIEMAP, so "could free" is real. `--dedupe` is the typed `DedupeFiles` action using FIDEDUPERANGE, run as the owner. Checked in a scratch folder on the btrfs home: found, deduped, contents unchanged, `btrfs fi du` shows them shared.)
- [ ] Translations (gettext) and accessibility pass.
- [ ] `ujust` recipe; propose inclusion in Universal Blue images.
