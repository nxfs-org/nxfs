// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

// Fourth model of docs/v1/POOLS.md, written from the text at 1117ccef. The rules that were found with it are options (p1 ...); `now` switches on the ones that are in the text. Real blocks (64-bit tokens) on devices, real RAID-Z arithmetic,
// device tree and volume tree nodes and both copies of the bitmaps as blocks in chunks, slots in two rings with bad, torn and unflushed places.
// One history = one list of choices. Random, replay (shrinking) and complete search over the choices use the same code.
#![allow(dead_code)]
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;
type Id = usize; // slot id, 0 = none; a trees_id is the id of the slot that changed the trees
type Dv = usize;
const ROT: u64 = u64::MAX;
const ST: u32 = 64; // logical blocks per group
const RL: usize = 8; // blocks per region of a device
const NR: usize = 10; // regions per device

// ---------------------------------------------------------------- choices
struct Ch { rnd: bool, x: u64, seq: Vec<u32>, out: Vec<(u32, u32, u32)> }
impl Ch {
    fn next(&mut self) -> u64 { self.x ^= self.x << 13; self.x ^= self.x >> 7; self.x ^= self.x << 17; self.x.wrapping_mul(0x2545F4914F6CDD1D) >> 16 }
    fn put(&mut self, n: u32, cost: u32, f: impl Fn(u64) -> u32) -> usize {
        if n <= 1 { return 0; }
        let v = if self.rnd { let r = self.next(); f(r) } else { self.seq.get(self.out.len()).copied().unwrap_or(0).min(n - 1) };
        self.out.push((v, n, cost)); v as usize
    }
    fn pick(&mut self, n: usize) -> usize { self.put(n as u32, 0, |r| (r % n as u64) as u32) }
    fn pickc(&mut self, n: usize) -> usize { self.put(n as u32, 1, |r| (r % n as u64) as u32) }
    fn ch(&mut self, p: f64) -> bool { if p <= 0.0 { return false; } self.put(2, 1, |r| ((r % 1_000_000) < (p * 1e6) as u64) as u32) == 1 }
    fn free(&mut self, p: f64) -> bool { if p <= 0.0 { return false; } self.put(2, 0, |r| ((r % 1_000_000) < (p * 1e6) as u64) as u32) == 1 }
    fn w(&mut self, ws: &[u32]) -> usize { // weighted; weight 0 is never taken, and does not exist for the complete search
        let idx: Vec<usize> = (0..ws.len()).filter(|&i| ws[i] > 0).collect(); if idx.is_empty() { return 0; }
        let t: u32 = ws.iter().sum();
        let k = self.put(idx.len() as u32, 0, |r| { let mut z = (r % t as u64) as u32; for (j, &i) in idx.iter().enumerate() { if z < ws[i] { return j as u32; } z -= ws[i]; } 0 });
        idx[k]
    }
}
// ---------------------------------------------------------------- GF(256), eight bytes at a time
fn dbl(v: u64) -> u64 { ((v & 0x7f7f7f7f7f7f7f7f) << 1) ^ (((v >> 7) & 0x0101010101010101) * 0x1d) }
fn gm(v: u64, c: u8) -> u64 { let (mut r, mut x) = (0, v); for i in 0..8 { if c >> i & 1 == 1 { r ^= x; } x = dbl(x); } r }
fn p2(c: usize) -> u8 { let mut v = 1u64; for _ in 0..c { v = dbl(v); } v as u8 }
fn inv(a: u8) -> u8 { for b in 1..=255u8 { if gm(a as u64, b) as u8 == 1 { return b; } } 0 }
fn enc(cols: &[u64], p: usize) -> Vec<u64> { let (mut a, mut b) = (0, 0); for (c, &v) in cols.iter().enumerate() { a ^= v; b ^= gm(v, p2(c)); } let mut r = vec![a, b]; r.truncate(p); r.extend(cols); r }
fn solve(k: &[Option<u64>], p: usize) -> Option<Vec<u64>> { // positions: parities, then columns
    let d = k.len() - p; let miss: Vec<usize> = (0..d).filter(|&c| k[p + c].is_none()).collect();
    let mut cols: Vec<u64> = (0..d).map(|c| k[p + c].unwrap_or(0)).collect();
    let e = enc(&cols, 2); let pp = k[0]; let qq = if p == 2 { k[1] } else { None };
    match (miss.len(), pp, qq) {
        (0, _, _) => {}
        (1, Some(a), _) => cols[miss[0]] = a ^ e[0],
        (1, None, Some(b)) => cols[miss[0]] = gm(b ^ e[1], inv(p2(miss[0]))),
        (2, Some(a), Some(b)) => { let (x, y) = (miss[0], miss[1]); let s = a ^ e[0]; let t = b ^ e[1]; // cx+cy=s, 2^x cx+2^y cy=t
            let vy = gm(t ^ gm(s, p2(x)), inv(p2(x) ^ p2(y))); cols[y] = vy; cols[x] = s ^ vy; }
        _ => return None,
    }
    Some(enc(&cols, p))
}
// ---------------------------------------------------------------- the format
#[derive(Clone, Debug, PartialEq)]
struct Mem { seat: u8, dev: Dv, curr: bool, rem: bool, base: Id, bp: Id, bt: Id, bpt: Id, cur: u32, cs: Id, gup: Id }
#[derive(Clone, Debug)]
struct Gone { dev: Dv, base: Id, bp: Id, bt: Id, bpt: Id, cs: Id, gup: Id, time: u32 }
#[derive(Clone, Debug, PartialEq)]
struct Chunk { start: u32, kind: u8, p: usize, z: bool, rows: u32, st: Vec<(u8, usize)> } // kind 0 system, 1 metadata and data, 2 metadata, 3 data
impl Chunk { fn d(&self) -> u32 { if self.z { (self.st.len() - self.p) as u32 } else { 1 } } fn base(&self) -> u32 { self.start * ST } fn len(&self) -> u32 { self.rows * self.d() } }
#[derive(Clone, Debug)]
struct Migr { start: u32, from: u8, to: u8, reg: usize, cur: u32 }
#[derive(Clone, Debug, Default)]
struct DT { chunks: Vec<Chunk>, migr: Vec<Migr>, gone: Vec<Gone> }
#[derive(Clone, Debug)]
struct Bm { start: u32, a: u32, b: u32, which: bool, tok: u64 }
#[derive(Clone, Debug, Default)]
struct VT { con: BTreeMap<u32, (u64, bool)>, bm: Vec<Bm>, m: (u32, u64) }
#[derive(Clone)]
struct Slot { gen: u32, parent: Id, trees: Id, rec: Vec<Mem>, sys: Vec<Chunk>, v: (u32, u64), dt: Rc<DT>, vt: Rc<VT>, clean: bool }
#[derive(Clone)]
struct Dev { label: bool, ring: [Vec<Id>; 2], bad: [Vec<bool>; 2], unr: [Vec<bool>; 2], vol: Vec<(usize, usize, Id)>, b: Vec<u64>, member: bool }
#[derive(Clone, Copy, PartialEq, Debug)]
enum Ro { Current, Damaged, Behind, Newer, Separate, Ignored }
#[derive(Clone, Copy, PartialEq, Debug)]
enum End { Cut, Stop }
enum Tried { Done, Failed, NoRoom }
#[derive(Clone)]
struct Se { lost: bool, pend: bool, save: Vec<(Dv, u32)>, h: Id, cur: u32, reb: u32, dead: u32, pres: u32, deg: bool }
fn has(m: u32, d: Dv) -> bool { m >> d & 1 == 1 }

