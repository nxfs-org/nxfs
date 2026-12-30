// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

// Nodes (FORMAT 5): which bytes are accepted as the node that a pointer
// means, and how to read them. An encrypted node has the same parts, from its
// tag on 16 bytes later; what decrypts it is not here.

use super::fields::{Field, layout};
use super::key::{KEY_LEN, Key};
use super::ptr::{PTR_LEN, Ptr24, Ptr40, TAGGED_PTR_LEN, TreePtr};
use super::registry::{NODE_ENCRYPTED, NODE_PLAIN};
use super::{
    BLOCK, END_SUBVOL, FIRST_SUBVOL, FormatError, MAX_GENERATION, MAX_ITEM, Result, get_u16,
    get_u32, must, put_u32,
};
use crate::storage::crc32c;

pub const NODE_MAGIC: [u8; 4] = *b"NXFN";
pub const ENCRYPTED_NODE_MAGIC: [u8; 4] = *b"NXFE";
/// The only version of a node so far.
pub const NODE_VERSION: u8 = 1;
/// Flag of a node: it belongs to the tag tree of its subvolume.
pub const NODE_OF_TAGS: u8 = 1 << 1;

const CRC_AT: usize = 4;
/// The CRC counts from here.
const CRC_FROM: usize = 8;
/// Here the open part of the header ends. In an encrypted node the tag
/// follows, and then the ciphertext.
pub const OPEN_HEAD: usize = 52;
pub const TAG_LEN: usize = 16;
pub const SEALED_FROM: usize = OPEN_HEAD + TAG_LEN;

/// Entry of a leaf: key, offset and length of the data.
pub const LEAF_ENTRY: usize = KEY_LEN + 4;
/// No leaf has room for more entries.
pub(crate) const MAX_ITEMS: usize = (BLOCK - Shape::Plain.entries()) / LEAF_ENTRY;

layout! {
    /// The header, as it stands in a plain node.
    HeadRef, HeadMut, HEAD_FIELDS, len 96;
    0 magic set_magic: [u8; 4];
    4 crc set_crc: u32;
    8 volume_uuid set_volume_uuid: [u8; 16];
    24 block set_block: u64;
    32 owner set_owner: u64;
    40 generation set_generation: u64;
    48 level set_level: u8;
    49 flags set_flags: u8;
    50 node_version set_node_version: u8;
    52 count set_count: u16;
    54 entry_len set_entry_len: u16;
    56 low set_low: Key;
    73 high set_high: Key;
}

/// Where the parts of a node stand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    Plain,
    Encrypted,
}

impl Shape {
    /// By how much everything behind the open part of the header is moved.
    pub const fn shift(self) -> usize {
        match self {
            Shape::Plain => 0,
            Shape::Encrypted => TAG_LEN,
        }
    }

    /// Where the entries begin.
    pub const fn entries(self) -> usize {
        match self {
            Shape::Plain => 96,
            Shape::Encrypted => 120,
        }
    }

    /// Bytes of an entry of an internal node: key and pointer.
    pub const fn child_entry(self) -> usize {
        match self {
            Shape::Plain => KEY_LEN + PTR_LEN,
            Shape::Encrypted => KEY_LEN + TAGGED_PTR_LEN,
        }
    }

    pub const fn max_children(self) -> usize {
        (BLOCK - self.entries()) / self.child_entry()
    }

    /// The kind that a pointer to such a node has.
    pub const fn kind(self) -> u8 {
        match self {
            Shape::Plain => NODE_PLAIN,
            Shape::Encrypted => NODE_ENCRYPTED,
        }
    }

    pub const fn magic(self) -> [u8; 4] {
        match self {
            Shape::Plain => NODE_MAGIC,
            Shape::Encrypted => ENCRYPTED_NODE_MAGIC,
        }
    }
}

/// The tree that is read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tree {
    /// By its number. In the tree of a subvolume, nodes of every subvolume
    /// are right, because snapshots share them.
    Plain(u64),
    /// Tree of an encrypted subvolume. It shares no node, and none is plain.
    Encrypted(u64),
    /// Its tag tree.
    Tags(u64),
}

impl Tree {
    pub const fn shape(self) -> Shape {
        match self {
            Tree::Plain(_) => Shape::Plain,
            Tree::Encrypted(_) | Tree::Tags(_) => Shape::Encrypted,
        }
    }

    pub fn may_have_node_of(self, owner: u64) -> bool {
        match self {
            Tree::Plain(t) if t >= FIRST_SUBVOL => (FIRST_SUBVOL..END_SUBVOL).contains(&owner),
            Tree::Plain(t) | Tree::Encrypted(t) | Tree::Tags(t) => owner == t,
        }
    }
}

