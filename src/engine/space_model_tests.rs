// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Random histories on a device that compares each commit with a model of its blocks
//! (`space_model`, SPACE 9, test 2). Beside it the content of all files is kept.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use super::crypt::SlotKey;
use super::crypt_store_tests::{create_enc_root, node_key};
use super::format::*;
use super::fs::*;
use super::fs_tests::clean;
use super::space_model::Watched;
use super::tests::{HKEY, Rng, UUID};
use crate::error::NxfsError;

const B: u64 = BLOCK as u64;
/// Longest file, in blocks.
const LONG: u64 = 80;
/// What every encrypted subvolume here is made of.
const MASTER: u8 = 3;

#[derive(Clone, Default, PartialEq)]
struct File {
    data: Vec<u8>,
    /// Of the attribute `user.v`.
    value: Vec<u8>,
}

type Files = BTreeMap<String, Rc<File>>;

struct History {
    v: Volume<Watched>,
    rng: Rng,
    what: String,
    step: usize,
    subvols: BTreeMap<u64, Files>,
    fixed: BTreeSet<u64>,
    encrypted: Option<(u64, SlotKey)>,
    /// Deleted files of the selected subvolume that are still open.
    open: Vec<InodeRef>,
    /// Calls that found no room.
    refused: usize,
    /// How often the volume was made larger.
    grown: usize,
}

fn mount(dev: Watched) -> Volume<Watched> {
    Volume::mount(dev, false, (5000, 0)).unwrap()
}

impl History {
    fn new(seed: u64) -> Self {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let (blocks, group) = [(1050, 256), (1100, 512), (1700, 1024)][rng.below(3) as usize];
        let dev = Watched::new(blocks, group, node_key(MASTER));
        let v = Volume::format_features(dev, UUID, HKEY, (1000, 0), group, WITH_INLINE | WITH_LZ4);
        let mut h = Self {
            v: v.unwrap(),
            rng,
            what: format!("history {seed}"),
            step: 0,
            subvols: BTreeMap::from([(FIRST_SUBVOL, Files::new())]),
            fixed: BTreeSet::new(),
            encrypted: None,
            open: Vec::new(),
            refused: 0,
            grown: 0,
        };
        h.new_mode();
        if seed.is_multiple_of(2) {
            // So that it is full soon.
            let root = h.v.root().unwrap();
            let f = h.v.create(root, b"room", 0o644).unwrap();
            let room = (blocks as u64 - 400) * B;
            h.v.fallocate(f, 0, 0, room).unwrap();
            let data = vec![0; room as usize];
            let file = File {
                data,
                ..File::default()
            };
            h.files().insert("room".into(), Rc::new(file));
        }
        if seed.is_multiple_of(3) {
            h.encrypt();
        }
        h
    }

    fn new_mode(&mut self) {
        let mode = match self.rng.below(3) {
            0 => Durability::PerCall,
            1 => Durability::Batched {
                max_dirty_nodes: 40,
            },
            _ => Durability::Batched {
                max_dirty_nodes: 4000,
            },
        };
        self.v.set_durability(mode).unwrap();
        self.v.reclaim_on_request = self.rng.below(3) == 0;
        let items = [MIN_RECLAIM_ITEMS_PER_TXN, 8, 512][self.rng.below(3) as usize];
        self.v.set_reclaim_items_per_txn(items).unwrap();
    }

    /// `true` if there was room.
    fn fits(&mut self, r: Result<()>) -> bool {
        match r {
            Ok(()) => true,
            Err(NxfsError::NoSpace) => {
                self.refused += 1;
                false
            }
            Err(e) => panic!("{}, step {}: {e:?}", self.what, self.step),
        }
    }

    fn some_name(&mut self) -> Option<String> {
        let files = &self.subvols[&self.v.selected_subvol()];
        let n = self.rng.below(files.len().max(1) as u64) as usize;
        files.keys().nth(n).cloned()
    }

    fn file(&mut self, name: &str) -> InodeRef {
        let root = self.v.root().unwrap();
        let r = self.v.lookup(root, name.as_bytes());
        r.unwrap_or_else(|e| panic!("{}, step {}: {name}: {e:?}", self.what, self.step))
    }

    fn files(&mut self) -> &mut Files {
        let sv = self.v.selected_subvol();
        self.subvols.get_mut(&sv).unwrap()
    }

    fn read(&mut self, f: InodeRef) -> Vec<u8> {
        let mut b = vec![0; self.v.getattr(f).unwrap().size as usize];
        assert_eq!(self.v.read_at(f, 0, &mut b), Ok(b.len()), "{}", self.what);
        b
    }

