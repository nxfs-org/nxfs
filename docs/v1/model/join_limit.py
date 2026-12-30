#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade

"""SPACE 3: how many nodes can ONE change in the extent tree copy, if the joining rule is kept strictly?
Random insertions and removals in trees of small nodes (so that they get high), each change in a commit of its own.
Compared with J(h) = h + (h-1)(h-2) copies and h + 1 nodes made by splits."""
import random
from join_rule import T

def J(h): return h + (h - 1) * (h - 2)

def run(seed, par, steps):
    rng = random.Random(seed); t = T(*par); keys = []; have = set(); worst = {}; grow = True
    for _ in range(steps):
        if grow and len(keys) > rng.choice((200, 600, 1500)): grow = False
        if not grow and len(keys) < 20: grow = True
        t.commit(); h = t.h; add = not keys or rng.random() < (.8 if grow else .2)
        if add:
            x = rng.randrange(1 << 30) if not keys or rng.random() < .5 else rng.choice(keys) + 1
            if x in have: continue
            have.add(x); keys.append(x)
        else:
            i = rng.randrange(len(keys)); x = keys[i]; keys[i] = keys[-1]; keys.pop(); have.discard(x)
        t.change(x, add)
        assert t.copied <= J(h) and t.made <= h + 1, (h, t.copied, t.made)
        worst[h, add] = max(worst.get((h, add), 0), t.copied)
    assert t.bad() == 0
    return worst

if __name__ == '__main__':
    for par in ((4, 3, 4, 3), (5, 4, 5, 4), (6, 4, 6, 4), (8, 6, 8, 6), (7, 5, 5, 4)):
        w = {}
        for seed in range(12):
            for k, v in run(seed, par, 12000).items(): w[k] = max(w.get(k, 0), v)
        print(f'leaf/join/inner/join {par}')
        for (h, add), v in sorted(w.items()): print(f'   height {h}, {"insertion" if add else "removal"}: {v} copied, limit {J(h)}')
