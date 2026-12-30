// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! On-disk structures (docs/v1/FORMAT.md): keys, tree pointers, label,
//! commit slot, feature bits. Every decoder validates and never panics on
//! malformed input.

use alloc::vec::Vec;

use super::fallible::try_vec_with_capacity;
use crate::error::NxfsError;
pub use crate::format::feature::FeatureSet;
use crate::format::feature::{Access, KNOWN, Wish, access};
use crate::format::items::device::{ChunkMut, ChunkRef, STRIPE_LEN};
use crate::format::label::{LABEL_BLOCKS, LabelRef, NewLabel, new_label};
use crate::format::ptr::Ptr24;
use crate::format::records::{Records, Walk, find_use, put_count, set_feature_use};
use crate::format::registry::{ENCRYPTION_FEATURE, Feature, LZ4_FEATURE, RECORD_FEATURES};
use crate::format::slot::{SlotMut, SlotRef};
#[cfg(any(test, feature = "test-internals"))]
use crate::format::slot::{new_slot, seal_slot};
use crate::storage::crc32c;

pub type Result<T> = core::result::Result<T, NxfsError>;

pub const BLOCK: usize = 4096;
pub use crate::format::label::LABEL_MAGIC;
pub use crate::format::slot::SLOT_MAGIC;
pub use crate::format::{
    FIRST_DATA_BLOCK, MAX_TOTAL_BLOCKS, MIN_GROUP_BLOCKS, MIN_TOTAL_BLOCKS, POOL_TOTAL_BLOCKS,
    RING_A, RING_SLOTS, TAIL_BLOCKS,
};
pub const MAX_TREE_DEPTH: u8 = 16;
pub const MAX_NAME: usize = 255;
pub const MAX_EXTENT_BLOCKS: u64 = crate::format::items::extent::MAX_EXTENT;
/// Default (and production format) block-group size: 1 GiB.
pub const DEFAULT_GROUP_BLOCKS: u32 = 262_144;
// Options of a new volume.
/// Files may be compressed with LZ4: the feature `lz4` is on from the start.
pub const WITH_LZ4: u64 = 1 << 0;
/// Small files are put into the tree in this session (`Volume::set_inline`).
pub const WITH_INLINE: u64 = 1 << 1;
/// Option of formatting: the first subvolume is a basic one, which a small reader
/// can always read (FORMAT 9).
pub const WITH_BASIC: u64 = 1 << 2;

// Tree ids.
pub const ROOT_TREE: u64 = 1;
pub const EXTENT_TREE: u64 = 2;
pub const GROUP_TREE: u64 = 3;
pub const CSUM_TREE: u64 = 4;
pub const DEVICE_TREE: u64 = 6;
pub const FIRST_SUBVOL: u64 = 256;
/// Root directory inode of every subvolume.
pub const ROOT_INO: u64 = 256;
pub const FIRST_FREE_INO: u64 = 257;

/// Whether an item with this key is a subvolume. (One with another number or offset
/// is something else that got this type by damage.)
pub(crate) fn is_subvol_key(k: &Key) -> bool {
    k.ty == T_SUBVOL && k.offset == 0 && crate::format::items::is_subvol(k.objectid)
}

