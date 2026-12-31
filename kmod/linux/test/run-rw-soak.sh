#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# Long-term test: one volume that gets old. In each cycle a VM mounts it with
# other options and another size of memory, checks everything that the cycles
# before it have reported as durable, and then writes: seven writers with ACK
# lines (vm-rw-data.c crash-write) beside fsstress of xfstests. The cycle ends
# with a power cut (two of three) or a clean unmount. replay-log.py brings the
# writes to the image, without a part of those that were only in the cache of
# the disk. After it `nxfs fsck` must be clean; now and then the files are also
# checked through FUSE, and a snapshot is taken or deleted.
#
#   KERNEL=/path/to/vmlinuz run-rw-soak.sh [WORKDIR]
#
# Environment: see rw-common.sh; HOURS (default 1), CYCLES (at most),
# SEED (default 1), BLOCKS of
# the volume (default 4194304: 16 GiB, a sparse file), KEEP directories to check
# (default 12), FSSTRESS (a static fsstress; without it only the writers run),
# LOG_DIR for the write log of a cycle (default /dev/shm), LOG_MAX its size in
# MiB (default 512). A volume in WORKDIR is used again. The first failure ends
# the test and keeps the image, the log and the console.
set -euo pipefail
w=$(realpath -m "${1:-$(dirname "$0")/../../../target/kmod-rw-soak-test}")
. "$(dirname "$0")/rw-common.sh"
hours=${HOURS:-1}
seed0=${SEED:-1}
keep=${KEEP:-12}
log_max=$((${LOG_MAX:-512} << 20))
logs=$(mktemp -d "${LOG_DIR:-/dev/shm}/nxfs-soak.XXXXXX")
trap 'cleanup; rm -rf "${logs:?}"' EXIT
img=$w/soak.img
mkdir -p "$w/acks"
[ -f "$img" ] || { rm -f "$w"/acks/* "$w/cycle" "$w/snaps"
  "$nxfs" mkfs "$img" "${BLOCKS:-4194304}" --force --lz4 > /dev/null; }
n=$(cat "$w/cycle" 2>/dev/null || echo 0)
touch "$w/snaps"

pick() { # pick SEED WORD...: one of the words
  python3 -c 'import random, sys; print(random.Random(sys.argv[1]).choice(sys.argv[2:]))' "$@"
}

check_through_fuse() { # CASEDIR
  local a
  fuse_mount "$img" || { reasons+=("no FUSE mount"); return; }
  for a in "$w"/acks/*; do
    "$w/vm-rw-data" crash-verify "$w/mnt/c${a##*/}" "$a" >> "$1/fuse-verify.log" 2>&1 \
      < /dev/null || reasons+=("through FUSE, cycle ${a##*/}: $(tail -1 "$1/fuse-verify.log")")
  done
  fuse_umount
}

cycle() { # NUMBER CASEDIR
  local n=$1 cdir=$2 seed=$((seed0 * 1000000 + $1)) opts mem rate secs how a old files="" i
  opts=commit=$(pick "$seed/o" 1 1 5 30)$(pick "$seed/p" "" "" ,discard ,nodiscard ,noatime ,strictatime)
  mem=$(pick "$seed/m" 512 1024 1024 2048)
  rate=$(pick "$seed/r" 4 12 12 30)
  secs=$(pick "$seed/s" 5 15 30 45 60 90 120)
  how=$(pick "$seed/h" cut cut clean)
  old=$(find "$w/acks" -type f -printf '%f\n' | sort -n | head -n "-$keep" | tr '\n' ' ')
  for a in $old; do rm -f "$w/acks/$a"; done
  for a in "$w"/acks/*; do
    [ -f "$a" ] || continue
    cp "$a" "$cdir/acks-${a##*/}"
    files+=" $cdir/acks-${a##*/}"
  done
  [ -z "${FSSTRESS:-}" ] || files+=" $(realpath "$FSSTRESS")"
  # shellcheck disable=SC2086
  initrd "$cdir/run.gz" "rw $opts
