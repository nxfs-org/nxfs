#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# Live FUSE end-to-end check for mounted nxfs snapshot / send / delete-subvol
# (docs/CONTROL.md).
#
#   scripts/send-receive-mounted-live.sh <nxfs binary built with --features fuse> <scratch dir>
#
# Exercises:
# - Control socket creation under $XDG_RUNTIME_DIR/nxfs/<id>.sock with 0700 dir
#   and 0600 socket permissions, and socket removal on unmount.
# - `nxfs snapshot --mount <dir> <name> --read-only` and `nxfs subvols --mount <dir>`.
# - `nxfs send --mount <dir>` of a ~200 MiB snapshot WHILE a concurrent writer
#   appends/creates/removes files on the mount, verifying single-op stat/append
#   latency stays below 1 second.
# - Pinning & concurrency limits: `delete-subvol --mount` of a snapshot fails
#   while a send of it is active and succeeds afterward; a 3rd concurrent send
#   is refused with EBUSY; a stalled send client does not block mount I/O.
# - Incremental `snapshot`/`send --parent --lz4` via `--mount`.
# - Byte-for-byte identity between streams produced via `--mount` and streams
#   produced by `nxfs send` on the unmounted image (`cmp`).
# - Received tree verification (`diff -r`, `stat`, `getfattr`) and clean `fsck`
#   on both source and destination images.
#
# Needs /dev/fuse and fusermount3.
set -euo pipefail

B=${1:?usage: scripts/send-receive-mounted-live.sh <nxfs-binary> <scratch>}
SCRATCH=${2:?usage: scripts/send-receive-mounted-live.sh <nxfs-binary> <scratch>}

mkdir -p "$SCRATCH"
RUN_DIR="$SCRATCH/run"
rm -rf "$RUN_DIR"
mkdir -p "$RUN_DIR"
chmod 0700 "$RUN_DIR"
export XDG_RUNTIME_DIR="$RUN_DIR"

SRC_IMG="$SCRATCH/src.img"
DST_IMG="$SCRATCH/dst.img"
SRC_MNT="$SCRATCH/mnt-src"
DST_MNT="$SCRATCH/mnt-dst"
mkdir -p "$SRC_MNT" "$DST_MNT"

SRC_PID=""
DST_PID=""
BG_PIDS=()
FAILS=0

pass() {
    echo "PASS $*"
}

fail() {
    echo "FAIL $*"
    FAILS=$((FAILS + 1))
}

unmount_one() {
    local mnt=$1 pid_var=$2
    local pid=${!pid_var}
    if mountpoint -q "$mnt" 2>/dev/null; then
        fusermount3 -u "$mnt" 2>/dev/null || fusermount -u "$mnt" 2>/dev/null || true
    fi
    if [ -n "$pid" ]; then
        wait "$pid" 2>/dev/null || true
        printf -v "$pid_var" ''
    fi
}

cleanup() {
    for p in "${BG_PIDS[@]:-}"; do
        if [ -n "$p" ]; then
            kill "$p" 2>/dev/null || true
            wait "$p" 2>/dev/null || true
        fi
    done
    unmount_one "$SRC_MNT" SRC_PID
    unmount_one "$DST_MNT" DST_PID
}
trap cleanup EXIT

mount_one() {
    local img=$1 mnt=$2 log=$3 pid_var=$4
    shift 4
    timeout 600 "$B" mount "$img" "$mnt" "$@" > "$log" 2>&1 &
    local pid=$!
    printf -v "$pid_var" '%s' "$pid"
    for _ in $(seq 1 800); do
        if mountpoint -q "$mnt"; then
            return 0
        fi
        if ! kill -0 "$pid" 2>/dev/null; then
            fail "mount $img at $mnt exited early"
            cat "$log" >&2 || true
            return 1
        fi
        sleep 0.1
    done
    fail "timed out waiting for mount $mnt"
    cat "$log" >&2 || true
    return 1
}

