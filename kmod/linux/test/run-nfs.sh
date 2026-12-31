#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# The NFS server of the kernel with a volume of the module, and its client, in one virtual
# machine that uses the programs of the host (host-vm.sh).
#
#   XFSTESTS=/path/to/xfstests-dev KERNEL=/path/to/vmlinuz run-nfs.sh [WORKDIR]
#
#   work     over NFS 4.2 and 3: a tree of files, fsx, fsstress, locks, links, 3000 files
#            in a directory; then the volume is mounted again below the client, which
#            writes meanwhile. Client and server must see the same at the end
#   subtree  the same with `subtree_check`, and the module is loaded again too
#   crash    ROUNDS times (default 4) the machine is lost while a client makes changes:
#            what a `sync` export has acknowledged must be there
#
# Environment: see rw-common.sh (NXFS_KO, NXFS_BIN); XFSTESTS, a built tree of xfstests;
# NFS_ROOT, a folder with the unpacked packages of nfs-utils and rpcbind, if the host does
# not have them; ONLY='pattern' picks cases.
set -euo pipefail
: "${XFSTESTS:?set XFSTESTS to a built tree of xfstests}"
xfstests=$(realpath "$XFSTESTS")
w=$(realpath -m "${1:-$(dirname "$0")/../../../target/kmod-nfs}")
. "$(dirname "$0")/rw-common.sh"
host_modules="nfsd nfsv3 nfsv4"
. "$here/host-vm.sh"
cp "$here/vm-nfs.sh" "$w/tools/guest.sh"
mkdir "$w/tools/ext"
if [ -n "${NFS_ROOT:-}" ]; then
  cp -a "$NFS_ROOT/." "$w/tools/ext/"
  # (mount.nfs is set-user-ID, and the files are not of root here.)
  chmod -R u-s "$w/tools/ext"
fi

start_vm() { # start_vm OUT DISK VAR=VALUE...: in the background; the console goes to OUT
  local out=$1 disk=$2
  shift 2
  mkdir -p "$out"
  printf '%s\n' "$@" > "$out/env"
  # (The words of `share` are separate arguments.)
  # shellcheck disable=SC2046
  qemu-system-x86_64 -enable-kvm -cpu host -m 2048 -smp 2 -nographic -no-reboot \
    -nic none -kernel "$KERNEL" -initrd "$w/host.cpio.gz" \
    -drive "file=$disk,format=raw,if=virtio,cache=unsafe" \
    $(share usr /usr ,readonly=on) $(share nx "$w/tools" ,readonly=on) \
    $(share xfstests "$xfstests" ,readonly=on) $(share out "$out" "" mapped-xattr) \
    -append "console=ttyS0 panic=-1 oops=panic quiet loglevel=4" \
    < /dev/null > "$out/console" 2>&1 &
  qemu_pid=$!
}
end_vm() { # end_vm OUT: wait for it; its console must end well
  local log=$1/vm.log
  for _ in $(seq "${VM_TIMEOUT:-900}"); do
    kill -0 "$qemu_pid" 2> /dev/null || break
    sleep 1
  done
  kill_qemu
  tr -d '\r' < "$1/console" > "$log"
  if grep -aq '^NFS .*FAIL' "$log"; then
    reasons+=("$(grep -a '^NFS .*FAIL' "$log" | head -n 1)")
  elif ! grep -aq '^NFS .*END OK' "$log"; then
    reasons+=("the VM did not get to its end")
  fi
  grep -aq ' 0 corruption finding(s), 0 leak(s)' "$log" || reasons+=("nxfs fsck")
  ! grep -aqE "$crash_pattern|nxfs: internal error" "$log" || reasons+=("kernel messages")
}

work() { # VAR=VALUE... CASEDIR
  local dir=${*: -1}
  rm -f "$dir/a.img"
  truncate -s 4G "$dir/a.img"
  start_vm "$dir" "$dir/a.img" MODE=work "${@:1:$#-1}"
  end_vm "$dir"
  detail="$(grep -ac ' ok' "$dir/vm.log" || true) parts"
}
crash() { # CASEDIR
  local console=$1/lost/console last
  rm -f "$1/a.img"
  truncate -s 4G "$1/a.img"
  start_vm "$1/lost" "$1/a.img" MODE=acks
  for _ in $(seq 600); do
    ! grep -aqE '^ACK 5\b' "$console" 2> /dev/null || break
    kill -0 "$qemu_pid" 2> /dev/null || break
    sleep 0.2
  done
  sleep "$((RANDOM % 6)).$((RANDOM % 10))"
  kill_qemu
  # (Only lines that are complete.)
  last=$(sed '$d' "$console" | tr -d '\r' | grep -aoE '^ACK [0-9]+$' | tail -n 1 | cut -d' ' -f2 || true)
  if [ "${last:-0}" -lt 5 ]; then
    reasons+=("no changes were made")
    return 0
  fi
  start_vm "$1" "$1/a.img" MODE=verify "LAST=$last"
  end_vm "$1"
  detail="$last changes acknowledged"
}

run_case work work "SUBTREE=no_subtree_check"
run_case subtree work "SUBTREE=subtree_check" "RELOAD=1"
for r in $(seq "${ROUNDS:-4}"); do
  run_case "crash-$r" crash
done
finish "NFS server VM suite"
