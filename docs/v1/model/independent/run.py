# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade

"""mkfs, read, check, second commit, power cuts."""
import sys, time, os, struct
from common import *
import nxw, nxr, nxc
HERE = os.path.dirname(os.path.abspath(__file__))
pat = lambda n, s: bytes(((i * 7 + s * 31 + (i >> 8)) & 255) for i in range(n))

def build(N=16384, G=1 << 18, dev_blocks=None, small=False):
    dev = nxw.Overlay(nblocks=dev_blocks or N); fs = nxw.FS.format(dev, N, G); sv = fs.subvols[256]; want = {}
    D, F = S_IFDIR << 12 | 0o755, S_IFREG << 12 | 0o644
    docs = fs.create(sv, 256, b'docs', D); deep = fs.create(sv, docs, b'deep', D)
    def f(d, p, data, **k): i = fs.create(sv, d, p.rsplit(b'/', 1)[1], F); data and fs.write(sv, i, 0, data, **k); want[p] = data; return i
    I = {}
    I['hello'] = f(256, b'/hello.txt', b'Hello, NXFS v1\n'); f(256, b'/empty', b''); f(256, b'/inline1919', pat(1919, 1)); f(256, b'/block1920', pat(1920, 2))
    I['one'] = f(docs, b'/docs/one.bin', pat(40000, 3)); I['many'] = f(docs, b'/docs/many.bin', pat(200000, 4), piece=7, gap=3)
    i = I['hole'] = f(deep, b'/docs/deep/hole.bin', pat(5000, 5)); fs.write(sv, i, 60000, pat(9000, 6)); want[b'/docs/deep/hole.bin'] = pat(5000, 5) + bytes(55000) + pat(9000, 6)
    i = I['pre'] = fs.create(sv, 256, b'pre.bin', F); fs.prealloc(sv, i, 0, 64, 200000); want[b'/pre.bin'] = bytes(200000)
    i = I['z'] = fs.create(sv, 256, b'zeta.lz4', F); raw = b'A' * 65536; c = nxw.lz4_literal(raw); c = struct.pack('<II', len(raw), len(c)) + c
    LZ = c + bytes(-len(c) % BS); I['LZ'] = LZ
    fs.write(sv, i, 0, raw, comp=LZ)
    fs.link(sv, I['hello'], docs, b'hard.txt'); want[b'/docs/hard.txt'] = want[b'/hello.txt']
    fs.symlink(sv, 256, b'link', b'docs/one.bin'); want[b'/link'] = b'docs/one.bin'
    fs.symlink(sv, 256, b'longlink', b'x/' * 1500); want[b'/longlink'] = b'x/' * 1500; want[b'/zeta.lz4'] = raw
    fs.create(sv, 256, b'null', 2 << 12 | 0o666, dev=0x103)
    fs.setxattr(sv, I['hello'], b'user.color', b'blue'); fs.setxattr(sv, I['hello'], b'user.big', pat(20000, 7))
    if not small:
        md = fs.create(sv, 256, b'many', D)
        for j in range(150): f(md, b'/many/file%04d' % j, pat(10 + 40 * j, j))
    log = fs.commit(); fs.write_labels(); return dev, fs, sv, want, I

def verify(dev, want, what, xa=True, data=True, quiet=False):
    v = nxr.Vol(dev); e, n, f = nxc.check(v, data); t = v.tree_of_files(); bad = [p for p, d in want.items() if p not in t or t[p][2] != d] + [p for p in t if p not in want and t[p][0] in (8, 10)]
    if not quiet or e or bad: print('%-34s errors %d %s  notes %s  files wrong %s  %s' % (what, len(e), e[:6], n[:4], bad[:5], f))
    return v, e, bad

if __name__ == '__main__':
    t0 = time.time(); dev, fs, sv, want, I = build(); v, *_ = verify(dev, want, 'mkfs, commit 1'); dev.save(HERE + '/vol1.img')
    x = v.xattrs(v.subvol(), I['hello']); assert x == {b'user.color': b'blue', b'user.big': pat(20000, 7)}
    b = nxr.Vol(nxw.Overlay(HERE + '/vol1.img'), boot=True); assert b.tree_of_files()[b'/docs/many.bin'][2] == want[b'/docs/many.bin']
    print('created', v.tree_of_files().__len__(), 'files; seconds', round(time.time() - t0, 1))
