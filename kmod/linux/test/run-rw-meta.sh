#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# Read-write metadata VM test suite for nxfs.ko inside QEMU/KVM.
# Covers:
#   - Full metadata workload parity against FUSE (identical listing + fsck clean)
#   - Bare-mount RO, explicit RW mount options (commit=N, discard,
#     sync), -EOPNOTSUPP data-write refusals, privileged mknod/chown/S_ISGID,
#     RENAME_WHITEOUT, O_TMPFILE, open-unlinked across close, FIFREEZE/FITHAW,
#     remount ro <-> rw, clean umount & rmmod
#   - Open-unlinked file + directory and an unnamed file across hard QEMU reset
#     (orphans reclaimed on next RW mount, fsck clean with 0 pending)
#   - overlayfs with all its layers on the volume: the same changes there and in
#     an ordinary directory give the same tree
#   - Jepsen-style metadata fuzzing + fsync checkpoints across random hard QEMU
#     resets (fsck clean + every fsynced change verified present)
#   - Write and flush error injection (fail_write_after / fail_flush_after):
#     forced read-only, sticky -EIO on fsync/syncfs, reads continue, no oops
#
# Never loads nxfs.ko on the host and never uses sudo.
#
# Usage:
#   KERNEL=/path/to/vmlinuz bash kmod/linux/test/run-rw-meta.sh [WORKDIR]
#
# Optional env vars:
#   NXFS_KO      Path to pre-built nxfs.ko (skips module build if set)
#   NXFS_BIN     Path to pre-built nxfs CLI binary with --features fuse
#   VM_TIMEOUT   Per-VM timeout in seconds (default: 120)
#   FUZZ_ROUNDS  Number of QEMU hard-reset fuzz rounds (default: 3)
#   FUZZ_SEED    Base PRNG seed for fuzz rounds (default: 1)
set -euo pipefail

: "${KERNEL:?set KERNEL to a bzImage of the running kernel}"
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../../.." && pwd)
w=$(realpath -m "${1:-$repo/target/kmod-rw-meta-test}")
vm_timeout=${VM_TIMEOUT:-120}
fuzz_rounds=${FUZZ_ROUNDS:-3}
fuzz_seed=${FUZZ_SEED:-1}
host_uid=$(id -u)
host_gid=$(id -g)
start_ts=$(date +%s)

mkdir -p "$w/images" "$w/cases" "$w/mnt"
cd "$w"

fuse_pid=""
qemu_pid=""

