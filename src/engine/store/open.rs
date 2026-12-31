// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Opening a volume: finding its label and the commit that counts (FORMAT 2
//! and 3.3).

use super::*;
use crate::format::FormatError;
use crate::format::feature::{Access, KNOWN, Used, Wish, access, used_features};
use crate::format::label::{LABEL_BLOCKS, LabelRef, last_label_block};
use crate::format::registry::{LZ4_FEATURE, POOL_FEATURE, RAIDZ_FEATURE};
use crate::format::slot::SlotRef;

/// A good slot, and where it is.
#[derive(Clone, Copy, Debug)]
struct Found {
    generation: u64,
    id: u64,
    total: u64,
    block: u64,
}

/// What the rings have.
#[derive(Debug, Default)]
struct Rings {
    /// The newest first. Of two equal copies both are here.
    slots: Vec<Found>,
    /// Neither copy of this generation can be read: a finished commit may be there.
    unread: Option<u64>,
    /// Ring A had no good slot, so a newer commit may be lost. And whether all of
    /// it can be read.
    without_a: Option<bool>,
}

/// `Err` only without memory.
fn there<D: BlockDevice>(dev: &D, block: u64, buf: &mut [u8; BLOCK]) -> Result<bool> {
    Ok(but_no_mem_dev(dev.read_block(block, buf))?.is_some())
}

/// The label of the volume on `dev`, and where it was found.
#[inline(never)]
fn find_label<D: BlockDevice>(dev: &D) -> Result<(Label, u64)> {
    let mut buf = try_boxed_zero_block()?;
    let last = last_label_block(dev.total_blocks());
    for place in LABEL_BLOCKS.into_iter().chain(last) {
        if !there(dev, place, &mut buf)? {
            continue;
        }
        match LabelRef::parse(&buf, place) {
            Ok(l) => return Ok((Label::of(&l), place)),
            // This one is right and too new: no other copy says anything else.
            Err(e @ FormatError::Unsupported { .. }) => return Err(e.into()),
            Err(FormatError::Damaged(_)) => {}
        }
    }
    Err(NxfsError::Corrupted)
}

/// One ring, whose first slot is in block `from`. `end`: the size that its slots
/// must name (ring B).
fn read_ring<D: BlockDevice>(
    dev: &D,
    uuid: &[u8; 16],
    from: u64,
    end: Option<u64>,
    slots: &mut Vec<Found>,
    unread: &mut [bool; RING_SLOTS as usize],
) -> Result<()> {
    let mut buf = try_boxed_zero_block()?;
    for (i, unread) in (0..).zip(unread) {
        let block = from + i;
        if !there(dev, block, &mut buf)? {
            *unread = true;
        } else if let Ok(s) = SlotRef::parse(&buf, uuid, i)
            && end.is_none_or(|end| s.total_blocks() == end)
        {
            let found = Found {
                generation: s.generation(),
                id: s.commit_id(),
                total: s.total_blocks(),
                block,
            };
            try_push(slots, found)?;
        }
    }
    Ok(())
}

