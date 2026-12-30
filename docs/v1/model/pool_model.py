#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade

"""Model of POOLS.md: the tables of section 5 as the text says them, commits, fence, rebuild, add, replace, remove,
GONE items, -o part with given_up, failing members, and a member that lost writes which it had confirmed.

Physical devices 0..N-1 (A, B, ...); the first M are members, the rest are spares. N-way mirror: a member with
`full` holds everything; an added member holds no stripes (full=0) and takes slots only.

Switches (positional) take one rule away, to see that the search notices it:
  noline     no rule about the ring of a current member
  oldrow4    "one commit more": the others must have H, P or the base of d as newest slot
  nocs       a member that becomes behind loses its cursor_slot
  nogonecs   the GONE item has no cursor_slot
  nodam      a fence gives a damaged member the head as base
  redo       an interrupted rebuild always starts with steps 1 - 3 again
  clearany   the ring is cleared in any order
  nogup      -o part does not record given_up
"""
import sys, itertools, argparse
from collections import namedtuple, Counter
Slot = namedtuple('Slot', 'gen parent epoch rec content nonce trees gone')
R = namedtuple('R', 'st base bp cursor cs gup full')          # member record
G = namedtuple('G', 'dev base bp gup cs')                     # GONE item
CUR = R('C', None, None, 0, None, None, 1)
SL = []; SLI = {}; CO = [None]; COI = {}; ANC = [frozenset([0])]
NAMES = 'ABCDEF'
def names(l): return ''.join(NAMES[i] for i in sorted(l)) or '-'
def content(parent, k):
    key = (parent, k)
    if key not in COI:
        COI[key] = len(CO); CO.append(key); ANC.append(ANC[parent] | {COI[key]})
    return COI[key]
OPT = set()
def newest(dev):
    r = dev[0]
    return max((s for _, s in r), key=lambda s: SL[s].gen) if r else None
def put(dev, sid):
    ring = dict(dev[0]); ring[SL[sid].gen % 16] = sid
    return (tuple(sorted(ring.items())), dev[1])
def has(dev, sid): return any(s == sid for _, s in dev[0])
def refs(q):
    s = SL[q]; out = {s.parent, s.trees, s.epoch}
    for r in s.rec:
        if r: out |= {r.base, r.bp, r.cs, r.gup}
    for g in s.gone: out |= {g.base, g.bp, g.gup, g.cs}
    return out

def tr(i): return SL[i].trees if i is not None else None

def cur2(H, h, e, state):
    """e is current by the second line of the table"""
    r = H.rec[e]; x = newest(state[0][e])
    return r is not None and r.st == 'C' and x is not None and (x in (h, H.parent) or x == r.cs)
def in_line(H, h, x, state, pres):
    """the trees_id of X is that of a slot in the ring of a member that is current here"""
    if 'noline' in OPT: return False
    return any(cur2(H, h, e, state) and any(SL[q].trees == SL[x].trees for _, q in state[0][e][0]) for e in pres)
def plain(H, h, e, state, pres):
    """e is explained as current, or as behind by base, trees_id or cursor_slot: not by given_up, not by "one commit more" """
    if e not in pres or H.rec[e] is None: return False
    x = newest(state[0][e]); r = H.rec[e]
    if x is None: return False
    if r.st == 'C': return cur2(H, h, e, state)
    if x in (r.base, r.bp) and x is not None: return True
    if r.base is not None and SL[x].trees in (H.trees, tr(r.base), tr(r.bp)): return True
    return x == r.cs
