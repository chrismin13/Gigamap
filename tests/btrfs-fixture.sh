#!/usr/bin/env bash
# Build a small btrfs filesystem with known contents, for checking the
# sampler's numbers against ground truth. Needs root. Everything lives in
# <workdir>; nothing else on the system is touched.
#
#   sudo tests/btrfs-fixture.sh up   <workdir>
#   sudo tests/btrfs-fixture.sh down <workdir>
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

cmd=${1:?up|down}
dir=$(realpath -m "${2:?workdir}")
img=$dir/fs.img
top=$dir/top

case $cmd in
up)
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
    ;;
down)
    umount "$dir/home" "$dir/logs" 2>/dev/null || true
    losetup -j "$img" -O NAME -n | while read -r l; do losetup -d "$l"; done
    rm -rf "$dir"
    ;;
*)
    echo "usage: $0 up|down <workdir>" >&2
    exit 2
    ;;
esac
