#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# Live FUSE end-to-end check for nxfs send / receive (docs/v1/STREAM.md).
#
#   scripts/send-receive-live.sh <nxfs binary built with --features fuse> <scratch dir>
#
# Creates two images in <scratch>, populates the source through a FUSE mount
# (nested dirs, hardlinks, symlinks, sparse file, xattrs incl. a POSIX ACL via
# setfacl if available, and a 20 MiB file), snapshots read-only, runs a full
# `nxfs send | nxfs receive`, mounts both snapshots read-only and compares them
# with `diff -r`, `stat -c '%a %h %s %F'`, and `getfattr -d -m -`. Then makes
# changes (rename, delete, append, chmod) on the source, sends an incremental
# snapshot (`--parent`), compares again, and runs `nxfs fsck` on both images.
#
# Needs /dev/fuse and fusermount3.
set -euo pipefail

B=${1:?usage: scripts/send-receive-live.sh <nxfs-binary> <scratch>}
SCRATCH=${2:?usage: scripts/send-receive-live.sh <nxfs-binary> <scratch>}

mkdir -p "$SCRATCH"
SRC_IMG="$SCRATCH/src.img"
DST_IMG="$SCRATCH/dst.img"
SRC_MNT="$SCRATCH/mnt-src"
DST_MNT="$SCRATCH/mnt-dst"
mkdir -p "$SRC_MNT" "$DST_MNT"

SRC_PID=""
DST_PID=""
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

# 1. Create fresh source and destination images (192 MiB each, sparse).
rm -f "$SRC_IMG" "$DST_IMG"
"$B" mkfs "$SRC_IMG" 49152 > /dev/null
"$B" mkfs "$DST_IMG" 49152 > /dev/null
pass "mkfs source and destination images"

# 2. Populate source through a FUSE mount.
mount_one "$SRC_IMG" "$SRC_MNT" "$SCRATCH/src-r1-rw.log" SRC_PID

mkdir -p "$SRC_MNT/dir/sub/deep"
printf 'hello from round 1\n' > "$SRC_MNT/dir/hello.txt"
printf 'deep leaf content\n' > "$SRC_MNT/dir/sub/deep/leaf.txt"
chmod 0640 "$SRC_MNT/dir/hello.txt"
chmod 0750 "$SRC_MNT/dir/sub"

# Hard links
printf 'shared hardlink body\n' > "$SRC_MNT/dir/hard1"
ln "$SRC_MNT/dir/hard1" "$SRC_MNT/dir/sub/hard2"

# Symlink
ln -s "dir/sub/deep/leaf.txt" "$SRC_MNT/sym-rel"

# Sparse file (4 MiB + 10 bytes with holes between written regions)
printf 'START-SPARSE' | dd of="$SRC_MNT/sparse.bin" bs=1 seek=0 conv=notrunc status=none
printf 'MIDDLE-SPARSE' | dd of="$SRC_MNT/sparse.bin" bs=1 seek=1048576 conv=notrunc status=none
printf 'END-SPARSE' | dd of="$SRC_MNT/sparse.bin" bs=1 seek=4194304 conv=notrunc status=none

# Extended attributes + POSIX ACL (if setfacl is available)
if command -v setfattr >/dev/null 2>&1; then
    setfattr -n user.tag -v "round1" "$SRC_MNT/dir/hello.txt"
    setfattr -n user.dirattr -v "nested-dir" "$SRC_MNT/dir/sub"
    pass "set user.* xattrs via setfattr"
elif command -v python3 >/dev/null 2>&1; then
    python3 - "$SRC_MNT/dir/hello.txt" "$SRC_MNT/dir/sub" <<'PY'
import os, sys
os.setxattr(sys.argv[1], "user.tag", b"round1")
os.setxattr(sys.argv[2], "user.dirattr", b"nested-dir")
PY
    pass "set user.* xattrs via python3"
fi

if command -v setfacl >/dev/null 2>&1; then
    if setfacl -m u:65534:r-- "$SRC_MNT/dir/hello.txt" 2>/dev/null; then
        pass "set POSIX ACL via setfacl"
    else
        echo "INFO setfacl unsupported on this FUSE mount; skipping POSIX ACL"
    fi
else
    echo "INFO setfacl not available; skipping POSIX ACL test"
fi

# 20 MiB file
dd if=/dev/urandom of="$SRC_MNT/big20m.bin" bs=1M count=20 status=none
pass "populated source tree (nested dirs, hardlinks, symlinks, sparse, xattrs, 20 MiB file)"

sync
unmount_one "$SRC_MNT" SRC_PID