def behind_rules(H, h, X, x, d, base, bp, gup, cs, state, pres):
    if x is None: return 'behind'
    if x in (base, bp, gup, cs): return 'behind'
    if base is not None and X.trees in (H.trees, tr(base), tr(bp)): return 'behind'
    if in_line(H, h, x, state, pres): return 'behind'
    if base is not None and X.parent == base and X.rec[d] is not None and X.rec[d].st == 'C':
        others = [e for e, q in enumerate(X.rec) if e != d and q and q.st == 'C']
        if others:
            if 'oldrow4' in OPT:
                ok = all(e in pres and newest(state[0][e]) in (h, H.parent, base, bp) and newest(state[0][e]) is not None for e in others)
            else: ok = all(plain(H, h, e, state, pres) for e in others)
            return 'behind' if ok else 'foreign'
    if X.rec[d] is not None and X.rec[d].st == 'B': return 'behind' if x in (h, H.parent) else 'foreign'
    if base is None and X.rec[d] is None: return 'behind'
    return 'separate'

def role(h, d, state, pres):
    H = SL[h]; r = H.rec[d]; x = newest(state[0][d]); X = SL[x] if x is not None else None
    if r is None:                                   # not named by the head
        if x is None or X.rec[d] is None: return 'ignored'
        for g in H.gone:
            if g.dev == d:
                v = behind_rules(H, h, X, x, d, g.base, g.bp, g.gup, None if 'nogonecs' in OPT else g.cs, state, pres)
                return 'ignored' if v == 'behind' else v
        return 'separate'
    if r.st == 'C':
        if x is None: return 'damaged'
        if x in (h, H.parent) or x == r.cs: return 'current'
        if H.parent is not None and X.gen < SL[H.parent].gen and any(e != d and cur2(H, h, e, state) and has(state[0][e], x) for e in pres):
            return 'damaged'
        if X.trees in (H.trees, tr(H.parent)) or in_line(H, h, x, state, pres): return 'behind'
        if X.rec[d] is not None and X.rec[d].st == 'B': return 'foreign'
        return 'separate'
    return behind_rules(H, h, X, x, d, r.base, r.bp, r.gup, r.cs, state, pres)

def candidates(state, pres):
    good = []
    for h in {newest(state[0][d]) for d in pres} - {None}:
        ro = {d: role(h, d, state, pres) for d in pres}
        if any(v == 'current' and SL[h].rec[d].full for d, v in ro.items()): good.append((h, ro))
    return good
def opening(state, pres):
    good = candidates(state, pres)
    if not good: return ('none',)
    X = [newest(state[0][d]) for d in pres]
    rank = lambda t: (SL[t[0]].gen, X.count(t[0]), t[0])
    ok = [t for t in good if 'separate' not in t[1].values()]
    clean = [t for t in ok if 'foreign' not in t[1].values()]
    if 'bestgen' in OPT:
        if not ok: return ('split',)
        b = max(ok, key=rank)
        return (('newer-missing',) if 'foreign' in b[1].values() else ('head',)) + b
    if clean: return ('head',) + max(clean, key=rank)
    if ok: return ('newer-missing',) + max(ok, key=rank)
    return ('split',)

def new_content(state, parent):
    used = set(state[1])
    for dev in state[0]:
        used |= {c for c, _ in dev[1]} | {SL[s].content for _, s in dev[0]}
    k = 0
    while (parent, k) in COI and COI[(parent, k)] in used: k += 1
    return content(parent, k)
def mk(state, gen, parent, rec, cont, trees_new, ep_new, gone):
    P = SL[parent]
    inuse = set()
    for dev in state[0]:
        for _, q in dev[0]: inuse.add(q); inuse |= refs(q)
    n = 0
    while True:
        key = (gen, parent, ep_new, rec, cont, n, trees_new, gone)
        i = SLI.get(key)
        if i is None:
            i = len(SL); SLI[key] = i
            SL.append(Slot(gen, parent, i if ep_new else P.epoch, rec, cont, n, i if trees_new else P.trees, gone)); return i
        if i not in inuse and i != parent: return i
        n += 1
def subsets(l):
    for k in range(len(l) + 1): yield from itertools.combinations(l, k)

