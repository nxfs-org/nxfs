// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Opening a pool (POOLS 5): reading the slots of all devices, and what follows
//! from the commit that `pool_choice` takes.

use super::change::MOST_MOVES;
use super::*;
use crate::engine::node::{Body, Expect, Node};
use crate::engine::store::another_volume;
use crate::format::feature::{Access, KNOWN, Wish, access};
use crate::format::items::device::{ChunkRef, GoneRef, MigrateRef};
use crate::format::label::{LABEL_BLOCKS, LabelRef, last_label_block};
use crate::format::pool_choice::{
    At, Candidate, Choice, Commit, Device, Devices, Role, Seat, Stripes, Tree, TreeRead,
};
use crate::format::records::{Records, UseRef, feature_uses};
use crate::format::records_pool::{MEMBER_REMOVING, Members};
use crate::format::registry::{
    CHUNK, GONE, MIGRATE, POOL_FEATURE, RAIDZ_FEATURE, RECORD_FEATURES, RECORD_MEMBERS,
    RECORD_SYSTEM_CHUNKS,
};
use crate::format::slot::SlotRef;
use crate::format::slot_pool::{ChunkRange, PoolSlot, check_pool_slot, check_ranges_pool};
use alloc::string::String;
use core::fmt;

type SlotBytes = Box<[u8; BLOCK_SIZE]>;

/// What the caller wants.
#[derive(Clone, Copy, Debug, Default)]
pub struct PoolOptions {
    /// Nothing will be written.
    pub read_only: bool,
    /// Write also where members are missing, as long as it can be read.
    pub degraded: bool,
    /// Go on with the part of this device (`device_uuid`), if the pool was used in
    /// parts.
    pub part: Option<[u8; 16]>,
}

/// Something about a device that the user should know.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Note {
    /// The device with this place in the list has no good label.
    NoLabel(usize),
    /// Smaller than its label says.
    TooSmall([u8; 16]),
    /// A place of a slot cannot be read in either ring: it could have a newer commit
    /// that nobody sees.
    SlotUnread([u8; 16]),
    /// Two different good slots of its newest generation.
    SlotsDiffer([u8; 16]),
    /// It lost something that it had confirmed, and is rebuilt from the start.
    Damaged([u8; 16]),
    /// It was removed or replaced, or never finished adding, and is not used.
    NotUsed([u8; 16]),
}

/// A commit, as a message names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Part {
    pub generation: u64,
    /// Seconds of its commit time.
    pub time: u64,
    /// Devices that belong to it; with `NewerElsewhere` and `UsedInParts` those that have
    /// all of it, each of which can be named as the `part` to go on with. (None, if it
    /// cannot be read from what is here.)
    pub devices: Vec<[u8; 16]>,
    /// Members that it needs and that are not here.
    pub missing: Vec<[u8; 16]>,
    /// Devices that have a commit which this one does not know (`NewerElsewhere`), or
    /// that belong to it, but cannot be named (`UsedInParts`): what is on them is not all
    /// there.
    pub others: Vec<[u8; 16]>,
}

/// Why a pool was not opened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PoolError {
    Fs(NxfsError),
    /// None of the devices belongs to a pool.
    NotAPool,
    /// The devices are of different volumes.
    OtherVolume,
    /// Two devices have this `device_uuid`: one is a copy of the other.
    Twice([u8; 16]),
    /// This device has something on it that only a later version knows.
    LaterVersion([u8; 16]),
    /// Devices (`others`) have a commit that the best one here does not know. Those that
    /// can tell whether it was ever finished (`missing`) are not here.
    NewerElsewhere(Part),
    /// Members are missing.
    MembersMissing(Part),
    /// It was used in parts, separately. The best one is the last.
    UsedInParts(Vec<Part>),
    /// The device that was named cannot go on alone.
    NoSuchPart,
    /// The newest commit is here, but its device tree cannot be read, so nobody knows
    /// what the devices are that it does not name.
    TreeDamaged {
        newest: Part,
        /// They may have been removed from the pool long ago.
        strangers: Vec<[u8; 16]>,
        /// What would be the matter if they were not.
        otherwise: Box<PoolError>,
    },
    /// `error`, and devices that are here could not be used.
    NotUsed {
        notes: Vec<Note>,
        error: Box<PoolError>,
    },
}

impl From<NxfsError> for PoolError {
    fn from(e: NxfsError) -> Self {
        PoolError::Fs(e)
    }
}

impl PoolError {
    /// With the reason why devices that are here were not used.
    fn because(self, notes: Vec<Note>) -> Self {
        if notes.is_empty() || self == PoolError::Fs(NxfsError::NoMem) {
            return self;
        }
        PoolError::NotUsed {
            notes,
            error: Box::new(self),
        }
    }

    /// Why the pool was not opened, without the notes about devices.
    pub fn reason(&self) -> &PoolError {
        match self {
            PoolError::NotUsed { error, .. } => error.reason(),
            e => e,
        }
    }

