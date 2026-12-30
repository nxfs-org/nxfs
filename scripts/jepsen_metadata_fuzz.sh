#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# ==============================================================================
# jepsen_metadata_fuzz.sh: Jepsen-Style Chaotic Metadata Fuzzing & Power-Loss Torture
#
# One client process runs a stream of creates, renames, hard links,
# truncations and unlinks while the FUSE process is killed (SIGKILL) at a
# random moment. After every round an offline fsck must report zero
# corruption and zero leaks. A killed process is not a power loss: the
# kernel keeps the pages it wrote (see docs/TESTING.md).
# ==============================================================================
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TARGET_DIR=${CARGO_TARGET_DIR:-"$ROOT/target"}
case "$TARGET_DIR" in
    /*) ;;
    *) TARGET_DIR="$ROOT/$TARGET_DIR" ;;
esac
BIN="$TARGET_DIR/release/nxfs"
IMG="${TMPDIR:-/tmp}/nxfs-jepsen.img"
MNT="${TMPDIR:-/tmp}/nxfs-jepsen-mount"
ROUNDS="${1:-5}"
CHAOS_OPS_PER_ROUND="${2:-200}"

echo "======================================================="
echo "  NXFS JEPSEN-STYLE METADATA FUZZING & CRASH TORTURE"
echo "  Rounds: ${ROUNDS} | Ops/Round: ${CHAOS_OPS_PER_ROUND}"
echo "======================================================="

# Build release binary with fuse support
echo "[BUILD]: Compiling nxfs release binary (fuse feature)..."
cargo build --release --features fuse --manifest-path "$ROOT/Cargo.toml" --quiet

# Clean up any leftover mounts
fusermount3 -uz "$MNT" 2>/dev/null || true
rm -rf "$IMG" "$MNT"
mkdir -p "$MNT"

# Format a 512 MiB volume (131072 blocks)
echo "[FORMAT]: Formatting 512MB test volume ($IMG)..."
"$BIN" mkfs "$IMG" 131072

for round in $(seq 1 "$ROUNDS"); do
    echo ""
    echo "-------------------------------------------------------"
    echo "  ROUND $round / $ROUNDS: Spawning FUSE & Injecting Chaotic Mutations"
    echo "-------------------------------------------------------"

    fusermount3 -uz "$MNT" 2>/dev/null || true
    "$BIN" mount "$IMG" "$MNT" &
    FUSE_PID=$!

    # Wait for mount to become ready
    for _ in $(seq 1 400); do
        if mountpoint -q "$MNT" 2>/dev/null; then
            break
        fi
        sleep 0.1
    done
    mountpoint -q "$MNT"
    echo "[MOUNT]: FUSE active (PID $FUSE_PID) at $MNT"

    # Spawn Chaos Monkey in background to kill FUSE after random interval
    (
        # Random sleep between 0.2s and 0.6s
        python3 -c "import time, random; time.sleep(random.uniform(0.2, 0.6))"
        echo "[CHAOS MONKEY]: Spontaneous power-loss! Sending SIGKILL to FUSE (PID $FUSE_PID)..."
        kill -9 "$FUSE_PID" 2>/dev/null || true
    ) &
    CHAOS_PID=$!

    # Run the (single-client) metadata mutation workload
    python3 -c '
import os, sys, random, string, time

mount = "'"$MNT"'"
ops = '"$CHAOS_OPS_PER_ROUND"'

def rand_name():
    return "".join(random.choices(string.ascii_lowercase + string.digits, k=8))

# Create initial directory hierarchy
dirs = [os.path.join(mount, f"depth_{i}") for i in range(5)]
for d in dirs:
    try:
        os.makedirs(d, exist_ok=True)
    except Exception:
        pass

files = []

for i in range(ops):
    op = random.choice(["create", "append", "rename", "link", "unlink", "mkdir"])
    target_dir = random.choice(dirs) if dirs else mount
    filename = os.path.join(target_dir, f"file_{rand_name()}.dat")

    try:
        if op == "create":
            with open(filename, "wb") as f:
                f.write(os.urandom(random.randint(512, 16384)))
            files.append(filename)

        elif op == "append" and files:
            tgt = random.choice(files)
            with open(tgt, "ab") as f:
                f.write(os.urandom(random.randint(128, 4096)))

        elif op == "rename" and files:
            src = random.choice(files)
            dst = os.path.join(random.choice(dirs), f"renamed_{rand_name()}.dat")
            os.rename(src, dst)
            files.remove(src)
            files.append(dst)

        elif op == "link" and files:
            src = random.choice(files)
            dst = os.path.join(random.choice(dirs), f"hardlink_{rand_name()}.dat")
            os.link(src, dst)
            files.append(dst)

        elif op == "unlink" and files:
            tgt = random.choice(files)
            os.unlink(tgt)
            files.remove(tgt)

        elif op == "mkdir":
            new_dir = os.path.join(target_dir, f"sub_{rand_name()}")
            os.makedirs(new_dir, exist_ok=True)
            dirs.append(new_dir)

    except OSError:
        # FUSE process was killed mid-syscall!
        break
    except Exception:
        break
' || true

    wait "$CHAOS_PID" 2>/dev/null || true
    fusermount3 -uz "$MNT" 2>/dev/null || true
    wait "$FUSE_PID" 2>/dev/null || true

    echo "[VERIFY]: Running offline fsck on interrupted volume after Round $round..."
    # Fsck is read-only and exits non-zero on any problem; pending
    # orphans after the kill are normal and not problems.
    FSCK_STATUS=0
    FSCK_OUTPUT=$("$BIN" fsck "$IMG") || FSCK_STATUS=$?
    echo "$FSCK_OUTPUT"

    # Assert zero corruptions and zero leaks
    if [ "$FSCK_STATUS" -eq 0 ] && echo "$FSCK_OUTPUT" | grep -qE "^nxfs fsck: 0 corruption finding\(s\), 0 leak\(s\)"; then
        echo "[PASS]: Round $round passed: Clean consistent rollback with zero corruptions."
    else
        echo "[FAIL]: Corruption detected in Round $round!"
        exit 1
    fi
done

rm -rf "$IMG" "$MNT"
echo ""
echo "======================================================="
echo "  JEPSEN METADATA FUZZING COMPLETE: ALL $ROUNDS ROUNDS PASSED"
echo "======================================================="
