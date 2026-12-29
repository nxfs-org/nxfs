#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# Writing through nxfs.ko with very little memory: a VM with 160 MiB writes
# several times that, next to processes that take all memory they can get.
# Everything must get to the disk, nothing may hang, warn or be lost.
#
#   KERNEL=/path/to/vmlinuz run-rw-mem.sh [WORKDIR]
#
# Environment: see rw-common.sh; MEM_MIB (default 160), TOTAL_MIB to write
# (default 400), ROUNDS (default 2).
set -euo pipefail
w=$(realpath -m "${1:-$(dirname "$0")/../../../target/kmod-rw-mem-test}")
. "$(dirname "$0")/rw-common.sh"
mem=${MEM_MIB:-160}
total=${TOTAL_MIB:-400}
export VM_TIMEOUT=${VM_TIMEOUT:-600}

# The OOM killer, which the hogs call for, prints a call trace with each kill,
# and so does a page fault of a hog that is being killed (user memory: movable
# and zeroed; or a page table for it: accounted and zeroed). Everything else that rw-common.sh looks for stays forbidden, and
# so does any other failed allocation.
user_fault='page allocation failure: order:0, mode:0x[0-9a-f]*(GFP_\(HIGHUSER_MOVABLE\|KERNEL_ACCOUNT\)|__GFP_ZERO|__GFP_COMP)'
# One more is no fault of nxfs: the driver of the virtual disk asks for a list
# of pieces without waiting, and goes on without the list if it gets none. A
# kernel with SLUB debugging needs four pages in a row for it, and those can
# be missing. Only if the caller of the allocator is the driver itself:
disk_fault='/page allocation failure: order:[1-9].*GFP_ATOMIC/ { if (h != "") print h; h = $0; k = 0; next }
h != "" && /\] +__kmalloc/ { k = 1; print; next }
h != "" && k && !/\] +\? / { if (!/\] +virtqueue_add/) print h; h = "" }
{ print }
END { if (h != "") print h }'
crashes() {
  local kills faults traces bad
  kills=$(sed -n 's/^oom_kill //p' "$1")
  faults=$(sed -n 's/^USER-FAULTS //p' "$1")
  traces=$(grep -c 'Call Trace:' "$1" || true)
  bad=$(grep -v 'Call Trace:' "$1" | grep -cE "$crash_pattern" || true)
  traces=$((traces - ${kills:-0} - ${faults:-0}))
  echo $((bad + (traces > 0 ? traces : 0)))
}

# While a killed hog still gives its memory back, the OOM killer can take the
# test itself. That says nothing about nxfs: run the case again, twice at most.
# But what nxfs reported until then counts.
nxfs_errors='nxfs.*(changes could not be written|data lost|cannot be read|is damaged|internal error)'
pressure() { # HOG-MIB DIRTY-RATIO OPTIONS CASEDIR
  local attempt
  for attempt in 1 2 3; do
    reasons=()
    pressure_once "$@"
    grep 'Killed process' "$4/vm.log" | grep -qv 'oom_score_adj:1000' || break
    if grep -qE "$nxfs_errors" "$4/vm.log"; then
      reasons+=("errors of nxfs before the OOM killer took the test")
      break
    fi
    cp "$4/vm.log" "$4/vm-attempt$attempt.log"
    echo "  attempt $attempt: the OOM killer took the test itself"
  done
}

