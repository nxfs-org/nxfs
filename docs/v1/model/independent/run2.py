# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade

"""second commit on top of the first (FORMAT 8), unfinished work, clean unmount, power cuts between the writes"""
import random, os, faulthandler; faulthandler.dump_traceback_later(100, exit=True)
from run import *
HERE = os.path.dirname(os.path.abspath(__file__))
def second(base, want, I):
    dev = nxw.Overlay(base=base); v = nxr.Vol(dev); assert not v.ro; fs = nxw.FS.mount(dev, v, b'x'); sv = fs.subvols[256]; w = dict(want); F = S_IFREG << 12 | 0o644
    i = fs.create(sv, 256, b'new.txt', F); fs.write(sv, i, 0, b'second commit'); w[b'/new.txt'] = b'second commit'
    fs.write(sv, I['many'], 50000, pat(30000, 99)); d = bytearray(w[b'/docs/many.bin']); d[50000:80000] = pat(30000, 99); w[b'/docs/many.bin'] = bytes(d)
    fs.write(sv, I['pre'], 16 * BS + 100, pat(9000, 50)); d = bytearray(w[b'/pre.bin']); d[16 * BS + 100:16 * BS + 9100] = pat(9000, 50); w[b'/pre.bin'] = bytes(d)
    z = [k for k, _ in sv['t'].scan() if k[1] == EXTENT_DATA]
    fs.write(sv, fs.lookup(sv, 256, b'zeta.lz4')[1], 3 * BS, pat(BS, 9)); d = bytearray(w[b'/zeta.lz4']); d[3 * BS:4 * BS] = pat(BS, 9); w[b'/zeta.lz4'] = bytes(d)
    fs.unlink(sv, fs.lookup(sv, 256, b'docs')[1], b'one.bin'); del w[b'/docs/one.bin']           # the work stays: item (0, PENDING, inode)
    fs.unlink(sv, 256, b'hello.txt'); del w[b'/hello.txt']
    base_gen = fs.gen; log = fs.commit(); return dev, fs, w, log
if __name__ == '__main__':
    d1, f1, sv, want1, I = build(); d1.save(HERE + '/vol1.img'); base = nxw.Overlay(HERE + '/vol1.img'); verify(base, want1, 'commit 1')
    d2, f2, want2, log = second(base, want1, I); verify(d2, want2, 'commit 2, work left'); d2x = nxw.Overlay(HERE + '/vol1.img'); d2x.d = dict(d2.d); d2x.save(HERE + '/vol2.img')
    print('commit 2 wrote', sum(1 for l in log if l[0] == 'w'), 'blocks', sum(1 for l in log if l[0] == 'flush'), 'flushes; nodes etc', f2.stats[-1])
    # ---- power cuts
    fl = [i for i, l in enumerate(log) if l[0] == 'flush']; body = [l for l in log[:fl[0]]]; slots = log[fl[0] + 1:fl[1]]; rnd = random.Random(5)
    def cut(ws, name, want, torn=None, bad=()):
        o = nxw.Overlay(base=base)
        for _, b, d in ws: o.d[b] = d
        if torn: o.d[torn] = o.read(torn)[:1000] + bytes(3096)
        o.bad = set(bad); v, e, b = verify(o, want, name, quiet=True)
        bt = nxr.Vol(o, boot=True); tr = bt.tree_of_files(); ok = all(tr[p][2] == d for p, d in want.items()); print('  cut %-46s mount: commit %d ro=%s errors %d wrong %d %s | boot reader: commit %d right=%s' % (name, v.gen, v.ro, len(e), len(b), v.notes, bt.gen, ok)); return v
    for i in range(12): cut(rnd.sample(body, rnd.randrange(len(body) + 1)), 'in step 9, subset %d' % i, want1)
    cut(body, 'after the first flush, no slot', want1); cut(body + slots[:1], 'slot in ring A only', want2); cut(body + slots[1:], 'slot in ring B only', want2)
    cut(body + slots, 'torn slot in A, good in B', want2, torn=slots[0][1]); cut(body + slots, 'torn in B, good in A', want2, torn=slots[1][1]); cut(body + slots[:1], 'torn in A, nothing in B', want1, torn=slots[0][1])
    cut(body + slots, 'place of A unreadable', want2, bad=[slots[0][1]]); cut(body + slots[:1], 'place unreadable in both', want1, bad=[slots[0][1], slots[1][1]])
    cut(body + slots, 'ring A gone', want2, bad=range(17, 33))
    # ---- finish the work, in two commits; then a clean unmount (slot only)
    f2 = nxw.FS.mount(d2, nxr.Vol(d2)); done = f2.work(f2.subvols[256], 1); f2.commit(); verify(d2, want2, 'commit 3, work half done %s' % done)
    done = f2.work(f2.subvols[256]); f2.commit(); verify(d2, want2, 'commit 4, work done %s' % done)
    f2.commit(clean=True, slot_only=True); v, *_ = verify(d2, want2, 'commit 5, slot only, clean'); print('trees_id %x parent_trees %x flags %d' % (v.slot['trees_id'], v.slot['parent_trees_id'], v.slot['flags']))
    n = len(d2.d); f3 = nxw.FS.mount(d2, nxr.Vol(d2)); f3.unlink(f3.subvols[256], 256, b'longlink', use_field=True); del want2[b'/longlink']; f3.commit(); verify(d2, want2, 'commit 6, pending_ino')
