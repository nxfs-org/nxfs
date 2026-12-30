// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! A model of the blocks of a volume, for tests (SPACE 9, test 2). It is a device that
//! looks at each commit by itself: it reads the slot and all trees as FORMAT describes
//! them, without the code of the engine, and works out what every block is. It stops the
//! test if
//!
//! - something is written over, or given back to the device, that the last commit needs;
//! - an extent item, a reference count, a checksum, a bitmap or a number in the slot is
//!   not what the trees say.
//!
//! Only for one device, and without an unfinished salvage. The only damage it knows is a
//! lost bitmap block (`lose`): then the group must give no block.

use alloc::collections::BTreeMap;
use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;

use super::closed_node::NodeKey;
use super::crypt::aes_256_gcm_siv_decrypt_detached;
use super::format::*;
use crate::format::sealed::{node_aad, nonce};
use crate::storage::{BlockDevice, MemoryDisk, crc32c};

/// What a block is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum What {
    Free,
    /// A node of a tree of the volume.
    Volume,
    /// The copy of a bitmap block that counts, and the other one.
    Bitmap,
    Spare,
    /// One of the 17 blocks before an old end of a volume that has grown.
    OldEnd,
    /// A node of a subvolume or of its tags.
    Node,
    /// In an extent of data, but in no mapping.
    Unmapped,
    Written,
    /// Preallocated, and only one subvolume knows it: it is written in place.
    Room,
    SharedRoom,
}

/// The commit, key, value, run number to begin with, shared.
type EachItem<'a> = dyn FnMut(&mut Commit, &Key, &[u8], u16, bool) + 'a;

/// A node as it is on the disk: level, and the entries.
struct Raw {
    level: u8,
    entries: Vec<(Key, Vec<u8>)>,
}

struct Item {
    len: u64,
    references: u64,
    generation: u64,
    is_node: bool,
    owner: u64,
    encrypted: bool,
    level: u8,
    crc: u32,
    found: u64,
}

/// The place that a deletion has reached (FORMAT 7.5).
#[derive(Clone, Copy)]
struct Cursor {
    key: Key,
    level: u8,
    index: u16,
}

#[derive(Default)]
struct Commit {
    generation: u64,
    /// Where the last group ends.
    end: u64,
    what: Vec<What>,
    items: BTreeMap<u64, Item>,
    sums: BTreeMap<u64, u32>,
    /// Blocks of encrypted subvolumes that have a tag.
    tagged: BTreeMap<u64, u64>,
    /// Preallocated blocks, and the first subvolume that has them.
    room: BTreeMap<u64, u64>,
}

pub(super) struct Watched {
    pub(super) disk: MemoryDisk,
    /// Blocks of a group.
    group: u64,
    /// Of all encrypted subvolumes.
    key: NodeKey,
    nodes: BTreeMap<u64, Rc<Raw>>,
    last: Commit,
    /// Lost bitmap blocks: where, and the CRC that the item has.
    lost: BTreeMap<u64, u32>,
    fresh: Vec<u64>,
    /// How many commits were looked at.
    pub(super) commits: usize,
    /// Subvolumes that were half deleted in one of them.
    pub(super) half_deleted: usize,
    /// Blocks that were written in place.
    pub(super) in_place: usize,
}

fn end_of_data(total: u64) -> u64 {
    total - 1 - RING_SLOTS
}

/// A last piece with less than 1024 blocks (with the small groups of tests: a quarter
/// of a group) of the data region has no group.
fn groups_end(total: u64, group: u64) -> u64 {
    let end = end_of_data(total);
    match end % group {
        rest if rest < (group / 4).min(1024) => end - rest,
        _ => end,
    }
}

fn key_at(b: &[u8], at: usize) -> Key {
    Key::new(get_u64(b, at), b[at + 8], get_u64(b, at + 9))
}

impl Watched {
    pub(super) fn new(blocks: usize, group: u32, key: NodeKey) -> Self {
        Self::over(MemoryDisk::new(blocks), group, key)
    }