    /// The nearest plain error.
    pub fn plain(&self) -> NxfsError {
        match self {
            PoolError::Fs(e) => *e,
            PoolError::NotUsed { error, .. } => error.plain(),
            PoolError::TreeDamaged { .. } => NxfsError::Corrupted,
            PoolError::LaterVersion(_) => NxfsError::NotSupported,
            PoolError::MembersMissing(_) => NxfsError::Io,
            _ => NxfsError::Invalid,
        }
    }
}

/// A device uuid as text.
pub struct DeviceId<'a>(pub &'a [u8; 16]);

impl fmt::Display for DeviceId<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, b) in self.0.iter().enumerate() {
            if matches!(i, 4 | 6 | 8 | 10) {
                f.write_str("-")?;
            }
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}

struct Ids<'a>(&'a [[u8; 16]]);

impl fmt::Display for Ids<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, d) in self.0.iter().enumerate() {
            write!(f, "{}{}", if i > 0 { ", " } else { "" }, DeviceId(d))?;
        }
        Ok(())
    }
}

impl fmt::Display for Part {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "commit {} (time {})", self.generation, self.time)
    }
}

impl fmt::Display for Note {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Note::NoLabel(i) => write!(f, "device {} of the list has no good label", i + 1),
            Note::TooSmall(d) => write!(f, "device {} is smaller than it was", DeviceId(d)),
            Note::SlotUnread(d) => write!(
                f,
                "device {} cannot read a place where its newest commit could be",
                DeviceId(d)
            ),
            Note::SlotsDiffer(d) => write!(
                f,
                "device {} has two different newest commits, and is not used",
                DeviceId(d)
            ),
            Note::Damaged(d) => write!(
                f,
                "device {} lacks something that it should have, and has to be rebuilt",
                DeviceId(d)
            ),
            Note::NotUsed(d) => write!(f, "device {} is no member any more", DeviceId(d)),
        }
    }
}

impl fmt::Display for PoolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PoolError::Fs(e) => write!(f, "{e}"),
            PoolError::NotUsed { notes, error } => {
                write!(f, "{error}")?;
                notes.iter().try_for_each(|n| write!(f, "; {n}"))
            }
            PoolError::NotAPool => f.write_str("these devices are no pool"),
            PoolError::OtherVolume => f.write_str("the devices belong to different volumes"),
            PoolError::Twice(d) => write!(
                f,
                "two devices are copies of each other (device {}): use only one of them",
                DeviceId(d)
            ),
            PoolError::LaterVersion(d) => write!(
                f,
                "a later version of NXFS has written device {}, with something that this one does not know",
                DeviceId(d)
            ),
            PoolError::NewerElsewhere(p) => write!(
                f,
                "a commit that {p} does not know is on {}, and devices that may have it too, \
                 with later ones, are not here: {}",
                Ids(&p.others),
                Ids(&p.missing)
            ),
            PoolError::MembersMissing(p) if p.missing.is_empty() => {
                write!(f, "{p} cannot be read from what the devices here have")
            }
            PoolError::MembersMissing(p) => {
                write!(
                    f,
                    "{p} needs devices that are not here: {}",
                    Ids(&p.missing)
                )
            }
            PoolError::UsedInParts(parts) => {
                f.write_str("the pool was used in parts, separately:")?;
                for p in parts {
                    write!(f, "\n  {p}: ")?;
                    match (p.devices.is_empty(), p.others.is_empty()) {
                        (false, true) => write!(f, "{}", Ids(&p.devices))?,
                        (false, false) => write!(
                            f,
                            "{} (also {}, which cannot be named: it has not all of it)",
                            Ids(&p.devices),
                            Ids(&p.others)
                        )?,
                        (true, _) if p.missing.is_empty() => write!(
                            f,
                            "cannot be read from {}: what is newest is damaged there",
                            Ids(&p.others)
                        )?,
                        (true, _) => write!(
                            f,
                            "cannot be read from {}, needs {}",
                            Ids(&p.others),
                            Ids(&p.missing)
                        )?,
                    }
                }
                Ok(())
            }
            PoolError::NoSuchPart => {
                f.write_str("the pool cannot go on with the part of this device; name another one")
            }
            PoolError::TreeDamaged {
                newest, strangers, ..
            } => write!(
                f,
                "the list of chunks and removed devices (the device tree) of the newest {newest} \
                 is damaged. It does not name these devices as members, and they may have been \
                 removed from the pool long ago; take them out and mount again: {}",
                Ids(strangers)
            ),
        }
    }
}

/// The commit that the pool runs on.
pub(super) struct Opened {
    pub(super) slot: SlotBytes,
    /// Generation of the newer one that is damaged.
    pub(super) damaged: Option<u64>,
}

/// All slots that were found, to go back to an older one.
pub(super) struct History {
    devices: Vec<Device>,
    /// The bytes of `devices[i].slots[j]`.
    bytes: Vec<Vec<SlotBytes>>,
    /// The older ones of the line, the newest last.
    older: Vec<At>,
}

/// A device that takes part (POOLS 5, step 1).
struct Found<D> {
    dev: D,
    label: Label,
    slots: Vec<SlotBytes>,
}

