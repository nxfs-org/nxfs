#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade

"""POOLS 3 + 8, RAID-Z, one row. A row is written while up to p members are away; some data columns are freed (no checksum any more, the parity
still counts them); the members come back and are rebuilt ONE AFTER THE OTHER. Then every set of up to p members is lost: is each live column still there?
A column without checksum is computed "from the other columns and the parity".
  any      every block that can be read goes into the calculation (nothing in the text forbids it)
  current  only blocks proved by a checksum, or on a member that is current / already rebuilt for this row"""
import itertools,sys
def mul(a,b):
    r=0
    while b:
        if b&1: r^=a
        a=(a<<1)^(0x11d if a&0x80 else 0); b>>=1
    return r
def enc(cols,p):
    P=Q=0
    for c,v in enumerate(cols): P^=v; Q^=mul(1<<c,v)
    return [P,Q][:p]+list(cols)
def solve(known,w,p):
    """known: position->value. all rows consistent with it (brute force over unknown data columns, at most p unknown)"""
    unk=[k for k in range(p,w) if k not in known]; out=[]
    if len(unk)>sum(1 for k in range(p) if k in known): return None
    for vals in itertools.product(range(256),repeat=len(unk)) if len(unk)<2 else solve2(known,w,p,unk):
        c=[known.get(k,0) for k in range(p,w)]
        for k,v in zip(unk,vals): c[k-p]=v
        e=enc(c,p)
        if all(e[k]==known[k] for k in range(p) if k in known): out.append(e)
        if len(out)==1 : return out[0]
    return None
INV=[0]*256
for a in range(1,256):
    for b in range(1,256):
        if mul(a,b)==1: INV[a]=b
def solve2(known,w,p,unk):
    a,b=unk[0]-p,unk[1]-p; P=known[0]; Q=known[1]
    for k in range(p,w):
        if k in known: P^=known[k]; Q^=mul(1<<(k-p),known[k])
    y=mul(Q^mul(1<<a,P),INV[(1<<a)^(1<<b)]); yield (P^y,y)
def run(w,p,mode):
    bad=tot=0; ex=None
    data=[17*(i+3)&255 for i in range(w-p)]; true=enc(data,p)
    for m in range(0,p+1):
      for away in itertools.combinations(range(w),m):
        for freed in itertools.chain.from_iterable(itertools.combinations(range(p,w),n) for n in range(w-p)):
          for order in itertools.permutations(away):
            disk=[201+k if k in away else true[k] for k in range(w)]            # what was there before
            live=[k for k in range(p,w) if k not in freed]; done=set(range(w))-set(away)
            for t in order:
                if t in live or t<p or True:
                    use={}
                    for k in range(w):
                        if k==t: continue
                        if k in live:
                            if disk[k]==true[k]: use[k]=disk[k]               # proved by the checksum
                        elif k in done or mode=='any': use[k]=disk[k]
                    cand=None
                    # try the natural way: all columns and P; then with Q; then every subset; a live target or a live column that comes out is proved
                    keys=sorted(use)
                    for n in range(len(keys),w-p-1,-1):
                        for sub in itertools.combinations(keys,n):
                            for par in ([0],[1],[0,1]) if p==2 else ([0],):
                                kn={k:use[k] for k in sub if k>=p or k in par}
                                r=solve(kn,w,p)
                                if r and all(r[k]==true[k] for k in live): cand=r; break
                            if cand: break
                        if cand: break
                    disk[t]=cand[t] if cand else 0
                done.add(t)
            for n in range(1,p+1):
                for lost in itertools.combinations(range(w),n):
                    tot+=1; ok=True
                    kn={k:disk[k] for k in range(w) if k not in lost}; good=False
                    for drop in itertools.chain([()],[(k,) for k in range(p)]):
                        r=solve({k:v for k,v in kn.items() if k not in drop},w,p)
                        if r and all(r[k]==true[k] for k in live): good=True; break
                    if not good:
                        bad+=1
                        if ex is None: ex=(away,freed,order,lost)
    print(f'w={w} p={p} {mode}: {tot} cases, {bad} lose a live column',ex and 'first: away %s, freed %s, rebuilt in order %s, then lost %s (position 0 = P, 1 = Q)'%ex or '')
for w,p in ((3,1),(4,1),(4,2),(5,2)):
    for m in('any','current'): run(w,p,m)
