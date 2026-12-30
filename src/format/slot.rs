// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

// The commit slot (FORMAT 3): the fixed part and the ids that are computed
// from it. The records behind it: `records`.

use super::fields::layout;
use super::label::{CRC_AT, seal};
use super::node::MAX_ITEMS;
use super::ptr::Ptr24;
use super::registry::NODE_PLAIN;
use super::{
    BLOCK, END_SUBVOL, FIRST_DATA_BLOCK, FIRST_SUBVOL, MAX_GENERATION, MAX_LEVEL, MAX_TOTAL_BLOCKS,
    MIN_TOTAL_BLOCKS, RING_SLOTS, Result, TAIL_BLOCKS, get_u32, must,
};
use crate::engine::format::siphash24;
use crate::storage::crc32c;
use alloc::boxed::Box;
use alloc::vec::Vec;

pub const SLOT_MAGIC: [u8; 8] = *b"NXFSCMT\0";
/// Records end here at the latest; the CRC stands at 4092.
pub const RECORDS_END: usize = 4088;

/// The volume was closed.
pub const SLOT_CLEAN: u32 = 1;
/// Written without all members of the pool.
pub const SLOT_DEGRADED: u32 = 1 << 1;
/// There may be unfinished work.
pub const SLOT_WORK: u32 = 1 << 2;

layout! {
    /// A slot whose magic, CRC, volume and place are right. Nothing else in it
    /// may be believed before its features were asked (`feature::access`), and
    /// then `check_ranges`.
    SlotRef, SlotMut, SLOT_FIELDS, len 512;
    0 magic set_magic: [u8; 8];
    8 slot_version set_slot_version: u16;
    10 fixed_len set_fixed_len: u16;
    12 flags set_flags: u32;
    16 volume_uuid set_volume_uuid: [u8; 16];
    32 generation set_generation: u64;
    40 total_blocks set_total_blocks: u64;
    48 incompat set_incompat: [u8; 32];
    80 ro_compat set_ro_compat: [u8; 32];
    112 compat set_compat: [u8; 32];
    144 root_tree set_root_tree: Ptr24;
    168 extent_tree set_extent_tree: Ptr24;
    192 group_tree set_group_tree: Ptr24;
    216 device_tree set_device_tree: Ptr24;
    240 used_blocks set_used_blocks: u64;
    248 reserve_blocks set_reserve_blocks: u64;
    256 next_subvol_id set_next_subvol_id: u64;
    264 commit_seconds set_commit_seconds: i64;
    272 commit_nanos set_commit_nanos: u32;
    280 mount_count set_mount_count: u64;
    288 parent_id set_parent_id: u64;
    296 session_id set_session_id: u64;
    304 public_uuid set_public_uuid: [u8; 16];
    320 trees_id set_trees_id: u64;
    328 parent_trees_id set_parent_trees_id: u64;
    336 nodes set_nodes: [u64; 6];
    384 extent_items set_extent_items: u64;
    392 max_height set_max_height: u8;
    393 max_tag_height set_max_tag_height: u8;
}

/// Places of the slot of commit `generation` on a device with `total` blocks.
pub fn slot_blocks(generation: u64, total: u64) -> [u64; 2] {
    let i = generation % RING_SLOTS;
    [super::RING_A + i, total.saturating_sub(RING_SLOTS) + i]
}

/// SipHash-2-4 with 0 replaced by 1: 0 means "none" wherever an id stands.
fn id(key: &[u8; 16], data: &[u8]) -> u64 {
    siphash24(key, data).max(1)
}

impl<'a> SlotRef<'a> {
    /// Reads what was found at place `index` of a ring (FORMAT 3.3, "good").
    /// Every error means only: no slot of this volume is here.
    pub fn parse(b: &'a [u8; BLOCK], volume_uuid: &[u8; 16], index: u64) -> Result<Self> {
        let s = SlotRef::over(b)?;
        must(s.magic() == SLOT_MAGIC, "slot: magic")?;
        must(get_u32(b, CRC_AT) == crc32c(&b[..CRC_AT]), "slot: CRC")?;
        must(s.volume_uuid() == *volume_uuid, "slot: another volume")?;
        must(
            (1..=MAX_GENERATION).contains(&s.generation()),
            "slot: generation",
        )?;
        must(s.generation() % RING_SLOTS == index, "slot: not its place")?;
        Ok(s)
    }

    /// The id of this commit. It is not stored.
    pub fn commit_id(&self) -> u64 {
        id(b"nxfs-commit-id-1", &self.bytes()[..CRC_AT])
    }

    /// What every comparison of `trees_id` uses (FORMAT 3.1).
    pub fn effective_trees_id(&self) -> u64 {
        match self.trees_id() {
            0 => self.commit_id(),
            t => t,
        }
    }