    /// A volume that exists already: `look_now` looks at its last commit.
    pub(super) fn over(disk: MemoryDisk, group: u32, key: NodeKey) -> Self {
        Self {
            disk,
            group: group.into(),
            key,
            nodes: BTreeMap::new(),
            last: Commit::default(),
            lost: BTreeMap::new(),
            fresh: Vec::new(),
            commits: 0,
            half_deleted: 0,
            in_place: 0,
        }
    }

    fn get(&self, block: u64) -> [u8; BLOCK] {
        let mut b = [0; BLOCK];
        self.disk.read_block(block, &mut b).unwrap();
        b
    }

    /// The runs of free blocks of the last commit: (start, length).
    pub(super) fn free_runs(&self) -> Vec<(u64, u64)> {
        let mut out: Vec<(u64, u64)> = Vec::new();
        for (b, what) in (0..).zip(&self.last.what) {
            if *what != What::Free || !(FIRST_DATA_BLOCK..self.last.end).contains(&b) {
                continue;
            }
            match out.last_mut() {
                // (A run ends with its group.)
                Some((s, l)) if *s + *l == b && b % self.group != 0 => *l += 1,
                _ => out.push((b, 1)),
            }
        }
        out
    }

    pub(super) fn what(&self, block: u64) -> What {
        self.last.what[block as usize]
    }

    /// The size of the volume. (Of one that is being made: that of the device.)
    fn total(&self) -> u64 {
        match self.last.what.len() as u64 {
            0 => self.disk.total_blocks(),
            n => n,
        }
    }

    pub(super) fn look_now(&mut self) {
        let total = self.disk.total_blocks();
        let slots = (0..RING_SLOTS).map(|i| self.get(slot_blocks(total, i)[0]));
        let newest = slots.max_by_key(|s| get_u64(s, 32)).unwrap();
        self.look(&newest);
    }

    /// Damage this block, which holds a bitmap that counts.
    pub(super) fn lose(&mut self, bitmap: u64) {
        assert_eq!(self.what(bitmap), What::Bitmap);
        self.lost.insert(bitmap, crc32c(&self.get(bitmap)));
        self.disk.write_block(bitmap, &[0x33; BLOCK]).unwrap();
    }

    /// The last commit may need this block as it is.
    fn assert_not_needed(&mut self, block: u64, why: &str) {
        let Some(&what) = self.last.what.get(block as usize) else {
            return; // the volume is being made
        };
        if !(FIRST_DATA_BLOCK..end_of_data(self.total())).contains(&block) {
            return;
        }
        self.in_place += usize::from(what == What::Room);
        assert!(
            matches!(what, What::Free | What::Spare | What::Room),
            "block {block} is {why}, and it is {what:?} in commit {}",
            self.last.generation
        );
    }

    /// If this place of the rings has a new commit now, in both of them, look at it.
    fn look_at_place(&mut self, place: u64) {
        let a = self.get(slot_blocks(self.total(), place)[0]);
        let new = a[..8] == *b"NXFSCMT\0" && get_u64(&a, 32) > self.last.generation;
        if !new {
            return;
        }
        // (The slot says where the second ring is.)
        let b = self.get(slot_blocks(get_u64(&a, 40), place)[1]);
        if new && a == b && get_u32(&a, BLOCK - 4) == crc32c(&a[..BLOCK - 4]) {
            self.look(&a);
        }
    }