cleanup() {
  if [ -n "${qemu_pid:-}" ]; then
    kill -9 "$qemu_pid" 2>/dev/null || true
    wait "$qemu_pid" 2>/dev/null || true
    qemu_pid=""
  fi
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
  local img=$1 log=$2
  fuse_pid=""
  "$nxfs" mount "$img" "$w/mnt" > "$log" 2>&1 < /dev/null &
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

crashes() {
  tr -d '\r' < "$1" | grep -cE \
    'Kernel panic|BUG:|Oops|WARNING:|general protection|panicked|nxfs: internal error|rcu[_a-z]* detected stalls|rcu.*stall|INFO: task .* blocked for more than|soft lockup|hard LOCKUP|Call Trace:|KASAN:|UBSAN:|possible circular locking|possible recursive locking|INCONSISTENT-LOCK-STATE|DEBUG_LOCKS_WARN_ON|bad unlock balance|held lock freed|hung_task' \
    || true
}

build_case_initrd() {
  local cdir=$1 env_file=$2 initrd=$3
  EXTRA="$w/vm-rw-meta $here/listing.sh $env_file" \
    "$here/mkinitrd.sh" "$initrd" "$w/vm-rw-meta-guest.sh" "$ko" < /dev/null
}

# For a VM that is reset: warnings go to the console (loglevel 5), because it
# never gets to print them at the end (mkinitrd.sh).
start_qemu_bg() {
  local initrd=$1 img=$2 log=$3
  qemu-system-x86_64 -enable-kvm -m "${MEM:-1024}" -smp 2 -nographic -no-reboot \
    -kernel "$KERNEL" -initrd "$initrd" \
    -drive "file=$img,format=raw,if=virtio,readonly=off,werror=report,rerror=report" \
    -append "console=ttyS0 panic=-1 oops=panic loglevel=5" \
    > "$log" 2>&1 < /dev/null &
  qemu_pid=$!
}

kill_qemu_bg() {
  if [ -n "${qemu_pid:-}" ]; then
    kill -9 "$qemu_pid" 2>/dev/null || true
    wait "$qemu_pid" 2>/dev/null || true
    qemu_pid=""
  fi
}

# 1. Build nxfs.ko (unless supplied), nxfs CLI, and static VM helper.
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

"${CC:-gcc}" -O2 -Wall -Wextra -Werror -Wno-error=format-truncation -Wno-error=unused-result -static \
  "$here/vm-rw-meta.c" -o "$w/vm-rw-meta"

# 2. Write guest driver script (copied as /test.sh into each case's initrd).
cat > "$w/vm-rw-meta-guest.sh" <<'EOF'
#!/bin/busybox sh
set -u
CASE_MODE=""
HOST_UID=0
HOST_GID=0
SEED=1
MAX_SEQ=0
ABORT_MODE=write
if [ -f /case.env ]; then
  . /case.env
fi

insmod /nxfs.ko
rc=$?
if [ "$rc" -ne 0 ]; then
  echo "INSMOD-FAIL rc=$rc"
  exit 1
fi
mkdir -p /mnt/n
fail=0

case "$CASE_MODE" in
  parity)
    if ! /vm-rw-meta mount-rw /dev/vda /mnt/n "commit=2,discard"; then
      echo "MOUNT-RW-FAIL"
      fail=1
    else
      grep ' /mnt/n ' /proc/mounts | sed 's/^/VM-MOUNT /'
      if ! /vm-rw-meta workload /mnt/n "$HOST_UID" "$HOST_GID"; then
        echo "WORKLOAD-FAIL"
        fail=1
      fi
      echo "=== LISTING BEGIN"
      /listing.sh /mnt/n
      lrc=$?
      echo "=== LISTING END"
      echo "LISTING-EXIT $lrc"
      if [ "$lrc" -ne 0 ]; then
        fail=1
      fi
      if umount /mnt/n; then
        echo "UMOUNT-OK"
      else
        echo "UMOUNT-FAIL"
        fail=1
      fi
    fi
    ;;

  priv)
    if ! /vm-rw-meta mount-bare /dev/vda /mnt/n; then
      echo "BARE-MOUNT-FAIL"
      fail=1
    else
      grep ' /mnt/n ' /proc/mounts | sed 's/^/BARE-MOUNT /'
      if mkdir /mnt/n/bare; then
        echo "BARE-MKDIR-OK"
      else
        fail=1
      fi
      umount /mnt/n || { echo "BARE-UMOUNT-FAIL"; fail=1; }
    fi

    if [ "$fail" -eq 0 ]; then
      if ! /vm-rw-meta mount-rw /dev/vda /mnt/n "commit=1"; then
        echo "MOUNT-RW-FAIL"
        fail=1
      else
        grep ' /mnt/n ' /proc/mounts | sed 's/^/RW-MOUNT /'
        if ! /vm-rw-meta priv /mnt/n; then
          echo "PRIV-FAIL"
          fail=1
        fi
        if [ "$fail" -eq 0 ]; then
          if mount -o remount,ro /mnt/n; then
            grep ' /mnt/n ' /proc/mounts | sed 's/^/REMOUNT-RO /'
            if mkdir /mnt/n/ro_after_remount 2>/dev/null; then
              echo "REMOUNT-RO-MKDIR-OK"
              fail=1
            else
              echo "REMOUNT-RO-MKDIR-REFUSED"
            fi
            if ls /mnt/n/after_thaw > /dev/null 2>&1; then
              echo "REMOUNT-RO-READ-OK"
            else
              echo "REMOUNT-RO-READ-FAIL"
              fail=1
            fi
          else
            echo "REMOUNT-RO-FAIL"
            fail=1
          fi
        fi
        if [ "$fail" -eq 0 ]; then
          if mount -o remount,rw,sync /mnt/n; then
            grep ' /mnt/n ' /proc/mounts | sed 's/^/REMOUNT-RW /'
            if mkdir /mnt/n/after_remount_rw; then
              echo "REMOUNT-RW-MKDIR-OK"
            else
              echo "REMOUNT-RW-MKDIR-FAIL"
              fail=1
            fi
          else
            echo "REMOUNT-RW-FAIL"
            fail=1
          fi
        fi
        if umount /mnt/n; then
          echo "UMOUNT-OK"
        else
          echo "UMOUNT-FAIL"
          fail=1
        fi
      fi
    fi
    ;;

  orphan-crash)
    if ! /vm-rw-meta mount-rw /dev/vda /mnt/n "commit=60"; then
      echo "MOUNT-RW-FAIL"
      exit 1
    fi
    /vm-rw-meta orphan-crash /mnt/n
    exit $?
    ;;

  orphan-recover)
    if ! /vm-rw-meta mount-rw /dev/vda /mnt/n "commit=1"; then
      echo "MOUNT-RW-FAIL"
      fail=1
    else
      sleep 2
      sync
      if umount /mnt/n; then
        echo "UMOUNT-OK"
      else
        echo "UMOUNT-FAIL"
        fail=1
      fi
    fi
    ;;

  fuzz)
    if ! /vm-rw-meta mount-rw /dev/vda /mnt/n "commit=1"; then
      echo "MOUNT-RW-FAIL"
      exit 1
    fi
    /vm-rw-meta fuzz /mnt/n "$SEED"
    exit $?
    ;;

  verify-fuzz)
    if ! /vm-rw-meta mount-rw /dev/vda /mnt/n "commit=1"; then
      echo "MOUNT-RW-FAIL"
      fail=1
    else
      if ! /vm-rw-meta verify-fuzz /mnt/n "$MAX_SEQ"; then
        echo "VERIFY-FUZZ-FAIL"
        fail=1
      fi
      if umount /mnt/n; then
        echo "UMOUNT-OK"
      else
        echo "UMOUNT-FAIL"
        fail=1
      fi
    fi
    ;;

  abort)
    if ! /vm-rw-meta mount-rw /dev/vda /mnt/n "commit=60"; then
      echo "MOUNT-RW-FAIL"
      fail=1
    else
      if ! /vm-rw-meta abort-test /mnt/n "$ABORT_MODE"; then
        echo "ABORT-TEST-FAIL"
        fail=1
      fi
      grep ' /mnt/n ' /proc/mounts | sed 's/^/ABORT-MOUNT /'
      if umount /mnt/n; then
        echo "UMOUNT-OK"
      else
        echo "UMOUNT-FAIL"
        fail=1
      fi
    fi
    ;;

  overlay)
    [ -s /overlay.ko ] && insmod /overlay.ko
    if ! grep -qw overlay /proc/filesystems; then
      echo "OVERLAY-NONE"
    elif ! /vm-rw-meta mount-rw /dev/vda /mnt/n "commit=1"; then
      echo "MOUNT-RW-FAIL"
      fail=1
    else
      if /vm-overlay.sh /mnt/n; then echo "OVERLAY-OK"; else fail=1; fi
      dmesg | grep overlayfs | sed 's/^/OVERLAY-KERNEL /'
      umount /mnt/n && echo "UMOUNT-OK" || fail=1
    fi
    ;;

  *)
    echo "UNKNOWN-MODE $CASE_MODE"
    fail=1
    ;;
