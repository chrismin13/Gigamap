#!/usr/bin/env bash
# Build a small btrfs filesystem with known contents, for checking the
# sampler's numbers against ground truth. Needs root. Everything lives in
# <workdir>; nothing else on the system is touched.
#
#   sudo tests/btrfs-fixture.sh up    <workdir>
#   sudo tests/btrfs-fixture.sh down  <workdir>
#   sudo tests/btrfs-fixture.sh check <workdir>   # up, verify gigamap, down
#
# Layout (only `home`, `logs` and `srv` are mounted, like a real system where
# snapshots aren't):
#   home/b.bin, home/b-copy.bin  200M random, reflinked (stored once)
#   home/c.bin                   100M random, only in home
#   snapshots/home-1             read-only snapshot taken when home also had
#                                a.bin (300M random), since deleted from home
#   logs/app.log                 400M of repetitive text, zstd-compressed
#   srv/.snapshots/1/snapshot    snapper-style: had x.bin (64M), since deleted
#   timeshift-btrfs/snapshots/2024-05-02_10-00-00/@
#                                Timeshift-style: had y.bin (32M), since deleted
#   srv/.snapshots/2/snapshot    snapper-style: z.bin (16M), still in srv
#
# Expected: home frees ≈100M, home-1 frees ≈300M, logs ≈ its compressed
# size (compsize), hidden snapshot data ≈332M (home-1 + Timeshift; snapper's
# are visible under srv), snapper #1 frees ≈64M, Timeshift ≈32M, snapper #2 ≈0.
# `check` then deletes snapshots through gigamap (btrfs and, if snapper is
# installed, snapper) and checks that non-snapshots and mounted ones are refused.
set -euo pipefail

cmd=${1:?up|down|check}
dir=$(realpath -m "${2:?workdir}")
img=$dir/fs.img
top=$dir/top

snapper_info() { # <dir> <num> <date> <description> <extra xml>
    mkdir "$1"
    cat >"$1/info.xml" <<EOF
<?xml version="1.0"?>
<snapshot>
  <type>single</type>
  <num>$2</num>
  <date>$3</date>
  <uid>0</uid>
  <description>$4</description>
  <cleanup>number</cleanup>$5
</snapshot>
EOF
}

up() {
    mkdir -p "$dir" "$top" "$dir/home" "$dir/logs" "$dir/srv"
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

    btrfs -q subvolume create "$top/srv"
    btrfs -q subvolume create "$top/srv/.snapshots"
    head -c 64M /dev/urandom >"$top/srv/x.bin"
    snapper_info "$top/srv/.snapshots/1" 1 "2024-05-01 10:00:00" "before cleanup" ""
    btrfs -q subvolume snapshot -r "$top/srv" "$top/srv/.snapshots/1/snapshot"
    rm "$top/srv/x.bin"
    head -c 32M /dev/urandom >"$top/srv/y.bin"
    local ts=$top/timeshift-btrfs/snapshots/2024-05-02_10-00-00
    mkdir -p "$ts"
    btrfs -q subvolume snapshot -r "$top/srv" "$ts/@"
    printf '{"created":"1714644000","tags":"W","comments":"weekly backup","type":"btrfs"}\n' >"$ts/info.json"
    rm "$top/srv/y.bin"
    head -c 16M /dev/urandom >"$top/srv/z.bin"
    snapper_info "$top/srv/.snapshots/2" 2 "2024-05-03 10:00:00" "after cleanup" \
        "<userdata><key>important</key><value>yes</value></userdata>"
    btrfs -q subvolume snapshot -r "$top/srv" "$top/srv/.snapshots/2/snapshot"
    sync
    umount "$top"
    loop=$(losetup --find --show "$img")
    mount -o subvol=home "$loop" "$dir/home"
    mount -o subvol=logs "$loop" "$dir/logs"
    mount -o subvol=srv "$loop" "$dir/srv"
    btrfs filesystem sync "$dir/home"
    echo "fixture up on $loop"
    compsize -x "$dir/logs" 2>/dev/null | sed -n 's/^TOTAL/logs on disk:/p' || true
}

down() {
    umount "$dir/ts" "$dir/home" "$dir/logs" "$dir/srv" 2>/dev/null || true
    losetup -j "$img" -O NAME -n | while read -r l; do losetup -d "$l"; done
    rm -rf "$dir"
}

# Print a field of the fixture's report: fs uuid, or a snapshot's id/uuid by path.
q() {
    python3 -I - "$dir/report.json" "$@" <<'EOF'
import json, sys
r = json.load(open(sys.argv[1]))
fs = next(f for f in r["filesystems"] if f["fs"]["label"] == "gigamap-fixture")
if sys.argv[2] == "fs":
    print(fs["fs"]["uuid"])
else:
    s = next(s for s in fs["snapshots"]["snapshots"] if s["path"] == sys.argv[3])
    print(s[sys.argv[2]])
EOF
}