    /// The node that a pointer names. It must be the right one.
    fn node(&mut self, ptr: &[u8]) -> Rc<Raw> {
        let (block, generation) = (get_u64(ptr, 0), get_u64(ptr, 8));
        if let Some(n) = self.nodes.get(&block) {
            return n.clone();
        }
        let mut b = self.get(block);
        let crc = get_u32(&b, 4);
        assert_eq!(crc, crc32c(&b[8..]), "node {block}");
        assert_eq!(crc, get_u32(ptr, 16), "node {block}");
        assert_eq!(get_u64(&b, 24), block);
        assert_eq!(get_u64(&b, 40), generation, "node {block}");
        assert_eq!(b[48], ptr[20], "node {block}");
        let (head, first) = match ptr[21] {
            1 => (52, 96),
            2 => {
                let tag: [u8; 16] = b[52..68].try_into().unwrap();
                assert_eq!(tag, ptr[24..40], "node {block}");
                let nonce = nonce(block, generation).unwrap();
                let aad = node_aad(&b);
                let text = &mut b[68..];
                aes_256_gcm_siv_decrypt_detached(self.key.as_bytes(), &nonce, &aad, text, &tag)
                    .unwrap();
                (68, 120)
            }
            kind => panic!("a pointer of kind {kind} to {block}"),
        };
        let (count, len) = (get_u16(&b, head) as usize, get_u16(&b, head + 2) as usize);
        let level = b[48];
        let entries = (0..count).map(|i| first + i * len).map(|at| {
            let value = match level {
                0 => {
                    let from = get_u16(&b, at + 17) as usize;
                    &b[from..from + get_u16(&b, at + 19) as usize]
                }
                _ => &b[at + 17..at + len],
            };
            (key_at(&b, at), value.to_vec())
        });
        let raw = Rc::new(Raw {
            level,
            entries: entries.collect(),
        });
        self.nodes.insert(block, raw.clone());
        raw
    }

    /// All items of a tree of the volume, and the number of its nodes.
    fn volume_tree(&mut self, c: &mut Commit, ptr: &[u8]) -> (Vec<(Key, Vec<u8>)>, u64) {
        let (mut items, mut nodes) = (Vec::new(), 0);
        let mut stack = vec![ptr.to_vec()];
        while let Some(ptr) = stack.pop() {
            if get_u64(&ptr, 0) == 0 {
                continue;
            }
            nodes += 1;
            c.claim(get_u64(&ptr, 0), 1, What::Volume);
            let n = self.node(&ptr);
            if n.level == 0 {
                items.extend(n.entries.iter().cloned());
            } else {
                stack.extend(n.entries.iter().rev().map(|e| e.1.clone()));
            }
        }
        (items, nodes)
    }

    /// Count the references of the tree `ptr` of the subvolume `sv`, from `cursor` on if
    /// it is being deleted. The items of the leaves go to `f`: (key, value, run number
    /// to begin with, shared).
    fn subvol_tree(
        &mut self,
        c: &mut Commit,
        ptr: &[u8],
        cursor: Option<Cursor>,
        f: &mut EachItem<'_>,
    ) {
        let mut stack = vec![(ptr.to_vec(), cursor, false)];
        while let Some((ptr, cursor, shared)) = stack.pop() {
            let block = get_u64(&ptr, 0);
            if block == 0 {
                continue;
            }
            let item = c.items.get_mut(&block);
            let item = item.unwrap_or_else(|| panic!("node {block} has no extent item"));
            assert!(item.is_node && item.len == 1, "node {block}");
            assert_eq!(item.generation, get_u64(&ptr, 8), "node {block}");
            assert_eq!(item.crc, get_u32(&ptr, 16), "node {block}");
            assert_eq!(item.level, ptr[20], "node {block}");
            item.found += 1;
            if item.found > 1 {
                continue;
            }
            // (A deletion does not enter a shared node.)
            let cursor = cursor.filter(|_| item.references == 1);
            let shared = shared || item.references > 1;
            let n = self.node(&ptr);
            if n.level == 0 {
                for (k, v) in &n.entries {
                    let first = match cursor {
                        // All that the leaf holds has gone.
                        Some(at) if at.level > 0 || *k < at.key => continue,
                        Some(at) if *k == at.key => at.index,
                        _ => 0,
                    };
                    f(c, k, v, first, shared);
                }
                continue;
            }
            for (i, (_, child)) in n.entries.iter().enumerate() {
                let next = n.entries.get(i + 1).map(|e| e.0);
                match cursor {
                    // What lies before the cursor, or all of it if this node is named.
                    Some(at) if at.level > n.level || next.is_some_and(|k| k <= at.key) => {}
                    Some(at) if n.entries[i].0 <= at.key || i == 0 => {
                        stack.push((child.clone(), Some(at), shared));
                    }
                    _ => stack.push((child.clone(), None, shared)),
                }
            }
        }
    }