# 3. Round 1: read-only snapshot, full send | receive.
SNAP1_OUT=$("$B" snapshot "$SRC_IMG" snap1 --read-only)
SNAP1_ID=$(echo "$SNAP1_OUT" | awk '{print $NF}')
RECV1_OUT=$("$B" send "$SRC_IMG" snap1 | tee "$SCRATCH/full.nxfs" | "$B" receive "$DST_IMG")
RECV1_ID=$(echo "$RECV1_OUT" | awk '/^nxfs: received / {print $NF}')
if [ -n "$SNAP1_ID" ] && [ -n "$RECV1_ID" ]; then
    pass "round1 full send | receive (src=$SNAP1_ID dst=$RECV1_ID)"
else
    fail "round1 full send | receive failed to parse subvolume ids"
fi

if "$B" send-info -i "$SCRATCH/full.nxfs" > "$SCRATCH/full-info.txt"; then
    pass "round1 send-info verified full stream"
else
    fail "round1 send-info failed"
fi

# `nxfs mount` mounts the default subvolume, so select snap1 on both images.
"$B" set-default "$SRC_IMG" "$SNAP1_ID"
"$B" set-default "$DST_IMG" "$RECV1_ID"
mount_one "$SRC_IMG" "$SRC_MNT" "$SCRATCH/src-r1-ro.log" SRC_PID --read-only
mount_one "$DST_IMG" "$DST_MNT" "$SCRATCH/dst-r1-ro.log" DST_PID --read-only

compare_mounts "round1-full"

unmount_one "$SRC_MNT" SRC_PID
unmount_one "$DST_MNT" DST_PID

# 4. Round 2: mutate source (rename, delete, append, chmod), incremental send | receive.
"$B" set-default "$SRC_IMG" 256
mount_one "$SRC_IMG" "$SRC_MNT" "$SCRATCH/src-r2-rw.log" SRC_PID

mv "$SRC_MNT/dir/sub/deep/leaf.txt" "$SRC_MNT/dir/leaf-moved.txt"
rm "$SRC_MNT/dir/hard1"
rm "$SRC_MNT/sym-rel"
printf 'appended in round 2\n' >> "$SRC_MNT/dir/hello.txt"
dd if=/dev/urandom bs=1M count=1 status=none >> "$SRC_MNT/big20m.bin"
chmod 0600 "$SRC_MNT/dir/hello.txt"
chmod 0700 "$SRC_MNT/dir/sub"
printf 'created in round 2\n' > "$SRC_MNT/new-r2.txt"
ln -s "dir/leaf-moved.txt" "$SRC_MNT/sym-r2"
if command -v setfattr >/dev/null 2>&1; then
    setfattr -n user.tag -v "round2" "$SRC_MNT/dir/hello.txt"
elif command -v python3 >/dev/null 2>&1; then
    python3 -c 'import os,sys; os.setxattr(sys.argv[1], "user.tag", b"round2")' "$SRC_MNT/dir/hello.txt"
fi
pass "applied round 2 mutations (rename, delete, append, chmod, xattr update)"

sync
unmount_one "$SRC_MNT" SRC_PID

SNAP2_OUT=$("$B" snapshot "$SRC_IMG" snap2 --read-only)
SNAP2_ID=$(echo "$SNAP2_OUT" | awk '{print $NF}')
RECV2_OUT=$("$B" send "$SRC_IMG" snap2 --parent snap1 --lz4 | tee "$SCRATCH/inc.nxfs" | "$B" receive "$DST_IMG")
RECV2_ID=$(echo "$RECV2_OUT" | awk '/^nxfs: received / {print $NF}')
if [ -n "$SNAP2_ID" ] && [ -n "$RECV2_ID" ]; then
    pass "round2 incremental send --parent --lz4 | receive (src=$SNAP2_ID dst=$RECV2_ID)"
else
    fail "round2 incremental send | receive failed to parse subvolume ids"
fi

if "$B" send-info -i "$SCRATCH/inc.nxfs" > "$SCRATCH/inc-info.txt"; then
    pass "round2 send-info verified incremental stream"
else
    fail "round2 send-info failed"
fi

"$B" set-default "$SRC_IMG" "$SNAP2_ID"
"$B" set-default "$DST_IMG" "$RECV2_ID"
mount_one "$SRC_IMG" "$SRC_MNT" "$SCRATCH/src-r2-ro.log" SRC_PID --read-only
mount_one "$DST_IMG" "$DST_MNT" "$SCRATCH/dst-r2-ro.log" DST_PID --read-only

compare_mounts "round2-incremental"

unmount_one "$SRC_MNT" SRC_PID
unmount_one "$DST_MNT" DST_PID
"$B" set-default "$SRC_IMG" 256

# 5. fsck both images at the end.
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
echo "PASS all live send/receive checks"
