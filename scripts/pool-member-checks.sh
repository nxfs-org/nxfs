#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# Mounted pools whose members fail, are missing, or are written separately
# (docs/v1/POOLS.md).
#
#   scripts/pool-member-checks.sh BIN SCRATCH
#
# BIN: an `nxfs` built with `--features fuse`. SCRATCH: a directory on a disk
# with about 2 GiB free. Needs python3, cc and fusermount3; no root.
set -u
BIN=$(realpath "$1")
mkdir -p "$2/m" && cd "$2" || exit 1
rc=0
ok() { echo "PASS $*"; }
bad() { echo "FAIL $*"; rc=1; }

# Every read, write and sync of one file fails as soon as a flag file exists.
cat > memberfail.c <<'C'
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <stdlib.h>
#include <sys/stat.h>
#include <unistd.h>
static int bad(int fd) {
    static __thread int in;
    const char *p = getenv("FAILPATH"), *f = getenv("FAILFLAG");
    struct stat a, b;
    int r;
    if (in || !p || !f || access(f, F_OK))
        return 0;
    in = 1;
    r = !stat(p, &a) && !fstat(fd, &b) && a.st_ino == b.st_ino && a.st_dev == b.st_dev;
    in = 0;
    if (r)
        errno = EIO;
    return r;
}
#define WRAP(ret, name, args, call)          \
    ret name args {                          \
        static ret(*o) args;                 \
        if (!o)                              \
            o = dlsym(RTLD_NEXT, #name);     \
        return bad(fd) ? -1 : o call;        \
    }
WRAP(ssize_t, pread64, (int fd, void *b, size_t n, off_t at), (fd, b, n, at))
WRAP(ssize_t, pwrite64, (int fd, const void *b, size_t n, off_t at), (fd, b, n, at))
WRAP(ssize_t, pread, (int fd, void *b, size_t n, off_t at), (fd, b, n, at))
WRAP(ssize_t, pwrite, (int fd, const void *b, size_t n, off_t at), (fd, b, n, at))
WRAP(int, fdatasync, (int fd), (fd))
WRAP(int, fsync, (int fd), (fd))
C
cc -shared -fPIC -o memberfail.so memberfail.c -ldl || exit 1

# up IMAGES [OPTIONS] [io]: mount; with `io`, b.img fails once fail.on exists.
up() {
    local env=()
    [ "${3:-}" = io ] && env=(LD_PRELOAD="$PWD/memberfail.so" FAILPATH="$PWD/b.img" FAILFLAG="$PWD/fail.on")
    env "${env[@]}" "$BIN" mount "$1" m ${2:+-o "$2"} > mount.log 2>&1 &
    MP=$!
    for _ in $(seq 400); do
        mountpoint -q m && return 0
        kill -0 $MP 2>/dev/null || break
        sleep .05
    done
    bad "mount $1: $(tail -n 1 mount.log)"
    return 1
}
down() {
    fusermount3 -u m
    wait $MP
}
# files write PREFIX COUNT | files check: contents by name in want.json.
files() {
    python3 - "$@" <<'P'
import hashlib, json, os, random, sys
try: want = json.load(open('want.json'))
except FileNotFoundError: want = {}
if sys.argv[1] == 'write':
    r = random.Random(sys.argv[2])
    for i in range(int(sys.argv[3])):
        n, d = f'{sys.argv[2]}{i}', r.randbytes(r.randrange(1, 300000))
        f = os.open('m/' + n, os.O_CREAT | os.O_WRONLY | os.O_TRUNC)
        assert os.write(f, d) == len(d)
        if i % 3 == 0: os.fsync(f)
        os.close(f)
        want[n] = hashlib.sha256(d).hexdigest()
    json.dump(want, open('want.json', 'w'))
for n, h in want.items():
    assert hashlib.sha256(open('m/' + n, 'rb').read()).hexdigest() == h, n
P
}
said() { grep -q "$1" mount.log || bad "$2: no message: $(tail -n 1 mount.log)"; }
clean() { "$BIN" fsck "$1" > fsck.log 2>&1 && ok "$2" || bad "$2: $(tail -n 2 fsck.log)"; }

fails_while_mounted() { # PROFILE IMAGES BLOCKS HOW
    local what="$1, a member fails while mounted ($4)" rest=${2/,b.img/}
    rm -f ./*.img fail.on want.json
    "$BIN" mkfs "$2" "$3" --profile "$1" > /dev/null || { bad "$what: mkfs"; return; }
    up "$2" "" io || return
    files write a 100 || bad "$what: before"
    if [ "$4" = cut ]; then truncate -s 0 b.img; else touch fail.on; fi
    files write b 200 && ok "$what: writing goes on" || bad "$what: writing"
    down
    # (Writes to an image that was cut short succeed.)
    [ "$4" = cut ] || said "writing to member 1 failed" "$what"
    rm -f fail.on
    up "$rest" degraded || return
    files write c 50 && ok "$what: mounted without it, -o degraded" || bad "$what: -o degraded"
    down
    if [ "$4" = io ]; then
        "$BIN" rebuild "$2" > rebuild.log 2>&1
    else
        rm -f b.img
        "$BIN" replace "$rest" 1 b.img "$3" > rebuild.log 2>&1
    fi || bad "$what: rebuild: $(tail -n 1 rebuild.log)"
    clean "$2" "$what: clean after the rebuild"
    # The rebuilt member counts: the first one is not needed any more.
    up "${2/a.img,/}" ro || return
    files check && ok "$what: everything is on the rebuilt member" || bad "$what: rebuilt"
    down
}

# Two halves of a mirror, each written alone, are not mixed: the user names one.
halves() {
    local what="mirror2, halves written separately" opt
    rm -f ./*.img fail.on want.json
    "$BIN" mkfs a.img,b.img 131072 --profile mirror2 > /dev/null || { bad "$what: mkfs"; return; }
    up a.img,b.img && files write both 20 && down || return
    cp want.json both.json
    up b.img degraded && files write right 5 && down || return
    mv want.json right.json && cp both.json want.json
    up a.img degraded && files write left 40 && down || return
    mv want.json left.json
    cp --sparse=always a.img a.before
    cp --sparse=always b.img b.before
    for opt in "" degraded ro; do
        if "$BIN" mount a.img,b.img m ${opt:+-o "$opt"} > mount.log 2>&1; then
            bad "$what: mounted with '$opt'"
            mountpoint -q m && fusermount3 -u m
        fi
        said "the pool was used in parts, separately" "$what"
    done
    "$BIN" rebuild a.img,b.img > rebuild.log 2>&1 && bad "$what: rebuild says all is well"
    cmp a.img a.before && cmp b.img b.before && ok "$what: refused, and nothing is changed" ||
        bad "$what: written over"
    cp right.json want.json
    up b.img ro && files check && ok "$what: the files of the other can be read" || bad "$what: its files"
    down
    cp left.json want.json
    up a.img,b.img part=a.img || return
    files write more 5 && ok "$what: goes on with the one that was named" || bad "$what: part="
    down
    "$BIN" rebuild a.img,b.img > rebuild.log 2>&1 && ok "$what: the other is a copy of it again" ||
        bad "$what: rebuild: $(tail -n 1 rebuild.log)"
    clean a.img,b.img "$what: clean"
    up b.img ro && files check && ok "$what: complete" || bad "$what: after the rebuild"
    down
}

for how in cut io; do
    fails_while_mounted mirror2 a.img,b.img 131072 $how
    fails_while_mounted raidz1 a.img,b.img,c.img 196608 $how
done
halves
rm -f ./*.img a.before b.before
[ $rc = 0 ] && echo "ALL PASS" || echo "SOME FAILED"
exit $rc