    /// Everything that the commit in `slot` says, compared with itself.
    fn look(&mut self, slot: &[u8; BLOCK]) {
        let generation = get_u64(slot, 32);
        let total = get_u64(slot, 40);
        let end = end_of_data(total);
        let mut c = Commit {
            generation,
            end: groups_end(total, self.group),
            what: vec![What::Free; total as usize],
            ..Commit::default()
        };
        for n in old_sizes(slot) {
            for b in n - 17..n {
                // (Two old ends are at least 17 blocks apart.)
                c.claim(b, 1, What::OldEnd);
            }
        }
        let mut nodes = [0; 6];
        let (extents, n) = self.volume_tree(&mut c, &slot[168..192]);
        nodes[1] = n;
        let (groups, n) = self.volume_tree(&mut c, &slot[192..216]);
        nodes[2] = n;
        let (roots, n) = self.volume_tree(&mut c, &slot[144..168]);
        nodes[0] = n;
        let mut sums = Vec::new();
        if let Some((_, v)) = roots
            .iter()
            .find(|(k, _)| *k == Key::new(4, T_ROOT_ITEM, 0))
        {
            (sums, nodes[3]) = self.volume_tree(&mut c, &v[..24]);
        }

        // Extent items and bitmaps: no two have a block in common.
        let size = self.group;
        for (k, v) in &extents {
            assert_eq!(k.ty, T_EXTENT);
            let (start, len) = (k.objectid, k.offset);
            assert!(start >= FIRST_DATA_BLOCK && start + len <= end, "{k:?}");
            assert_eq!(start / size, (start + len - 1) / size, "{k:?}: two groups");
            let is_node = get_u32(v, 16) & 2 != 0;
            let what = if is_node { What::Node } else { What::Unmapped };
            c.claim(start, len, what);
            let item = Item {
                len,
                references: get_u64(v, 0),
                generation: get_u64(v, 8),
                is_node,
                owner: get_u64(v, 32),
                encrypted: v[24] == 3,
                level: v[25],
                crc: get_u32(v, 20),
                found: 0,
            };
            c.items.insert(start, item);
        }
        let copies = (size / (8 * BLOCK as u64)).max(1);
        for (_, v) in &groups {
            for i in 0..copies {
                let valid = u64::from(v[17] >> i & 1);
                for copy in 0..2 {
                    let counts = v[18] >> i & 1 != 0 && copy == valid;
                    let what = if counts { What::Bitmap } else { What::Spare };
                    c.claim(get_u64(v, 8) + copy * copies + i, 1, what);
                }
            }
        }
        for (k, v) in sums {
            assert_eq!((k.ty, k.objectid % 256, k.offset), (T_CSUM, 0, 0));
            let mut at = 32;
            for i in (0..256).filter(|i| v[i / 8] >> (i % 8) & 1 != 0) {
                c.sums.insert(k.objectid + i as u64, get_u32(&v, at));
                at += 4;
            }
            assert_eq!((at, at > 32), (v.len(), true), "{k:?}");
        }

        self.subvolumes(&mut c, &roots, slot);
        for (start, item) in &c.items {
            assert_eq!(item.found, item.references, "references of {start}");
        }
        self.compare_sums(&c);
        self.compare_bitmaps(&c, &groups, slot);
        let counted = [336, 344, 352, 360, 368, 376].map(|at| get_u64(slot, at));
        assert_eq!(counted, nodes, "nodes of the trees of the volume");
        assert_eq!(get_u64(slot, 384), extents.len() as u64, "extent items");

        self.commits += 1;
        self.fresh.clear();
        self.last = c;
    }

