#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade

"""SPACE 3, Lemma 1 and SPACE 5: how many levels can i insertions add to a tree, and how many nodes stand above the old root then?
An insertion adds at most one node on each level (one split on each). Rules for the writer: an inner node is split into parts of at least
MIN children; neighbours are joined only if together they have at most J children. The enemy chooses where each node is added, how a
node is split and what is joined. Only the levels from the old root upwards are kept, as numbers of children."""
import random, sys
def limit(i, cap):                       # the table of SPACE 3
    e, b = 1, cap - 1
    while i > b: e += 1; b *= 8
    return e
class T:
    def __init__(s, cap, mn, join): s.cap, s.mn, s.join, s.lv = cap, mn, join, []   # lv[k] = children of each node on level h+k
    def add(s, pick, cut):
        """one more node on the level of the old root"""
        if not s.lv: s.lv.append([2]); return
        k = 0
        while True:
            row = s.lv[k]; j = pick(row); row[j] += 1
            if row[j] <= s.cap: return
            a = cut(row[j]); row[j:j+1] = [row[j] - a, a]; k += 1
            if k == len(s.lv): s.lv.append([2]); return
    def joinany(s, rnd):
        """two neighbours are joined; the level above loses a child"""
        for k in range(len(s.lv) - 1):
            r = s.lv[k]
            c = [j for j in range(len(r) - 1) if r[j] + r[j+1] <= s.join]
            if c and min(s.lv[k+1]) > 1:
                j = rnd.choice(c); r[j:j+2] = [r[j] + r[j+1]]; u = s.lv[k+1]; u[rnd.randrange(len(u))] -= 1; return
def run(cap, mn, join, n, pick, cut, rnd=None):
    t = T(cap, mn, join); worst = -9**9; grew = []; over = 0
    for i in range(1, n + 1):
        b = len(t.lv); t.add(pick, cut)
        if len(t.lv) > b: grew.append(i)
        if len(t.lv) > limit(i, cap): over += 1
        worst = max(worst, sum(map(len, t.lv)) - i)
        if rnd and rnd.random() < .3: t.joinany(rnd)
    return grew, worst, over
def full(r):
    m = max(r[-3:]); return len(r) - 1 - r[::-1].index(m) if m > 90 or len(r) < 40 else max(range(len(r)), key=r.__getitem__)
for cap, join in ((97, 73), (69, 52)):
    for name, mn in (("parts of 8", 8), ("parts of 1 (no rule)", 1)):
        g, w, o = run(cap, mn, join, 7000, full, lambda n: mn)
        print(f"at most {cap} children, {name}: a level more after {g} insertions; nodes above the old root minus insertions: at most {w}; table wrong {o} times")
rnd = random.Random(int(sys.argv[1]) if len(sys.argv) > 1 else 1); bad = 0
for _ in range(60):
    cap, join = rnd.choice(((97, 73), (69, 52))); q = rnd.random()
    g, w, o = run(cap, 8, join, 1500, lambda r: full(r) if rnd.random() < q else rnd.randrange(len(r)), lambda n: rnd.randint(8, n - 8), rnd)
    bad += o > 0 or w > 0
print("60 random enemies with joins, table or limit wrong:", bad)