    /// A call made `want` of the content of `name`, or a part of that if it found no room.
    fn changed(&mut self, name: &str, want: Vec<u8>, r: Result<()>) {
        let whole = self.fits(r);
        let want = if whole {
            want
        } else {
            let f = self.file(name);
            let have = self.read(f);
            let old = self.files()[name].data.clone();
            for (i, x) in have.chunks(BLOCK).enumerate() {
                let is = |b: &[u8]| b.chunks(BLOCK).nth(i).unwrap_or(&[]).starts_with(x);
                let longer = i * BLOCK >= old.len() && x.iter().all(|b| *b == 0);
                let ctx = format!("{}, step {}: block {i} of {name}", self.what, self.step);
                assert!(is(&old) || is(&want) || longer, "{ctx}");
            }
            have
        };
        Rc::make_mut(self.files().get_mut(name).unwrap()).data = want;
    }

    fn change(&mut self, name: &str) {
        let f = self.file(name);
        let mut data = self.files()[name].data.clone();
        let len = data.len();
        let from = self.rng.below(LONG);
        let blocks = [1, 3, 12, 30, LONG][self.rng.below(5) as usize].min(LONG - from);
        // Mostly whole blocks.
        let mut inside = || match self.rng.below(4) {
            0 => self.rng.below(B),
            _ => 0,
        };
        let (at, end) = (from * B + inside(), (from + blocks) * B + inside());
        let (a, e) = (at as usize, end as usize);
        let grow = |data: &mut Vec<u8>, to: usize| data.resize(len.max(to), 0);
        match self.rng.below(100) {
            0..45 => {
                let byte = self.rng.next() as u8 | 1;
                let new: Vec<u8> = (a..e).map(|i| byte ^ (i / 512) as u8).collect();
                let r = self.v.write_at(f, at, &new);
                // (A shorter write is one that found no room for the rest.)
                let done = *r.as_ref().unwrap_or(&0);
                if done > 0 {
                    grow(&mut data, a + done);
                    data[a..a + done].copy_from_slice(&new[..done]);
                }
                if self.fits(r.map(|_| ())) {
                    Rc::make_mut(self.files().get_mut(name).unwrap()).data = data;
                }
            }
            45..60 => {
                let keep = self.rng.below(2) == 0;
                let mode = if keep { FALLOC_KEEP_SIZE } else { 0 };
                if !keep {
                    grow(&mut data, e);
                }
                let r = self.v.fallocate(f, mode, at, end - at);
                self.changed(name, data, r);
            }
            60..78 => {
                let mode = match self.rng.below(3) {
                    0 => FALLOC_ZERO_RANGE | FALLOC_KEEP_SIZE,
                    _ => FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE,
                };
                let to = e.min(len);
                if a < to {
                    data[a..to].fill(0);
                }
                let r = self.v.fallocate(f, mode, at, end - at);
                self.changed(name, data, r);
            }
            78..88 => {
                data.resize(a, 0);
                let r = self.v.truncate(f, at);
                self.changed(name, data, r);
            }
            88..98 if self.encrypted.as_ref().map(|e| e.0) != Some(self.v.selected_subvol()) => {
                let other = self.some_name().unwrap();
                let source = self.files()[&other].data.clone();
                let start = (self.rng.below(LONG) * B) as usize;
                if other == name || start >= source.len() {
                    return;
                }
                let g = self.file(&other);
                let n = (blocks * B).min((source.len() - start) as u64);
                let to = from * B;
                let r = self.v.clone_range(g, start as u64, f, to, n);
                let done = *r.as_ref().unwrap_or(&0) as usize;
                let to = to as usize;
                if done > 0 {
                    grow(&mut data, to + done);
                    data[to..to + done].copy_from_slice(&source[start..start + done]);
                }
                // (Before the first piece the end of the file may have been cleared.)
                self.changed(name, data, r.map(|_| ()));
            }
            _ => {
                let on = self.rng.below(2) == 0;
                match self.v.set_compression(f, on) {
                    Err(NxfsError::NotSupported) => {}
                    r => {
                        self.fits(r);
                    }
                }
            }
        }
    }

    fn attribute(&mut self, name: &str) {
        let f = self.file(name);
        let len = [0, 90, 3000, 30_000][self.rng.below(4) as usize];
        let value = vec![self.rng.next() as u8; len];
        let old = &self.files()[name].value;
        let r = match (len, old.is_empty()) {
            (0, true) => return,
            (0, false) => self.v.remove_xattr(f, b"user.v"),
            _ => self.v.set_xattr(f, b"user.v", &value, 0),
        };
        if self.fits(r) {
            Rc::make_mut(self.files().get_mut(name).unwrap()).value = value;
        }
    }

    fn release_all(&mut self) {
        for f in core::mem::take(&mut self.open) {
            self.v.release(f).unwrap();
        }
    }

