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
#   home/shared-a/f.bin,
#   home/shared-b/f.bin          64M random, reflinked across two folders
#   home/only/d.bin              32M random, only in home/only
#   snapshots/home-1             read-only snapshot taken when home also had
#                                a.bin (300M random), since deleted from home
#   logs/app.log                 400M of repetitive text, zstd-compressed
#   srv/.snapshots/1/snapshot    snapper-style: had x.bin (64M), since deleted
#   timeshift-btrfs/snapshots/2024-05-02_10-00-00/@
#                                Timeshift-style: had y.bin (32M), since deleted
#   srv/.snapshots/2/snapshot    snapper-style: z.bin (16M), still in srv
#
# Expected: home frees ≈196M, home-1 frees ≈300M, logs ≈ its compressed
# size (compsize), hidden snapshot data ≈332M (home-1 + Timeshift; snapper's
# are visible under srv), snapper #1 frees ≈64M, Timeshift ≈32M, snapper #2 ≈0.
# Per-folder exact sizes: home loose ≈300M (frees ≈100M), shared-a & shared-b
# ≈32M each (frees ≈0), only ≈32M (frees ≈32M), and folders sum to category.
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
    mkdir "$top/home/shared-a" "$top/home/shared-b" "$top/home/only"
    head -c 64M /dev/urandom >"$top/home/shared-a/f.bin"
    cp --reflink=always "$top/home/shared-a/f.bin" "$top/home/shared-b/f.bin"
    head -c 32M /dev/urandom >"$top/home/only/d.bin"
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
    python3 -I - "$dir/report.json" "$dir" <<'EOF' || failed=1
import json, sys
MIB = 1 << 20
r = json.load(open(sys.argv[1]))
root = sys.argv[2]
fs = next(f for f in r["filesystems"] if f["fs"]["label"] == "gigamap-fixture")
s = fs["sampled"]
assert s, "no exact measurement (run as root): %s" % fs["sample_error"]
sub = {v["path"]: v for v in s["subvolumes"]}
cat = {c["id"]: c for c in s["categories"]}
snaps = {x["path"]: x for x in fs["snapshots"]["snapshots"]}
folders = {(f["path"], f["loose_files"]): f for f in fs["breakdown"]["scan"]["folders"]}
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
def fexact(rel, loose):
    f = folders[(f"{root}/{rel}", loose)]
    assert f["exact"] is not None, f"missing exact for {rel} (loose={loose})"
    return f, f["exact"]