esac

if rmmod nxfs; then
  echo "RMMOD-OK"
else
  echo "RMMOD-FAIL"
  fail=1
fi
exit "$fail"
EOF

# 3. Build explicit test plan (read via fd 3 so no subprocess consumes it).
: > "$w/plan.tsv"
printf "01-parity-workload\tparity\t-\tFUSE vs nxfs.ko metadata workload parity + fsck\n" >> "$w/plan.tsv"
printf "02-priv-remount-freeze\tpriv\t-\tbare-RO, options, refusals, priv ops, open-unlinked, freeze, remount\n" >> "$w/plan.tsv"
printf "03-open-unlinked-reset\torphan-reset\t-\topen-unlinked file+dir across QEMU reset + orphan reclaim\n" >> "$w/plan.tsv"
for r in $(seq 1 "$fuzz_rounds"); do
  num=$((3 + r))
  seed_r=$((fuzz_seed * 100 + r))
  printf "%02d-qemu-reset-fuzz-%d\tfuzz-reset\t%d\tmetadata fuzz + fsync across QEMU reset (seed=%d)\n" \
    "$num" "$r" "$seed_r" "$seed_r" >> "$w/plan.tsv"
done
num_aw=$((4 + fuzz_rounds))
num_af=$((5 + fuzz_rounds))
printf "%02d-abort-write\tabort\twrite\tinjected write -EIO -> forced RO + sticky EIO + readable\n" \
  "$num_aw" >> "$w/plan.tsv"