# Whether the fixture has a subvolume at this path (from its top level).
has_subvol() { btrfs subvolume list "$dir/home" | awk '{print $NF}' | grep -qx "$1" || return 1; }

ok() { echo "ok   $*"; }
fail() {
    echo "FAIL $*"
    failed=1
}

# Send one request to a root worker; succeed if its reply is an error containing $2.
refused() {
    local reply
    reply=$(printf '%s\n' "$1" | "$bin" worker | tail -n 1)
    [[ $reply == *'"type":"error"'* && $reply == *"$2"* ]] || {
        echo "     reply: $reply"
        return 1
    }
}

check() {
    bin=${GIGAMAP:-$(dirname "$0")/../target/release/gigamap}
    bin=$(realpath "$bin")
    failed=0
    up
    trap down EXIT
    "$bin" report --json --sample-secs 3 >"$dir/report.json"
    python3 -I - "$dir/report.json" <<'EOF' || failed=1
import json, sys
MIB = 1 << 20
r = json.load(open(sys.argv[1]))
fs = next(f for f in r["filesystems"] if f["fs"]["label"] == "gigamap-fixture")
s = fs["sampled"]
assert s, "no exact measurement (run as root): %s" % fs["sample_error"]
sub = {v["path"]: v for v in s["subvolumes"]}
cat = {c["id"]: c for c in s["categories"]}
snaps = {x["path"]: x for x in fs["snapshots"]["snapshots"]}
def near(v, mib, name):
    ok = abs(v / MIB - mib) <= max(mib * 0.05, 2)
    print("%-4s %-28s %8.1f MiB (expected ~%d)" % ("ok" if ok else "FAIL", name, v / MIB, mib))
    return ok
def snap(path, tool, desc, created):
    x = snaps.get(path)
    good = (x is not None and x["tool"]["kind"] == tool and x["description"] == desc
            and x["created"] == created and x["read_only"] and x["in_use"] is None)
    print("%-4s listed %s as %s" % ("ok" if good else "FAIL", path, tool))
    return good
checks = [
    sub["/snapshots/home-1"]["mounted_at"] is None,
    near(sub["/snapshots/home-1"]["exclusive_bytes"], 300, "snapshot frees"),
    near(sub["/home"]["exclusive_bytes"], 100, "home frees"),
    sub["/logs"]["bytes"] < 30 * MIB,
    near(cat["snapshots"]["bytes"], 332, "hidden snapshot data"),
    fs["snapshots"]["complete"] and len(snaps) == 4,
    snap("/srv/.snapshots/1/snapshot", "snapper", "before cleanup", 1714557600),
    snap("/srv/.snapshots/2/snapshot", "snapper", "after cleanup", 1714730400),
    snaps["/srv/.snapshots/2/snapshot"]["tool"]["important"],
    snap("/timeshift-btrfs/snapshots/2024-05-02_10-00-00/@", "timeshift", "weekly backup", 1714644000),
    snaps["/timeshift-btrfs/snapshots/2024-05-02_10-00-00/@"]["tool"]["tags"] == ["weekly"],
    snap("/snapshots/home-1", "plain", "", snaps["/snapshots/home-1"]["created"]),
    near(snaps["/snapshots/home-1"]["exclusive_bytes"], 300, "home-1 frees (listing)"),
    near(snaps["/srv/.snapshots/1/snapshot"]["exclusive_bytes"], 64, "snapper #1 frees"),
    near(snaps["/srv/.snapshots/2/snapshot"]["exclusive_bytes"], 0, "snapper #2 frees"),
    near(snaps["/timeshift-btrfs/snapshots/2024-05-02_10-00-00/@"]["exclusive_bytes"], 32, "Timeshift frees"),
]
print("logs on disk: %.1f MiB (compressed from 400)" % (sub["/logs"]["bytes"] / MIB))
sys.exit(0 if all(checks) else 1)
EOF

    local fs ts_path=/timeshift-btrfs/snapshots/2024-05-02_10-00-00/@
    fs=$(q fs)
    # Only snapshots found on the system can be deleted: srv itself is refused.
    local srv_uuid
    srv_uuid=$(btrfs subvolume show "$dir/srv" | awk '$1 == "UUID:" {print $2}')
    if refused "{\"type\":\"apply\",\"action\":{\"action\":\"delete-snapshots\",\"fs\":\"$fs\",\"snapshots\":[\"$srv_uuid\"]}}" \
        "not a snapshot"; then ok "refuses to delete a subvolume that isn't a snapshot"; else fail "deleted a non-snapshot?"; fi
    # A mounted snapshot is in use and refused.
    mkdir -p "$dir/ts"
    mount -o "ro,subvol=${ts_path#/}" "$(losetup -j "$img" -O NAME -n | head -n1)" "$dir/ts"
    if refused "{\"type\":\"apply\",\"action\":{\"action\":\"delete-snapshots\",\"fs\":\"$fs\",\"snapshots\":[\"$(q uuid "$ts_path")\"]}}" \
        "in use"; then ok "refuses to delete a mounted snapshot"; else fail "deleted a mounted snapshot?"; fi
    umount "$dir/ts"

    # Delete a plain snapshot (btrfs subvolume delete) by the ID users see.
    "$bin" clean snapshots "$(q id /snapshots/home-1)" --apply --yes | tee "$dir/clean.txt" || true
    if grep -q "runs: btrfs subvolume delete --commit-after --subvolid $(q id /snapshots/home-1) " "$dir/clean.txt" &&
        ! has_subvol snapshots/home-1 && has_subvol srv/.snapshots/1/snapshot; then
        ok "deleted snapshots/home-1 and nothing else"
    else
        fail "deleting snapshots/home-1"
    fi

    # Snapper's own snapshots go through snapper. Its config lives in /etc,
    # so give it one only inside a private mount namespace.
    if command -v snapper >/dev/null && [[ -d /etc/snapper/configs ]]; then
        mkdir -p "$dir/snapper-configs"
        printf 'SUBVOLUME="%s"\nFSTYPE="btrfs"\n' "$dir/srv" >"$dir/snapper-configs/fixture"
        unshare -m --propagation private bash -c \
            'mount --bind "$1" /etc/snapper/configs && "$2" clean snapshots "$3" --apply --yes' \
            _ "$dir/snapper-configs" "$bin" "$(q id /srv/.snapshots/1/snapshot)" | tee "$dir/clean.txt" || true
        if grep -q "runs: snapper --no-dbus -c fixture delete 1$" "$dir/clean.txt" &&
            [[ ! -e $dir/srv/.snapshots/1 ]] && ! has_subvol srv/.snapshots/1/snapshot &&
            [[ -e $dir/srv/.snapshots/2/info.xml ]]; then
            ok "deleted snapper #1 through snapper, kept #2"
        else
            fail "deleting snapper #1 through snapper"
        fi
    else
        echo "skip snapper not installed; its delete path is covered by unit tests"
    fi

    # Alerts: fill the fixture image until free space enters the low-space band
    # (between 1 GiB where desktops warn and half the 3 GiB disk), check that
    # low-space and growth fire once, stay quiet on repeat, and go quiet below 1 GiB.
    local astate=$dir/alerts-state.json acfg=$dir/alerts-config.json
    "$bin" check --path "$dir/home" --record --json --state "$astate" --config "$acfg" >"$dir/check0.json"
    local fill_mb
    fill_mb=$(python3 -I -c 'import os, sys; st=os.statvfs(sys.argv[1]); free=st.f_bavail*st.f_frsize; print(max(0, (free - (1280<<20)) >> 20))' "$dir/home")
    if (( fill_mb > 0 )); then
        dd if=/dev/zero of="$dir/home/fill.bin" bs=1M count="$fill_mb" status=none
        sync
    fi
    "$bin" check --path "$dir/home" --record --json --state "$astate" --config "$acfg" --growth-gib 0.5 >"$dir/check1.json"
    "$bin" check --path "$dir/home" --record --json --state "$astate" --config "$acfg" --growth-gib 0.5 >"$dir/check2.json"
    dd if=/dev/zero of="$dir/home/fill2.bin" bs=1M count=512 status=none
    sync
    "$bin" check --path "$dir/home" --json --state "$dir/alerts-state-fresh.json" --config "$acfg" >"$dir/check3.json"
    rm -f "$dir/home/fill.bin" "$dir/home/fill2.bin"
    python3 -I - "$dir/check0.json" "$dir/check1.json" "$dir/check2.json" "$dir/check3.json" <<'EOF' || failed=1
import json, sys
c0, c1, c2, c3 = [json.load(open(p)) for p in sys.argv[1:]]
def by_kind(c, k): return [a for a in c["alerts"] if a["kind"] == k]
assert not by_kind(c0, "low-space"), f"unexpected early alert: {c0}"
ls1 = by_kind(c1, "low-space")
gr1 = by_kind(c1, "growth")
assert ls1 and ls1[0]["due"], f"low-space should be due: {c1}"
assert gr1 and gr1[0]["due"], f"growth should be due: {c1}"
ls2 = by_kind(c2, "low-space")
gr2 = by_kind(c2, "growth")
assert ls2 and not ls2[0]["due"], f"low-space should be quiet on repeat: {c2}"
assert gr2 and not gr2[0]["due"], f"growth should be quiet on repeat: {c2}"
ls3 = by_kind(c3, "low-space")
assert ls3 and not ls3[0]["due"] and "desktop" in (ls3[0]["quiet_because"] or ""), f"should stay quiet below 1 GiB: {c3}"
print("ok   alerts: low-space, growth, once-a-day, and quiet below 1 GiB on nearly-full fixture")
EOF
    return "$failed"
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
