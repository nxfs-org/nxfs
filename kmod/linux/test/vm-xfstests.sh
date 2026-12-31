#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# Runs in a VM of run-xfstests.sh, as root, in the root folder of vm-xfstests-init.sh.
export PATH=/nx/bin:/nx/gnu:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
export HOME=/root TERM=dumb LC_ALL=C.UTF-8 SYSTEMD_IGNORE_CHROOT=1
. /out/env
hostname nxvm
ip link set lo up
mount -t debugfs none /sys/kernel/debug 2> /dev/null
mount -t cgroup2 none /sys/fs/cgroup 2> /dev/null
mkdir -p /run/udev /run/lock
/usr/lib/systemd/systemd-udevd --daemon 2> /dev/null
udevadm trigger 2> /dev/null
udevadm settle 2> /dev/null
insmod /nx/nxfs.ko || { echo "GUEST insmod failed"; exit 1; }
mkfs.nxfs /dev/vda > /dev/null && mkfs.nxfs /dev/vdb > /dev/null \
  || { echo "GUEST mkfs failed"; exit 1; }
cat > /etc/xfstests.config <<C
export FSTYP=nxfs TEST_DEV=/dev/vda TEST_DIR=/mnt/test SCRATCH_DEV=/dev/vdb SCRATCH_MNT=/mnt/scratch
export LOGWRITES_DEV=/dev/vdc RESULT_BASE=/out/results DIFF_LENGTH=20
export MOUNT_OPTIONS="$MOPTS" TEST_FS_MOUNT_OPTS="$MOPTS" MKFS_OPTIONS="$KOPTS"
C
export HOST_OPTIONS=/etc/xfstests.config
cd /xfstests || exit 1
echo "GUEST start $(uname -r) $(date +%T)"
# (The names of the tests are separate arguments.)
./check $TESTS 2>&1
echo "GUEST check exit $? $(date +%T)"
umount /mnt/test /mnt/scratch 2> /dev/null
for d in vda vdb; do echo "$d: $(fsck.nxfs /dev/$d 2>&1 | tail -n 1)"; done
rmmod nxfs
echo "GUEST rmmod $?"
grep -s debug_locks: /proc/lockdep_stats
if [ -e /sys/kernel/debug/kmemleak ]; then
  echo scan > /sys/kernel/debug/kmemleak
  sleep 6
  echo scan > /sys/kernel/debug/kmemleak
  cat /sys/kernel/debug/kmemleak > /out/kmemleak
  echo "kmemleak: $(grep -c '^unreferenced' /out/kmemleak)"
fi
dmesg > /out/dmesg.end
