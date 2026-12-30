#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade

"""Random model of docs/v1/POOLS.md at 7a6b507: chunks on some members only (single, mirror 2/3), MIGRATE, two rings per member with places
that take no write, retry slots (4.3), several members failing in one commit, wrapped rings, rebuild, -o part. No RAID-Z, no GONE.
switches (text = none):
  cskeep    every retry slot keeps cursor_slot until the member has one of them in both rings (text: "the one commit that makes it current")
  step3     the slot goes to the joining member (step 3) also if step 2 has already found a place that takes no write
  nomigreset  no reset of the MIGRATE cursor (to see that the check sees it)
  fencefirst  if the head needs a retry slot, the retry is the fence
  noline / nogup : take a rule away (these two only raise the number of questions, F)
"""
import sys, random, argparse
from collections import Counter
class Cut(Exception): pass
class Stop(Exception): pass
class S:            # slot
    __slots__='gen parent trees rec con chunks migr id'.split()
class Dev:
    def __init__(s): s.r=[{},{}]; s.b={}; s.bad=set(); s.unread=set()
    def newest(s):
        l=[x for r in (0,1) for p,x in s.r[r].items() if (r,p) not in s.unread]
        return max(l,key=lambda x:x.gen) if l else None
    def ring(s): return [x for r in (0,1) for p,x in s.r[r].items() if (r,p) not in s.unread]
    def absent(s): return any((0,p) in s.unread and (1,p) in s.unread for p in range(16))
def R(st,base=None,cur=0,cs=None,gup=None):
    d=dict(st=st,base=None,bp=None,bt=None,bpt=None,cur=cur,cs=cs,gup=gup)
    if base is not None: d.update(base=base,bp=base.parent,bt=base.trees,bpt=base.parent.trees if base.parent else None)
    return d
