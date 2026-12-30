// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Tree nodes as the engine holds them. Which bytes are a node, and which node
//! a pointer means, `format::node` says.

use alloc::vec::Vec;
use core::ops::{Deref, DerefMut};

use zeroize::Zeroize;

use super::fallible::{try_vec_from_slice, try_vec_with_capacity};
use super::format::*;
use crate::error::NxfsError;
use crate::format::node::{self as disk, HeadMut, NodeRef, Shape, Tree};
use crate::format::ptr::TAGGED_PTR_LEN;

pub use crate::format::MAX_ITEM;
pub use crate::format::node::{LEAF_ENTRY, NODE_MAGIC};

pub const HEADER_LEN: usize = Shape::Plain.entries();
/// Internal entry: key + child pointer.
pub const INTERNAL_ENTRY: usize = Shape::Plain.child_entry();
pub const MAX_INTERNAL: usize = Shape::Plain.max_children();

/// The reserved bytes of a header: byte 51 and those behind the limits (6 in a
/// plain node, 14 in an encrypted one). A later version may have written
/// something there: a node that is changed keeps them.
pub type Kept = [u8; 15];

/// What kind of tree a node belongs to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TreeSort {
    #[default]
    Plain,
    /// The tree of an encrypted subvolume.
    Encrypted,
    /// The tag tree of one.
    Tags,
}

impl TreeSort {
    pub const fn shape(self) -> Shape {
        match self {
            TreeSort::Plain => Shape::Plain,
            TreeSort::Encrypted | TreeSort::Tags => Shape::Encrypted,
        }
    }

    pub const fn is_plain(self) -> bool {
        matches!(self, TreeSort::Plain)
    }

    /// The kind of a pointer into such a tree.
    pub const fn kind(self) -> u8 {
        self.shape().kind()
    }

    /// Bytes for the entries of a node.
    pub const fn room(self) -> usize {
        BLOCK - self.shape().entries()
    }

    fn tree(self, owner: u64) -> Tree {
        match self {
            TreeSort::Plain => Tree::Plain(owner),
            TreeSort::Encrypted => Tree::Encrypted(owner),
            TreeSort::Tags => Tree::Tags(owner),
        }
    }
}

/// Where the reserved bytes behind the limits stand.
const fn kept_at(shape: Shape) -> core::ops::Range<usize> {
    90 + shape.shift()..shape.entries()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Body {
    Leaf(Vec<(Key, Vec<u8>)>),
    Internal(Vec<(Key, TreePtr)>),
}

/// A node as held in memory. `low`/`high` are the fences (high exclusive;
/// `None` = +infinity).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Node {
    pub sort: TreeSort,
    pub owner: u64,
    pub level: u8,
    pub low: Key,
    pub high: Option<Key>,
    pub kept: Kept,
    pub body: Body,
}

/// What a node must be: what its pointer and its parent say.
#[derive(Clone, Copy, Debug)]
pub struct Expect {
    pub sort: TreeSort,
    pub owner: u64,
    pub block: u64,
    pub generation: u64,
    /// CRC and tag are 0 for a node of the running transaction
    /// (`TreePtr::open`).
    pub crc: u32,
    pub tag: [u8; 16],
    pub level: u8,
    /// Of the pointer. It must be the one that `sort` asks for.
    pub kind: u8,
    /// A root has no limits, and says so.
    pub root: bool,
    pub low: Key,
    pub high: Option<Key>,
    /// The volume has an `incompat` feature that this version does not know.
    pub later: bool,
}

impl Expect {
    /// Of a plain tree; `of` says otherwise.
    pub fn root(owner: u64, p: TreePtr) -> Self {
        Expect {
            sort: TreeSort::Plain,
            owner,
            block: p.block,
            generation: p.generation,
            crc: p.crc,
            tag: p.tag,
            level: p.level,
            kind: p.kind,
            root: true,
            low: Key::MIN,
            high: None,
            later: false,
        }
    }

    /// Of a child of a node with the owner `owner`, with the keys from `low` up
    /// to `high`.
    pub fn child(owner: u64, p: TreePtr, low: Key, high: Option<Key>) -> Self {
        Expect {
            root: false,
            low,
            high,
            ..Expect::root(owner, p)
        }
    }

    pub fn of(self, sort: TreeSort) -> Self {
        Expect { sort, ..self }
    }