class Sess:
    __slots__ = ('st', 'h', 'cur', 'reb', 'pres', 'fenced', 'log', 'part')
    def __init__(s, st, h, cur, reb, pres, fenced, log, part=None):
        s.st, s.h, s.cur, s.reb, s.pres, s.fenced, s.log, s.part = st, h, cur, reb, pres, fenced, log, part
    def key(s): return (s.st, s.h, s.cur, s.reb, s.pres, s.fenced)
    def but(s, **k):
        t = Sess(s.st, s.h, s.cur, s.reb, s.pres, s.fenced, s.log, s.part)
        for a, v in k.items(): setattr(t, a, v)
        return t
def setdev(state, d, ring=None, blocks=None):
    ds = list(state[0]); ds[d] = (ds[d][0] if ring is None else ring, ds[d][1] if blocks is None else blocks)
    return (tuple(ds), state[1])
def scribble(state, devs, cont):
    for d in devs: state = setdev(state, d, blocks=frozenset(b for b in state[0][d][1] if b[0] in ANC[cont]))
    return state
def land(state, sid, devs):
    ds = list(state[0])
    for d in devs: ds[d] = put(ds[d], sid)
    return (tuple(ds), state[1])
def hold(state, devs, cont):
    for d in devs: state = setdev(state, d, blocks=state[0][d][1] | {(cont, 0), (cont, 1)})
    return state
def report(state, cont): return (state[0], state[1] | ANC[cont])

def behind(r, h): return R('B', h, SL[h].parent, 0, None if 'nocs' in OPT else r.cs, None, r.full)
def stranger(r, x): return R('B', None, None, 0, None, x, r.full)       # here, but not what the head says: no base

def commit(se, rest, name, rec=None, new=True, join=None, ep=False, gone=None, fail=True):
    """POOLS 4. rec: the record to write; join: member that gets its first slot in step 3; ep: new epoch."""
    st, h = se.st, se.h; H = SL[h]
    gone = H.gone if gone is None else gone
    rec = tuple(None if r is None else r._replace(cs=None) if r.st == 'C' and i != join else r for i, r in enumerate(rec or H.rec))
    W = sorted(d for d in se.cur if rec[d] is not None and rec[d].st == 'C' and d != join)
    B = [d for d in sorted(se.cur | se.reb) if d != join and H.rec[d].full] + ([join] if join is not None and rec[join].full else [])
    cont = H.content
    if new:
        cont = new_content(st, H.content)
        st = scribble(st, B, H.content)
        rest.append((st, se.log + [f'{name}: cut before any slot']))
        stw = hold(st, B, cont)
    else: stw = st
    s1 = mk(stw, H.gen + 1, h, rec, cont, new, ep, gone)
    g1 = H.gen + 1
    for sub in subsets(W): rest.append((land(stw, s1, sub), se.log + [f'{name}: cut, slot g{g1} only on {names(sub)}']))
    full = land(stw, s1, W)
    cur1 = frozenset(W)
    if join is not None:
        rest.append((full, se.log + [f'{name}: cut before the slot reaches {names([join])}']))
        full = land(full, s1, [join]); cur1 |= {join}
    reb1 = frozenset(d for d in se.reb if rec[d] is not None and d not in cur1)
    yield se.but(st=report(full, cont), h=s1, cur=cur1, reb=reb1, log=se.log + [f'{name}: done g{g1}'])
    if join is not None and fail and FAIL:
        for landed in (0, 1):
            stc = land(stw, s1, W + ([join] if landed else []))
            r2 = list(rec); r2[join] = behind(rec[join], s1); r2 = tuple(r2)
            s2 = mk(stc, g1 + 1, s1, r2, cont, False, True, gone)
            w = f'{name}: {names([join])} fails in slot g{g1} ({"landed" if landed else "not landed"})'
            for sub in subsets(W): rest.append((land(stc, s2, sub), se.log + [w + f', cut, second slot g{g1+1} on {names(sub)}']))
            yield se.but(st=report(land(stc, s2, W), cont), h=s2, cur=frozenset(W), reb=reb1 - {join}, log=se.log + [w + f'; done with g{g1+1}'])
    if join is not None or not fail or not FAIL or len(W) < 2: return
    for m in W:
        rw = [w for w in W if w != m]
        if not any(rec[w].full for w in rw): continue
        if new:
            r2 = list(rec); r2[m] = behind(rec[m], h); r2 = tuple(r2)
            stb = hold(st, [b for b in B if b != m], cont)
            s = mk(stb, g1, h, r2, cont, new, True, gone)
            for sub in subsets(rw): rest.append((land(stb, s, sub), se.log + [f'{name}: {names([m])} fails in data, cut, slot g{g1} on {names(sub)}']))
            yield se.but(st=report(land(stb, s, rw), cont), h=s, cur=frozenset(rw), reb=reb1, log=se.log + [f'{name}: {names([m])} fails in data; done without it g{g1}'])
        for landed in (0, 1):
            stc = land(stw, s1, rw + ([m] if landed else []))
            r2 = list(rec); r2[m] = behind(rec[m], s1); r2 = tuple(r2)
            s2 = mk(stc, g1 + 1, s1, r2, cont, False, True, gone)
            w = f'{name}: {names([m])} fails in slot g{g1} ({"landed" if landed else "not landed"})'
            for sub in subsets(rw): rest.append((land(stc, s2, sub), se.log + [w + f', cut, second slot g{g1+1} on {names(sub)}']))
            yield se.but(st=report(land(stc, s2, rw), cont), h=s2, cur=frozenset(rw), reb=reb1, log=se.log + [w + f'; done with g{g1+1}'])

