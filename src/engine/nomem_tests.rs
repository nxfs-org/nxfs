// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Memory is short, once or a few times in a row, somewhere in a repair, a
//! rebuild, a scrub, a check or a mount. That says nothing about what is on the disk: either all ends as it
//! would have without it, or the call fails, nothing that could be read before
//! is lost, and it can be done again.

use alloc::collections::BTreeSet;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

use super::crypt::SlotKey;
use super::crypt_repair_tests::fixture;
use super::crypt_store_tests::{data_refs, tamper};
use super::fallible::test_fail_allocations;
use super::format::*;
use super::fs::*;
use super::fs_tests::vol;
use super::fsck::Report;
use super::pool::{MemberState, Pool, PoolError, PoolHooks};
use super::pool_test_help as help;
use super::repair_lost_tests::{extent_leaves, scattered};
use crate::error::NxfsError;
use crate::storage::{BLOCK_SIZE, BlockDevice, ENOMEM, MemoryDisk};

type Dev = core::result::Result<(), i32>;

/// What fails for lack of memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum What {
    Alloc,
    Read,
    Write,
    Flush,
}
use What::*;

/// The call of this kind that fails, counted from now on, and how many do: this
/// one and the next ones. (Never one of the first kind: `hit`.)
type Arm = Rc<RefCell<Option<(What, usize, usize)>>>;

std::thread_local! {
    /// How many calls or allocations in a row fail.
    static TIMES: Cell<usize> = const { Cell::new(1) };
}
/// With one failure, code that tries another copy gets that. With these, both are
/// not there.
const ROW: usize = 6;

/// A device without memory for one of its calls. Clones are the same device.
#[derive(Clone)]
struct Short {
    disk: Rc<RefCell<MemoryDisk>>,
    arm: Arm,
    /// Written since the last flush.
    dirty: Rc<Cell<bool>>,
    /// It takes nothing any more, for another reason.
    dead: Rc<Cell<bool>>,
    /// It takes no block, but a flush is good.
    full: Rc<Cell<bool>>,
}

impl Short {
    fn new(disk: &MemoryDisk, arm: &Arm) -> Self {
        Short {
            disk: Rc::new(RefCell::new(disk.clone())),
            arm: Rc::clone(arm),
            dirty: Rc::default(),
            dead: Rc::default(),
            full: Rc::default(),
        }
    }

    fn hit(&self, what: What) -> Dev {
        let mut arm = self.arm.borrow_mut();
        if let Some((w, left, times)) = arm.as_mut()
            && *w == what
        {
            *left = left.saturating_sub(1);
            if *left == 0 && *times > 0 {
                *times -= 1;
                return Err(ENOMEM);
            }
        }
        Ok(())
    }

    fn alive(&self) -> Dev {
        if self.dead.get() { Err(5) } else { Ok(()) }
    }
}

impl BlockDevice for Short {
    fn read_block(&self, b: u64, buf: &mut [u8; BLOCK_SIZE]) -> Dev {
        self.hit(Read)?;
        self.disk.borrow().read_block(b, buf)
    }
    fn write_block(&mut self, b: u64, buf: &[u8; BLOCK_SIZE]) -> Dev {
        self.hit(Write)?;
        self.alive()?;
        if self.full.get() {
            return Err(5);
        }
        self.dirty.set(true);
        self.disk.borrow_mut().write_block(b, buf)
    }
    fn total_blocks(&self) -> u64 {
        self.disk.borrow().total_blocks()
    }
    fn flush(&mut self) -> Dev {
        self.hit(Flush)?;
        self.alive()?;
        self.dirty.set(false);
        Ok(())
    }
}

/// Never reached, to count the calls.
const NEVER: usize = usize::MAX;

/// Run `f` with the `n`-th thing of this kind failing. Returns also how many
/// were left until then (0: it failed).
fn short_of<T>(arm: &Arm, what: What, n: usize, f: impl FnOnce() -> T) -> (T, usize) {
    let times = TIMES.get();
    if what == Alloc {
        test_fail_allocations(n, times);
    } else {
        *arm.borrow_mut() = Some((what, n, times));
    }
    let r = f();
    let left = match what {
        Alloc => test_fail_allocations(0, 0),
        _ => arm.borrow_mut().take().map_or(0, |a| a.1),
    };
    (r, left)
}

/// Which of `total` calls fail, one in each run: the first ones, and others all
/// over the rest. `NXFS_NOMEM_ALL=1` takes each.
fn points(total: usize, most: usize) -> Vec<usize> {
    let most = if std::env::var_os("NXFS_NOMEM_ALL").is_some() {
        total
    } else {
        most
    };
    if total <= most {
        return (1..=total).collect();
    }
    let first = most / 4;
    let rest = most - first;
    let mut out: Vec<usize> = (1..=first).collect();
    out.extend((0..rest).map(|i| first + 1 + i * (total - first - 1) / rest));
    out
}

/// A file: subvolume, name in its root directory, inode, content.
type File = (u64, Vec<u8>, InodeRef, Vec<u8>);

/// Stands for the name of a file in `readable`.
const NAME: usize = usize::MAX;

