#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# fallocate (default, KEEP_SIZE, PUNCH_HOLE, ZERO_RANGE), SEEK_DATA/SEEK_HOLE,
# and FICLONE/FICLONERANGE through nxfs.ko inside a QEMU VM.
#
#   KERNEL=/path/to/vmlinuz run-rw-range.sh [WORKDIR]
#
# Environment: see rw-common.sh. ONLY='pattern' picks cases; OPS (default
# 1000) operations for the random workload; RACE_SECS (default 10).
set -euo pipefail
w=$(realpath -m "${1:-$(dirname "$0")/../../../target/kmod-rw-range-test}")
. "$(dirname "$0")/rw-common.sh"
ops=${OPS:-1000}
secs=${RACE_SECS:-10}

one() { # CMD BLOCKS OPTS MARKER CASEDIR
  local cmd=$1 blocks=$2 opts=$3 marker=$4 cdir=$5
  "$nxfs" mkfs "$cdir/a.img" "$blocks" --force --lz4 > /dev/null
  VM_TIMEOUT=${VM_TIMEOUT:-600} run_guest "$cdir" "rw '$opts'
range $cmd
um; rw; list; um" "$cdir/a.img"
  want "$cdir" "$marker"
  fsck_clean "$cdir" "$cdir/a.img" ""
  same_through_fuse "$cdir" "$cdir/a.img"
  detail="$marker"
}

# What two runs have in common: no owner and no time. (Fields of plain_listing.)
same_parts() {
  awk -F'|' '{ split($2, m, " "); print $1 "|" m[1], m[2], m[3] "|" $3 }'
}

workload() { # SEED OPTS CASEDIR
  local seed=$1 opts=$2 cdir=$3
  "$nxfs" mkfs "$cdir/kmod.img" 65536 --force --lz4 > /dev/null
  cp "$cdir/kmod.img" "$cdir/fuse.img"
  fuse_mount "$cdir/fuse.img"
  "$w/vm-rw-range" workload "$w/mnt" "$seed" "$ops" > "$cdir/host.log" 2>&1 \
    < /dev/null || reasons+=("host: $(tail -1 "$cdir/host.log")")
  fuse_umount
  run_guest "$cdir" "rw '$opts'; range workload \$N $seed $ops; um; rw; list; um" \
    "$cdir/kmod.img"
  want "$cdir" "WORKLOAD-OK ops=$ops"
  fsck_clean "$cdir" "$cdir/kmod.img"
  same_through_fuse "$cdir" "$cdir/kmod.img"
  fuse_listing "$cdir/fuse.img" | same_parts > "$cdir/ref.txt"
  same_parts < "$cdir/vm.txt" | diff "$cdir/ref.txt" - \
    > "$cdir/ref.diff" || reasons+=("result differs from the FUSE run")
  detail="seed $seed, $ops operations, options '$opts'"
}

run_case 01-fallocate one 'fallocate $N' 65536 commit=1 FALLOCATE-OK
run_case 02-seek one 'seek $N' 32768 commit=1 SEEK-OK
run_case 03-clone one 'clone $N' 65536 commit=1 CLONE-OK
run_case 04-privs-limits one 'privs-limits $N' 32768 commit=1 PRIVS-LIMITS-OK
run_case 05-mmap-race one "mmap-race \$N $secs" 32768 commit=1 MMAP-RACE-OK
run_case 06-two-inode one "two-inode \$N $secs" 32768 commit=1 TWO-INODE-OK
run_case 07-full-space one 'full-space $N' 16384 commit=1 FULL-SPACE-OK
run_case 08-abort-ro one 'abort-ro $N' 16384 commit=60 ABORT-RO-OK
run_case 09-workload workload 1 commit=1
run_case 10-reserved one 'reserved $N' 32768 commit=1 RESERVED-OK
run_case 11-dedupe one 'dedupe $N' 65536 commit=1 DEDUPE-OK
finish "range operations VM suite"
