// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! A damaged inner node of a plain tree is built again (REPAIR 4.1). It holds nothing
//! that is not written elsewhere too: the limits of its children stand in them, and the
//! pointers to them in their extent items. Its own CRC, which is in the pointer to it,
//! shows whether the result is right.

use super::super::super::node::{Body, Expect, MAX_INTERNAL, Node};
use super::*;
use crate::format::END_SUBVOL;
use crate::format::node::{LEAF_ENTRY, Shape};
use crate::format::registry::NODE_PLAIN;

/// Bytes that a child takes, as `fill` counts them.
const CHILD: u16 = Shape::Plain.child_entry() as u16;
/// Largest `fill` that there can be.
const MAX_FILL: u16 = (BLOCK - Shape::Plain.entries()) as u16;
/// Gaps between children for which both possible keys are tried.
const MAX_TWO_KEYS: usize = 10;
/// Places times nodes that are tried for a child that cannot be read. With more of them
/// 32 bits of CRC would prove less.
const MAX_PLACES: usize = 16;

/// A damaged inner node.
struct Lost {
    ptr: TreePtr,
    owner: u64,
    /// The trees that lead to it.
    trees: BTreeSet<u64>,
    /// The limits that their nodes give it.
    lows: BTreeSet<Key>,
    highs: BTreeSet<Option<Key>>,
    /// It is the root of a tree.
    root: bool,
    /// How many children it had. Nobody says it for a root.
    children: Option<usize>,
}

impl Lost {
    /// The keys that are its own for certain.
    fn limits(&self) -> (Key, Option<Key>) {
        let high = self.highs.iter().flatten().min().copied();
        (self.lows.last().copied().unwrap_or(Key::MIN), high)
    }

    fn holds(&self, n: &Unnamed, (low, high): (Key, Option<Key>)) -> bool {
        let (from, to) = self.limits();
        n.ptr.level + 1 == self.ptr.level
            && n.ptr.generation <= self.ptr.generation
            && from <= low
            && !ends_later(high, to)
    }

    fn meets(&self, other: &Lost) -> bool {
        let ((a, b), (c, d)) = (self.limits(), other.limits());
        b.is_none_or(|b| c < b) && d.is_none_or(|d| a < d)
    }
}

/// Whether the limit `a` comes after `b` (`None`: no limit).
fn ends_later(a: Option<Key>, b: Option<Key>) -> bool {
    b.is_some_and(|b| a.is_none_or(|a| a > b))
}

/// A node with more references than nodes that can be read have pointers to it.
struct Unnamed {
    ptr: TreePtr,
    owner: u64,
    /// So many more.
    more: u64,
    /// Its limits and its `fill`, if it can be read.
    found: Option<((Key, Option<Key>), u16)>,
}

/// A child that was found: its limits, and the pointer to it.
type Child = (Key, Option<Key>, TreePtr);

#[derive(Default)]
struct Survey {
    lost: Vec<Lost>,
    unnamed: Vec<Unnamed>,
    /// A deleted tree is damaged too, and what its nodes named looks the same; or an
    /// extent item cannot be used that may be one of a node.
    more_hidden: bool,
}

/// A node that is read in the place of a damaged one.
struct StandIn {
    node: Node,
    /// How many children were found.
    children: usize,
    /// Its CRC would have proved it if all of them were the right ones, or nothing says
    /// how many there were: something that is not of the newest state can be among them.
    unsure: bool,
}

