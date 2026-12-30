# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade

insmod /nxfs.ko || exit 1; mkdir -p /mnt/n
if mount -t nxfs -o ro /dev/vda /mnt/n 2>/dev/null; then
  echo MOUNTED; find /mnt/n 2>/dev/null | wc -l; find /mnt/n -type f 2>/dev/null | while read f; do cat "$f" >/dev/null 2>&1; done; ls -lR /mnt/n >/dev/null 2>&1
  for l in $(find /mnt/n -type l 2>/dev/null); do readlink $l >/dev/null 2>&1; done
  umount /mnt/n; echo UMOUNTED
else echo MOUNT-REFUSED; fi
rmmod nxfs && echo RMMOD-OK
