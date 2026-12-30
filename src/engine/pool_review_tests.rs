// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Random sessions on degraded pools with everything a volume can do:
//! overwrites, preallocation, clones, snapshots, attributes, compression,
//! encrypted subvolumes, batches, failing members, power cuts, rebuilds and
//! replacements.

use super::super::super::crypt::SlotKey;
use super::super::super::crypt_store_tests::create_enc_root;
use super::super::super::format::WITH_LZ4;
use super::super::super::fs::RECLAIM_ITEMS_PER_TXN;
use super::super::super::pool_test_help::pool_with;
use super::super::super::send::{ReceiveOptions, SendOptions};
use super::*;

const PUNCH: u32 = 0x02 | 0x01;
const KEEP: u32 = 0x01;
const ZERO: u32 = 0x10;

#[derive(Clone, Default, PartialEq, Eq)]
struct File {
    data: Vec<u8>,
    attr: Option<Vec<u8>>,
}
type Tree = BTreeMap<String, File>;

#[derive(Clone, Default, PartialEq, Eq)]
struct State {
    main: Tree,
    snaps: BTreeMap<String, Tree>,
}

struct Run {
    p: Profile,
    lost: usize,
    batched: bool,
    enc: Option<(u64, SlotKey)>,
    /// By their seats, also those that were removed.
    disks: BTreeMap<usize, FaultDisk>,
    /// Those whose seat another one got, or that did not become members.
    others: Vec<FaultDisk>,
    cut: Rc<core::cell::Cell<bool>>,
    /// Members that were not current when last seen.
    away: BTreeSet<usize>,
    /// What a mount may show: the last durable state, and those after it.
    allowed: Vec<State>,
    now: State,
    time: u32,
    story: Vec<String>,
    seed: u64,
    n: usize,
    /// A receive may have been cut off.
    partial: bool,
}

/// A failure of any kind tells what led to it.
impl Drop for Run {
    fn drop(&mut self) {
        if std::thread::panicking() {
            std::println!(
                "story of seed {:#x}\n  {}",
                self.seed,
                self.story.join("\n  ")
            );
        }
    }
}

type Vol7 = Vol;

fn read_tree(v: &mut Vol7) -> Result<Tree> {
    let root = v.root()?;
    let mut out = Tree::new();
    let mut cookie = 0;
    loop {
        let list = v.readdir(root, cookie, 64)?;
        let Some(last) = list.last() else { break };
        cookie = last.next;
        for e in &list {
            let f = v.lookup(root, &e.name)?;
            let size = v.getattr(f)?.size as usize;
            let mut data = vec![0u8; size];
            let mut at = 0;
            while at < size {
                let n = v.read_at(f, at as u64, &mut data[at..])?;
                assert!(n > 0, "short read");
                at += n;
            }
            let attr = match v.get_xattr(f, b"user.a") {
                Ok(a) => Some(a),
                Err(NxfsError::NoData) => None,
                Err(e) => return Err(e),
            };
            let name = String::from_utf8(e.name.clone()).unwrap();
            out.insert(name, File { data, attr });
        }
    }
    Ok(out)
}

impl Run {
    fn fail(&self, what: &str) -> ! {
        panic!(
            "seed {:#x} {} batched {} enc {}: {what}",
            self.seed,
            self.p.name,
            self.batched,
            self.enc.is_some(),
        )
    }

    fn unlock(&self, v: &mut Vol7) {
        if let Some((id, key)) = &self.enc {
            v.crypt_unlock(*id, key)
                .and_then(|()| v.select_subvol(*id))
                .unwrap_or_else(|e| self.fail(&format!("unlock {e:?}")));
        }
    }

    fn observe(&self, v: &mut Vol7) -> Result<State> {
        let main = read_tree(v)?;
        let mut snaps = BTreeMap::new();
        if self.enc.is_none() {
            let cur = v.selected_subvol();
            for s in v.list_subvols()? {
                if s.id == cur || s.deleting {
                    continue;
                }
                v.select_subvol(s.id)?;
                let t = read_tree(v)?;
                snaps.insert(String::from_utf8(s.name.clone()).unwrap(), t);
                v.select_subvol(cur)?;
            }
        }
        Ok(State { main, snaps })
    }

    fn differs(a: &State, b: &State) -> String {
        let mut out = String::new();
        let mut tree = |n: &str, a: &Tree, b: &Tree| {
            for k in a.keys().chain(b.keys()).collect::<BTreeSet<_>>() {
                if a.get(k) != b.get(k) {
                    let l =
                        |f: Option<&File>| f.map(|f| (f.data.len(), f.attr.as_ref().map(Vec::len)));
                    let at = a
                        .get(k)
                        .zip(b.get(k))
                        .and_then(|(x, y)| x.data.iter().zip(&y.data).position(|(p, q)| p != q));
                    out += &format!(
                        " {n}/{k}: {:?} vs {:?} first {at:?};",
                        l(a.get(k)),
                        l(b.get(k))
                    );
                }
            }
        };
        tree("", &a.main, &b.main);
        for k in a
            .snaps
            .keys()
            .chain(b.snaps.keys())
            .collect::<BTreeSet<_>>()
        {
            let e = Tree::new();
            if a.snaps.contains_key(k) != b.snaps.contains_key(k) {
                tree(&format!("snapshot only once {k}"), &e, &e);
            }
            tree(
                k,
                a.snaps.get(k).unwrap_or(&e),
                b.snaps.get(k).unwrap_or(&e),
            );
        }
        out
    }