home_f, home_e = fexact("home", True)
sha_f, sha_e = fexact("home/shared-a", False)
shb_f, shb_e = fexact("home/shared-b", False)
only_f, only_e = fexact("home/only", False)
logs_f, logs_e = fexact("logs", True)
home_cat = home_f["category"]
cat_folder_sum = sum(
    f["exact"]["bytes"]
    for f in folders.values()
    if f["category"] == home_cat and f["exact"] is not None
)
checks = [
    sub["/snapshots/home-1"]["mounted_at"] is None,
    near(sub["/snapshots/home-1"]["exclusive_bytes"], 300, "snapshot frees"),
    near(sub["/home"]["exclusive_bytes"], 196, "home frees"),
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
    near(home_e["bytes"], 300, "home folder exact bytes"),
    near(home_e["exclusive_bytes"], 100, "home folder exact frees"),
    near(sha_e["bytes"], 32, "shared-a exact bytes"),
    near(sha_e["exclusive_bytes"], 0, "shared-a exact frees"),
    near(shb_e["bytes"], 32, "shared-b exact bytes"),
    near(shb_e["exclusive_bytes"], 0, "shared-b exact frees"),
    near(only_e["bytes"], 32, "only exact bytes"),
    near(only_e["exclusive_bytes"], 32, "only exact frees"),
    logs_e["bytes"] < 30 * MIB,
    abs(logs_e["bytes"] - logs_e["exclusive_bytes"]) <= 2 * MIB,
    near(cat_folder_sum, cat[home_cat]["bytes"] / MIB, "folders sum to category"),
]
print("logs on disk: %.1f MiB (compressed from 400)" % (sub["/logs"]["bytes"] / MIB))
sys.exit(0 if all(checks) else 1)
EOF

    local home_cat
    home_cat=$(python3 -I - "$dir/report.json" "$dir/home" <<'EOF'
import json, sys
r = json.load(open(sys.argv[1]))
fs = next(f for f in r["filesystems"] if f["fs"]["label"] == "gigamap-fixture")
f = next(f for f in fs["breakdown"]["scan"]["folders"] if f["path"] == sys.argv[2] and f["loose_files"])
print(f["category"])
EOF
    )
    if "$bin" inspect "$home_cat" --sample-secs 1 | grep -q "frees"; then
        ok "inspect shows exact frees"
    else
        fail "inspect missing frees column"
    fi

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
    # Wait for deleted snapshots to be reclaimed first so statvfs sees real free space.
    btrfs subvolume sync "$dir/home" >/dev/null 2>&1 || true
    btrfs filesystem sync "$dir/home"
    local astate=$dir/alerts-state.json acfg=$dir/alerts-config.json
    "$bin" check --path "$dir/home" --record --json --state "$astate" --config "$acfg" >"$dir/check0.json"
    local fill_mb
    for _ in 1 2; do
        fill_mb=$(python3 -I -c 'import os, sys; st=os.statvfs(sys.argv[1]); free=st.f_bavail*st.f_frsize; print(max(0, (free - (1200<<20)) >> 20))' "$dir/home")
        if (( fill_mb > 32 )); then
            dd if=/dev/zero of="$dir/home/fill.bin" bs=1M count="$fill_mb" conv=notrunc oflag=append status=none
            btrfs filesystem sync "$dir/home"
        fi
    done
    "$bin" check --path "$dir/home" --record --json --state "$astate" --config "$acfg" --growth-gib 0.3 >"$dir/check1.json"
    "$bin" check --path "$dir/home" --record --json --state "$astate" --config "$acfg" --growth-gib 0.3 >"$dir/check2.json"
    fill_mb=$(python3 -I -c 'import os, sys; st=os.statvfs(sys.argv[1]); free=st.f_bavail*st.f_frsize; print(max(0, (free - (768<<20)) >> 20))' "$dir/home")
    if (( fill_mb > 0 )); then
        dd if=/dev/zero of="$dir/home/fill2.bin" bs=1M count="$fill_mb" status=none
        btrfs filesystem sync "$dir/home"
    fi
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

    # Disk health: fill the fixture past 90% so all space is allocated into
    # data chunks, verify the >90% warning, then delete 7 of every 8 fill files
    # so chunks stay ~12% full (not empty, so btrfs won't auto-reclaim them).
    # Then test balance progress + cancel via the worker, and a full balance.
    btrfs filesystem sync "$dir/home"
    mkdir -p "$dir/home/fill"
    head -c 8M /dev/urandom >"$dir/seed.bin"
    local i=0 pct=0
    while ((i < 350)); do
        i=$((i + 1))
        if ! cp --reflink=never "$dir/seed.bin" "$dir/home/fill/f$i.bin" 2>/dev/null; then
            rm -f "$dir/home/fill/f$i.bin"
            break
        fi
        pct=$(df --output=pcent "$dir/home" | tail -n1 | tr -dc '0-9')
        ((pct >= 93)) && break
    done
    rm -f "$dir/seed.bin"
    btrfs filesystem sync "$dir/home"
    "$bin" report --no-scan --json >"$dir/full.json"
    python3 -I - "$dir/full.json" <<'EOF' || failed=1
import json, sys
r = json.load(open(sys.argv[1]))
fs = next(f for f in r["filesystems"] if f["fs"]["label"] == "gigamap-fixture")
# A full system disk is a warning; a full second or external drive (as this
# loop-mounted fixture usually counts) is only worth knowing.
want = "warning" if fs.get("drive", "system") == "system" else "info"
hits = [x for x in fs["findings"] if x["severity"] == want and "% full" in x["title"]]
if hits:
    print("ok   >90%% full %s (%s drive): %s" % (want, fs.get("drive", "system"), hits[0]["title"]))
else:
    print("FAIL expected >90%% full %s; findings:" % want, fs["findings"])
    sys.exit(1)
