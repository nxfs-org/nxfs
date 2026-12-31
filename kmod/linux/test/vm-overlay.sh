#!/bin/busybox sh
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# In the VM: overlayfs with the lower, the upper and the work directory on the
# mount $1. The same changes in an overlay and in an ordinary copy of its lower
# directory have to give the same tree, also after a new mount of the overlay.
t=$1/ovl; mkdir -p "$t/lower" "$t/upper" "$t/work" "$t/m" "$t/plain" || exit 1

fill() {
  mkdir -p "$1/a/b/c" "$1/gone" "$1/moved/in" "$1/hide" || return 1
  for i in 1 2 3 4 5 6; do echo "lower $i" > "$1/a/f$i"; echo "deep $i" > "$1/a/b/c/$i"; done
  head -c 300000 /dev/zero | tr '\0' x > "$1/big"
  echo old > "$1/gone/x"; echo in > "$1/moved/in/y"; echo hidden > "$1/hide/z"
  ln -s a/f1 "$1/sym"; ln "$1/a/f6" "$1/hard"
}

change() {
  cd "$1" || return 1
  echo more >> a/f1 && rm a/f2 && mv a/f3 a/g3 && mv a/f4 a/f5 || return 1
  rm -r gone && mkdir gone && echo new > gone/n || return 1  # an opaque directory
  mv moved elsewhere && mv elsewhere/in back || return 1
  rm -r hide && echo file > hide || return 1
  echo tail >> big && chmod 600 big && truncate -s 299999 big || return 1
  rm sym && ln -s big sym && ln a/f1 a/link || return 1
  rm -r a/b/c && mkdir -p a/b/c/d && touch a/b/c/d/e || return 1
  i=0
  while [ $i -lt 200 ]; do
    echo $i > "a/t$i" && mv "a/t$i" a/one || return 1
    i=$((i + 1))
  done
  cd /
}

tree() { (cd "$1" && find . | sort | while read -r f; do
  if [ -L "$f" ]; then echo "$f link $(readlink "$f")"
  elif [ -d "$f" ]; then echo "$f $(stat -c '%a %F' "$f")"
  else echo "$f $(stat -c '%a %F %s' "$f") $(md5sum < "$f")"; fi; done); }

o="lowerdir=$t/lower,upperdir=$t/upper,workdir=$t/work"
fill "$t/lower" && fill "$t/plain" || { echo "FAIL fill"; exit 1; }
tree "$t/lower" > /tmp/lower
mount -t overlay -o "$o,redirect_dir=on" ovl "$t/m" || { echo "FAIL mount"; exit 1; }
change "$t/m" || { echo "FAIL change of the overlay"; exit 1; }
change "$t/plain" || { echo "FAIL change of the copy"; exit 1; }
tree "$t/plain" > /tmp/want
for again in 0 1; do
  tree "$t/m" > /tmp/got
  cmp /tmp/want /tmp/got || { diff /tmp/want /tmp/got | head -20; echo "FAIL tree $again"; exit 1; }
  umount "$t/m" || { echo "FAIL umount"; exit 1; }
  [ $again = 1 ] && break
  sync; echo 3 > /proc/sys/vm/drop_caches
  mount -t overlay -o "$o,redirect_dir=on" ovl "$t/m" || { echo "FAIL second mount"; exit 1; }
done
tree "$t/lower" | cmp - /tmp/lower || { echo "FAIL lower changed"; exit 1; }
exit 0
