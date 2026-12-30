#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# populate.sh ROOT SRC_TREE : varied test content
set -e; r=$1; src=$2
mkdir -p $r/src && cp -r $src/src $src/docs $r/src/
mkdir -p $r/bin; for s in 0 1 100 4095 4096 4097 8191 65536 1048575 10485760; do head -c $s /dev/urandom > $r/bin/rand_$s; done
yes 'compressible line of text for lz4 0123456789' | head -c 3000000 > $r/bin/compressible_3M
printf 'tail' | dd of=$r/bin/sparse bs=1 seek=50000000 conv=notrunc status=none
printf 'mid' | dd of=$r/bin/sparse bs=1 seek=8192 conv=notrunc status=none
mkdir -p $r/many; for i in $(seq -w 1 3000); do echo "entry $i" > $r/many/f$i; done
mkdir -p $r/deep/a/b/c/d/e/f/g/h/i/j && echo deep > $r/deep/a/b/c/d/e/f/g/h/i/j/leaf
mkdir -p $r/names; for n in 'with space' 'üñíçødé' 'dash-dot.name' "$(printf 'x%.0s' $(seq 1 255))"; do echo "$n" > "$r/names/$n"; done
mkdir -p $r/links; ln -s ../bin/rand_100 $r/links/short; ln -s "$(printf 'L%.0s' $(seq 1 200))/target" $r/links/medium
ln -s "/$(printf 'p/%.0s' $(seq 1 1500))end" $r/links/long3k; ln -s dangling-nowhere $r/links/dangling
ln $r/bin/rand_4096 $r/links/hard1; ln $r/bin/rand_4096 $r/links/hard2
mkdir -p $r/empty_dir; mkfifo $r/links/fifo
chmod 600 $r/bin/rand_1; chmod 4755 $r/bin/rand_100; chmod 1777 $r/empty_dir
touch -d '2001-02-03 04:05:06' $r/bin/rand_0