impl<D: BlockDevice> Volume<D> {
    /// Build the damaged inner nodes of plain trees again, and write those that their
    /// CRC proves where they stood. With `stand_in` the others are read from memory
    /// until this repair ends, if there can be no doubt about their children: enough
    /// for a salvage, which makes a new tree. `true`: there was one at least.
    #[inline(never)]
    pub(super) fn rebuild_inner_nodes(
        &mut self,
        off: &OffLimits,
        stand_in: bool,
        log: &mut RepairLog,
    ) -> Result<bool> {
        let mut any = false;
        // (One that is refused although its CRC is right is not written again.)
        let mut tried = BTreeSet::new();
        // A node that is there again can show what one below it must have been.
        loop {
            let s = self.survey_nodes(off)?;
            let mut done = false;
            for lost in &s.lost {
                if tried.contains(&lost.ptr.block) {
                    continue;
                }
                let Some(b) = self.proven_node(lost, &s)? else {
                    continue;
                };
                tried.insert(lost.ptr.block);
                if self.store.put_back_node(&lost.ptr, &b)? {
                    log.actions.push(format!(
                        "node {} (level {}) of subvolume {} was damaged: built again from its children, and its checksum proves it",
                        lost.ptr.block,
                        lost.ptr.level,
                        name_trees(lost)
                    ));
                    done = true;
                }
            }
            if !done && stand_in && self.can_stand_in(off) && !s.more_hidden {
                // (The highest first: they say more about the others.)
                let mut level = 0;
                for lost in &s.lost {
                    if lost.ptr.level < level {
                        break;
                    }
                    // (Nobody goes on with a new tree that is damaged.)
                    if !lost.trees.iter().all(|t| off.odd.damaged.contains(t)) {
                        continue;
                    }
                    let Some(n) = self.likely_node(lost, &s)? else {
                        continue;
                    };
                    log.actions.push(format!(
                        "node {} (level {}) of subvolume {} is damaged: {} children were found without it",
                        lost.ptr.block,
                        lost.ptr.level,
                        name_trees(lost),
                        n.children
                    ));
                    if n.unsure {
                        log.lost.push(format!(
                            "subvolume {}: node {} above others is damaged: nothing proves that what was found is all of the newest state, and nothing else",
                            name_trees(lost),
                            lost.ptr.block
                        ));
                    }
                    self.store.set_stand_in(lost.ptr, n.node);
                    level = lost.ptr.level;
                    done = true;
                }
            }
            if !done {
                return Ok(any);
            }
            any = true;
        }
    }

    /// Whether every tree that can have plain nodes is known.
    fn can_stand_in(&self, off: &OffLimits) -> bool {
        off.lost.is_empty()
            && !off.unknown
            && off.odd.in_root.is_empty()
            && off.odd.later.is_empty()
            && self.store.seen_through.values().all(Option::is_some)
    }