def fence(se, rest):
    H = SL[se.h]
    if se.fenced: yield se; return
    curH = {d for d, r in enumerate(H.rec) if r and r.st == 'C'}
    rebH = {d for d, r in enumerate(H.rec) if r and r.st == 'B' and r.cursor > 0}
    if se.part is None and se.cur == curH and rebH <= se.reb:
        yield se.but(fenced=True); return
    rec = list(H.rec); gone = list(H.gone); treechange = False
    for d in curH - se.cur:
        rec[d] = stranger(rec[d], newest(se.st[0][d])) if d in se.pres and 'nodam' not in OPT else behind(rec[d], se.h)
    for d in rebH - se.reb: rec[d] = rec[d]._replace(cursor=0)
    if se.part is not None and 'nogup' not in OPT:
        for d, v in se.part.items():
            x = newest(se.st[0][d])
            if v in ('separate', 'foreign'):
                if rec[d] is not None: rec[d] = stranger(rec[d], x)
                else:
                    gone = [g for g in gone if g.dev != d] + [G(d, None, None, x, None)]; treechange = True
    for s in commit(se, rest, 'fence', tuple(rec), new=treechange, ep=True, gone=tuple(sorted(gone, key=lambda g: g.dev))):
        s.fenced = True
        if se.part is not None:
            QUEST.append((s, se.h))
        s.part = None
        yield s
QUEST = []

def ops(se, rest):
    for f in fence(se, rest):
        yield from commit(f, rest, 'commit')
        H = SL[f.h]
        for b in sorted(f.pres - f.cur):
            if REBUILD and H.rec[b] is not None and H.rec[b].st == 'B': yield from rebuild(f, b, rest)
        # spares: a device that no record of the head names, without any slot (zeros were written to it)
        free = [d for d in f.pres if H.rec[d] is None and not any(g.dev == d for g in H.gone) and newest(f.st[0][d]) is None]
        if ADD:
            for d in free:
                rec = list(H.rec); rec[d] = CUR._replace(full=0)
                yield from commit(f, rest, f'add {names([d])}', tuple(rec), join=d, ep=True)
        mem = [d for d, r in enumerate(H.rec) if r]
        for o in mem:
            if not any(d != o and H.rec[d].full for d in f.cur): continue
            r = H.rec[o]
            if REPL:
                for d in free:
                    rec = list(H.rec); rec[o] = None; rec[d] = R('B', None, None, 0, None, None, 1)
                    yield from drop(f, rest, f'replace {names([o])} by {names([d])}', o, rec)
            if REMOVE:
                rec = list(H.rec); rec[o] = None
                for t in drop(f, rest, f'remove {names([o])}', o, rec):
                    yield t
                    if o in f.pres:
                        s2 = setdev(t.st, o, ring=(), blocks=frozenset())
                        yield t.but(st=s2, log=t.log + [f'labels of {names([o])} overwritten'])