/// The keys that a node is responsible for: from `low` up to, not including,
/// `high`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub low: Key,
    pub high: Key,
}

impl Limits {
    /// Those of every root.
    pub const ALL: Limits = Limits {
        low: Key::FIRST,
        high: Key::NO_LIMIT,
    };

    pub fn contain(&self, key: Key) -> bool {
        self.low <= key && key < self.high
    }
}

/// What a node must be: what its pointer and its parent say.
#[derive(Clone, Copy, Debug)]
pub struct Expect {
    pub volume_uuid: [u8; 16],
    pub tree: Tree,
    pub ptr: TreePtr,
    /// What the parent makes it responsible for; `None` for a root.
    pub limits: Option<Limits>,
    /// The volume has an `incompat` feature that this version does not know.
    /// Then a later version can have made nodes of an encrypted subvolume that
    /// another one owns (ENCRYPTION 9).
    pub later: bool,
}

impl Expect {
    /// The rules for the open part of the header.
    fn check_head(&self, b: &[u8; BLOCK]) -> Result<()> {
        let h = HeadRef::over(b)?;
        let shape = self.tree.shape();
        self.ptr.check(MAX_GENERATION)?;
        must(self.ptr.kind == shape.kind(), "node: kind of its pointer")?;
        must(h.magic() == shape.magic(), "node: magic")?;
        // Before anything else: a later version may mean something else by it.
        match h.node_version() {
            NODE_VERSION => {}
            0 => return Err(FormatError::Damaged("node: version")),
            v => {
                return Err(FormatError::Unsupported {
                    what: "version of a node",
                    number: v.into(),
                });
            }
        }
        let unknown = h.flags() & !NODE_OF_TAGS;
        if unknown != 0 {
            return Err(FormatError::Unsupported {
                what: "flags of a node",
                number: unknown.into(),
            });
        }
        must(h.volume_uuid() == self.volume_uuid, "node: another volume")?;
        must(h.block() == self.ptr.block, "node: another address")?;
        must(
            h.generation() == self.ptr.generation,
            "node: another generation",
        )?;
        must(h.level() == self.ptr.level, "node: another level")?;
        if !self.tree.may_have_node_of(h.owner()) {
            let other = FIRST_SUBVOL..END_SUBVOL;
            return Err(match self.tree {
                Tree::Encrypted(_) | Tree::Tags(_) if self.later && other.contains(&h.owner()) => {
                    FormatError::Unsupported {
                        what: "encrypted node of another subvolume",
                        number: h.owner(),
                    }
                }
                _ => FormatError::Damaged("node: another tree"),
            });
        }
        must(
            (h.flags() & NODE_OF_TAGS != 0) == matches!(self.tree, Tree::Tags(_)),
            "node: flag of the tag tree",
        )
    }
}

/// Is this the copy that the pointer proves? If not, another copy may be.
pub fn is_the_copy(b: &[u8; BLOCK], ptr: &TreePtr) -> bool {
    get_u32(b, CRC_AT) == ptr.crc && crc32c(&b[CRC_FROM..]) == ptr.crc
}

/// Finishes a node: its CRC, which belongs into its pointer too.
pub fn seal_node(b: &mut [u8; BLOCK]) -> u32 {
    let crc = crc32c(&b[CRC_FROM..]);
    put_u32(b, CRC_AT, crc);
    crc
}

/// An encrypted node, right as far as this can be seen without its key.
#[derive(Clone, Copy, Debug)]
pub struct ClosedNode<'a>(&'a [u8; BLOCK]);

impl<'a> ClosedNode<'a> {
    /// ENCRYPTION 6, steps 1 to 3.
    pub fn parse(b: &'a [u8; BLOCK], e: &Expect) -> Result<Self> {
        must(e.tree.shape() == Shape::Encrypted, "node: of a plain tree")?;
        must(is_the_copy(b, &e.ptr), "node: CRC")?;
        e.check_head(b)?;
        let node = ClosedNode(b);
        must(node.tag() == e.ptr.tag, "node: another tag")?;
        Ok(node)
    }

    /// The part of the header that stands in the additional data, behind
    /// `NXFS-NODE1`.
    pub fn proven_head(&self) -> &'a [u8] {
        &self.0[CRC_FROM..OPEN_HEAD]
    }

    pub fn tag(&self) -> [u8; TAG_LEN] {
        Field::get(self.0, OPEN_HEAD)
    }

    pub fn ciphertext(&self) -> &'a [u8] {
        &self.0[SEALED_FROM..]
    }
}

