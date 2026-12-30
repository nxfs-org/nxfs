# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade

"""random operations over many commits, with snapshots; check after each; the newest 4 commits must stay complete; real numbers against the limits of SPACE 3"""
import sys, random, faulthandler; faulthandler.dump_traceback_later(560, exit=True)
from run import *
from nxc import J
F = S_IFREG << 12 | 0o644; D = S_IFDIR << 12 | 0o755
def limits(st, viol):
    for n, (h, k, i, made, mx) in st.items():
        pass
def go(seed, commits, N, G, ops=25, dev_blocks=None, snaps=True):
    r = random.Random(seed); dev = nxw.Overlay(nblocks=dev_blocks or N); fs = nxw.FS.format(dev, N, G, seed=seed); sv = fs.subvols[256]; dirs = [(256, b'')]; files = {}; fs.commit(); fs.write_labels(); snap = {}; worst = {}; excess = 0
    for c in range(commits):
        if r.random() < .15: v = nxr.Vol(dev); assert not v.ro; fs = nxw.FS.mount(dev, v, b'%d' % c); sv = fs.subvols[256]
        if snaps and r.random() < .12: nid = fs.snapshot(256, b'snap%d' % c); snap[nid] = {p: bytes(d) for p, (i, d) in files.items()}; fs.commit()
        elif r.random() < .1: fs.commit(slot_only=True); continue
        else:
            sizes = {t: None for t in 'RXGC'}
            nX0 = fs.count_nodes(fs.X); nC0 = fs.count_nodes(fs.C) if fs.C else 1; nG0 = fs.count_nodes(fs.GT); nR0 = fs.count_nodes(fs.R)
            for _ in range(r.randrange(1, ops)):
                q = r.random();
                if q < .35 or not files:
                    d, p = r.choice(dirs); nm = b'n%d_' % r.randrange(10**6) + b'x' * r.randrange(60)
                    if p + b'/' + nm in files: continue
                    i = fs.create(sv, d, nm, F); data = pat(r.choice([0, 5, 700, 1919, 1920, 5000, 30000]), r.randrange(99))
                    if data: fs.write(sv, i, 0, data, piece=r.choice([1, 2, 9, 4096]), gap=r.randrange(3))
                    files[p + b'/' + nm] = [i, bytearray(data)]
                elif q < .4 and len(dirs) < 12: d, p = r.choice(dirs); nm = b'd%d' % len(dirs); dirs.append((fs.create(sv, d, nm, D), p + b'/' + nm))
                elif q < .65:
                    p = r.choice(list(files)); i, d = files[p]; o = r.randrange(max(1, len(d) + 9000)); w = pat(r.choice([1, 100, 4096, 9000]), r.randrange(99)); fs.write(sv, i, o, w, piece=r.choice([1, 3, 99]), gap=r.randrange(2))
                    if len(d) < o + len(w): d.extend(bytes(o + len(w) - len(d)))
                    d[o:o + len(w)] = w
                elif q < .72:
                    d, p = r.choice(dirs); nm = b'pre%d' % r.randrange(10**6)
                    if p + b'/' + nm in files: continue
                    i = fs.create(sv, d, nm, F); n = r.randrange(1, 40); sz = r.randrange(n * BS); fs.prealloc(sv, i, 0, n, sz); files[p + b'/' + nm] = [i, bytearray(sz)]
                elif q < .8: p = r.choice(list(files)); fs.setxattr(sv, files[p][0], b'user.%d' % r.randrange(3), r.choice([None, pat(r.randrange(1025), 1), pat(r.randrange(1025, 30000), 2)]) if fs.chain_find(sv['t'], files[p][0], XATTR, xattr_hash(fs.key(sv), b'user.0'), nxw.xattr_spans, b'user.0') is not None else pat(2000, 3))
                else:
                    p = r.choice(list(files)); i, d = files.pop(p); q, nm = p.rsplit(b'/', 1); fs.unlink(sv, next(a for a, b in dirs if b == q), nm, defer=r.random() < .5)
            if r.random() < .5: fs.work(sv, r.randrange(1, 60))
            fs.commit(); st = fs.stats[-1]; h, k, ins, made, mx = st['X']
            # SPACE 3: L(X,k,i) = min(k*J(h),|X|) + i*(h+1)
            lim = min(k * J(h), nX0) + ins * (h + 1); worst['X'] = max(worst.get('X', 0), made / lim); assert made <= lim, ('X', st['X'], nX0)
            for t, n0 in (('R', nR0), ('C', nC0)):
                if t in st: h, k, ins, made, mx = st[t]; lim = min(k * h, n0) + ins * (h + 1) + (1 if n0 == 1 else 0); worst[t] = max(worst.get(t, 0), made / max(lim, 1)); assert made <= max(lim, 1), (t, st[t], n0)
            assert st['G'][3] <= nG0
            if c % 5 == 4 or c == commits - 1: verify(dev, {p: bytes(d) for p, (i, d) in files.items()}, 'seed %d commit %d' % (seed, fs.gen - 1), quiet=c != commits - 1)
        if c % 5 == 4 or c == commits - 1:
            v = nxr.Vol(dev); bg = v.by_gen(); assert not v.notes, v.notes
            for g in range(max(1, v.gen - 3), v.gen):      # FORMAT 8: the newest 4 commits stay complete; their bitmaps need not
                o = nxr.Vol(dev, raw_slot=bg[g], label=v.label); e, *_ = nxc.check(o); e = [x for x in e if not x.startswith('bitmap')]; assert not e, (g, e); o.tree_of_files()
            for nid, w in snap.items(): t = v.tree_of_files(nid); assert {p: x[2] for p, x in t.items() if x[0] == 8} == w
    print('   worst share of the limit', {k: round(x, 2) for k, x in worst.items()}, 'snapshots', len(snap)); return dev
if __name__ == '__main__':
    go(1, 40, 16384, 1 << 18); go(2, 40, 2 * 32768 + 1000 + 17, 1 << 15, snaps=False)