    /// Damaged inner nodes, the highest first, and the nodes that something must have
    /// named that cannot be read.
    #[inline(never)]
    fn survey_nodes(&mut self, off: &OffLimits) -> Result<Survey> {
        let mut s = Survey::default();
        let encrypted: BTreeSet<u64> = self
            .subvol_entries()?
            .into_iter()
            .filter(|(_, flags)| flags & SUBVOL_F_ENCRYPTED != 0)
            .map(|(id, _)| id)
            .collect();
        // Node -> pointers to it, and `fill` in them.
        let mut named: BTreeMap<u64, (u64, u16)> = BTreeMap::new();
        let mut read: BTreeSet<u64> = BTreeSet::new();
        let mut seen: BTreeSet<u64> = BTreeSet::new();
        let mut bad: Vec<(u64, Expect)> = Vec::new();
        let mut roots: BTreeSet<u64> = BTreeSet::new();
        for t in self.repair_trees(off)? {
            let of = new_tree_owner(t);
            if !(FIRST_SUBVOL..END_SUBVOL).contains(&of) || encrypted.contains(&of) {
                continue;
            }
            let root = self.store.root_ptr_shared(t)?;
            if root.is_none() {
                continue;
            }
            named.entry(root.block).or_default().0 += 1;
            roots.insert(root.block);
            let stop = Cell::new(None);
            self.store.walk_shared_resilient(
                t,
                &mut seen,
                &mut |b, n, first| {
                    read.insert(b);
                    if first {
                        name_children(n, &mut named);
                    }
                    stop.get().map_or(Ok(()), Err)
                },
                &mut |exp, e| match e {
                    NxfsError::Corrupted => bad.push((t, exp)),
                    e => stop.set(Some(e)),
                },
            )?;
            if let Some(e) = stop.get() {
                return Err(e);
            }
        }
        let mut lost: BTreeMap<u64, Lost> = BTreeMap::new();
        for (t, exp) in &bad {
            read.insert(exp.block);
            // (Block 0: a stand-in has nothing there.)
            if exp.level == 0 || exp.block == 0 {
                continue;
            }
            let fill = named.get(&exp.block).map_or(0, |n| n.1);
            let l = lost.entry(exp.block).or_insert_with(|| Lost {
                ptr: exp.ptr(),
                owner: 0,
                trees: BTreeSet::new(),
                lows: BTreeSet::new(),
                highs: BTreeSet::new(),
                root: roots.contains(&exp.block),
                children: (fill > 0 && fill.is_multiple_of(CHILD))
                    .then_some(usize::from(fill / CHILD)),
            });
            l.trees.insert(*t);
            l.lows.insert(exp.low);
            l.highs.insert(exp.high);
        }
        if lost.is_empty() {
            return Ok(s);
        }
        s.more_hidden = named.keys().any(|b| *b != 0 && !read.contains(b));

        let mut nodes: Vec<(TreePtr, u64, u64)> = Vec::new();
        let mut hidden = false;
        self.store
            .range_visit(EXTENT_TREE, Key::MIN, Key::MAX, usize::MAX, |k, v| {
                let item = match k.ty {
                    T_EXTENT => but_no_mem(ExtentItem::decode(k, v))?,
                    _ => None,
                };
                hidden |= item.is_none();
                if let Some(item) = item
                    && let BackRef::Meta { owner, level } = item.backref
                    && (FIRST_SUBVOL..END_SUBVOL).contains(&owner)
                    && !encrypted.contains(&owner)
                {
                    let ptr = TreePtr {
                        crc: item.crc,
                        ..TreePtr::open(k.objectid, item.generation, level, NODE_PLAIN)
                    };
                    if let Some(l) = lost.get_mut(&k.objectid)
                        && l.ptr.same_node(&ptr)
                        && l.ptr.crc == ptr.crc
                    {
                        l.owner = owner;
                    }
                    try_push(&mut nodes, (ptr, owner, item.refcount))?;
                }
                Ok(true)
            })?;
        s.more_hidden |= hidden;
        // From the top: what an unnamed node names is not unnamed itself.
        nodes.sort_by_key(|(ptr, ..)| core::cmp::Reverse(ptr.level));
        for (ptr, owner, count) in nodes {
            let pointers = named.get(&ptr.block).map_or(0, |n| n.0);
            let Some(more) = count.checked_sub(pointers).filter(|n| *n > 0) else {
                continue;
            };
            let n = self.store.node_without_parent(owner, ptr)?;
            if let Some(n) = &n
                && read.insert(ptr.block)
            {
                name_children(n, &mut named);
            }
            s.unnamed.push(Unnamed {
                ptr,
                owner,
                more,
                found: n.map(|n| ((n.low, n.high), n.fill())),
            });
        }
        // (What has no extent item of its own could be anything.)
        s.more_hidden |= lost.values().any(|l| l.owner == 0);
        s.lost = lost.into_values().filter(|l| l.owner != 0).collect();
        s.lost.sort_by_key(|l| core::cmp::Reverse(l.ptr.level));
        Ok(s)
    }