/// A node in which everything is right that the node alone and its parent can
/// show. Whether the items are right in themselves is another question, and
/// whether a pointer leads into the volume too.
#[derive(Clone, Copy, Debug)]
pub struct NodeRef<'a> {
    b: &'a [u8; BLOCK],
    shape: Shape,
}

impl<'a> NodeRef<'a> {
    /// A plain node.
    pub fn parse(b: &'a [u8; BLOCK], e: &Expect) -> Result<Self> {
        must(
            e.tree.shape() == Shape::Plain,
            "node: of an encrypted subvolume",
        )?;
        must(is_the_copy(b, &e.ptr), "node: CRC")?;
        Self::check(b, e)
    }

    /// The bytes of a `ClosedNode` for the same `e`, with the plaintext in
    /// the place of the ciphertext.
    pub fn opened(b: &'a [u8; BLOCK], e: &Expect) -> Result<Self> {
        must(e.tree.shape() == Shape::Encrypted, "node: of a plain tree")?;
        Self::check(b, e)
    }

    fn check(b: &'a [u8; BLOCK], e: &Expect) -> Result<Self> {
        e.check_head(b)?;
        let node = NodeRef {
            b,
            shape: e.tree.shape(),
        };
        let own = node.limits();
        match e.limits {
            None => must(own == Limits::ALL, "node: a root with limits")?,
            // Its own may be narrower: a neighbour was removed.
            Some(given) => must(
                given.low <= own.low && own.high <= given.high,
                "node: limits outside those of the parent",
            )?,
        }
        if node.is_leaf() {
            node.check_leaf(e.limits.is_none())?;
        } else {
            node.check_children()?;
        }
        Ok(node)
    }

    /// No two items have a byte in common.
    #[cold]
    fn check_apart(&self) -> Result<()> {
        for i in 0..self.count() {
            let (a, a_len) = self.place_at(i);
            for j in 0..i {
                let (b, b_len) = self.place_at(j);
                must(
                    a_len == 0 || b_len == 0 || a + a_len <= b || b + b_len <= a,
                    "leaf: two items in one place",
                )?;
            }
        }
        Ok(())
    }

    /// Keys strictly increase and lie inside the limits.
    fn check_keys(&self) -> Result<()> {
        let limits = self.limits();
        let mut last = None;
        for i in 0..self.count() {
            let key = self.key_at(i);
            must(limits.contain(key), "node: a key outside the limits")?;
            must(last < Some(key), "node: order of the keys")?;
            last = Some(key);
        }
        Ok(())
    }

    fn check_leaf(&self, is_root: bool) -> Result<()> {
        let n = self.count();
        must(
            usize::from(self.entry_len()) == LEAF_ENTRY,
            "leaf: length of an entry",
        )?;
        must(n > 0 || is_root, "leaf: empty, but not a root")?;
        let entries_end = self.shape.entries() + n * LEAF_ENTRY;
        must(entries_end <= BLOCK, "leaf: number of items")?;
        self.check_keys()?;
        // Each item has its data below that of the item before it, as a rule.
        // Any other order is right too; then each is compared with all others. (A
        // list of them to sort would be 700 bytes of the stack for every leaf.)
        let mut lowest = BLOCK;
        let mut downwards = true;
        for i in 0..n {
            let (from, len) = self.place_at(i);
            let end = from + len;
            must(
                entries_end <= from && end <= BLOCK,
                "leaf: data outside its place",
            )?;
            must(len <= MAX_ITEM, "leaf: length of an item")?;
            if len != 0 {
                downwards &= end <= lowest;
                lowest = from;
            }
        }
        if !downwards {
            self.check_apart()?;
        }
        Ok(())
    }

    fn check_children(&self) -> Result<()> {
        let n = self.count();
        must(
            usize::from(self.entry_len()) == self.shape.child_entry(),
            "internal node: length of an entry",
        )?;
        must(
            (1..=self.shape.max_children()).contains(&n),
            "internal node: number of children",
        )?;
        self.check_keys()?;
        must(
            self.key_at(0) == self.limits().low,
            "internal node: first key",
        )?;
        for i in 0..n {
            let ptr = self.ptr_at(i);
            ptr.check(self.generation())?;
            must(
                ptr.kind == self.shape.kind(),
                "internal node: kind of a pointer",
            )?;
            must(
                ptr.level + 1 == self.level(),
                "internal node: level of a pointer",
            )?;
        }
        Ok(())
    }

    // The access functions. `i < count()`, and `check` has seen that so many
    // entries lie in the block.

