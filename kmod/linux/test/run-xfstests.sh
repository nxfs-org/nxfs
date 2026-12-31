#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# The generic group of xfstests on the module, in virtual machines that use the
# programs of the host (its /usr, read-only over 9p). Nothing runs as root on the
# host, and nothing is written there but in WORKDIR (and, without NXFS_KO, the module
# that is built in kmod/linux/shim).
#
#   XFSTESTS=/path/to/xfstests-dev KERNEL=/path/to/vmlinuz \
#     run-xfstests.sh [WORKDIR] [generic/NNN...]
#
# With GROUP=overlay its group for overlayfs, with all folders of overlayfs on NXFS.
#
# Without tests: all of the group "auto", in VMs of CHUNK tests (default 50), which
# takes about two hours. If a VM ends before its last test, the next one goes on behind
# the test at which it ended. The run fails for a test that fails and is not in KNOWN,
# for such a VM, for a volume that `nxfs fsck` finds damaged at the end, for an internal
# error, and if the module cannot be unloaded.
#
# Environment: see rw-common.sh (NXFS_KO, NXFS_BIN); XFSTESTS, a built tree of xfstests
# (it is copied); MOPTS and KOPTS, options of the mounts and of mkfs; MEM (default 3072)
# MiB of memory; DISK (default 10G), the size of each of the three sparse disks;
# VM_TIMEOUT (default 14400).
#
# The host needs what xfstests needs, and qemu-system-x86_64 with KVM and 9p, a static
# busybox, cpio and zstd.
set -euo pipefail
: "${XFSTESTS:?set XFSTESTS to a built tree of xfstests}"
xfstests=$(realpath "$XFSTESTS")
w=$(realpath -m "${1:-$(dirname "$0")/../../../target/kmod-xfstests}")
shift || true
. "$(dirname "$0")/rw-common.sh"

# See ../TODO.md for the reasons.
KNOWN=${KNOWN-generic/372 generic/441 generic/500 generic/546 generic/563}

