// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Every pool call after every other one that failed half way, in one session.
//!
//! The first call meets one fault at some point of its work. The session goes on
//! with two more calls, and then the pool is mounted: as a power cut leaves it and
//! after an unmount, with all members and without each of them.

use super::super::super::crypt_store_tests::try_create_enc_root;
use super::super::super::send::{ReceiveOptions, SendOptions};
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Call {
    Write,
    Add,
    Rebuild,
    Replace(usize),
    Remove(usize),
    Scrub,
    Batch,
    Receive,
    Encrypt,
}
use Call::*;

const CALLS: [Call; 11] = [
    Write,
    Add,
    Rebuild,
    Replace(0),
    Replace(1),
    Remove(0),
    Remove(1),
    Scrub,
    Batch,
    Receive,
    Encrypt,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Start {
    Whole,
    /// Member 1 missed commits.
    Behind,
    /// Its rebuild has begun.
    Rebuilding,
}

/// A pool on disk to start from.
struct Origin {
    p: Profile,
    disks: Vec<FaultDisk>,
    want: Namespace,
    stream: Vec<u8>,
}

struct Session {
    v: Vol,
    /// All devices, also those that are no members any more, or did not become one.
    disks: Vec<FaultDisk>,
    want: Namespace,
    /// Written, but not known to be durable or lost.
    open: BTreeSet<Vec<u8>>,
    stream: Vec<u8>,
    n: usize,
    said: String,
}

/// `None`: it cannot be. (A rebuild that has only nodes to copy is done in one step.)
fn origin(p: &Profile, start: Start) -> Option<Origin> {
    let mut disks = FaultDisk::group(p.members, MEMBER_BLOCKS);
    let mut v = setup_volume(p, false, &disks);
    let mut want = Namespace::new();
    let mut rng = Rng(7);
    for i in 0..6 {
        let data = bytes(&mut rng, 20_000 + i * 30_000);
        put(&mut v, &mut want, &format!("f{i}"), data).unwrap();
    }
    let s = v.snapshot(b"snap", true).unwrap();
    let mut stream = Vec::new();
    v.send(s, None, &SendOptions::new(), &mut stream).unwrap();
    v.unmount().unwrap();
    if start != Start::Whole {
        let mut some = restarted(&disks);
        some[1] = None;
        let mut v = open(&some, true);
        for i in 2..8 {
            let data = bytes(&mut rng, 40_000);
            put(&mut v, &mut want, &format!("f{i}"), data).unwrap();
        }
        v.unmount().unwrap();
    }
    if start == Start::Rebuilding {
        let mut v = open(&restarted(&disks), true);
        let done = v.rebuild(1).unwrap().done;
        v.unmount().unwrap();
        if done {
            return None;
        }
    }
    disks = disks.iter().map(FaultDisk::fork).collect();
    Some(Origin {
        p: p.clone(),
        disks,
        want,
        stream,
    })
}

impl Session {
    fn new(o: &Origin) -> Self {
        let disks: Vec<FaultDisk> = o.disks.iter().map(FaultDisk::fork).collect();
        let v = open(&restarted(&disks), true);
        assert!(!v.is_read_only(), "{}", o.p.name);
        Self {
            v,
            disks,
            want: o.want.clone(),
            open: BTreeSet::new(),
            stream: o.stream.clone(),
            n: 0,
            said: String::new(),
        }
    }

    fn device(&self) -> FaultDisk {
        let cut = Rc::clone(&self.disks[0].cut);
        FaultDisk::new_with_cut(self.disks[0].total_blocks() as usize, cut)
    }

    /// One call; `arm` gets the devices that it can use, the new one last.
    fn call(&mut self, c: Call, arm: impl FnOnce(&[FaultDisk])) -> Result<()> {
        self.n += 1;
        let n = self.n;
        let new = self.device();
        let mut all = self.disks.clone();
        all.push(new.clone());
        arm(&all);
        let v = &mut self.v;
        let r = match c {
            Write => {
                let name = format!("w{n}");
                self.open.insert(name.clone().into_bytes());
                put(v, &mut self.want, &name, vec![n as u8; 50_000]).and_then(|()| v.sync())
            }
            Add => v.add_member(new.clone(), [0xA0 + n as u8; 16]).map(|_| ()),
            Rebuild => v.rebuild(10_000).map(|_| ()),
            Replace(m) => v
                .replace_member(m as u16, new.clone(), [0xB0 + n as u8; 16])
                .map(|_| ()),
            Remove(m) => remove(v, m as u16),
            Scrub => v.scrub().map(|_| ()),
            Batch => {
                let name = format!("b{n}");
                self.open.insert(name.clone().into_bytes());
                v.set_durability(Durability::Batched {
                    max_dirty_nodes: 1000,
                })
                .and_then(|()| put(v, &mut self.want, &name, vec![n as u8; 30_000]))
            }
            Receive => {
                let opts = ReceiveOptions::new().with_name(format!("r{n}").into_bytes());
                v.receive(&mut &self.stream[..], &opts).map(|_| ())
            }
            Encrypt => try_create_enc_root(v, format!("e{n}").as_bytes()).map(|_| ()),
        };
        if matches!(c, Add | Replace(_)) {
            self.disks.push(new);
        }
        self.said += &format!(
            "\n  {c:?}: {r:?} {:?} lost {}",
            states(&self.v),
            self.v.changes_lost()
        );
        r
    }

    /// What tells two failed sessions apart, as far as later calls go.
    fn signature(&self) -> String {
        let pool = &self.v.store.dev;
        let members: Vec<_> = pool
            .members
            .iter()
            .map(|m| (m.seat, m.state, m.fault, m.removing, m.cursor() == 0))
            .collect();
        let moves: Vec<_> = pool.moves.iter().map(|m| (m.from, m.to)).collect();
        format!(
            "{members:?} {moves:?} {} {} {} {}",
            pool.chunks.len(),
            self.v.changes_lost(),
            self.v.is_read_only(),
            self.v.batch_pending(),
        )
    }

    /// Files that are durable for sure: `synced` says that a sync has worked.
    fn settle(&mut self, synced: bool) {
        if synced {
            self.open.clear();
        }
    }
}

/// A member that only reads have missed is still counted as current.
fn has_dead(v: &Vol) -> bool {
    let devices = v.store.dev.members.iter().filter_map(|m| m.dev.as_ref());
    devices.filter(|d| d.arm.borrow().vanished).count() > 0
}

fn all_online(v: &Vol) -> bool {
    states(v).iter().all(|&s| s == MemberState::Online)
}

fn read_file(v: &mut Vol, name: &[u8]) -> Result<Vec<u8>> {
    let root = v.root()?;
    let f = v.lookup(root, name)?;
    let mut got = vec![0; v.getattr(f)?.size as usize];
    let mut n = 0;
    while n < got.len() {
        match v.read_at(f, n as u64, &mut got[n..])? {
            0 => break,
            k => n += k,
        }
    }
    got.truncate(n);
    Ok(got)
}

fn check(v: &mut Vol, want: &Namespace, open: &BTreeSet<Vec<u8>>, context: &str) {
    let sure: Namespace = want
        .iter()
        .filter(|(k, _)| !open.contains(*k))
        .map(|(k, d)| (k.clone(), d.clone()))
        .collect();
    let dead = has_dead(v);
    if dead && !all_online(v) {
        // What the others missed only the dead one has: that cannot be read, but it must
        // not be wrong.
        for (name, data) in &sure {
            let got = read_file(v, name);
            assert!(
                got == Err(NxfsError::Io) || got.as_ref() == Ok(data),
                "{context}: {name:?} is wrong"
            );
        }
        return;
    }
    same(v, &sure, context);
    let mut r = v.check();
    r.problems.retain(|p| !dead || !p.contains("unreadable"));
    assert!(r.ok(), "{context}: {:#?}", r.problems);
    if !v.batch_pending() && !dead {
        let bad = bad_copies(v);
        assert!(bad.is_empty(), "{context}: {bad:#?}");
    }
}

/// The pool on `disks`: with all devices, and without each member that is current.
/// `unsure`: the last commit has failed, and can be on some members only. The mount with all
/// of them takes it and writes it to the others, and only then one can go.
fn mounts(
    disks: &[FaultDisk],
    want: &Namespace,
    open_: &BTreeSet<Vec<u8>>,
    unsure: bool,
    context: &str,
) {
    let mount = |disks: &[FaultDisk], away: Option<usize>, context: &str| {
        let forks: Vec<FaultDisk> = disks.iter().map(FaultDisk::fork).collect();
        let d = forks.iter().enumerate().filter(|x| Some(x.0) != away);
        let d = d.map(|x| x.1.clone()).collect();
        let v = Volume::mount_pool_with(d, (3000, 0), &MountOptions::default(), &DEGRADED);
        (
            forks,
            v.unwrap_or_else(|e| panic!("{context}: mount {e:?}")),
        )
    };
    let (forks, mut v) = mount(disks, None, context);
    let after: Vec<FaultDisk> = forks.iter().map(FaultDisk::fork).collect();
    let disks = if unsure { &after } else { disks };
    assert!(!v.is_read_only(), "{context}: read-only");
    check(&mut v, want, open_, context);
    let context = &format!("{context} {:?} {:?}", states(&v), absent(&v));
    let online = |m: usize| state(&v, m) == MemberState::Online;
    let gone: Vec<usize> = (0..v.members().len()).filter(|&m| !online(m)).collect();
    for (m, member) in v.members().iter().enumerate() {
        if gone.iter().any(|&g| g != m) {
            continue;
        }
        let Some(dev) = member.dev.as_ref() else {
            continue;
        };
        let away = forks.iter().position(|d| Rc::ptr_eq(&d.image, &dev.image));
        let context = format!("{context}, without {m}");
        let (_, mut v) = mount(disks, away, &context);
        check(&mut v, want, open_, &context);
    }
    // And it can be made whole.
    for (i, (m, _)) in absent(&v).into_iter().enumerate() {
        let new = FaultDisk::group(1, MEMBER_BLOCKS).remove(0);
        let seat = v.members()[m].seat;
        v.replace_member(seat, new, [0xC0 + i as u8; 16])
            .unwrap_or_else(|e| panic!("{context}: replace {m} {e:?}"));
    }
    finish_rebuild(&mut v, context);
    put(&mut v, &mut Namespace::new(), "last", vec![1; 5000])
        .and_then(|()| v.sync())
        .unwrap_or_else(|e| panic!("{context}: write {e:?}"));
    assert!(absent(&v).is_empty(), "{context}: {:?}", absent(&v));
    check(&mut v, want, open_, context);
    let s = v.scrub().unwrap();
    assert_eq!((s.bad, s.unrecoverable), (0, 0), "{context}: {s:?}");
}

/// Where faults come: all of the first and last ones of `n`, and some between.
fn points(n: usize, dense: usize) -> Vec<usize> {
    let mut out: BTreeSet<usize> = (0..n.min(dense)).collect();
    out.extend(n.saturating_sub(dense * 3)..n);
    out.extend((0..dense).map(|i| i * n / dense));
    out.into_iter().filter(|&x| x < n).collect()
}

fn table(layouts: &[Profile], starts: &[Start], dense: usize, twins: usize, shard: &mut Shard) {
    let mut stats: BTreeMap<String, usize> = BTreeMap::new();
    let mut failed = 0;
    for p in layouts {
        for &start in starts {
            let Some(o) = origin(p, start) else { continue };
            for a in CALLS {
                // How much it does without a fault.
                let mut s = Session::new(&o);
                let mut used = Vec::new();
                let _ = s.call(a, |d| {
                    d.iter().for_each(FaultDisk::reset_counts);
                    used = d.to_vec();
                });
                let counts: Vec<_> = used
                    .iter()
                    .map(|d| {
                        [Fault::Write, Fault::Flush, Fault::Vanish].map(|f| (f, d.io_count(f)))
                    })
                    .collect();
                let mut seen: BTreeMap<String, usize> = BTreeMap::new();
                for (d, per_kind) in counts.iter().enumerate() {
                    for &(f, n) in per_kind {
                        for at in points(n, dense) {
                            let first = |s: &mut Session| s.call(a, |all| all[d].arm(f, at));
                            let mut s = Session::new(&o);
                            let r = first(&mut s);
                            let key = format!("{:?} {}", r.err(), s.signature());
                            let times = seen.entry(key).or_default();
                            *times += 1;
                            if *times > twins {
                                continue;
                            }
                            for b in CALLS {
                                for c in CALLS {
                                    if !shard.mine() {
                                        continue;
                                    }
                                    let run = || {
                                        let mut s = Session::new(&o);
                                        let _ = first(&mut s);
                                        for d in &s.disks {
                                            d.arm.borrow_mut().kind = None;
                                        }
                                        let context =
                                            format!("{} {start:?} {a:?} {f:?} {at} on {d}", p.name);
                                        one(s, b, c, &context)
                                    };
                                    let r = std::panic::catch_unwind(
                                        core::panic::AssertUnwindSafe(run),
                                    );
                                    match r {
                                        Ok(k) => *stats.entry(k).or_default() += 1,
                                        Err(_) => failed += 1,
                                    }
                                    assert!(failed < 12, "{stats:?}");
                                }
                            }
                        }
                    }
                }
                *stats.entry(format!("states after {a:?}")).or_default() += seen.len();
            }
        }
    }
    std::println!("{stats:?}");
    shard.report();
    assert_eq!(failed, 0);
}

/// Two more calls, and the mounts.
fn one(mut s: Session, b: Call, c: Call, context: &str) -> String {
    let rb = s.call(b, |_| {});
    let rc = s.call(c, |_| {});
    let lost = s.v.changes_lost();
    let context = format!("{context}, {b:?}, {c:?}:{}", s.said);
    if !lost {
        // (Reads go on also after a failure, but from the last commit.)
        let r = s.v.sync();
        s.settle(r.is_ok());
        assert!(r.is_ok() || s.v.changes_lost(), "{context}: sync {r:?}");
        check(&mut s.v, &s.want, &s.open, &context);
    }
    let cut: Vec<FaultDisk> = s.disks.iter().map(FaultDisk::fork).collect();
    mounts(&cut, &s.want, &s.open, lost, &format!("{context}\n cut"));
    if !s.v.changes_lost() {
        // (With the only current member dead, nothing can be written.)
        let may_fail = has_dead(&s.v) && !all_online(&s.v);
        let r = s.v.unmount().map(|_| ());
        assert!(
            r.is_ok() || may_fail && r == Err(NxfsError::Io),
            "{context}: unmount {r:?}"
        );
        mounts(
            &s.disks,
            &s.want,
            &s.open,
            false,
            &format!("{context}\n unmounted"),
        );
    }
    format!("{} {} lost {lost}", rb.is_ok(), rc.is_ok())
}

fn named(name: &'static str, profile: u8, members: usize) -> Profile {
    Profile {
        name,
        profile,
        members,
    }
}

#[test]
fn calls_after_a_failed_call() {
    let p = [named("mirror2 on 3", PROFILE_MIRROR2, 3)];
    // (A part of it; NXFS_SHARD=0/1 runs all.)
    let mut shard = match std::env::var("NXFS_SHARD") {
        Ok(_) => Shard::new(),
        Err(_) => Shard::nth(1, 12),
    };
    table(&p, &[Start::Whole], 2, 1, &mut shard);
}

#[test]
#[ignore]
fn calls_after_a_failed_call_long() {
    let p = [
        named("mirror2 on 2", PROFILE_MIRROR2, 2),
        named("mirror2 on 3", PROFILE_MIRROR2, 3),
        named("raidz1 on 3", PROFILE_RAIDZ1, 3),
        named("raidz1 on 4", PROFILE_RAIDZ1, 4),
    ];
    let one = std::env::var("NXFS_LAYOUT").ok();
    let p: Vec<Profile> = p
        .into_iter()
        .filter(|p| one.as_ref().is_none_or(|o| o == p.name))
        .collect();
    let starts = [Start::Whole, Start::Behind, Start::Rebuilding];
    table(&p, &starts, 6, 2, &mut Shard::new());
}

/// A replacement fails because another member has died. While the old one was out of its
/// seat, bitmaps could not be read: they can be read again now.
#[test]
fn a_replacement_that_failed_closes_no_group() {
    let p = named("raidz1 on 3", PROFILE_RAIDZ1, 3);
    let o = origin(&p, Start::Whole).unwrap();
    for (b, c) in [(Write, Encrypt), (Encrypt, Write)] {
        let mut s = Session::new(&o);
        let _ = s.call(Replace(0), |all| all[2].arm(Fault::Vanish, 0));
        for d in &s.disks {
            d.arm.borrow_mut().kind = None;
        }
        one(s, b, c, "raidz1 on 3");
    }
}

/// While a member is being rebuilt, another one dies and one is removed. If the dead one
/// cannot be spared the removal says so, and does not try again for ever.
#[test]
fn a_removal_beside_a_dead_member_ends() {
    let layouts = [
        named("mirror2 on 3", PROFILE_MIRROR2, 3),
        named("raidz1 on 4", PROFILE_RAIDZ1, 4),
    ];
    let mut errors = 0;
    for (p, start) in layouts
        .iter()
        .flat_map(|p| [(p, Start::Behind), (p, Start::Rebuilding)])
    {
        let Some(o) = origin(p, start) else { continue };
        for dead in [0, 2] {
            for seat in 0..p.members as u16 {
                for at in [0, 1, 3, 10, 40, 160] {
                    let mut s = Session::new(&o);
                    assert_eq!(s.v.store.dev.being_rebuilt(), Some(1));
                    s.disks[dead].reset_counts();
                    s.disks[dead].arm(Fault::Vanish, at);
                    errors += usize::from(remove(&mut s.v, seat).is_err());
                }
            }
        }
    }
    assert!(errors > 0);
}