/// What can be read of `files`: blocks (file, block), and names (file, `NAME`).
/// What can be read must be right.
fn readable<D: BlockDevice>(
    v: &mut Volume<D>,
    files: &[File],
    ctx: &str,
) -> BTreeSet<(usize, usize)> {
    let mut out = BTreeSet::new();
    for (i, (sv, name, f, data)) in files.iter().enumerate() {
        for (k, want) in data.chunks(BLOCK).enumerate() {
            let mut b = vec![0xee; want.len()];
            if v.read_at_in(*sv, *f, (k * BLOCK) as u64, &mut b) == Ok(want.len()) {
                assert!(b == want, "{ctx}: file {i} block {k} is wrong");
                out.insert((i, k));
            }
        }
        if v.select_subvol(*sv).is_ok()
            && let Ok(root) = v.root()
            && v.lookup(root, name) == Ok(*f)
        {
            out.insert((i, NAME));
        }
    }
    v.select_subvol(FIRST_SUBVOL).unwrap();
    out
}

/// What a complete check found, without the numbers: a repair that was tried
/// twice uses other blocks.
fn findings(r: &Report) -> BTreeSet<String> {
    assert!(!r.no_memory);
    let plain = |p: &String| p.replace(|c: char| c.is_ascii_digit(), "");
    r.problems.iter().map(plain).collect()
}

/// A damaged volume, and how to repair it.
struct Case {
    name: String,
    disk: MemoryDisk,
    files: Vec<File>,
    key: Option<(u64, SlotKey)>,
    opts: RepairOptions,
}

fn few_nodes() -> MountOptions {
    MountOptions {
        reclaim_on_request: true,
        cache_limit: 8,
        ..MountOptions::default()
    }
}

impl Case {
    fn mount(&self, dev: Short, now: u64, ctx: &str) -> Volume<Short> {
        let mut v = Volume::mount_with(dev, false, (now, 0), &few_nodes())
            .unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
        if let Some((enc, key)) = &self.key {
            v.crypt_unlock(*enc, key)
                .unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
        }
        v
    }

    fn sweep(&self, kinds: &[(What, usize)]) {
        let arm = Arm::default();
        let mut v = self.mount(Short::new(&self.disk, &arm), 3000, &self.name);
        let before = readable(&mut v, &self.files, &self.name);
        let log = v.repair(self.opts).unwrap();
        assert!(log.stopped.is_none(), "{}: {log:#?}", self.name);
        assert!(!log.actions.is_empty(), "{}: not damaged", self.name);
        let base = findings(&log.after);
        let good = readable(&mut v, &self.files, &self.name);
        assert!(good.is_superset(&before), "{}: {log:#?}", self.name);
        drop(v);
        for &(what, most) in kinds {
            let mut v = self.mount(Short::new(&self.disk, &arm), 3000, &self.name);
            let (_, left) = short_of(&arm, what, NEVER, || v.repair(self.opts).unwrap());
            let mut failed = 0;
            for n in points(NEVER - left, most) {
                failed += usize::from(self.run(&arm, what, n, &before, &good, &base));
            }
            assert!(failed > 0, "{}: {what:?} never mattered", self.name);
        }
    }

    /// One repair with one failure, and one without after it. Whether the first
    /// one failed.
    fn run(
        &self,
        arm: &Arm,
        what: What,
        n: usize,
        before: &BTreeSet<(usize, usize)>,
        good: &BTreeSet<(usize, usize)>,
        base: &BTreeSet<String>,
    ) -> bool {
        let ctx = format!("{}: {what:?} {n}", self.name);
        let dev = Short::new(&self.disk, arm);
        let mut v = self.mount(dev.clone(), 3000, &ctx);
        let (r, left) = short_of(arm, what, n, || v.repair(self.opts));
        assert_eq!(left, 0, "{ctx}: not reached");
        drop(v);
        let mut v = self.mount(dev, 4000, &ctx);
        let now = readable(&mut v, &self.files, &ctx);
        let failed = match &r {
            Ok(log) => {
                assert!(log.stopped.is_none(), "{ctx}: {log:#?}");
                if !log.after.no_memory {
                    assert_eq!(findings(&log.after), *base, "{ctx}: {log:#?}");
                }
                assert!(now == *good, "{ctx}: {log:#?}");
                false
            }
            // (After a flush or a slot that failed, nobody knows what is
            // durable: `Io`.)
            Err(e) => {
                let io = matches!(what, Write | Flush) && *e == NxfsError::Io;
                assert!(io || *e == NxfsError::NoMem, "{ctx}: {e:?}");
                let lost: Vec<_> = before.difference(&now).collect();
                assert!(lost.is_empty(), "{ctx}: lost {lost:?}");
                true
            }
        };
        let log = v.repair(self.opts).unwrap();
        assert_eq!(findings(&log.after), *base, "{ctx}: {log:#?}");
        let now = readable(&mut v, &self.files, &ctx);
        let lost: Vec<_> = good.difference(&now).collect();
        assert!(
            lost.is_empty(),
            "{ctx}: lost {lost:?} after {r:#?}, {log:#?}"
        );
        failed
    }
}

