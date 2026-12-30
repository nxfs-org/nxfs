#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# Differential fuzzing of a mount: scripts/diff-fuzz.py with many seeds over
# all volume kinds and mount modes.
#
# Usage: scripts/diff-fuzz.sh BIN FIRST_SEED LAST_SEED STEPS WORKDIR [JOBS=4]
# BIN must be built with --features fuse. WORKDIR holds logs and mount points;
# images and reference trees go to /dev/shm. Exit status 1 if a seed failed;
# WORKDIR/results.txt lists all, WORKDIR/out.SEED has the calls of a failure.
set -euo pipefail
BIN=$(realpath "$1"); FIRST=$2; LAST=$3; STEPS=$4; WORK=$5; JOBS=${6:-4}
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
mkdir -p "$WORK"; WORK=$(realpath "$WORK"); RES=$WORK/results.txt; : > "$RES"
export BIN STEPS HERE WORK RES DIFF_FUZZ_MNT="$WORK"
KINDS=("--" "-- -o writeback" "-- -o sync" "-- -o commit=1" "--lz4 --" "-- -o noinline"
    "--lz4 -- -o writeback,noinline" "enc --" "enc -- -o writeback,threads=1"
    "-- -o threads=1,attr_ttl=0,negative_ttl=0" "snap --" "snap --lz4 -- -o writeback"
    "snap -- -o commit=1,noinline" "snap raidz1 --" "mirror2 --" "raidz1 --"
    "raidz2 -- -o writeback" "full --" "full --lz4 -- -o commit=1"
    "full -- -o sync,noinline" "par --" "par --lz4 -- -o writeback" "par enc --")
one() {
    local seed=$1 par=0 rc=0; shift
    [ "$1" = par ] && { par=4; shift; }
    local dir="/dev/shm/diff-fuzz-$seed"
    DFUZZ_PAR=$par timeout 1200 python3 "$HERE/diff-fuzz.py" "$BIN" "$dir" "$seed" "$STEPS" "$@" \
        > "$WORK/out.$seed" 2>&1 || rc=$?
    echo "$([ $rc -eq 0 ] && echo ok || echo "FAILED rc=$rc") $seed par=$par $*" >> "$RES"
    fusermount3 -uz "$WORK/mnt-diff-fuzz-$seed" 2> /dev/null || true
    rmdir "$WORK/mnt-diff-fuzz-$seed" 2> /dev/null || true
    rm -rf "${dir:?}"
    [ $rc -ne 0 ] || rm -f "$WORK/out.$seed"
}
export -f one
for seed in $(seq "$FIRST" "$LAST"); do
    echo "$seed ${KINDS[$((seed % ${#KINDS[@]}))]}"
done | xargs -P "$JOBS" -d '\n' -I{} bash -c 'one {}'
echo "ok: $(grep -c '^ok' "$RES" || true), failed: $(grep -c '^FAILED' "$RES" || true)"
! grep -q '^FAILED' "$RES"
