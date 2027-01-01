#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# File data through nxfs.ko inside a QEMU VM: writes, truncates, the space
# promise, freeze, remount and unmount with dirty pages, lost batches, fsx.
# Results are read back after drop_caches, after a new mount, and through FUSE
# on the host; `nxfs fsck` must be clean.
#
#   KERNEL=/path/to/vmlinuz run-rw-data.sh [WORKDIR]
#
# Environment: see rw-common.sh. ONLY='pattern' picks cases; OPS (default
# 6000) operations per random workload; FSX_OPS (default 500000); FSX_SRC, the
# source of fsx.c (xfstests ltp/): its cases are left out without it.
set -euo pipefail
w=$(realpath -m "${1:-$(dirname "$0")/../../../target/kmod-rw-data-test}")
. "$(dirname "$0")/rw-common.sh"
ops=${OPS:-6000}

# The same operations on FUSE and on the module, over copies of one image.
# With the test hook PARAMETER=VALUE, if given.
workload() { # SEED OPTIONS [PARAMETER=VALUE|compressed] CASEDIR
  local seed=$1 opts=$2 cdir=${!#} hook="" kind=workload
  if [ "$3" = compressed ]; then
    kind=workload-compressed
  else
    [ $# = 3 ] || hook="echo ${3#*=} > /sys/module/nxfs/parameters/${3%%=*} || fail hook"
  fi
  "$nxfs" mkfs "$cdir/kmod.img" 65536 --force --lz4 > /dev/null
  cp "$cdir/kmod.img" "$cdir/fuse.img"
  fuse_mount "$cdir/fuse.img"
  "$w/vm-rw-data" $kind "$w/mnt" "$seed" "$ops" > "$cdir/host.log" 2>&1 \
    < /dev/null || reasons+=("host: $(tail -1 "$cdir/host.log")")
  fuse_umount
  run_guest "$cdir" "$hook
rw '$opts'; data $kind \$N $seed $ops; um; rw; list; um" \
    "$cdir/kmod.img"
  want "$cdir" "WORKLOAD-OK ops=$ops"
  fsck_clean "$cdir" "$cdir/kmod.img"
  same_through_fuse "$cdir" "$cdir/kmod.img"
  # Owners differ (root in the VM).
  fuse_listing "$cdir/fuse.img" | awk '{ $4 = $5 = ""; print }' > "$cdir/ref.txt"
  awk '{ $4 = $5 = ""; print }' "$cdir/vm.txt" | diff "$cdir/ref.txt" - \
    > "$cdir/ref.diff" || reasons+=("result differs from the FUSE run")
  detail="seed $seed, $ops operations, options '$opts'$([ $# = 3 ] || echo ", $3"), $(wc -l < "$cdir/vm.txt") files as on FUSE"
}

semantics() {
  cargo run -q --release --example rw_data_fixture --manifest-path \
    "$repo/Cargo.toml" --target-dir "$w/target" -- "$1/a.img" < /dev/null
  run_guest "$1" 'rw commit=2
data semantics $N
data capability $N/cap
{ yes "compressible line" | head -c 900000; } > $N/comp 2> /dev/null
{ yes "compressible line" | head -c 900000; } > /tmp/comp 2> /dev/null
cp $N/copied $N/copy2 || fail cp
drop
cmp $N/comp /tmp/comp || fail "compressed file"
cmp $N/copied $N/copy2 || fail "copied file"
um; rw
cmp $N/comp /tmp/comp || fail "compressed file after a new mount"
list; um' "$1/a.img"
  want "$1" SEMANTICS-OK; want "$1" CAPABILITY-OK
  fsck_clean "$1" "$1/a.img"
  same_through_fuse "$1" "$1/a.img"
  detail="$(wc -l < "$1/vm.txt") files as through FUSE"
}

concurrent() {
  "$nxfs" mkfs "$1/a.img" 32768 --force --lz4 > /dev/null
  run_guest "$1" 'rw commit=1; data concurrent $N; list; um' "$1/a.img"
  want "$1" CONCURRENT-OK
  fsck_clean "$1" "$1/a.img"
  same_through_fuse "$1" "$1/a.img"
  detail="3 writers and 3 readers of one file"
}

fill_image() { # CASEDIR BLOCKS: old files that a snapshot holds
  "$nxfs" mkfs "$1/a.img" "$2" --force --lz4 > /dev/null
  fuse_mount "$1/a.img"
  "$w/vm-rw-data" fill-prepare "$w/mnt" > "$1/host.log" < /dev/null
  fuse_umount
  "$nxfs" snapshot "$1/a.img" before --read-only > /dev/null
  truncate -s 1M "$1/map.img"
}

# Writers fill the volume. All they were told is written must be there: at
# fsync, after a new mount, and (fill_fuse) through FUSE.
fill() { # BLOCKS WRITERS CASEDIR
  local cdir=$3
  fill_image "$cdir" "$1"
  VM_TIMEOUT=${VM_TIMEOUT:-900} run_guest "$cdir" "at() { echo \"AT \$(cut -d' ' -f1 /proc/uptime) \$1\"; }
rw commit=1
at start; data fill \$N /tmp/map $2
data fill-verify \$N /tmp/map
at filled; drop; data fill-verify \$N /tmp/map
um; rw
data fill-verify \$N /tmp/map
at rm; rm -r \${N:?}/n[0-9] || fail 'rm on a full volume'
at write
# Most deleted files still wait for reclaim: a writer must get their space.
dd if=/dev/zero of=\$N/again bs=1M count=$(($1 / 256 / 2)) 2> /dev/null || fail 'no space after rm'
sync || fail sync
at end; um; rw; um" "$cdir/a.img"
  want "$cdir" FILL-OK
  [ "$(grep -c FILL-VERIFY-OK "$cdir/vm.log")" = 3 ] || reasons+=("fill-verify")
  # The background step reclaims thousands of files slowly: pending is fine.
  fsck_clean "$cdir" "$cdir/a.img" ""
  detail="$(found "$cdir/vm.log" 'enospc=.*'); $(found "$cdir/vm.log" 'VERIFY-OK .*')"
}

fill_fuse() { # CASEDIR
  fill_image "$1" 32768
  # The second disk takes the list of what was accepted out of the VM.
  VM_TIMEOUT=${VM_TIMEOUT:-900} run_guest "$1" 'rw commit=1
data fill $N /tmp/map 8
cat /tmp/map > /dev/vdb; sync
um' "$1/a.img" "$1/map.img"
  want "$1" FILL-OK
  fsck_clean "$1" "$1/a.img"
  fuse_mount "$1/a.img"
  "$w/vm-rw-data" fill-verify "$w/mnt" "$1/map.img" >> "$1/host.log" 2>&1 \
    < /dev/null || reasons+=("through FUSE: $(tail -1 "$1/host.log")")
  fuse_umount
  detail="$(found "$1/vm.log" 'enospc=.*'); FUSE: $(tail -1 "$1/host.log")"
}

# Deleted files of a full volume are reclaimed in order, and the first ones free
# nothing, because a snapshot holds them. A writer must get the space of the
# last one all the same.
reclaim_order() { # CASEDIR
  fill_image "$1" 24576
  fuse_mount "$1/a.img"
  dd if=/dev/urandom of="$w/mnt/last" bs=1M 2> /dev/null < /dev/null || true
  fuse_umount
  run_guest "$1" 'rw commit=60
df $N | tail -1
rm -r ${N:?}/old && rm $N/last || fail rm
dd if=/dev/zero of=$N/again bs=1M count=40 2> /dev/null || fail "no space for a write"
sync || fail sync
[ $(stat -c %s $N/again) = 41943040 ] || fail "short file"
um; rw; um' "$1/a.img"
  fsck_clean "$1" "$1/a.img" ""
  detail="40 MiB written at once after rm, $(sed -n 's/.*leak(s), //p' "$1/fsck.log")"
}

# A full volume, a snapshot that holds all inodes, and many files that are only
# read. Their access times must not take the reserve, with which files are
# deleted, nor a commit for each file.
atime_full() { # CASEDIR
  "$nxfs" mkfs "$1/a.img" 16384 --force --lz4 > /dev/null
  fuse_mount "$1/a.img"
  local d f
  for d in $(seq 1 40); do
    mkdir "$w/mnt/$d"
    for f in $(seq 1 500); do echo "$d $f" > "$w/mnt/$d/$f"; done
  done
  fuse_umount
  "$nxfs" snapshot "$1/a.img" before --read-only > /dev/null
  VM_TIMEOUT=${VM_TIMEOUT:-600} run_guest "$1" 'rw commit=5
free() { stat -f -c %f $N; }
up() { cut -d. -f1 /proc/uptime; }
dd if=/dev/urandom of=$N/fill bs=1M 2> /dev/null && fail "the volume is not full"
sync; sync
before=$(free); stamp=$(stat -c %X $N/7/7); t=$(up)
sleep 2
find $N -type f ! -name fill -exec cat {} + > /dev/null || fail read
[ $(stat -c %X $N/7/7) -gt $stamp ] || fail "reading sets no access time"
sync || fail sync
t=$(($(up) - t)); used=$((before - $(free)))
echo "ATIME used=$used of $before blocks, $t s"
[ $used -le 128 ] || fail "access times took $used blocks of the reserve"
[ $t -le 30 ] || fail "$t s for access times"
# No error may be waiting for an fsync of a file that was only read.
dd if=/dev/null of=$N/7/7 conv=notrunc,fsync 2> /dev/null || fail "fsync of a file that was read"
rm $N/fill || fail "rm on the full volume"
rm -r ${N:?}/[0-9]* || fail "rm of the files that were read"
sync || fail "sync after rm"
um; rw; echo ATIME-FULL-OK; um' "$1/a.img"
  want "$1" ATIME-FULL-OK
  fsck_clean "$1" "$1/a.img" ""
  detail="20000 files read, $(found "$1/vm.log" 'used=.*')"
}

# The accounting itself, with many threads on the host. The program must also
# find the fault of a version that reserves nothing.
space_model() { # CASEDIR
  "${CC:-gcc}" -O2 -Wall -Wextra -Werror -pthread "$here/space-model.c" -o "$1/space-model"
  "$1/space-model" > "$1/log" 2>&1 < /dev/null || reasons+=("$(tail -1 "$1/log")")
  ! "$1/space-model" check-only > "$1/check-only" 2>&1 < /dev/null \
    || reasons+=("the program does not notice a missing reservation")
  detail=$(tail -1 "$1/log")
}

lifecycle() { # freeze, remount and unmount with dirty pages
  "$nxfs" mkfs "$1/a.img" 40960 --force --lz4 > /dev/null
  run_guest "$1" 'head -c 30000000 /dev/urandom > /tmp/r
rw commit=60
data freeze $N /dev/vda
mkdir $N/open; mount -o remount,rw,discard $N || fail "remount with an open batch"
rmdir $N/open || fail "a change before a remount"
cp /tmp/r $N/r1; mount -o remount,ro $N || fail "remount ro"
{ echo x > $N/no; } 2> /dev/null && fail "a write on a read-only mount"
drop; cmp /tmp/r $N/r1 || fail "after remount ro"
um; mount -t nxfs -o ro /dev/vda $N; cmp /tmp/r $N/r1 || fail "after umount"
um; rw commit=60
cp /tmp/r $N/r2; um; rw commit=60
cmp /tmp/r $N/r2 || fail "umount with dirty pages"
exec 3> $N/held; echo held >&3
mount -o remount,ro $N 2> /dev/null && fail "remount ro with a writer"
exec 3>&-
mount -o remount,ro $N || fail "second remount ro"
mount -o remount,rw,sync $N || fail "remount rw"
cp /tmp/r $N/r3; mount -o remount,ro $N || fail "remount ro after sync"
mount -o remount,rw,async $N || fail "remount async"
cp $N/r3 $N/r4; rm $N/r3; sync
list; um' "$1/a.img"
  want "$1" FREEZE-OK
  fsck_clean "$1" "$1/a.img"
  same_through_fuse "$1" "$1/a.img"
  detail="$(wc -l < "$1/vm.txt") files as through FUSE"
}

abort() { # MODE CASEDIR
  local mode=$1 cdir=$2
  "$nxfs" mkfs "$cdir/a.img" 32768 --force --lz4 > /dev/null
  run_guest "$cdir" "rw commit=60
data abort-data \$N $mode
grep \$N /proc/mounts | sed 's/^/MOUNT /'
um
rw; ls -l \$N; um" "$cdir/a.img"
  want "$cdir" "ABORT-DATA-OK mode=$mode"
  [ "$mode" = writeback ] || want "$cdir" " nxfs ro,"
  fsck_clean "$cdir" "$cdir/a.img"
  detail="mode $mode"
}

# The shutdown call of Linux: 0 writes all, 1 commits without the pages, 2 drops
# what is not committed. After each: changes fail, nothing hangs (the first
# freezes the volume meanwhile), and a new mount has what it must.
shutdown() { # CASEDIR
  "$nxfs" mkfs "$1/a.img" 32768 --force --lz4 > /dev/null
  run_guest "$1" 'head -c 3000000 /dev/urandom > /tmp/r
for how in 0 1 2; do
  rw commit=60
  mkdir $N/old$how; cp /tmp/r $N/old$how/f; sync
  mkdir $N/new$how; cp /tmp/r $N/new$how/f
  [ $how != 1 ] || { mkdir $N/sizes; data sizes $N/sizes write; }
  data shutdown $N $how
  grep -q " $N nxfs ro," /proc/mounts || fail "$how: still read-write"
  mkdir $N/more 2> /dev/null && fail "$how: a change after it"
  { echo x >> $N/old$how/f; } 2> /dev/null && fail "$how: a write after it"
  touch -c $N/old$how/f 2> /dev/null && fail "$how: times after it"
  fstrim $N 2> /dev/null && fail "$how: a trim after it"
  sync; data shutdown $N $how again
  um; rw commit=60
  cmp /tmp/r $N/old$how/f || fail "$how: data from before"
  case $how in
    0) cmp /tmp/r $N/new0/f || fail "0: new data" ;;
    1) [ -e $N/new1/f ] || fail "1: a new name"
       data sizes $N/sizes verify || fail "1: a size without its data" ;;
    2) [ ! -e $N/new2 ] || fail "2: a name that was not committed" ;;
  esac
  um
