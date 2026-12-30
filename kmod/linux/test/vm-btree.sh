#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# Runs inside the QEMU VM initrd (copied as /test.sh by mkinitrd.sh).
# /vm-walk-check is copied into the initrd via EXTRA.
insmod /nxfs.ko || { echo "INSMOD-FAIL"; exit 1; }
mkdir -p /mnt/n
/vm-walk-check /dev/vda /mnt/n
rc=$?
echo "WALK-EXIT $rc"
if rmmod nxfs; then
  echo "RMMOD-OK"
else
  echo "RMMOD-FAIL"
  exit 1
fi
exit $rc
