#!/usr/bin/env bash
# Fast local checks (seconds on a warm build). Slow tests are #[ignore]d and
# run in CI: `cargo test -- --include-ignored`.
set -euo pipefail
cd "$(dirname "$0")/.."
cargo fmt --check
cargo clippy -q --all-targets -- -D warnings
cargo test -q