printf "%02d-overlay\toverlay\t-\toverlayfs on nxfs.ko: the same tree as an ordinary directory\n" \
  "$((6 + fuzz_rounds))" >> "$w/plan.tsv"
printf "%02d-abort-flush\tabort\tflush\tinjected flush -EIO -> forced RO + sticky EIO + readable\n" \
  "$num_af" >> "$w/plan.tsv"

total=$(wc -l < "$w/plan.tsv")
if [ "$total" -eq 0 ]; then
  echo "FAIL planned 0 cases"
  exit 1
fi

echo "=== Running $total RW metadata VM test cases (fuzz_rounds=$fuzz_rounds, timeout=${vm_timeout}s/vm) ==="

pass=0
fail=0

while IFS=$'\t' read -r -u 3 cid ckind carg cdesc; do
  cdir="$w/cases/$cid"
  mkdir -p "$cdir"
  reasons=()
  detail=""

  case "$ckind" in
    parity)
      base_img="$cdir/base.img"
      fuse_img="$cdir/fuse.img"
      kmod_img="$cdir/kmod.img"
      rm -f "$base_img" "$fuse_img" "$kmod_img"
      "$nxfs" mkfs "$base_img" 16384 --lz4 > /dev/null < /dev/null
      cp "$base_img" "$fuse_img"
      cp "$base_img" "$kmod_img"

      # A. Host FUSE run.
      if fuse_mount "$fuse_img" "$cdir/fuse.log"; then
        if ! "$w/vm-rw-meta" workload "$w/mnt" > "$cdir/fuse-workload.log" 2>&1 < /dev/null; then
          reasons+=("fuse-workload-fail")
        fi
        sync
        "$here/listing.sh" "$w/mnt" < /dev/null | LC_ALL=C sort > "$cdir/fuse-listing.raw.txt"
        fuse_umount
      else
        reasons+=("fuse-mount-fail")
      fi

      if ! "$nxfs" fsck "$fuse_img" > "$cdir/fsck-fuse.log" 2>&1 < /dev/null \
         || ! grep -q '0 corruption finding(s), 0 leak(s), 0 pending' "$cdir/fsck-fuse.log"; then
        reasons+=("fsck-fuse-not-clean")
      fi

      # B. QEMU nxfs.ko run.
      cat > "$cdir/case.env" <<ENV
CASE_MODE=parity
HOST_UID=$host_uid
HOST_GID=$host_gid
ENV
      build_case_initrd "$cdir" "$cdir/case.env" "$cdir/initrd.cpio.gz"
      set +e
      RO=off VM_TIMEOUT="$vm_timeout" "$here/runvm.sh" "$cdir/initrd.cpio.gz" "$kmod_img" \
        > "$cdir/vm.log" 2>&1 < /dev/null
      vm_rc=$?
      set -e
      tr -d '\r' < "$cdir/vm.log" > "$cdir/vm.clean.log"

      [ "$vm_rc" -eq 124 ] && reasons+=("vm-timeout(${vm_timeout}s)")
      ncrash=$(crashes "$cdir/vm.clean.log")
      [ "$ncrash" != 0 ] && reasons+=("kernel-crash(${ncrash})")
      grep -q '^WORKLOAD-OK$' "$cdir/vm.clean.log" || reasons+=("vm-workload-fail")
      grep -q '^LISTING-EXIT 0$' "$cdir/vm.clean.log" || reasons+=("vm-listing-nonzero")
      grep -q '^UMOUNT-OK$' "$cdir/vm.clean.log" || reasons+=("no-umount-ok")
      grep -q '^RMMOD-OK$' "$cdir/vm.clean.log" || reasons+=("no-rmmod-ok")
      grep -q '^VM-MOUNT .* nxfs rw,' "$cdir/vm.clean.log" || reasons+=("mount-not-rw")
      grep -q '^VM-MOUNT .*commit=2' "$cdir/vm.clean.log" || reasons+=("missing-commit=2")
      grep -q '^VM-MOUNT .*discard' "$cdir/vm.clean.log" || reasons+=("missing-discard")

      sed -n '/^=== LISTING BEGIN$/,/^=== LISTING END$/p' "$cdir/vm.clean.log" \
        | sed '1d;$d' | LC_ALL=C sort > "$cdir/vm-listing.raw.txt"
      if [ -f "$cdir/fuse-listing.raw.txt" ]; then
        if ! diff -u <(grep -v '^\.|' "$cdir/fuse-listing.raw.txt") \
                     <(grep -v '^\.|' "$cdir/vm-listing.raw.txt") > "$cdir/listing.diff"; then
          reasons+=("listing-diff($(wc -l < "$cdir/listing.diff")L)")
        fi
      fi

      if ! "$nxfs" fsck "$kmod_img" > "$cdir/fsck-kmod.log" 2>&1 < /dev/null \
         || ! grep -q '0 corruption finding(s), 0 leak(s), 0 pending' "$cdir/fsck-kmod.log"; then
        reasons+=("fsck-kmod-not-clean")
      fi
      npaths=$(wc -l < "$cdir/vm-listing.raw.txt")
      detail="paths=${npaths},listing-match,fsck=clean"
      ;;

    priv)
      img="$cdir/priv.img"
      rm -f "$img"
      "$nxfs" mkfs "$img" 16384 --lz4 > /dev/null < /dev/null
      cat > "$cdir/case.env" <<'ENV'
