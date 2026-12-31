#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# A virtual machine that uses the programs of the host: its /usr, read-only over 9p. For
# run-xfstests.sh and run-nfs.sh, after rw-common.sh.
#
# Makes $w/tools (/nx in the VM) and $w/host.cpio.gz, whose first program loads the modules
# in $host_modules, with those that they need, and runs /nx/guest.sh in a root folder in
# memory. The VM needs the folders "usr", "nx", "xfstests" (a built tree) and "out"
# (writable): see `share`.

# What the VM needs of NXFS: the module, the program, and mkfs and fsck as xfstests
# calls them.
rm -rf "${w:?}/tools" "${w:?}/rootfs"
mkdir -p "$w/tools/bin" "$w/tools/gnu"
cp "$ko" "$w/tools/nxfs.ko"
cp "$nxfs" "$w/tools/nxfs"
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

# The first root folder: busybox, the modules, and an /etc with the users of xfstests.
r=$w/rootfs
mkdir -p "$r"/{bin,proc,sys,dev,new,m,etc/pam.d,etc/security}
cp "$(command -v busybox)" "$r/bin/busybox"
for a in $("$r/bin/busybox" --list); do [ "$a" = busybox ] || ln -sf busybox "$r/bin/$a"; done
version=$(modinfo -F vermagic "$ko" | cut -d' ' -f1)
: > "$r/mods"
for m in 9pnet_virtio 9p overlay ${host_modules:-}; do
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
cp "$here/vm-host-init.sh" "$r/init"
chmod +x "$r/init"
(cd "$r" && find . | cpio -o -H newc --quiet | gzip -1) > "$w/host.cpio.gz"

share() { # share TAG FOLDER [MORE [SECURITY_MODEL]]: the arguments of QEMU
  echo "-virtfs local,path=$2,mount_tag=$1,security_model=${4:-none},id=$1,multidevs=remap${3:-}"
}
