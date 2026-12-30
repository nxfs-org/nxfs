# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade

"""joining rule and J(h) of SPACE 3/5 on tall trees: nothing is 'new' before a change; ROOM/JOIN scaled down so that small sets give heights 3-6"""
import random, sys, faulthandler; faulthandler.dump_traceback_later(500, exit=True)
import nxw; from common import *; from nxc import J
class W:
    gen = 1; uuid = bytes(16); newnodes = {}
    def __init__(s): s.n = 64
    def alloc_node(s): s.n += 1; return s.n
    def free(s, b, n=1): pass
def settle(t):
    def rec(n):
        n.new = False
        if n.level: [rec(e[1]) for e in n.items]
    if t.root: rec(t.root)
    t.reset()
def verify(t):
    c = [0, 0]
    if not t.root.level and not t.root.items: return [1, 0]
    def rec(n, lo, hi):
        c[0] += 1; assert lo <= n.low and n.high <= hi and n.fill <= nxw.ROOM and n.items; ks = [e[0] for e in n.items]; assert ks == sorted(set(ks)) and n.low <= ks[0] and ks[-1] < n.high
        if not n.level: c[1] += len(ks); return
        assert ks[0] == n.low
        for a, b in zip(n.items, n.items[1:]): assert a[1].fill + b[1].fill > nxw.JOIN, 'join'
        for i, (k, x) in enumerate(n.items): assert x.level == n.level - 1; rec(x, k, ks[i + 1] if i + 1 < len(ks) else n.high)
    rec(t.root, KMIN, KMAX); return c
over = {}
def run(seed, room, join, target, ops, mode):
    nxw.ROOM, nxw.JOIN = room, join; r = random.Random(seed); t = nxw.Tree(W(), 2, joins=True); keys = []; v = bytes(56); best = {}
    def step(k, val):
        settle(t); h = t.height() or 1; t.put(k, val); made = t.created; lim = J(h) + (h + 1 if val else 0); best.setdefault((h, bool(val)), 0); best[h, bool(val)] = max(best[h, bool(val)], made)
        if made > lim: over[h, bool(val)] = max(over.get((h, bool(val)), 0), made)
    for i in range(ops):
        grow = i < ops // 2 if mode == 'updown' else r.random() < (.8 if len(keys) < target else .5)
        if grow or not keys: k = (r.randrange(1 << 40), 30, 1); keys.append(k) if (t.root is None or t.get(k) is None) else None; step(k, v)
        else:
            j = r.randrange(len(keys)) if mode != 'range' or r.random() < .1 else min(len(keys) - 1, (i // 400 * 37) % max(1, len(keys)))
            if mode == 'range' and j < 5: keys.sort()
            k = keys.pop(j); step(k, None)
        if i % 500 == 0: verify(t)
    c = verify(t); print(mode, room, 'items', c[1], 'nodes', c[0], 'height', t.height(), 'most new nodes per change (height, insertion):', {k: (x, J(k[0]) + (k[0] + 1) * k[1]) for k, x in sorted(best.items())})
for s in range(3):
    run(s, 500, 375, 1500, 12000, 'mix'); run(s, 500, 375, 0, 12000, 'updown'); run(s, 500, 375, 1200, 12000, 'range')
run(9, 4000, 3000, 6000, 16000, 'updown')
print('above the limit:', over or 'never')