    /// The pointer that asks for it, but for `fill`.
    pub fn ptr(&self) -> TreePtr {
        TreePtr {
            crc: self.crc,
            tag: self.tag,
            ..TreePtr::open(self.block, self.generation, self.level, self.kind)
        }
    }

    /// May a node of `owner` stand here?
    pub fn may_have_node_of(&self, sort: TreeSort, owner: u64) -> bool {
        sort == self.sort
            && self.kind == sort.kind()
            && sort.tree(self.owner).may_have_node_of(owner)
    }

    /// The same question, for the format.
    pub(super) fn on_disk(&self, uuid: &[u8; 16]) -> disk::Expect {
        disk::Expect {
            volume_uuid: *uuid,
            tree: self.sort.tree(self.owner),
            ptr: self.ptr(),
            limits: (!self.root).then_some(disk::Limits {
                low: self.low,
                high: self.high.unwrap_or(Key::NO_LIMIT),
            }),
            later: self.later,
        }
    }
}

/// Room for `more` entries in a list that may have to move: what stands in an
/// encrypted tree is not left behind.
pub(crate) fn make_room<T>(list: &mut Vec<T>, more: usize, sort: TreeSort) {
    if list.capacity() - list.len() >= more {
        return;
    }
    if sort.is_plain() {
        return list.reserve_exact(more);
    }
    let mut moved = Vec::with_capacity(list.len() + more);
    moved.append(list);
    list.spare_capacity_mut().zeroize();
    *list = moved;
}

/// A node in memory. One of an encrypted tree is overwritten before its memory
/// is given back. (`Node` itself cannot do that: its parts are moved out of it.)
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HeldNode(Node);

impl HeldNode {
    /// The node alone, for a place where no encrypted tree comes.
    pub(crate) fn into_inner(mut self) -> Node {
        core::mem::replace(&mut self.0, Node::new_leaf(0, Key::MIN, None))
    }
}

impl From<Node> for HeldNode {
    fn from(n: Node) -> Self {
        Self(n)
    }
}

impl Deref for HeldNode {
    type Target = Node;

    #[inline]
    fn deref(&self) -> &Node {
        &self.0
    }
}

impl DerefMut for HeldNode {
    #[inline]
    fn deref_mut(&mut self) -> &mut Node {
        &mut self.0
    }
}

impl Drop for HeldNode {
    #[inline]
    fn drop(&mut self) {
        if !self.0.sort.is_plain() {
            self.0.wipe();
        }
    }
}

impl Node {
    /// Overwrite what it says about files: keys, limits, values and pointers.
    #[inline(never)]
    pub(crate) fn wipe(&mut self) {
        self.low = Key::MIN;
        if let Some(high) = &mut self.high {
            *high = Key::MIN; // (`None` alone would leave the bytes.)
        }
        self.kept.zeroize();
        // (Emptied first: then the spare room is the whole list.)
        match &mut self.body {
            Body::Leaf(items) => {
                items.iter_mut().for_each(|(_, v)| v.zeroize());
                items.clear();
                items.spare_capacity_mut().zeroize();
            }
            Body::Internal(children) => {
                children.clear();
                children.spare_capacity_mut().zeroize();
            }
        }
    }

    /// The root of an empty tree.
    pub fn empty(sort: TreeSort, owner: u64) -> Self {
        Self {
            sort,
            ..Self::new_leaf(owner, Key::MIN, None)
        }
    }

    pub fn new_leaf(owner: u64, low: Key, high: Option<Key>) -> Self {
        Self {
            sort: TreeSort::Plain,
            owner,
            level: 0,
            low,
            high,
            kept: Kept::default(),
            body: Body::Leaf(Vec::new()),
        }
    }

    pub fn is_leaf(&self) -> bool {
        self.level == 0
    }