dump_stats() {
    local root=$1
    (
        cd "$root"
        find . -print0 | LC_ALL=C sort -z | while IFS= read -r -d '' p; do
            printf '%s\t' "$p"
            stat -c '%a %h %s %F' "$p"
        done
    )
}

dump_xattrs() {
    local root=$1
    (
        cd "$root"
        find . -print0 | LC_ALL=C sort -z | while IFS= read -r -d '' p; do
            printf '=== %s ===\n' "$p"
            if command -v getfattr >/dev/null 2>&1; then
                getfattr -h -d -m - -- "$p" 2>/dev/null | LC_ALL=C sort
            elif command -v python3 >/dev/null 2>&1; then
                python3 - "$p" <<'PY'
import os, sys
p = sys.argv[1]
for k in sorted(os.listxattr(p, follow_symlinks=False)):
    print(f"{k}={os.getxattr(p, k, follow_symlinks=False).hex()}")
PY
            fi
        done
    )
}

compare_mounts() {
    local label=$1
    if diff -r --no-dereference "$SRC_MNT" "$DST_MNT" > "$SCRATCH/diff-$label.txt" 2>&1; then
        pass "$label: diff -r matches"
    else
        fail "$label: diff -r mismatch"
        cat "$SCRATCH/diff-$label.txt" >&2 || true
    fi

    dump_stats "$SRC_MNT" > "$SCRATCH/stat-src-$label.txt"
    dump_stats "$DST_MNT" > "$SCRATCH/stat-dst-$label.txt"
    if diff -u "$SCRATCH/stat-src-$label.txt" "$SCRATCH/stat-dst-$label.txt" > "$SCRATCH/stat-diff-$label.txt"; then
        pass "$label: stat (%a %h %s %F) matches on every path"
    else
        fail "$label: stat mismatch"
        cat "$SCRATCH/stat-diff-$label.txt" >&2 || true
    fi

    if command -v getfattr >/dev/null 2>&1 || command -v python3 >/dev/null 2>&1; then
        dump_xattrs "$SRC_MNT" > "$SCRATCH/xattr-src-$label.txt"
        dump_xattrs "$DST_MNT" > "$SCRATCH/xattr-dst-$label.txt"
        if diff -u "$SCRATCH/xattr-src-$label.txt" "$SCRATCH/xattr-dst-$label.txt" > "$SCRATCH/xattr-diff-$label.txt"; then
            pass "$label: xattrs (getfattr -d -m -) match on every path"
        else
            fail "$label: xattr mismatch"
            cat "$SCRATCH/xattr-diff-$label.txt" >&2 || true
        fi
    else
        fail "$label: neither getfattr nor python3 available to compare xattrs"
    fi
}

# 1. Create fresh source and destination images (1 GiB each, sparse).
rm -f "$SRC_IMG" "$DST_IMG"
"$B" mkfs "$SRC_IMG" 262144 > /dev/null
"$B" mkfs "$DST_IMG" 262144 > /dev/null
pass "mkfs 1 GiB source and destination images"

# 2. Mount source read-write and verify control socket directory (0700) and socket (0600).
mount_one "$SRC_IMG" "$SRC_MNT" "$SCRATCH/src-rw.log" SRC_PID

CTL_DIR="$RUN_DIR/nxfs"
SOCK_PATH=""
for _ in $(seq 1 400); do
    SOCK_PATH=$(find "$CTL_DIR" -maxdepth 1 -type s -name '*.sock' 2>/dev/null | head -n 1 || true)
    if [ -n "$SOCK_PATH" ]; then
        break
    fi
    sleep 0.05
done

if [ -n "$SOCK_PATH" ] && [ -S "$SOCK_PATH" ]; then
    DIR_MODE=$(stat -c '%a' "$CTL_DIR")
    SOCK_MODE=$(stat -c '%a' "$SOCK_PATH")
    if [ "$DIR_MODE" = "700" ] && [ "$SOCK_MODE" = "600" ]; then
        pass "control socket created at $SOCK_PATH (dir=$DIR_MODE sock=$SOCK_MODE)"
    else
        fail "unexpected control socket modes: dir=$DIR_MODE sock=$SOCK_MODE (want 700/600)"
    fi