// Item types (key.ty).
pub const T_INODE: u8 = 1;
pub const T_INODE_REF: u8 = 2;
pub const T_DIR_HASH: u8 = 3;
pub const T_DIR_INDEX: u8 = 4;
pub const T_EXTENT_DATA: u8 = 5;
pub const T_XATTR: u8 = 6;
/// Extended inode reference (links beyond the parent's INODE_REF item).
pub const T_INODE_EXTREF: u8 = 7;
/// Encrypted subvolume metadata item `(0, T_CRYPT_META, 0)` holding `next_ino`
/// and the encrypted tag-tree root pointer + tag (`ENCRYPTION.md` 8).
pub const T_CRYPT_META: u8 = 8;
/// Mark of unfinished work `(0, T_PENDING, inode)` in the tree of its
/// subvolume (FORMAT 7.5).
pub const T_PENDING: u8 = 10;
pub const T_ROOT_ITEM: u8 = 20;
pub const T_SUBVOL: u8 = 21;
/// Root-tree item `(0, DEFAULT_SUBVOL, 0)` → default subvolume id (u64).
pub const T_DEFAULT_SUBVOL: u8 = 22;
/// Root-tree item `(subvol_id, RECEIVED, 0)` → sender snapshot uuid (16 B) +
/// sender generation (8 B) (docs/v1/STREAM.md).
pub const T_RECEIVED: u8 = 23;
/// Root-tree item `(root_id, T_CRYPT_ROOT, 0)` → encryption root parameters
/// and wrapped key slots (docs/v1/ENCRYPTION.md). Type 23 is
/// `T_RECEIVED` (send/receive), so encryption uses 24.
pub const T_CRYPT_ROOT: u8 = 24;
pub const T_EXTENT: u8 = 30;
pub const T_GROUP: u8 = 31;
pub const T_CSUM: u8 = 50;
/// Encrypted per-root tag tree item `(logical_start, T_CRYPT_TAG, 0)` ->
/// contiguous 16-byte AES-256-GCM-SIV data-block tags (`ENCRYPTION.md` 8).
pub const T_CRYPT_TAG: u8 = 51;
/// Maximum 16-byte tags packed into one `T_CRYPT_TAG` item (`64 * 16 = 1024` B).
pub const CRYPT_TAGS_PER_ITEM: u64 = 64;
/// Device tree: chunk item `(logical_start, CHUNK, length)`.
pub const T_CHUNK: u8 = 61;
/// Device tree (dynamic pools): stripe move in progress
/// `(chunk_logical_start, MIGRATE, 0)` (POOLS 9).
pub const T_MIGRATE: u8 = 63;

pub fn get_u16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
pub fn get_u32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
pub fn get_u64(b: &[u8], o: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[o..o + 8]);
    u64::from_le_bytes(a)
}
pub fn put_u16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_le_bytes());
}
pub fn put_u32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}
pub fn put_u64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_le_bytes());
}

/// Bounds-checked slice accessor for decoders.
pub fn field(b: &[u8], o: usize, len: usize) -> Result<&[u8]> {
    let end = o.checked_add(len).ok_or(NxfsError::Corrupted)?;
    b.get(o..end).ok_or(NxfsError::Corrupted)
}

pub use crate::format::key::KEY_LEN;
pub use crate::format::{Key, MAX_GENERATION};

impl Key {
    pub const MIN: Key = Key::FIRST;
    pub const MAX: Key = Key::NO_LIMIT;

    pub fn encode(&self, b: &mut [u8]) {
        b[..KEY_LEN].copy_from_slice(&self.to_bytes());
    }
    pub fn decode(b: &[u8]) -> Result<Self> {
        Ok(Key::read(b)?)
    }
}

pub use crate::format::TreePtr;
pub use crate::format::ptr::{PTR_LEN, TAGGED_PTR_LEN};
pub use crate::format::registry::{NODE_ENCRYPTED, NODE_PLAIN};

/// What the label says (FORMAT 2). It never changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Label {
    pub volume_uuid: [u8; 16],
    pub device_uuid: [u8; 16],
    pub device_id: u16,
    /// Blocks of the volume when it was made.
    pub format_blocks: u64,
    pub format_time: i64,
    pub block_group_blocks: u32,
}

impl Label {
    pub fn of(l: &LabelRef<'_>) -> Self {
        Label {
            volume_uuid: l.volume_uuid(),
            device_uuid: l.device_uuid(),
            device_id: l.device_id(),
            format_blocks: l.format_blocks(),
            format_time: l.format_time(),
            block_group_blocks: l.group_blocks(),
        }
    }

