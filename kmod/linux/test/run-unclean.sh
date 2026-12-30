#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# Unclean / interrupted-commit mount parity test for nxfs.ko inside QEMU/KVM.
# Proves the read-only kernel module mounts every interrupted-commit state the
# same way the FUSE frontend does (identical listing, statfs, selected
# generation, or clean refusal on both sides, with zero kernel errors).
# Never loads nxfs.ko on the host and never uses sudo.
#
# Usage:
#   KERNEL=/path/to/vmlinuz bash kmod/linux/test/run-unclean.sh [WORKDIR] [SEED]
#
# Optional env vars:
#   NXFS_KO          Path to pre-built nxfs.ko (skips module build if set)
#   NXFS_BIN         Path to pre-built nxfs CLI binary with --features fuse
#   VM_TIMEOUT       Per-VM timeout in seconds (default: 90)
#   FUSE_KILL_CASES  Number of live FUSE kill -9 cases (default: 6, 0 to skip)
#   LIMIT            Max number of planned cases to run (default: 0 = all)
set -euo pipefail

: "${KERNEL:?set KERNEL to a bzImage of the running kernel}"
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../../.." && pwd)
w=$(realpath -m "${1:-$repo/target/kmod-unclean-test}")
seed=${2:-1}
vm_timeout=${VM_TIMEOUT:-90}
fuse_kill_cases=${FUSE_KILL_CASES:-6}
limit=${LIMIT:-0}
start_ts=$(date +%s)

mkdir -p "$w/images" "$w/cases" "$w/mnt"
cd "$w"

fuse_pid=""
kfuse_pid=""
writer_pid=""

cleanup() {
  if [ -n "${writer_pid:-}" ]; then
    kill -9 "$writer_pid" 2>/dev/null || true
    wait "$writer_pid" 2>/dev/null || true
  fi
  if [ -n "${kfuse_pid:-}" ]; then
    kill -9 "$kfuse_pid" 2>/dev/null || true
    wait "$kfuse_pid" 2>/dev/null || true
  fi
  if mountpoint -q "$w/mnt"; then
    fusermount3 -u "$w/mnt" 2>/dev/null || fusermount3 -u -z "$w/mnt" 2>/dev/null || true
  fi
  if [ -n "${fuse_pid:-}" ]; then
    wait "$fuse_pid" 2>/dev/null || true
  fi
  for km in "$w"/mnt-kill-*; do
    if [ -d "$km" ] && mountpoint -q "$km"; then
      fusermount3 -u "$km" 2>/dev/null || fusermount3 -u -z "$km" 2>/dev/null || true
    fi
  done
}
trap cleanup EXIT
cleanup

fuse_try_mount_ro() {
  local img=$1 log=$2
  fuse_pid=""
  "$nxfs" mount "$img" "$w/mnt" --read-only > "$log" 2>&1 < /dev/null &
  fuse_pid=$!
  for _ in $(seq 1 100); do
    if mountpoint -q "$w/mnt"; then
      return 0
    fi
    if ! kill -0 "$fuse_pid" 2>/dev/null; then
      wait "$fuse_pid" 2>/dev/null || true
      fuse_pid=""
      return 1
    fi
    sleep 0.05
  done
  kill -9 "$fuse_pid" 2>/dev/null || true
  wait "$fuse_pid" 2>/dev/null || true
  fuse_pid=""
  return 2
}

fuse_umount_ro() {
  if mountpoint -q "$w/mnt"; then
    fusermount3 -u "$w/mnt" < /dev/null
  fi
  if [ -n "${fuse_pid:-}" ]; then
    wait "$fuse_pid" 2>/dev/null || true
    fuse_pid=""
  fi
}

crashes() {
  tr -d '\r' < "$1" | grep -cE \
    'Kernel panic|BUG:|Oops|WARNING:|general protection|panicked|rcu[_a-z]* detected stalls|rcu.*stall|INFO: task .* blocked for more than|soft lockup|hard LOCKUP|Call Trace:|KASAN:|UBSAN:' \
    || true
}

# 1. Build nxfs.ko (unless supplied), nxfs CLI, engine fixture generator, and VM helper.
if [ -n "${NXFS_KO:-}" ]; then
  ko=$(realpath "$NXFS_KO")
