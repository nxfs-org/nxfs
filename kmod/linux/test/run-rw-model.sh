#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# Model and full-volume tests through nxfs.ko inside a QEMU VM: reserved-space
# writes with concurrent fsync/sync/other writers, stale-error isolation
# (old-errors), and randomized file operations against an in-memory model on
# roomy and nearly full volumes.
#
#   KERNEL=/path/to/vmlinuz run-rw-model.sh [WORKDIR]
#
# Environment: see rw-common.sh. ONLY='pattern' picks cases; OPS (default
# 1500) operations per random run; SEEDS (default "1 2").
set -euo pipefail
w=$(realpath -m "${1:-$(dirname "$0")/../../../target/kmod-rw-model-test}")
. "$(dirname "$0")/rw-common.sh"
ops=${OPS:-1500}
seeds=${SEEDS:-"1 2"}
seed1=${seeds%% *}

one() { # CMD BLOCKS OPTS MARKER PENDING CASEDIR
  local cmd=$1 blocks=$2 opts=$3 marker=$4 pending=$5 cdir=$6
  "$nxfs" mkfs "$cdir/a.img" "$blocks" --force --lz4 > /dev/null
  VM_TIMEOUT=${VM_TIMEOUT:-600} run_guest "$cdir" "rw '$opts'
model $cmd
um; rw; list; um" "$cdir/a.img"
  want "$cdir" "$marker"
  if [ "$pending" = any ]; then
    fsck_clean "$cdir" "$cdir/a.img" ""
  else
    fsck_clean "$cdir" "$cdir/a.img"
  fi
  same_through_fuse "$cdir" "$cdir/a.img"
  detail="$(found "$cdir/vm.log" "${marker}.*")"
}

run_case 01-reserved-none one "reserved \$N $seed1 -" 32768 commit=1 \
  RESERVED-MODEL-OK any
run_case 02-reserved-s one "reserved \$N $seed1 s" 32768 commit=1 \
  RESERVED-MODEL-OK any
run_case 03-reserved-S one "reserved \$N $seed1 S" 32768 commit=1 \
  RESERVED-MODEL-OK any
run_case 04-reserved-m one "reserved \$N $seed1 m" 32768 commit=1 \
  RESERVED-MODEL-OK any
run_case 05-reserved-e one "reserved \$N $seed1 e" 32768 commit=1 \
  RESERVED-MODEL-OK any
run_case 06-reserved-p one "reserved \$N $seed1 p" 32768 commit=1 \
  RESERVED-MODEL-OK any
run_case 07-reserved-a one "reserved \$N $seed1 a" 32768 commit=1 \
  RESERVED-MODEL-OK any
run_case 08-reserved-mix one "reserved \$N $seed1 sSmep" 32768 commit=1 \
  RESERVED-MODEL-OK any
run_case 09-old-errors one 'old-errors $N' 32768 commit=1 \
  OLD-ERRORS-OK any
for s in $seeds; do
  run_case "10-random-roomy-s$s" one "random \$N/r $s $ops -" 65536 commit=1 \
    RANDOM-MODEL-OK zero
  run_case "11-random-full-s$s" one "random \$N/r $s $ops f" 4096 commit=1 \
    RANDOM-MODEL-OK any
done
finish "model and full-volume VM suite"