    /// The copy that was found in block `place`.
    pub fn decode(b: &[u8; BLOCK], place: u64) -> Result<Self> {
        Ok(Self::of(&LabelRef::parse(b, place)?))
    }

    /// The bytes of a new label for block `place`.
    pub fn encode(&self, place: u64) -> [u8; BLOCK] {
        let n = NewLabel {
            volume_uuid: self.volume_uuid,
            device_uuid: self.device_uuid,
            device_id: self.device_id,
            format_blocks: self.format_blocks,
            format_time: self.format_time,
            group_blocks: self.block_group_blocks,
        };
        new_label(&n, place)
    }
}

/// What a commit slot says (FORMAT 3.1). Its bytes, with everything that this
/// version does not know, are kept beside it (`Store::slot_bytes`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CommitSlot {
    pub generation: u64,
    pub total_blocks: u64,
    pub flags: u32,
    pub incompat: FeatureSet,
    pub ro_compat: FeatureSet,
    pub compat: FeatureSet,
    pub root_tree: TreePtr,
    pub extent_tree: TreePtr,
    pub group_tree: TreePtr,
    /// Pools only.
    pub device_tree: TreePtr,
    pub total_used_blocks: u64,
    pub reserve_blocks: u64,
    pub next_subvol_id: u64,
    pub commit_time_sec: u64,
    pub commit_time_nsec: u32,
    pub mount_count: u64,
    /// Id of the commit before.
    pub parent_id: u64,
    pub session_id: u64,
    pub public_uuid: [u8; 16],
    pub trees_id: u64,
    pub parent_trees_id: u64,
    pub counts: TreeCounts,
}

/// Is `tree` one of the volume's own trees? Each is found by walking from the
/// slot, and nobody shares its nodes: these have no extent items (FORMAT 7).
pub const fn is_volume_tree(tree: u64) -> bool {
    tree <= DEVICE_TREE
}

/// Numbers of the trees that the slot has (FORMAT 3.1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TreeCounts {
    /// Nodes of the volume trees 1 to 6.
    pub nodes: [u64; 6],
    /// Items of the extent tree.
    pub extents: u64,
    /// Largest height of a subvolume tree and of a tag tree. May be too large.
    pub heights: [u8; 2],
    /// Extent items of compressed data, and encrypted subvolumes: the use counts
    /// of the features (record 1).
    pub lz4: u64,
    pub encrypted: u64,
}

impl TreeCounts {
    /// Nodes of volume tree `tree`.
    pub fn of(&mut self, tree: u64) -> Option<&mut u64> {
        self.nodes.get_mut(tree.checked_sub(1)? as usize)
    }
}

impl CommitSlot {
    pub fn of(s: &SlotRef<'_>) -> Self {
        let mut counts = TreeCounts {
            nodes: s.nodes(),
            extents: s.extent_items(),
            heights: [s.max_height(), s.max_tag_height()],
            lz4: 0,
            encrypted: 0,
        };
        // (Damaged ones do no harm: `check` compares them.)
        if let Ok(Some(uses)) = Walk::find(s, RECORD_FEATURES) {
            let count = |f: Feature| {
                let u = find_use(uses.data, f.class as u8, f.bit).ok().flatten();
                u.map_or(0, |(_, u)| u.count())
            };
            counts.lz4 = count(LZ4_FEATURE);
            counts.encrypted = count(ENCRYPTION_FEATURE);
        }
        CommitSlot {
            generation: s.generation(),
            total_blocks: s.total_blocks(),
            flags: s.flags(),
            incompat: FeatureSet(s.incompat()),
            ro_compat: FeatureSet(s.ro_compat()),
            compat: FeatureSet(s.compat()),
            root_tree: s.root_tree().0,
            extent_tree: s.extent_tree().0,
            group_tree: s.group_tree().0,
            device_tree: s.device_tree().0,
            total_used_blocks: s.used_blocks(),
            reserve_blocks: s.reserve_blocks(),
            next_subvol_id: s.next_subvol_id(),
            commit_time_sec: s.commit_seconds() as u64,
            commit_time_nsec: s.commit_nanos(),
            mount_count: s.mount_count(),
            parent_id: s.parent_id(),
            session_id: s.session_id(),
            public_uuid: s.public_uuid(),
            trees_id: s.trees_id(),
            parent_trees_id: s.parent_trees_id(),
            counts,
        }
    }

