#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# Targeted B-tree metadata-node corruption test for nxfs.ko inside QEMU/KVM.
# Never loads nxfs.ko on the host and never uses sudo.
#
# Usage:
#   KERNEL=/path/to/vmlinuz bash kmod/linux/test/run-btree-corrupt.sh [WORKDIR] [SEED]
#
# Optional env vars:
#   NXFS_KO     Path to pre-built nxfs.ko (skips module build if set)
#   NXFS_BIN    Path to pre-built nxfs CLI binary with --features fuse
#   VM_TIMEOUT  Per-VM timeout in seconds (default: 90)
#   LIMIT       Max number of targeted cases to run (default: 0 = all)
set -euo pipefail

: "${KERNEL:?set KERNEL to a bzImage of the running kernel}"
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../../.." && pwd)
w=$(realpath -m "${1:-$repo/target/kmod-btree-test}")
seed=${2:-1}
vm_timeout=${VM_TIMEOUT:-90}
limit=${LIMIT:-0}
start_ts=$(date +%s)

mkdir -p "$w"
cd "$w"

unmount() {
  if mountpoint -q "$w/mnt"; then
    fusermount3 -u "$w/mnt" || true
  fi
}
trap unmount EXIT
unmount

fuse_mount() {
  "$nxfs" mount "$1" "$w/mnt" > "fuse-$(basename "$1").log" 2>&1 &
  fuse_pid=$!
  for _ in $(seq 1 50); do
    mountpoint -q "$w/mnt" && break
    sleep 0.1
  done
  kill -0 "$fuse_pid" && mountpoint -q "$w/mnt" || { echo "FUSE mount of $1 failed"; exit 1; }
}

fuse_umount() {
  fusermount3 -u "$w/mnt"
  wait "$fuse_pid"
}

crashes() {
  tr -d '\r' < "$1" | grep -cE \
    'Kernel panic|BUG:|Oops|WARNING:|general protection|panicked|rcu[_a-z]* detected stalls|rcu.*stall|INFO: task .* blocked for more than|soft lockup|hard LOCKUP|Call Trace:|KASAN:|UBSAN:' \
    || true
}

# 1. Build nxfs.ko (unless caller supplied NXFS_KO), nxfs CLI, and static VM walker.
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
  cargo build -q --release --features fuse --bin nxfs --manifest-path "$repo/Cargo.toml" --target-dir "$w/target"
  nxfs="$w/target/release/nxfs"
fi

"${CC:-gcc}" -O2 -Wall -Wextra -Werror -static "$here/vm-walk-check.c" -o "$w/vm-walk-check"
python3 "$here/corrupt.py" self-test

# 2. Build deterministic image whose fs tree has level >= 2 (root, internal, leaf)
#    and whose root tree has level >= 1 (internal root + mount-critical leaf).
rm -f btree.img
"$nxfs" mkfs btree.img 16384 --lz4 > /dev/null
mkdir -p "$w/mnt"
fuse_mount btree.img

python3 - "$w/mnt" "$seed" <<'PY'
import os, random, sys

root = sys.argv[1]
rng = random.Random(int(sys.argv[2]))

def rand_bytes(n):
    if hasattr(rng, "randbytes"):
        return rng.randbytes(n)
    return bytes(rng.getrandbits(8) for _ in range(n))

os.makedirs(os.path.join(root, "d1"), exist_ok=True)
os.makedirs(os.path.join(root, "d2", "sub"), exist_ok=True)
os.makedirs(os.path.join(root, "d2", "deep", "a", "b", "c", "d"), exist_ok=True)
os.makedirs(os.path.join(root, "d2", "links"), exist_ok=True)

# 1,200 files ensure >97 leaves in the subvolume B-tree -> level 2 (root, internal, leaf).
for i in range(1, 1201):
    p = os.path.join(root, "d1", f"f{i:04d}")
    with open(p, "wb") as f:
        if i % 10 == 0:
            f.write(rand_bytes(5000))
        else:
            f.write(f"file-{i:04d}-".encode() + b"x" * (30 + (i % 120)))

with open(os.path.join(root, "d2", "sub", "comp"), "wb") as f:
    f.write(b"compressible line for lz4 0123456789\n" * 7000)

with open(os.path.join(root, "d2", "multi"), "wb") as f:
    f.write(rand_bytes(512 * 1024))

with open(os.path.join(root, "d2", "sparse"), "wb") as f:
    f.write(b"head")
    f.seek(1024 * 1024 - 4)
    f.write(b"tail")

with open(os.path.join(root, "d2", "deep", "a", "b", "c", "d", "leaf"), "wb") as f:
    f.write(b"deep-leaf\n")