macro_rules! flags { ($($n:ident $s:expr),*) => { #[allow(non_camel_case_types)] #[repr(u32)] #[derive(Clone,Copy)] enum F { $($n),* } const NAMES: &[&str] = &[$($s),*]; } }
flags!(
    // rules taken away, to see that the program finds the fault
    NoLine "noline", NoGup "nogup", NoTrees "notrees", ExtraLoose "extraloose", NoExtra "noextra", NoFence "nofence", NoHead "nohead", NoCsKeep "nocskeep", Step3Skip "step3skip",
    Step3Early "step3early", RetryBefore "retrybefore", NoGone "nogone", GoneNoBase "gonenobase", NoMigReset "nomigreset", AnyCalc "anycalc", No17 "no17", CurAny "curany",
    NoExc7 "noexc7", NoStop "nostop", ClearOrder "clearorder", NoCs "nocs", OneRing "onering", NoTot "notot", GoneNoCs "gonenocs",
    // proposals
    MigFin "migfin", CkFree "ckfree", GupTrees "guptrees", DurFence "durfence", P1 "p1", P2 "p2", P3 "p3", P4 "p4", P5 "p5", P6 "p6", P7 "p7", P8 "p8", P9 "p9", P6Simple "p6s", CleanFlush "cleanflush"
);
#[derive(Clone)]
struct Cfg { n: usize, prof: u8, spare: usize, s: usize, ops: usize, rs: usize, rowlim: u32, totlim: u32, gl: usize, cut: f64, fail: f64, bad: usize, unr: f64, rot: f64, wipecut: f64, deg: usize, part: bool,
    pmode: u8, w: [u32; 9], extra: bool, sysset: u8, f: u64, exh: bool, vol: bool }
impl Cfg { fn on(&self, f: F) -> bool { self.f >> (f as u32) & 1 == 1 } }

struct W { c: Ch, g: Cfg, dev: Vec<Dev>, s: Vec<Slot>, rep: Vec<bool>, may: Vec<bool>, tok: u64, log: Vec<String>, found: Vec<(&'static str, String)>, time: u32, seat: u8, spare: usize,
    apart: bool, evicted: Vec<Dv>, rotted: bool, stat: BTreeMap<&'static str, u64>, nolog: bool, lost: bool, salt: u64, mh: Vec<u64>, pruned: bool, destroyed: Vec<Dv>, told: Vec<(Dv, Id, Id, bool, Id)>, expl: Vec<(Dv, Id, Id, bool, Id)> }

macro_rules! lg { ($w:expr, $($a:tt)*) => { if !$w.nolog { let z = format!($($a)*); $w.log.push(z); } } }

impl W {
    fn st(&mut self, k: &'static str) { *self.stat.entry(k).or_insert(0) += 1; }
    fn t(&mut self) -> u64 { self.tok += 1; let mut z = (self.tok ^ self.salt).wrapping_mul(0x9E3779B97F4A7C15); z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9); z ^ (z >> 27) }
    fn newdev(&mut self) -> Dv {
        let rs = self.g.rs; let mut b = vec![0; RL * NR]; for x in b.iter_mut() { *x = self.t(); }
        self.dev.push(Dev { label: true, ring: [vec![0; rs], vec![0; rs]], bad: [vec![false; rs], vec![false; rs]], unr: [vec![false; rs], vec![false; rs]], vol: vec![], b, member: false }); self.dev.len() - 1
    }
    fn newest(&self, d: Dv) -> Id { let v = &self.dev[d]; let mut x = 0; for r in 0..2 { for p in 0..self.g.rs { let q = v.ring[r][p]; if q != 0 && !v.unr[r][p] && (x == 0 || self.s[q].gen > self.s[x].gen) { x = q; } } } x }
    fn ringhas(&self, d: Dv, f: impl Fn(Id) -> bool) -> bool { let v = &self.dev[d]; (0..2).any(|r| (0..self.g.rs).any(|p| v.ring[r][p] != 0 && !v.unr[r][p] && f(v.ring[r][p]))) }
    fn absent(&self, d: Dv) -> bool { (0..self.g.rs).any(|p| self.dev[d].unr[0][p] && self.dev[d].unr[1][p]) }
    fn dv(&self, rec: &[Mem], seat: u8) -> Option<Dv> { rec.iter().find(|m| m.seat == seat).map(|m| m.dev) }
    // ------------------------------------------------------------ section 5
    fn cur2(&self, h: Id, e: Dv) -> bool { let x = self.newest(e); let hs = &self.s[h]; if x == 0 { return false; } match hs.rec.iter().find(|m| m.dev == e) { Some(r) => r.curr && (x == h || x == hs.parent || (r.cs != 0 && x == r.cs) || self.g.on(F::P7) && self.s[x].trees == hs.trees && self.s[x].gen < hs.gen && self.beyond(x, h) == 0 && self.s[x].rec.iter().any(|m| m.dev == e && m.curr)), None => false } }
    fn inline(&self, h: Id, x: Id, pres: u32) -> bool { if self.g.on(F::NoLine) { return false; } let t = self.s[x].trees; if self.g.on(F::P1) { let hs = &self.s[h]; let ok = |b: Id, bt: Id, bp: Id| b != 0 && (t == bt || bp != 0 && t == bp); if hs.rec.iter().any(|m| ok(m.base, m.bt, m.bpt)) || hs.dt.gone.iter().any(|m| ok(m.base, m.bt, m.bpt)) { return true; } }
        (0..self.dev.len()).any(|e| has(pres, e) && self.cur2(h, e) && self.ringhas(e, |q| self.s[q].trees == t)) }
    fn as_rec(&self, h: Id, e: Dv) -> Option<Mem> {
        let hs = &self.s[h]; if let Some(r) = hs.rec.iter().find(|m| m.dev == e) { return Some(r.clone()); }
        hs.dt.gone.iter().find(|g| g.dev == e).map(|g| Mem { seat: 255, dev: e, curr: false, rem: false, base: g.base, bp: g.bp, bt: g.bt, bpt: g.bpt, cur: 0, cs: g.cs, gup: g.gup })
    }
    fn istrees(&self, h: Id, r: &Mem, x: Id) -> bool { let t = self.s[x].trees; !self.g.on(F::NoTrees) && r.base != 0 && (t == self.s[h].trees || t == r.bt || (r.bpt != 0 && t == r.bpt)) }
    fn isgup(&self, h: Id, r: &Mem, x: Id) -> bool { let f = |g: Id| g != 0 && (x == g || self.g.on(F::GupTrees) && self.s[x].trees == self.s[g].trees); f(r.gup) || self.g.on(F::P3) && (self.s[h].rec.iter().any(|m| f(m.gup)) || self.s[h].dt.gone.iter().any(|m| f(m.gup))) }
    fn plain(&self, h: Id, e: Dv, pres: u32) -> bool { // "explained as current, or as behind by the base, the trees_id or the cursor_slot of its own record"
        if !has(pres, e) { return false; } let x = self.newest(e); if x == 0 { return false; }
        let r = match self.as_rec(h, e) { Some(r) => r, None => return false };
        if r.curr { return self.cur2(h, e); }
        (r.base != 0 && x == r.base) || (r.bp != 0 && x == r.bp) || self.istrees(h, &r, x) || (r.cs != 0 && x == r.cs)
    }
    fn role(&self, h: Id, d: Dv, pres: u32, tree: bool) -> Ro {
        let hs = &self.s[h]; let x = self.newest(d); let p = hs.parent; let named = hs.rec.iter().any(|m| m.dev == d);
        let xsays = |q: Id| self.s[q].rec.iter().find(|m| m.dev == d).map(|m| m.curr);
        if !named {
            if x == 0 || xsays(x).is_none() { return Ro::Ignored; }
            if !tree { return Ro::Ignored; }
        }
        let r = match self.as_rec(h, d) { Some(r) => r, None => return if self.inline(h, x, pres) && self.g.on(F::P1) { Ro::Ignored } else if xsays(x) == Some(false) { Ro::Newer } else { Ro::Separate } };
        if r.curr {
            if x == 0 { return Ro::Damaged; }
            if self.cur2(h, d) { return Ro::Current; }
            if p != 0 && self.s[x].gen < self.s[p].gen && (0..self.dev.len()).any(|e| e != d && has(pres, e) && self.cur2(h, e) && self.ringhas(e, |q| q == x)) { return Ro::Damaged; }
            if self.s[x].trees == hs.trees || (p != 0 && self.s[x].trees == self.s[p].trees) || self.inline(h, x, pres) { return Ro::Behind; }
            if xsays(x) == Some(false) { return Ro::Newer; }
            return Ro::Separate;
        }
        let ok = if named { Ro::Behind } else { Ro::Ignored };
        if x == 0 { return ok; }
        if (r.base != 0 && x == r.base) || (r.bp != 0 && x == r.bp) || self.isgup(h, &r, x) { return ok; }
        if self.istrees(h, &r, x) || self.inline(h, x, pres) { return ok; }
        if !self.g.on(F::NoExtra) && r.base != 0 && self.s[x].parent == r.base && xsays(x) == Some(true) {
            let o: Vec<Dv> = self.s[x].rec.iter().filter(|m| m.curr && m.dev != d).map(|m| m.dev).collect();
            if !o.is_empty() { return if self.g.on(F::ExtraLoose) || o.iter().all(|&e| self.plain(h, e, pres)) || self.g.on(F::P5) && o.iter().any(|&e| self.plain(h, e, pres)) && o.iter().all(|&e| self.plain(h, e, pres) || has(pres, e) && self.newest(e) == x) { ok } else { Ro::Newer }; }
        }
        if xsays(x) == Some(false) { return if x == h || x == p || (r.cs != 0 && x == r.cs) { ok } else { Ro::Newer }; }
        if r.base == 0 && xsays(x).is_none() { return ok; }
        Ro::Separate
    }
    fn onlyline(&self, h: Id, d: Dv, pres: u32) -> bool { let x = self.newest(d); if x == 0 || !has(pres, d) { return false; } let r = match self.as_rec(h, d) { Some(r) => r, None => return self.role(h, d, pres, true) == Ro::Ignored && self.s[x].rec.iter().any(|m| m.dev == d) };
        !r.curr && !((r.base != 0 && x == r.base) || (r.bp != 0 && x == r.bp) || self.isgup(h, &r, x) || (r.base != 0 && (self.s[x].trees == r.bt || r.bpt != 0 && self.s[x].trees == r.bpt)) || (r.cs != 0 && x == r.cs)) && matches!(self.role(h, d, pres, true), Ro::Behind | Ro::Ignored) }
    fn enough(&self, c: &Chunk, rec: &[Mem], cur: u32) -> bool { let k = c.st.iter().filter(|s| self.dv(rec, s.0).map_or(false, |d| has(cur, d))).count(); if c.z { k + c.p >= c.st.len() } else { k >= 1 } }
    fn readable(&self, chunks: &[Chunk], rec: &[Mem], cur: u32) -> bool { chunks.iter().all(|c| self.enough(c, rec, cur)) }
    /// a node of a mirrored chunk: any copy with the right CRC on a member that is here
    fn node(&self, chunks: &[Chunk], rec: &[Mem], here: u32, a: (u32, u64)) -> Option<bool> {
        let c = chunks.iter().find(|c| c.start == a.0 / ST)?; let off = (a.0 % ST) as usize;
        Some(c.st.iter().any(|&(s, r)| self.dv(rec, s).map_or(false, |d| has(here, d) && self.dev[d].b[r * RL + off] == a.1)))
    }
    fn open(&self, pres0: u32) -> (&'static str, Id, Vec<Ro>, Vec<(Id, Vec<Ro>, bool)>, u32) {
        let mut dropped = false;         let nd = self.dev.len(); let mut pres = 0; for d in 0..nd { if has(pres0, d) && self.dev[d].label && !self.absent(d) { pres |= 1 << d; } }
        let xs: Vec<Id> = (0..nd).map(|d| if has(pres, d) { self.newest(d) } else { 0 }).collect();
        let cand: BTreeSet<Id> = xs.iter().copied().filter(|&x| x != 0).collect(); let mut good = vec![];
        for &h in &cand {
            let hs = &self.s[h]; let tree = self.node(&hs.sys, &hs.rec, pres, hs.v) == Some(true);
            let ro: Vec<Ro> = (0..nd).map(|d| if has(pres, d) { self.role(h, d, pres, tree) } else { Ro::Ignored }).collect();
            let mut cur = 0; for d in 0..nd { if has(pres, d) && ro[d] == Ro::Current { cur |= 1 << d; } }
            let ok = if tree { self.readable(&hs.dt.chunks, &hs.rec, cur) } else {
                match hs.sys.iter().find(|c| c.start == hs.v.0 / ST) { Some(c) => self.enough(c, &hs.rec, cur), None => true } };
            if ok { good.push((h, ro, tree)); } else if !ro.iter().any(|r| matches!(r, Ro::Separate)) { dropped = true; }
        }
        let n = |h: Id| xs.iter().filter(|&&x| x == h).count(); let rank = |t: &&(Id, Vec<Ro>, bool)| (self.s[t.0].gen, n(t.0), t.0);
        let bad = |t: &(Id, Vec<Ro>, bool), r: Ro| t.1.iter().any(|&x| x == r);
        if good.is_empty() { return ("none", 0, vec![], good, pres); }
        if let Some(t) = good.iter().filter(|t| !bad(t, Ro::Newer) && !bad(t, Ro::Separate)).max_by_key(rank) { let t = t.clone(); return ("head", t.0, t.1, good, pres); }
        if dropped && self.g.on(F::P2) { return ("missing", 0, vec![], good, pres); }
        if let Some(t) = good.iter().filter(|t| !bad(t, Ro::Separate)).max_by_key(rank) { let t = t.clone(); return ("newer", t.0, t.1, good, pres); }
        ("split", 0, vec![], good, pres)
    }
    // ------------------------------------------------------------ truth
    fn own(&self, x: Id, h: Id) -> Vec<Id> { let (mut a, mut b) = (self.s[x].trees, if h == 0 { 0 } else { self.s[h].trees }); let mut v = vec![]; while a != b { if a > b { v.push(a); a = self.tp(a); } else { b = self.tp(b); } } v }
    fn tp(&self, t: Id) -> Id { if t == 0 { 0 } else { let p = self.s[t].parent; if p == 0 { 0 } else { self.s[p].trees } } }
    fn beyond(&self, x: Id, h: Id) -> usize { let (mut a, mut b, mut n) = (x, h, 0); while a != b { if a > b { n += 1; a = self.s[a].parent; } else { b = self.s[b].parent; } } n }
    fn mark(&mut self, x: Id) { let mut t = self.s[x].trees; while t != 0 { self.may[t] = true; self.rep[t] = true; t = self.tp(t); } }
    /// did the user decide against commit t (a trees_id) in the line of h?
    fn gv(&self, t: Id, h: Id) -> bool { self.told.iter().chain(&self.expl).any(|e| self.beyond(e.2, h) == 0 && self.chain(e.1, t)) }
    fn chain(&self, x: Id, t: Id) -> bool { let mut a = self.s[x].trees; while a > t { a = self.tp(a); } a == t }
    fn maymark(&mut self, x: Id) { let all = self.s[x].rec.iter().filter(|m| m.curr).all(|m| self.ringhas(m.dev, |q| q == x)); if all { let mut t = self.s[x].trees; while t != 0 { self.may[t] = true; t = self.tp(t); } } }
    // ------------------------------------------------------------ blocks
    fn row(&self, c: &Chunk, r: u32, vt: &VT, rec: &[Mem], here: u32, cur: u32, reb: u32, any: bool, skip: Option<usize>) -> Vec<Option<u64>> {
        let w = c.st.len(); (0..w).map(|k| {
            let (seat, reg) = c.st[(r as usize + k) % w]; let m = rec.iter().find(|m| m.seat == seat)?; let d = m.dev; if !has(here, d) { return None; }
            let v = self.dev[d].b[reg * RL + r as usize]; if v == ROT { return None; }
            if k >= c.p { let la = c.base() + r * c.d() + (k - c.p) as u32; if let Some(&(t, true)) = vt.con.get(&la) { return if t == v { Some(v) } else { None }; } }
            if Some(k) == skip { return None; }
            if any || self.g.on(F::AnyCalc) { return Some(v); }
            let past = has(reb, d) && m.cur >= c.base() + (r + 1) * c.d();
            if has(cur, d) || past { Some(v) } else { None }
        }).collect()
    }
    fn live(&self, c: &Chunk, r: u32, vt: &VT) -> (bool, Vec<Option<u64>>) { let mut any = false; let v = (0..c.d()).map(|i| match vt.con.get(&(c.base() + r * c.d() + i)) { Some(&(t, ck)) => { any = true; if ck { Some(t) } else { None } } None => None }).collect(); (any, v) }
    /// what is known of a row by the rule of section 8; with `ckfree` also each column that any combination gives with the right checksum
    fn known(&self, c: &Chunk, r: u32, vt: &VT, rec: &[Mem], here: u32, cur: u32, reb: u32, skip: Option<usize>) -> Vec<Option<u64>> {
        let mut kn = self.row(c, r, vt, rec, here, cur, reb, false, skip); if self.g.on(F::CkFree) { let l = self.live(c, r, vt).1; for (j, t) in l.iter().enumerate() { if let Some(t) = t { if kn[c.p + j].is_none() && self.omni(c, r, c.p + j, *t, vt, rec, here) { kn[c.p + j] = Some(*t); } } } } kn
    }
    fn calc(&self, c: &Chunk, r: u32, k: usize, vt: &VT, rec: &[Mem], here: u32, cur: u32, reb: u32, own: bool) -> Option<u64> {
        let kn = self.known(c, r, vt, rec, here, cur, reb, if own { None } else { Some(k) }); let l = self.live(c, r, vt).1;
        if let Some(v) = kn[k] { return Some(v); }
        let s = solve(&kn, c.p)?; if k >= c.p { if let Some(t) = l[k - c.p] { return if t == s[k] { Some(t) } else { None }; } }
        Some(s[k])
    }
    /// does any combination of what is on the devices here give the token t for position k?
    fn omni(&self, c: &Chunk, r: u32, k: usize, t: u64, vt: &VT, rec: &[Mem], here: u32) -> bool {
        let kn = self.row(c, r, vt, rec, here, 0, 0, true, None); let w = kn.len();
        (0..1u32 << w).any(|m| { let x: Vec<Option<u64>> = (0..w).map(|i| if has(m, i) { kn[i] } else { None }).collect(); x[k] == Some(t) || solve(&x, c.p).map_or(false, |s| s[k] == t) })
    }
    fn copy_ok(&self, chunks: &[Chunk], rec: &[Mem], here: u32, a: u32, t: u64) -> bool { self.node(chunks, rec, here, (a, t)) == Some(true) }
    // ------------------------------------------------------------ devices
    fn putp(&mut self, d: Dv, r: usize, s: Id) -> bool { let p = self.s[s].gen as usize % self.g.rs; if self.dev[d].bad[r][p] { return false; } self.dev[d].ring[r][p] = s; self.dev[d].unr[r][p] = false; true }
    fn merkle(&self, x: &Slot) -> u64 { use std::hash::{Hash, Hasher}; let mut h = std::collections::hash_map::DefaultHasher::new(); let m = |i: Id| if i == 0 || i >= self.mh.len() { 0 } else { self.mh[i] };
        (x.gen, m(x.parent), m(x.trees), x.v, x.vt.m, x.clean).hash(&mut h); for r in &x.rec { (r.seat, r.dev, r.curr, r.rem, m(r.base), r.cur, m(r.cs), m(r.gup)).hash(&mut h); }
        for g in &x.dt.gone { (g.dev, m(g.base), m(g.cs), m(g.gup)).hash(&mut h); } for c in x.dt.chunks.iter().chain(&x.sys) { (c.start, c.kind, &c.st).hash(&mut h); } for q in &x.dt.migr { (q.start, q.from, q.to, q.reg, q.cur).hash(&mut h); }
        x.vt.con.hash(&mut h); for b in &x.vt.bm { (b.start, b.a, b.b, b.which, b.tok).hash(&mut h); } h.finish() }
    fn state(&self) -> u64 { use std::hash::{Hash, Hasher}; let mut h = std::collections::hash_map::DefaultHasher::new(); let m = |i: Id| if i == 0 { 0 } else { self.mh[i] };
        let mut toks: BTreeSet<u64> = BTreeSet::new(); let mut sl: BTreeSet<Id> = BTreeSet::new(); for d in &self.dev { if d.label { for r in 0..2 { for &q in &d.ring[r] { if q != 0 { sl.insert(q); } } for v in &d.vol { if v.2 != 0 { sl.insert(v.2); } } } } }
        for &q in &sl { let x = &self.s[q]; toks.insert(x.v.1); toks.insert(x.vt.m.1); for b in &x.vt.bm { toks.insert(b.tok); } for c in x.vt.con.values() { toks.insert(c.0); } }
        for d in &self.dev { (d.label, d.member).hash(&mut h); if !d.label { continue; } for r in 0..2 { for &q in &d.ring[r] { m(q).hash(&mut h); } d.bad[r].hash(&mut h); d.unr[r].hash(&mut h); } for v in &d.vol { (v.0, v.1, m(v.2)).hash(&mut h); } for &b in &d.b { (if toks.contains(&b) { b } else { 0 }).hash(&mut h); } }
        for &q in &sl { let mut t = self.s[q].trees; while t != 0 { (m(t), self.rep[t], self.may[t], self.told.iter().chain(&self.expl).filter(|e| self.chain(e.1, t)).map(|e| m(e.2)).max()).hash(&mut h); t = self.tp(t); } }
        for e in &self.told { (e.0, m(e.1), m(e.2), e.3, m(e.4)).hash(&mut h); } (self.spare, self.seat, self.apart, self.evicted.len()).hash(&mut h); h.finish() }
    fn flush(&mut self, d: Dv) { self.dev[d].vol.clear(); }
    fn power(&mut self, mask: u32) { for d in 0..self.dev.len() { if has(mask, d) && !self.dev[d].vol.is_empty() { let v = std::mem::take(&mut self.dev[d].vol); for (r, p, old) in v.into_iter().rev() { if self.c.pick(2) == 1 { self.dev[d].ring[r][p] = old; } } } } }
    fn cutslots(&mut self, set: &[Dv], s: Id) {
        let p = self.s[s].gen as usize % self.g.rs; let n = if self.g.exh { if self.g.vol { 3 } else { 2 } } else { 4 };
        for &d in set { for r in 0..2 { if self.dev[d].bad[r][p] { continue; } let old = self.dev[d].ring[r][p]; if old == s { continue; } // the same bytes in the same place cannot be torn
            
            match self.c.pick(n) { 0 => {} 1 => { self.dev[d].ring[r][p] = s; } 2 => { self.dev[d].ring[r][p] = s; self.dev[d].vol.push((r, p, old)); } _ => { self.dev[d].ring[r][p] = 0; } } } }
        let l: Vec<Dv> = set.iter().copied().filter(|&d| self.ringhas(d, |q| q == s)).collect(); lg!(self, "    POWER CUT while slot {} is written to {:?}: visible on {:?}", self.nm(s), set, l);
        self.maymark(s);
    }
    fn nm(&self, s: Id) -> String { if s == 0 { "-".into() } else { let x = &self.s[s]; format!("g{}#{}", x.gen, s) } }
    /// writes a slot to both rings of each member; the number of rings that took it (0 also if the member failed)
    fn phase(&mut self, set: &[Dv], s: Id, early: bool, se: &mut Se) -> Result<Vec<(Dv, u32)>, End> {
        if set.is_empty() { return Ok(vec![]); }
        if self.c.ch(self.g.cut) { self.cutslots(set, s); return Err(End::Cut); }
        let mut out = vec![];
        for &d in set {
            if early && self.c.ch(self.g.fail) { let k = self.c.pick(3); if k > 0 { self.putp(d, 0, s); } if k > 1 { self.putp(d, 1, s); } se.dead |= 1 << d; lg!(self, "    member {} fails while it gets the slot (rings that have it: {})", d, k); out.push((d, 0)); continue; }
            let k = self.putp(d, 0, s) as u32 + self.putp(d, 1, s) as u32; self.flush(d); if k == 0 { se.dead |= 1 << d; } out.push((d, k));
        }
        Ok(out)
    }
    fn slotnew(&mut self, x: Slot) -> Id { let id = self.s.len(); let mut x = x; if x.trees == 0 { x.trees = id; } if self.g.exh { let h = self.merkle(&x); self.mh.push(h); } self.s.push(x); self.rep.push(false); self.may.push(false); id }
    fn behind(&self, r: &mut Mem, base: Id) { let b = &self.s[base]; r.curr = false; r.base = base; r.bp = b.parent; r.bt = b.trees; r.bpt = if b.parent == 0 { 0 } else { self.s[b.parent].trees }; r.cur = 0; r.gup = 0; }
    fn writable(&self, se: &Se, c: &Chunk, rec: &[Mem], devonly: bool) -> bool {
        let all = c.st.iter().all(|s| rec.iter().any(|m| m.seat == s.0 && has(se.cur | se.reb, m.dev) && !m.rem));
        let rem = c.st.iter().any(|s| rec.iter().any(|m| m.seat == s.0 && m.rem)); let rd = self.enough(c, rec, se.cur);
        all || (se.deg && rd && !rem) || (devonly && rd && !self.g.on(F::NoExc7))
    }
    fn used(&self, v: (u32, u64), vt: &VT) -> BTreeSet<u32> { let mut u: BTreeSet<u32> = vt.con.keys().copied().collect(); u.insert(vt.m.0); u.insert(v.0); for b in &vt.bm { u.insert(b.a); u.insert(b.b); } u }
    fn store(&mut self, d: Dv, reg: usize, off: usize, v: u64) { self.dev[d].b[reg * RL + off] = v; }
    /// One commit (section 4). rec: the new member records; dt: the new device tree, if it changes; con: data blocks; rows: RAID-Z rows (chunk, row, columns)
    fn commit0(&mut self, se: &mut Se, name: &str, mut rec: Vec<Mem>, dt: Option<DT>, vt: Option<VT>, rows: Vec<(u32, u32, Vec<u64>)>, join: u32, devonly: bool, clean: bool) -> Result<Tried, End> {
        let h = se.h; let hs = self.s[h].clone();
        if name != "additional slot for the head" { for i in 0..rec.len() { let m = &rec[i]; if m.curr && !has(join, m.dev) && !has(se.cur, m.dev) { let mut z = m.clone(); let cs = z.cs; self.behind(&mut z, h); z.cs = cs; rec[i] = z; } else if !m.curr && m.cur > 0 && !has(se.reb, m.dev) { rec[i].cur = 0; } } }
        if se.pend { self.zero(se, &mut rec); }
        let newtrees = dt.is_some() || vt.is_some(); let mut join = join;
        for m in rec.iter_mut() { if m.curr && !has(join, m.dev) { m.cs = 0; } }
        let mut ndt = hs.dt.clone(); let mut nvt = hs.vt.clone(); let mut v = hs.v; let mut sys = hs.sys.clone(); let mut wr: Vec<(u32, u64)> = vec![];
        if newtrees {
            let mut t = vt.unwrap_or_else(|| (*hs.vt).clone()); let used0 = self.used(hs.v, &hs.vt); let mut used1 = used0.clone(); used1.extend(self.used(hs.v, &t));
            for (&a, &(k, ck)) in &t.con { if ck && hs.vt.con.get(&a) != Some(&(k, ck)) { wr.push((a, k)); } }
            let find = |w: &W, kinds: &[u8], used: &BTreeSet<u32>| -> Vec<u32> { let mut f = vec![]; for c in hs.dt.chunks.iter().filter(|c| kinds.contains(&c.kind) && w.writable(se, c, &rec, devonly)) { for i in 0..c.len() { if !used.contains(&(c.base() + i)) { f.push(c.base() + i); break; } } } f };
            let f = find(self, &[1, 2], &used1); if f.is_empty() { return Ok(Tried::NoRoom); }
            let k = if self.g.exh { 0 } else { self.c.pick(f.len()) }; let tk = self.t(); t.m = (f[k], tk); used1.insert(f[k]); wr.push(t.m);
            if let Some(d) = dt {
                let f = find(self, &[0], &used1); if f.is_empty() { return Ok(Tried::NoRoom); }
                let k = if self.g.exh { 0 } else { self.c.pick(f.len()) }; let tk = self.t(); v = (f[k], tk); wr.push(v);
                sys = d.chunks.iter().filter(|c| c.kind == 0).cloned().collect(); if self.g.on(F::No17) { sys = hs.sys.clone(); } ndt = Rc::new(d);
            }
            let used2 = self.used(v, &t); let ch: BTreeSet<u32> = used0.symmetric_difference(&used2).map(|a| a / ST).collect();
            for i in 0..t.bm.len() { if ch.contains(&t.bm[i].start) { let k = self.t(); let b = &mut t.bm[i]; b.which = !b.which; b.tok = k; wr.push((if b.which { b.b } else { b.a }, k)); } }
            nvt = Rc::new(t);
        }
        // step 1: blocks to all members that are current or being rebuilt
        let mut phys: Vec<(Dv, usize, usize, u64)> = vec![];
        if newtrees {
            let mut ch: Vec<Chunk> = hs.dt.chunks.clone(); for c in &ndt.chunks { if !ch.iter().any(|x| x.start == c.start) { ch.push(c.clone()); } }
            let map = |w: &W, c: &Chunk, i: usize| -> Vec<(Dv, usize)> { let mut l = vec![]; if let Some(d) = w.dv(&rec, c.st[i].0) { l.push((d, c.st[i].1)); } for m in &hs.dt.migr { if m.start == c.start && m.from == c.st[i].0 { if let Some(d) = w.dv(&rec, m.to) { l.push((d, m.reg)); } } } l };
            for &(a, t) in &wr { let c = ch.iter().find(|c| c.start == a / ST).unwrap(); if c.z { continue; } for i in 0..c.st.len() { for (d, r) in map(self, c, i) { phys.push((d, r, (a % ST) as usize, t)); } } }
            for (cs, r, cols) in &rows { let c = ch.iter().find(|c| c.start == *cs).unwrap(); let e = enc(cols, c.p); let w = c.st.len(); for k in 0..w { for (d, g) in map(self, c, (*r as usize + k) % w) { phys.push((d, g, *r as usize, e[k])); } } }
            phys.retain(|x| has(se.cur | se.reb, x.0));
        }
        let mut failed: Vec<Dv> = vec![];
        if newtrees {
            let cut = self.c.ch(self.g.cut * 0.7);
            for d in 0..self.dev.len() { if has(se.cur | se.reb, d) && self.c.ch(self.g.fail) { failed.push(d); } }
            for (d, r, o, t) in phys { if (cut || failed.contains(&d)) && (self.g.exh || self.c.pick(2) == 0) { if !self.g.exh || cut { continue; } } self.store(d, r, o, t); }
            if cut { lg!(self, "  {}: POWER CUT while blocks are written", name); return Err(End::Cut); }
            for d in 0..self.dev.len() { if has(se.cur | se.reb, d) && !failed.contains(&d) { self.flush(d); } }
        }
        for &d in &failed {
            let c2 = se.cur & !(1 << d);
            if has(se.cur, d) && !(self.readable(&ndt.chunks, &rec, c2) && self.readable(&hs.dt.chunks, &rec, c2)) { lg!(self, "  {}: member {} fails, cannot be spared: the transaction fails", name, d); return Ok(Tried::Failed); }
            let m = match rec.iter_mut().find(|m| m.dev == d) { Some(m) => m, None => continue };
            if has(join, d) { let o = hs.rec.iter().find(|m| m.dev == d).cloned(); if let Some(o) = o { *m = o; m.cur = 0; } else { let mut z = m.clone(); self.behind(&mut z, h); *m = z; } join &= !(1 << d); }
            else if has(se.cur, d) { let mut z = m.clone(); let cs = hs.rec.iter().find(|m| m.dev == d).map_or(0, |m| m.cs); self.behind(&mut z, h); z.cs = cs; *m = z; } else { m.cur = 0; }
            if has(se.cur, d) { se.lost = true; } se.cur &= !(1 << d); se.reb &= !(1 << d); se.dead |= 1 << d; lg!(self, "  {}: member {} fails while blocks are written", name, d);
            if se.lost { self.zero(se, &mut rec); }
        }
        // steps 2 - 4
        let (mut prev, mut gen, mut n) = (h, hs.gen, 0u32); let mut row: HashMap<Dv, u32> = HashMap::new(); let mut full: HashMap<Dv, u32> = HashMap::new(); let mut trees = if newtrees { 0 } else { hs.trees }; let mut first = true;
        loop {
            gen += 1; let s = self.slotnew(Slot { gen, parent: prev, trees, rec: rec.clone(), sys: sys.clone(), v, dt: ndt.clone(), vt: nvt.clone(), clean }); trees = self.s[s].trees; prev = s;
            if first { lg!(self, "  {}: slot {} {}", name, self.nm(s), self.recs(&rec)); } else { lg!(self, "    another slot {} {}", self.nm(s), self.recs(&rec)); }
            let s2: Vec<Dv> = rec.iter().filter(|m| m.curr && has(se.cur, m.dev) && !has(join, m.dev)).map(|m| m.dev).collect();
            let s3: Vec<Dv> = rec.iter().filter(|m| m.curr && has(join, m.dev)).map(|m| m.dev).collect(); se.h = s;
            let mut got; if self.g.on(F::Step3Early) { got = self.phase(&s3, s, first, se)?; got.extend(self.phase(&s2, s, first, se)?); } else {
                got = self.phase(&s2, s, first, se)?; if !(self.g.on(F::Step3Skip) && got.iter().any(|g| g.1 < 2) || self.g.on(F::P8) && got.iter().any(|g| g.1 == 0)) { got.extend(self.phase(&s3, s, first, se)?); } }
            self.maymark(s); for &d in &s3 { if got.iter().any(|g| g.0 == d) { se.cur |= 1 << d; se.reb &= !(1 << d); } }
            first = false; let mut all = got.len() == s2.len() + s3.len(); let mut out: Vec<Dv> = vec![];
            for &(d, k) in &got {
                if self.g.on(F::OneRing) && k > 0 { join &= !(1 << d); continue; }
                match k { 0 => out.push(d), 1 => { all = false; let r = row.entry(d).or_insert(0); *r += 1; if *r >= self.g.rowlim { out.push(d); lg!(self, "    member {} took {} slots in a row in one ring only", d, self.g.rowlim); } } _ => { row.insert(d, 0); *full.entry(d).or_insert(0) += 1; join &= !(1 << d); } }
            }
            if self.g.on(F::NoCsKeep) { join = 0; }
            n += 1;
            if out.is_empty() && all { break; }
            if out.is_empty() && n >= self.g.totlim && !self.g.on(F::NoTot) { // fewest completely; of several the one with the highest device_id
                let sp = |d: Dv| { let c2 = se.cur & !(1 << d); self.readable(&ndt.chunks, &rec, c2) && self.readable(&hs.dt.chunks, &rec, c2) }; let m = rec.iter().filter(|m| m.curr).min_by_key(|m| (self.g.on(F::P9) && (!sp(m.dev) || full.get(&m.dev).copied().unwrap_or(0) >= n), full.get(&m.dev).copied().unwrap_or(0), 255 - m.seat)).unwrap().dev; lg!(self, "    no slot on all members after {}: member {} has failed", n, m); self.st("limit of 16 used"); out.push(m); }
            if n > 60 { self.found.push(("N no end", name.into())); return Err(End::Stop); }
            if !out.is_empty() { n = 0; full.clear(); }
            for d in out {
                let c2 = se.cur & !(1 << d);
                if !(self.readable(&ndt.chunks, &rec, c2) && self.readable(&hs.dt.chunks, &rec, c2)) {
                    if self.g.on(F::NoStop) { se.dead &= !(1 << d); se.h = h; lg!(self, "    member {} cannot be spared; (rule taken away) the session goes on", d); return Ok(Tried::Failed); }
                    lg!(self, "    member {} failed and cannot be spared: no more changes until the next mount", d); self.st("stopped, not completed"); self.maymark(s); return Err(End::Stop); }
                let i = rec.iter().position(|m| m.dev == d).unwrap(); let mut z = rec[i].clone(); self.behind(&mut z, s); rec[i] = z; se.cur = c2; se.lost = true; se.dead |= 1 << d; join &= !(1 << d); lg!(self, "    member {} is behind from now on", d);
            }
            if se.lost { self.zero(se, &mut rec); }
            for m in rec.iter_mut() { if m.curr && !has(join, m.dev) { m.cs = 0; } }
        }
        let s = se.h; self.mark(s); Ok(Tried::Done)
    }
    /// proposal: a member stopped being current while another one is being rebuilt: that one gets a new slot S before it gets another block
    fn renew(&mut self, se: &mut Se) -> Result<bool, End> {
        if self.g.on(F::P6Simple) && se.lost { se.reb = 0; se.save.clear(); se.lost = false; return Ok(true); }
        if !self.g.on(F::P6) || !se.lost { se.lost = false; return Ok(true); }
        while se.lost && se.reb != 0 {
            let s = se.h; let mut rec = self.s[s].rec.clone(); se.lost = false; for m in rec.iter_mut() { if has(se.reb, m.dev) { m.gup = self.newest(m.dev); m.cs = s; if let Some(x) = se.save.iter().find(|x| x.0 == m.dev) { m.cur = x.1; } } }
            se.save.clear();
            if !matches!(self.commit0(se, "new cursor_slot, because a member was lost", rec, None, None, vec![], 0, false, false)?, Tried::Done) { se.lost = true; return Ok(false); }
            let l: Vec<Dv> = (0..self.dev.len()).filter(|&d| has(se.reb, d)).collect(); for (d, k) in self.phase(&l, s, true, se)? { if k == 0 { se.reb &= !(1 << d); } }
        }
        se.lost = false; Ok(true)
    }
    fn commit(&mut self, se: &mut Se, name: &str, rec: Vec<Mem>, dt: Option<DT>, vt: Option<VT>, rows: Vec<(u32, u32, Vec<u64>)>, join: u32, devonly: bool, clean: bool) -> Result<Tried, End> {
        if se.lost && !se.pend { self.renew(se)?; return Ok(Tried::Failed); } // a member was lost in a transaction that failed itself
        let r = self.commit0(se, name, rec, dt, vt, rows, join, devonly, clean)?; if matches!(r, Tried::Done) { se.lost |= se.pend; se.pend = false; if se.lost { self.renew(se)?; } } se.pend = false; Ok(r)
    }
    fn zero(&self, se: &mut Se, rec: &mut Vec<Mem>) { if !self.g.on(F::P6) { return; } for m in rec.iter_mut() { if !m.curr && m.cur > 0 { se.save.retain(|x| x.0 != m.dev); se.save.push((m.dev, m.cur)); m.cur = 0; } } }
    fn recs(&self, rec: &[Mem]) -> String { rec.iter().map(|m| { let mut s = format!("{}:{}{}", m.seat, m.dev, if m.curr { "C" } else { "b" }); if m.rem { s += "-removing"; } if m.base != 0 { s += &format!(",base {}", self.nm(m.base)); } if m.cs != 0 { s += &format!(",cs {}", self.nm(m.cs)); } if m.gup != 0 { s += &format!(",given_up {}", self.nm(m.gup)); } if m.cur != 0 { s += &format!(",cursor {}", m.cur); } s }).collect::<Vec<_>>().join(" ") }
    fn slotonly(&mut self, se: &mut Se, name: &str, rec: Vec<Mem>, join: u32) -> Result<bool, End> { Ok(matches!(self.commit(se, name, rec, None, None, vec![], join, false, false)?, Tried::Done)) }
    fn devc(&mut self, se: &mut Se, name: &str, rec: Vec<Mem>, dt: DT) -> Result<bool, End> {
        match self.commit(se, name, rec, Some(dt), None, vec![], 0, true, false)? { Tried::Done => Ok(true), Tried::Failed => Ok(false), Tried::NoRoom => { lg!(self, "  {}: no group that can be written", name); self.st("device tree commit without room"); if self.g.on(F::NoExc7) { self.found.push(("X no group for a device tree commit", name.into())); } Ok(false) } }
    }
    fn addgone(&mut self, dt: &mut DT, g: Gone) { self.time += 1; dt.gone.retain(|x| x.dev != g.dev); dt.gone.push(Gone { time: self.time, ..g }); while dt.gone.len() > self.g.gl { let i = (0..dt.gone.len()).min_by_key(|&i| dt.gone[i].time).unwrap(); let x = dt.gone.remove(i); self.evicted.push(x.dev); self.st("GONE item dropped"); } }
    // ------------------------------------------------------------ session
    fn session(&mut self, pres0: u32, deg: bool) -> Result<bool, End> {
        let nd = self.dev.len(); let (v, mut h, mut ro, good, pres) = self.open(pres0);
        lg!(self, "OPEN devices {:?}{}: {} {}", (0..nd).filter(|&d| has(pres0, d)).collect::<Vec<_>>(), if deg { " -o degraded" } else { "" }, v, if h != 0 { format!("{} {}", self.nm(h), (0..nd).filter(|&d| has(pres, d)).map(|d| format!("{}={:?}(X {})", d, ro[d], self.nm(self.newest(d)))).collect::<Vec<_>>().join(" ")) } else { String::new() });
        self.st(match v { "head" => "opened", "none" => "devices missing", "missing" => "devices missing, -o part possible", "newer" => "asked: newer elsewhere", _ => "asked: used in two parts" });
        self.check(pres, v, h, &ro, &good); if !self.found.is_empty() { return Ok(false); }
        let mut part = false; let mut told: Vec<(Dv, Id)> = vec![];
        if v == "none" { return Ok(false); }
        if v != "head" {
            let can: Vec<Dv> = (0..nd).filter(|&d| has(pres, d) && good.iter().any(|t| t.1[d] == Ro::Current)).collect();
            if !self.g.part || can.is_empty() || !self.g.exh && self.c.free(0.2) { return Ok(false); }
            let k = self.c.pick(can.len()); let d = can[k]; let xs = |q: Id| (0..nd).filter(|&e| has(pres, e) && self.newest(e) == q).count();
            let t = good.iter().filter(|t| t.1[d] == Ro::Current).max_by_key(|t| (self.s[t.0].gen, xs(t.0), t.0)).unwrap().clone(); h = t.0; ro = t.1; part = true; self.st("-o part");
            lg!(self, "  -o part={}: head {} {}", d, self.nm(h), (0..nd).filter(|&d| has(pres, d)).map(|d| format!("{}={:?}", d, ro[d])).collect::<Vec<_>>().join(" "));
            for e in 0..nd { if has(pres, e) && matches!(ro[e], Ro::Newer | Ro::Separate) { told.push((e, self.newest(e))); } }
        }
        let hs = self.s[h].clone();
        if self.node(&hs.sys, &hs.rec, pres, hs.v) != Some(true) || !self.copy_ok(&hs.dt.chunks, &hs.rec, pres, hs.vt.m.0, hs.vt.m.1) { self.st("head damaged, read-only"); lg!(self, "  trees of the head cannot be read: read-only"); return Ok(false); }
        // was the pool used apart? (somebody else has a commit that may have been reported and that this head lacks)
        for e in 0..nd { if self.dev[e].label { let x = self.newest(e); if x != 0 && (self.beyond(x, h) >= 2 || self.own(x, h).iter().any(|&t| self.may[t] && !self.gv(t, h))) { self.apart = true; } } }
        let mut se = Se { lost: false, pend: false, save: vec![], h, cur: 0, reb: 0, dead: 0, pres, deg };
        for m in &hs.rec { if has(pres, m.dev) { if ro[m.dev] == Ro::Current { se.cur |= 1 << m.dev; } else if ro[m.dev] == Ro::Behind && !m.curr && m.cur > 0 && (m.cs != 0 && self.newest(m.dev) == m.cs || self.g.on(F::CurAny)) { se.reb |= 1 << m.dev; } } }
        let ol: Vec<Dv> = if self.g.on(F::P4) { (0..nd).filter(|&d| self.onlyline(h, d, pres)).collect() } else { vec![] }; let xo: Vec<Id> = (0..nd).map(|d| self.newest(d)).collect();
        // the head on every current member
        if self.g.on(F::CleanFlush) { for d in 0..nd { if has(se.cur, d) && !self.dev[d].vol.is_empty() { self.flush(d); } } }
        let (mut retry, mut join) = (false, 0u32);
        if !self.g.on(F::NoHead) {
            let p = hs.gen as usize % self.g.rs; let set: Vec<Dv> = hs.rec.iter().filter(|m| has(se.cur, m.dev) && !(hs.clean && self.dev[m.dev].ring[0][p] == h && self.dev[m.dev].ring[1][p] == h)).map(|m| m.dev).collect();
            let got = self.phase(&set, h, true, &mut se); let got = got?;
            for (d, k) in got { if k == 0 { let c2 = se.cur & !(1 << d); if !self.readable(&hs.dt.chunks, &hs.rec, c2) { lg!(self, "  the head cannot be written to {}, which cannot be spared: read-only", d); return Ok(false); } se.cur = c2; lg!(self, "  the head is not on {}: it failed", d); }
                else if k == 1 && !self.g.on(F::OneRing) { retry = true; if hs.rec.iter().any(|m| m.dev == d && m.cs != 0) { join |= 1 << d; } } }
            if !retry && !self.g.on(F::DurFence) { self.mark(h); }
        }
        let (mut curh, mut rebh) = (0u32, 0u32); for m in &hs.rec { if m.curr { curh |= 1 << m.dev; } else if m.cur > 0 { rebh |= 1 << m.dev; } }
        if retry && self.g.on(F::RetryBefore) { let r = hs.rec.clone(); self.slotonly(&mut se, "additional slot for the head", r, join)?; retry = false; }
        let mut unn: Vec<Dv> = vec![];
        if se.cur != curh || se.reb != rebh || part || retry || ol.iter().any(|&d| hs.rec.iter().any(|m| m.dev == d)) {
            let base = se.h; let mut rec = self.s[se.h].rec.clone(); // (= the head, but for the option "retrybefore")
            for m in rec.iter_mut() { let d = m.dev; let here = has(pres, d); let x = self.newest(d);
                if m.curr && !has(se.cur, d) {
                    se.pend = true; let mut z = m.clone(); if here && matches!(ro[d], Ro::Damaged | Ro::Behind | Ro::Newer | Ro::Separate) { z = Mem { base: 0, bp: 0, bt: 0, bpt: 0, cur: 0, cs: 0, curr: false, gup: x, ..z }; if self.g.on(F::NoGup) { z.gup = 0; } } else { self.behind(&mut z, base); } *m = z;
                } else if !m.curr && ol.contains(&d) { m.gup = x; } else if !m.curr { if m.cur > 0 && !has(se.reb, d) { m.cur = 0; }
                    if part && here && matches!(ro[d], Ro::Newer | Ro::Separate) { *m = Mem { base: 0, bp: 0, bt: 0, bpt: 0, cur: 0, cs: 0, gup: if self.g.on(F::NoGup) { 0 } else { x }, ..m.clone() }; } } }
            if !self.g.on(F::NoFence) { let n0 = self.s.len(); let z = self.slotonly(&mut se, "fence", rec, join); if n0 < self.s.len() { for &(d, x) in &told { let named = self.s[h].rec.iter().any(|m| m.dev == d); self.told.push((d, x, n0, named, n0)); } for &d in &ol { let x = xo[d]; self.expl.push((d, x, n0, true, n0)); } } z?; }
            if part { for d in 0..nd { if has(pres, d) && matches!(ro[d], Ro::Newer | Ro::Separate) && !self.s[h].rec.iter().any(|m| m.dev == d) { unn.push(d); } } }
            if !unn.is_empty() { let mut dt = (*self.s[se.h].dt).clone(); for &d in &unn { let x = self.newest(d); self.addgone(&mut dt, Gone { dev: d, base: 0, bp: 0, bt: 0, bpt: 0, cs: 0, gup: x, time: 0 }); } let r = self.s[se.h].rec.clone(); let z = self.devc(&mut se, "GONE items for -o part", r, dt); if z == Ok(true) { let g = se.h; for e in self.told.iter_mut() { if !e.3 && unn.contains(&e.0) { e.3 = true; e.4 = g; } } } if !z? { return Ok(false); } }
            
        }
        if self.g.on(F::P4) { let v: Vec<Dv> = ol.iter().copied().filter(|&d| !hs.rec.iter().any(|m| m.dev == d)).collect();
            if !v.is_empty() { let mut dt = (*self.s[se.h].dt).clone(); for &d in &v { let x = self.newest(d); let g = match dt.gone.iter().find(|g| g.dev == d) { Some(g) => Gone { gup: x, ..g.clone() }, None => Gone { dev: d, base: 0, bp: 0, bt: 0, bpt: 0, cs: 0, gup: x, time: 0 } }; self.addgone(&mut dt, g); } let r = self.s[se.h].rec.clone(); if !self.devc(&mut se, "GONE items for devices with nothing of their own", r, dt)? { return Ok(false); } } }
        { let h = se.h; self.mark(h); }
        let n = if self.g.exh { self.g.ops } else { self.c.pick(self.g.ops + 1) };
        for _ in 0..n { if !self.op(&mut se)? { break; } if !self.found.is_empty() { return Ok(true); } }
        if !self.g.exh && self.c.free(0.5) { let r = self.s[se.h].rec.clone(); self.commit(&mut se, "clean unmount", r, None, None, vec![], 0, false, true)?; } else { lg!(self, "  end of the session without unmount"); }
        Ok(true)
    }
    fn h(&self, se: &Se) -> &Slot { &self.s[se.h] }
    fn op(&mut self, se: &mut Se) -> Result<bool, End> {
        let hs = self.s[se.h].clone(); let beh: Vec<Dv> = hs.rec.iter().filter(|m| !m.curr && has(se.pres, m.dev) && !has(se.dead, m.dev)).map(|m| m.dev).collect();
        let mut w = self.g.w; if beh.is_empty() { w[2] = 0; } if self.spare == 0 { w[3] = 0; w[4] = 0; } if hs.rec.iter().any(|m| m.rem) { w[5] *= 6; } if !hs.dt.migr.is_empty() { w[6] *= 4; }
        match self.c.w(&w) {
            0 => { self.write(se)?; }
            1 => { let n = self.g.rs + 1; for _ in 0..n { if !self.write(se)? { break; } } }
            2 => { let k = self.c.pick(beh.len()); self.rebuild(se, beh[k], true)?; }
            3 => { self.replace(se)?; }
            4 => { self.add(se)?; }
            5 => { self.remove(se)?; }
            6 => { self.migrate(se)?; }
            7 => { self.newchunk(se)?; }
            _ => { self.scrub(se); }
        }
        Ok(true)
    }
    fn write(&mut self, se: &mut Se) -> Result<bool, End> {
        let hs = self.s[se.h].clone(); let mut vt = (*hs.vt).clone(); let used = self.used(hs.v, &hs.vt); let mut rows = vec![]; let mut did = String::new();
        let act = if self.g.exh { 0 } else { self.c.w(&[6, 3, 2]) };
        if act != 1 || vt.con.is_empty() {
            let cs: Vec<&Chunk> = hs.dt.chunks.iter().filter(|c| matches!(c.kind, 1 | 3) && self.writable(se, c, &hs.rec, false)).collect();
            let mut f: Vec<(u32, u32)> = vec![];
            for c in &cs { if c.z { for r in 0..c.rows { if (0..c.d()).all(|i| !used.contains(&(c.base() + r * c.d() + i))) { f.push((c.start, r)); break; } } } else { let l: Vec<u32> = (0..c.len()).filter(|i| !used.contains(&(c.base() + i))).collect(); if l.len() > 1 { f.push((c.start, l[0])); } } }
            if !f.is_empty() {
                let k = if self.g.exh { 0 } else { self.c.pick(f.len()) }; let (st, r) = f[k]; let c = cs.iter().find(|c| c.start == st).unwrap();
                if c.z {
                    let d = c.d(); let k = d - if self.g.exh { 0 } else { self.c.pick(d as usize) as u32 }; let mut cols = vec![];
                    for i in 0..d { let t = if i < k { self.t() } else { 0 }; cols.push(t); vt.con.insert(c.base() + r * d + i, (t, i < k)); } rows.push((st, r, cols)); did = format!("row {} of chunk {} ({} columns, rest padding)", r, st, k);
                } else if act == 2 { vt.con.insert(c.base() + r, (0, false)); did = format!("preallocate {}+{}", st, r); } else { let t = self.t(); vt.con.insert(c.base() + r, (t, true)); did = format!("write {}+{}", st, r); }
            }
        }
        if act == 1 || (act == 0 && !vt.con.is_empty() && (self.g.exh || self.c.free(0.5))) {
            let keys: Vec<u32> = hs.vt.con.keys().copied().collect();
            if !keys.is_empty() { let k = if self.g.exh { 0 } else { self.c.pick(keys.len()) }; let a = keys[k]; let c = hs.dt.chunks.iter().find(|c| c.start == a / ST).unwrap();
                if c.z { let r = (a % ST) / c.d(); let ck: Vec<u32> = (0..c.d()).map(|i| c.base() + r * c.d() + i).filter(|x| vt.con[x].1).collect();
                    if ck.len() > 1 && vt.con[&a].1 { vt.con.get_mut(&a).unwrap().1 = false; did += &format!(" free column {} of row {} of chunk {}", (a % ST) % c.d(), r, c.start); } else { for i in 0..c.d() { vt.con.remove(&(c.base() + r * c.d() + i)); } did += &format!(" free row {} of chunk {}", r, c.start); } }
                else if !vt.con[&a].1 && c.st.iter().all(|s| self.dv(&hs.rec, s.0).map_or(false, |d| has(se.cur | se.reb, d))) && self.c.pick(2) == 0 { let t = self.t(); vt.con.insert(a, (t, true)); did += &format!(" write in place {}+{}", c.start, a % ST); }
                else { vt.con.remove(&a); did += &format!(" free {}+{}", c.start, a % ST); } }
        }
        if did.is_empty() { return Ok(false); }
        Ok(matches!(self.commit(se, &format!("commit [{}]", did), hs.rec.clone(), None, Some(vt), rows, 0, false, false)?, Tried::Done))
    }
    fn regfree(&self, dt: &DT, seat: u8) -> Option<usize> { (0..NR).find(|&r| !dt.chunks.iter().any(|c| c.st.iter().any(|s| s.0 == seat && s.1 == r)) && !dt.migr.iter().any(|m| m.to == seat && m.reg == r)) }
    /// brings position i (index in the stripes) of the rows [a, b) of a chunk to (dev, region). nodes: also volume tree nodes
    fn copy(&mut self, se: &Se, c: &Chunk, i: usize, a: u32, b: u32, to: Dv, reg: usize, nodes: bool) -> Result<(), End> {
        let hs = self.s[se.h].clone(); let here = se.pres & !se.dead; let w = c.st.len();
        for r in a..b {
            if c.z {
                let (any, live) = self.live(c, r, &hs.vt); if !any { continue; } let k = (i + w - r as usize % w) % w;
                let from = self.dv(&hs.rec, c.st[i].0); let own = from != Some(to); // moving a stripe: the source itself may be read
                let place = |w0: &W, k: usize| { let (s, g) = c.st[(r as usize + k) % w]; w0.dv(&hs.rec, s).filter(|&d| has(se.cur | se.reb, d) && has(here, d)).map(|d| (d, g)) };
                let alive = |w0: &W| (0..w - c.p).map(|j| live[j].map_or(true, |t| w0.omni(c, r, c.p + j, t, &hs.vt, &hs.rec, here))).collect::<Vec<bool>>(); let before = alive(self);
                let skip = if own { None } else { Some(k) }; let kn = self.known(c, r, &hs.vt, &hs.rec, here, se.cur, se.reb, skip); let strict = self.row(c, r, &hs.vt, &hs.rec, here, se.cur, se.reb, false, skip);
                let mut ops: Vec<(Dv, usize, u64)> = vec![]; let mut what = "";
                // proposal: a column that only another combination gave is written back first
                if self.g.on(F::CkFree) { for j in 0..w - c.p { if let (Some(t), None) = (live[j], strict[c.p + j]) { if kn[c.p + j].is_some() { if let Some((d, g)) = place(self, c.p + j) { if d != to { ops.push((d, g, t)); } } } } } }
                if let Some(v) = self.calc(c, r, k, &hs.vt, &hs.rec, here, se.cur, se.reb, own) {
                    ops.push((to, reg, v));
                    if self.g.on(F::CkFree) { if let Some(s) = solve(&kn, c.p) { for j in 0..c.p { if j != k && strict[j].map_or(false, |v| v != s[j]) { if let Some((d, g)) = place(self, j) { ops.push((d, g, s[j])); what = "a parity that does not fit is made again"; } } } } }
                } else if (0..w - c.p).any(|j| live[j].is_some() && kn[c.p + j].is_none()) { lg!(self, "    row {} of chunk {}: a column is lost, listed; copied as it is found", r, c.start); self.st("row with a lost column"); if own { let v = place(self, k).map(|(d, g)| self.dev[d].b[g * RL + r as usize]).unwrap_or(ROT); ops.push((to, reg, v)); } }
                else { // zeros for what cannot be computed, then the parity again on all members
                    self.st("row made again with zeros"); what = "columns that cannot be computed become zeros, parity again"; let mut cols = vec![];
                    for j in 0..w - c.p { let v = match kn[c.p + j] { Some(v) => v, None => { if let Some((d, g)) = place(self, c.p + j) { ops.push((d, g, 0)); } if c.p + j == k { ops.push((to, reg, 0)); } 0 } }; if c.p + j == k && kn[k].is_some() { ops.push((to, reg, v)); } cols.push(v); }
                    let e = enc(&cols, c.p); for j in 0..c.p { if let Some((d, g)) = place(self, j) { ops.push((d, g, e[j])); } if j == k { ops.push((to, reg, e[j])); } }
                }
                if what != "" { lg!(self, "    row {} of chunk {}: {}", r, c.start, what); }
                let n = if ops.len() > 1 && self.c.ch(self.g.cut * 3.0) { Some(self.c.pick(ops.len())) } else { None };
                for (x, (d, g, v)) in ops.into_iter().enumerate() { if n == Some(x) { lg!(self, "    POWER CUT in the middle of this row, {} blocks written", x); return Err(End::Cut); } self.store(d, g, r as usize, v);
                    let a = alive(self); if (0..a.len()).any(|j| before[j] && !a[j]) { self.found.push(("W a rebuild wrote over the last way to read a column", format!("row {} of chunk {}, device {}", r, c.start, d))); return Ok(()); } }
            } else {
                let la = c.base() + r; let mut t: Option<u64> = None; let mut raw = false;
                if let Some(&(k, ck)) = hs.vt.con.get(&la) { if ck { t = Some(k) } else { raw = true } }
                for b in &hs.vt.bm { if b.tok != 0 && la == if b.which { b.b } else { b.a } { t = Some(b.tok); } }
                if la == hs.v.0 { t = if nodes { Some(hs.v.1) } else { None }; } if la == hs.vt.m.0 { t = if nodes { Some(hs.vt.m.1) } else { None }; }
                if let Some(t) = t { if self.copy_ok(&hs.dt.chunks, &hs.rec, here, la, t) { self.store(to, reg, r as usize, t); } else if self.dev[to].b[reg * RL + r as usize] != t { self.st("block without a good copy"); self.dev[to].b[reg * RL + r as usize] = ROT; } }
                if raw { let v = c.st.iter().find_map(|s| self.dv(&hs.rec, s.0).filter(|&d| has(se.cur, d)).map(|d| self.dev[d].b[s.1 * RL + r as usize])); if let Some(v) = v { self.store(to, reg, r as usize, v); } }
            }
        }
        Ok(())
    }
    fn rebuild(&mut self, se: &mut Se, d: Dv, mix: bool) -> Result<(), End> {
        let x = self.newest(d); let me = |w: &W, se: &Se| w.s[se.h].rec.iter().find(|m| m.dev == d).unwrap().clone();
        if !has(se.reb, d) {
            let m = me(self, se);
            if !(m.cs != 0 && m.cs == x && (m.cur > 0 || !self.g.on(F::P6))) { let gu = self.g.on(F::P6) && x != 0;
                let mut rec = self.s[se.h].rec.clone(); for m in rec.iter_mut() { if m.dev == d { m.cur = 0; m.cs = 0; if gu { m.gup = x; } } } if !self.slotonly(se, &format!("rebuild {}: S", d), rec, 0)? { return Ok(()); } let s = se.h;
                if !self.g.on(F::NoCs) { let mut rec = self.s[se.h].rec.clone(); for m in rec.iter_mut() { if m.dev == d { m.cs = s; } } if !self.slotonly(se, &format!("rebuild {}: cursor_slot", d), rec, 0)? { return Ok(()); } }
                if has(se.dead, d) { return Ok(()); }
                let mut a = vec![]; let mut b = vec![]; for r in 0..2 { for p in 0..self.g.rs { let q = self.dev[d].ring[r][p]; if q != 0 { if q == x && !self.g.on(F::ClearOrder) { b.push((r, p)); } else { a.push((r, p)); } } } }
                if a.iter().chain(&b).any(|&(r, p)| self.dev[d].bad[r][p]) { lg!(self, "    a ring place of {} cannot be cleared", d); se.dead |= 1 << d; return Ok(()); }
                for z in [a, b] { if !z.is_empty() && self.c.ch(self.g.cut) { for &(r, p) in &z { if self.c.pick(2) == 1 { self.dev[d].ring[r][p] = 0; } } lg!(self, "    POWER CUT while the rings of {} are cleared, newest there now {}", d, self.nm(self.newest(d))); return Err(End::Cut); } for (r, p) in z { self.dev[d].ring[r][p] = 0; self.dev[d].unr[r][p] = false; } }
                self.flush(d);
                match self.phase(&[d], s, true, se)?[0].1 { 0 => { se.dead |= 1 << d; return Ok(()); } _ => {} }
                lg!(self, "    {} has S {}", d, self.nm(s));
            } else { lg!(self, "  rebuild {} goes on at step 4, cursor {}", d, m.cur); }
            se.reb |= 1 << d;
        }
        // the MIGRATE cursor goes back
        let seat = me(self, se).seat;
        if me(self, se).cur == 0 && !self.g.on(F::NoMigReset) && self.s[se.h].dt.migr.iter().any(|m| m.to == seat && m.cur > 0) {
            let mut dt = (*self.s[se.h].dt).clone(); for m in dt.migr.iter_mut() { if m.to == seat { m.cur = 0; } } let r = self.s[se.h].rec.clone(); if !self.devc(se, "MIGRATE cursor back to the start", r, dt)? { se.reb &= !(1 << d); return Ok(()); }
            if !has(se.reb, d) { return Ok(()); }
        }
        loop {
            let cur = me(self, se).cur; let chunks = self.s[se.h].dt.chunks.clone(); let mut sorted: Vec<&Chunk> = chunks.iter().collect(); sorted.sort_by_key(|c| c.start);
            let c = match sorted.iter().find(|c| c.base() + c.len() > cur) { Some(c) => (*c).clone(), None => break };
            let a = if cur > c.base() { (cur - c.base()) / c.d() } else { 0 }; let b = match if self.g.exh { 0 } else { self.c.w(&[6, 2, 0]) } { 0 => c.rows, _ => a + 1 };
            if let Some(i) = c.st.iter().position(|s| s.0 == seat) { let reg = c.st[i].1; self.copy(se, &c, i, a, b, d, reg, false)?; }
            else if self.c.free(0.0) { }
            let mut rec = self.s[se.h].rec.clone(); for m in rec.iter_mut() { if m.dev == d { m.cur = c.base() + b * c.d(); } } if !self.slotonly(se, &format!("rebuild {}: cursor", d), rec, 0)? || !has(se.reb, d) { return Ok(()); }
            if self.g.exh { if self.c.free(0.5) { return Ok(()); } continue; }
            match self.c.w(&[60, 5, 12, if mix { 10 } else { 0 }, 3]) { 1 => { lg!(self, "  rebuild interrupted"); return Ok(()); } 2 => { self.write(se)?; } 3 => { self.migrate(se)?; } 4 => { self.newchunk(se)?; } _ => {} }
            if !has(se.reb, d) { return Ok(()); }
        }
        let chunks = self.s[se.h].dt.chunks.clone(); for c in &chunks { if c.z { continue; } if let Some(i) = c.st.iter().position(|s| s.0 == seat) { let (hv, hm) = (self.s[se.h].v.0, self.s[se.h].vt.m.0); for a in [hv, hm] { if a / ST == c.start { self.copy(se, c, i, a % ST, a % ST + 1, d, c.st[i].1, true)?; } } } }
        let mut rec = self.s[se.h].rec.clone(); for m in rec.iter_mut() { if m.dev == d { *m = Mem { curr: true, base: 0, bp: 0, bt: 0, bpt: 0, cur: 0, gup: 0, ..m.clone() }; } }
        self.st("rebuild finished"); self.slotonly(se, &format!("rebuild {}: becomes current", d), rec, 1 << d)?; Ok(())
    }
    fn relabel(&mut self) -> Option<Dv> { // a new device, or one with the old label, which is destroyed
        let olds: Vec<Dv> = vec![]; let _ = olds; if self.spare == 0 { return None; } self.spare -= 1; if self.dev.len() >= 20 { return None; } Some(self.newdev())
    }
    fn gone_of(&self, m: &Mem, h: Id) -> Gone {
        let mut z = m.clone(); if m.curr { let cs = m.cs; self.behind(&mut z, h); z.cs = cs; } if self.g.on(F::GoneNoBase) { z.base = 0; z.bp = 0; z.bt = 0; z.bpt = 0; } if self.g.on(F::GoneNoCs) { z.cs = 0; }
        Gone { dev: m.dev, base: z.base, bp: z.bp, bt: z.bt, bpt: z.bpt, cs: z.cs, gup: z.gup, time: 0 }
    }
    fn replace(&mut self, se: &mut Se) -> Result<(), End> {
        let hs = self.s[se.h].clone();
        let can: Vec<&Mem> = hs.rec.iter().filter(|m| self.readable(&hs.dt.chunks, &hs.rec, se.cur & !(1 << m.dev))).collect(); if can.is_empty() { return Ok(()); }
        let k = self.c.pick(can.len()); let m = can[k].clone(); let n = match self.relabel() { Some(n) => n, None => return Ok(()) };
        let mut dt = (*hs.dt).clone(); if !self.g.on(F::NoGone) { let g = self.gone_of(&m, se.h); self.addgone(&mut dt, g); }
        let mut rec = hs.rec.clone(); for r in rec.iter_mut() { if r.dev == m.dev { *r = Mem { seat: r.seat, dev: n, curr: false, rem: r.rem, base: 0, bp: 0, bt: 0, bpt: 0, cur: 0, cs: 0, gup: 0 }; } }
        self.dev[n].member = true; if has(se.cur, m.dev) { se.pend = true; } let old = (se.cur, se.reb); se.cur &= !(1 << m.dev); se.reb &= !(1 << m.dev); se.pres |= 1 << n; self.st("replace");
        if !self.devc(se, &format!("replace {} by {}", m.dev, n), rec, dt)? { if !has(se.dead, m.dev) { se.cur |= old.0 & 1 << m.dev; se.reb |= old.1 & 1 << m.dev; } return Ok(()); }
        self.dev[n].member = true; if self.g.exh || self.c.free(0.75) { self.rebuild(se, n, true)?; } Ok(())
    }
    fn add(&mut self, se: &mut Se) -> Result<(), End> {
        let n = match self.relabel() { Some(n) => n, None => return Ok(()) }; let mut rec = self.s[se.h].rec.clone(); if rec.len() >= 5 { return Ok(()); }
        rec.push(Mem { seat: self.seat, dev: n, curr: true, rem: false, base: 0, bp: 0, bt: 0, bpt: 0, cur: 0, cs: 0, gup: 0 }); self.seat += 1; se.pres |= 1 << n; self.dev[n].member = true; self.st("add");
        self.slotonly(se, &format!("add {}", n), rec, 1 << n)?; Ok(())
    }
    fn remove(&mut self, se: &mut Se) -> Result<(), End> {
        let hs = self.s[se.h].clone(); let seat = match hs.rec.iter().find(|m| m.rem) { Some(m) => m.seat, None => {
            let wmax = hs.dt.chunks.iter().map(|c| c.st.len()).max().unwrap(); if hs.rec.len() <= wmax { return Ok(()); }
            let can: Vec<u8> = hs.rec.iter().filter(|m| hs.rec.iter().filter(|o| o.seat != m.seat && (has(se.cur, o.dev))).count() >= wmax && self.readable(&hs.dt.chunks, &hs.rec, se.cur & !(1 << m.dev)) | has(se.cur, m.dev)).map(|m| m.seat).collect(); if can.is_empty() { return Ok(()); }
            let k = self.c.pick(can.len()); let mut rec = hs.rec.clone(); for m in rec.iter_mut() { if m.seat == can[k] { m.rem = true; } } if !self.slotonly(se, &format!("remove {}: flag", can[k]), rec, 0)? { return Ok(()); } can[k] } };
        self.st("remove");
        for _ in 0..12 {
            let hs = self.s[se.h].clone(); if hs.dt.migr.iter().any(|m| m.to == seat) { let mut dt = (*hs.dt).clone(); dt.migr.retain(|m| m.to != seat); if !self.devc(se, "drop the MIGRATE item to the member that is removed", hs.rec.clone(), dt)? { return Ok(()); } continue; }
            if !hs.dt.chunks.iter().any(|c| c.st.iter().any(|s| s.0 == seat)) {
                let m = match hs.rec.iter().find(|m| m.seat == seat) { Some(m) => m.clone(), None => return Ok(()) }; let mut dt = (*hs.dt).clone(); if !self.g.on(F::NoGone) { let g = self.gone_of(&m, se.h); self.addgone(&mut dt, g); }
                let rec: Vec<Mem> = hs.rec.iter().filter(|x| x.seat != seat).cloned().collect(); if has(se.cur, m.dev) { se.pend = true; } let o = (se.cur, se.reb); se.cur &= !(1 << m.dev); se.reb &= !(1 << m.dev);
                if !self.devc(se, &format!("remove: commit without {}", m.dev), rec, dt)? { if !has(se.dead, m.dev) { se.cur |= o.0 & 1 << m.dev; se.reb |= o.1 & 1 << m.dev; } return Ok(()); }
                self.st("remove finished"); if has(se.pres, m.dev) && self.c.pick(2) == 0 { self.dev[m.dev].label = false; self.destroyed.push(m.dev); lg!(self, "    label of {} overwritten", m.dev); } return Ok(());
            }
            let before = se.h; self.migrate_seat(se, Some(seat))?; if se.h == before { return Ok(()); }
            if self.c.pick(8) == 7 { return Ok(()); } if !self.g.exh && self.c.pick(6) == 5 { self.write(se)?; }
        }
        Ok(())
    }
    fn migrate(&mut self, se: &mut Se) -> Result<(), End> { self.migrate_seat(se, None) }
    fn migrate_seat(&mut self, se: &mut Se, only: Option<u8>) -> Result<(), End> {
        let hs = self.s[se.h].clone(); let ok = |w: &W, se: &Se, s: u8| w.dv(&hs.rec, s).map_or(false, |d| has(se.cur | se.reb, d));
        let mine: Vec<Migr> = hs.dt.migr.iter().filter(|m| only.map_or(true, |s| m.from == s)).cloned().collect();
        if mine.is_empty() || (only.is_none() && hs.dt.migr.len() < 2 && self.c.pick(4) == 3) {
            let mut opt = vec![]; for c in &hs.dt.chunks { if hs.dt.migr.iter().any(|m| m.start == c.start) { continue; } for s in &c.st { if only.map_or(false, |o| o != s.0) { continue; } for m in &hs.rec { if !m.rem && !c.st.iter().any(|x| x.0 == m.seat) && ok(self, se, m.seat) { opt.push((c.start, s.0, m.seat)); } } } }
            if opt.is_empty() { return Ok(()); } let k = self.c.pick(opt.len()); let (c, f, t) = opt[k]; let reg = match self.regfree(&hs.dt, t) { Some(r) => r, None => return Ok(()) };
            let mut dt = (*hs.dt).clone(); dt.migr.push(Migr { start: c, from: f, to: t, reg, cur: 0 }); self.st("MIGRATE begun"); self.devc(se, &format!("MIGRATE chunk {} from seat {} to seat {}", c, f, t), hs.rec.clone(), dt)?; return Ok(());
        }
        let k = self.c.pick(mine.len()); let mi = mine[k].clone(); if !ok(self, se, mi.to) { return Ok(()); } let to = self.dv(&hs.rec, mi.to).unwrap();
        if has(se.reb, to) && hs.rec.iter().any(|m| m.dev == to && m.cur == 0) && mi.cur > 0 { return Ok(()); }
        let c = hs.dt.chunks.iter().find(|c| c.start == mi.start).unwrap().clone(); let i = c.st.iter().position(|s| s.0 == mi.from).unwrap();
        if mi.cur < c.rows { let b = if self.c.pick(3) == 2 { mi.cur + 1 } else { c.rows }; self.copy(se, &c, i, mi.cur, b, to, mi.reg, false)?;
            if b < c.rows || self.c.pick(2) == 1 { let mut dt = (*hs.dt).clone(); for m in dt.migr.iter_mut() { if m.start == mi.start { m.cur = b; } } self.devc(se, &format!("MIGRATE chunk {}: cursor {}", c.start, b), hs.rec.clone(), dt)?; return Ok(()); } }
        if !c.z { for a in [hs.v.0, hs.vt.m.0] { if a / ST == c.start { self.copy(se, &c, i, a % ST, a % ST + 1, to, mi.reg, true)?; } } }
        let mut dt = (*hs.dt).clone(); dt.migr.retain(|m| m.start != mi.start); for x in dt.chunks.iter_mut() { if x.start == mi.start { x.st[i] = (mi.to, mi.reg); } }
        if self.g.on(F::MigFin) && !self.dv(&hs.rec, mi.to).map_or(false, |d| has(se.cur, d)) { self.st("MIGRATE waits for the rebuild"); return Ok(()); }
        self.st(if c.kind == 0 { "system chunk moved" } else { "chunk moved" }); self.devc(se, &format!("MIGRATE chunk {} done: seat {} instead of {}", c.start, mi.to, mi.from), hs.rec.clone(), dt)?; Ok(())
    }
    fn newchunk(&mut self, se: &mut Se) -> Result<(), End> {
        let hs = self.s[se.h].clone(); if hs.dt.chunks.len() > 7 { return Ok(()); } let start = (1..).find(|s| !hs.dt.chunks.iter().any(|c| c.start == *s)).unwrap(); let kind = [1u8, 0, 3][self.c.w(&[4, 1, 3])]; let (kind, w, p, z) = self.shape(kind);
        let av: Vec<u8> = hs.rec.iter().filter(|m| !m.rem && has(se.cur | se.reb, m.dev) && self.regfree(&hs.dt, m.seat).is_some()).map(|m| m.seat).collect(); if av.len() < w { return Ok(()); }
        let mut av = av; let mut st = vec![]; for _ in 0..w { let k = self.c.pick(av.len()); let s = av.remove(k); st.push((s, self.regfree(&hs.dt, s).unwrap())); }
        let mut vt = (*hs.vt).clone(); let mut dt = (*hs.dt).clone(); let c = Chunk { start, kind, p, z, rows: if z { 3 } else { 7 }, st };
        if !self.readable(&[c.clone()], &hs.rec, se.cur) { return Ok(()); }
        if !self.place_bm(&hs, &mut vt, &c, se) { return Ok(()); } dt.chunks.push(c); let used = vt; self.commit(se, &format!("new chunk {} kind {}", start, kind), hs.rec.clone(), Some(dt), Some(used), vec![], 0, false, false)?; Ok(())
    }
    fn place_bm(&mut self, hs: &Slot, vt: &mut VT, c: &Chunk, se: &Se) -> bool {
        if !c.z { vt.bm.push(Bm { start: c.start, a: c.base(), b: c.base() + 1, which: false, tok: 0 }); return true; }
        let mut u = self.used(hs.v, vt); let mut f = vec![]; for m in hs.dt.chunks.iter().filter(|m| m.kind == 2 && self.writable(se, m, &hs.rec, false)) { for i in 0..m.len() { if u.insert(m.base() + i) { f.push(m.base() + i); if f.len() == 3 { break; } } } }
        if f.len() < 3 { return false; } vt.bm.push(Bm { start: c.start, a: f[0], b: f[1], which: false, tok: 0 }); true
    }
    fn shape(&self, kind: u8) -> (u8, usize, usize, bool) { let mw = if self.g.prof == 2 { 3 } else if self.g.prof == 1 { 1 } else { 2 }; let sw = if self.g.prof == 2 { 3 } else { 2 }.min(self.g.n);
        match (self.g.prof, kind) { (_, 0) => (0, sw, 0, false), (4, 3) => (3, 3.min(self.g.n), 1, true), (5, 3) => (3, 4.min(self.g.n), 2, true), (6, 3) => (3, self.g.n, 2, true), (4..=6, _) => (2, 2, 0, false), (7, _) => (1, 1 + (kind == 1) as usize, 0, false), _ => (1, mw, 0, false) } }
    fn scrub(&mut self, se: &Se) {
        let hs = self.s[se.h].clone(); let here = se.pres & !se.dead; self.st("scrub");
        for c in &hs.dt.chunks { for (i, s) in c.st.iter().enumerate() { let d = match self.dv(&hs.rec, s.0) { Some(d) if has(se.cur, d) => d, _ => continue };
            for r in 0..c.rows { let o = s.1 * RL + r as usize; if self.dev[d].b[o] != ROT { continue; }
                if c.z { let w = c.st.len(); let k = (i + w - r as usize % w) % w; if let Some(v) = self.calc(c, r, k, &hs.vt, &hs.rec, here, se.cur, se.reb, true) { self.dev[d].b[o] = v; } } else { let mut t = hs.vt.con.get(&(c.base() + r)).filter(|x| x.1).map(|x| x.0); let la = c.base() + r; if la == hs.v.0 { t = Some(hs.v.1) } if la == hs.vt.m.0 { t = Some(hs.vt.m.1) } for b in &hs.vt.bm { if la == if b.which { b.b } else { b.a } { t = Some(b.tok) } } if let Some(t) = t { if self.copy_ok(&hs.dt.chunks, &hs.rec, here, la, t) { self.dev[d].b[o] = t; } } } } } }
    }
    // ------------------------------------------------------------ what must be true after each opening
    fn check(&mut self, pres: u32, v: &'static str, h: Id, ro: &[Ro], good: &[(Id, Vec<Ro>, bool)]) {
        let nd = self.dev.len(); let mut bad: Vec<(&'static str, String)> = vec![];
        if v == "head" {
            for d in 0..nd { if has(pres, d) { let x = self.newest(d); if x != 0 && self.own(x, h).iter().any(|&t| self.rep[t] && !self.gv(t, h)) { bad.push(("A reported commit missing without a message", format!("device {} ({:?}) has it", d, ro[d]))); } } }
            let hs = self.s[h].clone(); let mut cur = 0; let mut reb = 0; for m in &hs.rec { if has(pres, m.dev) { if ro[m.dev] == Ro::Current { cur |= 1 << m.dev; } else if !m.curr && m.cur > 0 && (m.cs != 0 && self.newest(m.dev) == m.cs || self.g.on(F::CurAny)) { reb |= 1 << m.dev; } } }
            let mut need: Vec<(u32, u64, &str)> = hs.vt.con.iter().filter(|x| x.1 .1).map(|(&a, x)| (a, x.0, "data")).collect(); need.push((hs.v.0, hs.v.1, "device tree")); need.push((hs.vt.m.0, hs.vt.m.1, "volume tree")); for b in &hs.vt.bm { if b.tok != 0 { need.push((if b.which { b.b } else { b.a }, b.tok, "bitmap")); } }
            let mut full: Vec<bool> = vec![true; nd];
            for (a, t, what) in need {
                let c = match hs.dt.chunks.iter().find(|c| c.start == a / ST) { Some(c) => c.clone(), None => { bad.push(("B current member lacks a block", format!("no chunk for {}", a))); continue; } };
                let off = a % ST; let (rd, om);
                if c.z { let (r, k) = (off / c.d(), c.p + (off % c.d()) as usize); rd = self.calc(&c, r, k, &hs.vt, &hs.rec, pres, cur, reb, true).is_some(); om = rd || self.omni(&c, r, k, t, &hs.vt, &hs.rec, pres);
                    let seat = c.st[(r as usize + k) % c.st.len()]; if let Some(d) = self.dv(&hs.rec, seat.0) { let v = self.dev[d].b[seat.1 * RL + r as usize]; if v != t { full[d] = false; if has(cur, d) && v != ROT && !self.rotted { bad.push(("B current member lacks a block", format!("member {}, column of row {} of chunk {}", d, r, c.start))); } } }
                } else { rd = self.copy_ok(&hs.dt.chunks, &hs.rec, pres, a, t); om = rd;
                    for s in &c.st { if let Some(d) = self.dv(&hs.rec, s.0) { let v = self.dev[d].b[s.1 * RL + off as usize]; if v != t { full[d] = false; if has(cur, d) && v != ROT { bad.push(("B current member lacks a block", format!("member {}, {} {}+{}", d, what, c.start, off))); } } } } }
                if !rd && om { bad.push(("C block can be read, but not by the rule", format!("{} {}+{}", what, c.start, off))); }
                if !om && !self.rotted { bad.push(("C2 block lost although nothing was damaged", format!("{} {}+{}", what, c.start, off))); }
            }
            // RAID-Z: everything that counts in a row must fit together
            for c in hs.dt.chunks.iter().filter(|c| c.z) { for r in 0..c.rows { let (_, live) = self.live(c, r, &hs.vt); if live.iter().all(|x| x.is_none()) { continue; } let kn = self.row(c, r, &hs.vt, &hs.rec, pres, cur, reb, false, None); let w = kn.len();
                if let Some(s) = solve(&kn, c.p) { let clash = (0..w).any(|k| kn[k].map_or(false, |v| v != s[k])) || (0..w - c.p).any(|j| live[j].map_or(false, |t| t != s[c.p + j])); if clash { if self.rotted { self.st("row does not fit (after damage)"); } if !self.rotted { bad.push(("R parity of a row does not fit", format!("row {} of chunk {} (damage before: {})", r, c.start, self.rotted))); } } } } }
            for m in &hs.rec { let d = m.dev; if has(pres, d) && m.curr && self.newest(d) != 0 { if ro[d] == Ro::Damaged { bad.push(("D healthy member called damaged", format!("member {}", d))); } if ro[d] == Ro::Behind && full[d] { bad.push(("D2 member with all blocks is rebuilt from the start", format!("member {}", d))); } } }
            if self.node(&hs.sys, &hs.rec, pres, hs.v) != Some(true) && !self.rotted { bad.push(("S device tree of the head cannot be read", String::new())); }
        } else {
            let known: Vec<Dv> = (0..nd).filter(|&d| self.dev[d].label && self.dev[d].member).collect(); let all = known.iter().all(|&d| has(pres, d)); let ev = (0..nd).any(|d| has(pres, d) && self.evicted.contains(&d));
            for t in good { let l: Vec<Dv> = (0..nd).filter(|&d| has(pres, d) && matches!(t.1[d], Ro::Newer | Ro::Separate)).collect(); if !l.is_empty() && l.iter().all(|&d| self.told.iter().any(|e| e.0 == d && e.1 == self.newest(d) && e.3 && self.beyond(e.4, t.0) == 0)) { bad.push((if ev { "G refused after a GONE item was dropped" } else { "T the same question again" }, format!("devices {:?}", l))); break; } }
            if all && self.told.is_empty() { for &e in &known { let x = self.newest(e); if x == 0 { continue; } let hs = self.s[x].clone();
                if !known.iter().all(|&d| { let y = self.newest(d); y == 0 || { let o = self.own(y, x); o.is_empty() || self.told.iter().any(|e| e.0 == d && e.1 == y && e.3 && self.beyond(e.4, x) == 0) || o.len() == 1 && { let p = self.s[o[0]].parent; self.beyond(p, x) == 0 } && !self.may[o[0]] } }) { continue; }
                let mut here = 0; for m in &hs.rec { if m.curr && has(pres, m.dev) { here |= 1 << m.dev; } } let ok = hs.vt.con.iter().filter(|q| q.1 .1).all(|(&a, q)| { let c = hs.dt.chunks.iter().find(|c| c.start == a / ST).unwrap(); if c.z { self.omni(c, (a % ST) / c.d(), c.p + ((a % ST) % c.d()) as usize, q.0, &hs.vt, &hs.rec, here) } else { self.copy_ok(&hs.dt.chunks, &hs.rec, here, a, q.0) } }) && self.copy_ok(&hs.dt.chunks, &hs.rec, here, hs.v.0, hs.v.1) && self.copy_ok(&hs.dt.chunks, &hs.rec, here, hs.vt.m.0, hs.vt.m.1);
                if !ok { continue; }
                let two = known.iter().any(|&d| { let y = self.newest(d); y != 0 && !self.own(y, x).is_empty() && self.beyond(y, x) > 1 });
                bad.push((if v == "none" { "L pool locked out: no candidate although all devices are here" } else if ev { "G refused after a GONE item was dropped" } else if two { "F2 needless question: one commit more, with an additional slot" } else { "F needless question: one device has everything, all are here" }, format!("{}: slot {} of device {}", v, self.nm(x), e))); break; } }
            if v == "split" && !self.apart { bad.push((if ev { "G refused after a GONE item was dropped" } else { "E called 'used in two parts', but it never was" }, String::new())); }
            if v != "none" && v != "missing" && !(0..nd).any(|d| has(pres, d) && good.iter().any(|t| t.1[d] == Ro::Current)) { bad.push(("K refused, and no -o part is possible", String::new())); }
        }
        self.found.extend(bad);
    }
    fn history(&mut self) {
        let n = self.g.n; for _ in 0..n { let d = self.newdev(); self.dev[d].member = true; } self.seat = n as u8; self.mh.push(0); self.s.push(Slot { gen: 0, parent: 0, trees: 0, rec: vec![], sys: vec![], v: (0, 0), dt: Rc::new(DT::default()), vt: Rc::new(VT::default()), clean: false }); self.rep.push(true); self.may.push(true);
        let mem = |i: usize| Mem { seat: i as u8, dev: i, curr: true, rem: false, base: 0, bp: 0, bt: 0, bpt: 0, cur: 0, cs: 0, gup: 0 }; let rec: Vec<Mem> = (0..n).map(mem).collect();
        let mut dt = DT::default(); let mut vt = VT::default(); let mut kinds: Vec<(u8, usize)> = vec![]; let sw = self.shape(0).1;
        // for each member a system chunk that is not on it, if there are more members than copies
        for i in 0..if n > sw { if n == sw + 1 { n } else { 2 } } else { 1 } { kinds.push((0, i * if n > sw + 1 { sw } else { 1 })); } if self.g.sysset == 1 { kinds.truncate(1); }
        if self.g.prof >= 4 && self.g.prof < 7 { kinds.push((1, 0)); if n > 2 { kinds.push((1, 1)); } if n > 3 && !self.g.exh { kinds.push((1, 2)); } kinds.push((3, 0)); } else { let k = if self.g.exh { if n > 2 { 2 } else { 1 } } else { n }; for i in 0..k { kinds.push((1, i)); } if self.g.prof == 7 { kinds.push((3, 0)); } }
        for (k, off) in kinds { let (kind, w, p, z) = self.shape(k); let w = w.min(n); let start = dt.chunks.len() as u32 + 1; let st: Vec<(u8, usize)> = (0..w).map(|j| { let s = ((off + j) % n) as u8; (s, self.regfree(&dt, s).unwrap()) }).collect(); dt.chunks.push(Chunk { start, kind, p, z, rows: if z { 3 } else { 7 }, st }); }
        let se = Se { lost: false, pend: false, save: vec![], h: 1, cur: (1 << n) - 1, reb: 0, dead: 0, pres: (1 << n) - 1, deg: false };
        let sysc: Vec<Chunk> = dt.chunks.iter().filter(|c| c.kind == 0).cloned().collect(); let v = (sysc[0].base() + 2, self.t()); let mc = dt.chunks.iter().find(|c| matches!(c.kind, 1 | 2)).unwrap().clone(); vt.m = (mc.base() + 2, self.t());
        let mut tmp = Slot { gen: 1, parent: 0, trees: 0, rec: rec.clone(), sys: sysc, v, dt: Rc::new(dt.clone()), vt: Rc::new(vt.clone()), clean: true }; for c in dt.chunks.iter().filter(|c| !c.z) { vt.bm.push(Bm { start: c.start, a: c.base(), b: c.base() + 1, which: false, tok: 0 }); } for c in dt.chunks.iter().filter(|c| c.z) { self.place_bm(&tmp, &mut vt, c, &se); }
        for (a, t) in [v, vt.m] { let c = dt.chunks.iter().find(|c| c.start == a / ST).unwrap(); for s in &c.st { self.store(s.0 as usize, s.1, (a % ST) as usize, t); } }
        tmp.vt = Rc::new(vt); let id = self.slotnew(tmp); self.mark(id); for d in 0..n { for r in 0..2 { self.dev[d].ring[r][1 % self.g.rs] = id; } }
        lg!(self, "POOL of {} members, chunks: {}", n, dt.chunks.iter().map(|c| format!("{}({}{} on {:?})", c.start, ["system", "mixed", "metadata", "data"][c.kind as usize], if c.z { format!(", RAID-Z{}", c.p) } else { String::new() }, c.st.iter().map(|s| s.0).collect::<Vec<_>>())).collect::<Vec<_>>().join(" "));
        if self.g.bad > 0 { let k = self.c.pickc(self.g.bad + 1); for _ in 0..k { let d = self.c.pick(n); let r = self.c.pick(2); let p = self.c.pick(self.g.rs); if !self.dev[d].bad[1 - r][p] { self.dev[d].bad[r][p] = true; lg!(self, "place {} of ring {} of device {} takes no write", p, r, d); } } }
        for i in 0..self.g.s {
            if self.g.exh { self.power(!0); self.salt = (i as u64 + 1) << 32; self.tok = 0; let st = self.state(); self.salt ^= st & 0xffff_ffff_0000_0000; let ph = { use std::hash::{Hash, Hasher}; let mut h = std::collections::hash_map::DefaultHasher::new(); self.c.out.hash(&mut h); h.finish() }; let cost: u32 = self.c.out.iter().map(|x| if x.0 > 0 { x.2 } else { 0 }).sum(); let p = SEEN.with(|s| { let mut s = s.borrow_mut(); match s.get(&(st, i)) { Some(&(c, q)) if c <= cost && q != ph => true, _ => { s.insert((st, i), (cost, ph)); false } } }); if p { self.pruned = true; return; } }
            let nd = self.dev.len(); let lab: Vec<Dv> = (0..nd).filter(|&d| self.dev[d].label && self.dev[d].member).collect(); let m = lab.len(); let allm = lab.iter().fold(0u32, |a, &d| a | 1 << d);
            let mut pres = allm;
            if self.g.pmode == 1 { let k = self.c.pick((1usize << m) - 1); let k = (1usize << m) - 1 - k; pres = lab.iter().enumerate().filter(|(j, _)| k >> j & 1 == 1).fold(0, |a, (_, &d)| a | 1 << d); }
            else { match self.c.w(&[5, 4, 2, 3]) { 0 => {} 1 => { let k = self.c.pick(m); pres &= !(1 << lab[k]); } 2 => { let k = self.c.pick(m); pres = 1 << lab[k]; } _ => { pres = 0; for &d in &lab { if self.c.pick(2) == 0 { pres |= 1 << d; } } } } }
            if pres == 0 { pres = allm; }
            if self.c.ch(self.g.unr) { let k = self.c.pick(m); let d = lab[k]; let r = self.c.pick(2); let p = self.c.pick(self.g.rs); self.dev[d].unr[r][p] = true; lg!(self, "place {} of ring {} of device {} cannot be read", p, r, d); }
            if self.c.ch(self.g.rot) { let k = self.c.pick(m); let d = lab[k]; let h = self.newest(d); if h != 0 { let hs = self.s[h].clone(); if let Some(s) = hs.rec.iter().find(|m| m.dev == d).map(|m| m.seat) { let mut pl = vec![]; for c in &hs.dt.chunks { for x in c.st.iter().filter(|x| x.0 == s) { for r in 0..c.rows { let u = if c.z { self.live(c, r, &hs.vt).0 } else { hs.vt.con.contains_key(&(c.base() + r)) || hs.v.0 == c.base() + r || hs.vt.m.0 == c.base() + r }; if u && (c.z || self.g.prof < 4) { pl.push((x.1, r, c.start)); } } } } if !pl.is_empty() { let k = self.c.pick(pl.len()); let (g, r, c) = pl[k]; self.store(d, g, r as usize, ROT); self.rotted = true; lg!(self, "a block of device {} can no longer be read: chunk {}, block/row {}", d, c, r); } } } }
            let away = !pres; self.power(away); let deg = match self.g.deg { 0 => false, 1 => true, _ => self.c.pick(2) == 0 };
            let res = self.session(pres, deg); if !self.found.is_empty() { return; }
            if let Err(End::Cut) = res { self.power(pres); }
            // the same devices again: never a new question, unless the fence of -o part was not finished
            let nd2 = self.dev.len(); let mut again = pres; for d in nd..nd2 { if self.dev[d].member { again |= 1 << d; } }
            if self.found.is_empty() && matches!(res, Ok(true)) { let (v, ..) = self.open(again); if v != "head" { let un = self.dev.iter().enumerate().any(|(d, x)| has(again, d) && (0..self.g.rs).any(|p| x.unr[0][p] || x.unr[1][p])); if !un { lg!(self, "the same devices again: {}", v); self.found.push(("Q the same devices are refused right after a session", v.into())); return; } } }
            let _ = i;
        }
        let nd = self.dev.len(); let all = (0..nd).filter(|&d| self.dev[d].label && self.dev[d].member).fold(0u32, |a, d| a | 1 << d); let (v, h, ro, good, pres) = self.open(all); lg!(self, "OPEN all devices: {} {} {}", v, self.nm(h), (0..nd).filter(|&d| has(pres, d) && !ro.is_empty()).map(|d| format!("{}={:?}(X {})", d, ro[d], self.nm(self.newest(d)))).collect::<Vec<_>>().join(" ")); self.check(pres, v, h, &ro, &good);
    }
}
thread_local! { static SEEN: std::cell::RefCell<HashMap<(u64, usize), (u32, u64)>> = Default::default(); }
fn run(g: &Cfg, rnd: Option<u64>, seq: Vec<u32>, nolog: bool) -> W {
    let mut w = W { c: Ch { rnd: rnd.is_some(), x: rnd.unwrap_or(1).wrapping_mul(0x9E3779B97F4A7C15) | 1, seq, out: vec![] }, g: g.clone(), dev: vec![], s: vec![], rep: vec![], may: vec![], tok: 0, log: vec![], found: vec![], time: 0, seat: 0, spare: g.spare, apart: false, evicted: vec![], rotted: false, stat: BTreeMap::new(), nolog, lost: false, salt: 0, mh: vec![], pruned: false, destroyed: vec![], told: vec![], expl: vec![] };
    if w.c.rnd { for _ in 0..4 { w.c.next(); } } w.history(); w
}
fn shrink(g: &Cfg, code: &str, seq: Vec<u32>) -> Vec<u32> {
    let bad = |s: &Vec<u32>| { SEEN.with(|s| s.borrow_mut().clear()); run(g, None, s.clone(), true).found.iter()
        .any(|f| f.0 == code) }; let mut best = seq; if !bad(&best) { return best; }
    let mut n = 0; loop { let l0 = (best.len(), best.iter().map(|&x| x as u64).sum::<u64>()); let mut size = (best.len() / 2).max(1);
        while size > 0 { let mut i = 0; while i < best.len() { let mut t = best.clone(); let e = (i + size).min(t.len()); t.drain(i..e); n += 1; if bad(&t) { best = t; } else { i += size; } if n > 30000 { return best; } } size /= 2; }
        for i in 0..best.len() { while best[i] > 0 { let mut t = best.clone(); t[i] = 0; if bad(&t) { best = t; break; } let mut t = best.clone(); t[i] -= 1; if bad(&t) { best = t; } else { break; } } }
        while best.last() == Some(&0) { best.pop(); } if (best.len(), best.iter().map(|&x| x as u64).sum::<u64>()) == l0 { return best; } }
}
fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect(); let mut g = Cfg { n: 3, prof: 3, spare: 2, s: 6, ops: 3, rs: 16, rowlim: 8, totlim: 16, gl: 64, cut: 0.05, fail: 0.02, bad: 0, unr: 0.0, rot: 0.0, wipecut: 0.0, deg: 2, part: true, pmode: 0, w: [30, 3, 40, 10, 5, 8, 12, 6, 0], extra: false, sysset: 0, f: 0, exh: false, vol: true };
    let (mut runs, mut seed, mut show, mut k, mut cap, mut secs) = (20000u64, 1u64, 1usize, 0u32, 0u64, 1e9f64); let mut only: Option<String> = None; let mut stats = false;
    for x in &a { let (n, v) = x.split_once('=').unwrap_or((x, "")); let f = || v.parse::<f64>().unwrap(); match n {
        "n" => g.n = f() as usize, "prof" => g.prof = match v { "m1" => 1, "m3" => 2, "m2" => 3, "z1" => 4, "z2" => 5, "z2w" => 6, "mix" => 7, _ => panic!() }, "spare" => g.spare = f() as usize, "s" => g.s = f() as usize, "ops" => g.ops = f() as usize, "rs" => { g.rs = f() as usize; g.rowlim = (g.rs / 2) as u32; g.totlim = g.rs as u32; } "tot" => g.totlim = f() as u32, "row" => g.rowlim = f() as u32, "gl" => g.gl = f() as usize,
        "cut" => g.cut = f(), "fail" => g.fail = f(), "bad" => g.bad = f() as usize, "unr" => g.unr = f(), "rot" => g.rot = f(), "deg" => g.deg = f() as usize, "nopart" => g.part = false, "w" => for (i, y) in v.split(',').enumerate() { g.w[i] = y.parse().unwrap(); }, "sys1" => g.sysset = 1, "novol" => g.vol = false,
        "r" => runs = f() as u64, "seed" => seed = f() as u64, "show" => show = f() as usize, "exh" => { g.exh = true; g.pmode = 1; k = f() as u32; } "cap" => cap = f() as u64, "only" => only = Some(v.into()), "stats" => stats = true, "secs" => secs = f(),
        "now" => for y in ["p1", "p2", "p4", "p5", "p6", "p6s", "p7", "p8", "p9", "durfence", "migfin", "cleanflush", "ckfree"] { g.f |= 1 << NAMES.iter().position(|q| *q == y).unwrap(); }, // the rules as they are in the text now
        _ => { let i = NAMES.iter().position(|q| *q == n).unwrap_or_else(|| panic!("{}", n)); g.f |= 1 << i; } } }
    let t0 = std::time::Instant::now(); let mut cnt: BTreeMap<&'static str, u64> = BTreeMap::new(); let mut ex: BTreeMap<&'static str, Vec<u32>> = BTreeMap::new(); let mut st: BTreeMap<&'static str, u64> = BTreeMap::new(); let mut total = 0u64; let mut complete = "";
    let mut note = |w: &W, cnt: &mut BTreeMap<&'static str, u64>, ex: &mut BTreeMap<&'static str, Vec<u32>>| { let mut seen = vec![]; for f in &w.found { if seen.contains(&f.0) { continue; } seen.push(f.0); *cnt.entry(f.0).or_insert(0) += 1; let s: Vec<u32> = w.c.out.iter().map(|x| x.0).collect(); let e = ex.entry(f.0).or_insert_with(|| s.clone()); if s.len() < e.len() { *e = s; } } for (k, v) in &w.stat { *st.entry(k).or_insert(0) += v; } };
    if !g.exh { for i in seed..seed + runs { let w = run(&g, Some(i), vec![], true); total += 1; note(&w, &mut cnt, &mut ex); if i % 256 == 0 && t0.elapsed().as_secs_f64() > secs { break; } } }
    else { SEEN.with(|s| s.borrow_mut().clear()); let mut seq: Vec<u32> = vec![]; complete = " COMPLETE"; loop {
        let w = run(&g, None, seq.clone(), true); total += 1; note(&w, &mut cnt, &mut ex); let o = &w.c.out; // next list of choices with at most k that cost
        let mut cost: Vec<u32> = vec![0]; for x in o { cost.push(cost.last().unwrap() + if x.0 > 0 { x.2 } else { 0 }); }
        let mut nx = None; for i in (0..o.len()).rev() { if o[i].0 + 1 < o[i].1 && cost[i] + o[i].2 <= k { let mut s: Vec<u32> = o[..i].iter().map(|x| x.0).collect(); s.push(o[i].0 + 1); nx = Some(s); break; } }
        match nx { Some(s) => seq = s, None => break } if (cap > 0 && total >= cap) || (total % 256 == 0 && t0.elapsed().as_secs_f64() > secs) { complete = " NOT COMPLETE"; break; } } }
    println!("## {} | {} histories{} | {:.1} s", a.join(" "), total, complete, t0.elapsed().as_secs_f64());
    for (k, v) in &cnt { println!("  {:8} {}", v, k); } if cnt.is_empty() { println!("  no fault found"); }
    if stats { println!("  reached: {}", st.iter().map(|(k, v)| format!("{} {}", k, v)).collect::<Vec<_>>().join(", ")); }
    if g.exh { println!("  different states at the start of a session: {}", SEEN.with(|s| s.borrow().len())); }
    if show > 0 { for (c, s) in &ex { if let Some(o) = &only { if !c.starts_with(o.as_str()) { continue; } } let b = shrink(&g, c, s.clone()); SEEN.with(|s| s.borrow_mut().clear()); let w = run(&g, None, b, false); println!("== {} : {}", c, w.found.iter().find(|f| f.0 == *c).map_or("", |f| &f.1)); for l in &w.log { println!("   {}", l); } } }
}