done
echo SHUTDOWN-OK' "$1/a.img"
  want "$1" SHUTDOWN-OK
  fsck_clean "$1" "$1/a.img"
  detail="with everything, with the names, with nothing"
}

# The device is taken away under the mount: reads and changes fail, also of what is in
# the cache, and nothing hangs. The kernel writes everything before, as this removal is
# an orderly one. With the device back, a new mount has it. A sent stream that is complete
# in memory ends without an error, and a check does not take failed reads for damage.
device_gone() { # CASEDIR
  "$nxfs" mkfs "$1/a.img" 32768 --force --lz4 > /dev/null
  GUEST_FILES="$(program_files)" run_guest "$1" 'use_program
head -c 3000000 /dev/urandom > /tmp/r
dev=$(basename $(readlink -f /sys/block/vda/device))
for how in ro rw; do
  [ $how = ro ] || rw commit=60
  [ $how = rw ] || { rw; head -c 80000 /tmp/r > $N/small; /nxfs snapshot --mount $N snap --read-only || fail snapshot; cp /tmp/r $N/first; um; mount -t nxfs -o ro /dev/vda $N; }
  [ $how = ro ] || { cp /tmp/r $N/new; mkdir $N/dir; }
  exec 3< $N/first
  head -c 5000 <&3 | cmp - /tmp/r -n 5000 || fail "$how: read before"
  rm -f /tmp/ready /tmp/go /tmp/ended
  ( /vm-rw-snap ends $N 257 80000 && : > /tmp/ended ) & ends=$!
  while [ ! -e /tmp/ready ] && kill -0 $ends 2> /dev/null; do usleep 100000; done
  [ -e /tmp/ready ] || fail "$how: no stream"
  ( while /nxfs fsck --online $N > /tmp/report 2> /tmp/cerr; do :; done ) &
  checks=$!; sleep 1
  echo $dev > /sys/bus/virtio/drivers/virtio_blk/unbind || fail unbind
  wait $checks
  grep -q "^CORRUPT" /tmp/report && { cat /tmp/report; fail "$how: failed reads were reported as damage"; }
  grep -q "os error 5" /tmp/cerr || { cat /tmp/cerr; fail "$how: how the check ended"; }
  : > /tmp/go; wait $ends
  [ -e /tmp/ended ] || fail "$how: a stream or report that was complete did not end well"
  cat <&3 > /dev/null 2>&1 && fail "$how: an open file was read"
  exec 3<&-
  cat $N/first > /dev/null 2>&1 && fail "$how: a file was read"
  sync $N/first 2> /dev/null && fail "$how: fsync after it"
  mkdir $N/more 2> /dev/null && fail "$how: a change after it"
  { echo x >> $N/first; } 2> /dev/null && fail "$how: a write after it"
  sync; um
  echo $dev > /sys/bus/virtio/drivers/virtio_blk/bind || fail bind
  while [ ! -b /dev/vda ]; do usleep 100000; done
done
rw; for f in first new; do cmp /tmp/r $N/$f || fail "$f"; done
[ -d $N/dir ] || fail "the new folder"
um; echo GONE-OK' "$1/a.img"
  want "$1" GONE-OK
  fsck_clean "$1" "$1/a.img"
  detail="read-only and read-write, then back again"
}

