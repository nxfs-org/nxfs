# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade

insmod /nxfs.ko || exit 1
mkdir -p /mnt/n
before=$(sha256sum < /dev/vda)
# -o ro refuses changes and writes nothing to the device.
mount -t nxfs -o ro /dev/vda /mnt/n; echo "ro mount exit $?"
grep ' /mnt/n ' /proc/mounts
mkdir /mnt/n/ro_denied 2>/dev/null; echo "ro mkdir exit $?"
cat /mnt/n/src/src/lib.rs | wc -c
umount /mnt/n || exit 1
echo 3 > /proc/sys/vm/drop_caches
[ "$(sha256sum < /dev/vda)" = "$before" ] && echo "ro unchanged"
# Without options the mount is writable.
mount -t nxfs /dev/vda /mnt/n; echo "default mount exit $?"
grep ' /mnt/n ' /proc/mounts
mkdir /mnt/n/made_in_vm; echo "default mkdir exit $?"
umount /mnt/n || exit 1
rmmod nxfs && echo "rmmod ok"
