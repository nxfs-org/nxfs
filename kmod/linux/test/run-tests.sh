#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# Build nxfs.ko and test it inside a QEMU VM running the same kernel.
# The module is never loaded on the host.
#
#   KERNEL=/path/to/bzImage kmod/linux/test/run-tests.sh [WORKDIR] [FUZZ_SEEDS]
#
# Ubuntu: KERNEL can come from `apt download linux-image-unsigned-$(uname -r)`
# + `dpkg-deb -x` (no root needed). Needs qemu-system-x86_64 with KVM,
# busybox (static), cpio, fusermount3, and kernel headers.
set -euo pipefail
: "${KERNEL:?set KERNEL to a bzImage of the running kernel}"
here=$(cd "$(dirname "$0")" && pwd); repo=$(cd "$here/../../.." && pwd)
w=$(realpath -m "${1:-$repo/target/kmod-test}"); seeds=${2:-20}
mkdir -p "$w"; cd "$w"
unmount() { if mountpoint -q mnt; then fusermount3 -u mnt; fi; }
trap unmount EXIT
unmount   # a stale FUSE mount from an interrupted run would receive the data
# fuse_mount IMG: mount IMG on mnt with this run's nxfs, and prove it is ours.
fuse_mount() {
  "$nxfs" mount "$1" mnt > "fuse-$(basename "$1").log" 2>&1 &
  fuse_pid=$!
  for _ in $(seq 1 50); do mountpoint -q mnt && break; sleep 0.1; done
  kill -0 "$fuse_pid" && mountpoint -q mnt || { echo "FUSE mount of $1 failed"; exit 1; }
}
fuse_umount() { fusermount3 -u mnt; wait "$fuse_pid"; }
make NXFS_FAULTS=1 -C /lib/modules/"$(uname -r)"/build M="$repo/kmod/linux/shim" modules > build.log 2>&1 \
  || { tail -30 build.log; exit 1; }
if grep -q 'objtool' build.log; then grep objtool build.log | head; echo "objtool warnings"; exit 1; fi
ko=$repo/kmod/linux/shim/nxfs.ko
cargo build -q --release --features fuse --bin nxfs --manifest-path "$repo/Cargo.toml" --target-dir "$w/target"
nxfs=$w/target/release/nxfs

# 1. Reference image through FUSE.
rm -f ref.img; "$nxfs" mkfs ref.img 131072 --lz4 > /dev/null
mkdir -p mnt; fuse_mount ref.img
"$here/populate.sh" mnt "$repo"; sync; "$here/listing.sh" mnt | LC_ALL=C sort > ref.txt
fuse_umount
grep -q "^\./many/f3000|" ref.txt || { echo "reference listing lacks the test data"; exit 1; }
"$nxfs" fsck ref.img > /dev/null
fail=0; check() { if [ "$1" = ok ]; then echo "PASS $2"; else echo "FAIL $2"; fail=1; fi; }
crashes() { tr -d '\r' < "$1" | grep -cE 'Kernel panic|BUG:|Oops|WARNING:|general protection|panicked|rcu[_a-z]* detected stalls|rcu.*stall|INFO: task .* blocked for more than|soft lockup|hard LOCKUP|Call Trace:|KASAN:|UBSAN:' || true; }

# 2. Same listing (modes, sizes, links, owners, mtimes, blocks, sha256) via nxfs.ko.
EXTRA="$here/listing.sh" "$here/mkinitrd.sh" compare.cpio.gz "$here/vm-compare.sh" "$ko"
cp ref.img vm.img; RO=on "$here/runvm.sh" compare.cpio.gz vm.img > compare.log 2>&1
sed -n '/=== LISTING BEGIN/,/=== LISTING END/p' compare.log | sed '1d;$d' | tr -d '\r' | LC_ALL=C sort > vm.txt
# FUSE always reports the root as inode 1; the kernel shows the NXFS root inode.
diff <(grep -v '^\.|' ref.txt) <(grep -v '^\.|' vm.txt) > compare.diff && r=ok || r=no
check $r "listing identical to FUSE ($(wc -l < ref.txt) paths)"
[ "$(crashes compare.log)" = 0 ] && grep -q 'rmmod ok' compare.log && r=ok || r=no; check $r "clean mount/umount/rmmod"

