#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# Run pjdfstest unprivileged on a fresh nxfs FUSE mount, one test
# directory at a time (bounded), and classify the result.
#
#   scripts/run_pjdfstest.sh <nxfs binary (--features fuse)> <pjdfstest checkout, built> <scratch dir> <out dir>
#
# Each test directory runs under `prove -rv` with a timeout; its output goes
# to <out dir>/<name>.tap. The image and mount live in <scratch dir> and the
# mount is always removed on exit. Needs /dev/fuse, fusermount3, prove.
set -euo pipefail
B=$(realpath "${1:?nxfs binary}")
P=$(realpath "${2:?pjdfstest checkout}")
S=$(realpath "${3:?scratch dir}")
O=$(realpath -m "${4:?out dir}")
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
mkdir -p "$S/mnt" "$O"
IMG="$S/pjd.img"
M="$S/mnt"
rm -f "$IMG"
"$B" mkfs "$IMG" 262144 >/dev/null
"$B" mount "$IMG" "$M" > "$S/pjd-mount.log" 2>&1 &
pid=$!
cleanup() {
    cd /
    if mountpoint -q "$M"; then fusermount3 -u "$M" 2>/dev/null || true; fi
    wait "$pid" 2>/dev/null || true
}
trap cleanup EXIT
for _ in $(seq 1 100); do mountpoint -q "$M" && break; sleep 0.1; done
mountpoint -q "$M"
for t in "$P"/tests/*/; do
    name=$(basename "$t")
    rc=0
    elapsed=0
    for attempt in 1 2 3; do
        work="$M/run-$name-$attempt"
        mkdir -p "$work"
        start=$(date +%s)
        rc=0
        (cd "$work" && timeout 900 prove -rv "$t" > "$O/$name.tap" 2>&1) || rc=$?
        elapsed=$(( $(date +%s) - start ))
        echo "$name attempt $attempt: exit=$rc elapsed=${elapsed}s" >&2
        [ "$rc" -ne 124 ] && break
        rm -rf "$work"
    done
    [ "$rc" -ne 124 ] || echo "$name: timed out after 3 attempts" >> "$O/$name.tap"
    echo "$name: $(grep -c '^ok ' "$O/$name.tap") ok, $(grep -c '^not ok ' "$O/$name.tap") not ok, $(grep -c '^Dubious' "$O/$name.tap") dubious"
done
cleanup
trap - EXIT
"$B" fsck "$IMG" | tail -1
rm -f "$IMG"
python3 -I "$HERE/pjdfstest_classify.py" "$O" --uid "$(id -u)"