/// Every good slot, by FORMAT 3.3, step 1.
#[inline(never)]
fn read_rings<D: BlockDevice>(dev: &D, label: &Label) -> Result<Rings> {
    let device = dev.total_blocks();
    let uuid = &label.volume_uuid;
    let mut r = Rings::default();
    let mut in_a = [false; RING_SLOTS as usize];
    read_ring(dev, uuid, RING_A, None, &mut r.slots, &mut in_a)?;
    r.without_a = r
        .slots
        .is_empty()
        .then(|| in_a == [false; RING_SLOTS as usize]);
    let mut ends = Vec::new();
    if r.without_a.is_some() {
        try_push(&mut ends, label.format_blocks)?;
        try_push(&mut ends, device)?;
    } else {
        for s in &r.slots {
            try_push(&mut ends, s.total)?;
        }
    }
    sort::sort(&mut ends);
    ends.dedup();
    // (An end that this device does not have: the slot is refused later.)
    ends.retain(|end| (MIN_TOTAL_BLOCKS..=device).contains(end));
    let mut in_b = Vec::new();
    for end in ends {
        let mut unread = [false; RING_SLOTS as usize];
        let from = slot_blocks(end, 0)[1];
        read_ring(dev, uuid, from, Some(end), &mut r.slots, &mut unread)?;
        try_push(&mut in_b, (end, unread))?;
    }
    sort::sort_by_key(&mut r.slots, |s| core::cmp::Reverse((s.generation, s.id)));
    // Where the next commits would stand (step 4). An older slot in one of the
    // rings, or a place that was never used, shows that no newer commit was
    // finished there, and then none after it either.
    let (newest, end) = r.slots.first().map_or((0, 0), |s| (s.generation, s.total));
    // (Only at its own end: an older one is not used any more.)
    let in_b = in_b.iter().find(|b| b.0 == end).map(|b| b.1);
    let in_b = in_b.unwrap_or([true; RING_SLOTS as usize]);
    for next in newest + 1..newest + RING_SLOTS {
        let i = next % RING_SLOTS;
        if in_a[i as usize] && in_b[i as usize] {
            r.unread = Some(next);
            break;
        }
        if next <= RING_SLOTS || r.slots.iter().any(|s| s.generation % RING_SLOTS == i) {
            break;
        }
    }
    Ok(r)
}