    fn entry_at(&self, i: usize) -> usize {
        let len = if self.is_leaf() {
            LEAF_ENTRY
        } else {
            self.shape.child_entry()
        };
        self.shape.entries() + i * len
    }
    fn key_at(&self, i: usize) -> Key {
        Field::get(self.b, self.entry_at(i))
    }
    fn place_at(&self, i: usize) -> (usize, usize) {
        let at = self.entry_at(i) + KEY_LEN;
        (get_u16(self.b, at).into(), get_u16(self.b, at + 2).into())
    }
    fn ptr_at(&self, i: usize) -> TreePtr {
        let at = self.entry_at(i) + KEY_LEN;
        match self.shape {
            Shape::Plain => Ptr24::get(self.b, at).0,
            Shape::Encrypted => Ptr40::get(self.b, at).0,
        }
    }

    fn head(&self) -> HeadRef<'a> {
        HeadRef(self.b)
    }
    /// The same header, moved so that the part behind the tag is in place.
    fn moved_head(&self) -> HeadRef<'a> {
        HeadRef(&self.b[self.shape.shift()..])
    }

    /// All bytes, also those that this version does not know.
    pub fn bytes(&self) -> &'a [u8; BLOCK] {
        self.b
    }
    pub fn shape(&self) -> Shape {
        self.shape
    }
    pub fn owner(&self) -> u64 {
        self.head().owner()
    }
    pub fn generation(&self) -> u64 {
        self.head().generation()
    }
    pub fn level(&self) -> u8 {
        self.head().level()
    }
    pub fn is_leaf(&self) -> bool {
        self.level() == 0
    }
    /// Items of a leaf, children of an internal node.
    pub fn count(&self) -> usize {
        self.moved_head().count().into()
    }
    fn entry_len(&self) -> u16 {
        self.moved_head().entry_len()
    }
    pub fn limits(&self) -> Limits {
        let h = self.moved_head();
        Limits {
            low: h.low(),
            high: h.high(),
        }
    }

    pub fn key(&self, i: usize) -> Option<Key> {
        (i < self.count()).then(|| self.key_at(i))
    }

    /// Item `i` of a leaf.
    pub fn item(&self, i: usize) -> Option<(Key, &'a [u8])> {
        if !self.is_leaf() || i >= self.count() {
            return None;
        }
        let (from, len) = self.place_at(i);
        Some((self.key_at(i), &self.b[from..from + len]))
    }

    pub fn items(&self) -> impl Iterator<Item = (Key, &'a [u8])> + use<'a> {
        let node = *self;
        (0..self.count()).map_while(move |i| node.item(i))
    }

    /// Child `i` of an internal node, and the keys that this node makes it
    /// responsible for.
    pub fn child(&self, i: usize) -> Option<(Limits, TreePtr)> {
        if self.is_leaf() || i >= self.count() {
            return None;
        }
        let limits = Limits {
            low: self.key_at(i),
            high: self.key(i + 1).unwrap_or(self.limits().high),
        };
        Some((limits, self.ptr_at(i)))
    }

    pub fn children(&self) -> impl Iterator<Item = (Limits, TreePtr)> + use<'a> {
        let node = *self;
        (0..self.count()).map_while(move |i| node.child(i))
    }

    /// Where `key` stands in a leaf, or where it would be inserted.
    pub fn find(&self, key: Key) -> core::result::Result<usize, usize> {
        let (mut from, mut to) = (0, self.count());
        while from < to {
            let mid = (from + to) / 2;
            match self.key_at(mid).cmp(&key) {
                core::cmp::Ordering::Equal => return Ok(mid),
                core::cmp::Ordering::Less => from = mid + 1,
                core::cmp::Ordering::Greater => to = mid,
            }
        }
        Err(from)
    }

    /// The child that is responsible for `key`. `None`: the key lies outside
    /// the limits of this node, so it does not exist.
    pub fn child_for(&self, key: Key) -> Option<usize> {
        if self.is_leaf() || !self.limits().contain(key) {
            return None;
        }
        match self.find(key) {
            Ok(i) => Some(i),
            Err(i) => i.checked_sub(1),
        }
    }

    /// The number `fill` of a pointer to this node (FORMAT 4), if one belongs
    /// there: bytes of the entries and their data.
    pub fn fill(&self) -> u16 {
        let entries = self.count() * usize::from(self.entry_len());
        let data: usize = self.items().map(|(_, v)| v.len()).sum();
        // At most 4000: `check` has seen that all of it fits.
        (entries + data) as u16
    }
}
