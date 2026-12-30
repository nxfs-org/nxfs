#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade

"""SPACE 3 and 5: the joining rule of the extent tree.
1. exact worst value of |X| - I/18 for each height (chain over sizes, not greedy): Xmax(I) = I/18 + 2 is enough.
2. the seam: joining two inner nodes makes two children neighbours that may have to be joined as well.
   How many nodes does one removal copy? (join_limit.py compares that with the limit J(h).)
class3_sim.py runs class 3 steps on a volume at its floor with this tree."""
import random, bisect, sys, os
from fractions import Fraction as Fr
LEAF, LJ, INNER, IJ = 51, 38, 97, 73

def exact(maxh=8, lam=Fr(1, 18)):
    val = [None] + [1 - lam * s for s in range(1, LEAF + 1)]; J = LJ; out = []
    val = [None] + [float(v) for v in val[1:]]
    for h in range(2, maxh + 1):
        n = len(val) - 1                                     # sizes 1..n of nodes one level below
        # best[c][s]: best sum of c siblings, the last with size s
        pre = val[:]; best = [None] * (INNER + 1); best[1] = max(val[1:])
        for c in range(2, INNER + 1):
            suf = [float('-inf')] * (n + 2)
            for s in range(n, 0, -1): suf[s] = max(suf[s + 1], pre[s])
            pre = [None] + [val[s] + suf[max(1, J + 1 - s)] if max(1, J + 1 - s) <= n else float('-inf') for s in range(1, n + 1)]
            best[c] = max(pre[1:])
        out.append((h, max(1 + best[c] for c in range(2, INNER + 1))))
        val = [None] + [1 + best[c] for c in range(1, INNER + 1)]; J = IJ
    return out

class N:
    __slots__ = ('k', 'c', 'new')
    def __init__(s, k, c, new=True): s.k, s.c, s.new = k, c, new
class T:
    """The rule kept strictly, copies counted. cap/join sizes can be made small."""
    def __init__(s, leaf=LEAF, lj=LJ, inner=INNER, ij=IJ):
        s.p = (leaf, lj, inner, ij); s.root = N([], None); s.n = 1; s.items = 0; s.h = 1; s.copied = 0; s.made = 0
    def commit(s):
        st = [s.root]
        while st:
            n = st.pop()
            if n.new:
                n.new = False
                if n.c: st += n.c
        s.copied = 0; s.made = 0
    def touch(s, n):
        if not n.new: n.new = True; s.copied += 1
    def fits(s, a, b): return len(a.k) + len(b.k) <= (s.p[1] if a.c is None else s.p[3])
    def join(s, P, i):
        """join children i, i+1 of P; then the seam below"""
        a, b = P.c[i], P.c[i + 1]
        if not a.new and not b.new: s.touch(a)               # neither is new: a new block
        a.new = True
        seam = len(a.k)
        if b.c is not None: b.k[0] = P.k[i + 1]
        a.k += b.k
        if a.c is not None: a.c += b.c
        del P.c[i + 1]; del P.k[i + 1]; s.n -= 1
        if a.c is not None and s.fits(a.c[seam - 1], a.c[seam]): s.join(a, seam - 1)
    def change(s, x, add):
        p = []; n = s.root
        while True:
            s.touch(n); p.append(n)
            if n.c is None: break
            n = n.c[max(0, bisect.bisect_right(n.k, x) - 1)]
        if add: bisect.insort(n.k, x); s.items += 1
        else: i = bisect.bisect_left(n.k, x); assert n.k[i] == x; del n.k[i]; s.items -= 1
        for d in range(len(p) - 1, -1, -1):
            n = p[d]; P = p[d - 1] if d else None
            if len(n.k) > (s.p[0] if n.c is None else s.p[2]):
                m = len(n.k) // 2; r = N(n.k[m:], None if n.c is None else n.c[m:]); n.k = n.k[:m]
                if n.c is not None: n.c = n.c[:m]
                s.n += 1; s.made += 1
                if P is None: P = s.root = N([n.k[0]], [n]); s.n += 1; s.h += 1; s.made += 1
                i = P.c.index(n); P.k.insert(i + 1, r.k[0]); P.c.insert(i + 1, r)
            if P is None: break
            if not n.k:
                i = P.c.index(n); del P.c[i]; del P.k[i]; s.n -= 1; lo = i - 1; hi = i
            else: lo = P.c.index(n) - 1; hi = lo + 3
            i = max(0, lo)
            while i + 1 < len(P.c) and i < hi + 1:
                if s.fits(P.c[i], P.c[i + 1]): s.join(P, i)
                else: i += 1
        while s.root.c is not None and len(s.root.c) == 1: s.root = s.root.c[0]; s.n -= 1; s.h -= 1
    def bad(s):
        st = [s.root]; b = 0
        while st:
            n = st.pop()
            if n.c is None: continue
            b += sum(s.fits(x, y) for x, y in zip(n.c, n.c[1:])); st += n.c
        return b
    def build(s, sizes):
        """sizes: nested lists, leaves are numbers of items"""
        ctr = [0]
        def mk(x):
            s.n += 1
            if isinstance(x, int):
                k = list(range(ctr[0], ctr[0] + x)); ctr[0] += x; s.items += x; return N(k, None, False), 1
            ch = [mk(y) for y in x]; return N([c.k[0] for c, _ in ch], [c for c, _ in ch], False), ch[0][1] + 1
        s.n = 0; s.root, s.h = mk(sizes); return s

def small_search(params, target, seconds_steps, seed=1):
    rng = random.Random(seed); t = T(*params); live = []; worst = {}
    for k in range(seconds_steps):
        grow = t.items < target and rng.random() < .52
        if grow or not live: x = rng.random(); t.change(x, True); live.append(x)
        else:
            h = t.h; i = rng.randrange(len(live)); live[i], live[-1] = live[-1], live[i]; t.commit(); t.change(live.pop(), False)
            worst[h] = max(worst.get(h, 0), t.copied)
        t.commit()
    assert t.bad() == 0
    return worst

if __name__ == '__main__':
    print('1. exact maximum of nodes - items/18, against 2')
    for h, v in exact(11): print(f'   h {h}: {v:8.3f}   {"ok" if v <= 2 else "TOO SMALL"}')
    print('2. seam. height 3, root with the inner nodes P (36 leaves) and Q (38 leaves)')
    P = [1, 38] * 17 + [38, 1]; Q = [1, 38] * 19       # pairs hold 39; the last leaf of P and the first of Q hold 1 + 1
    t = T().build([P, Q]); assert t.bad() == 0
    k = t.root.c[0].c[0].k[0]; t.change(k, False)
    print(f'   one removal: nodes copied {t.copied}, Lemma 1 says {3}; broken pairs left {t.bad()}')
    for par in ((5, 3, 5, 3), (6, 4, 6, 4), (8, 6, 8, 6)):
        for target in (60, 400, 3000):
            print(f'   small nodes {par}, about {target} items: most nodes copied by one removal, by height: {small_search(par, target, 60000)}')