    fn select(&mut self, id: u64) {
        self.release_all();
        if let Some((enc, key)) = &self.encrypted
            && *enc == id
            && !self.v.crypt_is_unlocked(id)
        {
            self.v.crypt_unlock(id, key).unwrap();
        }
        self.v.select_subvol(id).unwrap();
    }

    fn remount(&mut self) {
        self.v.sync().unwrap();
        // (Those that are open come to their end at the mount.)
        self.open.clear();
        let clean = self.rng.below(2) == 0;
        // The volume cannot be moved out of `self`, so another one takes its place.
        let other = Watched::new(1024, 256, node_key(MASTER));
        let other = Volume::format_with(other, UUID, HKEY, (1000, 0), 256).unwrap();
        let v = core::mem::replace(&mut self.v, other);
        let dev = if clean {
            v.unmount().unwrap()
        } else {
            v.into_dev()
        };
        self.v = mount(dev);
        self.new_mode();
    }

    fn step(&mut self) {
        self.step += 1;
        let root = self.v.root().unwrap();
        let name = self.some_name();
        let kind = self.rng.below(100);
        match (kind, name) {
            (0..8, _) | (_, None) => {
                let name = format!("f{}", self.step);
                let r = self.v.create(root, name.as_bytes(), 0o644);
                if self.fits(r.map(|_| ())) {
                    self.files().insert(name, Rc::default());
                }
            }
            (8..62, Some(name)) => self.change(&name),
            (62..70, Some(name)) => self.attribute(&name),
            (70..74, Some(name)) => {
                let open = self.rng.below(3) == 0;
                let f = self.file(&name);
                if open {
                    self.v.open(f).unwrap();
                    self.open.push(f);
                }
                let r = self.v.unlink(root, name.as_bytes());
                if self.fits(r) {
                    self.files().remove(&name);
                } else if open {
                    self.open.pop();
                    self.v.release(f).unwrap();
                }
            }
            (74..78, Some(name)) => {
                let other = self.some_name().unwrap();
                if other != name {
                    let r = self
                        .v
                        .rename(root, name.as_bytes(), root, other.as_bytes(), 0);
                    if self.fits(r) {
                        let f = self.files().remove(&name).unwrap();
                        self.files().insert(other, f);
                    }
                }
            }
            (78..83, _) => self.snapshot(),
            (83..87, _) => {
                let ids: Vec<u64> = self.subvols.keys().copied().collect();
                let id = ids[self.rng.below(ids.len() as u64) as usize];
                if id != FIRST_SUBVOL && id != self.v.selected_subvol() {
                    self.delete(id);
                }
            }
            (87..90, _) => {
                let mut ids: Vec<u64> = self.subvols.keys().copied().collect();
                ids.retain(|id| !self.fixed.contains(id));
                let id = ids[self.rng.below(ids.len() as u64) as usize];
                self.select(id);
            }
            (90..92, _) if self.encrypted.is_none() => self.encrypt(),
            (90..94, _) => self.release_all(),
            (94..95, _) => self.remount(),
            (95..97, _) => {
                self.v.sync().unwrap();
                let n = 1 + self.rng.below(6);
                self.v.reclaim(n).unwrap();
            }
            (97..98, _) => self.grow(),
            _ => self.compare(),
        }
    }

    fn grow(&mut self) {
        let now = self.v.store.committed.total_blocks;
        let group = self.v.store.group_size();
        let more = match self.rng.below(4) {
            0 => 17,
            1 => 17 + self.rng.below(30),
            // A few blocks before or behind the beginning of a group.
            2 => group - now % group + 17 + self.rng.below(40),
            _ => 17 + self.rng.below(2 * group),
        };
        let r = self.v.grow(now + more);
        let want = if self.fits(r) { now + more } else { now };
        self.grown += usize::from(want > now);
        assert_eq!(self.v.store.committed.total_blocks, want, "{}", self.what);
        self.compare();
    }

    /// Make an encrypted subvolume and go there.
    fn encrypt(&mut self) {
        self.v.sync().unwrap();
        let (total, used, _) = self.v.statfs();
        if total - used < 250 {
            return;
        }
        let name = format!("e{}", self.step);
        let e = create_enc_root(&mut self.v, name.as_bytes(), MASTER, 4);
        let id = e.0;
        self.subvols.insert(id, Files::new());
        self.encrypted = Some(e);
        self.select(id);
    }

    fn snapshot(&mut self) {
        let sv = self.v.selected_subvol();
        let fixed = self.rng.below(3) == 0;
        if self.subvols.len() > 4 || self.encrypted.as_ref().is_some_and(|e| e.0 == sv) {
            return;
        }
        let name = format!("s{}", self.step);
        match self.v.snapshot(name.as_bytes(), fixed) {
            Ok(id) => {
                self.subvols.insert(id, self.subvols[&sv].clone());
                if fixed {
                    self.fixed.insert(id);
                }
            }
            r => {
                self.fits(r.map(|_| ()));
            }
        }
    }

