#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# Usage: runvm.sh INITRD [disk.img [disk2.img]] ; output on stdout, 300 s cap
# werror/rerror: QEMU's default stops the guest without a word when the disk of
# the host is full, and nothing here lets it go on: that looks like a hang.
# discard=unmap: what the guest discards is really gone, so that a wrong block shows.
# Optional env: MEM (default 1024), RO (default on), VM_TIMEOUT (default 300)
d=${2:+-drive file=$2,format=raw,if=virtio,discard=unmap,werror=report,rerror=report,readonly=${RO:-on}}
d2=${3:+-drive file=$3,format=raw,if=virtio,discard=unmap,werror=report,rerror=report,readonly=${RO:-on}}
# (loglevel 3: an error message in the middle of a line of the test makes it unreadable.
# The tests print the kernel log at their end, and a crash is always shown.)
timeout "${VM_TIMEOUT:-300}" qemu-system-x86_64 -enable-kvm -m "${MEM:-1024}" -smp 2 -nographic -no-reboot \
  -kernel "${KERNEL:?set KERNEL to a bzImage of the running kernel}" -initrd "$1" $d $d2 \
  -append "console=ttyS0 panic=-1 oops=panic quiet loglevel=3"