else
  make NXFS_FAULTS=1 -C /lib/modules/"$(uname -r)"/build M="$repo/kmod/linux/shim" modules > build-kmod.log 2>&1 \
    || { tail -30 build-kmod.log; exit 1; }
  if grep -q 'objtool' build-kmod.log; then
    grep objtool build-kmod.log | head
    echo "objtool warnings"
    exit 1
  fi
  ko="$repo/kmod/linux/shim/nxfs.ko"
fi

if [ -n "${NXFS_BIN:-}" ]; then
  nxfs=$(realpath "$NXFS_BIN")
else
  cargo build -q --release --features fuse --bin nxfs \
    --manifest-path "$repo/Cargo.toml" --target-dir "$w/target"
  nxfs="$w/target/release/nxfs"
fi

cargo build -q --release --example unclean_fixtures \
  --manifest-path "$repo/Cargo.toml" --target-dir "$w/target"
fixture_gen="$w/target/release/examples/unclean_fixtures"

"${CC:-gcc}" -O2 -Wall -Wextra -Werror -static "$here/vm-unclean-check.c" -o "$w/vm-unclean-check"

EXTRA="$w/vm-unclean-check $here/listing.sh" \
  "$here/mkinitrd.sh" "$w/unclean.cpio.gz" "$here/vm-unclean.sh" "$ko"

# 2. Generate deterministic engine crash-model fixtures.
rm -rf "$w/images"
mkdir -p "$w/images"
"$fixture_gen" --out-dir "$w/images" --seed "$seed"
cp "$w/images/manifest.tsv" "$w/plan.full.tsv"
engine_count=$(wc -l < "$w/plan.full.tsv")
if [ "$engine_count" -eq 0 ]; then
  echo "FAIL engine fixture generator produced 0 cases"
  exit 1
fi

# 3. Generate seeded live FUSE kill -9 crash images.
if [ "$fuse_kill_cases" -gt 0 ]; then
  cat > "$w/fuse-writer.py" <<'PY'
import os
import random
import sys

root = sys.argv[1]
seed = int(sys.argv[2])
mode = sys.argv[3]
rng = random.Random(seed)

def rand_bytes(n):
    if hasattr(rng, "randbytes"):
        return rng.randbytes(n)
    return bytes(rng.getrandbits(8) for _ in range(n))

def write_file(path, data, do_sync=False):
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)
    try:
        os.write(fd, data)
        if do_sync:
            os.fsync(fd)
    finally:
        os.close(fd)

try:
    os.makedirs(os.path.join(root, "live"), mode=0o755, exist_ok=True)
    for step in range(1, 50000):
        slot = step % 24
        target = os.path.join(root, "live", f"f{slot:02d}.dat")
        kind = rng.randrange(6)
        do_sync = (mode == "batched" and step % 7 == 0)
        if kind == 0:
            # Inline small file update.
            write_file(target, f"inline-step-{step}-seed-{seed}\n".encode(), do_sync)
        elif kind == 1:
            # Multi-extent random write.
            write_file(target, rand_bytes(4096 * (1 + rng.randrange(6)) + 137), do_sync)
        elif kind == 2:
            # Compressible payload (LZ4).
            line = f"lz4-step-{step:05d}-0123456789abcdef\n".encode()
            write_file(target, line * (200 + rng.randrange(400)), do_sync)
        elif kind == 3:
            # Sparse write + truncate.
            fd = os.open(target, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)
            try:
                os.write(fd, b"H" * 128)
                os.lseek(fd, 65536, os.SEEK_SET)
                os.write(fd, f"T-{step}".encode())
                if do_sync:
                    os.fsync(fd)
            finally:
                os.close(fd)
        elif kind == 4:
            # Rename over sibling or unlink.
            other = os.path.join(root, "live", f"f{(slot + 1) % 24:02d}.dat")
            if os.path.exists(target):
                if rng.randrange(2) == 0:
                    os.replace(target, other)
                else:
                    os.unlink(target)
        else:
            # Symlink update.
            lnk = os.path.join(root, "live", f"l{slot % 6}.lnk")
            tmp = os.path.join(root, "live", f".tmp-l{step}")
            os.symlink(f"f{slot:02d}.dat", tmp)
            os.replace(tmp, lnk)

        write_file(
            os.path.join(root, "_gen"),
            f"fuse-live mode={mode} seed={seed} step={step}\n".encode(),
            False,
        )
