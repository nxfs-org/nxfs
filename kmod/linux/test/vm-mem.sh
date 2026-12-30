#!/bin/busybox sh
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# Guest-side driver for run-mem.sh (runs as /test.sh inside QEMU).
set -u

echo -500 > /proc/self/oom_score_adj 2>/dev/null || true

CASE_MODE=stress
STRESS_SECS=20
REMOUNT_ROUNDS=6
if [ -f /mem-case.env ]; then
  . /mem-case.env
fi

mem_kb=$(awk '/^MemTotal:/ {print $2}' /proc/meminfo 2>/dev/null || echo 0)
echo "MEMINFO-TOTAL-KB $mem_kb"

insmod /nxfs.ko
rc=$?
if [ "$rc" -ne 0 ]; then
  echo "INSMOD-FAIL rc=$rc"
  echo "=== DMESG BEGIN"
  dmesg
  echo "=== DMESG END"
  exit 1
fi

mkdir -p /mnt/pop /mnt/large
fail=0

case "$CASE_MODE" in
  stress)
    if ! /vm-mem-stress mount /dev/vda /mnt/pop; then
      echo "MOUNT-FAIL dev=/dev/vda"
      fail=1
    elif ! /vm-mem-stress mount /dev/vdb /mnt/large; then
      echo "MOUNT-FAIL dev=/dev/vdb"
      /vm-mem-stress umount /mnt/pop || true
      fail=1
    else
      if ! /vm-mem-stress stress /mnt/pop /mnt/large /pop-ref.tsv /large-ref.tsv "$STRESS_SECS"; then
        echo "STRESS-FAIL"
        fail=1
      fi
      if ! ls -lR /mnt/pop /mnt/large > /dev/null; then
        echo "LSLR-FAIL"
        fail=1
      fi
      if ! /vm-mem-stress verify /mnt/pop /pop-ref.tsv; then
        echo "VERIFY-FAIL mount=/mnt/pop"
        fail=1
      fi
      if ! /vm-mem-stress verify /mnt/large /large-ref.tsv; then
        echo "VERIFY-FAIL mount=/mnt/large"
        fail=1
      fi
      if ! /vm-mem-stress umount /mnt/large; then
        echo "UMOUNT-FAIL mount=/mnt/large"
        fail=1
      fi
      if ! /vm-mem-stress umount /mnt/pop; then
        echo "UMOUNT-FAIL mount=/mnt/pop"
        fail=1
      fi
    fi
    ;;

  failslab-remount)
    if ! /vm-mem-stress mount /dev/vda /mnt/pop; then
      echo "MOUNT-FAIL dev=/dev/vda"
      fail=1
    elif ! /vm-mem-stress mount /dev/vdb /mnt/large; then
      echo "MOUNT-FAIL dev=/dev/vdb"
      /vm-mem-stress umount /mnt/pop || true
      fail=1
    else
      if ! /vm-mem-stress failslab /mnt/pop /mnt/large /pop-ref.tsv /large-ref.tsv; then
        echo "FAILSLAB-FAIL"
        fail=1
      fi
      if ! /vm-mem-stress umount /mnt/large; then
        echo "UMOUNT-FAIL mount=/mnt/large"
        fail=1
      fi
      if ! /vm-mem-stress umount /mnt/pop; then
        echo "UMOUNT-FAIL mount=/mnt/pop"
        fail=1
      fi
    fi

    if [ "$fail" -eq 0 ]; then
      if ! /vm-mem-stress remount /dev/vda /dev/vdb /mnt/pop /mnt/large /pop-ref.tsv /large-ref.tsv "$REMOUNT_ROUNDS"; then
        echo "REMOUNT-FAIL"
        fail=1
      fi
    fi

    if [ "$fail" -eq 0 ]; then
      if /vm-mem-stress mount /dev/vda /mnt/pop && /vm-mem-stress mount /dev/vdb /mnt/large; then
        /vm-mem-stress verify /mnt/pop /pop-ref.tsv || fail=1
        /vm-mem-stress verify /mnt/large /large-ref.tsv || fail=1
        /vm-mem-stress umount /mnt/large || fail=1
        /vm-mem-stress umount /mnt/pop || fail=1
      else
        echo "POST-REMOUNT-MOUNT-FAIL"
        /vm-mem-stress umount /mnt/large 2>/dev/null || true
        /vm-mem-stress umount /mnt/pop 2>/dev/null || true
        fail=1
      fi
    fi
    ;;

  *)
    echo "UNKNOWN-MODE $CASE_MODE"
    fail=1
    ;;
esac

if rmmod nxfs; then
  echo "RMMOD-OK"
else
  echo "RMMOD-FAIL"
  fail=1
fi

echo "=== DMESG BEGIN"
dmesg
echo "=== DMESG END"

exit "$fail"