/// Whether ring A has a good slot of another volume: then a label at the end of
/// the device is the rest of an older one.
pub(crate) fn another_volume<D: BlockDevice>(dev: &D, uuid: &[u8; 16]) -> Result<bool> {
    let mut buf = try_boxed_zero_block()?;
    for i in 0..RING_SLOTS {
        if there(dev, RING_A + i, &mut buf)? && is_foreign_slot(&buf, uuid) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The `device_uuid` in the first good label of `dev`.
pub(crate) fn label_uuid<D: BlockDevice>(dev: &D) -> Option<[u8; 16]> {
    find_label(dev).ok().map(|(l, _)| l.device_uuid)
}

/// Whether the newest slot on `dev` is one of a pool.
pub(crate) fn is_pool_member<D: BlockDevice>(dev: &D) -> bool {
    let newest = |dev: &D| -> Result<bool> {
        let (label, _) = find_label(dev)?;
        let rings = read_rings(dev, &label)?;
        let first = rings.slots.first().ok_or(NxfsError::Corrupted)?;
        let mut buf = try_boxed_zero_block()?;
        dev.read_block(first.block, &mut buf)
            .map_err(device_error)?;
        Ok(FeatureSet(SlotRef::over(&buf[..])?.incompat()).has(POOL_FEATURE.bit))
    };
    newest(dev) == Ok(true)
}

/// What a device needs of whoever wants to open it (COMPATIBILITY 3, "Before
/// mounting"): the features of its newest commit, and what this version may do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Needs {
    pub generation: u64,
    pub features: Vec<Used>,
    pub access: Access,
}

/// Reads the label and the slots of `dev` only, so it works with features that
/// this version does not know. For a member of a pool it says what this member has.
#[inline(never)]
pub fn required_features<D: BlockDevice>(dev: &D) -> Result<Needs> {
    let (label, _) = find_label(dev)?;
    let rings = read_rings(dev, &label)?;
    let newest = rings.slots.first().ok_or(NxfsError::Corrupted)?;
    let mut buf = try_boxed_zero_block()?;
    dev.read_block(newest.block, &mut buf)
        .map_err(device_error)?;
    let slot = SlotRef::over(&buf[..])?;
    Ok(Needs {
        generation: newest.generation,
        features: used_features(&slot, &KNOWN)?,
        access: access(&slot, &KNOWN, Wish::ReadWrite)?,
    })
}

impl<D: BlockDevice> Store<D> {
    #[inline(never)]
    pub fn mount(dev: D, read_only: bool) -> Result<Self> {
        Self::mount_with(dev, read_only, CACHE_LIMIT)
    }

    /// `mount` with the node-cache cap in force from the first node read
    /// (slot validation included).
    #[inline(never)]
    pub fn mount_with(dev: D, read_only: bool, cache_limit: usize) -> Result<Self> {
        Self::mount_with_caps(dev, read_only, cache_limit, usize::MAX)
    }

    /// Mount with both node-cache caps in force from the first node read:
    /// `cache_limit` nodes and `cache_bytes` heap bytes (`usize::MAX`: no
    /// byte limit).
    #[inline(never)]
    pub fn mount_with_caps(
        dev: D,
        read_only: bool,
        cache_limit: usize,
        cache_bytes: usize,
    ) -> Result<Self> {
        Self::mount_boxed_with_caps(dev, read_only, cache_limit, cache_bytes).map(|s| *s)
    }

    /// Mount directly into a heap-allocated `Store` so `Volume::mount_with`
    /// never keeps a `Store<D>` temporary on the stack.
    #[inline(always)]
    pub(crate) fn mount_boxed_with_caps(
        dev: D,
        read_only: bool,
        cache_limit: usize,
        cache_bytes: usize,
    ) -> Result<Box<Self>> {
        Self::mount_boxed_with_lz4(dev, read_only, cache_limit, cache_bytes, false)
    }

    /// As `mount_boxed_with_caps`; when `require_lz4` is true, refuses a volume
    /// without the `lz4` feature before `begin_session` writes anything.
    #[inline(never)]
    pub(crate) fn mount_boxed_with_lz4(
        dev: D,
        read_only: bool,
        cache_limit: usize,
        cache_bytes: usize,
        require_lz4: bool,
    ) -> Result<Box<Self>> {
        if dev.total_blocks() < MIN_TOTAL_BLOCKS {
            return Err(NxfsError::Invalid);
        }
        if let Some(p) = dev.pool() {
            let label = p.label();
            let nc = NodeCache::try_new(cache_limit, cache_bytes)?;
            let mut s = Self::try_alloc_store(dev, label, nc)?;
            s.read_only = read_only;
            s.asked_read_only = read_only;
            s.select_pool_slot()?;
            if require_lz4 && !s.committed.incompat.has(LZ4_FEATURE.bit) {
                return Err(NxfsError::NotSupported);
            }
            return s.begin_session();
        }
        let (label, place) = find_label(&dev)?;
        if !LABEL_BLOCKS.contains(&place) && another_volume(&dev, &label.volume_uuid)? {
            return Err(NxfsError::Corrupted);
        }
        let rings = read_rings(&dev, &label)?;
        let nc = NodeCache::try_new(cache_limit, cache_bytes)?;
        let mut s = Self::try_alloc_store(dev, label, nc)?;
        s.read_only = read_only;
        s.asked_read_only = read_only;
        s.select_slot(&rings)?;
        if require_lz4 && !s.committed.incompat.has(LZ4_FEATURE.bit) {
            return Err(NxfsError::NotSupported);
        }
        s.begin_session()
    }

    fn begin_session(mut self: Box<Self>) -> Result<Box<Self>> {
        if !self.read_only && but_no_mem(self.load_groups())?.is_none() {
            self.force_read_only(WhyReadOnly::GroupsUnread);
        }
        if !self.read_only {
            self.session_mount_count = self.committed.mount_count.saturating_add(1);
            // (`Volume` says the time.)
            self.start_session((0, 0), &[]);
            self.start_writing()?;
        }
        Ok(self)
    }

    /// A pool without a place for new metadata can only be read (POOLS 5.2).
    pub(super) fn enough_members(&mut self) {
        if (self.dev.pool()).is_some_and(|p| !p.metadata_writable(true)) {
            self.force_read_only(WhyReadOnly::MembersMissing);
        }
    }

    /// Take the slot that the pool was opened with, or the newest one before it whose
    /// trees can be read (POOLS 5, step 4).
    #[inline(never)]
    fn select_pool_slot(&mut self) -> Result<()> {
        let mut newest = true;
        loop {
            let p = self.dev.pool().ok_or(NxfsError::Invalid)?;
            self.slot_bytes.copy_from_slice(p.opened_slot());
            let (damaged, chunks, blocked) = (p.damaged_head(), p.chunk_list(), p.blocked());
            if self.take_slot_bytes(newest && damaged.is_none())? {
                if let Some(g) = damaged {
                    self.fallback_from = Some(g);
                    self.force_read_only(WhyReadOnly::NewestDamaged(g));
                }
                self.was_clean = self.committed.flags & SLOT_CLEAN != 0;
                self.set_zones(&chunks, &blocked)?;
                self.enough_members();
                return Ok(());
            }
            newest = false;
            let p = self.dev.pool_mut().ok_or(NxfsError::Invalid)?;
            if !p.older_slot()? {
                return Err(NxfsError::Corrupted);
            }
        }
    }

    /// A `Store` directly on the heap, before its commit is chosen.
    #[inline(never)]
    pub(super) fn try_alloc_store(dev: D, label: Label, nc: NodeCache) -> Result<Box<Self>> {
        let label = try_box(label)?;
        let slot_bytes = try_boxed_zero_block()?;
        try_box(Store {
            dev,
            label,
            committed: CommitSlot::default(),
            slot_bytes,
            commit_id: 0,
            session_id: 0,
            bad_slot_places: Vec::new(),
            later: false,
            read_only: false,
            asked_read_only: false,
            why_read_only: None,
            first_ring_lost: None,
            needs_remount: false,
            starting: false,
            session_mount_count: 0,
            was_clean: false,
            nc: Cell::new(nc),
            txn: None,
            locality_full: [false; 2],
            #[cfg(test)]
            locality_fallbacks: [0; 2],
            locality: false,
            metadata_locality: false,
            meta_cursor: FIRST_DATA_BLOCK,
            data_cursor: FIRST_DATA_BLOCK,
            max_level: 0,
            selected: FIRST_SUBVOL,
            in_new_tree: None,
            name_key: (0, [0; 16]),
            seen_through: BTreeMap::new(),
            right_roots: BTreeMap::new(),
            unknown_is_damage: false,
            stand_ins: BTreeMap::new(),
            zones: Zones::default(),
            deferred: VecDeque::new(),
            undiscarded: RangeSet::default(),
            discards: Discards::default(),
            commit_blocks: None,
            deferred_all: RangeSet::default(),
            full: Default::default(),
            groups: None,
            group_clock: 0,
            bitmap_bytes: usize::MAX,
            bitmap_places: BTreeMap::new(),
            held_before_rebuild: None,
            old_ends: Vec::new(),
            growth: None,
            fallback_from: None,
            memory_watch: None,
            kind_used: [0; 5],
            volume_nodes: None,
            join_old: true,
            class: Class::Adding,
            pool_chunks: Vec::new(),
            pool_blocked: RangeSet::default(),
            crypt_keys: None,
            check_pin: None,
            next_pin_id: 0,
            last_pin_abort: None,
        })
    }

    /// Take the newest slot whose features are known and whose trees can be read
    /// (FORMAT 3.3, steps 2 to 5).
    #[inline(never)]
    fn select_slot(&mut self, rings: &Rings) -> Result<()> {
        let s = self;
        let newest = rings.slots.first().ok_or(NxfsError::Corrupted)?;
        for f in &rings.slots {
            if s.take_slot(f, f.generation == newest.generation)? {
                let differ = rings
                    .slots
                    .iter()
                    .any(|o| o.generation == newest.generation && o.id != newest.id);
                // A newer slot whose trees are not good is damage, not a power
                // cut: read-only, and `check` says so.
                let damaged = f.generation != newest.generation;
                s.fallback_from = rings.unread.or(damaged.then_some(newest.generation));
                let why = match (rings.unread, rings.without_a) {
                    (Some(g), _) => Some(WhyReadOnly::NewestUnread(g)),
                    _ if damaged => Some(WhyReadOnly::NewestDamaged(newest.generation)),
                    _ if differ => Some(WhyReadOnly::SlotsDiffer(newest.generation)),
                    (_, Some(read)) => Some(WhyReadOnly::FirstRingLost { read }),
                    _ => None,
                };
                // (A later version stays the reason: whatever else is wrong, this
                // version may not write. `check` finds the rest by itself.)
                if let Some(why) = why {
                    if let WhyReadOnly::FirstRingLost { read } = why {
                        s.first_ring_lost = Some(read);
                    }
                    s.force_read_only(why);
                }
                s.was_clean = s.committed.flags & SLOT_CLEAN != 0;
                // Single device: all space is mixed (a pool's set_zones refines it).
                s.kind_used = [s.committed.total_used_blocks, 0, 0, 0, 0];
                return Ok(());
            }
        }
        Err(NxfsError::Corrupted)
    }

    /// Read the slot `f` and make it the commit that counts, if it is good.
    #[inline(never)]
    fn take_slot(&mut self, f: &Found, newest: bool) -> Result<bool> {
        if !there(&self.dev, f.block, &mut self.slot_bytes)? {
            return Ok(false);
        }
        let uuid = self.label.volume_uuid;
        // (The same one as before. After a flush that failed, a cache can forget what never
        // got to the device; then the place shows the commit from 16 before.)
        match SlotRef::parse(&self.slot_bytes, &uuid, f.generation % RING_SLOTS) {
            Ok(s) if s.generation() == f.generation && s.commit_id() == f.id => {}
            _ => return Ok(false),
        }
        self.take_slot_bytes(newest)
    }

    /// The same for a good slot that stands in `slot_bytes`.
    fn take_slot_bytes(&mut self, newest: bool) -> Result<bool> {
        let slot = SlotRef::over(&self.slot_bytes[..])?;
        // Its features, before anything else in it is believed. The newest slot
        // counts whatever it has; an older one with something unknown does not.
        let wish = if self.read_only {
            Wish::ReadOnlyLocal
        } else {
            Wish::ReadWrite
        };
        let unknown = match access(&slot, &KNOWN, wish) {
            Ok(Access::ReadWrite) => Vec::new(),
            Ok(Access::ReadOnly(unknown)) => unknown,
            Ok(Access::Refused(_)) if newest => return Err(NxfsError::NotSupported),
            Err(NxfsError::NoMem) => return Err(NxfsError::NoMem),
            Ok(Access::Refused(_)) | Err(_) => return Ok(false),
        };
        let incompat = FeatureSet(slot.incompat());
        // (One member alone is no volume. A pool has checked its slot itself.)
        let pool = self.dev.pool().is_some();
        if incompat.has(POOL_FEATURE.bit) != pool || incompat.has(RAIDZ_FEATURE.bit) && !pool {
            return Err(NxfsError::NotSupported);
        }
        if !pool && slot.check_ranges_single(self.dev.total_blocks()).is_err() {
            return Ok(false);
        }
        let old_ends = super::enlarge::old_ends(&slot)?;
        self.later = !unknown.is_empty();
        self.committed = CommitSlot::of(&slot);
        self.commit_id = slot.commit_id();
        self.cache_clear();
        match self.validate_roots() {
            Ok(()) => {}
            Err(NxfsError::NoMem) => return Err(NxfsError::NoMem),
            // A later version is no damage (`COMPATIBILITY.md` 5).
            Err(NxfsError::NotSupported) if newest => return Err(NxfsError::NotSupported),
            Err(_) => return Ok(false),
        }
        if self.later {
            self.force_read_only(WhyReadOnly::LaterVersion(unknown));
        }
        if old_ends.is_none() {
            self.force_read_only(WhyReadOnly::OldSizesDamaged);
        }
        self.old_ends = old_ends.unwrap_or_default();
        Ok(true)
    }
}