    /// The slot in `b`, if it is one of the volume `uuid`, this version knows its
    /// features, and its fields are in range.
    pub fn decode(b: &[u8; BLOCK], uuid: &[u8; 16]) -> Result<Self> {
        let index = SlotRef::over(b)?.generation() % RING_SLOTS;
        let s = SlotRef::parse(b, uuid, index)?;
        if let Access::Refused(_) = access(&s, &KNOWN, Wish::ReadOnly)? {
            return Err(NxfsError::NotSupported);
        }
        s.check_ranges_single(u64::MAX)?;
        Ok(Self::of(&s))
    }

    /// Puts all fields into the slot `b`; its records and its CRC are the
    /// business of the caller.
    pub fn put(&self, b: &mut [u8; BLOCK]) {
        SlotMut::edit(b)
            .set_generation(self.generation)
            .set_total_blocks(self.total_blocks)
            .set_flags(self.flags)
            .set_incompat(self.incompat.0)
            .set_ro_compat(self.ro_compat.0)
            .set_compat(self.compat.0)
            .set_root_tree(Ptr24(self.root_tree))
            .set_extent_tree(Ptr24(self.extent_tree))
            .set_group_tree(Ptr24(self.group_tree))
            .set_device_tree(Ptr24(self.device_tree))
            .set_used_blocks(self.total_used_blocks)
            .set_reserve_blocks(self.reserve_blocks)
            .set_next_subvol_id(self.next_subvol_id)
            .set_commit_seconds(self.commit_time_sec as i64)
            .set_commit_nanos(self.commit_time_nsec)
            .set_mount_count(self.mount_count)
            .set_parent_id(self.parent_id)
            .set_session_id(self.session_id)
            .set_public_uuid(self.public_uuid)
            .set_trees_id(self.trees_id)
            .set_parent_trees_id(self.parent_trees_id)
            .set_nodes(self.counts.nodes)
            .set_extent_items(self.counts.extents)
            .set_max_height(self.counts.heights[0])
            .set_max_tag_height(self.counts.heights[1]);
    }

    /// Puts the use counts of this slot into record 1 of `b`, where they stand.
    /// `false`: one of them stands nowhere yet.
    pub fn put_uses(&self, b: &mut [u8; BLOCK]) -> bool {
        let there = |f: Feature| self.incompat.has(f.bit);
        let mut put = |f: Feature, n| !there(f) || put_count(b, f.class as u8, f.bit, n);
        put(LZ4_FEATURE, self.counts.lz4) & put(ENCRYPTION_FEATURE, self.counts.encrypted)
    }

    /// Record 1 with the use counts of this slot, if it differs from the one in
    /// `records`.
    pub fn count_uses(&self, records: &mut Records) -> Result<bool> {
        let old = records.get(RECORD_FEATURES).map(|r| r.data.clone());
        let mut data = old.clone().unwrap_or_default();
        for (f, n) in [
            (LZ4_FEATURE, self.counts.lz4),
            (ENCRYPTION_FEATURE, self.counts.encrypted),
        ] {
            if self.incompat.has(f.bit) {
                data = set_feature_use(&data, f.class as u8, f.bit, Some(n))?;
            }
        }
        let changed = old.unwrap_or_default() != data;
        if changed {
            records.set(RECORD_FEATURES, data);
        }
        Ok(changed)
    }

    /// The whole slot, as the first one of a volume would be.
    #[cfg(any(test, feature = "test-internals"))]
    pub fn encode(&self, uuid: [u8; 16]) -> [u8; BLOCK] {
        let mut b = new_slot(uuid);
        self.put(&mut b);
        let mut records = Records::default();
        if self.count_uses(&mut records).is_ok() {
            let _ = records.write(&mut b);
        }
        seal_slot(&mut b);
        *b
    }
}