except OSError:
    # Expected when the FUSE daemon is SIGKILLed mid-request.
    pass
PY

  rm -f "$w/fuse-base.img"
  "$nxfs" mkfs "$w/fuse-base.img" 8192 --lz4 > /dev/null
  "$nxfs" mount "$w/fuse-base.img" "$w/mnt" > "$w/fuse-base.log" 2>&1 < /dev/null &
  fuse_pid=$!
  for _ in $(seq 1 100); do
    mountpoint -q "$w/mnt" && break
    kill -0 "$fuse_pid" 2>/dev/null || { echo "FAIL base FUSE mount died"; exit 1; }
    sleep 0.05
  done
  mountpoint -q "$w/mnt" || { echo "FAIL base FUSE mount timed out"; exit 1; }

  python3 - "$w/mnt" "$seed" <<'PY'
import os, random, sys
root, rng = sys.argv[1], random.Random(int(sys.argv[2]) ^ 0x4242)
os.makedirs(os.path.join(root, "base"), mode=0o755, exist_ok=True)
os.makedirs(os.path.join(root, "live"), mode=0o755, exist_ok=True)
with open(os.path.join(root, "base", "inline.txt"), "wb") as f:
    f.write(b"base inline file\n")
with open(os.path.join(root, "base", "comp.txt"), "wb") as f:
    f.write(b"base compressible text 0123456789\n" * 600)
with open(os.path.join(root, "base", "rand.bin"), "wb") as f:
    f.write(bytes(rng.getrandbits(8) for _ in range(32768 + 111)))
os.symlink("../base/inline.txt", os.path.join(root, "base", "sym"))
os.link(os.path.join(root, "base", "rand.bin"), os.path.join(root, "base", "hard"))
os.mkfifo(os.path.join(root, "base", "fifo"), 0o644)
with open(os.path.join(root, "_gen"), "wb") as f:
    f.write(b"fuse-live mode=init step=0\n")
