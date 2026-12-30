#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# Shared writable mappings through nxfs.ko inside a QEMU VM: what mmap(2)
# promises, the end of the file, stores against truncate, writeback, freeze and
# remount, full volumes, pinned pages, lost batches, and fsx with mappings.
#
#   KERNEL=/path/to/vmlinuz run-rw-mmap.sh [WORKDIR]
#
# Environment: see rw-common.sh. ONLY='pattern' picks cases; RACE_SECS
# (default 20).
set -euo pipefail
w=$(realpath -m "${1:-$(dirname "$0")/../../../target/kmod-rw-mmap-test}")
. "$(dirname "$0")/rw-common.sh"

fsx_ops=${FSX_OPS:-100000}	# mapped writes end with an msync: slower

one() { # COMMAND BLOCKS OPTIONS CASEDIR: one command of vm-rw-mmap
  local cmd=$1 cdir=$4
  "$nxfs" mkfs "$cdir/a.img" "$2" --force --lz4 > /dev/null
  VM_TIMEOUT=${VM_TIMEOUT:-600} run_guest "$cdir" "rw $3
# The page migrates now and then, too.
while :; do echo 1 > /proc/sys/vm/compact_memory; usleep 50000; done &
echo marker > \$N/marker
mapped $cmd
kill \$!
um; rw; list; um" "$cdir/a.img"
  # An unmount does not wait until all of a large deleted file is given back: on a
  # small or full volume that is many commits. The next mount goes on with it.
  if [ "${cmd%% *}" = full ]; then fsck_clean "$cdir" "$cdir/a.img" ""
  else fsck_clean "$cdir" "$cdir/a.img"; fi
  same_through_fuse "$cdir" "$cdir/a.img"
  fsck_clean "$cdir" "$cdir/a.img"
  detail="$(found "$cdir/vm.log" '^[A-Z]+-OK.*' | sed 's/^GUEST-OK//')"
}

pinned() { # CASEDIR: the second disk is the source
  "$nxfs" mkfs "$1/a.img" 32768 --force --lz4 > /dev/null
  head -c 32M /dev/urandom > "$1/b.img"
  run_guest "$1" 'rw commit=1; mapped pinned $N /dev/vdb; list; um' \
    "$1/a.img" "$1/b.img"
  want "$1" PINNED-OK
  detail="O_DIRECT from another disk into the mapping"
  fsck_clean "$1" "$1/a.img"
  same_through_fuse "$1" "$1/a.img"
}

beside() { # CASEDIR: the second disk is the source
  "$nxfs" mkfs "$1/a.img" 32768 --force --lz4 > /dev/null
  head -c 32M /dev/urandom > "$1/b.img"
  run_guest "$1" 'rw commit=1; mapped pinned-beside $N /dev/vdb; list; um' \
    "$1/a.img" "$1/b.img"
  want "$1" BESIDE-OK
  detail="O_DIRECT into a mapping, with writes beside the pinned pages"
  fsck_clean "$1" "$1/a.img"
  same_through_fuse "$1" "$1/a.img"
}

remount() { # CASEDIR
  "$nxfs" mkfs "$1/a.img" 32768 --force --lz4 > /dev/null
  run_guest "$1" 'rw commit=1; mapped remount $N; um
rw; mapped remounted $N; list; um' "$1/a.img"
  want "$1" REMOUNTED-OK
  fsck_clean "$1" "$1/a.img"
  same_through_fuse "$1" "$1/a.img"
  detail="$(found "$1/vm.log" 'REMOUNTED-OK.*')"
}

aborted() { # CASEDIR
  "$nxfs" mkfs "$1/a.img" 32768 --force --lz4 > /dev/null
  run_guest "$1" 'rw commit=60; mapped abort $N; um; rw; list; um' "$1/a.img"
  want "$1" ABORT-OK
  detail="msync, fsync, stores and new mappings after a lost batch"
  fsck_clean "$1" "$1/a.img"
  same_through_fuse "$1" "$1/a.img"
}

run_case 01-basic one 'basic $N' 32768 commit=1
run_case 02-tail one 'tail $N' 32768 commit=5
run_case 02-grow one 'grow $N' 32768 commit=1
run_case 02-grow-hole one 'grow-hole $N' 32768 commit=60
run_case 02-order one 'order $N' 32768 commit=1
run_case 03-race one "race \$N ${RACE_SECS:-20}" 32768 commit=1
run_case 04-charge one 'charge $N' 32768 commit=1
run_case 04-killed one 'killed $N' 32768 commit=1
run_case 05-full one 'full $N' 16384 commit=1
run_case 05-full-crossing one 'full-crossing $N' 4096 commit=60
run_case 06-freeze one 'freeze $N /dev/vda' 16384 commit=1
run_case 06-freeze-room one 'freeze-room $N' 16384 commit=60
run_case 07-remount remount
run_case 08-pinned pinned
run_case 08-pinned-beside beside
run_case 09-deleted one 'deleted $N' 32768 commit=1
run_case 10-abort aborted
if have_fsx; then
  # -e 1: store past the end of the file before each change of its size.
  run_case 11-fsx fsx 1 "-e 1 -l 400000 -o 60000"
  run_case 12-fsx-small fsx 2 "-e 1 -l 9000 -o 3000"
  run_case 13-fsx-busy fsx 3 "-e 1 -l 300000 -o 50000" busy
  run_case 14-fsx-busy-small fsx 4 "-e 1 -l 9000 -o 3000" busy
  # -f: fsync and drop the cache after each operation.
  fsx_ops=$((fsx_ops / 10)) run_case 15-fsx-flush fsx 5 "-f -e 1 -l 300000 -o 50000"
  # A file of 8 MiB on 32 MiB: writing makes room all the time.
  fsx_ops=$((fsx_ops / 10)) FSX_BLOCKS=8192 run_case 16-fsx-tight fsx 6 "-e 1 -l 8388608 -o 1048576"
fi
finish "shared mapping VM suite"
