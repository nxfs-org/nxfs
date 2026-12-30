#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# Memory-pressure, allocation-context (GFP_NOFS), and OOM handling test suite
# for nxfs.ko inside QEMU/KVM. Never loads nxfs.ko on the host and never uses
# sudo.
#
# Usage:
#   KERNEL=/path/to/vmlinuz bash kmod/linux/test/run-mem.sh [WORKDIR]
#
# Optional env vars:
#   NXFS_KO         Path to pre-built nxfs.ko (skips module build if set)
#   NXFS_BIN        Path to pre-built nxfs CLI binary with --features fuse
#   POPULATE_IMG    Path to an existing populate.sh image (e.g. ref.img)
#   MEM             QEMU guest RAM size (default: 160M)
#   STRESS_SECS     Duration of concurrent low-memory stress run (default: 20)
#   REMOUNT_ROUNDS  Mount/read/umount rounds under pressure (default: 6)
#   VM_TIMEOUT      Per-VM timeout in seconds (default: 180)
set -euo pipefail

: "${KERNEL:?set KERNEL to a bzImage of the running kernel}"

here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../../.." && pwd)
w=$(realpath -m "${1:-$repo/target/kmod-mem-test}")
mem_size=${MEM:-160M}
stress_secs=${STRESS_SECS:-20}
remount_rounds=${REMOUNT_ROUNDS:-6}
vm_timeout=${VM_TIMEOUT:-180}
start_ts=$(date +%s)

mkdir -p "$w/images" "$w/cases" "$w/mnt"
cd "$w"

fuse_pid=""

cleanup() {
  if mountpoint -q "$w/mnt"; then
    fusermount3 -u "$w/mnt" 2>/dev/null || fusermount3 -u -z "$w/mnt" 2>/dev/null || true
  fi
  if [ -n "${fuse_pid:-}" ]; then
    wait "$fuse_pid" 2>/dev/null || true
    fuse_pid=""
  fi
}
trap cleanup EXIT
cleanup