/// Whether `b` is an intact commit slot (magic and checksum) of a volume other
/// than `uuid`. Then a label at the end of the device is the rest of an older
/// volume (FORMAT 2, "Finding the label").
pub fn is_foreign_slot(b: &[u8; BLOCK], uuid: &[u8; 16]) -> bool {
    b[0..8] == SLOT_MAGIC
        && get_u32(b, BLOCK - 4) == crc32c(&b[..BLOCK - 4])
        && b[16..32] != uuid[..]
}

/// Places of the three labels of a volume with `total` blocks.
pub fn label_blocks(total: u64) -> [u64; 3] {
    [LABEL_BLOCKS[0], LABEL_BLOCKS[1], total - TAIL_BLOCKS]
}
/// Places of slot `slot` in both rings.
pub fn slot_blocks(total: u64, slot: u64) -> [u64; 2] {
    crate::format::slot::slot_blocks(slot, total)
}

/// SipHash-2-4 (directory name hashing, keyed per volume).
pub fn siphash24(key: &[u8; 16], data: &[u8]) -> u64 {
    siphash24_two(key, &[], data)
}

/// SipHash-2-4 over the concatenation `prefix || data` without allocating.
pub fn siphash24_two(key: &[u8; 16], prefix: &[u8], data: &[u8]) -> u64 {
    let k0 = u64::from_le_bytes(key[0..8].try_into().unwrap_or([0; 8]));
    let k1 = u64::from_le_bytes(key[8..16].try_into().unwrap_or([0; 8]));
    let mut v0 = 0x736f_6d65_7073_6575u64 ^ k0;
    let mut v1 = 0x646f_7261_6e64_6f6du64 ^ k1;
    let mut v2 = 0x6c79_6765_6e65_7261u64 ^ k0;
    let mut v3 = 0x7465_6462_7974_6573u64 ^ k1;
    #[inline]
    fn round(v0: &mut u64, v1: &mut u64, v2: &mut u64, v3: &mut u64) {
        *v0 = v0.wrapping_add(*v1);
        *v1 = v1.rotate_left(13);
        *v1 ^= *v0;
        *v0 = v0.rotate_left(32);
        *v2 = v2.wrapping_add(*v3);
        *v3 = v3.rotate_left(16);
        *v3 ^= *v2;
        *v0 = v0.wrapping_add(*v3);
        *v3 = v3.rotate_left(21);
        *v3 ^= *v0;
        *v2 = v2.wrapping_add(*v1);
        *v1 = v1.rotate_left(17);
        *v1 ^= *v2;
        *v2 = v2.rotate_left(32);
    }
    let len = prefix.len().wrapping_add(data.len());
    let mut buf = [0u8; 8];
    let mut fill = 0usize;
    for part in [prefix, data] {
        let mut p = part;
        if fill > 0 {
            let take = (8 - fill).min(p.len());
            buf[fill..fill + take].copy_from_slice(&p[..take]);
            fill += take;
            p = &p[take..];
            if fill == 8 {
                let m = u64::from_le_bytes(buf);
                v3 ^= m;
                round(&mut v0, &mut v1, &mut v2, &mut v3);
                round(&mut v0, &mut v1, &mut v2, &mut v3);
                v0 ^= m;
                fill = 0;
            }
        }
        let (chunks, rem) = p.as_chunks::<8>();
        for c in chunks {
            let m = u64::from_le_bytes(*c);
            v3 ^= m;
            round(&mut v0, &mut v1, &mut v2, &mut v3);
            round(&mut v0, &mut v1, &mut v2, &mut v3);
            v0 ^= m;
        }
        if !rem.is_empty() {
            buf[..rem.len()].copy_from_slice(rem);
            fill = rem.len();
        }
    }
    let mut last = [0u8; 8];
    last[..fill].copy_from_slice(&buf[..fill]);
    last[7] = len as u8;
    let m = u64::from_le_bytes(last);
    v3 ^= m;
    round(&mut v0, &mut v1, &mut v2, &mut v3);
    round(&mut v0, &mut v1, &mut v2, &mut v3);
    v0 ^= m;
    v2 ^= 0xff;
    for _ in 0..4 {
        round(&mut v0, &mut v1, &mut v2, &mut v3);
    }
    v0 ^ v1 ^ v2 ^ v3
}