# fstrim: the image gets smaller, calls that make no sense are refused, and with one
# trim after the other during a workload nothing is lost.
trim() { # CASEDIR
  local before after
  "$nxfs" mkfs "$1/a.img" 65536 --force --lz4 > /dev/null
  run_guest "$1" 'rw commit=1; head -c 8000000 /dev/urandom > /tmp/r
for i in 1 2 3 4 5 6 7 8 9 10 11 12; do cp /tmp/r $N/f$i || fail cp; done; sync
rm $N/f[2-9] $N/f1[0-2]; for i in 1 2 3 4 5 6; do mkdir $N/d$i; sync; done; um' "$1/a.img"
  before=$(du -k "$1/a.img" | cut -f1)
  run_guest "$1" 'rw commit=1; head -c 8000000 /dev/urandom > /tmp/r
fstrim -v $N || fail fstrim
fstrim -o 1000000000000 $N 2> /dev/null && fail "a start behind the end"
fstrim -o $((65530 * 4096)) $N 2> /dev/null && fail "a start in the last labels"
fstrim -o $((65510 * 4096)) $N || fail "the last blocks"
fstrim -l 100 $N 2> /dev/null && fail "less than a block"
fstrim -m 2G $N 2> /dev/null && fail "a least length that no run can have"
fstrim -v -m 1G $N | grep -q ": 0 bytes" || fail "runs shorter than the least length"
um; rw commit=1; [ "$(stat -c %s $N/f1)" = 8000000 ] || fail f1; cat $N/f1 > /dev/null || fail "read f1"
cp /tmp/r $N/r || fail "cp r"
( n=0; while [ ! -e /tmp/stop ]; do fstrim $N || { echo "TRIM-BAD"; break; }; n=$((n+1)); done; echo "TRIMS $n" ) &
data workload $N 7 '"$ops"'
: > /tmp/stop; wait
cmp /tmp/r $N/r || fail r
mkdir /tmp/m; mount -t nxfs -o norecovery /dev/vda /tmp/m 2> /dev/null && fail "norecovery beside a writable mount"
um; mount -t nxfs -o norecovery /dev/vda $N 2> /dev/null && fail "norecovery without ro"
blockdev --setro /dev/vda || fail setro
mount -t nxfs -o norecovery /dev/vda $N || fail "norecovery on a write-protected device"
grep -q " $N nxfs ro," /proc/mounts || fail "not read-only: $(grep $N /proc/mounts)"
cmp /tmp/r $N/r || fail "r on a write-protected device"
um; blockdev --setrw /dev/vda || fail setrw
mount -t nxfs -o ro,norecovery /dev/vda $N || fail "ro,norecovery"
mount -o remount,rw,norecovery $N 2> /dev/null && fail "norecovery with remount,rw"
fstrim $N 2> /dev/null && fail "read-only"
cmp /tmp/r $N/r || fail "r after a new mount"
list; um' "$1/a.img"
  after=$(du -k "$1/a.img" | cut -f1)
  want "$1" "WORKLOAD-OK ops=$ops"; want "$1" "TRIMS"
  ! grep -q TRIM-BAD "$1/vm.log" || reasons+=("a trim failed")
  [ "$before" -gt 90000 ] && [ "$after" -lt 60000 ] || reasons+=("image: $before KiB, then $after KiB")
  fsck_clean "$1" "$1/a.img"
  same_through_fuse "$1" "$1/a.img"
  detail="$before KiB, then $after KiB; $(found "$1/vm.log" 'TRIMS [0-9]+') during $ops operations"
}