/// What a device tree has.
#[derive(Default)]
struct FullTree {
    chunks: BTreeMap<u64, ChunkItem>,
    moves: Vec<MigrateItem>,
    gone: Vec<([u8; 16], Known)>,
}

impl FullTree {
    /// Take in one item. `false`: this version does not know it.
    fn take(&mut self, vol: &crate::format::items::Volume, k: &Key, v: &[u8]) -> Result<bool> {
        match k.ty {
            CHUNK => {
                let c = ChunkItem::of(k, &ChunkRef::parse(vol, *k, v)?)?;
                self.chunks.insert(c.logical, c);
            }
            MIGRATE => {
                MigrateRef::parse(vol, *k, v)?;
                self.moves.push(MigrateItem::decode(k, v)?);
            }
            GONE => {
                let g = GoneRef::parse(*k, v)?;
                let known = Known {
                    base_id: g.base_id(),
                    base_parent: g.base_parent(),
                    base_trees: g.base_trees(),
                    base_parent_trees: g.base_parent_trees(),
                    cursor_slot: g.cursor_slot(),
                    given_up: g.given_up(),
                };
                self.gone.push((g.device_uuid(), known));
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}

enum TreeError {
    Damaged,
    /// Good, but of a later version.
    Later,
    Missing,
    NoMem,
}

impl From<NxfsError> for TreeError {
    fn from(e: NxfsError) -> Self {
        match e {
            NxfsError::NoMem => TreeError::NoMem,
            NxfsError::NotSupported => TreeError::Later,
            _ => TreeError::Damaged,
        }
    }
}

impl From<crate::format::FormatError> for TreeError {
    fn from(e: crate::format::FormatError) -> Self {
        NxfsError::from(e).into()
    }
}

/// `Err` only without memory.
fn there<D: BlockDevice>(dev: &D, block: u64, buf: &mut [u8; BLOCK_SIZE]) -> Result<bool> {
    Ok(but_no_mem_dev(dev.read_block(block, buf))?.is_some())
}

/// The label of a device and its place: its own copies, never mixed with those of others.
fn read_label<D: BlockDevice>(dev: &D) -> core::result::Result<Option<(Label, u64)>, PoolError> {
    let mut buf = try_boxed_zero_block()?;
    let last = last_label_block(dev.total_blocks());
    for place in LABEL_BLOCKS.into_iter().chain(last) {
        if place < dev.total_blocks() && there(dev, place, &mut buf)? {
            match LabelRef::parse(&buf, place) {
                Ok(l) => return Ok(Some((Label::of(&l), place))),
                Err(e @ crate::format::FormatError::Unsupported { .. }) => {
                    return Err(NxfsError::from(e).into());
                }
                Err(crate::format::FormatError::Damaged(_)) => {}
            }
        }
    }
    Ok(None)
}

/// The same, but one that this version does not know is as good as none.
pub(super) fn label_of<D: BlockDevice>(dev: &D) -> Result<Option<Label>> {
    match read_label(dev) {
        Err(PoolError::Fs(NxfsError::NoMem)) => Err(NxfsError::NoMem),
        l => Ok(l.unwrap_or(None).map(|l| l.0)),
    }
}

/// The good slots of both rings, the newest first, each once. The inner error says why
/// the device is as good as absent.
fn read_slots<D: BlockDevice>(
    dev: &D,
    label: &Label,
) -> Result<core::result::Result<Vec<SlotBytes>, Note>> {
    let mut all: Vec<(u64, u64, SlotBytes)> = Vec::new();
    let mut buf = try_boxed_zero_block()?;
    for i in 0..RING_SLOTS {
        let mut read = false;
        for b in slot_blocks(label.format_blocks, i) {
            if !there(dev, b, &mut buf)? {
                continue;
            }
            read = true;
            let Ok(s) = SlotRef::parse(&buf, &label.volume_uuid, i) else {
                continue;
            };
            let (generation, id) = (s.generation(), s.commit_id());
            if all.iter().all(|o| o.1 != id) {
                let mut copy = try_boxed_zero_block()?;
                copy.copy_from_slice(&buf[..]);
                try_push(&mut all, (generation, id, copy))?;
            }
        }
        if !read {
            return Ok(Err(Note::SlotUnread(label.device_uuid)));
        }
    }
    all.sort_unstable_by_key(|s| core::cmp::Reverse((s.0, s.1)));
    if all.len() > 1 && all[0].0 == all[1].0 {
        return Ok(Err(Note::SlotsDiffer(label.device_uuid)));
    }
    Ok(Ok(all.into_iter().map(|s| s.2).collect()))
}

/// A slot, as far as the choice needs it.
fn commit_of(b: &[u8; BLOCK_SIZE], read_only: bool) -> Result<Commit> {
    let s = SlotRef::over(b)?;
    let wish = match read_only {
        true => Wish::ReadOnlyLocal,
        false => Wish::ReadWrite,
    };
    // (One without a good member record is as strange as one of a later version.)
    let known = matches!(
        but_no_mem(access(&s, &KNOWN, wish))?,
        Some(Access::ReadWrite | Access::ReadOnly(_))
    );
    let records = but_no_mem(Records::read(&s))?.unwrap_or_default();
    let data = records.get(RECORD_MEMBERS).filter(|_| known);
    let seats = data.and_then(|r| Members::parse(&r.data, s.generation()).ok());
    Ok(Commit {
        generation: s.generation(),
        id: s.commit_id(),
        parent: s.parent_id(),
        trees: s.effective_trees_id(),
        parent_trees: s.parent_trees_id(),
        unknown: seats.is_none(),
        seats: seats.map_or_else(Vec::new, |m| Seat::all(&m)),
    })
}

/// The device tree of `slot`. `dev` gives the device on a seat, if it may be read.
#[inline(never)]
fn read_tree<'d, D: BlockDevice + 'd>(
    slot: &[u8; BLOCK_SIZE],
    label: &Label,
    dev: &dyn Fn(&[u8; 16]) -> Option<&'d D>,
) -> core::result::Result<FullTree, TreeError> {
    let s = SlotRef::over(slot)?;
    let records = Records::read(&s)?;
    let group = label.block_group_blocks;
    let p = check_pool_slot(&s, &records, group)?;
    let vol = pool_volume(group);
    let mut out = FullTree::default();
    let mut buf = try_boxed_zero_block()?;
    let mut nodes = s.nodes()[5].min(1 << 20);
    let mut stack = alloc::vec![Expect::root(DEVICE_TREE, s.device_tree().0)];
    while let Some(e) = stack.pop() {
        // (`nodes`: also a damaged tree has an end.)
        nodes = nodes.checked_sub(1).ok_or(TreeError::Damaged)?;
        let c = p.system.iter().find(|c| c.contains(e.block));
        let c = c.ok_or(TreeError::Damaged)?;
        let mut node = None;
        let mut any = false;
        let mut later = false;
        for t in c.chunk.stripes() {
            let uuid = p.members.seat(t.device).map(|m| m.device_uuid());
            let Some(d) = uuid.and_then(|u| dev(&u)) else {
                continue;
            };
            any = true;
            if !there(d, t.first_block + (e.block - c.start), &mut buf)? {
                continue;
            }
            match Node::decode(&buf, &label.volume_uuid, &e) {
                Ok(n) => {
                    node = Some(n);
                    break;
                }
                Err(NxfsError::NoMem) => return Err(TreeError::NoMem),
                Err(e) => later |= e == NxfsError::NotSupported,
            }
        }
        let Some(node) = node else {
            return Err(if later {
                TreeError::Later
            } else if any {
                TreeError::Damaged
            } else {
                TreeError::Missing
            });
        };
        match &node.body {
            Body::Internal(items) => {
                for (i, (k, ptr)) in items.iter().enumerate() {
                    let high = items.get(i + 1).map(|x| x.0).or(node.high);
                    try_push(&mut stack, Expect::child(DEVICE_TREE, *ptr, *k, high))?;
                }
            }
            Body::Leaf(items) => {
                for (k, v) in items {
                    // (Of a later version: `check` counts what it does not know.)
                    out.take(&vol, k, v)?;
                }
            }
        }
    }
    check_whole(&s, &p, &out)?;
    Ok(out)
}

/// The rules for the items of a device tree together.
fn check_whole(
    s: &SlotRef<'_>,
    p: &PoolSlot<'_>,
    out: &FullTree,
) -> core::result::Result<(), TreeError> {
    check_tree(s, &p.members, out)?;
    // The way to the device tree is a part of it.
    let system = out.chunks.values().filter(|c| c.flags == CHUNK_SYSTEM);
    let mut same = system.count() == p.system.len();
    for c in &p.system {
        let item = ChunkItem::of(&Key::new(c.start, CHUNK, c.length), &c.chunk)?;
        same &= out.chunks.get(&c.start) == Some(&item);
    }
    if same {
        Ok(())
    } else {
        Err(TreeError::Damaged)
    }
}

/// Chunks do not overlap, and their stripes lie in the data regions of members, each in
/// a place of its own (POOLS 3).
fn check_tree(
    slot: &SlotRef<'_>,
    members: &Members<'_>,
    t: &FullTree,
) -> core::result::Result<(), TreeError> {
    let ranges = t.chunks.values().map(|c| ChunkRange {
        start: c.logical,
        length: c.len,
        holds: c.flags,
    });
    check_ranges_pool(slot, ranges)?;
    let mut places: Vec<(u16, u64, u64)> = Vec::new();
    let mut end = 0;
    for c in t.chunks.values() {
        if c.logical < end {
            return Err(TreeError::Damaged);
        }
        end = c.logical + c.len;
        for &(seat, at) in &c.stripes {
            places.push((seat, at, at + c.stripe_len()));
        }
    }
    if t.moves.len() > MOST_MOVES {
        return Err(TreeError::Damaged);
    }
    for mv in &t.moves {
        let c = t.chunks.get(&mv.chunk).ok_or(TreeError::Damaged)?;
        let on = |seat: u16| c.stripes.iter().any(|s| s.0 == seat);
        if !on(mv.from) || on(mv.to) || mv.cursor > c.logical + c.len {
            return Err(TreeError::Damaged);
        }
        places.push((mv.to, mv.to_phys, mv.to_phys + c.stripe_len()));
    }
    places.sort_unstable();
    let apart = |w: &[(u16, u64, u64)]| w[0].0 != w[1].0 || w[0].2 <= w[1].1;
    let inside = |&(seat, from, to): &(u16, u64, u64)| {
        let m = members.seat(seat);
        m.is_some_and(|m| from >= FIRST_DATA_BLOCK && to <= m.device_blocks() - TAIL_BLOCKS)
    };
    if places.iter().all(inside) && places.windows(2).all(apart) {
        Ok(())
    } else {
        Err(TreeError::Damaged)
    }
}

/// How many stripes a chunk can do without.
fn stripes_of(c: &ChunkItem) -> Stripes {
    Stripes {
        spare: match c.raidz() {
            Some((p, _)) => p as usize,
            None => c.stripes.len() - 1,
        },
        seats: c.stripes.iter().map(|s| s.0).collect(),
    }
}

impl<D> Pool<D> {
    /// What is wrong with the device tree of the mounted commit (POOLS 10).
    pub(super) fn check_items(
        &self,
        slot: &[u8; BLOCK_SIZE],
        items: &[(Key, Vec<u8>)],
        made: &[ChunkItem],
    ) -> Vec<String> {
        let mut bad = Vec::new();
        let vol = pool_volume(self.label.block_group_blocks);
        let mut tree = FullTree::default();
        for (k, v) in items {
            match tree.take(&vol, k, v) {
                Ok(true) => {}
                Ok(false) => bad.push(alloc::format!("unexpected item {k:?}")),
                Err(_) => bad.push(alloc::format!("bad item {k:?}")),
            }
        }
        let whole = || -> core::result::Result<(), TreeError> {
            let s = SlotRef::over(slot)?;
            let records = Records::read(&s)?;
            let p = check_pool_slot(&s, &records, self.label.block_group_blocks)?;
            check_whole(&s, &p, &tree)
        };
        if whole().is_err() {
            let what = "chunks, their stripes, the members and the system chunks do not fit";
            bad.push(what.into());
        }
        let raidz = tree.chunks.values().filter(|c| c.raidz().is_some());
        let said = || {
            let records = Records::read(&SlotRef::over(slot).ok()?).ok()?;
            let uses = feature_uses(&records.get(RECORD_FEATURES)?.data).ok()?;
            let f = |u: &&UseRef<'_>| (u.class(), u.bit()) == (0, RAIDZ_FEATURE.bit);
            uses.iter().find(f).map(|u| u.count())
        };
        let there = raidz.count() as u64;
        if there != said().unwrap_or(0) {
            bad.push("the use count of the feature raidz in the commit slot is wrong".into());
        }
        let is_set = || {
            let s = SlotRef::over(slot)?;
            Ok::<_, NxfsError>(FeatureSet(s.incompat()).has(RAIDZ_FEATURE.bit))
        };
        if there > 0 && is_set() == Ok(false) {
            bad.push("the feature raidz is in use, but not set in the commit slot".into());
        }
        let is_made = |c: &ChunkItem| made.iter().any(|m| m.logical == c.logical);
        let old = self.chunks.iter().filter(|(_, c)| !is_made(c));
        if !tree.chunks.iter().eq(old) || tree.moves != self.moves {
            bad.push("it is not what the pool was mounted with".into());
        }
        bad
    }
}

impl<D: BlockDevice> Pool<D> {
    /// Open a pool from its devices, in any order.
    #[inline(never)]
    pub fn open(devs: Vec<D>, options: &PoolOptions) -> core::result::Result<Self, PoolError> {
        let mut notes = Vec::new();
        let mut spare = Vec::new();
        let mut found: Vec<Found<D>> = Vec::new();
        // Volume and device of every label, also of a device that is not used.
        let mut seen: Vec<([u8; 16], [u8; 16])> = Vec::new();
        for (i, dev) in devs.into_iter().enumerate() {
            let label = match read_label(&dev)? {
                // The rest of an older volume.
                Some((l, place))
                    if !LABEL_BLOCKS.contains(&place) && another_volume(&dev, &l.volume_uuid)? =>
                {
                    None
                }
                l => l,
            };
            let Some((label, _)) = label else {
                notes.push(Note::NoLabel(i));
                spare.push((dev, [0; 16]));
                continue;
            };
            let uuid = label.device_uuid;
            if seen.iter().any(|o| o.0 != label.volume_uuid) {
                return Err(PoolError::OtherVolume);
            }
            if seen.iter().any(|o| o.1 == uuid) {
                return Err(PoolError::Twice(uuid));
            }
            try_push(&mut seen, (label.volume_uuid, uuid))?;
            let slots = if dev.total_blocks() < label.format_blocks {
                Err(Note::TooSmall(uuid))
            } else {
                read_slots(&dev, &label)?
            };
            match slots {
                Ok(slots) => found.push(Found { dev, label, slots }),
                Err(note) => {
                    notes.push(note);
                    spare.push((dev, uuid));
                }
            }
        }
        let single = |f: &Found<D>| {
            let newest = f.slots.first().map(|b| SlotRef::over(&b[..]));
            matches!(newest, Some(Ok(s)) if !FeatureSet(s.incompat()).has(POOL_FEATURE.bit))
        };
        if found.is_empty() && !seen.is_empty() {
            return Err(PoolError::Fs(NxfsError::Io).because(notes));
        }
        if found.is_empty() || found.iter().any(single) {
            return Err(PoolError::NotAPool);
        }
        let said = notes.clone();
        Self::choose(found, spare, notes, options).map_err(|e| e.because(said))
    }

    /// Steps 2 and 3.
    #[inline(never)]
    fn choose(
        found: Vec<Found<D>>,
        spare: Vec<(D, [u8; 16])>,
        notes: Vec<Note>,
        options: &PoolOptions,
    ) -> core::result::Result<Self, PoolError> {
        let mut devices = Vec::new();
        for f in &found {
            let commits = f.slots.iter().map(|b| commit_of(b, options.read_only));
            devices.push(Device {
                device: f.label.device_uuid,
                slots: commits.collect::<Result<_>>()?,
            });
        }
        let label = found[0].label;
        let mut no_mem = false;
        let mut read = |at: At, here: &[bool]| {
            let read = |any: bool| {
                let dev = |uuid: &[u8; 16]| {
                    let i = devices.iter().position(|d| d.device == *uuid)?;
                    (any || here[i]).then_some(&found[i].dev)
                };
                read_tree(&found[at.0].slots[at.1], &label, &dev)
            };
            // (Else from members that are behind: the pointers prove what they have.)
            let tree = match read(false) {
                Err(e @ (TreeError::Missing | TreeError::Damaged)) => match read(true) {
                    Err(TreeError::Missing | TreeError::Damaged) => Err(e),
                    r => r,
                },
                r => r,
            };
            match tree {
                Ok(t) => TreeRead::Read(Tree {
                    chunks: t.chunks.values().map(stripes_of).collect(),
                    gone: t.gone,
                }),
                Err(TreeError::Missing) => TreeRead::Missing,
                // (If it is the head, `take_tree` says which.)
                Err(TreeError::Damaged | TreeError::Later) => TreeRead::Damaged,
                Err(TreeError::NoMem) => {
                    no_mem = true;
                    TreeRead::Damaged
                }
            }
        };
        let all = Devices(&devices);
        let opening = all.choose(&mut read);
        let choice = opening.choice;
        // The newest commit, if its device tree could say what the others are.
        let treeless = match &choice {
            Choice::UsedInParts(parts) => parts.last(),
            Choice::NewerElsewhere(c) => Some(c),
            _ => None,
        };
        let treeless = treeless.filter(|c| {
            let named = |d: &Device| all.commit(c.at).seats.iter().any(|s| s.device == d.device);
            let open = |r: &Role| matches!(r, Role::Separate | Role::NewerElsewhere);
            let mut roles = devices.iter().zip(&c.roles);
            c.no_tree && c.readable && roles.any(|(d, r)| open(r) && !named(d))
        });
        let treeless = opening.undecided.last().copied().or(treeless.map(|c| c.at));
        let part = options.part;
        let taken = match (choice, part) {
            (Choice::Head(c), _) => Ok(c),
            (Choice::Unknown(i), _) => Err(PoolError::LaterVersion(devices[i].device)),
            (_, Some(uuid)) => {
                let i = devices.iter().position(|d| d.device == uuid);
                let c = i.and_then(|i| all.part_of(i, &mut read));
                c.ok_or(PoolError::NoSuchPart)
            }
            (choice, None) => Err(refusal(&all, choice, &found)),
        };
        // (What was judged without memory means nothing.)
        if no_mem {
            return Err(NxfsError::NoMem.into());
        }
        let head = taken.map_err(|e| match treeless {
            Some(at) => tree_damaged(&all, at, &found, e),
            None => e,
        })?;
        let mut older = all.older(head.at);
        older.reverse();
        let history = History {
            bytes: Vec::new(),
            older,
            devices: Vec::new(),
        };
        Self::take_up(found, devices, spare, notes, head, history, options)
    }

    /// The pool as the head says.
    #[inline(never)]
    fn take_up(
        found: Vec<Found<D>>,
        devices: Vec<Device>,
        spare: Vec<(D, [u8; 16])>,
        notes: Vec<Note>,
        head: Candidate,
        mut history: History,
        options: &PoolOptions,
    ) -> core::result::Result<Self, PoolError> {
        let mut slot = try_boxed_zero_block()?;
        slot.copy_from_slice(&found[head.at.0].slots[head.at.1][..]);
        let commit = devices[head.at.0].slots[head.at.1].clone();
        let mut pool = Pool {
            members: Vec::new(),
            spare,
            strangers: Vec::new(),
            notes,
            chunks: BTreeMap::new(),
            moves: Vec::new(),
            group: found[0].label.block_group_blocks.into(),
            label: found[0].label,
            record: Vec::new(),
            system: Vec::new(),
            opened: Opened {
                slot,
                damaged: None,
            },
            history: None,
            pending: BTreeMap::new(),
            pending_seq: 0,
            write_degraded: options.degraded,
            device_tree_only: false,
            use_leaving: false,
            unblocked: false,
            replaced: Vec::new(),
            given_back: Vec::new(),
            lost: Default::default(),
            leaves: 0,
            fence: false,
            avoid: None,
            slots_tried: 0,
            on_member_failed: None,
        };
        pool.take_records()?;
        let mut names = Vec::new();
        for (i, f) in found.into_iter().enumerate() {
            let newest = devices[i].newest().map_or(0, |c| c.id);
            history.bytes.push(f.slots);
            names.push(f.label.device_id);
            let uuid = f.label.device_uuid;
            let at = pool.members.iter().position(|m| m.uuid == uuid);
            let Some(m) = at.filter(|&m| pool.members[m].size == f.label.format_blocks) else {
                pool.not_a_member(f.dev, &f.label, newest, head.roles[i]);
                continue;
            };
            pool.members[m].dev = Some(f.dev);
            pool.take_role(m, newest, head.roles[i]);
        }
        // Who is not here, and whose rebuild cannot go on.
        for m in &mut pool.members {
            pool.fence |= m.current && !m.is_online();
        }
        let leaves = pool.members.iter().any(|m| m.current && !m.is_online());
        for m in &mut pool.members {
            if m.cursor != 0 && (leaves || m.state != MemberState::Rebuilding) {
                m.cursor = 0;
                pool.fence = true;
                if m.state == MemberState::Rebuilding {
                    m.state = MemberState::Behind;
                }
            }
        }
        history.devices = devices;
        pool.history = Some(Box::new(history));
        match pool.take_tree() {
            // Its device tree cannot be read, not even on members that are behind: the
            // newest one before it that can.
            Err(NxfsError::Corrupted | NxfsError::Io) if head.no_tree => {
                pool.opened.damaged = Some(commit.generation);
                if !pool.go_back()? {
                    return Err(NxfsError::Corrupted.into());
                }
            }
            r => r?,
        }
        Ok(pool)
    }

    /// Members as records 16 and 17 of the opened slot have them, still without
    /// devices.
    fn take_records(&mut self) -> Result<()> {
        let s = SlotRef::over(&self.opened.slot[..])?;
        let records = Records::read(&s)?;
        let data = |tag| {
            let r = records.get(tag).ok_or(NxfsError::Corrupted)?;
            Ok::<_, NxfsError>(r.data.clone())
        };
        self.record = data(RECORD_MEMBERS)?;
        self.system = data(RECORD_SYSTEM_CHUNKS)?;
        let members = Members::parse(&self.record, s.generation())?;
        let seats = Seat::all(&members);
        self.members.clear();
        for (r, seat) in members.iter().zip(seats) {
            let mut m = Member::new(None, seat.number, seat.device, r.device_blocks());
            m.current = seat.current;
            m.joining = seat.current && seat.known.cursor_slot != 0;
            m.removing = r.flags() & MEMBER_REMOVING != 0;
            m.base_gen = r.base_gen();
            m.known = seat.known;
            m.cursor = r.cursor();
            self.members.push(m);
        }
        Ok(())
    }

    /// What the device of member `m` is under the head.
    fn take_role(&mut self, m: usize, newest: u64, role: Role) {
        let mem = &mut self.members[m];
        mem.newest = newest;
        mem.state = MemberState::Behind;
        match role {
            Role::Current => mem.state = MemberState::Online,
            // `current` in the record: it gets no base, and is given up.
            _ if mem.current => {
                mem.unknown = true;
                self.notes.push(Note::Damaged(mem.uuid));
            }
            Role::Behind { now: false } => {
                let same = newest != 0 && newest == mem.known.cursor_slot;
                if same && mem.cursor != 0 {
                    mem.state = MemberState::Rebuilding;
                }
            }
            Role::Behind { now: true } => {
                mem.known.given_up = newest;
                self.fence = true;
            }
            // `-o part`: what it has is given up.
            _ => {
                mem.base_gen = 0;
                mem.known = Known {
                    given_up: newest,
                    ..Known::default()
                };
                self.fence = true;
            }
        }
    }

    /// A device that the head does not name.
    fn not_a_member(&mut self, dev: D, label: &Label, newest: u64, role: Role) {
        let uuid = label.device_uuid;
        if newest != 0 && role != (Role::Outside { now: false }) {
            self.strangers.push(Stranger {
                uuid,
                number: label.device_id,
                given_up: newest,
            });
        }
        self.notes.push(Note::NotUsed(uuid));
        self.spare.push((dev, uuid));
    }

    /// Read the device tree of the opened slot with the current members.
    fn take_tree(&mut self) -> Result<()> {
        // (Its nodes are proved by their CRCs, wherever they are.)
        let dev = |uuid: &[u8; 16]| {
            let m = self.members.iter().find(|m| m.uuid == *uuid)?;
            m.dev.as_ref()
        };
        let t = read_tree(&self.opened.slot, &self.label, &dev).map_err(|e| match e {
            TreeError::NoMem => NxfsError::NoMem,
            TreeError::Damaged => NxfsError::Corrupted,
            TreeError::Later => NxfsError::NotSupported,
            TreeError::Missing => NxfsError::Io,
        })?;
        self.chunks = t.chunks;
        self.moves = t.moves;
        if !self.all_readable(&|m| m.is_online()) {
            return Err(NxfsError::Io);
        }
        Ok(())
    }

    /// Step 4: the commit before, with its own members and chunks. It is only shown.
    pub(super) fn go_back(&mut self) -> Result<bool> {
        let Some(mut h) = self.history.take() else {
            return Ok(false);
        };
        let now = SlotRef::over(&self.opened.slot[..])?.generation();
        let mut found = false;
        while let Some(at) = h.older.pop() {
            self.opened.slot.copy_from_slice(&h.bytes[at.0][at.1][..]);
            // All devices are free again.
            for m in &mut self.members {
                self.spare.extend(m.dev.take().map(|d| (d, m.uuid)));
            }
            match self.take_older(&h.devices) {
                Ok(()) => {
                    found = true;
                    break;
                }
                Err(NxfsError::NoMem) => return Err(NxfsError::NoMem),
                Err(_) => {}
            }
        }
        self.opened.damaged = Some(self.opened.damaged.unwrap_or(now));
        self.history = Some(h);
        Ok(found)
    }

    fn take_older(&mut self, devices: &[Device]) -> Result<()> {
        self.take_records()?;
        for m in &mut self.members {
            let here = devices.iter().any(|d| d.device == m.uuid);
            if let Some(i) = self.spare.iter().position(|s| s.1 == m.uuid && here) {
                m.dev = Some(self.spare.swap_remove(i).0);
                m.state = if m.current {
                    MemberState::Online
                } else {
                    MemberState::Behind
                };
            }
        }
        self.take_tree()
    }
}

/// The refusal `e`, if nothing is known about the devices that the commit `at` does not
/// name.
fn tree_damaged<D>(all: &Devices<'_>, at: At, found: &[Found<D>], e: PoolError) -> PoolError {
    let commit = all.commit(at);
    let here = all.0.iter().map(|d| d.device);
    let (devices, strangers) = here.partition(|d| commit.seats.iter().any(|s| s.device == *d));
    let slot = SlotRef::over(&found[at.0].slots[at.1][..]);
    PoolError::TreeDamaged {
        newest: Part {
            generation: commit.generation,
            time: slot.map_or(0, |s| s.commit_seconds() as u64),
            devices,
            missing: Vec::new(),
            others: Vec::new(),
        },
        strangers,
        otherwise: Box::new(e),
    }
}

/// What the user has to be told.
fn refusal<D>(all: &Devices<'_>, choice: Choice, found: &[Found<D>]) -> PoolError {
    let part = |c: &Candidate, mine: &dyn Fn(Role) -> bool| {
        let commit = all.commit(c.at);
        let here = |uuid: &[u8; 16]| all.0.iter().any(|d| d.device == *uuid);
        let mut missing: Vec<_> = commit.seats.iter().filter(|s| s.current).collect();
        missing.retain(|s| !here(&s.device));
        let slot = SlotRef::over(&found[c.at.0].slots[c.at.1][..]);
        let devices = all.0.iter().zip(&c.roles).filter(|(_, r)| mine(**r));
        Part {
            generation: commit.generation,
            time: slot.map_or(0, |s| s.commit_seconds() as u64),
            devices: devices.map(|(d, _)| d.device).collect(),
            missing: missing.iter().map(|s| s.device).collect(),
            others: Vec::new(),
        }
    };
    let explained = |r: Role| {
        !matches!(
            r,
            Role::Separate | Role::NewerElsewhere | Role::Outside { .. }
        )
    };
    match choice {
        Choice::NewerElsewhere(c) => {
            // The devices that are here know who has it.
            let mut p = part(&c, &|r| r == Role::Current);
            for (d, _) in all
                .0
                .iter()
                .zip(&c.roles)
                .filter(|(_, r)| **r == Role::NewerElsewhere)
            {
                p.others.push(d.device);
                for s in d.newest().into_iter().flat_map(|x| &x.seats) {
                    let here = all.0.iter().any(|o| o.device == s.device);
                    if s.current && !here && !p.missing.contains(&s.device) {
                        p.missing.push(s.device);
                    }
                }
            }
            PoolError::NewerElsewhere(p)
        }
        Choice::MembersMissing(c) => PoolError::MembersMissing(part(&c, &explained)),
        Choice::UsedInParts(parts) => {
            let parts = parts.iter().map(|c| {
                // (Which can be named: `Devices::part_of`.)
                let whole = |r: Role| c.readable && r == Role::Current;
                let others = part(c, &|r| explained(r) && !whole(r)).devices;
                Part {
                    others,
                    ..part(c, &whole)
                }
            });
            PoolError::UsedInParts(parts.collect())
        }
        Choice::Head(_) | Choice::Unknown(_) | Choice::NothingReadable => {
            PoolError::Fs(NxfsError::Corrupted)
        }
    }
}