/// The volume of the encryption tests: files in a plain and in an encrypted
/// subvolume.
fn encrypted(
    name: &str,
    opts: RepairOptions,
    harm: impl FnOnce(&mut Volume<MemoryDisk>, u64) -> Vec<u64>,
) -> Case {
    let mut x = fixture(0x31);
    let zero = harm(&mut x.v, x.enc);
    let mut files = Vec::new();
    for (i, (sv, f, data, _)) in x.files.iter().enumerate() {
        let name = format!("f{}", i % 12).into_bytes();
        files.push((*sv, name, *f, data.clone()));
    }
    let mut disk = x.v.into_dev();
    for b in zero {
        disk.write_block(b, &[0; BLOCK]).unwrap();
    }
    Case {
        name: name.into(),
        disk,
        files,
        key: Some((x.enc, x.key)),
        opts,
    }
}

const PLAIN: RepairOptions = RepairOptions {
    raise_refcounts: false,
    trust_data: false,
    salvage: false,
    drop_tree: None,
};
const TRUST: RepairOptions = RepairOptions {
    raise_refcounts: true,
    trust_data: true,
    salvage: false,
    drop_tree: None,
};
const SALVAGE: RepairOptions = RepairOptions {
    raise_refcounts: false,
    trust_data: false,
    salvage: true,
    drop_tree: None,
};

/// Items that are missing in the trees for space and in a directory.
fn drop_items(v: &mut Volume<MemoryDisk>, enc: u64) {
    let plain = data_refs(v, FIRST_SUBVOL);
    let hidden = data_refs(v, enc);
    let mut names = v
        .store
        .range(
            FIRST_SUBVOL,
            Key::new(ROOT_INO, T_DIR_HASH, 0),
            Key::new(ROOT_INO, T_DIR_HASH + 1, 0),
            usize::MAX,
        )
        .unwrap();
    names.truncate(3);
    let free = v.store.free_runs().unwrap()[0];
    tamper(v, |v| {
        for (s, l, _) in [&plain[1], &plain[4], &hidden[2]] {
            v.store
                .delete(EXTENT_TREE, &Key::new(*s, T_EXTENT, *l))
                .unwrap();
        }
        for (k, _) in &names {
            v.store.delete(FIRST_SUBVOL, k).unwrap();
        }
    });
    v.store.test_mark(&[free], true).unwrap();
}

const REPAIR: [(What, usize); 4] = [(Alloc, 160), (Read, 100), (Write, 25), (Flush, 10)];

#[test]
fn a_plain_repair_decides_nothing_for_lack_of_memory() {
    let c = encrypted("plain", PLAIN, |v, enc| {
        drop_items(v, enc);
        Vec::new()
    });
    c.sweep(&REPAIR);
}

#[test]
fn trust_data_decides_nothing_for_lack_of_memory() {
    let c = encrypted("trust", TRUST, |v, enc| {
        drop_items(v, enc);
        let (s, l, _) = data_refs(v, FIRST_SUBVOL)[7];
        tamper(v, |v| v.store.csum_clear(s, l).unwrap());
        Vec::new()
    });
    c.sweep(&REPAIR);
}

/// The leaves of `tree`, in order.
fn leaves(v: &mut Volume<MemoryDisk>, tree: u64) -> Vec<u64> {
    let mut out = Vec::new();
    v.store
        .walk(tree, &mut |b, n| {
            if n.is_leaf() {
                out.push(b);
            }
            Ok(())
        })
        .unwrap();
    out
}

#[test]
fn salvage_decides_nothing_for_lack_of_memory() {
    let c = encrypted("salvage", SALVAGE, |v, _| {
        let l = leaves(v, FIRST_SUBVOL);
        vec![l[l.len() / 2]]
    });
    c.sweep(&REPAIR);
}

/// Files of which a part is lost, in a volume with a snapshot: blocks that
/// stand for lost data are made, and those of an earlier salvage are known
/// again.
fn with_snapshot() -> (Volume<MemoryDisk>, Vec<File>, u64) {
    let mut v = vol(4096, 1024);
    let mut files = Vec::new();
    for (name, n) in [("database", 260u64), ("other", 150)] {
        let f = scattered(&mut v, name, n);
        let mut data = vec![0u8; (2 * n as usize - 1) * BLOCK];
        assert_eq!(v.read_at(f, 0, &mut data), Ok(data.len()));
        files.push((FIRST_SUBVOL, name.as_bytes().to_vec(), f, data));
    }
    let snap = v.snapshot(b"snap", true).unwrap();
    let copies: Vec<File> = files
        .iter()
        .map(|(_, n, f, d)| (snap, n.clone(), *f, d.clone()))
        .collect();
    files.extend(copies);
    let root = v.root().unwrap();
    v.create(root, b"new", 0o644).unwrap();
    (v, files, snap)
}

#[test]
fn salvage_of_a_snapshot_decides_nothing_for_lack_of_memory() {
    let (mut v, files, snap) = with_snapshot();
    let hit = extent_leaves(&mut v, snap, files[0].2.ino)[1].0;
    let mut disk = v.into_dev();
    disk.write_block(hit, &[0; BLOCK]).unwrap();
    let c = Case {
        name: "snapshot".into(),
        disk,
        files,
        key: None,
        opts: SALVAGE,
    };
    c.sweep(&REPAIR);
}

