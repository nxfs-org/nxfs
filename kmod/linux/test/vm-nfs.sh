#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# Runs in a VM of run-nfs.sh, as root: the NFS server of the kernel with a volume of NXFS on
# /dev/vda, and a client of it.
export HOME=/root TERM=dumb LC_ALL=C.UTF-8
export PATH=/nx/ext/usr/sbin:/nx/ext/usr/bin:/nx/bin:/nx/gnu:/usr/sbin:/usr/bin:/sbin:/bin
export LD_LIBRARY_PATH=/nx/ext/usr/lib/x86_64-linux-gnu:/nx/ext/usr/lib64
# MODE; SUBTREE, an option of the export; RELOAD: load the module again; LAST: for "verify".
. /out/env
E=/mnt/test C=/mnt/scratch
say() { echo "NFS $(cut -d' ' -f1 /proc/uptime) $*"; }
die() {
  say "FAIL $*"
  dmesg | tail -n 25
  exit 1
}

hostname nxvm
ip link set lo up
insmod /nx/nxfs.ko || die insmod
echo '_rpc:x:104:65534::/run/rpcbind:/usr/sbin/nologin' >> /etc/passwd
echo 'statd:x:105:65534::/var/lib/nfs:/usr/sbin/nologin' >> /etc/passwd
printf '%-10s %-13s %s %-8s %s - -\n' \
  udp tpi_clts v inet udp tcp tpi_cots_ord v inet tcp udp6 tpi_clts v inet6 udp \
  tcp6 tpi_cots_ord v inet6 tcp local tpi_cots_ord - loopback - > /etc/netconfig
mkdir -p /run/rpcbind /run/sendsigs.omit.d \
  /var/lib/nfs/{v4recovery,sm,sm.bak,rpc_pipefs,nfsdcltrack,nfsdcld}
touch /var/lib/nfs/{etab,rmtab,state}
mount -t rpc_pipefs rpc_pipefs /var/lib/nfs/rpc_pipefs
mount -t nfsd nfsd /proc/fs/nfsd || die "mount nfsd"
echo "$E 127.0.0.1(rw,sync,${SUBTREE:-no_subtree_check},no_root_squash,fsid=0,crossmnt)" > /etc/exports

daemons=
up() { # up OPTIONS: mount the volume and serve it
  mount -t nxfs -o "$1" /dev/vda $E || die "mount nxfs"
  exportfs -ra || die exportfs
  if [ -z "$daemons" ]; then
    rpcbind -w || say "rpcbind has failed"
    rpc.mountd || die rpc.mountd
    nfsdcld 2> /dev/null
    rpc.statd --no-notify 2> /dev/null
    daemons=1
  fi
  echo 10 > /proc/fs/nfsd/nfsv4leasetime
  echo 10 > /proc/fs/nfsd/nfsv4gracetime
  rpc.nfsd 8 || die rpc.nfsd
}
down() {
  local i=0
  rpc.nfsd 0
  exportfs -ua
  exportfs -f
  until umount $E; do
    i=$((i + 1))
    [ $i -lt 40 ] || die "umount of the volume"
    sleep 0.25
  done
}
client() { # client VERSION
  local path=/
  [ "$1" != 3 ] || path=$E
  mount.nfs 127.0.0.1:$path $C -o "vers=$1,hard,proto=tcp" || die "mount of the client"
  say "client: $(grep " $C " /proc/mounts | cut -c1-150)"
}

