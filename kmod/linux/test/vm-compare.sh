# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# /listing.sh is added to the initrd by run-tests.sh
insmod /nxfs.ko || { echo "INSMOD FAILED"; exit 1; }
grep nxfs /proc/filesystems
mkdir -p /mnt/n
# The device is write-protected: `mount` falls back to a read-only mount.
mount -t nxfs /dev/vda /mnt/n && grep -q ' /mnt/n nxfs ro,' /proc/mounts && umount /mnt/n || { echo "BARE MOUNT NOT RO"; exit 1; }
mount -t nxfs -o ro /dev/vda /mnt/n || { echo "RO MOUNT FAILED"; exit 1; }
grep ' /mnt/n ' /proc/mounts
df /mnt/n | tail -1
echo "=== LISTING BEGIN"
/listing.sh /mnt/n
echo "=== LISTING END"
touch /mnt/n/newfile 2>&1 | head -1; echo "touch exit $?"
ls /mnt/n/many | wc -l
cat /mnt/n/bin/rand_10485760 > /dev/null && echo "big read ok"
echo 3 > /proc/sys/vm/drop_caches; /listing.sh /mnt/n | md5sum | sed 's/^/second-pass md5 /'
umount /mnt/n && echo umount ok
rmmod nxfs && echo rmmod ok