/// Lost blocks of an earlier salvage stay known as lost.
#[test]
fn lost_data_stays_lost_without_memory() {
    let (mut v, files, _) = with_snapshot();
    let all = extent_leaves(&mut v, FIRST_SUBVOL, files[0].2.ino);
    let mut disk = v.into_dev();
    disk.write_block(all[1].0, &[0; BLOCK]).unwrap();
    let mut v = Volume::mount(disk, false, (2000, 0)).unwrap();
    v.repair(SALVAGE).unwrap();
    // Work for the repair, and more to salvage.
    let more = extent_leaves(&mut v, FIRST_SUBVOL, files[1].2.ino)[0].0;
    let mut disk = v.into_dev();
    disk.write_block(more, &[0; BLOCK]).unwrap();
    let c = Case {
        name: "marks".into(),
        disk,
        files,
        key: None,
        opts: RepairOptions {
            salvage: true,
            ..TRUST
        },
    };
    c.sweep(&[(Alloc, 160), (Read, 100)]);
}

/// A check says that it is not complete. It never reports damage then.
#[test]
fn a_check_without_memory_reports_no_damage() {
    for damaged in [false, true] {
        let c = encrypted("check", PLAIN, |v, enc| {
            if damaged {
                drop_items(v, enc);
            }
            Vec::new()
        });
        let arm = Arm::default();
        let mut v = c.mount(Short::new(&c.disk, &arm), 3000, "check");
        let base = v.check();
        assert_eq!(base.ok(), !damaged, "{:#?}", base.problems);
        for (what, most) in [(Alloc, 150), (Read, 150)] {
            let (_, left) = short_of(&arm, what, NEVER, || v.check());
            for n in points(NEVER - left, most) {
                // (With the same nodes in the cache each time.)
                let (r, left) = short_of(&arm, what, n, || v.check());
                if left > 0 {
                    continue;
                }
                assert!(r.no_memory && !r.ok(), "{what:?} {n}: {:#?}", r.problems);
                assert_eq!(r.problems.len(), 1, "{what:?} {n}");
                assert!(r.problems[0].contains("not enough memory"));
            }
        }
        assert_eq!(v.check().problems, base.problems);
    }
}

type PoolVol = Volume<Pool<Short>>;

/// A pool with some files, closed.
fn pool(profile: u8, members: usize) -> (Vec<MemoryDisk>, Vec<File>) {
    let mut v = help::new_pool(members, profile);
    let root = v.root().unwrap();
    let mut files = Vec::new();
    for i in 0..30usize {
        let name = format!("f{i}").into_bytes();
        let f = v.create(root, &name, 0o644).unwrap();
        let mut data = vec![i as u8 + 1; 2 * BLOCK + i];
        data.iter_mut()
            .enumerate()
            .for_each(|(k, b)| *b ^= (k / 7) as u8);
        v.write_at(f, 0, &data).unwrap();
        files.push((FIRST_SUBVOL, name, f, data));
    }
    v.sync().unwrap();
    (help::closed(v), files)
}

/// The first data block of file `i`.
fn data_block<D: BlockDevice>(v: &mut Volume<Pool<D>>, files: &[File], i: usize) -> u64 {
    let maps = v.extent_maps();
    let ino = files[i].2.ino;
    let mine = |br: &super::store::BackRef| matches!(br, super::store::BackRef::Data { ino: x, .. } if *x == ino);
    let found = maps.data_extents.iter().find(|(_, (_, br))| mine(br));
    *found.unwrap().0
}

fn online(v: &PoolVol, ctx: &str) {
    for (m, x) in v.members().iter().enumerate() {
        assert!(x.state == MemberState::Online, "{ctx}: member {m}");
    }
}

/// `f` until it is done, however often it runs without memory. If a write failed
/// where only a new mount can help, there is one, and no result: what was done
/// in the session before is not in it.
fn until_done<T>(
    mut v: PoolVol,
    devs: &[Short],
    ctx: &str,
    mut f: impl FnMut(&mut PoolVol) -> core::result::Result<Option<T>, NxfsError>,
) -> (PoolVol, Option<T>) {
    let mut whole = true;
    for _ in 0..10_000 {
        match f(&mut v) {
            Ok(Some(x)) => return (v, whole.then_some(x)),
            Ok(None) => {}
            Err(e) => {
                assert!(
                    matches!(e, NxfsError::NoMem | NxfsError::Io),
                    "{ctx}: {e:?}"
                );
                if v.store.needs_remount() {
                    drop(v);
                    whole = false;
                    // (Memory can still be short for the mount.)
                    let mut again = Err(NxfsError::NoMem.into());
                    for _ in 0..=ROW {
                        again = Volume::mount_pool(devs.to_vec(), false, (3000, 0));
                        if !matches!(again, Err(PoolError::Fs(NxfsError::NoMem))) {
                            break;
                        }
                    }
                    v = again.unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
                } else {
                    assert_eq!(e, NxfsError::NoMem, "{ctx}");
                }
            }
        }
    }
    panic!("{ctx}: never done");
}