group=${GROUP:-generic}
[ -x "$xfstests/ltp/fsx" ] || { echo "$xfstests is not built"; exit 1; }
if [ $# -gt 0 ]; then
  tests=("$@")
else
  mapfile -t tests < <(awk -v g="$group" '/^[0-9]/ && / auto( |$)/ { print g "/" $1 }' \
    "$xfstests/tests/$group/group.list")
fi
[ ${#tests[@]} -gt 0 ] || { echo "no tests"; exit 1; }

# The tree, with the changes that it needs: mkfs with a size, and which file system has
# no journal that a mount replays (generic/050).
rm -rf "${w:?}/tree"
cp -a "$xfstests" "$w/tree"
python3 - "$w/tree/common/rc" "$w/tree/tests/generic/050" <<'P'
import sys
path = sys.argv[1]
text = open(path).read()
if "\n\tnxfs)" not in text:
    place = "\tjfs)\n\t\t${MKFS_PROG} -t $FSTYP $MKFS_OPTIONS \"$@\" $SCRATCH_DEV $blocks\n"
    assert text.count(place) == 1, "common/rc has changed: no place for mkfs of nxfs"
    text = text.replace(place, "\tnxfs)\n\t\t${MKFS_PROG} -t $FSTYP $MKFS_OPTIONS \"$@\" "
                        "$SCRATCH_DEV $((fssize / 4096))\n\t\t;;\n" + place)
    open(path, "w").write(text)
path = sys.argv[2]
text = open(path).read()
place = 'elif [ "$FSTYP" = "f2fs" ]; then\n'
if '"nxfs"' not in text:
    assert text.count(place) == 1, "generic/050 has changed"
    text = text.replace(place, 'elif [ "$FSTYP" = "f2fs" ] || [ "$FSTYP" = "nxfs" ]; then\n')
    open(path, "w").write(text)
P

. "$here/host-vm.sh"
cp "$here/vm-xfstests.sh" "$w/tools/guest.sh"

run_vm() { # run_vm NAME TEST...: the console goes to NAME/console
  local out=$w/${1:?} d drives=()
  shift
  mkdir -p "$out"
  [ "$group" != overlay ] || set -- -overlay "$@"
  printf 'MOPTS=%q\nKOPTS=%q\nTESTS=%q\n' "${MOPTS:-}" "${KOPTS:-}" "$*" > "$out/env"
  for d in a b c; do
    rm -f "$w/disk.$d"
    truncate -s "${DISK:-10G}" "$w/disk.$d"
    drives+=(-drive "file=$w/disk.$d,format=raw,if=virtio,cache=unsafe,discard=unmap,werror=report,rerror=report")
  done
  # (The words of `share` are separate arguments.)
  # shellcheck disable=SC2046
  timeout "${VM_TIMEOUT:-14400}" qemu-system-x86_64 -enable-kvm -cpu host -m "${MEM:-3072}" \
    -smp 2 -nographic -no-reboot -nic none -kernel "$KERNEL" -initrd "$w/host.cpio.gz" \
    "${drives[@]}" $(share usr /usr ,readonly=on) $(share nx "$w/tools" ,readonly=on) \
    $(share xfstests "$w/tree" ,readonly=on) $(share out "$out" "" mapped-xattr) \
    -append "console=ttyS0 panic=-1 oops=panic quiet loglevel=4" \
    < /dev/null > "$out/console" 2>&1 || true
  rm -f "$w/disk.a" "$w/disk.b" "$w/disk.c"
}

bad=0
problem() {
  echo "FAIL $*"
  bad=$((bad + 1))
}
rm -rf "${w:?}"/vm-*
i=0 k=0 chunk=${CHUNK:-50}
while [ "$i" -lt "${#tests[@]}" ]; do
  part=("${tests[@]:i:chunk}")
  name=vm-$(printf %02d "$k")
  k=$((k + 1))
  run_vm "$name" "${part[@]}"
  log=$w/$name/console
  complete=
  if grep -aq '^GUEST check exit' "$log"; then
    complete=1
    i=$((i + chunk))
  else
    last=$(grep -aoE "^$group/[0-9]+" "$log" | tail -n 1 || true)
    problem "$name ended at ${last:-its start}"
    n=1
    for j in "${!part[@]}"; do [ "${part[j]}" != "$last" ] || n=$((j + 1)); done
    i=$((i + n))
  fi
  failed=
  for t in $(grep -a '^Failures:' "$log" | tail -n 1 | cut -d: -f2 | tr -d '\r' || true); do
    case " $KNOWN " in
      *" $t "*) failed="$failed ($t)" ;;
      *) failed="$failed $t"; problem "$t" ;;
    esac
  done
  if grep -a '^INIT ' "$log"; then problem "$name: the VM is not complete"; fi
  if [ -n "$complete" ]; then
    grep -aq '^GUEST check exit 0' "$log" || [ -n "$failed" ] || problem "$name: check failed without a test"
    [ "$(grep -acE '^vd[ab]: .* 0 corruption finding\(s\), 0 leak\(s\)' "$log" || true)" = 2 ] \
      || problem "$name: nxfs fsck: $(grep -aE '^vd[ab]:' "$log" | tr '\r\n' '  ' || true)"
    grep -aq '^GUEST rmmod 0' "$log" || problem "$name: rmmod"
  fi
  # (xfstests checks the kernel log after each test. This is for what comes after them.)
  if grep -aqE 'nxfs: internal error|KASAN:|kmemleak: [1-9]|debug_locks: +0' "$log" \
    || { [ -e "$w/$name/dmesg.end" ] && awk '/run fstests/ { text = "" } { text = text $0 "\n" }
         END { printf "%s", text }' "$w/$name/dmesg.end" | grep -qE "$crash_pattern"; }; then
    problem "$name: a message in the kernel log"
  fi
  echo "$(date +%T) $name: ${#part[@]} tests from ${part[0]}, failed:${failed:- none}"
done
results=$(cat "$w"/vm-*/console | tr -d '\r' | grep -aE "^$group/[0-9]+ " || true)
skipped=$(grep -cE '\[not run\]|\[expunged\]' <<< "$results" || true)
total=$(grep -c . <<< "$results" || true)
[ "$total" -gt 0 ] || problem "no test has run"
echo "=== xfstests: ${#tests[@]} tests, $((total - skipped)) with a result, $skipped not run, $bad problem(s) ==="
[ "$bad" = 0 ]