# What a client does over NFS version $1.
work() {
  local d=$C/v$1 tree=/usr/include/linux dropper writer x i
  client "$1"
  (while [ ! -e /tmp/stop ]; do echo 3 > /proc/sys/vm/drop_caches; sleep 0.3; done) &
  dropper=$!
  mkdir "$d" || die mkdir
  cp -a $tree "$d/linux" || die copy
  diff -r $tree "$d/linux" | head -n 5 | grep . && die "the copy differs"
  say "copy ok: $(find "$d/linux" | wc -l) files"
  /xfstests/ltp/fsx -q -N 15000 -l 600000 -S 7 "$d/fsx" > /tmp/fsx 2>&1 \
    || { tail -n 20 /tmp/fsx; die fsx; }
  say "fsx ok"
  mkdir "$d/s"
  /xfstests/ltp/fsstress -d "$d/s" -p 4 -n 1500 -s 42 > /tmp/fsstress 2>&1 \
    || { tail -n 20 /tmp/fsstress; die fsstress; }
  say "fsstress ok: $(find "$d/s" | wc -l) names"
  python3 - "$d" << 'P' || die calls
import fcntl, os, sys
d = sys.argv[1]
new = os.O_CREAT | os.O_EXCL | os.O_RDWR
# A lock, exclusive creation, and a file that is open and has no name any more.
f = os.open(d + "/x", new, 0o600)
fcntl.lockf(f, fcntl.LOCK_EX)
os.write(f, b"a" * 100000)
try:
    os.open(d + "/x", new)
    sys.exit("O_EXCL")
except FileExistsError:
    pass
os.unlink(d + "/x")
assert os.pread(f, 10, 99990) == b"a" * 10
os.close(f)
# Names and links.
n = d + "/" + "n" * 255
with open(n, "w") as out:
    out.write("1")
os.link(n, d + "/l")
assert os.stat(d + "/l").st_nlink == 2
os.symlink("l", d + "/sym")
assert open(d + "/sym").read() == "1"
os.rename(d + "/l", d + "/linux/l")
os.rename(d + "/linux/l", d + "/l")
for i in range(3000):
    os.close(os.open(f"{d}/many{i:05}", os.O_CREAT | os.O_WRONLY, 0o644))
assert sum(x.startswith("many") for x in os.listdir(d)) == 3000
P
  say "calls ok"
  # The volume is mounted again below the client: its file handles must stay valid.
  echo open > "$d/before"
  exec 7<> "$d/fsx" 8< "$d/before"
  (for i in $(seq 1 60); do
    echo "$i" > "$d/during$i" || echo "$i" >> /tmp/lost
    sleep 0.05
  done) &
  writer=$!
  touch /tmp/stop
  wait $dropper
  rm /tmp/stop
  sleep 0.5
  down
  if [ -n "$RELOAD" ]; then
    rmmod nxfs || die rmmod
    insmod /nx/nxfs.ko || die insmod
  fi
  up commit=5
  wait $writer
  read -r x <&8
  [ "$x" = open ] || die "a file that was open: '$x'"
  exec 7>&- 8<&-
  for i in $(seq 1 60); do [ "$(cat "$d/during$i")" = "$i" ] || die "during$i"; done
  [ ! -e /tmp/lost ] || die "writes have failed: $(tr '\n' ' ' < /tmp/lost)"
  diff -r $tree "$d/linux" | head -n 5 | grep . && die "after the restart the copy differs"
  say "restart ok"
  rm -r "$d/s" "$d/linux" || die rm
  (cd "$d" && find . -type f -print0 | sort -z | xargs -0 sha256sum) > /tmp/client
  (cd "$E/v$1" && find . -type f -print0 | sort -z | xargs -0 sha256sum) > /tmp/server
  cmp /tmp/client /tmp/server || die "client and server do not see the same"
  [ "$(wc -l < /tmp/client)" -gt 3000 ] || die "files are missing"
  say "same on both sides ok: $(wc -l < /tmp/client) files"
  umount $C || die "umount of the client"
}

# Number $1 of the changes for the crash test, and the check of what is there after $LAST.
change() {
  case $(($1 % 4)) in
    0) mkdir "$C/d/$1" ;;
    1) echo "data $1" > "$C/d/$1" ;;
    2) mv "$C/d/$(($1 - 1))" "$C/d/$1" ;;
    3) ln -s "to$1" "$C/d/$1" ;;
  esac
}
is_there() {
  case $(($1 % 4)) in
    0) [ -d "$E/d/$1" ] ;;
    # The next change has renamed it. The last one can have been under way.
    1) if [ "$1" -lt "$LAST" ]; then [ ! -e "$E/d/$1" ]; else cat "$E/d/$1" "$E/d/$(($1 + 1))" 2> /dev/null | grep -qx "data $1"; fi ;;
    2) [ "$(cat "$E/d/$1")" = "data $(($1 - 1))" ] ;;
    3) [ "$(readlink "$E/d/$1")" = "to$1" ] ;;
  esac
}

case $MODE in
  work)
    mkfs.nxfs /dev/vda > /dev/null || die mkfs
    up commit=5
    for v in 4.2 3; do work $v; done
    down
    rmmod nxfs || die rmmod
    ;;
  acks)
    mkfs.nxfs /dev/vda > /dev/null || die mkfs
    # (Long: only what the server asks for reaches the disk.)
    up commit=60
    client 4.2
    mkdir $C/d || die mkdir
    i=0
    while :; do
      i=$((i + 1))
      change $i || die "change $i"
      echo "ACK $i"
    done
    ;;
  verify)
    mount -t nxfs /dev/vda $E || die "mount after the crash"
    lost=
    for i in $(seq 1 "$LAST"); do is_there "$i" || lost="$lost $i"; done
    umount $E
    [ -z "$lost" ] || die "of $LAST changes these are lost:$lost"
    ;;
esac
/nx/nxfs fsck /dev/vda | tail -n 1
dmesg | grep -iE 'nxfs|warn|bug|error' | grep -v 'taints\|verification' | tail -n 20
say "END OK $MODE"