const POOL: [(What, usize); 4] = [(Alloc, 80), (Read, 150), (Write, 60), (Flush, 15)];

/// A member has lost everything, and one block has no good copy any more. All others get
/// theirs, and none is dropped or replaced by zeros.
#[test]
fn a_rebuild_loses_nothing_for_lack_of_memory() {
    for (profile, members) in [(PROFILE_MIRROR2, 2), (PROFILE_RAIDZ1, 3)] {
        let (mut disks, files) = pool(profile, members);
        let mut v = help::mount(disks.clone(), true);
        let blocks: Vec<u64> = (0..files.len())
            .map(|i| data_block(&mut v, &files, i))
            .collect();
        let hit = blocks
            .into_iter()
            .find_map(|b| help::places(&v, b).into_iter().find(|h| h.0 != 0))
            .unwrap();
        drop(v);
        disks[hit.0].write_block(hit.1, &[0xaa; BLOCK]).unwrap();
        disks[0] = help::emptied(&disks[0]);

        // One rebuild; then a scrub, and the pool without each member.
        let run = |arm: &Arm, what: What, n: usize, ctx: &str| {
            let devs: Vec<Short> = disks.iter().map(|d| Short::new(d, arm)).collect();
            let v = Volume::mount_pool(devs.clone(), false, (3000, 0)).unwrap();
            assert_eq!(v.members()[0].state, MemberState::Rebuilding, "{ctx}");
            let ((mut v, lost), left) = short_of(arm, what, n, || {
                until_done(v, &devs, ctx, |v| {
                    v.rebuild(64).map(|p| p.done.then_some(p.lost))
                })
            });
            online(&v, ctx);
            let bad = help::bad_copies(&mut v);
            let rep = v.scrub().unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
            let mut seen = vec![readable(&mut v, &files, ctx)];
            drop(v);
            for m in 0..members {
                let mut v = Volume::mount_pool(help::without(&devs, m), true, (4000, 0))
                    .unwrap_or_else(|e| panic!("{ctx}: without {m}: {e:?}"));
                seen.push(readable(&mut v, &files, ctx));
            }
            let marks = (bad, rep.unrecoverable, rep.unverifiable_mismatch);
            ((lost, marks, seen), left)
        };
        for (what, most) in POOL {
            let arm = Arm::default();
            let name = format!("profile {profile}");
            let (base, left) = run(&arm, what, NEVER, &name);
            assert_eq!(base.0, Some(1), "{name}");
            for n in points(NEVER - left, most) {
                let ctx = format!("{name}: {what:?} {n}");
                let (got, left) = run(&arm, what, n, &ctx);
                assert_eq!(left, 0, "{ctx}: not reached");
                assert!(got.0.is_none() || got.0 == base.0, "{ctx}: {:?}", got.0);
                assert_eq!(got.1, base.1, "{ctx}");
                assert!(got.2 == base.2, "{ctx}: not the same can be read");
            }
        }
    }
}

/// A scrub heals the copies that are damaged, and no others.
#[test]
fn a_scrub_judges_nothing_for_lack_of_memory() {
    for (profile, members) in [(PROFILE_MIRROR2, 2), (PROFILE_RAIDZ1, 3)] {
        let (mut disks, files) = pool(profile, members);
        let mut v = help::mount(disks.clone(), true);
        let node = v.store.root_of(FIRST_SUBVOL).unwrap().block;
        let hits = [
            node,
            data_block(&mut v, &files, 3),
            data_block(&mut v, &files, 17),
        ];
        let places = hits.map(|b| help::places(&v, b)[0]);
        drop(v);
        for (m, at) in places {
            disks[m].write_block(at, &[0xaa; BLOCK]).unwrap();
        }
        let mount = |devs: &[Short], ctx: &str| -> PoolVol {
            Volume::mount_pool(devs.to_vec(), false, (3000, 0))
                .unwrap_or_else(|e| panic!("{ctx}: {e:?}"))
        };
        for (what, most) in POOL {
            let arm = Arm::default();
            let devs: Vec<Short> = disks.iter().map(|d| Short::new(d, &arm)).collect();
            let mut v = mount(&devs, "scrub");
            let (base, left) = short_of(&arm, what, NEVER, || v.scrub().unwrap());
            assert!(base.bad >= 3 && base.healed >= 3, "{base:?}");
            drop(v);
            for n in points(NEVER - left, most) {
                let ctx = format!("profile {profile}: {what:?} {n}");
                let devs: Vec<Short> = disks.iter().map(|d| Short::new(d, &arm)).collect();
                let mut v = mount(&devs, &ctx);
                let (r, left) = short_of(&arm, what, n, || v.scrub());
                assert_eq!(left, 0, "{ctx}: not reached");
                match r {
                    Ok(rep) => assert_eq!(rep, base, "{ctx}"),
                    Err(e) => {
                        assert_eq!(e, NxfsError::NoMem, "{ctx}");
                        // (If it is the flush that failed, the next scrub does it.)
                        let clean = || devs.iter().all(|d| !d.dirty.get());
                        let left = what == Flush || v.store.needs_remount();
                        assert!(left || clean(), "{ctx}: not flushed");
                        let (now, rep) = until_done(v, &devs, &ctx, |v| v.scrub().map(Some));
                        v = now;
                        assert!(clean(), "{ctx}: not flushed by the next one");
                        if let Some(rep) = rep {
                            assert_eq!(rep.unrecoverable, base.unrecoverable, "{ctx}");
                            assert_eq!(rep.unverifiable_mismatch, base.unverifiable_mismatch);
                        }
                    }
                }
                online(&v, &ctx);
                drop(v);
                let mut v = mount(&devs, &ctx);
                assert_eq!(v.scrub().unwrap().bad, 0, "{ctx}");
                let all = readable(&mut v, &files, &ctx);
                assert_eq!(all.len(), files.len() * 4 - 1, "{ctx}");
            }
        }
    }
}

