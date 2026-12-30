# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade

insmod /nxfs.ko || exit 1
mkdir -p /mnt/n
# Bare mount must stay read-only and refuse mutations.
mount -t nxfs /dev/vda /mnt/n; echo "default mount exit $?"
grep ' /mnt/n ' /proc/mounts
mkdir /mnt/n/ro_denied 2>/dev/null; echo "default mkdir exit $?"
cat /mnt/n/src/src/lib.rs | wc -c
umount /mnt/n || exit 1
# Explicit -o ro mount must stay read-only and refuse mutations.
mount -t nxfs -o ro /dev/vda /mnt/n; echo "ro mount exit $?"
grep ' /mnt/n ' /proc/mounts
mkdir /mnt/n/ro_denied2 2>/dev/null; echo "ro mkdir exit $?"
cat /mnt/n/src/src/lib.rs | wc -c
umount /mnt/n || exit 1
rmmod nxfs && echo "rmmod ok"