OPT=set(); BL=3
class World:
    def __init__(w,rnd,n,nch,badp,failp):
        w.rnd=rnd; w.n=n; w.badp=badp; w.failp=failp; w.dev=[Dev() for _ in range(n)]; w.tok=0; w.nextplace=0
        w.reported={0}; w.anc={0:frozenset([0])}; w.given=set(); w.log=[]; w.nid=0; w.lied=False
        s=w.mk(None,1,[R('C') for _ in range(n)],{},{},None,True)
        for c in range(nch):
            k=rnd.choice([1,2,2,2,3][:5]) if n>2 else 2
            s.chunks[c]=[(d,w.place()) for d in rnd.sample(range(n),min(k,n))]
        w.anc[s.trees]=frozenset([s.trees]); w.reported={s.trees}
        for d in w.dev: d.r[0][1]=d.r[1][1]=s
    def place(w): w.nextplace+=1; return w.nextplace
    def mk(w,parent,gen,rec,con,chunks,migr,newtrees):
        s=S(); w.nid+=1; s.id=w.nid; s.gen=gen; s.parent=parent; s.rec=rec; s.con=con; s.chunks=chunks; s.migr=migr
        if newtrees: s.trees=s.id; w.anc[s.trees]=(w.anc[parent.trees] if parent else frozenset())|{s.trees}
        else: s.trees=parent.trees
        return s
    # ---- opening
    def in_line(w,H,X,pres):
        if 'noline' in OPT: return False
        return any(w.cur2(H,e) and any(q.trees==X.trees for q in w.dev[e].ring()) for e in pres)
    def cur2(w,H,e):
        x=w.dev[e].newest(); r=H.rec[e]
        return r['st']=='C' and x is not None and (x is H or x is H.parent or x is r['cs'])
    def plain(w,H,e,pres):
        if e not in pres: return False
        x=w.dev[e].newest(); r=H.rec[e]
        if x is None: return False
        if w.cur2(H,e): return True
        if r['st']=='C': return False
        return x in (r['base'],r['bp']) and x is not None or r['base'] is not None and x.trees in (H.trees,r['bt'],r['bpt']) or x is r['cs']
    def role(w,H,d,pres):
        P=H.parent; r=H.rec[d]; X=w.dev[d].newest()
        if r['st']=='C':
            if X is None: return 'damaged'
            if w.cur2(H,d): return 'current'
            if P and X.gen<P.gen and any(e!=d and w.cur2(H,e) and any(q is X for q in w.dev[e].ring()) for e in pres): return 'damaged'
            if X.trees==H.trees or P and X.trees==P.trees or w.in_line(H,X,pres): return 'behind'
            if X.rec[d]['st']=='B': return 'newer'
            return 'separate'
        if X is None: return 'behind'
        if X in (r['base'],r['bp'],r['gup']): return 'behind'
        if r['base'] is not None and X.trees in (H.trees,r['bt'],r['bpt']): return 'behind'
        if w.in_line(H,X,pres): return 'behind'
        if r['base'] is not None and X.parent is r['base'] and X.rec[d]['st']=='C':
            o=[e for e in range(w.n) if e!=d and X.rec[e]['st']=='C']
            if o: return 'behind' if all(w.plain(H,e,pres) for e in o) else 'newer'
        if X.rec[d]['st']=='B': return 'behind' if X in (H,P,r['cs']) else 'newer'
        return 'separate'
    def readable(w,H,cur): return all(any(d in cur for d,_ in st) for st in H.chunks.values())
    def open(w,pres):
        pres=[d for d in pres if not w.dev[d].absent()]
        X=[w.dev[d].newest() for d in pres]; good=[]
        for H in {x for x in X if x}:
            ro={d:w.role(H,d,pres) for d in pres}
            if w.readable(H,[d for d in pres if ro[d]=='current']): good.append((H,ro))
        rank=lambda t:(t[0].gen,X.count(t[0]),t[0].id)
        if not good: return 'none',None,None,good
        cl=[t for t in good if not {'separate','newer'}&set(t[1].values())]
        if cl: return ('head',)+max(cl,key=rank)+(good,)
        ok=[t for t in good if 'separate' not in t[1].values()]
        if ok: return ('newer',)+max(ok,key=rank)+(good,)
        return 'split',None,None,good
    # ---- commit
    def store(w,d,pl,b,v): w.dev[d].b[(pl,b)]=v
    def behind(w,rec,d,base): rec[d]=dict(R('B',base,0,rec[d]['cs']))
    def putslot(w,d,s):
        """-> number of rings that took it"""
        k=0
        for r in w.rnd.sample((0,1),2):
            p=s.gen%16
            if (r,p) in w.dev[d].bad: continue
            w.dev[d].r[r][p]=s; w.dev[d].unread.discard((r,p)); k+=1
        return k
    def commit(w,se,name,rec=None,writes=None,chunks=None,migr='same',join=None,nofail=False):
        rnd=w.rnd; H=se.h; rec=[dict(r) for r in (rec or H.rec)]
        for i,r in enumerate(rec):
            if r['st']=='C' and i!=join: rec[i]=R('C')
        chunks=chunks or H.chunks; migr=H.migr if migr=='same' else migr
        con=H.con; new=writes is not None or chunks is not H.chunks or migr is not H.migr
        fails=set()
        if not nofail:
            for d in list(se.cur|se.reb):
                if d!=join and rnd.random()<w.failp: fails.add(d)
        when={d:rnd.choice(('data','slot0','slot1')) for d in fails}
        # step 1
        if writes:
            con=dict(con)
            for (c,b),v in writes.items():
                if v is None: con.pop((c,b),None); continue
                con[(c,b)]=v
                tgt=list(H.chunks[c])
                if H.migr and H.migr[0]==c: tgt.append((H.migr[2],H.migr[3]))
                for d,pl in tgt:
                    if d in se.cur|se.reb and when.get(d)!='data': w.store(d,pl,b,v)
            if rnd.random()<.12: w.log.append(name+': cut before any slot'); raise Cut
        def drop(d,base):
            if d in se.cur:
                if not w.readable_wo(chunks,se.cur-{d}): w.log.append(f'{name}: {d} fails and cannot be spared: stop'); raise Stop
                w.behind(rec,d,base); se.cur=se.cur-{d}
            elif d in se.reb: rec[d]=dict(rec[d],cur=0); se.reb=se.reb-{d}
            se.dead=se.dead|{d}; w.log.append(f'{name}: {d} fails')
        for d in fails:
            if when[d]=='data': drop(d,H)
        prev=H; gen=H.gen; cnt=Counter(); csj=join; first=True; joined=False; had=set()
        while True:
            gen+=1; s=w.mk(prev,gen,[dict(r) for r in rec],con,chunks,migr,new and first)
            if not first and join is not None and 'cskeep' not in OPT: s.rec[join]=R('C'); 
            s2=[d for d in se.cur if s.rec[d]['st']=='C' and prev.rec[d]['st']=='C']
            again=False; res={}
            order=rnd.sample(s2,len(s2)); cutat=rnd.randrange(len(order)+1) if rnd.random()<.1 else None
            slotfail=[]
            for i,d in enumerate(order):
                if cutat==i: 
                    if rnd.random()<.5:  # half a pair
                        r=rnd.randrange(2)
                        if (r,gen%16) not in w.dev[d].bad: w.dev[d].r[r][gen%16]=s
                    w.log.append(f'{name}: cut, g{gen} written to {order[:i]}'); raise Cut
                if first and when.get(d) in('slot0','slot1') and d in fails:
                    if when[d]=='slot1': w.putslot(d,s)
                    slotfail.append(d); continue
                k=w.putslot(d,s)
                if k==0: slotfail.append(d)
                elif k==1:
                    again=True; cnt[d]+=1
                    if cnt[d]>=8: slotfail.append(d)
                else: cnt[d]=0
            if cutat==len(order): w.log.append(f'{name}: cut, g{gen} on all of step 2 {order}'); raise Cut
            if join is not None and s.rec[join]['st']=='C' and join not in s2:
                if 'step3' in OPT or not again:
                    k=w.putslot(join,s)
                    if k==0: slotfail.append(join); se.cur=se.cur|{join}
                    else: se.cur=se.cur|{join}; again|=k==1
                else: se.cur=se.cur|{join}
            for d in slotfail: 
                if d in fails: fails.discard(d)
                drop(d,s); again=True
            prev=s; first=False
            if not again: break
            if gen-H.gen>40: w.log.append('no end of retries'); raise Stop
        se.h=s; w.reported|=w.anc[s.trees]-w.given; w.log.append(f'{name}: done g{s.gen}'+(f' after {gen-H.gen} slots' if gen-H.gen>1 else ''))
    def readable_wo(w,chunks,cur): return all(any(d in cur for d,_ in st) for st in chunks.values())
    # ---- session
    def session(w,pres,part=None):
        rnd=w.rnd; v,H,ro,good=w.open(pres); w.log.append(f'open {pres}: {v}'+(f' g{H.gen} {ro}' if H else ''))
        w.check(pres,v,H,ro,good)
        if v=='none': return
        if v!='head':
            if not PART: return
            d=rnd.choice(pres); c=[t for t in good if t[1].get(d)=='current']
            if not c: return
            H,ro=max(c,key=lambda t:t[0].gen); part=d; w.log.append(f'  -o part={d}: head g{H.gen} {ro}')
            told=frozenset()
            for e in ro:
                if ro[e] in('separate','newer'): told|=w.anc[w.dev[e].newest().trees]
            w.given|=told-w.anc[H.trees]; w.reported-=w.given
        class SE: pass
        se=SE(); se.h=H; se.dead=frozenset(); pres=[d for d in pres if not w.dev[d].absent()]
        se.cur=frozenset(d for d in pres if ro[d]=='current')
        cont=frozenset(d for d in pres if ro[d]=='behind' and H.rec[d]['cs'] is not None and H.rec[d]['cs'] is w.dev[d].newest())
        se.reb=frozenset(d for d in cont if H.rec[d]['cur']>0)
        # head on every current member
        for d in rnd.sample(sorted(se.cur),len(se.cur)):
            if rnd.random()<.05: w.log.append('cut while head is written'); return
            k=w.putslot(d,H)
            if k<2: se.retry=True
        rec=[dict(r) for r in H.rec]; curH={d for d in range(w.n) if H.rec[d]['st']=='C'}; rebH={d for d in range(w.n) if H.rec[d]['st']=='B' and H.rec[d]['cur']>0}
        need=getattr(se,'retry',False)
        try:
            fence=not(se.cur==curH and rebH<=se.reb and part is None)
            if need and not(fence and 'fencefirst' in OPT): w.commit(se,'retry of head',nofail=True)
            if fence:
                rec=[dict(r) for r in se.h.rec]
                for d in curH-se.cur:
                    if d in pres and ro[d] in('damaged','behind'): rec[d]=R('B',None,0,None,w.dev[d].newest())
                    else: w.behind(rec,d,H)
                for d in rebH-se.reb: rec[d]=dict(rec[d],cur=0)
                if part is not None and 'nogup' not in OPT:
                    for d in ro:
                        if ro[d] in('separate','newer'): rec[d]=R('B',None,0,None,w.dev[d].newest())
                w.commit(se,'fence',rec)
            for _ in range(rnd.choice((0,1,1,2,3))): w.op(se,pres,cont)
        except (Cut,Stop): return
    def op(w,se,pres,cont):
        rnd=w.rnd; H=se.h; k=rnd.random()
        beh=[d for d in pres if H.rec[d]['st']=='B' and d not in se.dead]
        if beh and k<.45: return w.rebuild(se,rnd.choice(beh),cont)
        if k<MIG and w.n>2: return w.migrate(se)
        if k<.65:
            for _ in range(rnd.randrange(14,20)): w.write(se)
            return
        w.write(se)
    def write(w,se):
        rnd=w.rnd; H=se.h; wr={}
        for _ in range(rnd.choice((1,2))):
            free=[(c,b) for c in H.chunks for b in range(BL) if (c,b) not in H.con and any(d in se.cur for d,_ in H.chunks[c])]
            if free: w.tok+=1; wr[rnd.choice(free)]=w.tok
        used=[x for x in H.con]
        if used and (rnd.random()<.7 or not wr): wr[rnd.choice(used)]=None
        w.commit(se,'commit',writes=wr)
    def src(w,H,c,b,cur):
        v=H.con.get((c,b))
        for d,pl in H.chunks[c]:
            if d in cur and w.dev[d].b.get((pl,b))==v: return v
        return None
    def rebuild(w,se,d,cont):
        H=se.h; dv=w.dev[d]
        if d not in se.reb:
            if not(H.rec[d]['cs'] is not None and H.rec[d]['cs'] is dv.newest()):
                rec=[dict(r) for r in H.rec]; rec[d]=dict(rec[d],cur=0,cs=None); w.commit(se,f'rebuild {d} S',rec); Sx=se.h
                rec=[dict(r) for r in se.h.rec]; rec[d]=dict(rec[d],cs=Sx); w.commit(se,f'rebuild {d} cs',rec)
                if any(True for _ in () ): pass
                x=dv.newest()
                pl=[(r,p) for r in(0,1) for p in list(dv.r[r]) if dv.r[r][p] is not x]
                for q in w.rnd.sample(pl,len(pl)):
                    if q in dv.bad: w.log.append('cannot clear a place'); se.dead|={d}; return
                    dv.r[q[0]].pop(q[1])
                    if w.rnd.random()<.02: raise Cut
                for r in(0,1):
                    for p in list(dv.r[r]):
                        if (r,p) in dv.bad: se.dead|={d}; return
                        dv.r[r].pop(p)
                if w.rnd.random()<.05: raise Cut
                if w.putslot(d,Sx)==0: se.dead|={d}; return
            se.reb=se.reb|{d}
            if w.rnd.random()<.05: w.log.append('cut before MIGRATE reset'); raise Cut
        if se.h.rec[d]['cur']==0 and se.h.migr and se.h.migr[2]==d and 'nomigreset' not in OPT and se.h.migr[4]>0:
            m=se.h.migr; w.commit(se,'migrate cursor back',migr=m[:4]+(0,))
            if d not in se.reb: return
        allb=[(c,b) for c in sorted(se.h.chunks) for b in range(BL)]
        while True:
            cur=se.h.rec[d]['cur']
            if cur>=len(allb): break
            step=w.rnd.choice((1,3,99))
            for c,b in allb[cur:cur+step]:
                for dd,pl in se.h.chunks[c]:
                    if dd==d and (c,b) in se.h.con:
                        v=w.src(se.h,c,b,se.cur)
                        if v is not None: w.store(d,pl,b,v)
            rec=[dict(r) for r in se.h.rec]; rec[d]=dict(rec[d],cur=min(len(allb),cur+step)); w.commit(se,f'rebuild {d} cursor',rec)
            if d not in se.reb: return
            z=w.rnd.random()
            if z<.1: w.log.append('unmount in rebuild'); raise Cut
            if z<.3: w.write(se)
            if z>.85 and w.n>2: w.migrate(se)
            if d not in se.reb: return
        rec=[dict(r) for r in se.h.rec]; rec[d]=R('C',cs=rec[d]['cs']); se.reb=se.reb-{d}
        w.commit(se,f'{d} current',rec,join=d)
    def migrate(w,se):
        rnd=w.rnd; H=se.h
        if H.migr is None:
            c=rnd.choice(sorted(H.chunks)); on={d for d,_ in H.chunks[c]}; to=[d for d in se.cur|se.reb if d not in on]
            if not to: return
            f=rnd.choice(sorted(on)); m=(c,f,rnd.choice(sorted(to)),w.place(),0); w.commit(se,f'migrate c{c} {f}->{m[2]}',migr=m); return
        c,f,to,pl,cur=H.migr
        if to not in se.cur|se.reb: return
        if to in se.reb and H.rec[to]['cur']==0 : return   # section 8 first
        if cur<BL:
            if (c,cur) in H.con:
                v=w.src(H,c,cur,se.cur)
                if v is not None: w.store(to,pl,cur,v)
            w.commit(se,'migrate cursor',migr=(c,f,to,pl,cur+1)); return
        ch=dict(H.chunks); ch[c]=[x for x in ch[c] if x[0]!=f]+[(to,pl)]
        if not w.readable_wo(ch,se.cur): return    # not readable without a member that is being rebuilt
        w.commit(se,f'migrate c{c} done',chunks=ch,migr=None)
    # ---- check
    def check(w,pres,v,H,ro,good):
        pres=[d for d in pres if not w.dev[d].absent()]
        own={d:w.anc[w.dev[d].newest().trees]&w.reported for d in pres if w.dev[d].newest()}
        if v=='head':
            for d in own:
                if not own[d]<=w.anc[H.trees]: w.note('A reported commit lost without a message',f'{d} {ro[d]}')
            for d in pres:
                if ro[d]=='current':
                    for (c,b),t in H.con.items():
                        for dd,pl in H.chunks[c]:
                            if dd==d and w.dev[d].b.get((pl,b))!=t: w.note('B current member lacks a block',f'{d} c{c} b{b}')
                if ro[d]=='damaged' and w.dev[d].newest() is not None: w.note('D healthy member called damaged',f'{d}')
            for (c,b),t in H.con.items():
                if not any(w.dev[d].b.get((pl,b))==t for d,pl in H.chunks[c] if d in pres and ro[d]=='current'): w.note('C block lost, no copy',f'c{c} b{b}')
        elif len(pres)==w.n and not w.split:
            w.note(f'E all members here, never used apart, but: {v}','')
        if v!='head' and len(pres)==w.n:
            for d in own:
                X=w.dev[d].newest()
                if all(own[e]<=w.anc[X.trees] for e in own) and w.good_alone(X,pres): w.note(f'F {v}, but one member has everything that was reported and all blocks are here',f'g{X.gen}'); break
    def good_alone(w,X,pres):
        return all(any(dd in pres and w.dev[dd].b.get((pl,b))==t and X.rec[dd]['st']=='C' for dd,pl in X.chunks[c]) for (c,b),t in X.con.items())
    def note(w,k,why): w.found.append((k,why))