/// The moves of stripes as the last commit has them.
fn stripe_moves(v: &mut PoolVol) -> crate::error::Result<Vec<MigrateItem>> {
    let all = v.store.range(DEVICE_TREE, Key::MIN, Key::MAX, usize::MAX)?;
    let moves = all.iter().filter(|(k, _)| k.ty == T_MIGRATE);
    moves.map(|(k, x)| MigrateItem::decode(k, x)).collect()
}

/// Moving a member's stripes away copies everything or nothing.
#[test]
fn a_removal_loses_nothing_for_lack_of_memory() {
    removal();
    TIMES.set(ROW);
    removal();
    TIMES.set(1);
}

fn removal() {
    let (disks, files) = pool(PROFILE_MIRROR2, 2);
    let mut v = help::mount(disks, false);
    v.add_member(MemoryDisk::new(help::SIZE), [0x23; 16])
        .unwrap();
    let disks = help::closed(v);
    let run = |arm: &Arm, what: What, n: usize, ctx: &str| {
        let devs: Vec<Short> = disks.iter().map(|d| Short::new(d, arm)).collect();
        let v = help::mount(devs.clone(), false);
        let ((mut v, _), left) = short_of(arm, what, n, || {
            until_done(v, &devs, ctx, |v| {
                // (Its last commit can have been the one that failed.)
                if v.members().iter().all(|m| m.seat != 1) {
                    return Ok(Some(()));
                }
                let r = v.remove_member(1, 64).map(|p| p.done.then_some(()));
                if r.is_err()
                    && !v.store.needs_remount()
                    && let Ok(on_disk) = stripe_moves(v)
                {
                    assert_eq!(v.store.dev.moves, on_disk, "{ctx}");
                }
                r
            })
        });
        let r = v.check();
        assert!(r.ok(), "{ctx}: {:#?}", r.problems);
        let rep = v.scrub().unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
        assert_eq!((rep.bad, rep.unrecoverable), (0, 0), "{ctx}");
        assert_eq!(
            readable(&mut v, &files, ctx).len(),
            files.len() * 4 - 1,
            "{ctx}"
        );
        left
    };
    for (what, most) in POOL {
        let arm = Arm::default();
        let left = run(&arm, what, NEVER, "removal");
        for n in points(NEVER - left, most) {
            assert_eq!(run(&arm, what, n, &format!("removal: {what:?} {n}")), 0);
        }
    }
}

/// A mount takes the newest commit with all members, or fails. The damaged slot
/// copy is healed from the good one, never the other way round.
#[test]
fn a_mount_without_memory_fails_or_is_right() {
    mount_of_a_pool();
}

/// The same if no copy of a label can be read or decoded.
#[test]
fn a_mount_without_memory_for_a_while_fails_or_is_right() {
    TIMES.set(ROW);
    mount_of_a_pool();
    TIMES.set(1);
}

fn mount_of_a_pool() {
    let (disks, files) = pool(PROFILE_MIRROR2, 2);
    let mut last = help::mount(disks, false);
    // (Not closed: the slot is an ordinary one.)
    let root = last.root().unwrap();
    last.create(root, b"last", 0o644).unwrap();
    let generation = last.store.generation();
    let disks = last.into_devices();
    let slot = slot_blocks(disks[0].total_blocks(), generation % RING_SLOTS);
    for damaged in [None, Some(0), Some(1)] {
        let mut disks = disks.clone();
        if let Some(copy) = damaged {
            disks[0].write_block(slot[copy], &[0xaa; BLOCK]).unwrap();
        }
        let good = |v: &PoolVol, ctx: &str| {
            online(v, ctx);
            assert_eq!(v.mounted_fallback(), None, "{ctx}");
            assert!(!v.is_read_only(), "{ctx}");
            assert!(v.store.generation() >= generation, "{ctx}");
        };
        for (what, most) in [(Alloc, 60), (Read, 200), (Write, 40), (Flush, 20)] {
            let arm = Arm::default();
            let run = |n: usize, ctx: &str| {
                let devs: Vec<Short> = disks.iter().map(|d| Short::new(d, &arm)).collect();
                let mount =
                    || Volume::mount_pool(devs.clone(), false, (3000, 0)).map_err(|e| e.plain());
                let (r, left) = short_of(&arm, what, n, mount);
                match r {
                    Ok(v) => good(&v, ctx),
                    Err(e) => assert_eq!(e, NxfsError::NoMem, "{ctx}"),
                }
                let mut v = mount().unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
                good(&v, ctx);
                let root = v.root().unwrap();
                assert!(v.lookup(root, b"last").is_ok(), "{ctx}");
                let all = readable(&mut v, &files, ctx);
                assert_eq!(all.len(), files.len() * 4 - 1, "{ctx}");
                left
            };
            let left = run(NEVER, "mount");
            for n in points(NEVER - left, most) {
                let ctx = format!("damaged {damaged:?}: {what:?} {n}");
                assert_eq!(run(n, &ctx), 0, "{ctx}: not reached");
            }
        }
    }
}

