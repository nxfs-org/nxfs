#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# Power cuts while nxfs.ko writes. In each round a VM runs seven writers
# (vm-rw-data.c crash-write) and is killed at a random moment. QEMU logs every
# write and flush, so replay-log.py can also lose what the disk had only in
# its cache. Then:
#
#   - the image as of the reset must hold everything the guest reported as
#     durable (its ACK lines): fsynced files whole, saves by rename old or
#     new, in the VM after a read-write mount and through FUSE;
#   - images as of random earlier moments must hold no torn file;
#   - `nxfs fsck` must be clean for each.
#
#   KERNEL=/path/to/vmlinuz run-rw-crash.sh [WORKDIR]
#
# Environment: see rw-common.sh; ROUNDS (default 8), CUTS earlier moments per
# round (default 6), SEED (default 1).
set -euo pipefail
w=$(realpath -m "${1:-$(dirname "$0")/../../../target/kmod-rw-crash-test}")
. "$(dirname "$0")/rw-common.sh"
rounds=${ROUNDS:-8}
cuts=${CUTS:-6}
seed0=${SEED:-1}

verify_on_host() { # IMG ACKS CASEDIR NAME
  local pending
  fsck_clean "$3" "$1" ""
  pending=$(sed -n 's/.*leak(s), \([0-9]*\) pending.*/\1/p' "$3/fsck.log")
  fuse_mount "$1" || { reasons+=("$4: no FUSE mount"); return; }
  "$w/vm-rw-data" crash-verify "$w/mnt" "$2" > "$3/$4.log" 2>&1 < /dev/null \
    || reasons+=("$4 through FUSE: $(tail -1 "$3/$4.log")")
  fuse_umount
  max_pending=$((pending > max_pending ? pending : max_pending))
}

round() { # SEED CASEDIR
  local seed=$1 cdir=$2 i cut acks delay
  max_pending=0
  "$nxfs" mkfs "$cdir/base.img" 65536 --force --lz4 > /dev/null
  cp "$cdir/base.img" "$cdir/run.img"
  : > "$cdir/disk.writes"
  initrd "$cdir/run.gz" "rw commit=1; data crash-write \$N $seed"
  # Warnings go to the console (loglevel 5): this VM never gets to print them
  # at the end, as the others do (mkinitrd.sh).
  qemu-system-x86_64 -enable-kvm -m 1024 -smp 2 -nographic -no-reboot \
    -kernel "$KERNEL" -initrd "$cdir/run.gz" \
    -blockdev "driver=file,node-name=img,filename=$cdir/run.img" \
    -blockdev "driver=file,node-name=log,filename=$cdir/disk.writes" \
    -blockdev driver=blklogwrites,node-name=disk,file=img,log=log \
    -device virtio-blk-pci,drive=disk,werror=report,rerror=report \
    -append "console=ttyS0 panic=-1 oops=panic loglevel=5" \
    > "$cdir/run.raw" 2>&1 < /dev/null &
  qemu_pid=$!
  for _ in $(seq 1 600); do
    grep -q '^ACK' "$cdir/run.raw" && break
    kill -0 "$qemu_pid" 2>/dev/null || break
    sleep 0.05
  done
  delay=$(python3 -c "import random; print(f'{random.Random($seed).uniform(0.2, 7):.2f}')")
  sleep "$delay"
  kill -0 "$qemu_pid" 2>/dev/null || reasons+=("the VM ended by itself")
  kill_qemu
  tr -d '\r' < "$cdir/run.raw" > "$cdir/vm.log"
  [ "$(crashes "$cdir/vm.log")" = 0 ] || reasons+=("kernel-messages")
  ! grep -q FAIL "$cdir/vm.log" || reasons+=("guest: $(grep -m1 FAIL "$cdir/vm.log")")
  grep '^ACK' "$cdir/vm.log" > "$cdir/acks" || true
  acks=$(wc -l < "$cdir/acks")
  [ "$acks" -gt 0 ] || reasons+=("nothing was acknowledged")

  # The moment of the reset, twice: with other writes lost from the cache.
  for i in 1 2; do
    python3 "$here/replay-log.py" "$cdir/disk.writes" "$cdir/base.img" \
      "$cdir/end.img" "$seed.$i" > "$cdir/end$i.replay"
    verify_on_host "$cdir/end.img" "$cdir/acks" "$cdir" "end$i"
  done
  # The disk kept everything.
  verify_on_host "$cdir/run.img" "$cdir/acks" "$cdir" full
  for i in $(seq 1 "$cuts"); do
    cut=$(python3 -c "import random; print(random.Random('$seed/$i').random())")
    python3 "$here/replay-log.py" "$cdir/disk.writes" "$cdir/base.img" \
      "$cdir/cut.img" "$seed.c$i" "$cut" > "$cdir/cut$i.replay"
    verify_on_host "$cdir/cut.img" /dev/null "$cdir" "cut$i"
  done

  # Recovery by the module: verify, reclaim, write, and check again.
  GUEST_FILES="$cdir/acks" run_guest "$cdir" 'rw commit=1
data crash-verify $N /acks
sleep 2; echo more > $N/after || fail "write after recovery"
um; rw; data crash-verify $N /acks; um' "$cdir/end.img"
  fsck_clean "$cdir" "$cdir/end.img"
  detail="seed $seed, reset after $delay s, $acks durable changes, $(cut -d' ' -f1 "$cdir/end1.replay") writes and flushes, $(cut -d' ' -f3 "$cdir/end1.replay") in the cache, up to $max_pending pending"
}

for r in $(seq 1 "$rounds"); do
  run_case "$(printf 'reset-%02d' "$r")" round $((seed0 * 1000 + r))
done
finish "power cut VM suite"