CASE_MODE=priv
ENV
      build_case_initrd "$cdir" "$cdir/case.env" "$cdir/initrd.cpio.gz"
      set +e
      RO=off VM_TIMEOUT="$vm_timeout" "$here/runvm.sh" "$cdir/initrd.cpio.gz" "$img" \
        > "$cdir/vm.log" 2>&1 < /dev/null
      vm_rc=$?
      set -e
      tr -d '\r' < "$cdir/vm.log" > "$cdir/vm.clean.log"

      [ "$vm_rc" -eq 124 ] && reasons+=("vm-timeout(${vm_timeout}s)")
      ncrash=$(crashes "$cdir/vm.clean.log")
      [ "$ncrash" != 0 ] && reasons+=("kernel-crash(${ncrash})")
      grep -q '^BARE-MOUNT .* nxfs rw,' "$cdir/vm.clean.log" || reasons+=("bare-mount-not-rw")
      grep -q '^BARE-MKDIR-OK$' "$cdir/vm.clean.log" || reasons+=("bare-mkdir-refused")
      grep -q '^RW-MOUNT .* nxfs rw,' "$cdir/vm.clean.log" || reasons+=("rw-mount-not-rw")
      grep -q '^RW-MOUNT .*commit=1' "$cdir/vm.clean.log" || reasons+=("rw-mount-missing-commit=1")
      grep -q '^PRIV-OK$' "$cdir/vm.clean.log" || reasons+=("priv-helper-fail")
      grep -q '^REMOUNT-RO .* nxfs ro,' "$cdir/vm.clean.log" || reasons+=("remount-ro-not-ro")
      grep -q '^REMOUNT-RO-MKDIR-REFUSED$' "$cdir/vm.clean.log" || reasons+=("remount-ro-mkdir-ok")
      grep -q '^REMOUNT-RO-READ-OK$' "$cdir/vm.clean.log" || reasons+=("remount-ro-read-fail")
      grep -q '^REMOUNT-RW .* nxfs rw,' "$cdir/vm.clean.log" || reasons+=("remount-rw-not-rw")
      grep -q '^REMOUNT-RW .*sync' "$cdir/vm.clean.log" || reasons+=("remount-rw-missing-sync")
      grep -q '^REMOUNT-RW-MKDIR-OK$' "$cdir/vm.clean.log" || reasons+=("remount-rw-mkdir-fail")
      grep -q '^UMOUNT-OK$' "$cdir/vm.clean.log" || reasons+=("no-umount-ok")
      grep -q '^RMMOD-OK$' "$cdir/vm.clean.log" || reasons+=("no-rmmod-ok")

      if ! "$nxfs" fsck "$img" > "$cdir/fsck.log" 2>&1 < /dev/null \
         || ! grep -q '0 corruption finding(s), 0 leak(s), 0 pending' "$cdir/fsck.log"; then
        reasons+=("fsck-not-clean")
      fi
      detail="bare-rw,priv,freeze,remount-ro-rw,fsck=clean"
      ;;

    orphan-reset)
      img="$cdir/orphan.img"
      rm -f "$img"
      "$nxfs" mkfs "$img" 16384 --lz4 > /dev/null < /dev/null

      # Phase A: hold open-unlinked file + dir across fsync, then hard-kill QEMU.
      cat > "$cdir/case.env" <<'ENV'