/// The same for a volume on one device, and for one that becomes writable later:
/// there the same session can try it again.
#[test]
fn a_mount_of_one_device_without_memory_can_be_done_again() {
    mount_of_a_device();
    TIMES.set(ROW);
    mount_of_a_device();
    TIMES.set(1);
}

fn mount_of_a_device() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"last", 0o644).unwrap();
    v.write_at(f, 0, &[7; BLOCK]).unwrap();
    let generation = v.store.generation();
    let disk = v.into_dev();
    let slot = slot_blocks(disk.total_blocks(), generation % RING_SLOTS);
    for damaged in [None, Some(slot[0]), Some(slot[1])] {
        let mut disk = disk.clone();
        if let Some(b) = damaged {
            disk.write_block(b, &[0xaa; BLOCK]).unwrap();
        }
        let good = |v: &mut Volume<Short>, ctx: &str| {
            assert_eq!(v.mounted_fallback(), None, "{ctx}");
            assert!(v.store.generation() >= generation, "{ctx}");
            let mut b = [0; BLOCK];
            assert_eq!(v.read_at(f, 0, &mut b), Ok(BLOCK), "{ctx}");
            assert_eq!(b, [7; BLOCK], "{ctx}");
        };
        for later in [false, true] {
            for (what, most) in [(Alloc, 60), (Read, 80), (Write, 20), (Flush, 20)] {
                let arm = Arm::default();
                let run = |n: usize, ctx: &str| {
                    let dev = Short::new(&disk, &arm);
                    let left = if later {
                        let mut v = Volume::mount(dev.clone(), true, (3000, 0)).unwrap();
                        let (r, left) = short_of(&arm, what, n, || v.remount(false, (3000, 0)));
                        if let Err(e) = r {
                            assert_eq!(e, NxfsError::NoMem, "{ctx}");
                            v.remount(false, (3001, 0))
                                .unwrap_or_else(|e| panic!("{ctx}: again: {e:?}"));
                        }
                        good(&mut v, ctx);
                        let root = v.root().unwrap();
                        v.create(root, b"new", 0o644)
                            .unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
                        v.unmount().unwrap();
                        left
                    } else {
                        let mount = || Volume::mount(dev.clone(), false, (3000, 0));
                        let (r, left) = short_of(&arm, what, n, mount);
                        match r {
                            Ok(mut v) => {
                                good(&mut v, ctx);
                                assert!(!v.is_read_only(), "{ctx}");
                            }
                            Err(e) => assert_eq!(e, NxfsError::NoMem, "{ctx}"),
                        }
                        left
                    };
                    let mut v = Volume::mount(dev, false, (4000, 0)).unwrap();
                    good(&mut v, ctx);
                    let r = v.check();
                    assert!(r.ok(), "{ctx}: {:#?}", r.problems);
                    left
                };
                let left = run(NEVER, "mount");
                for n in points(NEVER - left, most) {
                    let ctx = format!("damaged {damaged:?} later {later}: {what:?} {n}");
                    assert_eq!(run(n, &ctx), 0, "{ctx}: not reached");
                }
            }
        }
    }
}

/// A flush for which a member had no memory drops nobody. The commit is not
/// known to be there, and after a new mount all goes on.
#[test]
fn a_flush_without_memory_drops_no_member() {
    let (disks, files) = pool(PROFILE_MIRROR2, 2);
    let arm = Arm::default();
    for what in [Write, Flush] {
        for n in 1..=12 {
            let ctx = format!("{what:?} {n}");
            let devs: Vec<Short> = disks.iter().map(|d| Short::new(d, &arm)).collect();
            let mut v = help::mount(devs.clone(), false);
            let root = v.root().unwrap();
            let (r, left) = short_of(&arm, what, n, || v.create(root, b"new", 0o644));
            online(&v, &ctx);
            assert!(left > 0 || r.is_err(), "{ctx}");
            if left == 0 && !v.store.needs_remount() {
                assert_eq!(r.map(|_| ()), Err(NxfsError::NoMem), "{ctx}");
                v.create(root, b"new", 0o644).unwrap();
            }
            drop(v);
            let mut v = help::mount(devs.clone(), false);
            online(&v, &ctx);
            let r = v.check();
            assert!(r.ok(), "{ctx}: {:#?}", r.problems);
            assert_eq!(
                readable(&mut v, &files, &ctx).len(),
                files.len() * 4 - 1,
                "{ctx}"
            );
        }
    }
}