# With the option "discard", the image gets smaller without fstrim, while the volume is
# in use, and nothing is lost.
discard() { # CASEDIR
  local size
  "$nxfs" mkfs "$1/a.img" 65536 --force --lz4 > /dev/null
  run_guest "$1" 'rw commit=1,discard; head -c 8000000 /dev/urandom > /tmp/r
for i in 1 2 3 4 5 6 7 8 9 10 11 12; do cp /tmp/r $N/f$i || fail cp; done; sync
rm $N/f[2-9] $N/f1[0-2]
data workload $N 7 '"$ops"'
for i in 1 2 3 4 5 6; do mkdir $N/d$i; sync; done; sleep 2
cmp /tmp/r $N/f1 || fail f1
um; mount -t nxfs -o ro /dev/vda $N; cmp /tmp/r $N/f1 || fail "f1 after a new mount"
list; um' "$1/a.img"
  size=$(du -k "$1/a.img" | cut -f1)
  want "$1" "WORKLOAD-OK ops=$ops"
  [ "$size" -lt 60000 ] || reasons+=("image: $size KiB")
  fsck_clean "$1" "$1/a.img"
  same_through_fuse "$1" "$1/a.img"
  detail="$size KiB after $ops operations"
}

# Another subvolume than the default one: what was asked for, or an error. All mounts of
# a volume have one superblock, so a second mount cannot show another subvolume.
subvol() { # CASEDIR
  local id
  "$nxfs" mkfs "$1/a.img" 16384 --force --lz4 > /dev/null
  "$nxfs" write "$1/a.img" /f old > /dev/null
  "$nxfs" snapshot "$1/a.img" snap > /dev/null
  "$nxfs" snapshot "$1/a.img" fixed --read-only > /dev/null
  "$nxfs" write "$1/a.img" /f new > /dev/null
  id=$("$nxfs" subvols "$1/a.img" | grep -w snap | grep -oE '[0-9]+' | head -1)
  run_guest "$1" 'try() { mount -t nxfs -o "$1" /dev/vda ${2:-$N} 2> /dev/null; }
shows() { [ "$(cat ${2:-$N}/f)" = "$1" ] || fail "content is not $1"; }
opts() { grep " $N " /proc/mounts; }
mkdir /mnt/2
rw subvol=snap; shows old; opts | grep -q ",subvol=snap" || fail "no option in $(opts)"
echo changed > $N/f; echo more > $N/g
# The same one again, and no other one.
for o in subvol=snap subvolid='"$id"' subvol=snap,subvol=snap; do
  try $o /mnt/2 || fail "second mount with $o"; shows changed /mnt/2; umount /mnt/2
done
for o in rw subvolid=256 subvol=fixed subvol=none subvol=Snap; do
  try $o /mnt/2 && fail "second mount with $o"
done
for o in subvolid=256 subvol=fixed subvol=none; do
  try remount,rw,$o && fail "remount with $o"
done
echo again >> $N/g || fail "a refused remount changed something"
try remount,ro,subvol=snap || fail "remount,ro"; try remount,rw || fail "remount,rw"
data workload $N 7 1000
um
rw subvolid=0'"$id"'; shows changed; opts | grep -q ",subvolid='"$id"'" || fail "no option in $(opts)"
try remount,ro,subvolid='"$id"' || fail "remount by number"; list; um
rw; shows new; [ -e $N/g ] && fail "g in the default subvolume"
opts | grep -q subvol && fail "option in $(opts)"
try subvolid=256 /mnt/2 || fail "the default one by number"; umount /mnt/2
try subvol=snap /mnt/2 && fail "snap beside the default one"
um
# (mount changes to read-only by itself where it has to.)
/vm-rw-meta mount-rw /dev/vda $N subvol=fixed > /dev/null 2>&1 && fail "fixed is writable"
try subvol=fixed || fail fixed; shows old; opts | grep -q " ro," || fail "fixed: $(opts)"
try remount,rw; opts | grep -q " ro," || fail "fixed after remount,rw: $(opts)"
(: > $N/new) 2> /dev/null && fail "fixed can be written"
um
for o in subvol=none subvol= subvol subvolid=0 subvolid=1 subvolid=x subvolid=99999 subvolid=0x101 \
    subvol=snap,subvolid='"$id"' subvolid='"$id"',subvol=snap subvol=snap,subvol=fixed \
    subvolid=256,subvolid='"$id"'; do
  try $o && fail "mounted with $o"
done
dmesg | grep -q "there is no such subvolume" || fail "no reason in the log"' "$1/a.img"
  want "$1" "WORKLOAD-OK ops=1000"
  fsck_clean "$1" "$1/a.img"
  same_through_fuse "$1" "$1/a.img" -o subvol=snap
  detail="by name and by number, $(wc -l < "$1/vm.txt") files as through FUSE"
}

# File handles: while the inodes are in memory, after they left it, after a new mount,
# in another boot, and in a snapshot, where the same numbers are other files.
handles() { # CASEDIR
  "$nxfs" mkfs "$1/a.img" 16384 --force --lz4 > /dev/null
  run_guest "$1" 'rw commit=1; handles make $N $N/saved; drop; handles check $N $N/saved
data workload $N 7 1000; handles check $N $N/saved
um; rw; handles check $N $N/saved; um' "$1/a.img"
  want "$1" "HANDLES-OK make 81"
  [ "$(grep -c 'HANDLES-OK check 81' "$1/vm.log")" = 3 ] || reasons+=("a check is missing")
  "$nxfs" snapshot "$1/a.img" snap > /dev/null
  run_guest "$1" 'rw; handles check $N $N/saved; um
rw subvol=snap; ls -lR $N > /dev/null; handles stale $N $N/saved; list; um' "$1/a.img"
  want "$1" "HANDLES-OK check 81"; want "$1" "HANDLES-OK stale 81"
  fsck_clean "$1" "$1/a.img"
  same_through_fuse "$1" "$1/a.img" -o subvol=snap
  detail="81 files and directories"
}

# Handles of files that others make, move and delete at the same time.
handles_race() { # CASEDIR
  "$nxfs" mkfs "$1/a.img" 32768 --force --lz4 > /dev/null
  run_guest "$1" 'rw commit=1; handles race $N 25
echo 1 > /sys/module/nxfs/parameters/no_stack; handles race $N 15
list; um' "$1/a.img"
  [ "$(grep -c 'HANDLES-OK race' "$1/vm.log")" = 2 ] || reasons+=("a race is missing")
  # (Some of the files that were deleted last can be there: pending is fine.)
  fsck_clean "$1" "$1/a.img" ""
  same_through_fuse "$1" "$1/a.img"
  detail=$(grep -a -o 'changed [0-9]* times\|found [0-9]*' "$1/vm.log" | paste -sd' ' || true)
}