    /// The bytes of `lost`, if there are children with which its CRC is right.
    #[inline(never)]
    fn proven_node(&self, lost: &Lost, s: &Survey) -> Result<Option<Box<[u8; BLOCK]>>> {
        let (children, _) = children_of(lost, s);
        if children.is_empty() {
            return Ok(None);
        }
        let mut try_out = Attempt {
            lost,
            uuid: self.store.label.volume_uuid,
            b: try_boxed_zero_block()?,
        };
        if lost.children.is_none_or(|n| n == children.len()) && try_out.all_found(&children)? {
            return Ok(Some(try_out.b));
        }
        if lost.children.is_some_and(|n| n != children.len() + 1) {
            return Ok(None);
        }
        let unread: Vec<&Unnamed> = s
            .unnamed
            .iter()
            .filter(|n| {
                n.found.is_none()
                    && n.ptr.level + 1 == lost.ptr.level
                    && n.ptr.generation <= lost.ptr.generation
            })
            .collect();
        let places = gaps_of(lost, &children);
        // (Each is tried with every pair of limits.)
        let limits = (lost.lows.len() + 1).saturating_mul(lost.highs.len() + 1);
        let tries = places.len().saturating_mul(unread.len());
        if tries.saturating_mul(limits) > 4 * MAX_PLACES {
            return Ok(None);
        }
        for n in unread {
            for &(at, key) in &places {
                if try_out.with_unread(&children, at, key, n.ptr)? {
                    return Ok(Some(try_out.b));
                }
            }
        }
        Ok(None)
    }

    /// The subvolumes whose nodes `id` can have, and up to which generation: itself, and
    /// those that it comes from, each until the snapshot was taken. `true`: one of them
    /// has gone, so there can be others.
    pub(super) fn ancestors(&mut self, id: u64) -> Result<(BTreeMap<u64, u64>, bool)> {
        let mut out = BTreeMap::from([(id, u64::MAX)]);
        let (mut id, mut until) = (id, u64::MAX);
        loop {
            let Some(sv) = unless_damaged(self.subvol_item(id))? else {
                return Ok((out, true));
            };
            if sv.parent == 0 || out.contains_key(&sv.parent) {
                return Ok((out, false));
            }
            until = until.min(sv.parent_generation);
            id = sv.parent;
            out.insert(id, until);
        }
    }

    /// `lost` as far as its children tell, if they are its own without a doubt. Where
    /// others can have been, a pointer leads to nothing: these keys are lost.
    #[inline(never)]
    fn likely_node(&mut self, lost: &Lost, s: &Survey) -> Result<Option<StandIn>> {
        let level = lost.ptr.level;
        let unread = |level: u8| {
            let all = s.unnamed.iter();
            all.filter(move |n| n.found.is_none() && n.ptr.level == level)
        };
        let same = |l: &&Lost| l.ptr.level == level;
        // Another one can have named what was found.
        if unread(level).next().is_some()
            || s.lost
                .iter()
                .filter(same)
                .any(|l| l.ptr.block != lost.ptr.block && l.meets(lost))
        {
            return Ok(None);
        }
        let (children, twice) = children_of(lost, s);
        if children.is_empty() || twice {
            return Ok(None);
        }
        let (from, more) = self.ancestors(lost.owner)?;
        let until = from.values().min().copied().unwrap_or(0);
        let is_child = |n: &Unnamed| n.found.is_some_and(|(limits, _)| lost.holds(n, limits));
        // Each has one pointer to it, and a subvolume has nodes of others only from the
        // time before it was made.
        let right = |n: &Unnamed| {
            let last = from.get(&n.owner).copied().or(more.then_some(until));
            n.more == 1 && last.is_some_and(|last| n.ptr.generation <= last)
        };
        let known = |n: &Unnamed| from.contains_key(&n.owner);
        if !s.unnamed.iter().filter(|n| is_child(n)).all(right) {
            return Ok(None);
        }
        let below = unread(level - 1).count();
        let gaps = gaps_of(lost, &children);
        let missing = match lost.children {
            Some(_) if lost.root => return Ok(None),
            None if !lost.root => return Ok(None),
            Some(n) => {
                // As many as there are must be missing, in all such nodes together.
                let mut all = 0;
                for l in s.lost.iter().filter(same) {
                    let found = s
                        .unnamed
                        .iter()
                        .filter(|n| n.found.is_some_and(|(limits, _)| l.holds(n, limits)));
                    match l.children.and_then(|n| n.checked_sub(found.count())) {
                        Some(n) => all += n,
                        None => return Ok(None),
                    }
                }
                if all != below {
                    return Ok(None);
                }
                n > children.len()
            }
            // Nobody knows how many a root had. So nothing else may be there that is
            // named by nobody, unless they leave no place for it.
            None => {
                let mut found = s.unnamed.iter().filter(|n| n.ptr.level + 1 == level);
                if !gaps.is_empty() && found.any(|n| n.found.is_some() && !is_child(n)) {
                    return Ok(None);
                }
                // (With these children alone the CRC is wrong. So a gap is one.)
                below > 0 || !gaps.is_empty()
            }
        };
        if missing && gaps.is_empty() {
            return Ok(None);
        }
        // With all of them, or all but one, there would have been a proof.
        let unsure = lost.children.is_none_or(|n| n <= children.len() + 1)
            || !s.unnamed.iter().filter(|n| is_child(n)).all(known);
        let n = children.len();
        let mut entries: Vec<(Key, TreePtr)> = children.iter().map(|c| (c.0, c.2)).collect();
        if missing {
            let nowhere = TreePtr::open(0, 0, level - 1, NODE_PLAIN);
            let one = unread(level - 1)
                .next()
                .filter(|_| below == 1 && gaps.len() == 1);
            let ptr = one.map_or(nowhere, |n| n.ptr);
            for &(at, key) in gaps.iter().rev() {
                entries.insert(at, (key, ptr));
            }
        }
        let (low, high) = lost.limits();
        let mut node = Node {
            level,
            body: Body::Internal(entries),
            ..Node::new_leaf(lost.owner, low, high)
        };
        node.set_limits(low, high);
        Ok(Some(StandIn {
            node,
            children: n,
            unsure,
        }))
    }
}