# 3. On a writable disk, -o ro leaves the image untouched and a bare mount can write.
"$here/mkinitrd.sh" rw.cpio.gz "$here/vm-rw.sh" "$ko"
cp ref.img rw.img
RO=off "$here/runvm.sh" rw.cpio.gz rw.img > rw.log 2>&1
tr -d '\r' < rw.log > rw.txt
grep -q 'ro mount exit 0' rw.txt && grep -q 'ro mkdir exit 1' rw.txt \
  && [ "$(grep -c ' /mnt/n nxfs ro,' rw.txt)" = 1 ] && grep -q 'ro unchanged' rw.txt && r=ok || r=no
check $r "-o ro refuses changes and leaves the image unchanged"
grep -q 'default mount exit 0' rw.txt && grep -q 'default mkdir exit 0' rw.txt \
  && [ "$(grep -c ' /mnt/n nxfs rw,' rw.txt)" = 1 ] && [ "$(crashes rw.log)" = 0 ] && grep -q 'rmmod ok' rw.txt \
  && "$nxfs" ls rw.img / | grep -q made_in_vm && "$nxfs" fsck rw.img > /dev/null && r=ok || r=no
check $r "a mount without options is writable"

# 4. Four concurrent readers agree with the reference.
EXTRA="$here/listing.sh" "$here/mkinitrd.sh" conc.cpio.gz "$here/vm-concurrent.sh" "$ko"
RO=on "$here/runvm.sh" conc.cpio.gz vm.img > conc.log 2>&1
want=$(md5sum < vm.txt | cut -d' ' -f1)
[ "$(tr -d '\r' < conc.log | grep -c "^conc $want")" = 4 ] && [ "$(crashes conc.log)" = 0 ] && r=ok || r=no
check $r "4 concurrent readers"

# 5. Corrupted images never crash the kernel.
rm -f small.img; "$nxfs" mkfs small.img 16384 --lz4 > /dev/null
fuse_mount small.img
mkdir -p mnt/d1 mnt/d2/sub; for i in $(seq 1 400); do echo "file $i $(head -c $((i*13)) /dev/urandom | base64 -w0)" > mnt/d1/f$i; done
head -c 2000000 /dev/urandom > mnt/d2/big; { yes abc || true; } | head -c 500000 > mnt/d2/sub/comp; ln -s ../d1/f1 mnt/d2/link
sync; fuse_umount
"$here/mkinitrd.sh" walk.cpio.gz "$here/vm-walk.sh" "$ko"
bad=0; corrupt=0
for s in $(seq 1 "$seeds"); do
  python3 "$here/corrupt.py" "$s" small.img fz.img
  "$nxfs" fsck fz.img > /dev/null 2>&1 || corrupt=$((corrupt + 1))
  RO=on "$here/runvm.sh" walk.cpio.gz fz.img > walk.log 2>&1
  if [ "$(crashes walk.log)" != 0 ] || ! grep -q 'RMMOD-OK' walk.log; then bad=$((bad + 1)); cp walk.log "walk-fail-$s.log"; fi
done
[ $bad = 0 ] && r=ok || r=no; check $r "$seeds corrupted images ($corrupt really corrupt): no crash"

# 6. Targeted B-tree metadata-node corruption.
if [ "${RUN_BTREE:-1}" != 0 ]; then
  NXFS_KO="$ko" NXFS_BIN="$nxfs" bash "$here/run-btree-corrupt.sh" "$w/btree" 1 > btree.log 2>&1 \
    && r=ok || r=no
  tail -n 1 btree.log || true
  check $r "targeted B-tree metadata-node corruption (see $w/btree.log)"
fi

# 7. Unclean / interrupted-commit mount parity with FUSE.
if [ "${RUN_UNCLEAN:-1}" != 0 ]; then
  NXFS_KO="$ko" NXFS_BIN="$nxfs" bash "$here/run-unclean.sh" "$w/unclean" 1 > unclean.log 2>&1 \
    && r=ok || r=no
  tail -n 1 unclean.log || true
  check $r "unclean / interrupted-commit mount parity (see $w/unclean.log)"
fi

# 8. Read-only extended attribute parity with FUSE.
if [ "${RUN_XATTR:-1}" != 0 ]; then
  NXFS_KO="$ko" NXFS_BIN="$nxfs" bash "$here/run-xattr.sh" "$w/xattr" > xattr.log 2>&1 \
    && r=ok || r=no
  tail -n 1 xattr.log || true
  check $r "read-only extended attribute parity (see $w/xattr.log)"
fi

# 9. POSIX ACL permission enforcement and statx() field parity.
if [ "${RUN_STATX:-1}" != 0 ]; then
  NXFS_KO="$ko" NXFS_BIN="$nxfs" POPULATE_IMG="$w/ref.img" \
    XATTR_IMAGES_DIR="$w/xattr/images" \
    bash "$here/run-statx.sh" "$w/statx" > statx.log 2>&1 \
    && r=ok || r=no
  tail -n 1 statx.log || true
  check $r "ACL permission and statx parity (see $w/statx.log)"