# chattr +i and +a: what they forbid, also after a new mount and in a snapshot.
file_flags() { # CASEDIR
  "$nxfs" mkfs "$1/a.img" 16384 --force --lz4 > /dev/null
  run_guest "$1" 'rw commit=1; flags make $N; drop; flags check $N; um
rw; flags check $N; list; um' "$1/a.img"
  want "$1" "FLAGS-OK make"
  same_through_fuse "$1" "$1/a.img"
  # The FUSE program as root: it obeys them by itself, on this volume and on a new one.
  "$nxfs" mkfs "$1/b.img" 16384 --force --lz4 > /dev/null
  GUEST_FILES="$(program_files)" run_guest "$1" 'use_program
export THROUGH_FUSE=1
through_fuse() { # DEVICE OPTIONS COMMAND...: as root
  dev=$1; opts=$2; shift 2
  /nxfs mount $dev $N -o $opts > /tmp/fuse.log 2>&1 & pid=$!
  i=0; until grep -q " $N fuse" /proc/mounts; do
    i=$((i + 1)); [ $i -lt 100 ] || { cat /tmp/fuse.log; fail "mount through FUSE"; }; sleep 0.1
  done
  for c; do flags $c $N; done
  umount $N && wait $pid || { cat /tmp/fuse.log; fail "umount of FUSE"; }
}
through_fuse /dev/vda rw check
through_fuse /dev/vdb rw make check
through_fuse /dev/vdb writeback check
through_fuse /dev/vdb rw check clear' "$1/a.img" "$1/b.img"
  want "$1" "FLAGS-OK check (FUSE)"
  want "$1" "FLAGS-OK make (FUSE)"
  want "$1" "FLAGS-OK clear (FUSE)"
  fsck_clean "$1" "$1/b.img"
  "$nxfs" snapshot "$1/a.img" snap > /dev/null
  run_guest "$1" 'rw; flags clear $N; um; rw subvol=snap; flags clear $N; um' "$1/a.img"
  [ "$(grep -c 'FLAGS-OK clear' "$1/vm.log" || true)" = 2 ] || reasons+=("clear is missing")
  fsck_clean "$1" "$1/a.img"
  detail="$(found "$1/vm.log" 'FLAGS-OK.*')"
}

# The option compress: new data only, given and taken back while mounted, and refused by a
# volume that was made without LZ4.
compress_option() { # CASEDIR
  "$nxfs" mkfs "$1/a.img" 16384 --force --lz4 > /dev/null
  "$nxfs" mkfs "$1/b.img" 16384 --force > /dev/null
  run_guest "$1" 'opts() { grep " $N " /proc/mounts; }
free() { sync; stat -f -c %f $N; }
fill() { # NAME: a file of 4 MiB; "taken": the blocks it has taken
  taken=$(free); yes "the same line again" | head -c 4194304 > $N/$1; taken=$((taken - $(free)))
}
rw compress; opts | grep -q ",compress" || fail "no option in $(opts)"
fill a; [ $taken -lt 300 ] || fail "a takes $taken blocks"
mount -o remount,nocompress $N || fail "remount,nocompress"
opts | grep -q compress && fail "option in $(opts)"
fill b; [ $taken -ge 1000 ] || fail "b takes $taken blocks"
mount -o remount,compress $N || fail "remount,compress"
mount -o remount,ro $N || fail "remount,ro"; mount -o remount,rw $N || fail "remount,rw"
opts | grep -q ",compress" || fail "the option is lost: $(opts)"
fill c; [ $taken -lt 300 ] || fail "c takes $taken blocks"
drop; cmp $N/a $N/b && cmp $N/a $N/c || fail "content"
data workload $N 11 1000
um
mount -t nxfs -o compress /dev/vdb $N 2> /dev/null && fail "compress without --lz4"
mount -t nxfs /dev/vdb $N || fail "mount b"
mount -o remount,compress $N 2> /dev/null && fail "remount,compress without --lz4"
opts | grep -q compress && fail "option in $(opts)"
fill a; [ $taken -ge 1000 ] || fail "without LZ4 a takes $taken blocks"; um
echo COMPRESS-OK' "$1/a.img" "$1/b.img"
  want "$1" COMPRESS-OK
  fsck_clean "$1" "$1/a.img"
  fsck_clean "$1" "$1/b.img"
  detail="3 files of 4 MiB, one of them not compressed"
}

# Snapshots of the mounted volume, taken and deleted by the program and while files are
# written; then each one that is left, and what stays free when all are gone.
snapshots() { # CASEDIR
  "$nxfs" mkfs "$1/a.img" 65536 --force --lz4 > /dev/null
  GUEST_FILES="$(program_files)" VM_TIMEOUT=300 run_guest "$1" 'use_program
rw commit=1; snap calls $N; echo old > $N/f
/nxfs snapshot --mount $N by-name --read-only || fail "nxfs snapshot"
echo new > $N/f
/nxfs subvols --mount $N | grep -q "read-only .*by-name" || fail "nxfs subvols"
/nxfs snapshot --mount $N by-name 2>&1 | grep -q "File exists" || fail "a second by-name"
/nxfs delete-subvol --mount $N 256 2>&1 | grep -q "is currently mounted" || fail "delete 256"
/nxfs fsck --online $N > /tmp/report 2>&1 || { cat /tmp/report; fail "nxfs fsck --online"; }
um; mount -t nxfs -o ro,subvol=by-name /dev/vda $N || fail "mount by-name"
[ "$(cat $N/f)" = old ] || fail "by-name is not old"
/nxfs snapshot --mount $N no 2>&1 | grep -q "Read-only" || fail "snapshot of a read-only mount"
/nxfs subvols --mount $N > /dev/null || fail "list on a read-only mount"
um; rw commit=1
/nxfs delete-subvol --mount $N by-name || fail "nxfs delete-subvol"
snap load $N 40 /tmp/names
um; for s in $(cat /tmp/names); do
  mount -t nxfs -o ro,subvol=$s /dev/vda $N || fail "mount $s"; snap check $N $s; um
done
rw commit=1; rm -r $N/w
/nxfs subvols --mount $N | sed "s/.* //" > /tmp/all
for s in $(grep "^s[0-9]" /tmp/all); do /nxfs delete-subvol --mount $N $s || fail "delete $s"; done
i=0; until [ $(($(stat -f -c "%b - %f" $N))) -lt 3000 ]; do
  i=$((i + 1)); [ $i -lt 60 ] || fail "the space does not come back: $(stat -f $N)"; sleep 1
done; echo "SPACE-OK after $i s"
um' "$1/a.img"
  want "$1" "SNAP-OK calls"; want "$1" "SNAP-OK load"; want "$1" "SPACE-OK"
  [ "$(grep -c 'SNAP-OK check' "$1/vm.log" || true)" = 12 ] || reasons+=("a check is missing")
  fsck_clean "$1" "$1/a.img"
  detail="$(found "$1/vm.log" 'load: .*')"
}

# With POSIX ACLs the VFS leaves the umask to the file system.
umask_applied() { # CASEDIR
  "$nxfs" mkfs "$1/a.img" 4096 --force --lz4 > /dev/null
  run_guest "$1" 'rw commit=1
for m in 022 077 000; do
  umask $m; mkdir $N/$m; cd $N/$m
  : > f; touch t; mkdir d; mkfifo p; mknod c c 1 3; ln -s f s
  mkdir -m 777 e
  chmod 666 t
  echo "MODES $m $(stat -c %a . f t d p c s e | tr "\n" " ")"
  cd /
done
um' "$1/a.img"
  want "$1" 'MODES 022 755 644 666 755 644 644 777 777'
  want "$1" 'MODES 077 700 600 666 700 600 600 777 777'
  want "$1" 'MODES 000 777 666 666 777 666 666 777 777'
  fsck_clean "$1" "$1/a.img"
  detail="files, directories, FIFOs and devices with 3 umasks"
}