/// Count the pointers in `n`.
pub(super) fn name_children(n: &Node, named: &mut BTreeMap<u64, (u64, u16)>) {
    if let Body::Internal(children) = &n.body {
        for (_, p) in children {
            let to = named.entry(p.block).or_default();
            *to = (to.0 + 1, p.fill);
        }
    }
}

fn name_trees(lost: &Lost) -> String {
    let ids: Vec<String> = lost
        .trees
        .iter()
        .map(|t| format!("{}", new_tree_owner(*t)))
        .collect();
    ids.join(", ")
}

/// The unnamed nodes that can be children of `lost`, in the order of their keys, and
/// whether two have the same keys. Then only the newer one is among them: the other
/// one is what it replaced.
fn children_of(lost: &Lost, s: &Survey) -> (Vec<Child>, bool) {
    let mut all: Vec<Child> = Vec::new();
    for n in &s.unnamed {
        if let Some((limits, fill)) = n.found
            && lost.holds(n, limits)
        {
            all.push((limits.0, limits.1, TreePtr { fill, ..n.ptr }));
        }
    }
    all.sort_unstable_by_key(|c| core::cmp::Reverse(c.2.generation));
    let n = all.len();
    let mut out: BTreeMap<Key, Child> = BTreeMap::new();
    for c in all {
        let before = out.range(..=c.0).next_back();
        let after = out.range(c.0..).next();
        let apart = before.is_none_or(|(_, b)| !ends_later(b.1, Some(c.0)))
            && after.is_none_or(|(low, _)| !ends_later(c.1, Some(*low)));
        if apart {
            out.insert(c.0, c);
        }
    }
    let twice = out.len() < n;
    (out.into_values().collect(), twice)
}

/// Where keys of `lost` are in none of its `children`: before which one of them, and from
/// which key on.
fn gaps_of(lost: &Lost, children: &[Child]) -> Vec<(usize, Key)> {
    let (low, high) = lost.limits();
    let mut out = Vec::new();
    let mut from = Some(low);
    for (i, c) in children.iter().enumerate() {
        out.extend(from.filter(|f| *f < c.0).map(|f| (i, f)));
        from = c.1;
    }
    let last = from.filter(|f| high.is_none_or(|h| *f < h));
    out.extend(last.map(|f| (children.len(), f)));
    out
}

/// Nodes that `lost` can have been, until the CRC is right.
struct Attempt<'a> {
    lost: &'a Lost,
    uuid: [u8; 16],
    b: Box<[u8; BLOCK]>,
}

