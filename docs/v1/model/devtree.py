#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade

"""SPACE 5, device tree: is `free(system) >= 3|V| + 128` after each commit that makes a chunk enough for every later commit of class 3?
Class 3 (replace, remove, GONE, MIGRATE) never changes the number of CHUNK items or their lengths; it adds at most 64 GONE and 16 MIGRATE items.
One such commit changes at most 18 items and inserts at most one (a GONE item goes in alone, so 64 old ones and any number of strange devices do no harm).
1. exact worst value of |V| - bytes/1400 for each height under the joining rule (at most 3000 bytes together -> joined).
2. from that, for each size of the tree when the last chunk was made: the free blocks left in the worst case, against the largest `Wv`.
3. random runs of a real tree with items of these lengths, at the floor."""
import random, sys
LEAF, JOIN, INNER, IJ = 4000, 3000, 97, 73         # bytes in a leaf, bytes of two neighbours, children
MIN, GONE, MIG = 21 + 8 + 10, 21 + 72, 21 + 20     # shortest CHUNK item, GONE, MIGRATE
LAM = 1 / 1400
def J(h): return h + (h - 1) * (h - 2)
def exact(maxh):
    val = [None] + [1 - LAM * s if s >= MIN else float('-inf') for s in range(1, LEAF + 1)]; j = JOIN; out = [(1, 1.0)]
    for h in range(2, maxh + 1):
        n = len(val) - 1; pre = val[:]; best = [None] * (INNER + 1); best[1] = max(val[1:])
        for c in range(2, INNER + 1):
            suf = [float('-inf')] * (n + 2)
            for s in range(n, 0, -1): suf[s] = max(suf[s + 1], pre[s])
            pre = [None] + [val[s] + suf[max(1, j + 1 - s)] for s in range(1, n + 1)]
            best[c] = max(pre[1:])
        out.append((h, max(1 + best[c] for c in range(2, INNER + 1))))
        val = [None] + [1 + best[c] for c in range(1, INNER + 1)]; j = IJ
    return out
def least(h):
    """fewest bytes of a tree of height h"""
    def f(k, n):
        if k == 0: return n
        j = JOIN + 1 - MIN if k == 1 else IJ; lo = f(k - 1, MIN if k == 1 else 1)
        return (n + 1) // 2 * lo + n // 2 * f(k - 1, j)
    return MIN if h == 1 else f(h - 1, 2)
def hmax(b):
    h = 1
    while least(h + 1) <= b: h += 1
    return h
def Wv(v, vi, h, n): return min(v * J(h), n) + vi * (h + 1)
if __name__ == '__main__':
    ex = exact(7); C = max(v for _, v in ex)
    print('1. nodes - bytes/1400 at most, by height:', ' '.join(f'{h}: {v:.2f}' for h, v in ex))
    worst = None
    for v0 in list(range(1, 200000)) + [10**6, 10**7, 10**8]:
        b = LEAF * v0 + 64 * GONE + 16 * MIG; v1 = int(LAM * b + C); h = hmax(b)
        left = (3 * v0 + 128) + v0 - v1; need = Wv(18, 1, h, v1)
        if worst is None or left - need < worst[0]: worst = (left - need, v0, v1, h, left, need)
    print('2. least room: %d (tree of %d nodes, later %d, height %d: %d blocks left, one commit needs %d)' % worst)
    print('   ', 'ok' if worst[0] >= 0 else 'TOO SMALL')
    # 2b. a commit that makes only a SYSTEM chunk may end below the floor: from the worst state above, is there more room after it than before?
    small = None
    for v0 in list(range(1, 60000)):
        b = LEAF * v0 + 64 * GONE + 16 * MIG; room = None
        for k in range(9):                          # k system chunks, 2048 blocks each less 2 * 8 bitmap blocks, item of the longest kind
            bb = b + k * (29 + 160); v1 = int(LAM * bb + C); h = hmax(bb)
            left = (3 * v0 + 128) + v0 - v1 + k * (2048 - 16); now = left - Wv(18, 1, h, v1)
            if room is not None: small = min(small if small is not None else now - room, now - room)
            room = now
    print('2b. one more system chunk gives at least %d blocks of room' % small, 'ok' if small > 0 else 'TOO SMALL')
    # 3. leaves only, which are nearly all nodes; lengths in bytes
    rnd = random.Random(int(sys.argv[1]) if len(sys.argv) > 1 else 1); most = 0
    for run in range(300):
        w = rnd.choice((1, 2, 3, 6, 16)); L = 29 + 10 * w; n = rnd.choice((3, 20, 200, 3000)); per = LEAF // L
        leaves = [[('c', L)] * min(per, n - i) for i in range(0, n, per)]; v0 = len(leaves); gone = []; top = v0; c = 0
        def fix(i):
            while True:
                if i and sum(x[1] for x in leaves[i-1] + leaves[i]) <= JOIN: leaves[i-1:i+1] = [leaves[i-1] + leaves[i]]; i -= 1
                elif i + 1 < len(leaves) and sum(x[1] for x in leaves[i] + leaves[i+1]) <= JOIN: leaves[i:i+2] = [leaves[i] + leaves[i+1]]
                else: return
        for _ in range(400):
            c += 1; i = rnd.randrange(len(leaves)); leaves[i].insert(rnd.randrange(len(leaves[i]) + 1), (c, GONE)); gone.append(c)
            if sum(x[1] for x in leaves[i]) > LEAF:
                k = rnd.randrange(1, len(leaves[i])); leaves[i:i+1] = [leaves[i][:k], leaves[i][k:]]; fix(i)
            if len(gone) > 64:
                g = gone.pop(0); i = next(i for i, l in enumerate(leaves) if any(x[0] == g for x in l))
                leaves[i] = [x for x in leaves[i] if x[0] != g]
                if leaves[i]: fix(i)
                elif len(leaves) > 1: del leaves[i]
            top = max(top, len(leaves)); assert len(leaves) <= LAM * sum(x[1] for l in leaves for x in l) + C
        most = max(most, top - 2.9 * v0)
    print('3. 300 random runs of 400 replaces: leaves above 2.9 times those at the start: at most %.1f' % most)
