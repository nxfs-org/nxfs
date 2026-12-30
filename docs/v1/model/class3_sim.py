#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade

"""SPACE 5.1 with a real extent tree of full-size nodes, the joining rule kept strictly.
Start: full leaves, free blocks alone in the ranges of full leaves, free = R2 exactly.
Then only class 3 commits: hs nodes of a subvolume tree are replaced (their items move, to the worst place found), and
every `every`-th commit one data extent goes (0 = never: empty files, hard links, RAID-Z).
Checked: free never below W of a step; free + |X| never smaller; real new nodes against Lemma 1 and against the larger one."""
import random, sys
from join_rule import T, LEAF
def xmax(I): return I // 18 + 2
def lem(k, i, h, n): return min(k * h, n) + i * (h + 1)
def lem2(k, i, h, n): return min(k * (h + (h - 1) * (h - 2)), n) + i * (h + 1)
def run(blocks, density, nodes, hs, every, steps, seed):
    rng = random.Random(seed); t = T(); used = []; free = []
    for x in range(blocks): (used if rng.random() < density else free).append(x)
    for x in used: t.change(x, True)
    # fill the leaves with the free blocks until each leaf is full
    rest = []
    rng.shuffle(free)
    for x in free:
        n = t.root
        while n.c is not None:
            import bisect; n = n.c[max(0, bisect.bisect_right(n.k, x) - 1)]
        if len(n.k) < LEAF: t.change(x, True); used.append(x)
        else: rest.append(x)
    t.commit(); rng.shuffle(used); S = used[:nodes]; D = used[nodes:]; hole = rest
    I0, X0, h0 = t.items, t.n, t.h
    k, i = 2 * hs + 1, hs
    Wd = lem2(k, i, h0 + 1, xmax(I0)) + hs + 12            # 12: root, checksum and group trees, constant here
    B = xmax(I0) - X0; f = Wd + B; low = f; over = 0; most = 0; key = f + X0
    for s in range(steps):
        t.commit(); W1 = lem(k, i, t.h, t.n); n0 = t.n
        cand = [rng.randrange(len(hole)) for _ in range(12)] if hole else []
        for _ in range(hs):
            a = rng.randrange(len(S)); best = None
            for _ in range(8):
                j = rng.randrange(len(hole)); x = hole[j]; n = t.root
                while n.c is not None: n = n.c[max(0, bisect.bisect_right(n.k, x) - 1)]
                if best is None or len(n.k) > best[0]: best = (len(n.k), j)
            j = best[1]; old, S[a] = S[a], hole[j]; t.change(S[a], True); t.change(old, False); hole[j] = old
        gain = 0
        if every and s % every == 0 and D: x = D.pop(); t.change(x, False); hole.append(x); gain = 1
        made = t.copied + t.made; most = max(most, made); over += made > W1
        assert f - made - hs - 12 >= 0, 'no space'
        f = f + gain - (t.n - n0); low = min(low, f - Wd); assert f + t.n >= key; key = f + t.n
    assert t.bad() == 0
    print(f'{blocks:7d} blocks, items {I0:6d}, S path {hs}, data every {every}: X {X0} -> {t.n} (B {B}), h {h0}->{t.h}; least free - Wd {low}; most new X nodes {most}, above Lemma 1: {over}')
import bisect
if __name__ == '__main__':
    for seed in (1, 2):
        for a in ((20000, .5, 3000, 3, 0, 15000), (20000, .5, 3000, 3, 10, 15000), (3000, .5, 400, 2, 3, 6000)): run(*a, seed)