for a in /acks-*; do
  [ -f \$a ] || continue
  /vm-rw-data crash-verify \$N/c\${a#/acks-} \$a > /tmp/v || fail \"cycle \${a#/acks-}: \$(tail -n 1 /tmp/v)\"
done
echo VERIFIED \$(ls / | grep -c ^acks-)
grep -q ' \$N .* ro[, ]' /proc/mounts && fail 'mounted read-only'
for d in \$N/c*; do
  [ ! -d \$d ] || [ -f /acks-\${d##*/c} ] || rm -rf \$d || fail \"rm \$d\"
done
mkdir \$N/c$n || fail mkdir
/vm-rw-data crash-write \$N/c$n $seed &
used() { df \$N | awk 'END { sub(\"%\", \"\", \$5); print \$5 }'; }
i=0
if [ -x /fsstress ]; then
  while [ ! -e /tmp/stop ]; do
    i=\$((i + 1)); mkdir -p \$N/s/\$i
    /fsstress -d \$N/s/\$i -p 4 --duration=7 -s $seed\$i > /dev/null 2>&1
    # (Old trees stay until the volume is half full: extents of all ages.)
    [ \$(used) -lt 50 ] || rm -rf \$N/s
  done &
fi
sleep $secs
[ $how = clean ] || { echo CUT-NOW; sleep 1000; }
touch /tmp/stop
killall -9 vm-rw-data 2> /dev/null
sleep 8
killall -9 fsstress 2> /dev/null
wait
grep nxfs /proc/mounts | grep -q ' ro[, ]' && fail 'became read-only'
um; echo 3 > /proc/sys/vm/drop_caches
echo MEMORY \$(grep -E 'MemFree|SUnreclaim' /proc/meminfo)" $files
  rm -f "$logs"/*
  : > "$logs/disk.writes"
  qemu-img create -q -f qcow2 -b "$img" -F raw "$logs/run.qcow2"
  qemu-system-x86_64 -enable-kvm -m "$mem" -smp 2 -nographic -no-reboot \
    -kernel "$KERNEL" -initrd "$cdir/run.gz" \
    -object "throttle-group,id=slow,x-bps-write=$((rate << 20))" \
    -blockdev "driver=qcow2,node-name=img,file.driver=file,file.filename=$logs/run.qcow2" \
    -blockdev "driver=file,node-name=log,filename=$logs/disk.writes" \
    -blockdev driver=blklogwrites,node-name=logged,file=img,log=log \
    -blockdev driver=throttle,node-name=disk,throttle-group=slow,file=logged \
    -device virtio-blk-pci,drive=disk,werror=report,rerror=report \
    -append "console=ttyS0 panic=-1 oops=panic loglevel=5" \
    > "$cdir/run.raw" 2>&1 < /dev/null &
  qemu_pid=$!
  for ((i = 0; i < 4 * (secs + 300); i++)); do
    kill -0 "$qemu_pid" 2>/dev/null || break
    ! grep -aq '^CUT-NOW' "$cdir/run.raw" || break
    if [ "$(stat -c %s "$logs/disk.writes")" -gt "$log_max" ]; then how=full; break; fi
    sleep 0.25
  done
  if [ "$how" = clean ]; then
    grep -aq GUEST-OK "$cdir/run.raw" || reasons+=("no clean end")
  elif ! kill -0 "$qemu_pid" 2>/dev/null; then
    reasons+=("the VM ended by itself")
  fi
  kill_qemu
  tr -d '\r' < "$cdir/run.raw" > "$cdir/vm.log"
  [ "$(crashes "$cdir/vm.log")" = 0 ] || reasons+=("kernel-messages")
  ! grep -q FAIL "$cdir/vm.log" || reasons+=("guest: $(grep -m1 FAIL "$cdir/vm.log")")
  want "$cdir" VERIFIED
  [ ${#reasons[@]} = 0 ] || { cp "$logs/disk.writes" "$cdir/"; return 0; }
  python3 "$here/replay-log.py" "$logs/disk.writes" "$img" "$img" "$seed" > "$cdir/replay"
  grep '^ACK' "$cdir/vm.log" > "$w/acks/$n" || true
  if ! grep -q . "$w/acks/$n"; then rm "$w/acks/$n"; fi
  echo $((n + 1)) > "$w/cycle"
  fsck_clean "$cdir" "$img" ""
  [ $((n % 5)) != 4 ] || check_through_fuse "$cdir"
  if [ $((n % 7)) = 6 ]; then
    "$nxfs" snapshot "$img" "s$n" --read-only > "$cdir/snap.log" 2>&1 || reasons+=("snapshot")
    echo "s$n" >> "$w/snaps"
    if [ "$(wc -l < "$w/snaps")" -gt 3 ]; then
      "$nxfs" delete-subvol "$img" "$(head -1 "$w/snaps")" >> "$cdir/snap.log" 2>&1 \
        || reasons+=("delete-subvol")
      sed -i 1d "$w/snaps"
    fi
    fsck_clean "$cdir" "$img" ""
  fi
  detail="$how after $secs s, $opts, $mem MiB, $rate MiB/s, $(cat "$cdir/replay"), $(sed -n 's/.*VERIFIED \([0-9]*\).*/\1/p' "$cdir/vm.log") cycles verified, $(sed -n 's/^MEMORY //p' "$cdir/vm.log")"
}

end_ts=$((start_ts + hours * 3600))
last=$((n + ${CYCLES:-1000000}))
while [ "$(date +%s)" -lt "$end_ts" ] && [ "$n" -lt "$last" ] && [ "$failed" = 0 ]; do
  run_case "cycle-$(printf %05d "$n")" cycle "$n"
  [ "$failed" != 0 ] || rm -rf "${w:?}/cases/cycle-$(printf %05d "$n")"
  n=$((n + 1))
done
finish "long-term VM suite"