// ======================================================================
// Pool items (POOLS 3 and 9)
// ======================================================================

/// Chunk profile: one copy on one member.
pub const PROFILE_SINGLE: u8 = 1;
/// Chunk profile: two copies on two members.
pub const PROFILE_MIRROR2: u8 = 2;
/// Chunk profile: three copies on three members.
pub const PROFILE_MIRROR3: u8 = 3;
/// Chunk profile: RAID-Z with one parity block per row (data chunks only;
/// POOLS 3).
pub const PROFILE_RAIDZ1: u8 = 4;
/// Chunk profile: RAID-Z with two parity blocks per row (P and Q).
pub const PROFILE_RAIDZ2: u8 = 5;
pub use crate::format::items::device::{CHUNK_DATA, CHUNK_METADATA, CHUNK_SYSTEM};

/// Copies (stripes) of a mirror or single profile.
pub fn profile_copies(profile: u8) -> Option<usize> {
    match profile {
        PROFILE_SINGLE => Some(1),
        PROFILE_MIRROR2 => Some(2),
        PROFILE_MIRROR3 => Some(3),
        _ => None,
    }
}

/// Parity blocks per row of a RAID-Z profile.
pub fn profile_parity(profile: u8) -> Option<usize> {
    match profile {
        PROFILE_RAIDZ1 => Some(1),
        PROFILE_RAIDZ2 => Some(2),
        _ => None,
    }
}

/// Mirror copies used for metadata in a pool of `profile` (metadata is
/// always mirrored, POOLS 3).
pub fn metadata_copies(profile: u8) -> Option<usize> {
    match profile {
        PROFILE_RAIDZ1 => Some(2),
        PROFILE_RAIDZ2 => Some(3),
        p => profile_copies(p),
    }
}

/// What the items of a device tree are checked against.
pub fn pool_volume(group_blocks: u32) -> crate::format::items::Volume {
    crate::format::items::Volume {
        generation: MAX_GENERATION,
        end_block: POOL_TOTAL_BLOCKS,
        group_blocks,
        later: false,
    }
}

/// A chunk: logical range `[logical, logical + len)` and its stripes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChunkItem {
    pub logical: u64,
    pub len: u64,
    pub profile: u8,
    pub flags: u8,
    /// (device id, physical start) per stripe.
    pub stripes: Vec<(u16, u64)>,
}

impl ChunkItem {
    /// Kind of the block group that the chunk is.
    pub fn group_kind(&self) -> u8 {
        use crate::format::registry::{GROUP_DATA, GROUP_METADATA, GROUP_MIXED, GROUP_SYSTEM};
        match self.flags {
            CHUNK_SYSTEM => GROUP_SYSTEM,
            CHUNK_METADATA => GROUP_METADATA,
            CHUNK_DATA => GROUP_DATA,
            _ => GROUP_MIXED,
        }
    }

    /// The value of a new chunk (POOLS 3).
    pub fn encode(&self) -> Vec<u8> {
        let mut v = alloc::vec![0u8; ChunkRef::LEN + STRIPE_LEN * self.stripes.len()];
        if let Ok(mut c) = ChunkMut::over(&mut v) {
            c.set_profile(self.profile)
                .set_width(self.stripes.len() as u8)
                .set_parity(profile_parity(self.profile).unwrap_or(0) as u8)
                .set_flags(self.flags);
        }
        for (i, &(d, p)) in self.stripes.iter().enumerate() {
            put_u16(&mut v, ChunkRef::LEN + STRIPE_LEN * i, d);
            put_u64(&mut v, ChunkRef::LEN + STRIPE_LEN * i + 2, p);
        }
        v
    }

