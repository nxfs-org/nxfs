# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade

import faulthandler; faulthandler.dump_traceback_later(400, exit=True)
from run import *
import nxc
F = S_IFREG << 12 | 0o644; D = S_IFDIR << 12 | 0o755
def fresh(N=16384, G=1 << 18, dev=None):
    d = nxw.Overlay(nblocks=dev or N); fs = nxw.FS.format(d, N, G); fs.commit(); fs.write_labels(); return d, fs, fs.subvols[256]
print('--- P1 last_snapshot of the NEW snapshot taken literally ("snapshots of it": none = 0)')
for literal in (True, False):
    d, fs, sv = fresh(); i = fs.create(sv, 256, b'db', F); fs.prealloc(sv, i, 0, 8, 8 * BS); fs.commit()
    a = fs.snapshot(256, b'a'); fs.commit(); b = fs.snapshot(256, b'b'); fs.commit()
    if literal: [fs.f64(fs.subvols[x], 96, 0) for x in (a, b)]
    fs.write(fs.subvols[a], i, 0, b'A' * BS); fs.commit(); fs.write(fs.subvols[b], i, 0, b'B' * BS); fs.commit()
    v = nxr.Vol(d); e, n, _ = nxc.check(v); print('  literal' if literal else '  both = g', {k: v.tree_of_files(x)[b'/db'][2][:4] for k, x in (('a', a), ('b', b))}, 'check:', e)
print('--- P1b "newer" with >= instead of >: file preallocated and snapshot in the same commit')
d, fs, sv = fresh(); i = fs.create(sv, 256, b'db', F); fs.prealloc(sv, i, 0, 8, 8 * BS); fs.commit(); g_ext = fs.gen - 1; print('  extent generation', g_ext, '; a snapshot in that same commit has last_snapshot', g_ext, '-> equal, but shared')
print('--- P2 sizes: ring B across a group border, last piece of 0/5/1023/1024 blocks, smallest volume')
for N, G in ((4096, 1 << 18), (4096, 1 << 15), (32768 + 5, 1 << 15), (65536, 1 << 15), (65536 + 1023 + 17, 1 << 15), (65536 + 1024 + 17, 1 << 15), (32768 + 1100, 1 << 16)):
    d, fs, sv = fresh(N, G, N + 100); i = fs.create(sv, 256, b'f', F); fs.write(sv, i, 0, pat(9000, 1)); fs.commit(); v = nxr.Vol(d); e, n, f = nxc.check(v); print('  N=%d G=%d groups %s errors %s free %d R1 %d' % (N, G, [(g.start, g.length, g.used) for g in fs.groups], e, f['free'], f['R1']))
print('--- P3 a forged slot in blocks that were ring B before the volume grew')
d, fs, sv = fresh(20000); old = 16384
for k in range(3): fs.create(sv, 256, b'x%d' % k, F); fs.commit()
raw = bytearray(d.read(18)); struct.pack_into('<Q', raw, 40, old); struct.pack_into('<I', raw, 4092, crc32c(bytes(raw[:4092]))); d.d[18] = bytes(raw)     # commit 1, from before the growth, names the old end
v = nxr.Vol(d); print('  before: commit', v.gen)
f = bytearray(v.slot_raw); g = 9999; struct.pack_into('<Q', f, 32, g); struct.pack_into('<Q', f, 40, old); struct.pack_into('<I', f, 4092, crc32c(bytes(f[:4092]))); d.d[old - 16 + g % 16] = bytes(f)   # content of a user's file
v = nxr.Vol(d); print('  after a file with these bytes was written there: commit', v.gen, 'read-only', v.ro, v.notes)
print('--- P4 boot reader, ring wrapped, newest slot only in ring B (ring A still has the slot of 16 commits ago)')
d, fs, sv = fresh()
for k in range(19): fs.create(sv, 256, b'x%d' % k, F); fs.commit()
b4 = nxw.Overlay(base=d); g = fs.gen; fs2 = fs; before = dict(d.d); fs.create(sv, 256, b'last', F); fs.commit(); d.d[17 + g % 16] = before[17 + g % 16]
print('  mount reads commit', nxr.Vol(d).gen, '; boot reader reads commit', nxr.Vol(d, boot=True).gen)
print('--- P5 one fsync of one overwritten block, and block reads of the boot reader')
dev, fs, sv, want, I = build(); fs.commit() if False else None; fs.write(sv, I['one'], 0, b'z' * 4096); log = fs.commit(); print('  blocks written', sum(l[0] == 'w' for l in log), 'flushes', sum(l[0] == 'flush' for l in log))
dev.reads = 0; v = nxr.Vol(dev, boot=True); s = v.subvol(); i = v.find(s, b'/docs/deep/hole.bin'); r = dev.reads; q = [x for k, x in v.walk(None, s[1], (i, EXTENT_DATA, 0), (i, EXTENT_DATA + 1, 0))][0]; v.data(struct.unpack_from('<Q', q, 8)[0], 1); H, h, c, k = 1, 2, 1, 3; print('  reads', dev.reads, 'of them slot of ring B 1; formula', 17 + 3 * H + 2 * k * h + h + c + 1)
print('--- P6 chains, hash cut to 2 bits')
import common
for m in (nxw, nxr, nxc):
    m.name_hash = lambda key, name: siphash24(key, name) & 3
    m.xattr_hash = lambda key, name: siphash24(key, b'x:' + name) & 3
d, fs, sv = fresh(); names = [b'%03d' % k + b'n' * 220 for k in range(90)]; w = {}
for k in names: fs.write(sv, fs.create(sv, 256, k, F), 0, k); w[b'/' + k] = k
fs.commit(); verify(d, w, '  chains built'); rnd = nxw.random.Random(3); rnd.shuffle(names); mx = 0
for n, k in enumerate(names):
    t = sv['t']; c0 = t.k; keys0 = {x for x, _ in t.scan((256, DIR_HASH, 0), (256, DIR_INDEX, 0))}; fs.unlink(sv, 256, k, defer=False); del w[b'/' + k]; keys1 = {x for x, _ in t.scan((256, DIR_HASH, 0), (256, DIR_INDEX, 0))}; mx = max(mx, len(keys0 - keys1))
    if n % 20 == 0: fs.commit(); verify(d, w, '  chains after %d deletions' % (n + 1), quiet=True)
print('  most DIR_HASH items removed by one unlink:', mx, '(SPACE 4 allows for one more item in a chain)')