else
    fail "control socket not found under $CTL_DIR"
fi

# Verify that calling unmounted CLI on the mounted image prints the --mount hint.
if HINT_OUT=$("$B" subvols "$SRC_IMG" 2>&1); then
    fail "subvols on mounted image unexpectedly succeeded"
elif echo "$HINT_OUT" | grep -q -- "--mount"; then
    pass "locked image prints --mount hint"
else
    fail "locked image missing --mount hint: $HINT_OUT"
fi

# 3. Populate source through FUSE (~200 MiB payload + metadata variety).
mkdir -p "$SRC_MNT/dir/sub/deep"
printf 'hello mounted phase 3\n' > "$SRC_MNT/dir/hello.txt"
printf 'deep leaf content\n' > "$SRC_MNT/dir/sub/deep/leaf.txt"
chmod 0640 "$SRC_MNT/dir/hello.txt"
chmod 0750 "$SRC_MNT/dir/sub"
printf 'shared hardlink body\n' > "$SRC_MNT/dir/hard1"
ln "$SRC_MNT/dir/hard1" "$SRC_MNT/dir/sub/hard2"
ln -s "dir/sub/deep/leaf.txt" "$SRC_MNT/sym-rel"
printf 'START-SPARSE' | dd of="$SRC_MNT/sparse.bin" bs=1 seek=0 conv=notrunc status=none
printf 'END-SPARSE' | dd of="$SRC_MNT/sparse.bin" bs=1 seek=2097152 conv=notrunc status=none
if command -v setfattr >/dev/null 2>&1; then
    setfattr -n user.tag -v "mounted-r1" "$SRC_MNT/dir/hello.txt"
    setfattr -n user.dirattr -v "nested-dir" "$SRC_MNT/dir/sub"
elif command -v python3 >/dev/null 2>&1; then
    python3 - "$SRC_MNT/dir/hello.txt" "$SRC_MNT/dir/sub" <<'PY'
import os, sys
os.setxattr(sys.argv[1], "user.tag", b"mounted-r1")
os.setxattr(sys.argv[2], "user.dirattr", b"nested-dir")
PY
fi
dd if=/dev/urandom of="$SRC_MNT/big200m.bin" bs=1M count=200 status=none
printf 'initial\n' > "$SRC_MNT/live-writer.log"
pass "populated ~200 MiB source tree on mounted volume"

# 4. Snapshot read-only via --mount (no unmount!).
SNAP1_OUT=$("$B" snapshot --mount "$SRC_MNT" snap1 --read-only)
SNAP1_ID=$(echo "$SNAP1_OUT" | awk '{print $NF}')
SUBS_OUT=$("$B" subvols --mount "$SRC_MNT")
if [ -n "$SNAP1_ID" ] && echo "$SUBS_OUT" | grep -q "read-only.*snap1"; then
    pass "snapshot --mount snap1 --read-only (id=$SNAP1_ID) visible in subvols --mount"
else
    fail "snapshot/subvols --mount failed: snap='$SNAP1_OUT' subs='$SUBS_OUT'"
fi

# 5. Send the ~200 MiB snapshot via --mount WHILE a writer loop appends and
#    creates/removes files on the mount and measures longest stat/echo latency.
MOUNTED_FULL="$SCRATCH/mounted-full.nxfs"
rm -f "$MOUNTED_FULL" "$MOUNTED_FULL.partial"

"$B" send --mount "$SRC_MNT" snap1 -o "$MOUNTED_FULL" 2> "$SCRATCH/send-full.err" &
SEND_PID=$!