fsync_readonly() { # CASEDIR
  "$nxfs" mkfs "$1/a.img" 4096 --force --lz4 > /dev/null
  run_guest "$1" 'rw commit=60; data fsync-readonly $N; um' "$1/a.img"
  want "$1" FSYNC-READONLY-OK
  fsck_clean "$1" "$1/a.img"
  detail="lost data, then remount,ro and sysrq-u"
}

# Each change of names is durable when it returns: after each one, a copy of
# the device as it is then goes to the second disk.
dirsync() { # CASEDIR
  local cdir=$1 i names
  "$nxfs" mkfs "$cdir/a.img" 4096 --force --lz4 > /dev/null
  truncate -s 160M "$cdir/copies.img"
  run_guest "$cdir" "rw commit=600,dirsync
k=0
# A commit in the background (it frees deleted files) can come in the middle of
# reading the disk: only what two reads in a row agree on is one state of it.
disk() { dd if=/dev/vda of=/tmp/\$1 bs=16M iflag=direct 2> /dev/null || fail dd; }
copy() {
  disk a; disk b
  until cmp -s /tmp/a /tmp/b; do mv /tmp/b /tmp/a; disk b; done
  dd if=/tmp/b of=/dev/vdb bs=16M seek=\$k oflag=direct 2> /dev/null || fail dd
  k=\$((k + 1))
}
grep -q dirsync /proc/mounts || fail 'no dirsync'
cd \$N; copy
mkdir d; copy
mkdir d/sub; copy
: > d/f; copy
ln d/f d/g; copy
mv d/g g; copy
ln -s x d/s; copy
mkfifo d/p; copy
rmdir d/sub; copy
rm d/f; copy
cd /; um" "$cdir/a.img" "$cdir/copies.img"
  i=0
  for names in '' 'd ' 'd d/sub ' 'd d/f d/sub ' 'd d/f d/g d/sub ' 'd d/f d/sub g ' \
    'd d/f d/s d/sub g ' 'd d/f d/p d/s d/sub g ' 'd d/f d/p d/s g ' 'd d/p d/s g '; do
    dd if="$cdir/copies.img" of="$cdir/copy.img" bs=16M skip=$i count=1 2> /dev/null
    fsck_clean "$cdir" "$cdir/copy.img" ""
    fuse_mount "$cdir/copy.img" || { reasons+=("copy $i: no mount"); break; }
    [ "$(cd "$w/mnt" && find . -mindepth 1 | sed 's,^\./,,' | LC_ALL=C sort | tr '\n' ' ')" = "$names" ] \
      || reasons+=("after change $i: $(ls -R "$w/mnt" | tr '\n' ' '), not '$names'")
    fuse_umount
    i=$((i + 1))
  done
  fsck_clean "$cdir" "$cdir/a.img"
  detail="$((i - 1)) changes, each durable when it returned"
}

append_full() { # CASEDIR
  "$nxfs" mkfs "$1/a.img" 4096 --force --lz4 > /dev/null
  run_guest "$1" 'rw commit=1; data append-full $N 150; rm $N/log; um' "$1/a.img"
  want "$1" APPEND-FULL-OK
  fsck_clean "$1" "$1/a.img" ""
  detail="3 writers with O_APPEND, $(found "$1/vm.log" 'rounds=.*') writes"
}

scattered() { # CASEDIR
  "$nxfs" mkfs "$1/a.img" 131072 --force --lz4 > /dev/null
  run_guest "$1" 'rw commit=300; data scattered $N 30000; um' "$1/a.img"
  want "$1" SCATTERED-OK
  fsck_clean "$1" "$1/a.img"
  detail="$(found "$1/vm.log" 'pages=.*') far apart, twice, without memory that may be refused"
}

# Names that lead to inodes with a damaged link count.
link_count() { # CASEDIR
  local f ino
  "$nxfs" mkfs "$1/a.img" 4096 --force --lz4 > /dev/null
  fuse_mount "$1/a.img"
  for f in zero low good; do head -c 100 /dev/zero | tr '\0' o > "$w/mnt/$f"; done
  mkdir "$w/mnt/zerodir"
  ln "$w/mnt/low" "$w/mnt/low2"
  # A directory has 2 links: one less twice.
  ino=$(cd "$w/mnt" && stat -c %i zero low zerodir zerodir)
  fuse_umount
  for f in $ino; do
    python3 "$here/corrupt.py" target "$1/a.img" "$1/b.img" --damage link_count \
      --ino "$f" >> "$1/host.log" < /dev/null || reasons+=("corrupt.py")
    mv "$1/b.img" "$1/a.img"
  done
  "$nxfs" fsck "$1/a.img" > "$1/fsck-before.log" 2>&1 < /dev/null \
    && reasons+=("fsck finds nothing")
  [ "$(grep -cE 'nlink [01] but [12] links found' "$1/fsck-before.log")" = 3 ] \
    || reasons+=("fsck does not tell of 3 link counts")
  run_guest "$1" 'rw commit=1; data link-count $N; um' "$1/a.img"
  want "$1" LINK-COUNT-OK
  # Its last counted link gone, the inode of low2 went with it: repair says so.
  "$nxfs" repair "$1/a.img" > "$1/repair.log" 2>&1 < /dev/null && reasons+=("nothing lost")
  [ "$(grep -c '^LOST: ' "$1/repair.log")" = 1 ] && grep -q '^LOST: "low2" in directory / ' \
    "$1/repair.log" && grep -q 'the volume is in order' "$1/repair.log" || reasons+=("repair")
  fsck_clean "$1" "$1/a.img" ""
  fuse_mount "$1/a.img"
  [ "$(stat -c '%h %s' "$w/mnt/zero")" = "1 100" ] || reasons+=("not repaired: zero")
  [ "$(stat -c %h "$w/mnt/zerodir")" = 2 ] || reasons+=("not repaired: zerodir")
  fuse_umount
  detail="refused, and repaired by nxfs repair"
}

forced_release() { # CASEDIR
  "$nxfs" mkfs "$1/a.img" 16384 --force --lz4 > /dev/null
  run_guest "$1" 'rw commit=1; data forced-release $N /dev/vda; um' "$1/a.img"
  want "$1" FORCED-RELEASE-OK
  fsck_clean "$1" "$1/a.img"
  detail="space of files deleted before, closed during and after a forced read-only time"
}

# A partition can end in the middle of a block; FUSE mounts such a volume, too.
odd_size() { # CASEDIR
  "$nxfs" mkfs "$1/a.img" 4096 --force --lz4 > /dev/null
  truncate -s +512 "$1/a.img"
  run_guest "$1" 'rw commit=1; echo odd > $N/f; um; rw; [ "$(cat $N/f)" = odd ] || fail read; um' "$1/a.img"
  fsck_clean "$1" "$1/a.img"
  detail="16 MiB and 512 bytes"
}

