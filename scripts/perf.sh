#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# perf.sh: bounded throughput, metadata and fsync-latency measurements
# through the FUSE frontend, on a disposable image.
#
# fio is not required. Sizes are small and fixed so the run stays bounded on a
# shared VM. Numbers describe this machine's software stack (FUSE + the image
# file in the host page cache); they are not device or durability figures.
#
# Usage: scripts/perf.sh [MiB=256] [files=2000]
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TARGET_DIR=${CARGO_TARGET_DIR:-"$ROOT/target"}
case "$TARGET_DIR" in
    /*) ;;
    *) TARGET_DIR="$ROOT/$TARGET_DIR" ;;
esac
BIN="$TARGET_DIR/release/nxfs"
WORK="${TMPDIR:-/tmp}/nxfs-perf"
IMG="$WORK/perf.img"
MNT="$WORK/mnt"
MIB="${1:-256}"
FILES="${2:-2000}"
NXFS_MOUNT_OPTS="${NXFS_MOUNT_OPTS:-}"

cargo build --release --features fuse --manifest-path "$ROOT/Cargo.toml" --quiet

mkdir -p "$WORK" "$MNT"
fusermount3 -u "$MNT" 2>/dev/null || true
rm -f "$IMG"
"$BIN" mkfs "$IMG" 524288 >/dev/null   # 2 GiB

mount_it() {
    if [ -n "$NXFS_MOUNT_OPTS" ]; then
        "$BIN" mount "$IMG" "$MNT" -o "$NXFS_MOUNT_OPTS" >/dev/null 2>&1 &
    else
        "$BIN" mount "$IMG" "$MNT" >/dev/null 2>&1 &
    fi
    PID=$!
    for _ in $(seq 1 800); do mountpoint -q "$MNT" && return 0; sleep 0.05; done
    echo "mount failed"; exit 1
}
umount_it() {
    fusermount3 -u "$MNT"
    wait "$PID" 2>/dev/null || true
}
trap 'fusermount3 -u "$MNT" 2>/dev/null || true' EXIT

echo "nxfs FUSE performance (bounded): ${MIB} MiB sequential, ${FILES} files, mount_opts=${NXFS_MOUNT_OPTS:-default}"
echo "kernel: $(uname -r)  cpus: $(nproc)"

mount_it
python3 - "$MNT" "$MIB" "$FILES" <<'EOF'
import os, sys, time, statistics
mnt, mib, files = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
buf = os.urandom(1 << 20)

def rate(label, n, unit, t):
    print(f"{label:<38} {n/t:10.1f} {unit}/s   ({t:.2f} s)")

# sequential write, 1 MiB requests, fsync at the end
p = os.path.join(mnt, "seq.bin")
t = time.perf_counter()
fd = os.open(p, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)
for _ in range(mib):
    os.write(fd, buf)
os.fsync(fd); os.close(fd)
rate("sequential write 1 MiB + fsync", mib, "MiB", time.perf_counter() - t)

# 4 KiB random overwrite inside the file, fsync at the end
import random
random.seed(1)
n = 4096
small = buf[:4096]
t = time.perf_counter()
fd = os.open(p, os.O_WRONLY)
for _ in range(n):
    os.pwrite(fd, small, random.randrange(mib * 256) * 4096)
os.fsync(fd); os.close(fd)
rate("random write 4 KiB + fsync", n, "IOPS", time.perf_counter() - t)

# fsync latency: 4 KiB append + fsync
lat = []
fd = os.open(os.path.join(mnt, "fsync.bin"), os.O_WRONLY | os.O_CREAT, 0o644)
for _ in range(200):
    t = time.perf_counter(); os.write(fd, small); os.fsync(fd)
    lat.append((time.perf_counter() - t) * 1000)
os.close(fd)
lat.sort()
print(f"{'append 4 KiB + fsync latency (200)':<38} p50 {lat[100]:.2f} ms  p99 {lat[197]:.2f} ms  max {lat[-1]:.2f} ms")

# metadata
d = os.path.join(mnt, "meta"); os.mkdir(d)
t = time.perf_counter()
for i in range(files):
    os.close(os.open(os.path.join(d, f"f{i:06}"), os.O_WRONLY | os.O_CREAT, 0o644))
rate("create empty files", files, "ops", time.perf_counter() - t)
t = time.perf_counter()
for i in range(files):
    os.stat(os.path.join(d, f"f{i:06}"))
rate("stat (warm dentry cache)", files, "ops", time.perf_counter() - t)
t = time.perf_counter()
names = os.listdir(d)
rate("readdir", len(names), "entries", time.perf_counter() - t)
t = time.perf_counter()
for i in range(files):
    os.rename(os.path.join(d, f"f{i:06}"), os.path.join(d, f"g{i:06}"))
rate("rename", files, "ops", time.perf_counter() - t)
t = time.perf_counter()
for i in range(files):
    os.unlink(os.path.join(d, f"g{i:06}"))
rate("unlink", files, "ops", time.perf_counter() - t)
EOF
umount_it

# cold read: remount so the kernel's FUSE page cache for the file is empty,
# and drop the image's host page cache so reads hit storage.
python3 -c 'import os,sys;fd=os.open(sys.argv[1],os.O_RDONLY);os.fsync(fd);os.posix_fadvise(fd,0,0,os.POSIX_FADV_DONTNEED)' "$IMG"
mount_it
python3 - "$MNT" "$MIB" <<'EOF'
import os, sys, time
mnt, mib = sys.argv[1], int(sys.argv[2])
t = time.perf_counter()
fd = os.open(os.path.join(mnt, "seq.bin"), os.O_RDONLY)
n = 0
while True:
    b = os.read(fd, 1 << 20)
    if not b: break
    n += len(b)
os.close(fd)
dt = time.perf_counter() - t
print(f"{'sequential read 1 MiB (after remount)':<38} {n/(1<<20)/dt:10.1f} MiB/s   ({dt:.2f} s)")
EOF
umount_it
trap - EXIT

"$BIN" fsck "$IMG" | tail -1
rm -f "$IMG"
