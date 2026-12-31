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
KNOWN=${KNOWN-generic/372 generic/441 generic/546 generic/563}

group=${GROUP:-generic}
[ -x "$xfstests/ltp/fsx" ] || { echo "$xfstests is not built"; exit 1; }
if [ $# -gt 0 ]; then
  tests=("$@")
else
  mapfile -t tests < <(awk -v g="$group" '/^[0-9]/ && / auto( |$)/ { print g "/" $1 }' \
    "$xfstests/tests/$group/group.list")
fi
[ ${#tests[@]} -gt 0 ] || { echo "no tests"; exit 1; }

# The tree, with the one change that it needs: mkfs with a size.
rm -rf "${w:?}/tree" "${w:?}/tools" "${w:?}/rootfs"
cp -a "$xfstests" "$w/tree"
python3 - "$w/tree/common/rc" <<'P'
import sys
path = sys.argv[1]
text = open(path).read()
if "\n\tnxfs)" not in text:
    place = "\tjfs)\n\t\t${MKFS_PROG} -t $FSTYP $MKFS_OPTIONS \"$@\" $SCRATCH_DEV $blocks\n"
    assert text.count(place) == 1, "common/rc has changed: no place for mkfs of nxfs"
    text = text.replace(place, "\tnxfs)\n\t\t${MKFS_PROG} -t $FSTYP $MKFS_OPTIONS \"$@\" "
                        "$SCRATCH_DEV $((fssize / 4096))\n\t\t;;\n" + place)
    open(path, "w").write(text)
P

# What the VM needs of NXFS: the module, the program, and mkfs and fsck as xfstests
# calls them.
mkdir -p "$w/tools/bin" "$w/tools/gnu"
cp "$ko" "$w/tools/nxfs.ko"
cp "$nxfs" "$w/tools/nxfs"
cp "$here/vm-xfstests.sh" "$w/tools/guest.sh"
cat > "$w/tools/bin/mkfs.nxfs" <<'S'
#!/bin/bash
# mkfs.nxfs [OPTIONS] DEVICE [BLOCKS]. Replaces what is there if BLOCKS is given, or for a
# "y" from a pipe.
dev= n= force= opts=()
for a in "$@"; do
  case $a in --) ;; -*) opts+=("$a") ;; /*) dev=$a ;; *) n=$a force=--force ;; esac
done
[ -p /proc/$$/fd/0 ] && read -r -t 1 y && [ "$y" = y ] && force=--force
[ -n "$n" ] || n=$(($(if [ -b "$dev" ]; then blockdev --getsize64 "$dev"; else stat -c %s "$dev"; fi) / 4096))
exec /nx/nxfs mkfs "$dev" "$n" $force "${opts[@]}"
S
cat > "$w/tools/bin/fsck.nxfs" <<'S'
#!/bin/bash
for a in "$@"; do case $a in /*) dev=$a ;; esac; done
exec /nx/nxfs fsck "$dev"
S
chmod +x "$w/tools/bin/"*
# xfstests is written for the GNU tools; some hosts have others under these names.
for f in /usr/bin/gnu*; do
  n=${f#/usr/bin/gnu}
  [ ! -x "$f" ] || [ -z "$n" ] || ln -s "$f" "$w/tools/gnu/$n"
done

# The first root folder: busybox, the modules for 9p and overlayfs, and an /etc with the
# users of xfstests.
r=$w/rootfs
mkdir -p "$r"/{bin,proc,sys,dev,new,m,etc/pam.d,etc/security}
cp "$(command -v busybox)" "$r/bin/busybox"
for a in $("$r/bin/busybox" --list); do [ "$a" = busybox ] || ln -sf busybox "$r/bin/$a"; done
version=$(modinfo -F vermagic "$ko" | cut -d' ' -f1)
: > "$r/mods"
for m in 9pnet_virtio 9p overlay; do
  modprobe -S "$version" --show-depends "$m" 2> /dev/null | awk '$1 == "insmod" { print $2 }' || true
done | awk '!seen[$0]++' | while read -r f; do
  b=$(basename "$f")
  b=${b%.zst}
  case $f in *.zst) zstd -dqf "$f" -o "$r/m/$b" ;; *) cp "$f" "$r/m/$b" ;; esac
  echo "$b" >> "$r/mods"
done
[ ! -d /etc/alternatives ] || cp -a /etc/alternatives "$r/etc/"
for f in ld.so.cache nsswitch.conf mke2fs.conf login.defs protocols services localtime shells networks; do
  [ ! -e "/etc/$f" ] || cp "/etc/$f" "$r/etc/"
done
for f in su su-l runuser runuser-l other; do
  printf '%s\n' 'auth sufficient pam_rootok.so' 'account required pam_permit.so' \
    'session required pam_permit.so' 'password required pam_permit.so' > "$r/etc/pam.d/$f"
done
cat > "$r/etc/passwd" <<'S'
root:x:0:0:root:/root:/bin/bash
daemon:x:1:1::/:/bin/sh
bin:x:2:2::/:/bin/sh
nobody:x:65534:65534::/:/bin/sh
fsgqa:x:9001:9001::/home/fsgqa:/bin/bash
fsgqa2:x:9002:9002::/home/fsgqa:/bin/bash
123456-fsgqa:x:9003:9003::/home/fsgqa:/bin/bash
S
sed 's/:x:.*/:*:19000:0:99999:7:::/' "$r/etc/passwd" > "$r/etc/shadow"
printf '%s\n' root:x:0: daemon:x:1: bin:x:2: sys:x:3: nogroup:x:65534: fsgqa:x:9001: \
  fsgqa2:x:9002: 123456-fsgqa:x:9003: > "$r/etc/group"
echo '127.0.0.1 localhost nxvm' > "$r/etc/hosts"
ln -s /proc/mounts "$r/etc/mtab"
cp "$here/vm-xfstests-init.sh" "$r/init"
chmod +x "$r/init"
(cd "$r" && find . | cpio -o -H newc --quiet | gzip -1) > "$w/xfstests.cpio.gz"

share() { # share TAG FOLDER [MORE [SECURITY_MODEL]]: the arguments of QEMU
  echo "-virtfs local,path=$2,mount_tag=$1,security_model=${4:-none},id=$1,multidevs=remap${3:-}"
}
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
    -smp 2 -nographic -no-reboot -nic none -kernel "$KERNEL" -initrd "$w/xfstests.cpio.gz" \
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