# Writeback of files whose extent items cannot be read fails after write() and
# close() succeeded. No fsync asks for the error: the kernel log must tell of it.
lost_write() { # CASEDIR
  local i leaf
  "$nxfs" mkfs "$1/a.img" 16384 --force > /dev/null
  fuse_mount "$1/a.img"
  for i in $(seq 1 1500); do head -c 9000 /dev/zero | tr '\0' a > "$w/mnt/f$i"; done
  fuse_umount
  # A leaf in the middle: it has only data. (Without one about nodes, no commit works.)
  leaf=$(python3 "$here/corrupt.py" list "$1/a.img" --json < /dev/null | python3 -c '
import json, sys
nodes = json.load(sys.stdin)["nodes"]
leaves = [n["block"] for n in nodes if n["tree_name"] == "extent" and n["level"] == 0]
print(leaves[len(leaves) // 2])')
  python3 "$here/corrupt.py" target "$1/a.img" "$1/b.img" --tree extent --role leaf --block "$leaf" \
    --damage crc --no-fallback > "$1/host.log" < /dev/null || reasons+=("corrupt.py")
  run_guest "$1" 'rw commit=1
head -c 9000 /dev/zero | tr "\0" b > /tmp/b
for i in $(seq 1 5 1500); do dd if=/tmp/b of=$N/f$i conv=notrunc bs=9000 2> /dev/null; done
sync; um; mount -t nxfs /dev/vda $N || fail mount
lost=0
for i in $(seq 1 5 1500); do cmp -s $N/f$i /tmp/b || lost=$((lost + 1)); done
# (The commit can meet the leaf before a write does: then all is lost at once.)
um; told=$(dmesg | grep -cE "nxfs.*(data lost|changes could not be written)")
[ $lost -gt 0 ] || fail "nothing was lost: the test is wrong"
[ $told -gt 0 ] || fail "$lost files lost what was written, and the log says nothing"
echo "LOST-WRITE-OK lost=$lost"' "$1/b.img"
  detail="$(found "$1/vm.log" 'lost=.*')"
}

# Data that is lost while a snapshot is made: it says so once, and creates nothing. (Here
# a leaf with the extents of one file is damaged, which no commit needs.)
snapshot_lost() { # CASEDIR
  local leaf
  "$nxfs" mkfs "$1/a.img" 16384 --force > /dev/null
  fuse_mount "$1/a.img"
  python3 -c '
import os, sys
fd = os.open(sys.argv[1], os.O_CREAT | os.O_WRONLY)
for i in range(3000):
    os.pwrite(fd, b"a" * 4096, i * 8192)' "$w/mnt/f"
  fuse_umount
  leaf=$(python3 "$here/corrupt.py" list "$1/a.img" --json < /dev/null | python3 -c '
import json, sys
nodes = json.load(sys.stdin)["nodes"]
leaves = [n["block"] for n in nodes if n["tree_name"] == "fs" and n["level"] == 0]
print(leaves[len(leaves) // 2])')
  python3 "$here/corrupt.py" target "$1/a.img" "$1/b.img" --tree fs --role leaf --block "$leaf" \
    --damage crc --no-fallback > "$1/host.log" < /dev/null || reasons+=("corrupt.py")
  GUEST_FILES="$(program_files)" run_guest "$1" 'use_program; rw commit=60
dd if=/dev/zero of=$N/f bs=1M count=23 conv=notrunc 2> /dev/null || fail "the write"
/nxfs snapshot --mount $N s > /tmp/err 2>&1 && fail "a snapshot without the lost data"
grep -q "Input/output.*since the last snapshot" /tmp/err || { cat /tmp/err; fail "the wrong error"; }
/nxfs subvols --mount $N | grep -q " s$" && fail "there is a snapshot"
grep -q " $N nxfs rw" /proc/mounts || fail "the mount has ended"
/nxfs snapshot --mount $N s || fail "the second snapshot"
/nxfs subvols --mount $N | grep -q " s$" || fail "no second snapshot"
um; [ "$(dmesg | grep -c "data lost")" -gt 0 ] || fail "nothing was lost: the test is wrong"' "$1/b.img"
  detail="the error once, then a snapshot"
}

# Backups of a mounted volume, while it is written: a whole one and one with the changes,
# received on a second volume. Both must have what the snapshots have.
send_mounted() { # CASEDIR
  "$nxfs" mkfs "$1/a.img" 65536 --force --lz4 > /dev/null
  "$nxfs" mkfs "$1/b.img" 65536 --force --lz4 > /dev/null
  GUEST_FILES="$(program_files)" VM_TIMEOUT=300 run_guest "$1" 'use_program
look() { # DEVICE NAME: all but the blocks and the numbers of the files
  mount -t nxfs -o ro,subvol=$2 $1 $N || fail "mount $2 of $1"
  /listing.sh $N | sed "s/ [0-9]* [0-9]*|\([^|]*\)$/|\1/" > "/tmp/$2.${1##*/}" || fail listing; um
}
rw commit=1
for i in $(seq 1 400); do mkdir -p $N/d$((i % 7)); head -c $((i * 311)) /dev/urandom > $N/d$((i % 7))/f$i; done
dd if=/dev/urandom of=$N/big bs=1M count=30 2> /dev/null
ln $N/big $N/d1/hard; ln -s big $N/soft; mkfifo $N/fifo; chmod 640 $N/big; truncate -s 9M $N/holes
/nxfs snapshot --mount $N one --read-only || fail one
( i=0; while [ ! -e /tmp/stop ]; do i=$((i + 1)); dd if=/dev/urandom of=$N/w$((i % 5)) bs=64k count=40 2> /dev/null; rm -f $N/w$(((i + 2) % 5)); done; echo $i > /tmp/rounds ) &
/nxfs send --mount $N one -o - > /tmp/one || fail "send one"
rm -r $N/d3; mv $N/d1/f8 $N/d2/moved; echo more >> $N/big; chown 5 $N/d2; rm $N/fifo; echo x > $N/fifo
/nxfs snapshot --mount $N two --read-only || fail two
/nxfs send --mount $N two --parent one --lz4 -o /tmp/two || fail "send two"
/nxfs send --mount $N two -o - 2> /tmp/err | { head -c 100000 > /dev/null; /nxfs delete-subvol --mount $N two 2>&1 | grep -q "being sent" || echo BAD > /tmp/bad; }
[ ! -e /tmp/bad ] || fail "a snapshot that is being sent was deleted"
/nxfs send --mount $N 256 -o - > /dev/null 2>&1 && fail "a writable subvolume was sent"
touch /tmp/stop; wait; um
/nxfs receive /dev/vdb -i /tmp/one || fail "receive one"
/nxfs receive /dev/vdb -i /tmp/two || fail "receive two"
for s in one two; do
  look /dev/vda $s; look /dev/vdb $s
  [ $(wc -l < /tmp/$s.vda) -gt 300 ] || fail "the list of $s is short"
  cmp /tmp/$s.vda /tmp/$s.vdb || { diff /tmp/$s.vda /tmp/$s.vdb | head -5; fail "$s differs"; }
done
echo "SENT-OK $(stat -c %s /tmp/one) and $(stat -c %s /tmp/two) bytes, $(cat /tmp/rounds) rounds of writes"' "$1/a.img" "$1/b.img"
  want "$1" "SENT-OK"
  fsck_clean "$1" "$1/a.img"; fsck_clean "$1" "$1/b.img"
  detail="$(found "$1/vm.log" 'SENT-OK.*')"
}

# `nxfs fsck --online` while files are written: no false finding, one that is interrupted
# leaves nothing behind, and damage is found.
check_mounted() { # CASEDIR
  local blocks=65536
  "$nxfs" mkfs "$1/a.img" $blocks --force --lz4 > /dev/null
  GUEST_FILES="$(program_files)" VM_TIMEOUT=300 run_guest "$1" 'use_program
rw commit=1
for i in $(seq 1 3000); do mkdir -p $N/d$((i % 70)); echo $i > $N/d$((i % 70))/f$i; done
dd if=/dev/urandom of=$N/big bs=1M count=30 2> /dev/null
/nxfs snapshot --mount $N one || fail snapshot
( i=0; while [ ! -e /tmp/stop ]; do i=$((i + 1)); dd if=/dev/urandom of=$N/w$((i % 5)) bs=64k count=20 2> /dev/null; rm -rf $N/w$(((i + 2) % 5)) $N/d$((i % 70)); done; echo $i > /tmp/rounds ) &
for i in $(seq 1 20); do
  /nxfs fsck --online $N > /tmp/report 2>&1 || { cat /tmp/report; fail "check $i"; }
  grep -q "^nxfs fsck: 0 corruption finding(s), 0 leak(s)" /tmp/report || { cat /tmp/report; fail "report $i"; }
done
for i in $(seq 1 20); do timeout -s KILL 0.0$((i % 10))1 /nxfs fsck --online $N > /dev/null 2>&1; done
/nxfs fsck --online $N > /dev/null || fail "after others that were killed"
touch /tmp/stop; wait; sync
/nxfs fsck --online $N > /dev/null || fail "at rest"
um; mount -t nxfs -o ro /dev/vda $N || fail ro
/nxfs fsck --online $N > /dev/null || fail "read-only"; um
echo "CHECKED-OK beside $(cat /tmp/rounds) rounds of writes"' "$1/a.img"
  want "$1" "CHECKED-OK"
  detail="$(found "$1/vm.log" 'CHECKED-OK.*')"
  fsck_clean "$1" "$1/a.img"
  # The copies of the label and of the commits, at the end.
  dd if=/dev/urandom of="$1/a.img" bs=4096 seek=$((blocks - 32)) count=32 conv=notrunc 2> /dev/null
  GUEST_FILES="$(program_files)" run_guest "$1" 'use_program
mount -t nxfs -o ro /dev/vda $N || fail "mount with a damaged copy"
/nxfs fsck --online $N > /tmp/report 2> /tmp/err && fail "the damage was not found"
grep -q "^CORRUPT: labels" /tmp/report || { cat /tmp/report; fail "no word about the label"; }
grep -q "problems found" /tmp/err || { cat /tmp/err; fail "no error"; }
um; echo FOUND-OK' "$1/a.img"
  want "$1" "FOUND-OK"
}

# A flag of a file says that only a later version knows what is in it (NAMESPACE 1).
# Then no write may be accepted: nothing of it could ever reach the disk.
later_flag() { # CASEDIR
  local ino
  "$nxfs" mkfs "$1/a.img" 4096 --force > /dev/null
  fuse_mount "$1/a.img"
  head -c 20000 /dev/zero | tr '\0' o > "$w/mnt/f"
  # (For whoever is not the owner, the look for an ACL would refuse it first.)
  chmod 600 "$w/mnt/f"
  ino=$(stat -c %i "$w/mnt/f")
  fuse_umount
  python3 "$here/corrupt.py" target "$1/a.img" "$1/b.img" --damage later_flag --ino "$ino" \
    > "$1/host.log" < /dev/null || reasons+=("corrupt.py")
  run_guest "$1" 'rw commit=1; head -c 8192 /dev/zero > /tmp/z
dd if=/tmp/z of=$N/f bs=4096 conv=notrunc 2> /dev/null && fail "a write was accepted"
{ echo more >> $N/f; } 2> /dev/null && fail "an append was accepted"
cat $N/f > /dev/null 2>&1 && fail "read"
[ "$(stat -c %s $N/f)" = 20000 ] || fail stat
sync; um; [ "$(dmesg | grep -c "data lost")" = 0 ] || fail lost' "$1/b.img"
  # One wrong bit, as no feature explains it: repair takes it away.
  "$nxfs" repair "$1/b.img" > "$1/repair.log" 2>&1 < /dev/null || reasons+=("repair")
  fsck_clean "$1" "$1/b.img"
  detail="refused at open"
}

run_case 00-space-model space_model
run_case 01-workload workload 1 commit=1
run_case 02-workload-discard workload 2 commit=5,discard
# Memory too short for copies of the blocks: they are written from the caller's.
run_case 02-workload-no-copy workload 3 commit=1 fail_copy_every=1
run_case 02-workload-few-copies workload 4 commit=1 fail_copy_every=3
# All I/O and all allocations of the core on a worker, as with little stack left.
run_case 02-workload-low-stack workload 6 commit=1 low_stack=1
run_case 02-workload-compressed workload 5 commit=1 compressed
run_case 03-semantics semantics
run_case 04-concurrent concurrent
run_case 05-fill-small fill 24576 3
run_case 06-fill fill 65536 8
run_case 07-fill-fuse fill_fuse
run_case 08-lifecycle lifecycle
run_case 14-reclaim-order reclaim_order
run_case 15-atime-full atime_full
for mode in write flush io direct writeback dirty; do
  run_case "09-abort-$mode" abort "$mode"
done
run_case 20-umask umask_applied
run_case 21-fsync-readonly fsync_readonly
run_case 22-dirsync dirsync
run_case 23-append-full append_full
run_case 24-scattered scattered
run_case 25-link-count link_count
run_case 26-forced-release forced_release
run_case 27-odd-size odd_size
run_case 28-lost-write lost_write
run_case 29-later-flag later_flag
run_case 30-shutdown shutdown
run_case 31-device-gone device_gone
run_case 32-trim trim
run_case 33-discard discard
run_case 34-subvol subvol
run_case 35-handles handles
run_case 36-handles-race handles_race
run_case 37-flags file_flags
run_case 38-snapshots snapshots
run_case 39-snapshot-lost snapshot_lost
run_case 40-send send_mounted
run_case 41-compress compress_option
run_case 42-check check_mounted
if have_fsx; then # with mappings: run-rw-mmap.sh
  run_case 10-fsx fsx 1 "-W -l 400000 -o 60000"
  run_case 12-fsx-busy fsx 3 "-W -l 300000 -o 50000" busy
fi
finish "file data VM suite"