fuse_mount() {
  local img=$1 log=$2 mode=${3:-rw}
  local extra=()
  if [ "$mode" = "ro" ]; then
    extra=(--read-only)
  fi
  fuse_pid=""
  "$nxfs" mount "$img" "$w/mnt" "${extra[@]}" > "$log" 2>&1 < /dev/null &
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

fuse_umount() {
  if mountpoint -q "$w/mnt"; then
    fusermount3 -u "$w/mnt" < /dev/null
  fi
  if [ -n "${fuse_pid:-}" ]; then
    wait "$fuse_pid" 2>/dev/null || true
    fuse_pid=""
  fi
}

check_vm_log() {
  python3 - "$1" <<'PY'
import re
import sys

path = sys.argv[1]
with open(path, "r", errors="replace") as f:
    raw = f.read().replace("\r", "")
lines = raw.splitlines()

fatal_re = re.compile(
    r"Kernel panic|BUG:|Oops|WARNING:|general protection|panicked|"
    r"nxfs: internal error|rcu[_a-z]* detected stalls|rcu.*stall|"
    r"INFO: task .* blocked for more than|soft lockup|hard LOCKUP|"
    r"KASAN:|UBSAN:|possible circular locking|possible recursive locking|"
    r"INCONSISTENT-LOCK-STATE|DEBUG_LOCKS_WARN_ON|bad unlock balance|"
    r"held lock freed|hung_task"
)
nofs_frame_re = re.compile(
    r"\b(?:nxfs_c_alloc|nxfs_k_[a-z_]+|nxfs_read_folio|nxfs_readahead|"
    r"nxfs_get_inode_acl|nxfs_c_read_block|nxfs_c_read_blocks)\b"
)
# "? name" is an address that lay on the stack, perhaps of an earlier call: not
# a caller.
stale_frame_re = re.compile(r"\]\s+\? ")
oom_kill_re = re.compile(r"Out of memory: Killed process \d+ \(([^)]+)\)")
# The hog's own page fault can fail while it is being killed; the kernel
# then dumps that fault's stack. Only the hog's is expected.
alloc_fail_re = re.compile(r"\] (\S+): page allocation failure:")

errors = []
for idx, line in enumerate(lines, 1):
    if fatal_re.search(line):
        errors.append(f"fatal kernel log line {idx}: {line}")

begin_idx = None
end_idx = None
for idx, line in enumerate(lines):
    if line.strip() == "=== DMESG BEGIN":
        begin_idx = idx
    elif line.strip() == "=== DMESG END" and begin_idx is not None:
        end_idx = idx
        break

if begin_idx is None or end_idx is None:
    errors.append("missing === DMESG BEGIN / === DMESG END markers")
    for e in errors[:10]:
        print(e, file=sys.stderr)
    sys.exit(1)

def scan_section(label, sec_lines):
    in_oom_header = False
    in_oom_trace = False
    oom_events = 0
    for idx, line in enumerate(sec_lines, 1):
        af = alloc_fail_re.search(line)
        if "invoked oom-killer:" in line or (af and af.group(1) == "nxfs-memhog"):
            in_oom_header = True
            in_oom_trace = False
            oom_events += 1
            continue
        if in_oom_header:
            if "Call Trace:" in line:
                in_oom_trace = True
                continue
            if "</TASK>" in line or "Mem-Info:" in line or "Out of memory:" in line:
                in_oom_header = False
                in_oom_trace = False
            elif (
                in_oom_trace
                and nofs_frame_re.search(line)
                and not stale_frame_re.search(line)
            ):
                errors.append(
                    f"{label} line {idx}: oom-killer invoked inside NXFS NOFS path: {line}"
                )
        else:
            if "Call Trace:" in line:
                errors.append(f"{label} line {idx}: unexpected Call Trace: {line}")
        m = oom_kill_re.search(line)
        if m and m.group(1) != "nxfs-memhog":
            errors.append(
                f"{label} line {idx}: OOM killed non-hog process ({m.group(1)}): {line}"
            )
    return oom_events

scan_section("console", lines[:begin_idx])
scan_section("dmesg", lines[begin_idx + 1 : end_idx])

if errors:
    for e in errors[:12]:
        print(e, file=sys.stderr)
    sys.exit(1)
sys.exit(0)
PY
}

# 1. Build nxfs.ko (unless supplied), nxfs CLI, and static VM stress helper.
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

"${CC:-gcc}" -O2 -Wall -Wextra -Werror -static \
  "$here/vm-mem-stress.c" -o "$w/vm-mem-stress"
"$w/vm-mem-stress" self-test > /dev/null

# 2. Run host Rust core OOM fault-injection unit tests (exercises every
#    allocation site in every nxfs_k_* call, verifying -ENOMEM and 0 leaks).
if ! cargo test --manifest-path "$repo/kmod/linux/core/Cargo.toml" \
    --target-dir "$w/target-core" --release -- oom_ > "$w/core-oom.log" 2>&1; then
  tail -40 "$w/core-oom.log"
  echo "FAIL core OOM fault-injection unit tests"
  exit 1
fi
core_passed=$(grep -oE '[0-9]+ passed' "$w/core-oom.log" | tail -n 1 | awk '{print $1}' || true)
if [ "${core_passed:-0}" -lt 2 ]; then
  tail -30 "$w/core-oom.log"
  echo "FAIL expected >= 2 core OOM unit tests to pass, got ${core_passed:-0}"
  exit 1
fi
echo "PASS host nxfs-kmod-core OOM fault-injection unit tests ($core_passed passed)"

# 3. Prepare populate.img and large.img, then build FUSE checksum references.
if [ -n "${POPULATE_IMG:-}" ] && [ -f "$POPULATE_IMG" ]; then
  pop_img=$(realpath "$POPULATE_IMG")
else
  pop_img="$w/images/populate.img"
  rm -f "$pop_img"
  "$nxfs" mkfs "$pop_img" 131072 --lz4 > /dev/null
  fuse_mount "$pop_img" "$w/fuse-populate.log" rw \
    || { tail -20 "$w/fuse-populate.log"; echo "FAIL FUSE mount for populate.sh"; exit 1; }
  "$here/populate.sh" "$w/mnt" "$repo"
  sync
  fuse_umount
  "$nxfs" fsck "$pop_img" > "$w/fsck-populate.log" 2>&1 \
    || { tail -20 "$w/fsck-populate.log"; echo "FAIL fsck populate.img"; exit 1; }
fi

large_img="$w/images/large.img"
rm -f "$large_img"
"$nxfs" mkfs "$large_img" 32768 --lz4 > /dev/null
fuse_mount "$large_img" "$w/fuse-large-pop.log" rw \
  || { tail -20 "$w/fuse-large-pop.log"; echo "FAIL FUSE mount for large.img"; exit 1; }
mkdir -p "$w/mnt/big" "$w/mnt/small/nested/deep" "$w/mnt/links"
dd if=/dev/urandom of="$w/mnt/big/rand_a.bin" bs=1M count=20 status=none
dd if=/dev/urandom of="$w/mnt/big/rand_b.bin" bs=1M count=20 status=none
{ yes 'nxfs memory pressure large sequential payload 0123456789abcdef' || true; } \
  | head -c 25165824 > "$w/mnt/big/seq_24m.bin"
printf 'sparse-head-marker\n' > "$w/mnt/big/sparse_48m.bin"
printf 'sparse-mid-marker\n' | dd of="$w/mnt/big/sparse_48m.bin" bs=1 seek=16777216 conv=notrunc status=none
printf 'sparse-tail-marker\n' | dd of="$w/mnt/big/sparse_48m.bin" bs=1 seek=50331600 conv=notrunc status=none
for i in $(seq -w 1 200); do
  printf 'small-file-%s-payload\n' "$i" > "$w/mnt/small/f$i"
done
printf 'deep-file-content\n' > "$w/mnt/small/nested/deep/leaf"
ln -s ../big/rand_a.bin "$w/mnt/links/to_rand_a"
ln -s "/$(printf 'd/%.0s' $(seq 1 1400))end" "$w/mnt/links/long_target"
if command -v setfattr >/dev/null 2>&1; then
  setfattr -n user.small -v "inline-xattr-val" "$w/mnt/big/rand_a.bin"
  setfattr -n user.big -v "$(head -c 16384 /dev/zero | tr '\0' 'X')" "$w/mnt/big/rand_a.bin"
  setfattr -n user.tag -v "rand-b-tag" "$w/mnt/big/rand_b.bin"
  setfattr -n user.dir_tag -v "small-dir-tag" "$w/mnt/small"
fi
sync
fuse_umount
"$nxfs" fsck "$large_img" > "$w/fsck-large.log" 2>&1 \
  || { tail -20 "$w/fsck-large.log"; echo "FAIL fsck large.img"; exit 1; }

fuse_mount "$pop_img" "$w/fuse-pop-ref.log" ro \
  || { tail -20 "$w/fuse-pop-ref.log"; echo "FAIL FUSE ro mount populate.img"; exit 1; }
"$w/vm-mem-stress" ref "$w/mnt" > "$w/pop-ref.tsv"
fuse_umount

fuse_mount "$large_img" "$w/fuse-large-ref.log" ro \
  || { tail -20 "$w/fuse-large-ref.log"; echo "FAIL FUSE ro mount large.img"; exit 1; }
"$w/vm-mem-stress" ref "$w/mnt" > "$w/large-ref.tsv"
fuse_umount

pop_entries=$(wc -l < "$w/pop-ref.tsv")
large_entries=$(wc -l < "$w/large-ref.tsv")
if [ "$pop_entries" -lt 3000 ] || [ "$large_entries" -lt 200 ]; then
  echo "FAIL unexpected reference entry counts: pop=$pop_entries large=$large_entries"
  exit 1
fi
echo "FUSE reference manifests built: populate=$pop_entries entries, large=$large_entries entries"

# 4. Build plan.tsv (read from fd 3 so QEMU can never consume the plan stream).
: > "$w/plan.tsv"
printf '01-lowmem-stress\tstress\t%s\tconcurrent readers + drop_caches + memory hog under %s RAM\n' \
  "$mem_size" "$mem_size" >> "$w/plan.tsv"
printf '02-failslab-remount\tfailslab-remount\t%s\toptional failslab injection + remount loop under %s RAM\n' \
  "$mem_size" "$mem_size" >> "$w/plan.tsv"

total=$(wc -l < "$w/plan.tsv")
if [ "$total" -eq 0 ]; then
  echo "FAIL planned 0 cases"
  exit 1
fi

echo "=== Running $total VM memory-pressure cases (MEM=$mem_size, stress=${stress_secs}s, timeout=${vm_timeout}s/vm) ==="

ran=0
pass=0
fail=0
failslab_state="unknown"

while IFS=$'\t' read -r -u 3 cid cmode cmem cdesc; do
  ran=$((ran + 1))
  cdir="$w/cases/$cid"
  mkdir -p "$cdir"
  reasons=()

  pop_sha_before=$(sha256sum "$pop_img" < /dev/null | awk '{print $1}')
  large_sha_before=$(sha256sum "$large_img" < /dev/null | awk '{print $1}')

  cat > "$cdir/mem-case.env" <<EOF
CASE_MODE=$cmode
STRESS_SECS=$stress_secs
REMOUNT_ROUNDS=$remount_rounds
EOF

  EXTRA="$w/vm-mem-stress $w/pop-ref.tsv $w/large-ref.tsv $cdir/mem-case.env" \
    "$here/mkinitrd.sh" "$cdir/initrd.cpio.gz" "$here/vm-mem.sh" "$ko"

  # While a killed hog still gives its memory back, the OOM killer can take the
  # test itself. That says nothing about nxfs: run the case again, twice at most.
  for attempt in 1 2 3; do
    set +e
    MEM="$cmem" RO=on VM_TIMEOUT="$vm_timeout" \
      "$here/runvm.sh" "$cdir/initrd.cpio.gz" "$pop_img" "$large_img" \
      > "$cdir/vm.log" 2>&1 < /dev/null
    vm_rc=$?
    set -e
    grep -a -qE 'Killed process [0-9]+ \((sh|vm-mem-stress)\)' "$cdir/vm.log" || break
    cp "$cdir/vm.log" "$cdir/vm-attempt$attempt.log"
    echo "  [$cid] attempt $attempt: the OOM killer took the test itself"
  done

  if [ "$vm_rc" -eq 124 ]; then
    reasons+=("vm-timeout")
  elif [ "$vm_rc" -ne 0 ]; then
    reasons+=("qemu-exit-$vm_rc")
  fi

  # Cleaned copy once: `tr | grep -q` under pipefail fails on SIGPIPE.
  tr -d '\r' < "$cdir/vm.log" > "$cdir/vm.txt"
  if ! grep -a -q '^=== TEST EXIT 0$' "$cdir/vm.txt"; then
    reasons+=("vm-test-exit-nonzero")
  fi
  if ! grep -a -q '^RMMOD-OK$' "$cdir/vm.txt"; then
    reasons+=("rmmod-failed")
  fi

  if ! check_vm_log "$cdir/vm.log" > "$cdir/dmesg-check.err" 2>&1; then
    reasons+=("kernel-dmesg-error")
  fi

  if [ "$cmode" = "stress" ]; then
    stress_line=$(grep -a '^STRESS-SUMMARY ' "$cdir/vm.txt" | tail -n 1 || true)
    if [ -z "$stress_line" ]; then
      reasons+=("missing-stress-summary")
    else
      echo "  [$cid] $stress_line"
      echo "$stress_line" | grep -q ' corrupt=0 ' || reasons+=("stress-corrupt")
      echo "$stress_line" | grep -q ' unexpected=0$' || reasons+=("stress-unexpected")
    fi
    grep -a -q '^VERIFY-OK mount=/mnt/pop ' "$cdir/vm.txt" || reasons+=("verify-pop-failed")
    grep -a -q '^VERIFY-OK mount=/mnt/large ' "$cdir/vm.txt" || reasons+=("verify-large-failed")
  elif [ "$cmode" = "failslab-remount" ]; then
    fs_line=$(grep -a '^FAILSLAB-STATUS ' "$cdir/vm.txt" | tail -n 1 || true)
    if [ -z "$fs_line" ]; then
      reasons+=("missing-failslab-status")
    else
      echo "  [$cid] $fs_line"
      if echo "$fs_line" | grep -q '^FAILSLAB-STATUS skipped '; then
        failslab_state="skipped"
      elif echo "$fs_line" | grep -q '^FAILSLAB-STATUS ran '; then
        failslab_state="ran"
        echo "$fs_line" | grep -q ' corrupt=0 ' || reasons+=("failslab-corrupt")
        echo "$fs_line" | grep -q ' unexpected=0$' || reasons+=("failslab-unexpected")
      else
        reasons+=("bad-failslab-status")
      fi
    fi
    rm_line=$(grep -a '^REMOUNT-SUMMARY ' "$cdir/vm.txt" | tail -n 1 || true)
    if [ -z "$rm_line" ]; then
      reasons+=("missing-remount-summary")
    else
      echo "  [$cid] $rm_line"
      echo "$rm_line" | grep -q ' corrupt=0 ' || reasons+=("remount-corrupt")
      echo "$rm_line" | grep -q ' unexpected=0$' || reasons+=("remount-unexpected")
    fi
    grep -a -q '^VERIFY-OK mount=/mnt/pop ' "$cdir/vm.txt" || reasons+=("verify-pop-failed")
    grep -a -q '^VERIFY-OK mount=/mnt/large ' "$cdir/vm.txt" || reasons+=("verify-large-failed")
  fi

  pop_sha_after=$(sha256sum "$pop_img" < /dev/null | awk '{print $1}')
  large_sha_after=$(sha256sum "$large_img" < /dev/null | awk '{print $1}')
  if [ "$pop_sha_before" != "$pop_sha_after" ]; then
    reasons+=("populate-img-modified")
  fi
  if [ "$large_sha_before" != "$large_sha_after" ]; then
    reasons+=("large-img-modified")
  fi

  if [ "${#reasons[@]}" -eq 0 ]; then
    pass=$((pass + 1))
    echo "PASS $cid ($cdesc)"
  else
    fail=$((fail + 1))
    echo "FAIL $cid ($cdesc): ${reasons[*]}"
    if [ -s "$cdir/dmesg-check.err" ]; then
      sed 's/^/    /' "$cdir/dmesg-check.err"
    fi
  fi
done 3< "$w/plan.tsv"

if [ "$ran" -ne "$total" ]; then
  echo "FAIL executed $ran/$total planned cases"
  exit 1
fi

elapsed=$(( $(date +%s) - start_ts ))
echo "MEM-PRESSURE-SUMMARY cases=${ran}/${total} pass=${pass} fail=${fail} core_oom=${core_passed} failslab=${failslab_state} mem=${mem_size} elapsed=${elapsed}s"

[ "$fail" -eq 0 ]