os.symlink("../../d1/f0001", os.path.join(root, "d2", "links", "short"))
os.symlink("dangling-nowhere", os.path.join(root, "d2", "links", "dangling"))
os.symlink("/" + "p/" * 500 + "end", os.path.join(root, "d2", "links", "long"))
os.link(os.path.join(root, "d1", "f0001"), os.path.join(root, "d2", "links", "hard1"))
os.mkfifo(os.path.join(root, "d2", "links", "fifo"))
PY

sync
fuse_umount

# 30 snapshots with ~113-byte names split the root tree to level >= 1 (root + leaves).
pad=$(printf 's%.0s' $(seq 1 105))
for i in $(seq -w 1 30); do
  "$nxfs" snapshot btree.img "snap-${i}-${pad}" --read-only > /dev/null
done

"$nxfs" fsck btree.img > /dev/null
python3 "$here/corrupt.py" list btree.img > nodes.txt
python3 "$here/corrupt.py" list btree.img --json > nodes.json

python3 - nodes.json <<'PY'
import json, sys
from collections import Counter

inv = json.load(open(sys.argv[1]))
counts = Counter((n["tree_name"], n["role"], n["level"]) for n in inv["nodes"])
for (tree, role, lvl), cnt in sorted(counts.items()):
    if tree in ("root", "fs"):
        print(f"NODE-INVENTORY tree={tree:<4} role={role:<8} level={lvl} count={cnt}")

fs_roles = {n["role"] for n in inv["nodes"] if n["tree_name"] == "fs"}
root_roles = {n["role"] for n in inv["nodes"] if n["tree_name"] == "root"}
root_crit_leaves = [
    n for n in inv["nodes"]
    if n["tree_name"] == "root" and n["role"] == "leaf" and n["mount_critical"]
]
assert {"root", "internal", "leaf"} <= fs_roles, f"fs tree missing roles: {fs_roles}"
assert {"root", "leaf"} <= root_roles, f"root tree missing roles: {root_roles}"
assert root_crit_leaves, "root tree has no mount-critical leaf"
PY

# 3. Build initrd once and verify clean baseline mount/walk/umount/rmmod.
EXTRA="$w/vm-walk-check" "$here/mkinitrd.sh" btree.cpio.gz "$here/vm-btree.sh" "$ko"

RO=on VM_TIMEOUT="$vm_timeout" "$here/runvm.sh" btree.cpio.gz btree.img > baseline.log 2>&1
tr -d '\r' < baseline.log > baseline.clean.log
if [ "$(crashes baseline.clean.log)" != 0 ] \
   || ! grep -q 'MOUNT-OK' baseline.clean.log \
   || ! grep -q 'UMOUNT-OK' baseline.clean.log \
   || ! grep -q 'RMMOD-OK' baseline.clean.log \
   || ! grep -q 'WALK-SUMMARY .*errors=0 unexpected=0' baseline.clean.log; then
  echo "FAIL baseline clean image"
  tail -40 baseline.clean.log
  exit 1
fi
echo "PASS baseline: $(sed -n 's/.*WALK-SUMMARY //p' baseline.clean.log | tail -1)"

# 4. Generate deterministic targeted corruption plan and execute inside QEMU.
python3 "$here/corrupt.py" plan btree.img --seed "$seed" --json > plan.json
python3 - plan.json "$limit" > plan.tsv <<'PY'
import json, sys

cases = json.load(open(sys.argv[1]))
lim = int(sys.argv[2])
if lim > 0:
    cases = cases[:lim]
for c in cases:
    print(
        "\t".join(
            [
                c["id"],
                str(c["seed"]),
                c["tree"],
                c["role"],
                str(c["block"]),
                str(c["level"]),
                c["damage"],
                "1" if c["root_ino_leaf"] else "0",
                "1" if c["no_fallback"] else "0",
                c["expect"],
            ]
        )
    )
PY

total=$(wc -l < plan.tsv)
echo "=== Running $total targeted B-tree corruption cases (seed=$seed, timeout=${vm_timeout}s/vm) ==="