    /// A field that is outside its range and hides nothing: the commit counts
    /// all the same.
    pub fn odd_field(&self) -> Option<&'static str> {
        (self.commit_nanos() >= 1_000_000_000).then_some("slot: time of the commit")
    }

    /// Where the records begin.
    pub fn records_at(&self) -> Result<usize> {
        let at = usize::from(self.fixed_len());
        must(
            (Self::LEN..=RECORDS_END).contains(&at) && at.is_multiple_of(8),
            "slot: length of the fixed part",
        )?;
        Ok(at)
    }

    /// The fields that must be in range on a single device of `device_blocks`
    /// blocks (FORMAT 3.3). A reader that does not know the size of the device
    /// gives `u64::MAX`.
    pub fn check_ranges_single(&self, device_blocks: u64) -> Result<()> {
        let total = self.total_blocks();
        must(
            (MIN_TOTAL_BLOCKS..=MAX_TOTAL_BLOCKS.min(device_blocks)).contains(&total),
            "slot: size of the volume",
        )?;
        let region = FIRST_DATA_BLOCK..total - TAIL_BLOCKS;
        self.check_ranges(region.end - region.start, |block| region.contains(&block))?;
        must(self.device_tree().0.is_none(), "slot: device tree")
    }

    /// The same for any volume: `space` is the number of blocks that can hold
    /// something, `inside` says whether an address lies there. The pointer to
    /// the device tree is the business of the caller.
    pub fn check_ranges(&self, space: u64, inside: impl Fn(u64) -> bool) -> Result<()> {
        self.records_at()?;
        must(self.used_blocks() <= space, "slot: used blocks")?;
        must(self.reserve_blocks() <= space, "slot: reserve")?;
        must(
            (FIRST_SUBVOL + 1..=END_SUBVOL).contains(&self.next_subvol_id()),
            "slot: next subvolume",
        )?;
        let trees = [self.root_tree(), self.extent_tree(), self.group_tree()];
        for (ptr, nodes) in trees.iter().zip(self.nodes()) {
            ptr.0.check(self.generation())?;
            must(ptr.0.kind == NODE_PLAIN, "slot: kind of a volume tree")?;
            must(inside(ptr.0.block), "slot: tree outside the volume")?;
            must(
                (1..=self.used_blocks()).contains(&nodes),
                "slot: number of nodes",
            )?;
        }
        // Of the checksum and the device tree, which need not be there. (The
        // number of tree 5 is reserved.)
        let [.., checksums, _, devices] = self.nodes();
        must(
            checksums.max(devices) <= self.used_blocks(),
            "slot: number of nodes",
        )?;
        must(
            self.extent_items() <= self.nodes()[1].saturating_mul(MAX_ITEMS as u64),
            "slot: number of extent items",
        )?;
        must(
            self.max_height().max(self.max_tag_height()) <= MAX_LEVEL + 1,
            "slot: height of a tree",
        )
    }
}

impl<'a> SlotMut<'a> {
    /// The slot of the next commit begins as a copy of the last one, so that
    /// everything that this version does not know stays.
    pub fn edit(b: &'a mut [u8; BLOCK]) -> Self {
        SlotMut(b)
    }
}

/// Finishes a slot: its CRC.
pub fn seal_slot(b: &mut [u8; BLOCK]) {
    seal(b);
}

/// The slot of a volume that has nothing yet: magic, versions, `volume_uuid`.
/// All else is 0 and must be set.
pub fn new_slot(volume_uuid: [u8; 16]) -> Box<[u8; BLOCK]> {
    let mut b = Box::new([0; BLOCK]);
    SlotMut(&mut b[..])
        .set_magic(SLOT_MAGIC)
        .set_slot_version(1)
        .set_fixed_len(SlotRef::LEN as u16)
        .set_volume_uuid(volume_uuid)
        .set_public_uuid(volume_uuid);
    b
}

/// What makes a session different from every other one (FORMAT 3.1).
#[derive(Clone, Copy, Debug)]
pub struct SessionInput<'a> {
    /// Id of the commit that was mounted; 0 when formatting.
    pub commit_id: u64,
    pub public_uuid: [u8; 16],
    /// Of each device in use, in the order of their numbers.
    pub device_uuids: &'a [[u8; 16]],
    pub seconds: i64,
    pub nanos: u32,
    /// Up to 32 bytes of the caller; what is longer is cut.
    pub extra: &'a [u8],
}

pub fn session_id(s: &SessionInput<'_>) -> u64 {
    let mut v = Vec::new();
    v.extend(s.commit_id.to_le_bytes());
    v.extend(s.public_uuid);
    v.extend(s.device_uuids.iter().flatten());
    v.extend(s.seconds.to_le_bytes());
    v.extend(u64::from(s.nanos).to_le_bytes());
    v.extend(&s.extra[..s.extra.len().min(32)]);
    id(b"nxfs-session-id1", &v)
}

/// `subvol_uuid` that a subvolume gets in commit `generation` (FORMAT 7.1).
pub fn subvol_uuid(session_id: u64, parent_id: u64, generation: u64, subvol: u64) -> [u8; 16] {
    let mut v = [0; 32];
    for (i, n) in [session_id, parent_id, generation, subvol]
        .into_iter()
        .enumerate()
    {
        super::put_u64(&mut v, i * 8, n);
    }
    let mut out = [0; 16];
    super::put_u64(&mut out, 0, siphash24(b"nxfs-subvol-id1a", &v));
    super::put_u64(&mut out, 8, siphash24(b"nxfs-subvol-id1b", &v));
    out
}