fi

# 10. Memory pressure, allocation contexts (GFP_NOFS), and OOM handling.
if [ "${RUN_MEM:-1}" != 0 ]; then
  NXFS_KO="$ko" NXFS_BIN="$nxfs" POPULATE_IMG="$w/ref.img" \
    bash "$here/run-mem.sh" "$w/mem" > mem.log 2>&1 \
    && r=ok || r=no
  tail -n 1 mem.log || true
  check $r "memory pressure and GFP_NOFS allocation contexts (see $w/mem.log)"
fi

# 11. Read-write metadata operations, crash recovery, and error abort.
if [ "${RUN_RW_META:-1}" != 0 ]; then
  NXFS_KO="$ko" NXFS_BIN="$nxfs" bash "$here/run-rw-meta.sh" "$w/rw-meta" > rw-meta.log 2>&1 \
    && r=ok || r=no
  tail -n 1 rw-meta.log || true
  check $r "read-write metadata, crash recovery, and abort (see $w/rw-meta.log)"
fi

# 12. File data: page cache, space promise, fsync, freeze, remount, abort, fsx.
if [ "${RUN_RW_DATA:-1}" != 0 ]; then
  NXFS_KO="$ko" NXFS_BIN="$nxfs" bash "$here/run-rw-data.sh" "$w/rw-data" > rw-data.log 2>&1 \
    && r=ok || r=no
  tail -n 1 rw-data.log || true
  check $r "file data (see $w/rw-data.log)"
fi

# 13. Power cuts during data and metadata work, with the disk cache lost.
if [ "${RUN_RW_CRASH:-1}" != 0 ]; then
  NXFS_KO="$ko" NXFS_BIN="$nxfs" bash "$here/run-rw-crash.sh" "$w/rw-crash" > rw-crash.log 2>&1 \
    && r=ok || r=no
  tail -n 1 rw-crash.log || true
  check $r "power cuts (see $w/rw-crash.log)"
fi

# 14. Writeback with very little memory.
if [ "${RUN_RW_MEM:-1}" != 0 ]; then
  NXFS_KO="$ko" NXFS_BIN="$nxfs" bash "$here/run-rw-mem.sh" "$w/rw-mem" > rw-mem.log 2>&1 \
    && r=ok || r=no
  tail -n 1 rw-mem.log || true
  check $r "writing under memory pressure (see $w/rw-mem.log)"
fi

# 15. Shared writable mappings.
if [ "${RUN_RW_MMAP:-1}" != 0 ]; then
  NXFS_KO="$ko" NXFS_BIN="$nxfs" bash "$here/run-rw-mmap.sh" "$w/rw-mmap" > rw-mmap.log 2>&1 \
    && r=ok || r=no
  tail -n 1 rw-mmap.log || true
  check $r "shared writable mappings (see $w/rw-mmap.log)"
fi

# 16. Internal errors of the core.
if [ "${RUN_RW_PANIC:-1}" != 0 ]; then
  NXFS_KO="$ko" NXFS_BIN="$nxfs" bash "$here/run-rw-panic.sh" "$w/rw-panic" > rw-panic.log 2>&1 \
    && r=ok || r=no
  tail -n 1 rw-panic.log || true
  check $r "internal errors of the core (see $w/rw-panic.log)"
fi

# 17. fallocate, SEEK_DATA/SEEK_HOLE, and FICLONE/FICLONERANGE.
if [ "${RUN_RW_RANGE:-1}" != 0 ]; then
  NXFS_KO="$ko" NXFS_BIN="$nxfs" bash "$here/run-rw-range.sh" "$w/rw-range" > rw-range.log 2>&1 \
    && r=ok || r=no
  tail -n 1 rw-range.log || true
  check $r "fallocate, seek, and clone (see $w/rw-range.log)"
fi

# 18. Reserved writes on full volumes, old errors, and random model test.
if [ "${RUN_RW_MODEL:-1}" != 0 ]; then
  NXFS_KO="$ko" NXFS_BIN="$nxfs" bash "$here/run-rw-model.sh" "$w/rw-model" > rw-model.log 2>&1 \
    && r=ok || r=no
  tail -n 1 rw-model.log || true
  check $r "reserved writes, old errors, and random model (see $w/rw-model.log)"
fi
exit $fail