MAX_LAT_MS=0
OPS_DURING_SEND=0
ITER=0
while kill -0 "$SEND_PID" 2>/dev/null; do
    ITER=$((ITER + 1))
    T0=$(date +%s%3N)
    stat "$SRC_MNT/big200m.bin" > /dev/null
    echo "line-$ITER" >> "$SRC_MNT/live-writer.log"
    T1=$(date +%s%3N)
    LAT=$((T1 - T0))
    if [ "$LAT" -gt "$MAX_LAT_MS" ]; then
        MAX_LAT_MS=$LAT
    fi
    T2=$(date +%s%3N)
    printf 'tmp-%d\n' "$ITER" > "$SRC_MNT/churn-$ITER.tmp"
    rm -f "$SRC_MNT/churn-$ITER.tmp"
    T3=$(date +%s%3N)
    LAT2=$((T3 - T2))
    if [ "$LAT2" -gt "$MAX_LAT_MS" ]; then
        MAX_LAT_MS=$LAT2
    fi
    OPS_DURING_SEND=$((OPS_DURING_SEND + 1))
done

if wait "$SEND_PID"; then
    pass "mounted send of ~200 MiB snap1 completed (ops_during_send=$OPS_DURING_SEND, max_latency=${MAX_LAT_MS}ms)"
else
    fail "mounted send of ~200 MiB snap1 failed: $(cat "$SCRATCH/send-full.err" 2>/dev/null || true)"
fi

if [ "$MAX_LAT_MS" -lt 1000 ]; then
    pass "max mount op latency during 200 MiB send stayed under 1000 ms (${MAX_LAT_MS} ms)"
else
    fail "max mount op latency during 200 MiB send exceeded 1000 ms (${MAX_LAT_MS} ms)"
fi

if [ -f "$MOUNTED_FULL.partial" ]; then
    fail "leftover .partial file after mounted send"
fi

# 6. Deterministic pinning, slow-client isolation, and 2-send concurrency limit.
PIN_OUT=$("$B" snapshot --mount "$SRC_MNT" snap-pin --read-only)
PIN_ID=$(echo "$PIN_OUT" | awk '{print $NF}')
pass "created temporary snapshot snap-pin (id=$PIN_ID) for pin/concurrency check"

RELEASE_FLAG="$SCRATCH/release-slow-sends"
rm -f "$RELEASE_FLAG"
GOT1_FLAG="$SCRATCH/slow1-started"
GOT2_FLAG="$SCRATCH/slow2-started"
rm -f "$GOT1_FLAG" "$GOT2_FLAG"

# Start two slow consumers that read a small prefix (proving send_begin pinned
# the snapshot) and then pause until RELEASE_FLAG appears.
(
    "$B" send --mount "$SRC_MNT" snap-pin -o - 2>/dev/null | python3 -c '
import os, sys, time
data = sys.stdin.buffer.read(64)
if data:
    open(sys.argv[1], "w").close()
while not os.path.exists(sys.argv[2]):
    time.sleep(0.05)
while sys.stdin.buffer.read(65536):
    pass
' "$GOT1_FLAG" "$RELEASE_FLAG"
) &
SLOW1_PID=$!
BG_PIDS+=("$SLOW1_PID")

for _ in $(seq 1 800); do
    [ -f "$GOT1_FLAG" ] && break
    sleep 0.05
done

