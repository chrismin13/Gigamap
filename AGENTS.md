# Agent notes

What Gigamap is and how it's built: see README.md. What to build next: ROADMAP.md (follow its instructions at the top).

## Rules
- Write for everyday users: plain words; briefly explain advanced terms (snapshot, runtime, subvolume…) where they appear. Never drop features to simplify.
- Also serve power users: everything should be drillable in depth, with precise numbers and powerful actions. Depth, not jargon.
- Keep docs minimal and brief without losing important info. Only agent instructions go here.
- Minimal unit tests: only what could delete the wrong thing, double-count, or misjudge what's in use. Prefer checking against the real system or `tests/btrfs-fixture.sh check`.
- `gigamap-core`: no GTK, no C libraries. Read state directly; change it through each system's own tool. Open host paths via `host::Host`.
- Cleanup: typed actions only; `apply` re-plans and re-validates. Users' files are changed as that user, never as root. The worker only applies root actions. Bump `worker::PROTOCOL` on breaking changes.
- Never run destructive actions on the dev machine without asking.
- Before every push run `scripts/check.sh` (fmt, clippy, unit tests; seconds). Slow tests are `#[ignore]` and run in CI only. A red CI run gets fixed before anything else.

## Dev
- The shell runs as the user; `sudo` needs the owner's password, so root-only checks run in CI (fixture job).
- Agent worktrees: build with `CARGO_TARGET_DIR=~/.cache/gigamap/agent-target` (shared; each worktree's own `target/` is ~4 GiB and filled the disk once). Delete leftover `target/` dirs when done.
- Check exact measurement: `sudo tests/btrfs-fixture.sh check <scratch dir>`.
- GTK app: `scripts/gtk.sh` (build/check/run in the GNOME SDK). To see a page, `scripts/screenshot.sh <page>` and read the PNG it prints; a new page needs a `--screenshot` name in `gigamap-gtk`.
