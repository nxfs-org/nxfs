#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# Runs inside the QEMU VM initrd (copied as /test.sh by mkinitrd.sh).
# /vm-statx-acl-check and ACL TSV manifests are copied into the initrd via EXTRA.
insmod /nxfs.ko || { echo "INSMOD-FAIL"; exit 1; }
mkdir -p /mnt/n
/vm-statx-acl-check mount /dev/vda /mnt/n
mrc=$?
echo "MOUNT-EXIT $mrc"
if [ "$mrc" = 0 ]; then
  echo "=== STATX DUMP BEGIN"
  /vm-statx-acl-check statx /mnt/n /mnt/n
  src=$?
  echo "=== STATX DUMP END"
  echo "STATX-EXIT $src"

  /vm-statx-acl-check statx-mask-check /mnt/n
  krc=$?
  echo "STATX-MASK-EXIT $krc"

  if [ -d /mnt/n/acl ] && [ -f /acl-statx.targets.tsv ] && [ -f /acl-statx.personas.tsv ]; then
    echo "=== ACL MATRIX BEGIN"
    /vm-statx-acl-check acl-matrix /mnt/n /acl-statx.targets.tsv /acl-statx.personas.tsv
    arc=$?
    echo "=== ACL MATRIX END"
    echo "ACL-EXIT $arc"

    if [ -f /acl-statx.expected-default-acl.tsv ]; then
      /vm-statx-acl-check default-acl-check /mnt/n /acl-statx.expected-default-acl.tsv
      drc=$?
      echo "DEFACL-EXIT $drc"
    fi
  elif [ -d /mnt/n/fuse_acl ] && [ -f /fuse-setfacl.targets.tsv ] && [ -f /fuse-setfacl.personas.tsv ]; then
    echo "=== ACL MATRIX BEGIN"
    /vm-statx-acl-check acl-matrix /mnt/n /fuse-setfacl.targets.tsv /fuse-setfacl.personas.tsv
    arc=$?
    echo "=== ACL MATRIX END"
    echo "ACL-EXIT $arc"
  fi

  /vm-statx-acl-check umount /mnt/n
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