    fn subvolumes(&mut self, c: &mut Commit, roots: &[(Key, Vec<u8>)], slot: &[u8; BLOCK]) {
        let mut all: Vec<&(Key, Vec<u8>)> = roots.iter().filter(|e| e.0.ty == T_SUBVOL).collect();
        // Those that are being deleted come last: what is left of a node there can be
        // whole in another tree.
        all.sort_by_key(|(k, v)| (v[84] & 2, k.objectid));
        for (k, v) in all {
            let sv = k.objectid;
            let deleted = v[84] & 2 != 0;
            let encrypted = v[84] & 8 != 0;
            let cursor = Cursor {
                key: key_at_cursor(v),
                level: v[153],
                index: get_u16(v, 154),
            };
            if deleted && encrypted {
                // Nobody can read its tree: its items say what is left.
                for (start, item) in &mut c.items {
                    if item.owner == sv && (item.is_node || item.encrypted) {
                        assert!(*start >= get_u64(v, 136), "{start} of subvolume {sv}");
                        item.found = item.references;
                    }
                }
                self.half_deleted += 1;
                continue;
            }
            self.half_deleted += usize::from(deleted);
            assert!(get_u64(v, 0) == 0 || v[20] < slot[392], "height of {sv}");
            let mut tags = Vec::new();
            let by = (sv, encrypted);
            let from = deleted.then_some(cursor);
            self.subvol_tree(
                c,
                &v[..40],
                from,
                &mut |c, k, v, first, shared| match k.ty {
                    T_EXTENT_DATA if v[0] == 0 || v[0] == 2 => {
                        let map = (get_u64(v, 8), get_u64(v, 16), get_u64(v, 40));
                        c.map(map, v[0] == 0, shared, by);
                    }
                    T_XATTR => {
                        for (i, map) in runs(v).into_iter().enumerate() {
                            if i >= usize::from(first) {
                                c.map(map, true, shared, by);
                            }
                        }
                    }
                    _ if k.ty == T_CRYPT_META => tags = v[16..56].to_vec(),
                    _ => {}
                },
            );
            if !tags.is_empty() && get_u64(&tags, 0) != 0 {
                assert!(tags[20] < slot[393], "height of the tags of {sv}");
                self.subvol_tree(c, &tags, None, &mut |c, k, v, _, _| {
                    assert_eq!((k.ty, k.objectid % 64, k.offset), (T_CRYPT_TAG, 0, 0));
                    let mask = get_u64(v, 0);
                    assert_eq!(v.len(), 8 + 16 * mask.count_ones() as usize, "{k:?}");
                    for i in (0..64).filter(|i| mask >> i & 1 != 0) {
                        c.tagged.insert(k.objectid + i, sv);
                    }
                });
            }
        }
    }

    /// Exactly the written blocks have checksums, and in an encrypted subvolume tags.
    fn compare_sums(&self, c: &Commit) {
        for (start, item) in c.items.iter().filter(|x| !x.1.is_node) {
            for b in *start..start + item.len {
                let (sum, tag) = (c.sums.contains_key(&b), c.tagged.get(&b));
                let what = c.what[b as usize];
                match what {
                    What::Written => assert!(sum, "written block {b} has no checksum"),
                    What::Room | What::SharedRoom => assert!(!sum, "{what:?} {b} has a checksum"),
                    _ => {}
                }
                match what {
                    What::Written if item.encrypted => {
                        assert_eq!(tag, Some(&item.owner), "tag of block {b}");
                    }
                    What::Unmapped if item.encrypted => {}
                    _ => assert_eq!(tag, None, "tag of block {b}"),
                }
            }
        }
        for &b in c.sums.keys().chain(c.tagged.keys()) {
            let in_data = matches!(c.what[b as usize], What::Written | What::Unmapped);
            assert!(in_data, "a checksum or tag of block {b}");
        }
        for b in &self.fresh {
            if let Some(&sum) = c.sums.get(b) {
                assert_eq!(crc32c(&self.get(*b)), sum, "content of block {b}");
            }
        }
    }