impl Attempt<'_> {
    fn crc_of(&mut self, n: &Node) -> Result<u32> {
        let ptr = &self.lost.ptr;
        n.encode_into(&mut self.b, &self.uuid, ptr.block, ptr.generation)
    }

    /// Call `f` with the node of these children for each pair of limits that it can have
    /// had, until that says yes.
    fn any_limits(
        &mut self,
        entries: &[(Key, TreePtr)],
        last: Option<Key>,
        f: &mut dyn FnMut(&mut Self, &mut Node) -> Result<bool>,
    ) -> Result<bool> {
        if entries.is_empty() || entries.len() > MAX_INTERNAL {
            return Ok(false);
        }
        // (Those in its header can be narrower than what its parent gives it, and wider
        // than those of its children.)
        let mut lows = self.lost.lows.clone();
        let mut highs = self.lost.highs.clone();
        if !self.lost.root {
            lows.insert(entries[0].0);
            highs.insert(last);
        }
        for low in lows {
            for high in &highs {
                let mut n = Node {
                    level: self.lost.ptr.level,
                    body: Body::Internal(entries.to_vec()),
                    ..Node::new_leaf(self.lost.owner, low, *high)
                };
                n.set_limits(low, *high);
                if f(self, &mut n)? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// With `children` alone.
    fn all_found(&mut self, children: &[Child]) -> Result<bool> {
        let want = self.lost.ptr.crc;
        // A child's limits can have become wider than its header says. If that was
        // downwards, its key in the parent is where the one before it ends.
        let two: Vec<usize> = (1..children.len())
            .filter(|&i| children[i - 1].1 != Some(children[i].0))
            .take(MAX_TWO_KEYS)
            .collect();
        for mask in 0..1u32 << two.len() {
            let mut entries: Vec<(Key, TreePtr)> = children.iter().map(|c| (c.0, c.2)).collect();
            for (bit, &i) in two.iter().enumerate() {
                if mask >> bit & 1 != 0
                    && let Some(end) = children[i - 1].1
                {
                    entries[i].0 = end;
                }
            }
            let last = children.last().and_then(|c| c.1);
            if self.any_limits(&entries, last, &mut |a, n| Ok(a.crc_of(n)? == want))? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// With one more before child `at`, for the keys from `key` on. All that is not known
    /// of it is its `fill`.
    fn with_unread(
        &mut self,
        children: &[Child],
        at: usize,
        key: Key,
        ptr: TreePtr,
    ) -> Result<bool> {
        let mut entries: Vec<(Key, TreePtr)> = children.iter().map(|c| (c.0, c.2)).collect();
        entries.insert(at, (key, ptr));
        let last = match at == children.len() {
            true => self.lost.limits().1,
            false => children.last().and_then(|c| c.1),
        };
        let want = self.lost.ptr.crc;
        self.any_limits(&entries, last, &mut |a, n| {
            let mut crc_with = |a: &mut Self, fill: u16| {
                if let Body::Internal(entries) = &mut n.body {
                    entries[at].1.fill = fill;
                }
                a.crc_of(n)
            };
            // Each bit of `fill` changes the CRC in its own way, whatever the others are.
            let none = crc_with(a, 0)?;
            let mut bits = [0; 12];
            for (i, bit) in bits.iter_mut().enumerate() {
                *bit = crc_with(a, 1 << i)? ^ none;
            }
            let crc = |fill: u16| {
                let set = (0..12).filter(|i| fill >> i & 1 != 0);
                set.fold(none, |crc, i: usize| crc ^ bits[i])
            };
            let (least, step) = match ptr.level {
                0 => (LEAF_ENTRY as u16, 1),
                _ => (CHILD, CHILD.into()),
            };
            let fits = (least..=MAX_FILL).step_by(step).find(|f| crc(*f) == want);
            Ok(match fits {
                Some(fill) => crc_with(a, fill)? == want,
                None => false,
            })
        })
    }
}
