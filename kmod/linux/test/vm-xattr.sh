#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# Runs inside the QEMU VM initrd (copied as /test.sh by mkinitrd.sh).
# /vm-xattr-check is copied into the initrd via EXTRA.
insmod /nxfs.ko || { echo "INSMOD-FAIL"; exit 1; }
mkdir -p /mnt/n
/vm-xattr-check mount /dev/vda /mnt/n
mrc=$?
echo "MOUNT-EXIT $mrc"
if [ "$mrc" = 0 ]; then
  echo "=== XATTR DUMP BEGIN"
  /vm-xattr-check dump /mnt/n
  drc=$?
  echo "=== XATTR DUMP END"
  echo "DUMP-EXIT $drc"
  echo "=== XATTR LIST BEGIN"
  /vm-xattr-check list /mnt/n
  lrc=$?
  echo "=== XATTR LIST END"
  echo "LIST-EXIT $lrc"
  echo "=== XATTR USER LIST BEGIN"
  /vm-xattr-check list-user /mnt/n
  ulrc=$?
  echo "=== XATTR USER LIST END"
  echo "USER-LIST-EXIT $ulrc"
  /vm-xattr-check verify /mnt/n
  vrc=$?
  echo "VERIFY-EXIT $vrc"
  /vm-xattr-check umount /mnt/n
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