    /// An item of the device tree. `group_blocks` is from the label.
    pub fn decode(k: &Key, v: &[u8], group_blocks: u32) -> Result<Self> {
        if k.ty != T_CHUNK {
            return Err(NxfsError::Corrupted);
        }
        let c = ChunkRef::parse(&pool_volume(group_blocks), *k, v)?;
        Self::of(k, &c)
    }

    pub fn of(k: &Key, c: &ChunkRef<'_>) -> Result<Self> {
        let mut stripes: Vec<(u16, u64)> = try_vec_with_capacity(c.width().into())?;
        stripes.extend(c.stripes().map(|s| (s.device, s.first_block)));
        Ok(Self {
            logical: k.objectid,
            len: k.offset,
            profile: c.profile(),
            flags: c.holds(),
            stripes,
        })
    }

    pub fn key(&self) -> Key {
        Key::new(self.logical, T_CHUNK, self.len)
    }

    /// RAID-Z geometry: (parity blocks per row, data blocks per row).
    pub fn raidz(&self) -> Option<(u64, u64)> {
        let p = profile_parity(self.profile)? as u64;
        Some((p, self.stripes.len() as u64 - p))
    }

    /// Physical blocks each stripe member holds.
    pub fn stripe_len(&self) -> u64 {
        match self.raidz() {
            Some((_, d)) => self.len.div_ceil(d),
            None => self.len,
        }
    }
}

/// Stripe move item `(chunk, MIGRATE, 0)`: `from_device 2 | to_device 2 |
/// to_physical 8 | cursor 8`. The chunk's stripe on `from_device` is being
/// copied to `to_device` at `to_physical`; `cursor` is the next logical
/// block to copy (POOLS 9).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MigrateItem {
    pub chunk: u64,
    pub from: u16,
    pub to: u16,
    pub to_phys: u64,
    pub cursor: u64,
}

pub const MIGRATE_ITEM_LEN: usize = 20;

impl MigrateItem {
    pub fn encode(&self) -> Vec<u8> {
        let mut v = alloc::vec![0u8; MIGRATE_ITEM_LEN];
        put_u16(&mut v, 0, self.from);
        put_u16(&mut v, 2, self.to);
        put_u64(&mut v, 4, self.to_phys);
        put_u64(&mut v, 12, self.cursor);
        v
    }

    pub fn decode(k: &Key, v: &[u8]) -> Result<Self> {
        if k.ty != T_MIGRATE || k.offset != 0 || v.len() != MIGRATE_ITEM_LEN {
            return Err(NxfsError::Corrupted);
        }
        let m = Self {
            chunk: k.objectid,
            from: get_u16(v, 0),
            to: get_u16(v, 2),
            to_phys: get_u64(v, 4),
            cursor: get_u64(v, 12),
        };
        if m.from == m.to {
            return Err(NxfsError::Corrupted);
        }
        Ok(m)
    }

    pub fn key(&self) -> Key {
        Key::new(self.chunk, T_MIGRATE, 0)
    }
}

/// Received snapshot identity item `(subvol_id, RECEIVED, 0)` in the root
/// tree (docs/v1/STREAM.md): sender snapshot UUID (16 bytes) and
/// sender snapshot generation (8 bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReceivedItem {
    pub uuid: [u8; 16],
    pub generation: u64,
}

/// Encoded byte length of a [`ReceivedItem`].
pub const RECEIVED_ITEM_LEN: usize = 24;

impl ReceivedItem {
    pub fn encode(&self) -> [u8; RECEIVED_ITEM_LEN] {
        let mut v = [0u8; RECEIVED_ITEM_LEN];
        v[0..16].copy_from_slice(&self.uuid);
        put_u64(&mut v, 16, self.generation);
        v
    }

