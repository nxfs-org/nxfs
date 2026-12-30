# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# Fewest items of an extent tree of height h under the joining rule, by exact
# recursion over "a node with n children / items"; and the largest number of
# nodes for a given number of items, compared with Xmax.
LEAF, INNER = 51, 97          # full
JL, JI = 38, 73               # together at most this many -> must be joined
from functools import lru_cache
# least items of a node at level k that has n entries
@lru_cache(None)
def least(k, n):
    if k == 0: return n
    # neighbours a,b under one parent: size a + size b > J of the level below.
    J = JL if k == 1 else JI
    lo, hi = least(k-1, 1), None
    # alternate 1 and J entries (1 + J > J); starting with the small one
    small, big = (n+1)//2, n//2
    return small*lo + big*least(k-1, J)
def least_items(h):
    # the root has at least 2 children, or it is a leaf
    return 1 if h == 1 else least(h-1, 2)
for h in range(1, 10):
    print(h, least_items(h), "full tree of that height:", LEAF*INNER**(h-1))
def hmax(I):
    h = 1
    while h < 16 and least_items(h+1) <= I: h += 1
    return h
def h_packed(I):
    n = -(-I//LEAF); h = 1
    while n > 1: n = -(-n//INNER); h += 1
    return h
for I in (100, 900, 1406, 5000, 10**5, 10**6, 10**7, 10**8, 10**9, 4*10**9, 10**11, 10**13):
    print(I, "packed", h_packed(I), "highest", hmax(I))