CASE_MODE=orphan-crash
ENV
      build_case_initrd "$cdir" "$cdir/case.env" "$cdir/crash.cpio.gz"
      start_qemu_bg "$cdir/crash.cpio.gz" "$img" "$cdir/crash.log"
      deadline=$(( $(date +%s) + vm_timeout ))
      saw_marker=0
      while [ "$(date +%s)" -lt "$deadline" ]; do
        if grep -q 'ORPHAN-FSYNC-OK' "$cdir/crash.log" 2>/dev/null; then
          saw_marker=1
          break
        fi
        if ! kill -0 "$qemu_pid" 2>/dev/null; then
          break
        fi
        sleep 0.1
      done
      kill_qemu_bg
      tr -d '\r' < "$cdir/crash.log" > "$cdir/crash.clean.log"
      [ "$saw_marker" -eq 1 ] || reasons+=("no-orphan-fsync-marker")
      ncrash=$(crashes "$cdir/crash.clean.log")
      [ "$ncrash" != 0 ] && reasons+=("crash-vm-oops(${ncrash})")

      # fsck after crash: 0 corruptions, 0 leaks, >= 1 pending orphan.
      if ! "$nxfs" fsck "$img" > "$cdir/fsck-crashed.log" 2>&1 < /dev/null \
         || ! grep -q '0 corruption finding(s), 0 leak(s)' "$cdir/fsck-crashed.log"; then
        reasons+=("fsck-crashed-not-clean")
      fi
      pending_before=$(sed -n 's/.*0 leak(s), \([0-9]*\) pending.*/\1/p' "$cdir/fsck-crashed.log" | tail -n 1)
      if [ "${pending_before:-0}" -lt 3 ]; then
        reasons+=("expected-3-pending-orphans(got=${pending_before:-0})")
      fi

      # Phase B: remount RW so background reclaim drains both orphans.
      cat > "$cdir/case.env" <<'ENV'
CASE_MODE=orphan-recover
ENV
      build_case_initrd "$cdir" "$cdir/case.env" "$cdir/recover.cpio.gz"
      set +e
      RO=off VM_TIMEOUT="$vm_timeout" "$here/runvm.sh" "$cdir/recover.cpio.gz" "$img" \
        > "$cdir/recover.log" 2>&1 < /dev/null
      vm_rc=$?
      set -e
      tr -d '\r' < "$cdir/recover.log" > "$cdir/recover.clean.log"
      [ "$vm_rc" -eq 124 ] && reasons+=("recover-vm-timeout(${vm_timeout}s)")
      ncrash=$(crashes "$cdir/recover.clean.log")
      [ "$ncrash" != 0 ] && reasons+=("recover-vm-oops(${ncrash})")
      grep -q '^UMOUNT-OK$' "$cdir/recover.clean.log" || reasons+=("recover-no-umount-ok")
      grep -q '^RMMOD-OK$' "$cdir/recover.clean.log" || reasons+=("recover-no-rmmod-ok")

      if ! "$nxfs" fsck "$img" > "$cdir/fsck-recovered.log" 2>&1 < /dev/null \
         || ! grep -q '0 corruption finding(s), 0 leak(s), 0 pending' "$cdir/fsck-recovered.log"; then
        reasons+=("fsck-recovered-not-clean")
      fi
      detail="pending=${pending_before:-0}->0,fsck=clean"
      ;;

    overlay)
      img="$cdir/overlay.img"
      rm -f "$img"
      "$nxfs" mkfs "$img" 16384 --lz4 > /dev/null < /dev/null
      echo CASE_MODE=overlay > "$cdir/case.env"
      # The module of the running kernel, or what the image has built in.
      : > "$cdir/overlay.ko"
      for m in "/lib/modules/$(uname -r)/kernel/fs/overlayfs/overlay.ko"*; do
        case $m in
          *.zst) zstd -qdcf "$m" > "$cdir/overlay.ko" ;;
          *.xz) xz -dc "$m" > "$cdir/overlay.ko" ;;
          *.gz) gzip -dc "$m" > "$cdir/overlay.ko" ;;
          *.ko) cp "$m" "$cdir/overlay.ko" ;;
        esac
      done
      EXTRA="$w/vm-rw-meta $here/vm-overlay.sh $cdir/case.env $cdir/overlay.ko" \
        "$here/mkinitrd.sh" "$cdir/initrd.cpio.gz" "$w/vm-rw-meta-guest.sh" "$ko" < /dev/null
      set +e
      RO=off VM_TIMEOUT="$vm_timeout" "$here/runvm.sh" "$cdir/initrd.cpio.gz" "$img" \
        > "$cdir/vm.log" 2>&1 < /dev/null
      vm_rc=$?
      set -e
      tr -d '\r' < "$cdir/vm.log" > "$cdir/vm.clean.log"
      [ "$vm_rc" -eq 124 ] && reasons+=("vm-timeout(${vm_timeout}s)")
      ncrash=$(crashes "$cdir/vm.clean.log")
      [ "$ncrash" != 0 ] && reasons+=("kernel-crash(${ncrash})")
      grep -q '^RMMOD-OK$' "$cdir/vm.clean.log" || reasons+=("no-rmmod-ok")
      detail="fsck=clean"
      if grep -q '^OVERLAY-NONE$' "$cdir/vm.clean.log"; then
        detail="skipped: the kernel has no overlayfs"
      else
        grep -q '^OVERLAY-OK$' "$cdir/vm.clean.log" || reasons+=("overlay-differs")
        grep -q '^UMOUNT-OK$' "$cdir/vm.clean.log" || reasons+=("no-umount-ok")
        grep -q '^OVERLAY-KERNEL .*upper fs does not support' "$cdir/vm.clean.log" \
          && reasons+=("overlayfs-misses-something")
      fi
      if ! "$nxfs" fsck "$img" > "$cdir/fsck.log" 2>&1 < /dev/null \
         || ! grep -q '0 corruption finding(s), 0 leak(s), 0 pending' "$cdir/fsck.log"; then
        reasons+=("fsck-not-clean")
      fi
      ;;

    fuzz-reset)
      img="$cdir/fuzz.img"
      rm -f "$img"
      "$nxfs" mkfs "$img" 16384 --lz4 > /dev/null < /dev/null

      cat > "$cdir/case.env" <<ENV
