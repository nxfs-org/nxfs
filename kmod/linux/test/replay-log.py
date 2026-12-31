#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade

"""Disk images after a power cut, from a QEMU blklogwrites log.

  replay-log.py LOG BASE OUT SEED [CUT]

LOG has every write and flush that the guest sent, in the format of
dm-log-writes. OUT gets BASE plus all writes before the last flush, and from
the writes after it (they were only in the disk's cache) a random part, one of
them torn at a 512-byte boundary. If OUT is BASE, it is changed in place. CUT in [0, 1) ends the log at that fraction
of its entries; without it the whole log counts, up to the reset.
"""
import os
import random
import struct
import sys

FLUSH, FUA, DISCARD = 1, 2, 4


def entries(log):
    """(offset, length, flags, position of the data); stops at the reset."""
    magic, version, _, sector = struct.unpack("<QQQI", log.read(28))
    if magic != 0x6A736677736872 or version != 1:
        sys.exit("not a write log")
    at = sector
    while True:
        # The number of entries in the super block may be old: look at them.
        log.seek(at)
        head = log.read(32)
        if len(head) < 32:
            return
        start, count, flags, length = struct.unpack("<QQQQ", head)
        if not (count or flags):
            return
        at += sector
        yield start * sector, count * sector, flags, at
        if not flags & DISCARD:
            at += count * sector


def main():
    log_path, base, out, seed = sys.argv[1:5]
    rng = random.Random(seed)
    log = open(log_path, "rb")
    todo = list(entries(log))
    if len(sys.argv) > 5:
        todo = todo[: int(len(todo) * float(sys.argv[5]))]
    safe = max((i for i, e in enumerate(todo) if e[2] & FLUSH), default=0)
    cached = [i for i in range(safe, len(todo)) if todo[i][1]]
    kept = {i for i in cached if rng.random() < 0.5}
    torn = rng.choice(cached) if cached else None

    in_place = os.path.exists(out) and os.path.samefile(base, out)
    image = open(out, "r+b") if in_place else bytearray(open(base, "rb").read())
    for i, (off, length, flags, data) in enumerate(todo):
        if flags & DISCARD or not length:
            continue  # a discarded block may keep its content
        if i >= safe and i not in kept and i != torn:
            continue
        log.seek(data)
        buf = log.read(length)
        buf += bytes(length - len(buf))
        if i == torn and i >= safe:
            buf = buf[: rng.randrange(length // 512) * 512]
        if in_place:
            image.seek(off)
            image.write(buf)
        else:
            image[off : off + len(buf)] = buf
    if in_place:
        image.close()
    else:
        with open(out, "wb") as f:  # with holes: most of it is empty
            for at in range(0, len(image), 1 << 16):
                part = image[at : at + (1 << 16)]
                if any(part):
                    f.seek(at)
                    f.write(part)
            f.truncate(len(image))
    print(f"{len(todo)} entries, {len(cached)} after the last flush, {len(kept)} kept")


main()