EOF

    local j
    for ((j = 1; j <= i; j++)); do
        if ((j % 8 != 0)); then
            rm -f "$dir/home/fill/f$j.bin"
        fi
    done
    btrfs filesystem sync "$dir/home"
    sleep 1
    "$bin" report --no-scan --json >"$dir/fragmented.json"
    python3 -I - "$dir/fragmented.json" "$bin" "$fs" <<'EOF' || failed=1
import json, subprocess, sys
MIB = 1 << 20
r = json.load(open(sys.argv[1]))
bin_path, fs_uuid = sys.argv[2], sys.argv[3]
fs = next(f for f in r["filesystems"] if f["fs"]["uuid"] == fs_uuid)
unalloc_before = fs["unallocated"]
has_bal_sugg = any(s["kind"] == "balance" for s in r["suggestions"])
has_unalloc_finding = any(
    "allocated to data" in x["title"] or "may report full" in x["title"]
    for x in fs["findings"]
)
print(f"     before balance: unallocated={unalloc_before / MIB:.1f} MiB, "
      f"balance_suggested={has_bal_sugg}, finding={has_unalloc_finding}")
if not (has_bal_sugg and has_unalloc_finding):
    print("FAIL expected balance suggestion and low-unallocated finding")
    sys.exit(1)
print("ok   low-unallocated finding and balance suggestion present")

def run_worker_balance(cancel_immediately):
    p = subprocess.Popen(
        [bin_path, "worker"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        text=True,
    )
    ready = json.loads(p.stdout.readline())
    assert ready["type"] == "ready" and ready["root"], ready
    p.stdin.write(json.dumps({"type": "plan", "action": {"action": "balance", "fs": fs_uuid}}) + "\n")
    p.stdin.flush()
    plan_msg = json.loads(p.stdout.readline())
    assert plan_msg["type"] == "plan", plan_msg
    assert len(plan_msg["plan"]["steps"]) == 4, plan_msg["plan"]["steps"]

    p.stdin.write(json.dumps({"type": "apply", "action": {"action": "balance", "fs": fs_uuid}}) + "\n")
    p.stdin.flush()
    progress = []
    cancelled_sent = False
    outcome = None
    for line in p.stdout:
        msg = json.loads(line)
        if msg["type"] == "balance":
            progress.append(msg["progress"])
            if cancel_immediately and not cancelled_sent:
                cancelled_sent = True
                p.stdin.write(json.dumps({"type": "cancel"}) + "\n")
                p.stdin.flush()
        elif msg["type"] == "applied":
            outcome = msg["outcome"]
            break
        else:
            raise AssertionError(f"unexpected worker message: {msg}")
    p.stdin.close()
    assert p.wait() == 0
    return progress, outcome

prog_c, out_c = run_worker_balance(cancel_immediately=True)
cancelled_steps = [r for r in out_c["results"] if not r["ok"] and "cancel" in (r["message"] or "")]
if prog_c and cancelled_steps:
    print(f"ok   balance cancelled cleanly via worker ({len(cancelled_steps)} of 4 steps cancelled/skipped)")
else:
    print("FAIL balance cancel:", len(prog_c), out_c["results"])
    sys.exit(1)

prog, out = run_worker_balance(cancel_immediately=False)
if not prog or not all(r["ok"] for r in out["results"]):
    print("FAIL full balance:", len(prog), out["results"])
    sys.exit(1)
print(f"ok   full filtered balance ran all 4 steps ({len(prog)} progress updates)")
EOF

    btrfs filesystem sync "$dir/home"
    "$bin" report --no-scan --json >"$dir/balanced.json"
    python3 -I - "$dir/fragmented.json" "$dir/balanced.json" "$fs" <<'EOF' || failed=1
import json, sys
MIB = 1 << 20
before = next(f for f in json.load(open(sys.argv[1]))["filesystems"] if f["fs"]["uuid"] == sys.argv[3])["unallocated"]
after = next(f for f in json.load(open(sys.argv[2]))["filesystems"] if f["fs"]["uuid"] == sys.argv[3])["unallocated"]
gain = after - before
print(f"     unallocated: {before / MIB:.1f} MiB -> {after / MIB:.1f} MiB (+{gain / MIB:.1f} MiB)")
if gain > 500 * MIB:
    print("ok   unallocated space went up after balance")
else:
    print("FAIL unallocated space did not increase enough")
    sys.exit(1)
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