    fn compare_bitmaps(&self, c: &Commit, groups: &[(Key, Vec<u8>)], slot: &[u8; BLOCK]) {
        const BITS: u64 = 8 * BLOCK as u64;
        let end = end_of_data(get_u64(slot, 40));
        let copies = (self.group / BITS).max(1);
        let (mut all, mut covered) = (0, 0);
        for (k, v) in groups {
            assert_eq!((k.objectid, k.ty), (covered, T_GROUP));
            covered = k.objectid + k.offset;
            let inside = |b: u64| (FIRST_DATA_BLOCK..covered.min(end)).contains(&b);
            let (mut used, mut closed) = (0, false);
            for i in 0..copies {
                let from = k.objectid + i * BITS;
                let written = v[18] >> i & 1 != 0;
                let at = get_u64(v, 8) + u64::from(v[17] >> i & 1) * copies + i;
                let crc = get_u32(v, 24 + 4 * i as usize);
                let bitmap = written.then(|| self.get(at));
                let lost = bitmap.is_some_and(|bits| crc32c(&bits) != crc);
                assert!(
                    !lost || self.lost.get(&at) == Some(&crc),
                    "bitmap {i} of {k:?}"
                );
                closed |= lost;
                for b in from..(from + BITS).min(covered) {
                    let n = (b - from) as usize;
                    let what = c.what[b as usize];
                    let in_use = !inside(b) || what != What::Free;
                    used += u64::from(inside(b) && in_use);
                    let bit = match &bitmap {
                        _ if lost => in_use,
                        Some(bits) => bits[n / 8] >> (n % 8) & 1 != 0,
                        // One that was never written stands for this.
                        None => {
                            let fixed = matches!(what, What::Bitmap | What::Spare | What::OldEnd);
                            !inside(b) || fixed
                        }
                    };
                    assert_eq!(bit, in_use, "the bit of block {b} ({k:?})");
                }
                let behind = (covered.max(from) - from).min(BITS) as usize;
                if let Some(bits) = bitmap.filter(|_| !lost) {
                    let last = behind.next_multiple_of(8);
                    assert!((behind..last).all(|n| bits[n / 8] >> (n % 8) & 1 != 0));
                    assert!(bits[last / 8..].iter().all(|b| *b == 0xff), "behind {k:?}");
                }
            }
            assert_eq!(get_u64(v, 0), used, "`used` of {k:?}");
            if closed && !self.last.what.is_empty() {
                let new = (k.objectid..covered).find(|&b| {
                    let free = |c: &Commit| c.what[b as usize] == What::Free;
                    free(&self.last) && !free(c)
                });
                assert_eq!(new, None, "a closed group gave this block");
            }
            all += used;
        }
        assert_eq!(get_u64(slot, 240), all, "`used_blocks`");
        assert_eq!(covered.min(end), c.end, "the last group");
        for b in c.end..end {
            let what = c.what[b as usize];
            let free = matches!(what, What::Free | What::OldEnd);
            assert!(free, "block {b} is in no group, and it is {what:?}");
        }
    }
}

/// The sizes in record 3 of a slot.
fn old_sizes(slot: &[u8; BLOCK]) -> Vec<u64> {
    let mut at = usize::from(get_u16(slot, 10));
    while at + 8 <= 4088 && get_u16(slot, at) != 0 {
        let len = get_u32(slot, at + 4) as usize;
        if get_u16(slot, at) == 3 {
            let sizes = (0..len / 8).map(|i| get_u64(slot, at + 8 + 8 * i));
            return sizes.collect();
        }
        at += 8 + len.next_multiple_of(8);
    }
    Vec::new()
}

/// The cursor has another order than a key.
fn key_at_cursor(v: &[u8]) -> Key {
    Key::new(get_u64(v, 136), v[152], get_u64(v, 144))
}