pressure_once() {
  local cdir=$4
  "$nxfs" mkfs "$cdir/a.img" 196608 --force --lz4 > /dev/null
  MEM=$mem run_guest "$cdir" "echo -900 > /proc/self/oom_score_adj
echo $2 > /proc/sys/vm/dirty_ratio
echo $(($2 / 2)) > /proc/sys/vm/dirty_background_ratio
echo 1 > /proc/sys/vm/overcommit_memory
echo 20 > /proc/sys/kernel/hung_task_timeout_secs 2> /dev/null
rw $3
data mem \$N $total $1
um; rw
for f in \$N/m?; do sha256sum \$f; done | sed 's|^|SUM |'
um
kmsg() { dmesg | awk '$disk_fault'; }
all=\$(dmesg | grep -c 'page allocation failure')
echo USER-FAULTS \$((all - \$(kmsg | grep -v '$user_fault' | grep -c 'page allocation failure')))
kmsg | grep -v '$user_fault' | grep -iE 'allocation failure|blocked for' && {
  kmsg | grep -v '$user_fault' | grep -iE -A 40 'allocation failure|blocked for' | head -n 100 | sed 's/^/WHOSE: /'
  fail 'kernel messages'; }
grep -E 'allocstall|pgscan_direct |oom_kill ' /proc/vmstat" "$cdir/a.img"
  want "$cdir" "MEM-OK MiB=$total"
  fsck_clean "$cdir" "$cdir/a.img"
  fuse_mount "$cdir/a.img"
  (cd "$w/mnt" && sha256sum m?) | awk '{ print $1 }' > "$cdir/fuse.sums"
  fuse_umount
  sed -n 's/^SUM \([0-9a-f]*\) .*/\1/p' "$cdir/vm.log" | diff - "$cdir/fuse.sums" \
    > "$cdir/sums.diff" || reasons+=("checksums differ from FUSE")
  detail="$mem MiB of memory, $total MiB written, hogs of $1 MiB, dirty_ratio $2, $(found "$cdir/vm.log" 'hogs_killed=.*'), $(sed -n 's/^pgscan_direct /pages scanned in direct reclaim: /p' "$cdir/vm.log")"
}

# Allocations that fail, if the kernel can do that (CONFIG_FAILSLAB).
faults() { # SEED CASEDIR
  "$nxfs" mkfs "$2/a.img" 32768 --force --lz4 > /dev/null
  run_guest "$2" "mount -t debugfs debugfs /sys/kernel/debug
rw commit=1; /vm-rw-faults \$N $1 ${FAULT_OPS:-20000} || fail vm-rw-faults
um; rw; list; um" "$2/a.img"
  detail="$(found "$2/vm.log" 'FAULTS-.*')"
  [ -n "$detail" ] || reasons+=("missing FAULTS-")
  case $detail in *SKIPPED*) return ;; esac
  fsck_clean "$2" "$2/a.img"
  same_through_fuse "$2" "$2/a.img"
}

shrinker() { # CASEDIR
  "$nxfs" mkfs "$1/a.img" 32768 --force --lz4 > /dev/null
  run_guest "$1" "rw commit=1
mkdir -p \$N/many
i=0
while [ \$i -lt 2000 ]; do
  echo \"payload-\$i\" > \$N/many/f\$i
  i=\$((i + 1))
done
sync
(
  i=0
  while [ \$i -lt 30 ]; do
    echo 2 > /proc/sys/vm/drop_caches
    usleep 20000
    i=\$((i + 1))
  done
) &
dropper=\$!
(
  j=0
  while [ \$j -lt 10 ]; do
    cat \$N/many/f* > /dev/null 2>&1 || fail reader
    j=\$((j + 1))
  done
) &
reader=\$!
k=0
while [ \$k -lt 200 ]; do
  echo \"dirty-\$k\" > \$N/many/d\$k
  k=\$((k + 1))
done
wait \$dropper \$reader
sync
um
rw commit=1
list
um
echo SHRINKER-OK" "$1/a.img"
  want "$1" "SHRINKER-OK"
  fsck_clean "$1" "$1/a.img"
  same_through_fuse "$1" "$1/a.img"
  detail="2000 files, 200 dirty writes, concurrent readers and drop_caches"
}

run_case "shrinker" shrinker
for r in 1 2 3; do run_case "faults-$r" faults "$r"; done
for r in $(seq 1 "${ROUNDS:-2}"); do
  run_case "pressure-$r" pressure $((mem * 3 / 4)) 20 commit=1
  run_case "pressure-dirty-$r" pressure $((mem / 2)) 60 commit=5
  run_case "pressure-oom-$r" pressure $((mem * 3 / 2)) 40 commit=2
done
finish "low memory write VM suite"