def drop(f, rest, name, o, rec):
    """A commit without member o, with its GONE item. If o was current the base is this commit: its id is not known to
    the model before the slot is made, so the base is given as (this commit's parent as base_parent)."""
    H = SL[f.h]; r = H.rec[o]
    if r.st == 'C': g = G(o, f.h, H.parent, None, None)      # base = H: o has H (head written first) or P
    else: g = G(o, r.base, r.bp, r.gup, r.cs)
    gone = tuple(sorted(H.gone + (g,), key=lambda g: g.dev))
    yield from commit(f, rest, name, tuple(rec), new=True, ep=(r.st == 'C'), gone=gone)

def rebuild(se, b, rest):
    nb = names([b]); H = SL[se.h]
    if b in se.reb: stages = [se]
    else:
        rec = list(H.rec); rec[b] = rec[b]._replace(cursor=0, cs=None)
        s = next(iter(commit(se, rest, f'rebuild {nb} step1', tuple(rec), new=False, fail=False)))
        r = list(SL[s.h].rec); r[b] = r[b]._replace(cs=s.h)
        t = next(iter(commit(s, rest, f'rebuild {nb} step2 (names g{SL[s.h].gen})', tuple(r), new=False, fail=False)))
        ring = t.st[0][b][0]; x = newest(t.st[0][b])
        parts = [[p for p in ring if p[1] == x]] if 'clearany' not in OPT else [ring[:k] for k in range(len(ring))] + [[p for p in ring if p[1] != x]]
        for q in parts: rest.append((setdev(t.st, b, ring=tuple(q)), t.log + [f'rebuild {nb}: cut while its ring is cleared']))
        st = setdev(t.st, b, ring=())
        rest.append((st, t.log + [f'rebuild {nb}: cut after clearing its ring']))
        st = land(st, s.h, [b]); lg = t.log + [f'S=g{SL[s.h].gen} on {nb}']
        rest.append((st, lg)); stages = [t.but(st=st, reb=t.reb | {b}, log=lg)]
    for s in stages:
        yield s
        S = SL[s.h]
        def copy(state, halves):
            state = scribble(state, [b], S.content)
            return setdev(state, b, blocks=state[0][b][1] | {(c, x) for c in ANC[S.content] for x in halves})
        half = [s]
        if S.rec[b].cursor == 0:
            r = list(S.rec); r[b] = r[b]._replace(cursor=1)
            half = [next(iter(commit(s.but(st=copy(s.st, (0,)), log=s.log + [f'copy lower half to {nb}']), rest, 'cursor', tuple(r), new=False, fail=False)))]
        for t in half:
            yield t
            T = SL[t.h]; st = copy(t.st, (1,)); lg = t.log + [f'copy upper half to {nb}']
            rest.append((st, lg + ['cut']))
            r = list(T.rec); r[b] = CUR._replace(cs=T.rec[b].cs)
            yield from commit(t.but(st=st, log=lg), rest, f'{nb} current', tuple(r), new=False, join=b, ep=True)