if [ -f "$GOT1_FLAG" ]; then
    # delete-subvol during active send MUST fail.
    if DEL_ERR=$("$B" delete-subvol --mount "$SRC_MNT" snap-pin 2>&1); then
        fail "delete-subvol of pinned snap-pin unexpectedly succeeded during send"
    else
        pass "delete-subvol of pinned snap-pin refused during active send ($DEL_ERR)"
    fi

    # Stalled send client must NOT block mount operations.
    ST0=$(date +%s%3N)
    stat "$SRC_MNT/live-writer.log" > /dev/null
    echo "while-slow-client-stalled" >> "$SRC_MNT/live-writer.log"
    ST1=$(date +%s%3N)
    ST_LAT=$((ST1 - ST0))
    if [ "$ST_LAT" -lt 1000 ]; then
        pass "mount stays responsive while send client is stalled (${ST_LAT} ms)"
    else
        fail "mount stalled while send client paused (${ST_LAT} ms)"
    fi

    # Start a 2nd concurrent send; then a 3rd must fail with EBUSY/limit.
    (
        "$B" send --mount "$SRC_MNT" snap-pin -o - 2>/dev/null | python3 -c '
import os, sys, time
data = sys.stdin.buffer.read(64)
if data:
    open(sys.argv[1], "w").close()
while not os.path.exists(sys.argv[2]):
    time.sleep(0.05)
while sys.stdin.buffer.read(65536):
    pass
' "$GOT2_FLAG" "$RELEASE_FLAG"
    ) &
    SLOW2_PID=$!
    BG_PIDS+=("$SLOW2_PID")

    for _ in $(seq 1 800); do
        [ -f "$GOT2_FLAG" ] && break
        sleep 0.05
    done

    if [ -f "$GOT2_FLAG" ]; then
        if THIRD_ERR=$("$B" send --mount "$SRC_MNT" snap-pin -o "$SCRATCH/third.nxfs" 2>&1); then
            fail "3rd concurrent send unexpectedly succeeded"
        else
            pass "3rd concurrent send refused ($THIRD_ERR)"
        fi
        rm -f "$SCRATCH/third.nxfs" "$SCRATCH/third.nxfs.partial"
    else
        fail "2nd concurrent slow send did not start"
    fi
else
    fail "1st slow send did not start"
fi

# Release paused sends and wait for them to finish cleanly.
touch "$RELEASE_FLAG"
wait "$SLOW1_PID" 2>/dev/null || true
if [ -n "${SLOW2_PID:-}" ]; then
    wait "$SLOW2_PID" 2>/dev/null || true
fi

# After sends finish, delete-subvol MUST succeed.
if "$B" delete-subvol --mount "$SRC_MNT" snap-pin; then
    pass "delete-subvol of snap-pin succeeded after send completed"
else
    fail "delete-subvol of snap-pin failed after send completed"
fi

# 7. Incremental round via --mount (mutations already happened + explicit edits).
mv "$SRC_MNT/dir/sub/deep/leaf.txt" "$SRC_MNT/dir/leaf-moved.txt"
rm -f "$SRC_MNT/dir/hard1" "$SRC_MNT/sym-rel"
printf 'appended in round 2\n' >> "$SRC_MNT/dir/hello.txt"
chmod 0600 "$SRC_MNT/dir/hello.txt"
printf 'created in round 2\n' > "$SRC_MNT/new-r2.txt"
ln -s "dir/leaf-moved.txt" "$SRC_MNT/sym-r2"
if command -v setfattr >/dev/null 2>&1; then
    setfattr -n user.tag -v "mounted-r2" "$SRC_MNT/dir/hello.txt"
elif command -v python3 >/dev/null 2>&1; then
    python3 -c 'import os,sys; os.setxattr(sys.argv[1], "user.tag", b"mounted-r2")' "$SRC_MNT/dir/hello.txt"
fi

SNAP2_OUT=$("$B" snapshot --mount "$SRC_MNT" snap2 --read-only)
SNAP2_ID=$(echo "$SNAP2_OUT" | awk '{print $NF}')
MOUNTED_INC="$SCRATCH/mounted-inc.nxfs"
rm -f "$MOUNTED_INC" "$MOUNTED_INC.partial"
"$B" send --mount "$SRC_MNT" snap2 --parent snap1 --lz4 -o "$MOUNTED_INC" 2> "$SCRATCH/send-inc.err"
pass "mounted incremental send snap2 --parent snap1 --lz4 succeeded (id=$SNAP2_ID)"

# 8. Unmount source and verify control socket is removed.
unmount_one "$SRC_MNT" SRC_PID
if [ -n "$SOCK_PATH" ] && [ ! -e "$SOCK_PATH" ]; then
    pass "unmount removed control socket $SOCK_PATH"
