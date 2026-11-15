#!/usr/bin/env bash
# Build a small btrfs filesystem with known contents, for checking the
# sampler's numbers against ground truth. Needs root. Everything lives in
# <workdir>; nothing else on the system is touched.
#
#   sudo tests/btrfs-fixture.sh up    <workdir>
#   sudo tests/btrfs-fixture.sh down  <workdir>
#   sudo tests/btrfs-fixture.sh check <workdir>   # up, verify gigamap, down
#
# Layout (only `home` and `logs` are mounted, like a real system where
# snapshots aren't):
#   home/b.bin, home/b-copy.bin  200M random, reflinked (stored once)
#   home/c.bin                   100M random, only in home
#   snapshots/home-1             read-only snapshot taken when home also had
#                                a.bin (300M random), since deleted from home
#   logs/app.log                 400M of repetitive text, zstd-compressed
#
# Expected: home frees ≈100M, snapshot frees ≈300M, logs ≈ its compressed
# size (compsize), snapshot-only data ≈300M.
set -euo pipefail

cmd=${1:?up|down|check}
dir=$(realpath -m "${2:?workdir}")
img=$dir/fs.img
top=$dir/top

up() {
    mkdir -p "$dir" "$top" "$dir/home" "$dir/logs"
    truncate -s 3G "$img"
    mkfs.btrfs -q -L gigamap-fixture "$img"
    mount -o loop "$img" "$top"
    btrfs -q subvolume create "$top/home"
    btrfs -q subvolume create "$top/logs"
    btrfs property set "$top/logs" compression zstd
    head -c 300M /dev/urandom >"$top/home/a.bin"
    head -c 200M /dev/urandom >"$top/home/b.bin"
    cp --reflink=always "$top/home/b.bin" "$top/home/b-copy.bin"
    mkdir "$top/snapshots"
    btrfs -q subvolume snapshot -r "$top/home" "$top/snapshots/home-1"
    rm "$top/home/a.bin"
    head -c 100M /dev/urandom >"$top/home/c.bin"
    yes "a highly compressible log line with some text in it" | head -c 400M >"$top/logs/app.log" || true
    sync
    umount "$top"
    loop=$(losetup --find --show "$img")
    mount -o subvol=home "$loop" "$dir/home"
    mount -o subvol=logs "$loop" "$dir/logs"
    btrfs filesystem sync "$dir/home"
    echo "fixture up on $loop"
    compsize -x "$dir/logs" 2>/dev/null | sed -n 's/^TOTAL/logs on disk:/p' || true
}

down() {
    umount "$dir/home" "$dir/logs" 2>/dev/null || true
    losetup -j "$img" -O NAME -n | while read -r l; do losetup -d "$l"; done
    rm -rf "$dir"
}

check() {
    local bin=${GIGAMAP:-$(dirname "$0")/../target/release/gigamap}
    up
    trap down EXIT
    "$bin" report --json --sample-secs 3 | python3 -I -c '
import json, sys
MIB = 1 << 20
r = json.load(sys.stdin)
fs = next(f for f in r["filesystems"] if f["fs"]["label"] == "gigamap-fixture")
s = fs["sampled"]
assert s, "no exact measurement (run as root): %s" % fs["sample_error"]
sub = {v["path"]: v for v in s["subvolumes"]}
cat = {c["id"]: c for c in s["categories"]}
def near(v, mib, name):
    ok = abs(v / MIB - mib) <= mib * 0.05
    print("%-4s %-28s %8.1f MiB (expected ~%d)" % ("ok" if ok else "FAIL", name, v / MIB, mib))
    return ok
checks = [
    sub["/snapshots/home-1"]["mounted_at"] is None,
    near(sub["/snapshots/home-1"]["exclusive_bytes"], 300, "snapshot frees"),
    near(sub["/home"]["exclusive_bytes"], 100, "home frees"),
    sub["/logs"]["bytes"] < 30 * MIB,
    near(cat["snapshots"]["bytes"], 300, "snapshot-only data"),
]
print("logs on disk: %.1f MiB (compressed from 400)" % (sub["/logs"]["bytes"] / MIB))
sys.exit(0 if all(checks) else 1)
'
}

case $cmd in
up) up ;;
down) down ;;
check) check ;;
*)
    echo "usage: $0 up|down|check <workdir>" >&2
    exit 2
    ;;
esac