CASE_MODE=fuzz
SEED=$carg
ENV
      build_case_initrd "$cdir" "$cdir/case.env" "$cdir/fuzz.cpio.gz"
      start_qemu_bg "$cdir/fuzz.cpio.gz" "$img" "$cdir/fuzz.log"

      # Wait until at least one durable fsync checkpoint completes, then
      # sleep a seeded random delay (0.2s..0.9s) and cut QEMU power.
      deadline=$(( $(date +%s) + vm_timeout ))
      saw_sync=0
      while [ "$(date +%s)" -lt "$deadline" ]; do
        if grep -q 'FSYNC-OK seq=' "$cdir/fuzz.log" 2>/dev/null; then
          saw_sync=1
          break
        fi
        if ! kill -0 "$qemu_pid" 2>/dev/null; then
          break
        fi
        sleep 0.05
      done
      delay=$(python3 -c "import random; r=random.Random(${carg}); print(f'{r.uniform(0.2, 0.9):.3f}')" < /dev/null)
      if [ "$saw_sync" -eq 1 ]; then
        sleep "$delay"
      fi
      kill_qemu_bg
      tr -d '\r' < "$cdir/fuzz.log" > "$cdir/fuzz.clean.log"

      ncrash=$(crashes "$cdir/fuzz.clean.log")
      [ "$ncrash" != 0 ] && reasons+=("fuzz-vm-oops(${ncrash})")
      max_seq=$(sed -n 's/^FSYNC-OK seq=\([0-9]*\)$/\1/p' "$cdir/fuzz.clean.log" | tail -n 1)
      if [ -z "$max_seq" ] || [ "$max_seq" -lt 1 ]; then
        reasons+=("no-fsync-checkpoints")
        max_seq=0
      fi

      # Offline fsck of the hard-crashed image must report 0 corruptions, 0 leaks.
      if ! "$nxfs" fsck "$img" > "$cdir/fsck-crashed.log" 2>&1 < /dev/null \
         || ! grep -q '0 corruption finding(s), 0 leak(s)' "$cdir/fsck-crashed.log"; then
        reasons+=("fsck-crashed-not-clean")
      fi

      # Recovery VM verifies every fsynced checkpoint 1..max_seq is intact.
      if [ "$max_seq" -ge 1 ]; then
        cat > "$cdir/case.env" <<ENV
