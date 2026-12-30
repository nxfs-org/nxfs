#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade

"""FORMAT 3.3 (growing, finding the slot) + 8 step 9 at 7a6b507, one device. A volume of size N1 grows to N2.
Every single place of ring A / ring B(N2) that is lost AFTER a commit was reported (unreadable, or wrong CRC, or an old slot
in it), then: which commit does a mount choose, and does it say anything?   usage: grow_slots.py [slots with the new size before
the old end is cleared and the growth is reported; text = 1]"""
import sys
K = int(sys.argv[1]) if len(sys.argv) > 1 else 1
N1, N2 = 'N1', 'N2'
def fresh(g):          # clean history up to commit g-1, size N1
    A = {i % 16: (i, N1) for i in range(max(1, g-16), g)}
    return {'A': dict(A), N1: dict(A), N2: {}}
def mount(v):
    """3.3 steps 1,3,4 -> (slot, 'rw'/'ro')"""
    A = [s for s in v['A'].values() if isinstance(s, tuple)]
    ends = {s[1] for s in A}
    B = [s for e in ends for s in v[e].values() if isinstance(s, tuple)]
    best = max(A + B)
    ro = any(v['A'].get(p) == 'EIO' and all(v[e].get(p) == 'EIO' for e in ends) for p in range(16))
    return best, 'ro' if ro else 'rw'
def boot(v):
    A = [s for s in v['A'].values() if isinstance(s, tuple)]; best = max(A)
    while True:
        n = v[best[1]].get((best[0]+1) % 16)
        if isinstance(n, tuple) and n[0] > best[0]: best = n
        else: return best
bad = 0; tried = 0
for g in range(2, 40):
    v = fresh(g)
    for i in range(K):                                   # step 3: slot(s) with the new size in A and B(N2), flushed
        v['A'][(g+i) % 16] = v[N2][(g+i) % 16] = (g+i, N2)
    v[N1] = {}                                           # step 4: old end cleared
    last = g+K-1                                         # reported
    for more in range(0, 3):                             # commits after it
        for ring in ('A', N2):
            for p in range(16):
                for what in ('EIO', 'CRC'):
                    w = {k: dict(x) for k, x in v.items()}; w[ring][p] = what
                    m, how = mount(w); b = boot(w); tried += 1
                    if m[0] < last and how == 'rw' or b[0] < last and how == 'rw':
                        # same contents? slots g..g+K-1 have the same trees
                        if (m[0] < g) or (b[0] < g) or last > g+K-1:
                            bad += 1
                            if bad <= 3: print(f'growth in commit {g}, {more} commits after it, newest reported {last}: place {p} of ring {ring} {what} -> mount {how} takes {m}, boot reader {b}, no message')
        last += 1; v['A'][last % 16] = v[N2][last % 16] = (last, N2)
print(f'K={K}: {tried} cases, {bad} give an older commit without a message')