    fn live(&self, v: &mut Vol7) {
        match self.observe(v) {
            Ok(s) if s == self.now => {}
            Ok(s) => self.fail(&format!(
                "live content differs:{}",
                Self::differs(&self.now, &s)
            )),
            // (The cut may come at a read.)
            Err(_) if self.cut.get() => {}
            Err(e) => self.fail(&format!("live read {e:?}")),
        }
    }

    fn whole(&self, v: &mut Vol7, scrub: bool) {
        let r = v.check();
        if !r.ok() {
            self.fail(&format!("check {:#?}", r.problems));
        }
        if scrub {
            match v.scrub() {
                Ok(s) if s.bad == 0 && s.unrecoverable == 0 => {}
                s => self.fail(&format!("scrub {s:?}")),
            }
        }
    }

    fn online(v: &Vol7) -> BTreeSet<usize> {
        let on = v.members().iter().filter(|m| m.is_online());
        on.map(|m| usize::from(m.seat)).collect()
    }

    /// A new device that did not become a member is forgotten.
    fn not_a_member(&mut self, v: &Vol7) {
        let next = usize::from(v.store.dev.next_seat().unwrap());
        self.disks.retain(|&seat, _| seat < next);
    }

    /// Mount `devs`. A device can have a commit that was never reported, and those that
    /// could tell are away or replaced: then the message names the way out, and nothing
    /// that was reported is lost by it. With the replaced ones here too, if all members are
    /// (`all_here`), nobody has to ask.
    fn mount_or_go_on(
        &mut self,
        devs: Vec<FaultDisk>,
        degraded: bool,
        all_here: bool,
        stats: &mut BTreeMap<&'static str, usize>,
    ) -> Vol7 {
        let replaced = !self.others.is_empty();
        let p = match try_now(devs.clone(), self.time, degraded, None) {
            Ok(v) => return v,
            Err(PoolError::NewerElsewhere(p)) if replaced || !all_here => p,
            Err(e) => self.fail(&format!("mount {e:?}")),
        };
        self.story.push(format!("  newer elsewhere: {p:?}"));
        *stats.entry("newer elsewhere").or_default() += 1;
        if all_here {
            let all = devs.iter().chain(&self.others).map(FaultDisk::fork);
            try_now(all.collect(), self.time, degraded, None)
                .unwrap_or_else(|e| self.fail(&format!("with all old ones {e:?}")));
        }
        for d in &p.devices[1..] {
            let forks = devs.iter().map(FaultDisk::fork).collect();
            try_now(forks, self.time, degraded, Some(*d))
                .unwrap_or_else(|e| self.fail(&format!("another part {e:?}")));
        }
        try_now(devs, self.time, degraded, Some(p.devices[0]))
            .unwrap_or_else(|e| self.fail(&format!("part {e:?}")))
    }

    fn note_states(&mut self, v: &Vol7) {
        let on = Self::online(v);
        self.away = (0..self.n).filter(|i| !on.contains(i)).collect();
    }
}

/// The state of the member on a seat, if there is one.
fn seat(v: &Vol7, seat: usize) -> Option<MemberState> {
    let mut all = v.members().iter();
    all.find(|m| usize::from(m.seat) == seat).map(|m| m.state)
}

fn try_now(
    devs: Vec<FaultDisk>,
    now: u32,
    degraded: bool,
    part: Option<[u8; 16]>,
) -> core::result::Result<Vol7, PoolError> {
    let options = PoolOptions {
        degraded,
        part,
        ..PoolOptions::default()
    };
    let now = (u64::from(now), 0);
    Volume::mount_pool_with(devs, now, &MountOptions::default(), &options)
}

fn mount_now(devs: Vec<FaultDisk>, now: u32, degraded: bool) -> Vol7 {
    try_now(devs, now, degraded, None).unwrap_or_else(|e| panic!("mount: {e:?}"))
}

const NAMES: u64 = 7;