/// The end of a commit records which member dropped out, also in a run in which
/// memory was short: the commit is there, and nothing is judged by it.
#[test]
fn a_dropped_member_is_recorded_without_memory() {
    let (disks, _) = pool(PROFILE_MIRROR2, 2);
    let arm = Arm::default();
    let devs: Vec<Short> = disks.iter().map(|d| Short::new(d, &arm)).collect();
    let mut v = help::mount(devs.clone(), false);
    let root = v.root().unwrap();
    v.create(root, b"before", 0o644).unwrap();
    let outer = v.store.watch_memory();
    super::fallible::no_mem();
    assert_eq!(v.store.enough_memory(), Err(NxfsError::NoMem));
    devs[1].dead.set(true);
    v.store.dev.flush().unwrap();
    assert_eq!(v.members()[1].state, MemberState::Missing);
    v.store.settle_members().unwrap();
    assert!(!v.store.dev.wants_slot(), "not recorded");
    // The run itself still commits nothing.
    assert_eq!(v.store.enough_memory(), Err(NxfsError::NoMem));
    let r = v.create(root, b"during", 0o644);
    assert_eq!(r, Err(NxfsError::NoMem));
    v.store.end_memory_watch(outer);
    v.create(root, b"after", 0o644).unwrap();
    drop(v);
    devs[1].dead.set(false);
    let v = help::mount(devs, true);
    assert_eq!(v.members()[1].state, MemberState::Behind);
}

/// A volume that becomes writable is writable, or the call says that it is not.
#[test]
fn a_remount_that_fails_says_so() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"orphan", 0o644).unwrap();
    v.write_at(f, 0, &[7; 8 * BLOCK]).unwrap();
    v.set_reclaim_on_request(true);
    v.unlink(root, b"orphan").unwrap();
    let disk = v.into_dev();
    let arm = Arm::default();
    let mut refused = 0;
    for what in [Write, Flush] {
        for n in 1.. {
            let ctx = format!("{what:?} {n}");
            let dev = Short::new(&disk, &arm);
            let mut v = Volume::mount(dev.clone(), true, (3000, 0)).unwrap();
            let (r, left) = short_of(&arm, what, n, || v.remount(false, (3000, 0)));
            if left > 0 {
                assert!(n > 4, "{ctx}: never mattered");
                break;
            }
            assert_eq!(r.is_ok(), !v.is_read_only(), "{ctx}: {r:?}");
            refused += usize::from(r.is_err());
            drop(v);
            let mut v = Volume::mount(dev, false, (4000, 0)).unwrap();
            let r = v.check();
            assert!(r.ok(), "{ctx}: {:#?}", r.problems);
        }
    }
    assert!(refused > 0);
}

/// Commits that change only the slot: not enough memory means that nothing was written, and
/// the same can be done again.
#[test]
fn a_slot_without_memory_is_unknown_or_can_be_done_again() {
    let (disks, _) = pool(PROFILE_MIRROR2, 2);
    let arm = Arm::default();
    let mut unknown = 0;
    for clean in [false, true] {
        for (what, times) in [Alloc, Write, Flush]
            .iter()
            .flat_map(|w| [(*w, 1), (*w, 40)])
        {
            for n in 1.. {
                let ctx = format!("clean {clean} {what:?} {n} {times}");
                let devs: Vec<Short> = disks.iter().map(|d| Short::new(d, &arm)).collect();
                let mut v = help::mount(devs.clone(), false);
                let before = TIMES.replace(times);
                let (r, left) = short_of(&arm, what, n, || match clean {
                    true => v.store.mark_clean((3000, 0)),
                    false => v.store.commit_members(),
                });
                TIMES.set(before);
                if left > 0 {
                    break;
                }
                if r == Err(NxfsError::NoMem) {
                    assert!(!v.store.needs_remount(), "{ctx}");
                    v.store
                        .commit_members()
                        .unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
                }
                unknown += usize::from(r == Err(NxfsError::Io));
                assert_eq!(r == Err(NxfsError::Io), v.store.needs_remount(), "{ctx}");
                online(&v, &ctx);
                drop(v);
                online(&help::mount(devs, false), &ctx);
            }
        }
    }
    assert!(unknown > 0);
}

/// One place of a slot had no memory and the other is bad: that is not a member that takes
/// no slot at all.
#[test]
fn a_bad_place_beside_one_without_memory_drops_nobody() {
    let (disks, _) = pool(PROFILE_MIRROR2, 2);
    let arm = Arm::default();
    let devs: Vec<Short> = disks.iter().map(|d| Short::new(d, &arm)).collect();
    let mut v = help::mount(devs.clone(), false);
    devs[1].full.set(true);
    // (Two places of the first member come before.)
    let (r, left) = short_of(&arm, Write, 3, || v.store.commit_members());
    assert_eq!((r, left), (Err(NxfsError::Io), 0));
    online(&v, "both");
}