def check(state, pres, res):
    rep = state[1]; own = {}
    for d in pres:
        x = newest(state[0][d]); own[d] = rep & ANC[SL[x].content] if x is not None else frozenset()
    complete = lambda e, X: {(c, y) for c in ANC[X.content] for y in (0, 1)} <= state[0][e][1]
    if res[0] == 'head':
        h, ro = res[1], res[2]; anc = ANC[SL[h].content]
        for d in pres:
            v = ro[d]; x = newest(state[0][d]); r = SL[h].rec[d]
            gup = {g.gup for g in SL[h].gone if g.dev == d} | ({r.gup} if r else set())
            if not own[d] <= anc and x not in gup: yield (f'a: reported commit lost without a message', f'head g{SL[h].gen}; {names([d])} is "{v}", its slot g{SL[x].gen} has reported commits the head lacks')
            if v == 'current' and r.full and not complete(d, SL[h]): yield ('b: a member counted as current lacks blocks', f'head g{SL[h].gen}, member {names([d])}')
            if v == 'damaged' and x is not None and not LOSE: yield ('c2: healthy member called damaged', f'head g{SL[h].gen}, member {names([d])} has g{SL[x].gen}')
            if v == 'behind' and r.full and r.cursor == 1 and r.cs == x and not {(c, 0) for c in anc} <= state[0][d][1]:
                yield ('b2: cursor trusted, blocks below it are not there', f'head g{SL[h].gen}, member {names([d])}')
        if any('foreign' in t[1].values() and 'separate' not in t[1].values() and SL[t[0]].gen > SL[h].gen for t in candidates(state, pres)):
            yield ('n: note, head chosen although a newer candidate has "newer elsewhere"', f'head g{SL[h].gen}')
    elif res[0] in ('newer-missing', 'split'):
        for e in pres:
            x = newest(state[0][e])
            if x is None or SL[x].rec[e] is None or SL[x].rec[e].st != 'C' or not SL[x].rec[e].full or not complete(e, SL[x]): continue
            if all(newest(state[0][d]) is None or ANC[SL[newest(state[0][d])].content] <= ANC[SL[x].content] for d in pres):
                yield ('m: message, but one complete member has every commit that is here' if res[0] == 'newer-missing'
                       else 'c: split, but one complete member has every commit that is here', f'{names([e])} (g{SL[x].gen})'); return
    else:
        for e in pres:
            x = newest(state[0][e])
            if x is not None and SL[x].rec[e] and SL[x].rec[e].st == 'C' and SL[x].rec[e].full and complete(e, SL[x]):
                yield ('d: does not open although a complete member is here', names([e])); return