CASE_MODE=verify-fuzz
MAX_SEQ=$max_seq
ENV
        build_case_initrd "$cdir" "$cdir/case.env" "$cdir/verify.cpio.gz"
        set +e
        RO=off VM_TIMEOUT="$vm_timeout" "$here/runvm.sh" "$cdir/verify.cpio.gz" "$img" \
          > "$cdir/verify.log" 2>&1 < /dev/null
        vm_rc=$?
        set -e
        tr -d '\r' < "$cdir/verify.log" > "$cdir/verify.clean.log"
        [ "$vm_rc" -eq 124 ] && reasons+=("verify-vm-timeout(${vm_timeout}s)")
        ncrash=$(crashes "$cdir/verify.clean.log")
        [ "$ncrash" != 0 ] && reasons+=("verify-vm-oops(${ncrash})")
        grep -q "^VERIFY-FUZZ-OK count=${max_seq}$" "$cdir/verify.clean.log" \
          || reasons+=("verify-fuzz-mismatch")
        grep -q '^UMOUNT-OK$' "$cdir/verify.clean.log" || reasons+=("verify-no-umount-ok")
        grep -q '^RMMOD-OK$' "$cdir/verify.clean.log" || reasons+=("verify-no-rmmod-ok")
      fi

      if ! "$nxfs" fsck "$img" > "$cdir/fsck-after.log" 2>&1 < /dev/null \
         || ! grep -q '0 corruption finding(s), 0 leak(s), 0 pending' "$cdir/fsck-after.log"; then
        reasons+=("fsck-after-not-clean")
      fi
      detail="seed=${carg},delay=${delay}s,fsynced=${max_seq},fsck=clean"
      ;;

    abort)
      img="$cdir/abort-${carg}.img"
      rm -f "$img"
      "$nxfs" mkfs "$img" 16384 --lz4 > /dev/null < /dev/null
      cat > "$cdir/case.env" <<ENV
CASE_MODE=abort
ABORT_MODE=$carg
ENV
      build_case_initrd "$cdir" "$cdir/case.env" "$cdir/initrd.cpio.gz"
      set +e
      RO=off VM_TIMEOUT="$vm_timeout" "$here/runvm.sh" "$cdir/initrd.cpio.gz" "$img" \
        > "$cdir/vm.log" 2>&1 < /dev/null
      vm_rc=$?
      set -e
      tr -d '\r' < "$cdir/vm.log" > "$cdir/vm.clean.log"

      [ "$vm_rc" -eq 124 ] && reasons+=("vm-timeout(${vm_timeout}s)")
      ncrash=$(crashes "$cdir/vm.clean.log")
      [ "$ncrash" != 0 ] && reasons+=("kernel-crash(${ncrash})")
      grep -q "^ABORT-OK mode=${carg}$" "$cdir/vm.clean.log" || reasons+=("abort-test-fail")
      grep -q '^ABORT-MOUNT .* nxfs ro,' "$cdir/vm.clean.log" || reasons+=("not-forced-ro")
      grep -q '^UMOUNT-OK$' "$cdir/vm.clean.log" || reasons+=("no-umount-ok")
      grep -q '^RMMOD-OK$' "$cdir/vm.clean.log" || reasons+=("no-rmmod-ok")

      if ! "$nxfs" fsck "$img" > "$cdir/fsck.log" 2>&1 < /dev/null \
         || ! grep -q '0 corruption finding(s), 0 leak(s)' "$cdir/fsck.log"; then
        reasons+=("fsck-not-clean")
      fi
      detail="mode=${carg},forced-ro,sticky-EIO,fsck=clean"
      ;;

    *)
      reasons+=("unknown-case-kind(${ckind})")
      ;;
  esac

  if [ "${#reasons[@]}" -ne 0 ]; then
    fail=$((fail + 1))
    echo "FAIL ${cid} [${ckind}]: ${reasons[*]} | ${cdesc}"
  else
    pass=$((pass + 1))
    echo "PASS ${cid} [${ckind}]: ${detail}"
  fi
done 3< "$w/plan.tsv"

elapsed=$(( $(date +%s) - start_ts ))
ran=$((pass + fail))
echo "=== RW metadata VM suite: ${pass}/${total} passed, ${fail} failed (${elapsed}s) ==="
if [ "$total" -eq 0 ] || [ "$ran" -ne "$total" ]; then
  echo "FAIL ran ${ran} of ${total} planned cases"
  exit 1
fi
[ "$fail" -eq 0 ]