    pub fn len(&self) -> usize {
        match &self.body {
            Body::Leaf(v) => v.len(),
            Body::Internal(v) => v.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Fallible deep clone of a node for OOM-safe cache unwrapping.
    pub(crate) fn try_clone(&self) -> Result<HeldNode> {
        let mut copy = HeldNode(Self {
            sort: self.sort,
            owner: self.owner,
            level: self.level,
            low: self.low,
            high: self.high,
            kept: self.kept,
            body: Body::Leaf(Vec::new()),
        });
        match &self.body {
            Body::Leaf(items) => {
                copy.body = Body::Leaf(try_vec_with_capacity(items.len())?);
                for (k, v) in items {
                    let v = try_vec_from_slice(v)?;
                    if let Body::Leaf(out) = &mut copy.body {
                        out.push((*k, v));
                    }
                }
            }
            Body::Internal(items) => copy.body = Body::Internal(try_vec_from_slice(items)?),
        }
        Ok(copy)
    }

    /// Encoded size in bytes.
    pub fn used_bytes(&self) -> usize {
        let shape = self.sort.shape();
        shape.entries()
            + match &self.body {
                Body::Leaf(v) => v.iter().map(|(_, d)| LEAF_ENTRY + d.len()).sum::<usize>(),
                Body::Internal(v) => v.len() * shape.child_entry(),
            }
    }

    /// Heap bytes this node accounts for in memory: its own struct, the
    /// items vector's capacity and each leaf value's buffer (requested
    /// bytes, allocator overhead excluded). Used to bound the node cache in
    /// bytes (`Store::set_cache_bytes`).
    pub fn heap_bytes(&self) -> usize {
        core::mem::size_of::<Node>()
            + match &self.body {
                Body::Leaf(v) => {
                    v.capacity() * core::mem::size_of::<(Key, Vec<u8>)>()
                        + v.iter().map(|(_, d)| d.capacity()).sum::<usize>()
                }
                Body::Internal(v) => v.capacity() * core::mem::size_of::<(Key, TreePtr)>(),
            }
    }

    pub fn fits(&self) -> bool {
        self.used_bytes() <= BLOCK
    }

    /// Give it the limits that its parent has for it.
    pub(crate) fn set_limits(&mut self, low: Key, high: Option<Key>) {
        (self.low, self.high) = (low, high);
        if let Body::Internal(children) = &mut self.body
            && let Some(first) = children.first_mut()
        {
            first.0 = low;
        }
    }

    /// The number `fill` of a pointer to this node.
    pub fn fill(&self) -> u16 {
        // It fits into a block, or it is not written.
        (self.used_bytes() - self.sort.shape().entries()) as u16
    }

    /// A plain node, finished.
    pub fn encode(&self, uuid: &[u8; 16], block: u64, generation: u64) -> Result<[u8; BLOCK]> {
        let mut b = [0u8; BLOCK];
        self.encode_into(&mut b, uuid, block, generation)?;
        Ok(b)
    }

    /// Writes the plain node to `b` and returns its CRC, which belongs into
    /// every pointer to it.
    pub fn encode_into(
        &self,
        b: &mut [u8; BLOCK],
        uuid: &[u8; 16],
        block: u64,
        generation: u64,
    ) -> Result<u32> {
        if !self.sort.is_plain() {
            return Err(NxfsError::Invalid);
        }
        self.lay_out(b, uuid, block, generation)?;
        Ok(disk::seal_node(b))
    }

    /// Writes the node to `b`, all but its CRC. One of an encrypted tree is not
    /// encrypted yet (`closed_node::close`).
    pub(super) fn lay_out(
        &self,
        b: &mut [u8; BLOCK],
        uuid: &[u8; 16],
        block: u64,
        generation: u64,
    ) -> Result<()> {
        if !self.fits() || self.is_leaf() != matches!(self.body, Body::Leaf(_)) {
            return Err(NxfsError::Invalid);
        }
        let shape = self.sort.shape();
        let entry_len = if self.is_leaf() {
            LEAF_ENTRY
        } else {
            shape.child_entry()
        };
        b.fill(0);
        HeadMut::over(b)?
            .set_magic(shape.magic())
            .set_volume_uuid(*uuid)
            .set_block(block)
            .set_owner(self.owner)
            .set_generation(generation)
            .set_level(self.level)
            .set_flags(match self.sort {
                TreeSort::Tags => disk::NODE_OF_TAGS,
                TreeSort::Plain | TreeSort::Encrypted => 0,
            })
            .set_node_version(disk::NODE_VERSION);
        // The rest of the header stands behind the tag, if there is one.
        HeadMut::over(&mut b[shape.shift()..])?
            .set_count(self.len() as u16)
            .set_entry_len(entry_len as u16)
            .set_low(self.low)
            .set_high(self.high.unwrap_or(Key::NO_LIMIT));
        b[51] = self.kept[0];
        for (b, kept) in b[kept_at(shape)].iter_mut().zip(&self.kept[1..]) {
            *b = *kept;
        }
        let entries = (shape.entries()..).step_by(entry_len);
        match &self.body {
            Body::Leaf(items) => {
                let mut data_end = BLOCK;
                for (pos, (k, d)) in entries.zip(items) {
                    data_end -= d.len();
                    b[data_end..data_end + d.len()].copy_from_slice(d);
                    k.encode(&mut b[pos..]);
                    put_u16(b, pos + KEY_LEN, data_end as u16);
                    put_u16(b, pos + KEY_LEN + 2, d.len() as u16);
                }
            }
            Body::Internal(items) => {
                for (pos, (k, p)) in entries.zip(items) {
                    k.encode(&mut b[pos..]);
                    let p_at = pos + KEY_LEN;
                    match shape {
                        Shape::Plain => p.encode(&mut b[p_at..]),
                        Shape::Encrypted => p.encode_tagged(&mut b[p_at..p_at + TAGGED_PTR_LEN]),
                    }
                }
            }
        }
        Ok(())
    }

    /// The plain node in `b`, if it is the one that `exp` means.
    pub fn decode(b: &[u8; BLOCK], uuid: &[u8; 16], exp: &Expect) -> Result<Self> {
        Self::of(&NodeRef::parse(b, &exp.on_disk(uuid))?, exp)
    }

    /// `node`, which was checked for `exp`. In memory it has the limits that its
    /// parent gives it, also if its own are narrower: between them there is
    /// nothing, and so an insertion finds its place.
    pub(super) fn of(node: &NodeRef<'_>, exp: &Expect) -> Result<Self> {
        let body = if node.is_leaf() {
            let mut items = try_vec_with_capacity(node.count())?;
            for (k, d) in node.items() {
                items.push((k, try_vec_from_slice(d)?));
            }
            Body::Leaf(items)
        } else {
            let mut items = try_vec_with_capacity(node.count())?;
            items.extend(node.children().map(|(limits, p)| (limits.low, p)));
            if let Some(first) = items.first_mut() {
                first.0 = exp.low;
            }
            Body::Internal(items)
        };
        let b = node.bytes();
        let mut kept = Kept::default();
        kept[0] = b[51];
        for (kept, b) in kept[1..].iter_mut().zip(&b[kept_at(node.shape())]) {
            *kept = *b;
        }
        Ok(Self {
            sort: exp.sort,
            owner: node.owner(),
            level: node.level(),
            low: exp.low,
            high: exp.high,
            kept,
            body,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    const UUID: [u8; 16] = [9; 16];

    /// Of the root node in `b`, wherever it says that it stands.
    fn exp(b: &[u8; BLOCK], level: u8) -> Expect {
        let p = TreePtr {
            crc: get_u32(b, 4),
            ..TreePtr::open(1000, 7, level, NODE_PLAIN)
        };
        Expect::root(300, p)
    }

    fn internal(low: Key, high: Option<Key>, keys: &[Key]) -> Node {
        let child = |i: u64| TreePtr {
            crc: 77 + i as u32,
            fill: 1000,
            ..TreePtr::open(70 + i, 6, 0, NODE_PLAIN)
        };
        Node {
            sort: TreeSort::Plain,
            owner: 300,
            level: 1,
            low,
            high,
            kept: [1, 2, 3, 4, 5, 6, 7, 0, 0, 0, 0, 0, 0, 0, 0],
            body: Body::Internal(keys.iter().copied().zip((0..).map(child)).collect()),
        }
    }

    #[test]
    fn leaf_and_internal_round_trip() {
        let mut n = Node::new_leaf(300, Key::MIN, None);
        n.kept[..7].fill(9);
        n.body = Body::Leaf(vec![
            (Key::new(1, 1, 0), vec![1, 2, 3]),
            (Key::new(1, 2, 5), vec![]),
            (Key::new(9, 1, 0), vec![7; 100]),
        ]);
        let b = n.encode(&UUID, 1000, 7).unwrap();
        assert_eq!(Node::decode(&b, &UUID, &exp(&b, 0)).unwrap(), n);

        let i = internal(Key::MIN, None, &[Key::MIN, Key::new(5, 0, 0)]);
        let b = i.encode(&UUID, 1000, 7).unwrap();
        assert_eq!(Node::decode(&b, &UUID, &exp(&b, 1)).unwrap(), i);
    }

    #[test]
    fn the_bytes_are_those_of_the_format() {
        let mut n = Node::new_leaf(300, Key::MIN, None);
        n.body = Body::Leaf(vec![
            (Key::new(1, 1, 0), vec![1; 30]),
            (Key::new(1, 2, 5), vec![]),
        ]);
        let i = internal(Key::MIN, None, &[Key::MIN, Key::new(5, 0, 0)]);
        for n in [n, i] {
            let b = n.encode(&UUID, 1000, 7).unwrap();
            let e = exp(&b, n.level);
            let r = NodeRef::parse(&b, &e.on_disk(&UUID)).unwrap();
            assert_eq!((r.count(), r.fill()), (n.len(), n.fill()));
        }
    }

    #[test]
    fn crc_valid_but_misplaced_or_stale_nodes_are_rejected() {
        let n = Node::new_leaf(300, Key::MIN, None);
        let b = n.encode(&UUID, 1000, 7).unwrap();
        let good = exp(&b, 0);
        let refused = |change: fn(&mut Expect)| {
            let mut e = good;
            change(&mut e);
            Node::decode(&b, &UUID, &e).is_err()
        };
        assert!(Node::decode(&b, &UUID, &good).is_ok());
        assert!(refused(|e| e.block = 1001), "misdirected");
        assert!(refused(|e| e.generation = 8), "stale generation");
        assert!(refused(|e| e.crc ^= 1), "another CRC than the pointer");
        assert!(refused(|e| e.level = 1), "wrong level");
        assert!(refused(|e| e.owner = 3), "a core tree, a foreign owner");
        // A subvolume tree accepts a node created by another subvolume
        // (shared after a snapshot); the creator is reported.
        let mut e = good;
        e.owner = 301;
        assert_eq!(Node::decode(&b, &UUID, &e).unwrap().owner, 300);
        let mut e = good;
        (e.root, e.low) = (false, Key::new(1, 0, 0));
        assert!(Node::decode(&b, &UUID, &e).is_err(), "wrong limits");
        assert!(Node::decode(&b, &[1; 16], &good).is_err(), "foreign volume");
    }

    /// A neighbour was removed by a later version: the node still has its own
    /// limits on the disk, and those of its parent in memory.
    #[test]
    fn a_node_takes_the_limits_of_its_parent() {
        let (a, b, c, d) = (
            Key::new(10, 0, 0),
            Key::new(20, 0, 0),
            Key::new(30, 0, 0),
            Key::new(40, 0, 0),
        );
        let n = internal(b, Some(c), &[b, Key::new(25, 0, 0)]);
        let bytes = n.encode(&UUID, 1000, 7).unwrap();
        let p = exp(&bytes, 1).ptr();
        let read = |low, high| Node::decode(&bytes, &UUID, &Expect::child(300, p, low, high));
        assert_eq!(read(b, Some(c)).unwrap(), n);
        let wide = read(a, Some(d)).unwrap();
        assert_eq!((wide.low, wide.high), (a, Some(d)));
        let Body::Internal(v) = &wide.body else {
            panic!("an internal node");
        };
        assert_eq!((v[0].0, v[1].0), (a, Key::new(25, 0, 0)));
        assert_eq!(read(a, None).unwrap().high, None);
        // Never narrower than its own, and never as a root.
        assert!(read(Key::new(20, 0, 1), Some(c)).is_err());
        assert!(read(b, Some(Key::new(29, 0, 0))).is_err());
        assert!(Node::decode(&bytes, &UUID, &Expect::root(300, p)).is_err());
    }

    #[test]
    fn malformed_leaf_never_panics() {
        let mut n = Node::new_leaf(300, Key::MIN, None);
        n.body = Body::Leaf(vec![(Key::new(1, 1, 0), vec![5; 50])]);
        let good = n.encode(&UUID, 1000, 7).unwrap();
        let mut x = 0x1234_5678_u64;
        for _ in 0..20_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let mut b = good;
            for k in 0..4 {
                let pos = ((x >> (k * 12)) as usize) % BLOCK;
                b[pos] = (x >> (k * 8)) as u8;
            }
            // Recompute the CRC so structural checks are reached.
            disk::seal_node(&mut b);
            let _ = Node::decode(&b, &UUID, &exp(&b, 0));
            let _ = Node::decode(&b, &UUID, &exp(&b, 1));
        }
    }
}
