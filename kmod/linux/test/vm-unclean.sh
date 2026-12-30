#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# Runs inside the QEMU VM initrd (copied as /test.sh by mkinitrd.sh).
# /vm-unclean-check and /listing.sh are copied into the initrd via EXTRA.
insmod /nxfs.ko || { echo "INSMOD-FAIL"; exit 1; }
mkdir -p /mnt/n
/vm-unclean-check mount /dev/vda /mnt/n
mrc=$?
echo "MOUNT-EXIT $mrc"
if [ "$mrc" = 0 ]; then
  echo "=== LISTING BEGIN"
  /listing.sh /mnt/n
  lrc=$?
  echo "=== LISTING END"
  echo "LISTING-EXIT $lrc"
  if [ -f /mnt/n/_gen ]; then
    printf "VM-GEN-MARKER %s\n" "$(cat /mnt/n/_gen)"
  fi
  /vm-unclean-check umount /mnt/n
  urc=$?
  echo "UMOUNT-EXIT $urc"
fi
if rmmod nxfs; then
  echo "RMMOD-OK"
else
  echo "RMMOD-FAIL"
  exit 1
fi
exit 0
