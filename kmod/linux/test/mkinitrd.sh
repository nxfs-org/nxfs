#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# Usage: mkinitrd.sh OUT.cpio.gz TEST.sh [nxfs.ko]
set -e
out=$(realpath -m "$1"); t=$(realpath "$2"); ko=${3:+$(realpath "$3")}
r=$(mktemp -d); trap 'rm -rf "$r"' EXIT; chmod 755 "$r"
mkdir -p $r/{bin,proc,sys,dev,mnt,tmp}
cp /usr/bin/busybox $r/bin/; for a in $($r/bin/busybox --list); do [ "$a" = busybox ] || ln -sf busybox $r/bin/$a; done
cp "$t" $r/test.sh; chmod +x $r/test.sh
[ -n "$ko" ] && cp "$ko" $r/nxfs.ko
for x in ${EXTRA:-}; do cp "$x" $r/; chmod +x $r/$(basename "$x"); done
cat > $r/init <<'I'
#!/bin/busybox sh
/bin/busybox mount -t proc proc /proc; mount -t sysfs sys /sys; mount -t devtmpfs dev /dev
echo "=== VM up: $(uname -r)"
sh /test.sh; echo "=== TEST EXIT $?"
dmesg | grep -iE 'nxfs|BUG|Oops|panic|stack|WARNING|general protection|rcu.*stall|detected stalls|hung_task|blocked for more than|soft lockup|hard LOCKUP|Call Trace|KASAN|UBSAN' | tail -80
poweroff -f
I
chmod +x $r/init
(cd $r && find . | cpio -o -H newc --quiet | gzip -1) > "$out"