PY
  sync
  fuse_umount_ro
  "$nxfs" fsck "$w/fuse-base.img" > /dev/null

  delays=(0.15 0.35 0.40 1.05 1.55 2.15)
  for idx in $(seq 1 "$fuse_kill_cases"); do
    num=$((engine_count + idx))
    if [ "$idx" -le 2 ]; then
      mode="sync"
      mopt="sync"
    else
      mode="batched"
      mopt="commit=1"
    fi
    d_idx=$(( (idx - 1) % ${#delays[@]} ))
    delay=${delays[$d_idx]}
    cid=$(printf "%02d-fuse-kill9-%s-%d" "$num" "$mode" "$idx")
    kimg="$w/images/${cid}.img"
    mnt_k="$w/mnt-kill-${idx}"
    mkdir -p "$mnt_k"
    cp "$w/fuse-base.img" "$kimg"

    "$nxfs" mount "$kimg" "$mnt_k" -o "$mopt" > "$w/fuse-kill-${cid}.log" 2>&1 < /dev/null &
    kfuse_pid=$!
    for _ in $(seq 1 100); do
      mountpoint -q "$mnt_k" && break
      kill -0 "$kfuse_pid" 2>/dev/null || { echo "FAIL FUSE mount for $cid died"; exit 1; }
      sleep 0.05
    done
    mountpoint -q "$mnt_k" || { echo "FAIL FUSE mount for $cid timed out"; exit 1; }

    python3 "$w/fuse-writer.py" "$mnt_k" "$((seed * 100 + idx))" "$mode" \
      > "$w/writer-${cid}.log" 2>&1 < /dev/null &
    writer_pid=$!

    sleep "$delay"
    kill -9 "$kfuse_pid" 2>/dev/null || true
    kill -9 "$writer_pid" 2>/dev/null || true
    wait "$kfuse_pid" 2>/dev/null || true
    wait "$writer_pid" 2>/dev/null || true
    kfuse_pid=""
    writer_pid=""
    fusermount3 -u "$mnt_k" 2>/dev/null || fusermount3 -u -z "$mnt_k" 2>/dev/null || true

    printf "%s\t%s\tfuse-kill9\tok\tauto\tnone\tclean\tlive FUSE -o %s killed with SIGKILL after %ss\n" \
      "$cid" "$kimg" "$mopt" "$delay" >> "$w/plan.full.tsv"
  done
fi

if [ "$limit" -gt 0 ]; then
  head -n "$limit" "$w/plan.full.tsv" > "$w/plan.tsv"
else
  cp "$w/plan.full.tsv" "$w/plan.tsv"
fi

total=$(wc -l < "$w/plan.tsv")
if [ "$total" -eq 0 ]; then
  echo "FAIL planned 0 cases"
  exit 1
fi

# 4. Run host nxfs-kmod-core C ABI check to capture exact nxfs_k_statfs.generation
#    and nxfs_k_mount errno for every planned image.
NXFS_UNCLEAN_MANIFEST="$w/plan.tsv" \
  cargo test --manifest-path "$repo/kmod/linux/core/Cargo.toml" \
    --target-dir "$w/target-core" --release -- \
    --ignored --nocapture unclean_fixtures_match_generation > "$w/abi.log" 2>&1 \
  || { tail -40 "$w/abi.log"; echo "FAIL kmod-core ABI generation test"; exit 1; }

# (With one thread the test runner writes its own words in front of the first line.)
grep -o 'KMOD-ABI .*' "$w/abi.log" > "$w/abi.txt"
abi_count=$(wc -l < "$w/abi.txt")
if [ "$abi_count" -ne "$total" ]; then
  echo "FAIL kmod-core ABI checked $abi_count of $total planned cases"
  exit 1
fi

echo "=== Running $total unclean / interrupted-commit mount parity cases (seed=$seed, timeout=${vm_timeout}s/vm) ==="

pass=0
fail=0

# Read plan from fd 3 AND redirect stdin from /dev/null for QEMU and all subprocesses.
while IFS=$'\t' read -r -u 3 cid cimg ccat cexp_mount cexp_gen cexp_fb cexp_fsck cdesc; do
  cdir="$w/cases/$cid"
  mkdir -p "$cdir"
  reasons=()

  sha_before=$(sha256sum "$cimg" < /dev/null | awk '{print $1}')

  # A. Host nxfs fsck and nxfs statfs (read-only).
  set +e
  "$nxfs" fsck "$cimg" > "$cdir/fsck.log" 2>&1 < /dev/null
  fsck_rc=$?
  "$nxfs" statfs "$cimg" > "$cdir/statfs.log" 2>&1 < /dev/null
  statfs_rc=$?
  set -e

  fuse_gen=""
  fuse_total=""
  fuse_free=""
  if [ "$statfs_rc" -eq 0 ]; then
    fuse_total=$(awk '/^blocks / {print $2; exit}' "$cdir/statfs.log")
    fuse_free=$(awk '/^blocks / {print $6; exit}' "$cdir/statfs.log")
    fuse_gen=$(awk '/^blocks / {print $8; exit}' "$cdir/statfs.log")
  fi

  # B. Host FUSE read-only mount + listing.sh + stat -f.
  set +e
  fuse_try_mount_ro "$cimg" "$cdir/fuse.log"
  fmnt_rc=$?
  set -e
  if [ "$fmnt_rc" -eq 0 ]; then
    fuse_mounted="ok"
    stat -f -c '%b %f %a %S' "$w/mnt" > "$cdir/fuse-statfs.txt" < /dev/null
    "$here/listing.sh" "$w/mnt" < /dev/null | LC_ALL=C sort > "$cdir/fuse-listing.raw.txt"
    if [ -f "$w/mnt/_gen" ]; then
      cat "$w/mnt/_gen" > "$cdir/fuse-gen-marker.txt"
    fi
    fuse_umount_ro
  elif [ "$fmnt_rc" -eq 1 ]; then
    fuse_mounted="refuse"
  else
    fuse_mounted="timeout"
    reasons+=("fuse-mount-timeout")
  fi

  sha_after_host=$(sha256sum "$cimg" < /dev/null | awk '{print $1}')
  if [ "$sha_before" != "$sha_after_host" ]; then
    reasons+=("host-ro-modified-image")
  fi

  # C. Parse host nxfs-kmod-core ABI result for this case.
  abi_line=$(grep -m 1 "^KMOD-ABI id=${cid} " "$w/abi.txt" || true)
  abi_mounted=$(echo "$abi_line" | sed -n 's/.*mount=\([^ ]*\).*/\1/p')
  abi_gen=$(echo "$abi_line" | sed -n 's/.*gen=\([0-9]*\).*/\1/p')
  abi_total=$(echo "$abi_line" | sed -n 's/.*total=\([0-9]*\).*/\1/p')
  abi_free=$(echo "$abi_line" | sed -n 's/.*free=\([0-9]*\).*/\1/p')
  abi_avail=$(echo "$abi_line" | sed -n 's/.*avail=\([0-9]*\).*/\1/p')
  abi_errno=$(echo "$abi_line" | sed -n 's/.*errno=\([0-9]*\).*/\1/p')
  if [ -z "$abi_mounted" ]; then
    reasons+=("missing-abi-row")
  fi

  # D. QEMU VM mount with nxfs.ko read-only + listing.sh + umount + rmmod.
  set +e
  # stdin from /dev/null: QEMU must never consume plan.tsv.
  RO=on VM_TIMEOUT="$vm_timeout" "$here/runvm.sh" "$w/unclean.cpio.gz" "$cimg" \
    > "$cdir/vm.log" 2>&1 < /dev/null
  vm_rc=$?
  set -e
  tr -d '\r' < "$cdir/vm.log" > "$cdir/vm.clean.log"

  [ "$vm_rc" -eq 124 ] && reasons+=("vm-timeout(${vm_timeout}s)")
  ncrash=$(crashes "$cdir/vm.clean.log")
  [ "$ncrash" != 0 ] && reasons+=("kernel-crash(${ncrash})")
  grep -q 'INSMOD-FAIL' "$cdir/vm.clean.log" && reasons+=("insmod-fail")
  grep -q 'RMMOD-OK' "$cdir/vm.clean.log" || reasons+=("no-rmmod-ok")
  grep -q 'BAD-ERRNO ' "$cdir/vm.clean.log" && reasons+=("bad-errno")
  grep -q 'UMOUNT-FAIL ' "$cdir/vm.clean.log" && reasons+=("umount-fail")
  grep -q 'STATFS-FAIL ' "$cdir/vm.clean.log" && reasons+=("vm-statfs-fail")

  vm_mounted="unknown"
  vm_errno=""
  if grep -q '^MOUNT-OK$' "$cdir/vm.clean.log"; then
    vm_mounted="ok"
  elif grep -q '^MOUNT-FAIL ' "$cdir/vm.clean.log"; then
    vm_mounted="refuse"
    vm_errno=$(sed -n 's/^MOUNT-FAIL errno=\([0-9]*\) .*/\1/p' "$cdir/vm.clean.log" | tail -n 1)
    grep -q '^MOUNT-FAIL .*allowed=yes$' "$cdir/vm.clean.log" || reasons+=("vm-disallowed-errno")
  else
    reasons+=("missing-vm-mount-status")
  fi

  # E. Parity assertions.
  [ "$fuse_mounted" = "$cexp_mount" ] || reasons+=("fuse-mount(${fuse_mounted}!=exp:${cexp_mount})")
  [ "$vm_mounted" = "$cexp_mount" ] || reasons+=("vm-mount(${vm_mounted}!=exp:${cexp_mount})")
  [ "$abi_mounted" = "$cexp_mount" ] || reasons+=("abi-mount(${abi_mounted}!=exp:${cexp_mount})")
  [ "$vm_mounted" = "$fuse_mounted" ] || reasons+=("mount-mismatch(vm=${vm_mounted},fuse=${fuse_mounted})")

  outcome=""
  if [ "$cexp_mount" = "refuse" ]; then
    [ "$statfs_rc" -ne 0 ] || reasons+=("statfs-unexpected-ok")
    [ "$fsck_rc" -ne 0 ] || reasons+=("fsck-unexpected-ok")
    if [ -n "$vm_errno" ] && [ -n "$abi_errno" ] && [ "$vm_errno" != "$abi_errno" ]; then
      reasons+=("errno-mismatch(vm=${vm_errno},abi=${abi_errno})")
    fi
    outcome="refused(errno=${vm_errno:-?})"
  elif [ "$fuse_mounted" = "ok" ] && [ "$vm_mounted" = "ok" ]; then
    grep -q '^UMOUNT-OK$' "$cdir/vm.clean.log" || reasons+=("no-umount-ok")
    grep -q '^LISTING-EXIT 0$' "$cdir/vm.clean.log" || reasons+=("vm-listing-nonzero")

    # Generation equality (FUSE vs nxfs-kmod-core ABI vs manifest expectation).
    if [ "$statfs_rc" -ne 0 ] || [ -z "$fuse_gen" ]; then
      reasons+=("host-statfs-failed")
    else
      if [ "$abi_gen" != "$fuse_gen" ]; then
        reasons+=("gen-mismatch(kmod=${abi_gen:-?},fuse=${fuse_gen})")
      fi
      if [ "$cexp_gen" != "auto" ] && [ "$fuse_gen" != "$cexp_gen" ]; then
        reasons+=("gen-unexpected(got=${fuse_gen},exp=${cexp_gen})")
      fi
    fi

    # Statfs parity (VM nxfs.ko vs FUSE mount vs nxfs-kmod-core ABI).
    read -r fmnt_blocks fmnt_bfree fmnt_bavail fmnt_bsize < "$cdir/fuse-statfs.txt"
    vm_sfs_line=$(grep '^VM-STATFS ' "$cdir/vm.clean.log" | tail -n 1 || true)
    vm_blocks=$(echo "$vm_sfs_line" | sed -n 's/.*blocks=\([0-9]*\).*/\1/p')
    vm_bfree=$(echo "$vm_sfs_line" | sed -n 's/.*bfree=\([0-9]*\).*/\1/p')
    vm_bavail=$(echo "$vm_sfs_line" | sed -n 's/.*bavail=\([0-9]*\).*/\1/p')
    vm_bsize=$(echo "$vm_sfs_line" | sed -n 's/.*bsize=\([0-9]*\).*/\1/p')

    if [ "$vm_blocks" != "$fmnt_blocks" ] || [ "$vm_bfree" != "$fmnt_bfree" ] \
       || [ "$vm_bavail" != "$fmnt_bavail" ] || [ "$vm_bsize" != "$fmnt_bsize" ]; then
      reasons+=("statfs-mismatch(vm=${vm_blocks}/${vm_bfree}/${vm_bavail}/${vm_bsize},fuse=${fmnt_blocks}/${fmnt_bfree}/${fmnt_bavail}/${fmnt_bsize})")
    fi
    if [ "$abi_total" != "$vm_blocks" ] || [ "$abi_free" != "$vm_bfree" ] \
       || [ "$abi_avail" != "$vm_bavail" ]; then
      reasons+=("abi-statfs-mismatch")
    fi

    # In-VM generation marker file parity (when present).
    if [ -f "$cdir/fuse-gen-marker.txt" ]; then
      fuse_marker=$(tr -d '\r\n' < "$cdir/fuse-gen-marker.txt")
      vm_marker=$(sed -n 's/^VM-GEN-MARKER //p' "$cdir/vm.clean.log" | tail -n 1)
      if [ "$vm_marker" != "$fuse_marker" ]; then
        reasons+=("gen-marker-mismatch(vm=${vm_marker},fuse=${fuse_marker})")
      fi
    fi

    # Exact listing.sh parity (only root '.' inode number differs: FUSE=1, nxfs.ko=256).
    sed -n '/^=== LISTING BEGIN$/,/^=== LISTING END$/p' "$cdir/vm.clean.log" \
      | sed '1d;$d' | LC_ALL=C sort > "$cdir/vm-listing.raw.txt"

    grep -q '^\.|.* 1|-$' "$cdir/fuse-listing.raw.txt" || reasons+=("fuse-root-ino-not-1")
    grep -q '^\.|.* 256|-$' "$cdir/vm-listing.raw.txt" || reasons+=("vm-root-ino-not-256")
    grep -q '|F:$' "$cdir/fuse-listing.raw.txt" && reasons+=("fuse-empty-sha256")
    grep -q '|F:$' "$cdir/vm-listing.raw.txt" && reasons+=("vm-empty-sha256")

    sed 's/^\(\.|.* \)1|-$/\1ROOT|-/' "$cdir/fuse-listing.raw.txt" > "$cdir/fuse-listing.norm.txt"
    sed 's/^\(\.|.* \)256|-$/\1ROOT|-/' "$cdir/vm-listing.raw.txt" > "$cdir/vm-listing.norm.txt"

    if ! diff -u "$cdir/fuse-listing.norm.txt" "$cdir/vm-listing.norm.txt" > "$cdir/listing.diff"; then
      reasons+=("listing-diff($(wc -l < "$cdir/listing.diff")L)")
    fi

    # Verify nxfs fsck expectation.
    case "$cexp_fsck" in
      clean)
        if [ "$fsck_rc" -ne 0 ] || ! grep -q '0 corruption finding(s), 0 leak(s)' "$cdir/fsck.log"; then
          reasons+=("fsck-not-clean(rc=${fsck_rc})")
        fi
        ;;
      fallback)
        # The newest commit is the only finding: the older one is in order.
        if [ "$fsck_rc" -eq 0 ] || ! grep -q '1 corruption finding(s), 0 leak(s)' "$cdir/fsck.log" \
          || ! grep -q "^CORRUPT: newest commit (generation ${cexp_fb})" "$cdir/fsck.log"; then
          reasons+=("fsck-fallback-not-only-newest(rc=${fsck_rc})")
        fi
        if [ "$cexp_fb" != "none" ] && ! grep -q "WARNING: newest commit (generation ${cexp_fb})" "$cdir/fsck.log"; then
          reasons+=("fsck-missing-fallback-warning(${cexp_fb})")
        fi
        ;;
      slot_copies)
        if [ "$fsck_rc" -eq 0 ] || ! grep -q '1 corruption finding(s), 0 leak(s)' "$cdir/fsck.log" \
          || ! grep -q '^CORRUPT: commit slot of .* valid but differ' "$cdir/fsck.log"; then
          reasons+=("fsck-slot-copies(rc=${fsck_rc})")
        fi
        ;;
      bitmaps)
        # An older commit may lack its bitmaps, and nothing else.
        other=$(grep '^CORRUPT: ' "$cdir/fsck.log" | grep -v '^CORRUPT: block group .*bitmap' \
          | grep -cv "^CORRUPT: newest commit (generation ${cexp_fb})" || true)
        if [ "$other" -ne 0 ]; then
          reasons+=("fsck-more-than-bitmaps(${other})")
        fi
        if [ "$cexp_fb" != "none" ] \
          && ! grep -q "^CORRUPT: newest commit (generation ${cexp_fb})" "$cdir/fsck.log"; then
          reasons+=("fsck-missing-newest(${cexp_fb})")
        fi
        ;;
      label_warn)
        # Only label findings are expected; tree/data structures must be clean.
        non_label=$(grep '^CORRUPT: ' "$cdir/fsck.log" | grep -cv '^CORRUPT: labels:' || true)
        if [ "$non_label" -ne 0 ]; then
          reasons+=("fsck-non-label-corruption(${non_label})")
        fi
        ;;
    esac

    npaths=$(wc -l < "$cdir/vm-listing.norm.txt")
    fsck_sum=$(grep '^nxfs fsck:' "$cdir/fsck.log" | tail -n 1 || true)
    outcome="mounted(gen=${fuse_gen},paths=${npaths},free=${vm_bfree},fsck='${fsck_sum}')"
  fi

  if [ "${#reasons[@]}" -ne 0 ]; then
    fail=$((fail + 1))
    echo "FAIL ${cid} [${ccat}]: ${reasons[*]} | ${cdesc}"
  else
    pass=$((pass + 1))
    echo "PASS ${cid} [${ccat}]: ${outcome}"
  fi
done 3< "$w/plan.tsv"

elapsed=$(( $(date +%s) - start_ts ))
ran=$((pass + fail))
echo "=== Unclean / interrupted-commit mount parity: ${pass}/${total} passed, ${fail} failed (${elapsed}s) ==="
if [ "$total" -eq 0 ] || [ "$ran" -ne "$total" ]; then
  echo "FAIL ran ${ran} of ${total} planned cases"
  exit 1
fi
[ "$fail" -eq 0 ]
