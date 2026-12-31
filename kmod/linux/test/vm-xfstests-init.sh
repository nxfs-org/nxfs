#!/bin/busybox sh
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# The first program of a VM of run-xfstests.sh: a root folder in memory with the
# programs of the host.
export PATH=/bin
mount -t proc proc /proc
mount -t sysfs sys /sys
mount -t devtmpfs dev /dev
for m in $(cat /mods); do insmod "/m/$m" || echo "INIT $m failed"; done
mount -t tmpfs -o mode=755 root /new
cd /new
mkdir -p usr nx xfstests out etc proc sys dev tmp run root home/fsgqa sbin \
  mnt/test mnt/scratch mnt/logwrites var/tmp var/lib/nfs var/log
chmod 1777 tmp var/tmp
for l in bin lib lib64; do ln -s usr/$l $l; done
ln -s /run var/run
for t in usr nx xfstests; do
  mount -t 9p -o trans=virtio,version=9p2000.L,ro,cache=loose,msize=262144 $t /new/$t \
    || echo "INIT mount $t failed"
done
mount -t 9p -o trans=virtio,version=9p2000.L,cache=none,msize=262144 out /new/out \
  || echo "INIT mount out failed"
cp -a /etc/. /new/etc/
chroot /new /usr/bin/bash -c \
  'PATH=/usr/bin; ln -s /usr/sbin/* /sbin/; for f in /nx/bin/*; do ln -sf "$f" /sbin/; done'
chown 9001:9001 /new/home/fsgqa
mount -t proc proc /new/proc
mount -t sysfs sys /new/sys
mount -t devtmpfs dev /new/dev
mkdir -p /new/dev/pts /new/dev/shm
mount -t devpts devpts /new/dev/pts
mount -t tmpfs shm /new/dev/shm
ln -sf /proc/self/fd /new/dev/fd
# Some tests write files beside the programs.
mkdir -p /new/run/xu /new/run/xw
mount -t overlay -o lowerdir=/new/xfstests,upperdir=/new/run/xu,workdir=/new/run/xw xo /new/xfstests \
  || echo "INIT overlay failed"
mount --make-rprivate / 2> /dev/null
echo 1 > /proc/sys/kernel/panic_on_oops
chroot /new /bin/bash /nx/guest.sh < /dev/null
sync
poweroff -f
