#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# An internal error (a Rust panic) of the core in nxfs.ko. The test hook
# panic_after makes the core panic at its Nth allocation, a random one:
#
#   write    while the seven writers of the power cut test run, next to readers
#   memory   the same, but the allocation gives no memory where it must not
#            fail, so that the panic comes from the Rust code itself
#   read     while files are read after a drop of the caches
#   mount    in a mount, read-write and read-only
#   umount   in an unmount with changes that are not committed
#
# Every second case acts as if the stack were too short (no_stack), so that all
# calls run on the workqueues. In each case the call must end with an error, the
# mount must be given up and nothing may hang: other tasks, sync, umount and
# rmmod come to their end. A new mount in the same kernel must work and hold all
# that was reported as durable, and `nxfs fsck` must be clean.
#
#   KERNEL=/path/to/vmlinuz run-rw-panic.sh [WORKDIR]
#
# Environment: see rw-common.sh; ROUNDS (default 8) of each kind, SEED
# (default 1). The module must have been built with NXFS_FAULTS=1.
set -euo pipefail
w=$(realpath -m "${1:-$(dirname "$0")/../../../target/kmod-rw-panic-test}")
. "$(dirname "$0")/rw-common.sh"
rounds=${ROUNDS:-8}
seed0=${SEED:-1}

# Each internal error prints one call trace, and only it may.
crashes() {
  local errors traces bad
  errors=$(grep -c 'nxfs: internal error at' "$1" || true)
  traces=$(grep -c 'Call Trace:' "$1" || true)
  bad=$(grep -v 'Call Trace:\|nxfs: internal error at' "$1" \
    | grep -cE "$crash_pattern" || true)
  echo $((bad + (traces > errors ? traces - errors : 0)))
}

random() { # random KEY LOW HIGH
  python3 -c "import random; print(random.Random('$1').randint($2, $3))"
}