else
    fail "control socket still present after unmount: $SOCK_PATH"
fi

# 9. Compare mounted streams against unmounted sends: MUST be byte-identical!
UNMOUNTED_FULL="$SCRATCH/unmounted-full.nxfs"
UNMOUNTED_INC="$SCRATCH/unmounted-inc.nxfs"
"$B" send "$SRC_IMG" snap1 -o "$UNMOUNTED_FULL" 2> /dev/null
"$B" send "$SRC_IMG" snap2 --parent snap1 --lz4 -o "$UNMOUNTED_INC" 2> /dev/null

if cmp -s "$MOUNTED_FULL" "$UNMOUNTED_FULL"; then
    pass "full stream byte-identical between mounted and unmounted send"
else
    fail "full stream differs between mounted and unmounted send"
fi

if cmp -s "$MOUNTED_INC" "$UNMOUNTED_INC"; then
    pass "incremental LZ4 stream byte-identical between mounted and unmounted send"
else
    fail "incremental LZ4 stream differs between mounted and unmounted send"
fi

# 10. Receive both mounted streams into dst.img and verify trees via FUSE mounts.
RECV1_OUT=$("$B" receive "$DST_IMG" -i "$MOUNTED_FULL")
RECV1_ID=$(echo "$RECV1_OUT" | awk '/^nxfs: received / {print $NF}')
RECV2_OUT=$("$B" receive "$DST_IMG" -i "$MOUNTED_INC")
RECV2_ID=$(echo "$RECV2_OUT" | awk '/^nxfs: received / {print $NF}')
if [ -n "$RECV1_ID" ] && [ -n "$RECV2_ID" ]; then
    pass "received mounted full ($RECV1_ID) and incremental ($RECV2_ID) streams into dst.img"
else
    fail "failed to receive mounted streams"
fi

# Compare snap1 (full)
"$B" set-default "$SRC_IMG" "$SNAP1_ID"
"$B" set-default "$DST_IMG" "$RECV1_ID"
mount_one "$SRC_IMG" "$SRC_MNT" "$SCRATCH/src-s1-ro.log" SRC_PID --read-only
mount_one "$DST_IMG" "$DST_MNT" "$SCRATCH/dst-s1-ro.log" DST_PID --read-only
compare_mounts "mounted-round1-full"
unmount_one "$SRC_MNT" SRC_PID
unmount_one "$DST_MNT" DST_PID

# Compare snap2 (incremental)
"$B" set-default "$SRC_IMG" "$SNAP2_ID"
"$B" set-default "$DST_IMG" "$RECV2_ID"
mount_one "$SRC_IMG" "$SRC_MNT" "$SCRATCH/src-s2-ro.log" SRC_PID --read-only
mount_one "$DST_IMG" "$DST_MNT" "$SCRATCH/dst-s2-ro.log" DST_PID --read-only
compare_mounts "mounted-round2-inc"
unmount_one "$SRC_MNT" SRC_PID
unmount_one "$DST_MNT" DST_PID

"$B" set-default "$SRC_IMG" 256

# 11. fsck clean on both images.
if SRC_FSCK=$("$B" fsck "$SRC_IMG" 2>&1) && echo "$SRC_FSCK" | grep -q "0 corruption finding(s), 0 leak(s)"; then
    pass "fsck source image clean"
else
    fail "fsck source image failed: ${SRC_FSCK:-}"
fi

if DST_FSCK=$("$B" fsck "$DST_IMG" 2>&1) && echo "$DST_FSCK" | grep -q "0 corruption finding(s), 0 leak(s)"; then
    pass "fsck destination image clean"
else
    fail "fsck destination image failed: ${DST_FSCK:-}"
fi

if [ "$FAILS" -ne 0 ]; then
    echo "FAIL $FAILS check(s) failed"
    exit 1
fi
echo "PASS all mounted send/receive live checks"