    pub fn decode(v: &[u8]) -> Result<Self> {
        if v.len() < RECEIVED_ITEM_LEN {
            return Err(NxfsError::Corrupted);
        }
        let uuid: [u8; 16] = v[0..16].try_into().map_err(|_| NxfsError::Corrupted)?;
        let generation = get_u64(v, 16);
        if uuid == [0u8; 16] || generation == 0 || generation == u64::MAX {
            return Err(NxfsError::Corrupted);
        }
        Ok(Self { uuid, generation })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn siphash_reference_vector() {
        // Reference test vector from the SipHash paper: key 00..0f, message
        // 00..0e (15 bytes) -> 0xa129ca6149be45e5.
        let key: [u8; 16] = core::array::from_fn(|i| i as u8);
        let msg: alloc::vec::Vec<u8> = (0..15u8).collect();
        assert_eq!(siphash24(&key, &msg), 0xa129_ca61_49be_45e5);
        assert_eq!(siphash24(&key, &[]), 0x726f_db47_dd0e_0e31);
        for split in 0..=msg.len() {
            assert_eq!(
                siphash24_two(&key, &msg[..split], &msg[split..]),
                0xa129_ca61_49be_45e5
            );
        }
        let mut combined = alloc::vec::Vec::new();
        for len in 0..=24usize {
            combined.clear();
            combined.extend_from_slice(b"x:");
            combined.extend((0..len as u8).map(|b| b.wrapping_mul(17)));
            assert_eq!(
                siphash24_two(&key, b"x:", &combined[2..]),
                siphash24(&key, &combined),
                "len {len}"
            );
        }
    }

    #[test]
    fn a_label_and_a_slot_are_read_as_written() {
        let l = Label {
            volume_uuid: [7; 16],
            device_uuid: [8; 16],
            device_id: 0,
            format_blocks: 8192,
            format_time: -5,
            block_group_blocks: 8192,
        };
        for place in label_blocks(8192) {
            assert_eq!(Label::decode(&l.encode(place), place), Ok(l));
            assert!(Label::decode(&l.encode(place), place + 1).is_err());
        }
        let ptr = |block, level| TreePtr {
            crc: 77,
            ..TreePtr::open(block, 5, level, NODE_PLAIN)
        };
        let mut s = CommitSlot {
            generation: 5,
            total_blocks: 8192,
            root_tree: ptr(100, 0),
            extent_tree: ptr(101, 1),
            group_tree: ptr(102, 0),
            total_used_blocks: 10,
            next_subvol_id: 257,
            commit_time_sec: 1,
            commit_time_nsec: 2,
            mount_count: 1,
            parent_id: 11,
            session_id: 12,
            public_uuid: [9; 16],
            trees_id: 13,
            parent_trees_id: 14,
            counts: TreeCounts {
                nodes: [1, 3, 1, 1, 0, 0],
                extents: 7,
                heights: [1, 0],
                lz4: 0,
                encrypted: 0,
            },
            ..CommitSlot::default()
        };
        assert_eq!(
            CommitSlot::decode(&s.encode(l.volume_uuid), &l.volume_uuid),
            Ok(s)
        );
        assert!(CommitSlot::decode(&s.encode([6; 16]), &l.volume_uuid).is_err());
        // The use counts are in record 1, for features whose bit is set.
        s.incompat.insert(LZ4_FEATURE.bit);
        s.incompat.insert(ENCRYPTION_FEATURE.bit);
        (s.counts.lz4, s.counts.encrypted) = (3, 1);
        let b = s.encode(l.volume_uuid);
        assert_eq!(CommitSlot::decode(&b, &l.volume_uuid), Ok(s));
        // Something this version does not know.
        s.incompat.insert(5);
        let b = s.encode(l.volume_uuid);
        assert_eq!(
            CommitSlot::decode(&b, &l.volume_uuid),
            Err(NxfsError::NotSupported)
        );
    }
}