# Functions of the guest. The kernel log is printed at the end of a test, so
# the test itself looks there for the error.
guest='P=/sys/module/nxfs/parameters/panic_after
echo 20 > /proc/sys/kernel/hung_task_timeout_secs 2> /dev/null
errors() { dmesg | grep -c "nxfs: internal error"; }
arm() { echo "$1" > $P || fail "no test hook: build with NXFS_FAULTS=1"; }
hit() { # hit SECONDS: wait for the error
  i=0
  while [ "$(errors)" = 0 ]; do
    i=$((i + 1)); [ $i -lt $(($1 * 10)) ] || return 1
    usleep 100000
  done
}
report() {
  echo "PANIC-IN $(dmesg | sed -n "/nxfs: internal error/,\$p" | grep -o "nxfs_k_[a-z_]*" | head -n 1)"
}
no_stack() { echo "$1" > /sys/module/nxfs/parameters/no_stack; }
quiet() { # nothing else in the kernel log
  ! dmesg | grep -E "WARNING:|BUG:|Oops|blocked for|(circular|recursive) locking|KASAN" \
    || fail "kernel messages"
}
given_up() { # the mount says so, and everything ends
  data given-up $N
  cat $N/* > /dev/null 2>&1
  grep " $N nxfs ro," /proc/mounts > /dev/null || fail "still read-write"
  # A program that a killed loop had started can still be at work.
  for _ in $(seq 50); do umount $N 2> /dev/null && return; usleep 100000; done
  um
}
'

check() { # check CASEDIR IMG
  want "$1" 'PANIC-IN nxfs_k_'
  ! grep -qE 'PANIC-IN (nothing|$)' "$1/vm.log" || reasons+=("a case without an error")
  want "$1" AGAIN-OK
  fsck_clean "$1" "$2"
}

in_write() { # [null] SEED CASEDIR
  local n null=0
  if [ "$1" = null ]; then null=1; shift; fi
  n=$(random "w$1" 1 60000)
  [ $null = 0 ] || n=$((n / 20 + 1))
  "$nxfs" mkfs "$2/a.img" 65536 --force --lz4 > /dev/null
  run_guest "$2" "$guest
no_stack $(($1 % 2)); rw commit=1
/vm-rw-data crash-write \$N $1 > /tmp/out 2>&1 &
while :; do cat \$N/* > /dev/null 2>&1; echo 3 > /proc/sys/vm/drop_caches; usleep 50000; done &
reader=\$!
while :; do echo x > \$N/x; mv \$N/x \$N/y; sync; done > /dev/null 2>&1 &
mover=\$!
sleep 1; echo $null > /sys/module/nxfs/parameters/panic_null
# Where the core can do without the memory, it does: try again, somewhere else.
for i in \$(seq 1 60); do
  [ \"\$(cat \$P)\" != 0 ] || arm \$(($n + i * 13))
  hit 1 && break
  # The engine may also give up the batch, and the mount with it.
  [ $null = 1 ] && dmesg | grep -q 'changes could not be written' && break
done
given=
if [ \"\$(errors)\" = 0 ]; then
  dmesg | grep -q 'changes could not be written' || fail 'the core did not panic'
  given='PANIC-IN nxfs_k_ (none: only the batch was lost)'
fi
sleep 1
kill \$reader \$mover; killall vm-rw-data 2> /dev/null; wait
if [ -n \"\$given\" ]; then echo \"\$given\"; else report; fi
given_up
grep '^ACK' /tmp/out > /tmp/acks; echo \"ACKS \$(wc -l < /tmp/acks)\"
rw commit=1; data crash-verify \$N /tmp/acks
echo more > \$N/after || fail 'write after the new mount'
um; rw; data crash-verify \$N /tmp/acks; um; quiet; echo AGAIN-OK" "$2/a.img"
  check "$2" "$2/a.img"
  detail="allocation $n, no_stack=$(($1 % 2)), $(found "$2/vm.log" 'PANIC-IN .*'), $(found "$2/vm.log" 'ACKS .*'), $(found "$2/vm.log" 'internal error at [^ ]*')"
}

# Files for the other kinds, and their checksums in /tmp/sums.
files='rw commit=60
mkdir $N/d; i=0
while [ $i -lt 300 ]; do echo "file $i" > $N/d/f$i; i=$((i + 1)); done
dd if=/dev/urandom of=$N/big bs=1M count=12 2> /dev/null
cp /vm-rw-data $N/prog; sync
sums() { (cd $N && find . -type f ! -name late | sort | xargs sha256sum); }
sums > /tmp/sums
'
again='rw commit=1; sums | cmp - /tmp/sums || fail "files differ"
echo more > $N/after || fail "write after the new mount"
um; quiet; echo AGAIN-OK'

in_read() { # SEED CASEDIR
  local n
  n=$(random "r$1" 1 1200)
  "$nxfs" mkfs "$2/a.img" 32768 --force --lz4 > /dev/null
  run_guest "$2" "$guest no_stack $(($1 % 2)); $files
um; rw commit=60,noatime; echo 3 > /proc/sys/vm/drop_caches; arm $n
for i in 1 2 3; do
  (find \$N -type f | xargs cat > /dev/null 2>&1) & (ls -lR \$N > /dev/null 2>&1) &
  \$N/prog > /dev/null 2>&1; wait
  [ \"\$(errors)\" = 0 ] || break
  echo 3 > /proc/sys/vm/drop_caches
done
hit 1 || fail 'the core did not panic'
report; given_up; $again" "$2/a.img"
  check "$2" "$2/a.img"
  detail="allocation $n, no_stack=$(($1 % 2)), $(found "$2/vm.log" 'PANIC-IN .*')"
}

in_mount() { # SEED CASEDIR
  local n
  n=$(random "m$1" 1 75)
  "$nxfs" mkfs "$2/a.img" 32768 --force --lz4 > /dev/null
  run_guest "$2" "$guest no_stack $(($1 % 2)); $files
um
for mode in rw ro; do
  quiet; dmesg -c > /dev/null; arm $n
  if [ \$mode = rw ]; then /vm-rw-meta mount-rw /dev/vda \$N commit=5 > /dev/null 2>&1; rc=\$?
  else mount -t nxfs -o ro /dev/vda \$N 2> /dev/null; rc=\$?; fi
  arm 0
  if [ \"\$(errors)\" = 0 ]; then
    [ \$rc = 0 ] || fail \"\$mode: no error, but no mount\"
    echo 'PANIC-IN nothing'
  else
    [ \$rc != 0 ] || fail \"\$mode: mounted after the error\"
    report
  fi
  ! grep -q \" \$N \" /proc/mounts || um
done
$again" "$2/a.img"
  check "$2" "$2/a.img"
  detail="allocation $n, no_stack=$(($1 % 2)), $(grep -oE 'PANIC-IN .*' "$2/vm.log" | tr '\n' ' ' || true)"
}

in_umount() { # SEED CASEDIR
  local n
  n=$(random "u$1" 1 100)
  "$nxfs" mkfs "$2/a.img" 32768 --force --lz4 > /dev/null
  run_guest "$2" "$guest no_stack $(($1 % 2)); $files
um; rw commit=60,noatime
i=0; while [ \$i -lt 200 ]; do echo late > \$N/late; mv \$N/late \$N/d/late; rm \$N/d/late; i=\$((i + 1)); done
arm $n; um; arm 0
[ \"\$(errors)\" = 0 ] && echo 'PANIC-IN nothing' || report
$again" "$2/a.img"
  check "$2" "$2/a.img"
  detail="allocation $n, no_stack=$(($1 % 2)), $(found "$2/vm.log" 'PANIC-IN .*')"
}

for r in $(seq 1 "$rounds"); do
  s=$((seed0 * 1000 + r))
  run_case "$(printf 'write-%02d' "$r")" in_write "$s"
  run_case "$(printf 'memory-%02d' "$r")" in_write null "$s"
  run_case "$(printf 'read-%02d' "$r")" in_read "$s"
  run_case "$(printf 'mount-%02d' "$r")" in_mount "$s"
  run_case "$(printf 'umount-%02d' "$r")" in_umount "$s"
done
finish "internal error VM suite"
