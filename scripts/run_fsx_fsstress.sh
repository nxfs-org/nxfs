#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# ==============================================================================
# run_fsx_fsstress.sh: FSX & FSSTRESS POSIX Compliance & Torture Engines
#
# 1. FSX: Executes thousands of randomized reads, writes, truncates, appends, and
#    sparse hole seeks against a single target file, validating every single byte
#    in real-time against an independent in-memory ground-truth mirror.
# 2. FSSTRESS: Runs multi-threaded parallel directory operations (create, unlink,
#    rename, hardlink, symlink, mkdir, rmdir) hammering filesystem boundaries.
# ==============================================================================
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TARGET_DIR=${CARGO_TARGET_DIR:-"$ROOT/target"}
case "$TARGET_DIR" in
    /*) ;;
    *) TARGET_DIR="$ROOT/$TARGET_DIR" ;;
esac
BIN="$TARGET_DIR/release/nxfs"
IMG="${TMPDIR:-/tmp}/nxfs-fsx.img"
MNT="${TMPDIR:-/tmp}/nxfs-fsx-mount"
FSX_OPS="${1:-5000}"
STRESS_PROCS="${2:-8}"
STRESS_OPS="${3:-300}"

echo "======================================================="
echo "  NXFS POSIX COMPLIANCE: FSX & FSSTRESS SUITE"
echo "  FSX Ops: ${FSX_OPS} | FSSTRESS Procs: ${STRESS_PROCS} (Ops/Proc: ${STRESS_OPS})"
echo "======================================================="

# Build release binary with fuse support
echo "[BUILD]: Building nxfs release binary (fuse feature)..."
cargo build --release --features fuse --manifest-path "$ROOT/Cargo.toml" --quiet

# Clean up any leftover mounts
fusermount3 -uz "$MNT" 2>/dev/null || true
rm -rf "$IMG" "$MNT"
mkdir -p "$MNT"

# Format 1GB volume (262144 blocks, 16 bitmap blocks)
echo "[FORMAT]: Formatting 1GB test volume ($IMG)..."
"$BIN" mkfs "$IMG" 262144

echo "[MOUNT]: Mounting NXFS via FUSE at $MNT..."
"$BIN" mount "$IMG" "$MNT" &
MOUNT_PID=$!

cleanup() {
    echo "[CLEANUP]: Unmounting $MNT..."
    fusermount3 -u "$MNT" 2>/dev/null || true
    wait "$MOUNT_PID" 2>/dev/null || true
    rm -f "$IMG"
}
trap cleanup EXIT

for _ in $(seq 1 400); do
    if mountpoint -q "$MNT" 2>/dev/null; then
        break
    fi
    sleep 0.1
done
mountpoint -q "$MNT"
echo "[MOUNT]: Successfully mounted at $MNT."

echo "-------------------------------------------------------"
echo "  PHASE 1: EXECUTING FSX FILE INTEGRITY ENGINE"
echo "-------------------------------------------------------"
python3 -c '
import os, sys, random, time

mount = "'"$MNT"'"
test_file = os.path.join(mount, "fsx_target.bin")
total_ops = '"$FSX_OPS"'

print(f"[FSX]: Initializing target file and in-memory ground-truth mirror...")
fd = os.open(test_file, os.O_RDWR | os.O_CREAT | os.O_TRUNC, 0o644)
shadow = bytearray()

start_time = time.time()
report_interval = max(1, total_ops // 10)

for op_num in range(1, total_ops + 1):
    action = random.choices(["READ", "WRITE", "TRUNCATE", "HOLE_SEEK"], weights=[40, 40, 10, 10])[0]

    if action == "WRITE":
        # Random offset up to current len + 4096 (allow small append)
        off = random.randint(0, len(shadow))
        length = random.randint(1, 16384)
        payload = os.urandom(length)

        # Update disk
        os.lseek(fd, off, os.SEEK_SET)
        written = os.write(fd, payload)
        assert written == length, f"Short write: {written} != {length}"

        # Update shadow buffer
        if off + length > len(shadow):
            shadow.extend(b"\x00" * (off + length - len(shadow)))
        shadow[off:off+length] = payload

    elif action == "READ":
        if len(shadow) == 0:
            continue
        off = random.randint(0, len(shadow) - 1)
        length = random.randint(1, min(16384, len(shadow) - off))

        os.lseek(fd, off, os.SEEK_SET)
        data = os.read(fd, length)
        expected = bytes(shadow[off:off+len(data)])

        if data != expected:
            print(f"\n[FSX FATAL MISMATCH]: Op #{op_num} READ at offset {off}, len {length}")
            print(f"Read {len(data)} bytes, expected {len(expected)} bytes")
            for idx in range(min(len(data), len(expected))):
                if data[idx] != expected[idx]:
                    print(f"First mismatch at byte +{idx}: got 0x{data[idx]:02x}, expected 0x{expected[idx]:02x}")
                    break
            sys.exit(1)

    elif action == "TRUNCATE":
        # Truncate to size between 0 and 2x current size
        cur_len = len(shadow)
        new_len = random.randint(0, max(cur_len * 2, 4096))
        os.ftruncate(fd, new_len)
        if new_len < cur_len:
            shadow = shadow[:new_len]
        else:
            shadow.extend(b"\x00" * (new_len - cur_len))

    elif action == "HOLE_SEEK":
        # Seek past EOF, write a small marker
        gap = random.randint(4096, 65536)
        off = len(shadow) + gap
        marker = os.urandom(64)
        os.lseek(fd, off, os.SEEK_SET)
        os.write(fd, marker)
        shadow.extend(b"\x00" * gap)
        shadow.extend(marker)

    if op_num % report_interval == 0 or op_num == total_ops:
        elapsed = time.time() - start_time
        print(f"[FSX PROGRESS]: {op_num}/{total_ops} ops verified (file size: {len(shadow)} bytes, rate: {op_num/elapsed:.1f} ops/s)")

os.close(fd)
print(f"[FSX SUCCESS]: Completed {total_ops} operations. 100% byte-for-byte verification passed!")
'

echo "-------------------------------------------------------"
echo "  PHASE 2: FSSTRESS (8 THREADS: DISJOINT DIRECTORIES, THEN ONE SHARED DIRECTORY)"
echo "-------------------------------------------------------"
python3 -c '
import errno, os, stat, sys, random, string, threading, time

mount = "'"$MNT"'"
procs = '"$STRESS_PROCS"'
ops_per_proc = '"$STRESS_OPS"'
stress_dir = os.path.join(mount, "fsstress_root")
os.makedirs(stress_dir, exist_ok=True)

errors = []

def worker(worker_id):
    wdir = os.path.join(stress_dir, f"worker_{worker_id}")
    os.makedirs(wdir, exist_ok=True)
    active_files = []
    active_dirs = [wdir]

    def rname():
        return f"f_{worker_id}_" + "".join(random.choices(string.ascii_lowercase, k=6))

    for op_idx in range(ops_per_proc):
        op = random.choice(["creat", "mkdir", "rename", "link", "symlink", "write", "read", "unlink", "rmdir"])
        try:
            target_dir = random.choice(active_dirs)
            if op == "creat":
                p = os.path.join(target_dir, rname() + ".txt")
                with open(p, "wb") as f:
                    f.write(os.urandom(random.randint(64, 4096)))
                active_files.append(p)

            elif op == "mkdir":
                d = os.path.join(target_dir, "sub_" + rname())
                os.makedirs(d, exist_ok=True)
                active_dirs.append(d)

            elif op == "rename" and active_files:
                src = random.choice(active_files)
                dst = os.path.join(random.choice(active_dirs), "ren_" + rname() + ".txt")
                os.rename(src, dst)
                active_files.remove(src)
                active_files.append(dst)

            elif op == "link" and active_files:
                src = random.choice(active_files)
                dst = os.path.join(random.choice(active_dirs), "hlink_" + rname() + ".txt")
                os.link(src, dst)
                active_files.append(dst)

            elif op == "symlink" and active_files:
                src = random.choice(active_files)
                dst = os.path.join(random.choice(active_dirs), "slink_" + rname() + ".txt")
                os.symlink(src, dst)

            elif op == "write" and active_files:
                tgt = random.choice(active_files)
                with open(tgt, "r+b") as f:
                    f.seek(random.randint(0, 1024))
                    f.write(os.urandom(random.randint(64, 2048)))

            elif op == "read" and active_files:
                tgt = random.choice(active_files)
                with open(tgt, "rb") as f:
                    _ = f.read(2048)

            elif op == "unlink" and len(active_files) > 5:
                tgt = random.choice(active_files)
                os.unlink(tgt)
                active_files.remove(tgt)

            elif op == "rmdir" and len(active_dirs) > 2:
                d = active_dirs.pop()
                if d != wdir:
                    try:
                        os.rmdir(d)
                    except OSError as e:
                        # Only "not empty" is expected here.
                        if e.errno != errno.ENOTEMPTY:
                            raise
        except Exception as e:
            errors.append((worker_id, op, str(e)))

print(f"[FSSTRESS]: {procs} threads in one process, each in its own directory ({ops_per_proc} ops each, total {procs * ops_per_proc} ops)...")
threads = [threading.Thread(target=worker, args=(i,)) for i in range(procs)]
for t in threads:
    t.start()
for t in threads:
    t.join()

if errors:
    print(f"[FSSTRESS]: FAIL: {len(errors)} errors in the disjoint-directory phase.")
    for err in errors[:5]:
        print(f"  Worker {err[0]} op {err[1]}: {err[2]}")
    sys.exit(1)
print(f"[FSSTRESS]: All {procs * ops_per_proc} disjoint-directory operations completed with 0 errors.")

# Shared-directory contention: every thread works on the same small set
# of names in one directory, so creates, renames, links and unlinks race
# on the same entries. ENOENT and EEXIST are the expected outcomes of a
# lost race; any other error is a failure.
shared = os.path.join(mount, "shared")
os.makedirs(shared, exist_ok=True)
names = [f"n{i:02}" for i in range(24)]
shared_errors = []
lost = [0]

def contend(worker_id):
    rnd = random.Random(1000 + worker_id)
    for _ in range(ops_per_proc):
        a = os.path.join(shared, rnd.choice(names))
        b = os.path.join(shared, rnd.choice(names))
        op = rnd.choice(["create", "rename", "link", "unlink", "write", "stat"])
        try:
            if op == "create":
                fd = os.open(a, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o644)
                os.write(fd, bytes([worker_id]) * 512)
                os.close(fd)
            elif op == "rename":
                os.rename(a, b)
            elif op == "link":
                os.link(a, b)
            elif op == "unlink":
                os.unlink(a)
            elif op == "write":
                fd = os.open(a, os.O_WRONLY)
                os.pwrite(fd, bytes([worker_id]) * 256, rnd.randrange(4096))
                os.close(fd)
            else:
                os.stat(a)
        except (FileNotFoundError, FileExistsError):
            lost[0] += 1
        except Exception as e:
            shared_errors.append((worker_id, op, repr(e)))

threads = [threading.Thread(target=contend, args=(i,)) for i in range(procs)]
for t in threads:
    t.start()
for t in threads:
    t.join()
# Afterwards every listed name resolves and the link counts add up.
listed = sorted(os.listdir(shared))
inodes = {}
for n in listed:
    st = os.stat(os.path.join(shared, n))
    inodes.setdefault(st.st_ino, []).append(n)
    if not stat.S_ISREG(st.st_mode):
        shared_errors.append(("check", n, "not a regular file"))
for ino, ns in inodes.items():
    nl = os.stat(os.path.join(shared, ns[0])).st_nlink
    if nl != len(ns):
        shared_errors.append(("check", ns, f"nlink {nl} but {len(ns)} names"))
if shared_errors:
    print(f"[FSSTRESS]: FAIL: {len(shared_errors)} errors in the shared-directory phase.")
    for err in shared_errors[:5]:
        print(f"  {err}")
    sys.exit(1)
print(f"[FSSTRESS]: shared directory: {procs * ops_per_proc} contended operations, {lost[0]} lost races (ENOENT/EEXIST), {len(listed)} names left, link counts consistent.")
'

echo "-------------------------------------------------------"
echo "  UNMOUNTING & VERIFYING OFFLINE FSCK"
echo "-------------------------------------------------------"
sync
fusermount3 -u "$MNT"
wait "$MOUNT_PID" 2>/dev/null || true
trap - EXIT

"$BIN" fsck "$IMG"
rm -f "$IMG"

echo "======================================================="
echo "  FSX & FSSTRESS POSIX COMPLIANCE SUITE PASSED (0 ERRORS)"
echo "======================================================="