pass=0
fail=0
while IFS=$'\t' read -r cid cseed ctree crole cblock clevel cdmg crootino cnofb cexpect; do
  tgt_args=(target btree.img case.img --tree "$ctree" --role "$crole" --damage "$cdmg" --seed "$cseed" --block "$cblock")
  [ "$crootino" = "1" ] && tgt_args+=(--root-ino-leaf)
  [ "$cnofb" = "1" ] && tgt_args+=(--no-fallback)
  mut_info=$(python3 "$here/corrupt.py" "${tgt_args[@]}" < /dev/null)

  set +e
  # stdin from /dev/null: QEMU would otherwise read the rest of plan.tsv.
  RO=on VM_TIMEOUT="$vm_timeout" "$here/runvm.sh" btree.cpio.gz case.img > case.log 2>&1 < /dev/null
  vm_rc=$?
  set -e
  tr -d '\r' < case.log > case.clean.log

  reasons=()
  [ "$vm_rc" = 124 ] && reasons+=("vm-timeout(${vm_timeout}s)")
  ncrash=$(crashes case.clean.log)
  [ "$ncrash" != 0 ] && reasons+=("kernel-crash(${ncrash})")
  grep -q 'INSMOD-FAIL' case.clean.log && reasons+=("insmod-fail")
  grep -q 'RMMOD-OK' case.clean.log || reasons+=("no-rmmod-ok")
  grep -q 'BAD-ERRNO ' case.clean.log && reasons+=("bad-errno")
  grep -q 'UMOUNT-FAIL ' case.clean.log && reasons+=("umount-fail")

  outcome="unknown"
  if grep -q 'MOUNT-FAIL ' case.clean.log; then
    mfail_line=$(sed -n 's/.*\(MOUNT-FAIL .*\)/\1/p' case.clean.log | tail -1)
    outcome="$mfail_line"
    grep -q 'MOUNT-FAIL .*allowed=yes' case.clean.log || reasons+=("mount-disallowed-errno")
    [ "$cexpect" = "fallback_ok" ] && reasons+=("expected-fallback-mount-ok")
  elif grep -q 'MOUNT-OK' case.clean.log; then
    grep -q 'UMOUNT-OK' case.clean.log || reasons+=("no-umount-ok")
    summary=$(sed -n 's/.*WALK-SUMMARY //p' case.clean.log | tail -1)
    if [ -z "$summary" ]; then
      reasons+=("no-walk-summary")
      outcome="mounted(no-summary)"
    else
      errs=$(echo "$summary" | sed -n 's/.*errors=\([0-9]*\).*/\1/p')
      unexp=$(echo "$summary" | sed -n 's/.*unexpected=\([0-9]*\).*/\1/p')
      vis=$(echo "$summary" | sed -n 's/.*visited=\([0-9]*\).*/\1/p')
      euc=$(echo "$summary" | sed -n 's/.*euclean=\([0-9]*\).*/\1/p')
      eio=$(echo "$summary" | sed -n 's/.*eio=\([0-9]*\).*/\1/p')
      outcome="mounted(visited=${vis:-?},errors=${errs:-?},euclean=${euc:-?},eio=${eio:-?})"
      [ "${unexp:-1}" != 0 ] && reasons+=("unexpected-errno(${unexp:-?})")
      if [ "$cexpect" = "mount_fail" ]; then
        reasons+=("expected-mount-fail")
      elif [ "$cexpect" = "walk_err" ] && [ "${errs:-0}" = 0 ]; then
        reasons+=("expected-walk-error-got-0")
      elif [ "$cexpect" = "walk_err" ]; then
        # A pointer to a good node of another place: that node is named. What only a
        # wrong pointer or item says, with a right checksum, has no bad block.
        case $cdmg in
          child_misdirected) named='[0-9]*' ;;
          child_self_loop | child_block_oob | leaf_value) named='' ;;
          *) named=$cblock ;;
        esac
        [ -z "$named" ] || grep -q "): block $named, a node of tree" case.clean.log ||
          reasons+=("the-kernel-log-does-not-name-the-block")
      elif [ "$cexpect" = "fallback_ok" ] && [ "${errs:-1}" != 0 ]; then
        reasons+=("expected-fallback-0-errors-got-${errs:-?}")
      fi
    fi
  else
    reasons+=("missing-mount-status")
  fi

  if [ "${#reasons[@]}" != 0 ]; then
    fail=$((fail + 1))
    cp case.clean.log "fail-${cid}.log"
    cp case.img "fail-${cid}.img"
    echo "FAIL ${cid}: ${reasons[*]} | ${mut_info}"
  else
    pass=$((pass + 1))
    echo "PASS ${cid}: ${outcome} (blk=${cblock} lvl=${clevel})"
  fi
done < plan.tsv

elapsed=$(( $(date +%s) - start_ts ))
echo "=== Targeted B-tree corruption: ${pass}/${total} passed, ${fail} failed (${elapsed}s) ==="
if [ $((pass + fail)) != "$total" ]; then
  echo "FAIL ran $((pass + fail)) of $total planned cases"
  exit 1
fi
[ "$fail" = 0 ]