def history(seed,a):
    rnd=random.Random(seed); w=World(rnd,a.n,a.chunks,a.bad,a.fail); w.found=[]; w.split=False
    for i in range(a.n):
        for r in(0,1):
            for p in range(16):
                if rnd.random()<a.bad and (1-r,p) not in w.dev[i].bad: w.dev[i].bad.add((r,p)); w.dev[i].r[r].pop(p,None)
    for k in range(a.s):
        pres=list(range(a.n))
        if rnd.random()<a.away: pres=rnd.sample(pres,rnd.randrange(1,a.n)) if a.n>1 else pres
        w.session(sorted(pres))
        if len(pres)<a.n: w.split=True
        if w.found: break
    return w
if __name__=='__main__':
    p=argparse.ArgumentParser(); p.add_argument('-n',type=int,default=3); p.add_argument('-c','--chunks',type=int,default=3); p.add_argument('-s',type=int,default=6)
    p.add_argument('-r',type=int,default=20000); p.add_argument('--bad',type=float,default=.03); p.add_argument('--fail',type=float,default=.04); p.add_argument('--away',type=float,default=.4)
    p.add_argument('--mig',type=float,default=.6); p.add_argument('--nopart',action='store_true'); p.add_argument('--show',type=int,default=1); p.add_argument('--seed',type=int,default=0); p.add_argument('opt',nargs='*'); a=p.parse_args()
    OPT|=set(a.opt); PART=not a.nopart; MIG=a.mig; c=Counter(); ex={}
    for i in range(a.seed,a.seed+a.r):
        w=history(i,a)
        for k in {k for k,_ in w.found}:
            c[k]+=1
            if k not in ex or len(w.log)<len(ex[k][1]): ex[k]=(i,w.log,[y for x,y in w.found if x==k][0])
    print(' '.join(sys.argv[1:]),'| histories',a.r)
    for k,v in sorted(c.items()): print(f'  {v:6d} {k}')
    for k,(i,l,y) in sorted(ex.items())[:a.show*9]:
        if a.show: print(f'== {k}: {y} (seed {i})'); print('\n'.join('   '+x for x in l))