def run(n, m, sessions, opsper, maxstates):
    r0 = tuple(CUR if i < m else None for i in range(n))
    SL.append(Slot(1, None, 0, r0, 0, 0, 0, ())); SL.append(Slot(2, 0, 0, r0, 0, 0, 0, ()))
    dev = (((1, 0), (2, 1)), frozenset([(0, 0), (0, 1)])); empty = ((), frozenset())
    level = {((tuple(dev if i < m else empty for i in range(n)), frozenset([0])), 0): []}
    seen = set(level); found = {}; count = Counter(); opened = 0; parts = 0
    def note(k, kind, hist, why):
        count[(k, kind)] += 1
        if kind not in found: found[kind] = (k, hist + [why])
    for k in range(sessions + 1):
        nxt = {}
        for (st, lost), hist in level.items():
            def go(s2, lg2, lo):
                if (s2, lo) not in seen: seen.add((s2, lo)); nxt[(s2, lo)] = hist + [lg2]
            if LOSE and not lost and k < sessions:
                for d in range(n):
                    ring = sorted(st[0][d][0], key=lambda p: SL[p[1]].gen)
                    for j in range(2, len(ring)):
                        keep = tuple(sorted(ring[:-j])); top = ring[-j - 1][1]
                        go(setdev(st, d, ring=keep, blocks=frozenset(b for b in st[0][d][1] if b[0] in ANC[SL[top].content])),
                           f'{names([d])} loses its newest {j} slots and what came with them', 1)
            for size in range(1, n + 1):
                for pr in itertools.combinations(range(n), size):
                    pres = frozenset(pr); res = opening(st, pres); opened += 1
                    if all(newest(st[0][d]) is None for d in pres): continue
                    for kind, why in check(st, pres, res): note(k, kind, hist, f'open {names(pr)} -> {res[0]}: {why}')
                    if k == sessions: continue
                    starts = []
                    if res[0] == 'head': starts.append((res[1], res[2], None, st))
                    elif PART and res[0] in ('split', 'newer-missing'):
                        good = candidates(st, pres); done = set()
                        for d in pres:
                            c = [t for t in good if t[1][d] == 'current']
                            if not c: continue
                            h, ro = max(c, key=lambda t: SL[t[0]].gen)
                            if h in done: continue
                            done.add(h); anc = ANC[SL[h].content]; told = frozenset()
                            for e, v in ro.items():
                                x = newest(st[0][e])
                                if x is None: continue
                                o = (st[1] & ANC[SL[x].content]) - anc
                                if v in ('separate', 'foreign'): told |= o
                                elif o and not o <= frozenset().union(*[ANC[SL[newest(st[0][f])].content] for f, w in ro.items() if w in ('separate', 'foreign')]):
                                    note(k, 'a2: -o part drops a reported commit of a device it did not list', hist, f'open {names(pr)} part={names([d])}: {names([e])} is {v}')
                            starts.append((h, ro, d, (st[0], st[1] - told))); parts += 1
                    for h, ro, part, st0 in starts:
                        H = SL[h]; cur = frozenset(d for d, v in ro.items() if v == 'current')
                        reb = frozenset(d for d, v in ro.items() if 'redo' not in OPT and v == 'behind' and H.rec[d].st == 'B' and H.rec[d].cs is not None and H.rec[d].cs == newest(st0[0][d]))
                        lg = [f'open {names(pr)}' + (f' -o part={names([part])}' if part is not None else '') + f' (head g{H.gen}, current {names(cur)})']
                        rest = []
                        miss = [d for d in sorted(cur) if newest(st0[0][d]) != h]
                        for sub in subsets(miss): rest.append((land(st0, h, sub), lg + ['cut while the head is written again']))
                        st1 = land(st0, h, miss); rest.append((st1, lg))
                        front = [Sess(st1, h, cur, reb, pres, False, lg, ro if part is not None else None)]
                        QUEST.clear()
                        for _ in range(opsper):
                            nf = {}
                            for se in front:
                                for t in ops(se, rest):
                                    if t.key() not in nf: nf[t.key()] = t; rest.append((t.st, t.log))
                            front = list(nf.values())
                        for q, h0 in QUEST:
                            r2 = opening(q.st, pres)
                            if r2[0] != 'head': note(k, 'q: the question comes again after -o part', hist, ' | '.join(q.log) + f' -> {r2[0]}')
                            elif not ANC[SL[h0].content] <= ANC[SL[r2[1]].content]:
                                note(k, 'q2: after -o part another line is taken', hist, ' | '.join(q.log) + f' -> head g{SL[r2[1]].gen}')
                        for s2, lg2 in rest: go(s2, ' | '.join(lg2), lost)
                    if len(seen) > maxstates: break
        print(f'  sessions {k}: {len(level)} rest states, {opened} opens, {parts} with -o part', flush=True)
        if len(seen) > maxstates: print('  state limit reached: the last level is not complete'); sessions = min(sessions, k + 1)
        level = nxt
        if not level or k == sessions: break
    return found, count

if __name__ == '__main__':
    p = argparse.ArgumentParser()
    p.add_argument('-n', type=int, default=2); p.add_argument('-m', type=int, default=0)
    p.add_argument('-s', type=int, default=3); p.add_argument('-o', type=int, default=1)
    p.add_argument('--max', type=int, default=400000)
    for f in ('rebuild', 'add', 'replace', 'remove', 'part', 'lose', 'nofail'): p.add_argument('--' + f, action='store_true')
    p.add_argument('opt', nargs='*'); a = p.parse_args()
    REBUILD, ADD, REPL, REMOVE, PART, LOSE, FAIL = a.rebuild, a.add, a.replace, a.remove, a.part, a.lose, not a.nofail
    OPT = set(a.opt)
    print(' '.join(sys.argv[1:]))
    f, c = run(a.n, a.m or a.n, a.s, a.o, a.max)
    for (k, kind), v in sorted(c.items()): print(f'  after {k} sessions: {v:7d} x {kind}')
    for kind, (k, h) in sorted(f.items()):
        print(f'\n== {kind}')
        for i, l in enumerate(h): print(f'   {i+1}. {l}')