/// One call; the state after it.
fn call(
    v: &mut Vol7,
    rng: &mut Rng,
    s: &State,
    enc: bool,
    step: usize,
    pieces: bool,
) -> (String, State, Result<()>) {
    let mut n = s.clone();
    let name = format!("f{}", rng.below(NAMES));
    let op = rng.below(if enc { 11 } else { 16 });
    let off = rng.below(60_000);
    let len = 1 + rng.below(50_000);
    let mut text = format!("{step}: op {op} {name} {off} {len}");
    // Calls on more than a few extents take several transactions then.
    v.set_reclaim_items_per_txn(if pieces { 4 } else { RECLAIM_ITEMS_PER_TXN })
        .unwrap();
    let r = (|| -> Result<()> {
        let root = v.root()?;
        let f = match v.lookup(root, name.as_bytes()) {
            Ok(f) => f,
            Err(NxfsError::NotFound) => {
                n.main.insert(name.clone(), File::default());
                let f = v.create(root, name.as_bytes(), 0o644)?;
                if rng.below(3) == 0 {
                    match v.set_compression(f, true) {
                        Ok(()) | Err(NxfsError::NotSupported) => {}
                        Err(e) => return Err(e),
                    }
                }
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        let size = n.main[&name].data.len();
        match op {
            0..=4 => {
                // Overwrite, aligned overwrite or append.
                let off = match op {
                    0 | 1 => off.min(size + 9000),
                    2 => off / 4096 * 4096,
                    _ => size,
                };
                if off + len > 200_000 {
                    n.main.get_mut(&name).unwrap().data.clear();
                    v.truncate(f, 0)?;
                    return Ok(());
                }
                let data = if rng.below(2) == 0 {
                    bytes(rng, len)
                } else {
                    vec![rng.next() as u8; len]
                };
                let d = &mut n.main.get_mut(&name).unwrap().data;
                d.resize(d.len().max(off + len), 0);
                d[off..off + len].copy_from_slice(&data);
                let k = v.write_at(f, off as u64, &data)?;
                assert_eq!(k, len, "short write");
            }
            5 => {
                n.main.get_mut(&name).unwrap().data.resize(off, 0);
                v.truncate(f, off as u64)?;
            }
            6 => {
                n.main.remove(&name);
                v.unlink(root, name.as_bytes())?;
            }
            7 => {
                let mode = [0, KEEP, PUNCH, ZERO, ZERO | KEEP][rng.below(5)];
                let d = &mut n.main.get_mut(&name).unwrap().data;
                if mode & KEEP == 0 {
                    d.resize(d.len().max(off + len), 0);
                }
                if mode & (0x02 | ZERO) != 0 {
                    let (a, z) = (off.min(d.len()), (off + len).min(d.len()));
                    d[a..z].fill(0);
                }
                v.fallocate(f, mode, off as u64, len as u64)?;
            }
            8 => {
                let to = format!("f{}", rng.below(NAMES));
                if to != name {
                    let x = n.main.remove(&name).unwrap();
                    n.main.insert(to.clone(), x);
                    v.rename(root, name.as_bytes(), root, to.as_bytes(), 0)?;
                }
            }
            9 | 10 => {
                let k = [20, 700, 9000, 30_000][rng.below(4)];
                let value = bytes(rng, k);
                n.main.get_mut(&name).unwrap().attr = Some(value.clone());
                v.set_xattr(f, b"user.a", &value, 0)?;
            }
            11 | 12 => {
                let to = format!("f{}", rng.below(NAMES));
                let (a, b) = (off / 4096 * 4096, rng.below(20) * 4096);
                if to == name || !n.main.contains_key(&to) || a >= size || b + len > 200_000 {
                    return Ok(());
                }
                let t = v.lookup(root, to.as_bytes())?;
                let k = len.min(size - a);
                let src = n.main[&name].data[a..a + k].to_vec();
                let d = &mut n.main.get_mut(&to).unwrap().data;
                d.resize(d.len().max(b + k), 0);
                d[b..b + k].copy_from_slice(&src);
                text += &format!(" to {to}");
                // (On a full volume it can be shorter: what is done by then stays, and
                // who goes on gets the rest or hears why not.)
                let mut done = 0;
                while done < k as u64 {
                    let (from, to) = (a as u64 + done, b as u64 + done);
                    let got = v.clone_range(f, from, t, to, len as u64 - done)?;
                    assert!(got > 0 && got <= k as u64 - done, "clone length");
                    done += got;
                }
            }
            13 | 14 => {
                let snap = format!("s{}", rng.below(3));
                if n.snaps.remove(&snap).is_some() {
                    let id = v.list_subvols()?;
                    let id = id
                        .iter()
                        .find(|x| !x.deleting && x.name == snap.as_bytes())
                        .unwrap()
                        .id;
                    v.delete_subvol(id)?;
                } else {
                    n.snaps.insert(snap.clone(), n.main.clone());
                    v.snapshot(snap.as_bytes(), rng.below(3) > 0)?;
                }
            }
            _ => {
                // A copy of a read-only snapshot by send and receive.
                let from = v.list_subvols()?;
                let from = from
                    .iter()
                    .find(|x| !x.deleting && x.read_only && x.name.starts_with(b"s"));
                let to = String::from("r0");
                if let Some(old) = n.snaps.remove(&to) {
                    let _ = old;
                    let id = v.list_subvols()?;
                    let id = id
                        .iter()
                        .find(|x| !x.deleting && x.name == to.as_bytes())
                        .unwrap()
                        .id;
                    v.delete_subvol(id)?;
                } else if let Some(x) = from {
                    let mut out: Vec<u8> = Vec::new();
                    v.send(x.id, None, &SendOptions::new(), &mut out)?;
                    let opts = ReceiveOptions::new().with_name(to.clone().into_bytes());
                    let t = n.snaps[&String::from_utf8(x.name.clone()).unwrap()].clone();
                    n.snaps.insert(to, t);
                    v.receive(&mut &out[..], &opts)?;
                }
            }
        }
        Ok(())
    })();
    (text, n, r)
}

fn all_profiles() -> Vec<(Profile, usize)> {
    let mut out = redundant();
    for (name, profile, members) in [
        ("raidz2 on 5", PROFILE_RAIDZ2, 5),
        ("mirror3 on 4", PROFILE_MIRROR3, 4),
    ] {
        let p = Profile {
            name,
            profile,
            members,
        };
        out.push((p, 2));
    }
    out
}

fn story(seed: u64, stats: &mut BTreeMap<&'static str, usize>) {
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let list = all_profiles();
    let (p, lost) = list[rng.below(list.len() as u64)].clone();
    let batched = rng.below(2) == 0;
    let enc = rng.below(4) == 0;
    let n = p.members;
    let disks = FaultDisk::group(n, MEMBER_BLOCKS);
    let options = if rng.below(2) == 0 { WITH_LZ4 } else { 0 };
    let mut v = pool_with(disks.clone(), p.profile, options);
    let enc = enc.then(|| create_enc_root(&mut v, b"enc", 0x31, 77));
    let mut r = Run {
        p,
        lost,
        batched,
        enc,
        cut: Rc::clone(&disks[0].cut),
        disks: disks.into_iter().enumerate().collect(),
        others: Vec::new(),
        away: BTreeSet::new(),
        allowed: vec![State::default()],
        now: State::default(),
        time: 1000,
        story: Vec::new(),
        seed,
        n,
        partial: false,
    };
    r.unlock(&mut v);
    v.sync().unwrap();
    let mut step = 0;
    for session in 0..6 {
        if batched {
            v.set_durability(Durability::Batched {
                max_dirty_nodes: [30, 100_000][rng.below(2)],
            })
            .unwrap_or_else(|e| r.fail(&format!("batched {e:?}")));
        }
        // Until its first commit a session decides nothing: the commit that was
        // cut off can still come back with the member that has it.
        let first = v.store.generation();
        let mut fault: Option<usize> = None;
        let mut broken = v.is_read_only();
        let mut clean = false;
        for _ in 0..rng.below(20) {
            if broken {
                break;
            }
            step += 1;
            if rng.below(8) == 0 && r.away.len() < r.lost && fault.is_none() {
                let on: Vec<usize> = (0..r.n).filter(|i| !r.away.contains(i)).collect();
                let m = on[rng.below(on.len() as u64)];
                let f = [Fault::Write, Fault::Flush, Fault::Vanish, Fault::PowerCut][rng.below(4)];
                let at = if f == Fault::Flush {
                    rng.below(6)
                } else {
                    rng.below(90)
                };
                r.disks[&m].arm(f, at);
                let full = rng.below(4) == 0;
                r.disks[&m].arm.borrow_mut().full = full;
                if rng.below(4) == 0 {
                    let n = rng.below(6);
                    let mut arm = r.disks[&m].arm.borrow_mut();
                    *arm = Arm {
                        slots: Some(n),
                        ..Arm::default()
                    };
                    r.story
                        .push(format!("{step}: cut after slot {n} on {m}, not:"));
                }
                r.story
                    .push(format!("{step}: arm {f:?} on {m} at {at} full {full}"));
                r.away.insert(m);
                fault = Some(m);
            }
            let cut_before = r.away.clone();
            let armed = fault.is_some();
            match rng.below(14) {
                0 | 1 => {
                    let k = 1 + rng.below(400) as u64;
                    r.story.push(format!("{step}: rebuild {k}"));
                    // The batch before it is committed.
                    let e = v.rebuild(k);
                    let out = absent(&v).iter().any(|x| x.1 == MemberFault::Failed);
                    if e.is_err() && !armed && !out {
                        r.fail(&format!("rebuild {e:?}"));
                    }
                    if e.is_err() {
                        r.story.push(format!("   {e:?}"));
                        broken = v.changes_lost() || r.cut.get();
                    } else if v.store.generation() != first {
                        r.allowed = vec![r.now.clone()];
                    }
                }
                2 => {
                    r.story.push(format!("{step}: sync"));
                    match v.sync() {
                        Ok(()) if v.store.generation() == first => {}
                        Ok(()) => r.allowed = vec![r.now.clone()],
                        Err(e) if armed => {
                            r.story.push(format!("   {e:?}"));
                            broken = true;
                        }
                        Err(e) => r.fail(&format!("sync {e:?}")),
                    }
                }
                3 if !armed => {
                    r.story.push(format!("{step}: scrub"));
                    v.sync().unwrap_or_else(|e| r.fail(&format!("sync {e:?}")));
                    r.allowed = vec![r.now.clone()];
                    r.whole(&mut v, true);
                }
                _ => {
                    let e = r.enc.is_some();
                    let pieces = !armed && rng.below(2) == 0;
                    let (text, after, res) = call(&mut v, &mut rng, &r.now, e, step, pieces);
                    let touched = match text.split_once(" to ") {
                        Some((_, to)) => to.to_string(),
                        None => text.split(' ').nth(3).unwrap().to_string(),
                    };
                    r.story.push(text);
                    match res {
                        Ok(()) => {
                            r.now = after.clone();
                            if !r.batched {
                                r.allowed.clear(); // durable at once
                            }
                            r.allowed.push(after);
                        }
                        Err(NxfsError::NoSpace) => {
                            *stats.entry("nospace").or_default() += 1;
                            r.story.push(String::from("   no space"));
                            match r.observe(&mut v) {
                                Ok(s) => {
                                    // A write may be done in part; nothing
                                    // else changes.
                                    let mut a = s.clone();
                                    let mut b = r.now.clone();
                                    let f = touched.as_str();
                                    if ["op 0", "op 1", "op 2", "op 3", "op 4", "op 7", " to "]
                                        .iter()
                                        .any(|x| r.story[r.story.len() - 2].contains(x))
                                    {
                                        a.main.remove(f);
                                        b.main.remove(f);
                                    }
                                    if a != b {
                                        r.fail(&format!(
                                            "a failed call left something:{}",
                                            Run::differs(&b, &a)
                                        ));
                                    }
                                    r.now = s.clone();
                                    r.allowed.push(s);
                                }
                                Err(e) if armed => {
                                    r.story.push(format!("   {e:?}"));
                                    broken = true;
                                }
                                Err(e) => r.fail(&format!("after no space {e:?}")),
                            }
                        }
                        Err(e) if armed => {
                            // Its slot may have landed before the error.
                            r.story.push(format!("   {e:?}"));
                            r.allowed.push(after);
                            r.partial = true;
                            broken = true;
                        }
                        Err(e) => r.fail(&format!("call {e:?}")),
                    }
                }
            }
            if broken || r.cut.get() {
                broken = true;
                if r.cut.get() {
                    r.story.push(String::from("   power cut"));
                    r.away = cut_before;
                }
                break;
            }
            if fault.is_some_and(|m| r.disks[&m].fired() && state(&v, m) != MemberState::Online) {
                r.story.push(String::from("   (dropped)"));
                fault = None;
            }
            if fault.is_none() {
                r.note_states(&v);
                r.live(&mut v);
                if r.cut.get() {
                    r.story.push(String::from("   power cut at a read"));
                    r.away = cut_before;
                    broken = true;
                    break;
                }
            }
        }
        let armed = fault.is_some();
        let was_ro = v.is_read_only();
        let was_away = r.away.clone();
        if broken && !was_ro {
            *stats.entry("broken").or_default() += 1;
            if !r.cut.get() && !r.disks.values().any(|d| d.arm.borrow().kind.is_some()) {
                *stats.entry("broken by one fault").or_default() += 1;
            }
        }
        if !broken && rng.below(2) == 0 {
            r.story.push(String::from("unmount"));
            match v.unmount() {
                Ok(_) => {
                    clean = true;
                    r.allowed = vec![r.now.clone()];
                }
                Err(e) if armed => r.story.push(format!("   {e:?}")),
                Err(e) => r.fail(&format!("unmount {e:?}")),
            }
        } else {
            r.story.push(String::from("cut"));
            drop(v);
        }
        if armed {
            // It may have failed in the unmount.
            r.away = was_away;
        }
        let keep = rng.below(2) == 0;
        for d in r.disks.values().chain(&r.others) {
            d.power_cut(&mut rng, keep);
        }
        // Which members are there now.
        let disks: Vec<_> = r.disks.values().cloned().collect();
        let mut members = restarted(&disks);
        for (m, disk) in members.iter_mut().enumerate() {
            if r.away.contains(&m) {
                if rng.below(2) == 0 {
                    *disk = None;
                }
            } else if r.away.len() < r.lost && rng.below(4) == 0 {
                r.away.insert(m);
                *disk = None;
            }
        }
        r.time += 1;
        let degraded = rng.below(3) > 0;
        let absent_now: Vec<usize> = (0..r.n).filter(|&m| members[m].is_none()).collect();
        r.story.push(format!(
            "session {session} mount without {absent_now:?} degraded {degraded} (not current {:?}, clean {clean})",
            r.away
        ));
        let devs = here(&members);
        let replace = !absent_now.is_empty() && rng.below(3) == 0;
        let degraded_now = degraded || replace;
        let mut with_old = None;
        if !r.others.is_empty() && rng.below(3) == 0 {
            // Those that were replaced come back.
            let mut all = devs.clone();
            all.extend(here(&restarted(&r.others)));
            match try_now(all, r.time, degraded_now, None) {
                Ok(v) => with_old = Some(v),
                // (One has a commit more than was reported, and who else had it is away:
                // POOLS 5, "newer elsewhere".)
                Err(PoolError::NewerElsewhere(_)) if !absent_now.is_empty() => {
                    r.story.push(String::from("  not with the old ones"));
                    *stats.entry("not with old ones").or_default() += 1;
                }
                Err(e) => r.fail(&format!("mount with old ones: {e:?}")),
            }
        }
        let all_here = absent_now.is_empty();
        v = with_old.unwrap_or_else(|| r.mount_or_go_on(devs, degraded_now, all_here, stats));
        if replace {
            let m = absent_now[rng.below(absent_now.len() as u64)];
            r.story.push(format!("  replacing {m}"));
            let d = FaultDisk::new_with_cut(MEMBER_BLOCKS, Rc::clone(&r.cut));
            let old = r.disks.insert(m, d.clone());
            r.others.extend(old);
            v.replace_member(m as u16, d, [r.time as u8; 16])
                .unwrap_or_else(|e| r.fail(&format!("replace {e:?}")));
        }
        for (m, why) in absent(&v) {
            if why == MemberFault::Failed {
                r.fail(&format!("member {m} is out"));
            }
        }
        r.note_states(&v);
        r.story
            .push(format!("  states {:?} ro {}", states(&v), v.is_read_only()));
        r.unlock(&mut v);
        let s = r
            .observe(&mut v)
            .unwrap_or_else(|e| r.fail(&format!("read {e:?}")));
        let mut like = s.clone();
        if r.partial {
            like.snaps.remove("r0");
            for a in &mut r.allowed {
                a.snaps.remove("r0");
            }
        }
        if !r.allowed.contains(&like) {
            let last = r.allowed.last().unwrap().clone();
            r.fail(&format!(
                "one of {} states expected; from the last:{}",
                r.allowed.len(),
                Run::differs(&last, &s)
            ));
        }
        r.now = s;
        r.whole(&mut v, true);
        if v.is_read_only() {
            *stats.entry("read-only").or_default() += 1;
            continue;
        }
        *stats.entry("writable").or_default() += 1;
        if !r.away.is_empty() {
            *stats.entry("writable, degraded").or_default() += 1;
        }
        // Something durable, so that only this state is left; or not, and this
        // session may end before its first commit.
        if rng.below(2) == 0 {
            r.story.push(String::from("  no commit yet"));
            continue;
        }
        r.partial = false;
        let root = v.root().unwrap();
        let name = format!("t{session}");
        let done = v
            .create(root, name.as_bytes(), 0o644)
            .and_then(|_| v.sync());
        match done {
            Ok(()) => {
                r.now.main.insert(name, File::default());
                r.allowed = vec![r.now.clone()];
            }
            // (Without -o degraded a pool with few whole chunks is full early.)
            Err(NxfsError::NoSpace) if !degraded && !r.away.is_empty() => r.live(&mut v),
            Err(e) => r.fail(&format!("first commit {e:?}")),
        }
    }
    // The end: everything is there, rebuilt, and good without any `lost`.
    drop(v);
    for d in r.disks.values().chain(&r.others) {
        d.power_cut(&mut rng, true);
    }
    let disks: Vec<_> = r.disks.values().cloned().collect();
    r.time = 2000;
    let mut v = r.mount_or_go_on(here(&restarted(&disks)), false, true, stats);
    if seed.is_multiple_of(2) && !v.is_read_only() {
        // Encrypted subvolumes are rebuilt while they are locked.
        finish_rebuild(&mut v, &format!("seed {seed:#x} locked"));
        let c = v.scrub().unwrap();
        if c.bad != 0 || c.unrecoverable != 0 {
            r.fail(&format!("scrub while locked {c:?}"));
        }
    }
    r.unlock(&mut v);
    let s = r.observe(&mut v).unwrap();
    if !r.allowed.contains(&s) && !r.partial {
        r.fail("last mount: another state");
    }
    r.now = s;
    r.story.push(format!("end: {:?}", states(&v)));
    if !v.is_read_only() {
        let context = format!("seed {seed:#x} {}", r.p.name);
        finish_rebuild(&mut v, &context);
    }
    r.note_states(&v);
    if !r.away.is_empty() {
        r.fail("not whole at the end");
    }
    r.live(&mut v);
    r.whole(&mut v, true);
    let members = devices(&v);
    drop(v);
    for a in 0..r.n {
        for b in 0..r.n {
            if a > b || r.lost == 1 && a != b {
                continue;
            }
            let mut some = members.clone();
            some[a] = None;
            some[b] = None;
            let mut v = Volume::mount_pool(here(&some), true, (2001, 0))
                .unwrap_or_else(|e| r.fail(&format!("without {a} {b}: {e:?}")));
            r.unlock(&mut v);
            r.live(&mut v);
        }
    }
    *stats.entry("done").or_default() += 1;
}

fn run_all(f: fn(u64, &mut BTreeMap<&'static str, usize>), first: u64, count: u64) {
    let mut stats = BTreeMap::new();
    let mut failed = 0;
    for seed in first..first + count {
        let r = std::panic::catch_unwind(core::panic::AssertUnwindSafe(|| f(seed, &mut stats)));
        failed += usize::from(r.is_err());
        if failed > 8 {
            break;
        }
    }
    std::println!("{stats:?} failed {failed}");
    assert_eq!(failed, 0);
}

#[test]
fn random_sessions() {
    run_all(story, 1, 60);
}

fn range() -> (u64, u64) {
    let get = |n: &str, d: u64| {
        std::env::var(n)
            .ok()
            .and_then(|x| x.parse().ok())
            .unwrap_or(d)
    };
    (get("NXFS_FIRST", 1), get("NXFS_COUNT", 2000))
}

/// Adding and removing members, and moving stripes, while members fail.
fn moving(seed: u64, stats: &mut BTreeMap<&'static str, usize>) {
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let (profile, members, width, lost) = [
        (PROFILE_MIRROR2, 3, 2, 1),
        (PROFILE_MIRROR2, 4, 2, 1),
        (PROFILE_RAIDZ1, 4, 3, 1),
        (PROFILE_MIRROR3, 4, 3, 2),
        (PROFILE_RAIDZ2, 5, 4, 2),
    ][rng.below(5)];
    let p = Profile {
        name: "moving",
        profile,
        members,
    };
    let disks = FaultDisk::group(members, MEMBER_BLOCKS);
    let cut = Rc::clone(&disks[0].cut);
    let mut v = setup_volume(&p, false, &disks);
    let empty = {
        let mut r = Run {
            p,
            lost,
            batched: rng.below(2) == 0,
            enc: None,
            disks: disks.into_iter().enumerate().collect(),
            others: Vec::new(),
            cut: Rc::clone(&cut),
            away: BTreeSet::new(),
            allowed: Vec::new(),
            now: State::default(),
            time: 1000,
            story: vec![format!("profile {profile} on {members}")],
            seed,
            n: members,
            partial: false,
        };
        r.now = r.observe(&mut v).unwrap();
        r.allowed = vec![r.now.clone()];
        r
    };
    let mut r = empty;
    let mut step = 0;
    for session in 0..6 {
        if r.batched && !v.is_read_only() {
            v.set_durability(Durability::Batched {
                max_dirty_nodes: 1000,
            })
            .unwrap();
        }
        let mut fault: Option<usize> = None;
        let calls = if v.is_read_only() { 0 } else { rng.below(10) };
        for _ in 0..calls {
            step += 1;
            let seats: Vec<u16> = v.members().iter().map(|m| m.seat).collect();
            let current = Run::online(&v);
            let gone = seats.len() - current.len();
            if fault.is_none() && gone < r.lost && rng.below(3) == 0 {
                let on: Vec<usize> = current.iter().copied().collect();
                let m = on[rng.below(on.len() as u64)];
                let f = [Fault::Write, Fault::Flush, Fault::Vanish, Fault::PowerCut][rng.below(4)];
                let at = rng.below(if f == Fault::Flush { 12 } else { 400 });
                r.disks[&m].arm(f, at);
                if rng.below(4) == 0 {
                    let n = rng.below(12);
                    let mut arm = r.disks[&m].arm.borrow_mut();
                    *arm = Arm {
                        slots: Some(n),
                        ..Arm::default()
                    };
                    r.story
                        .push(format!("{step}: cut after slot {n} on {m}, not:"));
                }
                r.story.push(format!("{step}: arm {f:?} on {m} at {at}"));
                fault = Some(m);
            }
            let res: Result<()> = match rng.below(8) {
                0 if r.disks.len() < 9 => {
                    let d = FaultDisk::new_with_cut(MEMBER_BLOCKS, Rc::clone(&cut));
                    let next = r.disks.len();
                    if fault.is_none() && rng.below(3) == 0 {
                        let f = [Fault::Write, Fault::Flush, Fault::Vanish, Fault::PowerCut]
                            [rng.below(4)];
                        d.arm(f, rng.below(if f == Fault::Flush { 6 } else { 60 }));
                        fault = Some(next);
                        r.story.push(format!("{step}: new one with {f:?}"));
                    }
                    r.story.push(format!("{step}: add"));
                    r.disks.insert(next, d.clone());
                    let got = v.add_member(d, [100 + r.disks.len() as u8 + step as u8; 16]);
                    if got.is_ok_and(|s| usize::from(s) != next) {
                        r.fail("another seat");
                    }
                    got.map(|_| ())
                }
                1..=3 => {
                    let begun = v.being_removed().first().copied();
                    let m = begun.unwrap_or(seats[rng.below(seats.len() as u64)]);
                    if seats.len() <= width {
                        Ok(())
                    } else if begun.is_some() && rng.below(5) == 0 {
                        r.story.push(format!("{step}: keep {m}"));
                        v.keep_member(m)
                    } else {
                        let calls = [2, 10, 1000][rng.below(3)];
                        r.story.push(format!("{step}: remove {m}, {calls} calls"));
                        (0..calls)
                            .try_fold(false, |done, _| Ok(done || v.remove_member(m, 200)?.done))
                            .map(|_| ())
                    }
                }
                4 => {
                    r.story.push(format!("{step}: rebuild"));
                    v.rebuild(1 + rng.below(3000) as u64).map(|_| ())
                }
                _ => {
                    let pieces = fault.is_none() && rng.below(2) == 0;
                    let (text, after, res) = call(&mut v, &mut rng, &r.now, false, step, pieces);
                    r.story.push(text);
                    match res {
                        Err(NxfsError::NoSpace) => {}
                        _ => r.allowed.push(after.clone()),
                    }
                    if res.is_ok() {
                        r.now = after;
                        if !r.batched {
                            r.allowed = vec![r.now.clone()];
                        }
                    }
                    res
                }
            };
            match res {
                Ok(()) => {}
                Err(NxfsError::NoSpace) => {
                    r.story.push(String::from("   no space"));
                    match r.observe(&mut v) {
                        Ok(s) => {
                            r.now = s.clone();
                            r.allowed.push(s);
                        }
                        Err(_) if cut.get() => {}
                        Err(e) => r.fail(&format!("after no space {e:?}")),
                    }
                }
                Err(e) => {
                    r.story.push(format!("   {e:?} {:?}", states(&v)));
                    *stats.entry("errors").or_default() += 1;
                    if e == NxfsError::Io && fault.is_none() && gone == 0 {
                        r.fail("an error without a fault");
                    }
                    if e != NxfsError::Io && e != NxfsError::Invalid && !cut.get() {
                        r.fail("an unexpected error");
                    }
                }
            }
            if v.changes_lost() || cut.get() {
                r.partial = true;
                break;
            }
            r.not_a_member(&v);
            fault = fault.filter(|m| r.disks.contains_key(m));
            r.live(&mut v);
            if fault
                .is_some_and(|m| r.disks[&m].fired() && seat(&v, m) != Some(MemberState::Online))
            {
                r.story.push(format!("   (dropped) {:?}", states(&v)));
                fault = None;
            }
        }
        let online = Run::online(&v);
        let out = v.members().len() - online.len() + usize::from(fault.is_some());
        if !v.changes_lost() && !cut.get() && rng.below(2) == 0 {
            r.story.push(String::from("unmount"));
            match v.unmount() {
                Ok(_) => r.allowed = vec![r.now.clone()],
                Err(_) if fault.is_some() => {}
                Err(e) => r.fail(&format!("unmount {e:?}")),
            }
        } else {
            r.story.push(String::from("cut"));
            drop(v);
        }
        let keep = rng.below(2) == 0;
        for d in r.disks.values().chain(&r.others) {
            d.power_cut(&mut rng, keep);
        }
        let mut away = None;
        // Sometimes one that was current is away (if that can be read).
        if r.lost > out && rng.below(3) == 0 && !online.is_empty() {
            let on: Vec<usize> = online.iter().copied().collect();
            away = Some(on[rng.below(on.len() as u64)]);
            r.story.push(format!("  without {away:?}"));
        }
        // (Also those that were removed.)
        let devs = r.disks.iter().filter(|(m, _)| Some(**m) != away);
        let devs = devs.map(|(_, d)| d.recovered()).collect();
        r.time += 1;
        let degraded = rng.below(3) > 0;
        v = mount_now(devs, r.time, degraded);
        r.not_a_member(&v);
        r.story.push(format!(
            "session {session}: {:?} ro {} degraded {degraded}",
            states(&v),
            v.is_read_only(),
        ));
        for m in v.members() {
            if m.state == MemberState::Missing
                && (m.fault != MemberFault::Absent || Some(usize::from(m.seat)) != away)
            {
                r.fail(&format!("member {} is out: {:?}", m.seat, m.fault));
            }
        }
        let s = r
            .observe(&mut v)
            .unwrap_or_else(|e| r.fail(&format!("read {e:?}")));
        let mut like = s.clone();
        if r.partial {
            like.snaps.remove("r0");
            for a in &mut r.allowed {
                a.snaps.remove("r0");
            }
        }
        if !r.allowed.contains(&like) {
            let last = r.allowed.last().unwrap().clone();
            r.fail(&format!("another state:{}", Run::differs(&last, &like)));
        }
        r.now = s;
        r.whole(&mut v, true);
        if v.is_read_only() {
            continue;
        }
        *stats.entry("writable").or_default() += 1;
        if rng.below(2) == 0 {
            r.story.push(String::from("  no commit yet"));
            continue;
        }
        r.partial = false;
        let root = v.root().unwrap();
        let name = format!("t{session}");
        match v
            .create(root, name.as_bytes(), 0o644)
            .and_then(|_| v.sync())
        {
            Ok(()) => {
                r.now.main.insert(name, File::default());
                r.allowed = vec![r.now.clone()];
            }
            Err(NxfsError::NoSpace) => {}
            Err(e) => r.fail(&format!("first commit {e:?}")),
        }
    }
    drop(v);
    for d in r.disks.values().chain(&r.others) {
        d.power_cut(&mut rng, true);
    }
    let devs = r.disks.values().map(FaultDisk::recovered).collect();
    let mut v = mount_now(devs, 3000, false);
    let s = r.observe(&mut v).unwrap();
    if !r.allowed.contains(&s) && !r.partial {
        r.fail("last mount: another state");
    }
    r.now = s;
    finish_rebuild(&mut v, &format!("seed {seed:#x} at the end"));
    if let Some(&m) = v.being_removed().first() {
        match remove(&mut v, m) {
            Ok(_) => *stats.entry("removal resumed").or_default() += 1,
            Err(NxfsError::NoSpace) => {}
            Err(e) => r.fail(&format!("last removal {e:?}")),
        }
    }
    r.story.push(format!("end: {:?}", states(&v)));
    if v.members().iter().any(|m| !m.is_online()) {
        r.fail("not whole at the end");
    }
    r.live(&mut v);
    r.whole(&mut v, true);
    let members = devices(&v);
    drop(v);
    for a in 0..members.len() {
        for b in a..members.len() {
            if lost == 1 && a != b {
                continue;
            }
            let mut some = members.clone();
            some[a] = None;
            some[b] = None;
            let mut v = Volume::mount_pool(here(&some), true, (3001, 0))
                .unwrap_or_else(|e| r.fail(&format!("without {a} {b}: {e:?}")));
            r.live(&mut v);
        }
    }
    *stats.entry("done").or_default() += 1;
}

#[test]
fn members_come_and_go_while_others_fail() {
    run_all(moving, 1, 60);
}

#[test]
#[ignore = "long"]
fn members_come_and_go_long() {
    let (first, count) = range();
    run_all(moving, first, count);
}

#[test]
#[ignore = "long"]
fn random_sessions_long() {
    let (first, count) = range();
    run_all(story, first, count);
}