/// The runs of all values in an item XATTR: (start, length, generation).
fn runs(v: &[u8]) -> Vec<(u64, u64, u64)> {
    let mut out = Vec::new();
    let mut at = 1;
    while at < v.len() {
        at += 1 + usize::from(v[at]);
        let (kind, stored) = (v[at], usize::from(get_u16(v, at + 5)));
        at += 7;
        if kind == 1 {
            let generation = get_u64(v, at);
            for i in 0..usize::from(v[at + 8]) {
                let run = at + 9 + 16 * i;
                out.push((get_u64(v, run), get_u64(v, run + 8), generation));
            }
        }
        at += stored;
    }
    out
}

impl Commit {
    fn claim(&mut self, start: u64, len: u64, what: What) {
        for b in start..start + len {
            let old = core::mem::replace(&mut self.what[b as usize], what);
            assert_eq!(old, What::Free, "block {b} is {what:?} too");
        }
    }

    /// A mapping of a file or an attribute `by` a subvolume: which one, and whether it is
    /// encrypted.
    fn map(&mut self, m: (u64, u64, u64), written: bool, shared: bool, by: (u64, bool)) {
        let (start, len, generation) = m;
        let item = self.items.range_mut(..=start).next_back();
        let (first, item) = item.unwrap_or_else(|| panic!("mapping {m:?} without an item"));
        let inside = start + len <= first + item.len && !item.is_node;
        assert!(inside, "mapping {m:?} is not inside an item");
        assert!(item.generation <= generation, "mapping {m:?}");
        let (sv, encrypted) = by;
        assert_eq!(item.encrypted, encrypted, "mapping {m:?}");
        assert!(!encrypted || item.owner == sv, "mapping {m:?}");
        item.found += 1;
        for b in start..start + len {
            let old = self.what[b as usize];
            let other = match written {
                true => None,
                false => self.room.insert(b, sv),
            };
            self.what[b as usize] = match (old, written, other) {
                (What::Unmapped, true, _) => What::Written,
                (What::Unmapped, false, _) if shared => What::SharedRoom,
                (What::Unmapped, false, _) => What::Room,
                // Clones and snapshots.
                (What::Written, true, _) => What::Written,
                // Only a snapshot shares these.
                (What::Room | What::SharedRoom, false, Some(o)) if o != sv => What::SharedRoom,
                _ => panic!("block {b} is {old:?}, and written: {written} in {sv}"),
            };
        }
    }
}

impl BlockDevice for Watched {
    fn total_blocks(&self) -> u64 {
        self.disk.total_blocks()
    }

    fn read_block(&self, b: u64, buf: &mut [u8; BLOCK]) -> core::result::Result<(), i32> {
        self.disk.read_block(b, buf)
    }

    fn write_block(&mut self, b: u64, buf: &[u8; BLOCK]) -> core::result::Result<(), i32> {
        // (An old slot or label at an old end goes.)
        if *buf != [0; BLOCK] || self.last.what.get(b as usize) != Some(&What::OldEnd) {
            self.assert_not_needed(b, "written");
        }
        self.nodes.remove(&b);
        self.fresh.push(b);
        self.disk.write_block(b, buf)?;
        // (While the volume grows, the second ring is at the end of the device.)
        let totals = [self.total(), self.disk.total_blocks()];
        let in_ring = |i: &u64| totals.iter().any(|&t| slot_blocks(t, *i).contains(&b));
        if let Some(place) = (0..RING_SLOTS).find(in_ring) {
            self.look_at_place(place);
        }
        Ok(())
    }

    fn resize(&mut self, blocks: u64) -> core::result::Result<(), i32> {
        self.disk.resize(blocks)
    }

    fn flush(&mut self) -> core::result::Result<(), i32> {
        self.disk.flush()
    }

    fn discard(&mut self, start: u64, count: u64) -> core::result::Result<(), i32> {
        for b in start..start + count {
            self.assert_not_needed(b, "given back");
            assert_ne!(self.what(b), What::Room, "block {b} is given back");
            self.nodes.remove(&b);
            // (What is read there later can be anything.)
            self.disk.write_block(b, &[0xdb; BLOCK])?;
        }
        Ok(())
    }
}