    fn delete(&mut self, id: u64) {
        let r = self.v.delete_subvol(id);
        r.unwrap_or_else(|e| panic!("{}, step {}: delete {id}: {e:?}", self.what, self.step));
        self.subvols.remove(&id);
        self.fixed.remove(&id);
        if self.encrypted.as_ref().is_some_and(|e| e.0 == id) {
            self.encrypted = None;
        }
    }

    /// What the engine has in memory is what the model says.
    fn compare(&mut self) {
        self.v.sync().unwrap();
        let ctx = format!("{}, step {}", self.what, self.step);
        assert_eq!(self.v.deferred_reclaim_errors, 0, "{ctx}");
        let free = self.v.store.free_runs().unwrap();
        assert_eq!(free, self.v.store.dev.free_runs(), "{ctx}");
        match self.v.in_use_but_free() {
            Err(NxfsError::Locked) => {}
            r => assert_eq!(r, Ok(Vec::new()), "{ctx}"),
        }
        assert!(self.v.store.counters_agree().unwrap(), "{ctx}");
    }

    fn compare_files(&mut self) {
        let was = self.v.selected_subvol();
        for id in self.subvols.keys().copied().collect::<Vec<_>>() {
            if id != self.v.selected_subvol() {
                self.select(id);
            }
            for (name, want) in self.subvols[&id].clone() {
                let ctx = format!("{}, step {}: {name} in {id}", self.what, self.step);
                let f = self.file(&name);
                assert!(self.read(f) == want.data, "{ctx}");
                let value = self.v.get_xattr(f, b"user.v");
                let value = value.unwrap_or_default();
                assert!(value == want.value, "{ctx}: attribute");
            }
        }
        if self.v.selected_subvol() != was {
            self.select(was);
        }
    }

    /// Used blocks without those that a volume with more groups, or one that has grown,
    /// always has.
    fn used(&mut self) -> u64 {
        let fixed = self.v.store.fixed_runs().unwrap();
        self.v.store.used_blocks() - fixed.iter().map(|r| r.1).sum::<u64>()
    }

    /// Delete everything; the volume has to be as empty as a new one.
    fn delete_all(&mut self, empty: u64) {
        self.select(FIRST_SUBVOL);
        self.v.reclaim_on_request = false;
        for id in self.subvols.keys().copied().collect::<Vec<_>>() {
            if id != FIRST_SUBVOL {
                self.delete(id);
            }
        }
        self.v.reclaim(u64::MAX).unwrap();
        let root = self.v.root().unwrap();
        for name in core::mem::take(self.files()).into_keys() {
            let r = self.v.unlink(root, name.as_bytes());
            r.unwrap_or_else(|e| panic!("{}: delete {name}: {e:?}", self.what));
        }
        self.v.sync().unwrap();
        self.v.reclaim(u64::MAX).unwrap();
        self.compare();
        let used = self.used();
        assert!(used <= empty + 8, "{}: {used} of {empty}", self.what);
        clean(&mut self.v);
    }
}

fn from_environment(name: &str, or: u64) -> u64 {
    std::env::var(name).map_or(or, |n| n.parse().unwrap())
}

/// More with `NXFS_HISTORIES`, from `NXFS_FIRST` on.
#[test]
fn every_commit_of_random_histories_fits_the_model_of_the_blocks() {
    let first = from_environment("NXFS_FIRST", 1);
    let histories = from_environment("NXFS_HISTORIES", 8);
    let (mut commits, mut refused, mut half, mut in_place) = (0, 0, 0, 0);
    let (mut kinds, mut grown) = (0, 0);
    for seed in first..first + histories {
        std::println!("history {seed}");
        let mut h = History::new(seed);
        let empty = h.used();
        for n in 1..=300 {
            h.step();
            if n % 100 == 0 {
                h.compare_files();
                h.compare();
                clean(&mut h.v);
            }
        }
        kinds += usize::from(h.encrypted.is_some());
        h.delete_all(empty);
        let dev = &h.v.store.dev;
        commits += dev.commits;
        half += dev.half_deleted;
        in_place += dev.in_place;
        refused += h.refused;
        grown += h.grown;
    }
    std::println!(
        "{commits} commits, {refused} calls without room, {half} with a half deleted \
         subvolume, {in_place} blocks written in place, {kinds} with encryption, \
         larger {grown} times"
    );
    // (A few alone do not meet everything.)
    let all = commits > 500 && refused > 20 && half > 5 && in_place > 20 && kinds > 1 && grown > 8;
    assert!(all || histories < 8);
}
