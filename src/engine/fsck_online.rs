// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Resumable read-only online metadata check of a pinned committed generation (`G0`).
//!
//! Covers the structural, space, bitmap, tree-structure, metadata-ownership,
//! and locked-header checks of [`super::fsck::check_with`] without forcing a
//! commit or holding an exclusive lock while walking trees.
//! Namespace and file-data checks are out of scope here.

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use super::fallible::{but_no_mem, no_mem, no_mem_count, try_push, try_vec_with_capacity};
use super::format::*;
use super::fsck::{
    CheckOptions, CryptRootCheck, DamagedNode, Fills, MAX_DAMAGED_NODES, Report, SeenCounts,
    SubvolMeta, Window, check_crypt_root_item, check_labels, check_old_ends, check_slots_readable,
    check_uses, child_pointers, finish_crypt_root_checks, most_free_runs, too_many_free_runs,
    unjoined, what_it_is,
};
use super::fsck_windows::{LEAVES_ONLINE, WindowPlan};
use super::node::{Body, Expect, HeldNode};
use super::sort;
use super::store::{
    BackRef, BlockBits, EXT_LZ4, EXT_META, ExtentItem, KIND_DATA, KIND_META, KIND_MIXED, KIND_SYS,
    PinnedNodeVisit, RangeSet, Store, is_new_tree_id, new_tree_id, new_tree_key, new_tree_owner,
    tag_tree_id,
};
use crate::error::{NxfsError, Result};
use crate::format::END_SUBVOL;
use crate::format::FormatError;
use crate::format::items::check_item;
use crate::format::items::extent::ExtentRef;
use crate::format::items::subvol::SubvolRef;
use crate::format::node::Tree;
use crate::format::registry::{ENCRYPTION_FEATURE, SALVAGE};
use crate::storage::BlockDevice;

/// Cursor holding the state of one in-progress online metadata check.
pub struct OnlineCheckCursor {
    pin_id: u64,
    generation: u64,
    opts: CheckOptions,
    report: Report,
    done: bool,
    /// `check_newest` findings snapshotted at `begin` while `G0 == committed`.
    newest_bad: Vec<String>,
    newest_notes: Vec<String>,
    phase: Phase,
}

impl OnlineCheckCursor {
    /// The committed generation (`G0`) being checked.
    pub fn generation(&self) -> u64 {
        self.generation
    }
}

enum Phase {
    Init,
    Plan(Box<CheckCtx>, WindowPlan),
    Running(Box<CheckCtx>),
    Finish(Box<CheckCtx>),
    Done,
}

struct CheckCtx {
    slot: CommitSlot,
    ids: Vec<u64>,
    root_subvols: BTreeMap<u64, SubvolMeta>,
    unlocked_encrypted: BTreeSet<u64>,
    locked_encrypted: BTreeSet<u64>,
    groups: Vec<(Key, Vec<u8>)>,
    spaces: Vec<(u64, u64)>,
    bitmaps: Vec<(u64, u64)>,
    space_end: u64,
    group_blocks: u64,
    data_end: u64,
    wins: Vec<Window>,
    used: u64,
    cur: u64,
    seen_counts: SeenCounts,
    ws: WindowState,
}

/// The extent items of a window that are still to be read.
#[derive(Clone, Copy)]
enum Items {
    First,
    From(Key),
    None,
}

struct WindowState {
    wi: usize,
    meta: BTreeMap<u64, (u64, u8)>,
    parents: BTreeMap<u64, u64>,
    pointers: BTreeMap<u64, (u64, u32)>,
    own: Vec<(u64, u64)>,
    seen: BlockBits,
    nodes: u64,
    tree_idx: usize,
    walk: Option<TreeWalkState>,
    items: Items,
    extents: Vec<(u64, u64, ExtentItem)>,
    /// Items of a later version.
    later: Vec<(u64, u64)>,
    closing: Option<Box<Closing>>,
}

/// The end of a window: all that was read is compared, in steps, as each of them keeps
/// a lock.
struct Closing {
    extents: Vec<(u64, u64, ExtentItem)>,
    own: Vec<(u64, u64)>,
    /// Blocks in use, whoever uses them.
    held: Vec<(u64, u64)>,
    free: Vec<(u64, u64)>,
    most_free: usize,
    /// The next block group, and the next extent, to be looked at.
    group: usize,
    extent: usize,
    space_done: bool,
    meta_ext: BTreeSet<u64>,
}

/// Extent items that one step reads: they are only copied and compared.
const ITEMS_PER_STEP: usize = 2048;

/// Extents that one step compares with nodes in memory.
const EXTENTS_PER_STEP: usize = 16384;

impl WindowState {
    fn new(wi: usize) -> Self {
        Self {
            wi,
            meta: BTreeMap::new(),
            parents: BTreeMap::new(),
            pointers: BTreeMap::new(),
            own: Vec::new(),
            seen: BlockBits::default(),
            nodes: 0,
            tree_idx: 0,
            walk: None,
            items: Items::First,
            extents: Vec::new(),
            later: Vec::new(),
            closing: None,
        }
    }
}

struct TreeWalkState {
    tree: u64,
    in_tag_tree: bool,
    deleted: bool,
    stack: Vec<(Expect, Option<crate::format::items::subvol::Cursor>)>,
    steps: u64,
    before_nodes: u64,
    whole: bool,
    bad_share: bool,
    unknown: bool,
    fills: Option<Fills>,
    wrong_fills: Vec<(u64, u16, u16)>,
    apart: Vec<(u64, u64, usize)>,
}

/// Begin an online metadata check by pinning `G0 = s.committed` and running
/// the fixed checks that must observe `G0` directly (labels, slots, old ends,
/// pool `DEVICE_TREE`, and `check_newest` facts).
#[inline(never)]
pub fn begin_online_check<D: BlockDevice>(
    s: &mut Store<D>,
    opts: &CheckOptions,
) -> Result<OnlineCheckCursor> {
    let before = no_mem_count();
    let pin_id = s.pin_check()?;
    let later = match s.pinned_later(pin_id) {
        Ok(v) => v,
        Err(e) => {
            s.unpin_check(pin_id);
            return Err(e);
        }
    };
    let is_pool = match s.pinned_is_pool(pin_id) {
        Ok(v) => v,
        Err(e) => {
            s.unpin_check(pin_id);
            return Err(e);
        }
    };
    let generation = s.generation();
    let mut r = Report::default();
    r.explained = later;
    let mut newest_bad = Vec::new();
    let mut newest_notes = Vec::new();

    check_labels(s, &mut r)?;
    check_slots_readable(s, &mut r)?;
    check_old_ends(s, &mut r);
    r.older_slots = s.older_slot_generations();
    r.fallback_from = s.fallback_from();

    if let Some(g) = r.fallback_from {
        newest_bad.push(format!(
            "newest commit (generation {g}): its slot cannot be read, or it has damaged trees; the findings are of commit {generation}"
        ));
    }
    if let Some(why) = s.first_ring_lost() {
        newest_bad.push(format!("{why}"));
    }
    if let Some(why @ super::store::WhyReadOnly::LaterVersion(_)) = s.why_read_only() {
        newest_notes.push(format!(
            "{why}: this check does not know everything on the volume"
        ));
    }
    let newest = r.fallback_from.unwrap_or(generation);
    if s.slot_copies_differ(newest) {
        newest_bad.push(format!(
            "commit slot of generation {newest}: its two copies are valid but differ"
        ));
    }
    if is_pool {
        check_device_tree_pinned(s, pin_id, &mut r);
    }

    let mut done = false;
    if no_mem_count() != before {
        r.not_complete();
        done = true;
    }

    Ok(OnlineCheckCursor {
        pin_id,
        generation,
        opts: *opts,
        report: r,
        done,
        newest_bad,
        newest_notes,
        phase: if done { Phase::Done } else { Phase::Init },
    })
}

/// Advance an online metadata check by at most `node_budget` tree node loads.
/// Takes `&Store<D>` so FUSE can run steps under a shared read lock.
/// Returns `Ok(true)` when the check has finished and `cursor` is ready to be
/// passed to [`end_online_check`].
#[inline(never)]
pub fn step_online_check<D: BlockDevice>(
    s: &Store<D>,
    cursor: &mut OnlineCheckCursor,
    node_budget: usize,
) -> Result<bool> {
    s.check_pin_status(cursor.pin_id)?;
    if cursor.done {
        return Ok(true);
    }
    let before = no_mem_count();
    let mut remaining = node_budget.max(1);
    let step_res = advance(s, cursor, &mut remaining);
    match step_res {
        Ok(()) => {}
        Err(NxfsError::NoMem) => {
            cursor.report.not_complete();
            cursor.phase = Phase::Done;
            cursor.done = true;
            return Ok(true);
        }
        Err(e) => return Err(e),
    }
    if no_mem_count() != before {
        cursor.report.not_complete();
        cursor.phase = Phase::Done;
        cursor.done = true;
        return Ok(true);
    }
    Ok(cursor.done)
}

/// Release the check pin and return the final report.
pub fn end_online_check<D: BlockDevice>(s: &mut Store<D>, cursor: OnlineCheckCursor) -> Report {
    s.unpin_check(cursor.pin_id);
    cursor.report
}

fn advance<D: BlockDevice>(
    s: &Store<D>,
    cursor: &mut OnlineCheckCursor,
    remaining: &mut usize,
) -> Result<()> {
    match core::mem::replace(&mut cursor.phase, Phase::Done) {
        Phase::Init => match init_ctx(s, cursor.pin_id, &cursor.opts, &mut cursor.report) {
            Ok(Some((ctx, plan))) => cursor.phase = Phase::Plan(ctx, plan),
            Ok(None) => {
                finish_notes(cursor);
                cursor.done = true;
                cursor.phase = Phase::Done;
            }
            Err(e) => {
                cursor.phase = Phase::Init;
                return Err(e);
            }
        },
        Phase::Plan(mut ctx, mut plan) => {
            let load = |exp: &Expect| {
                s.load_pinned_node(cursor.pin_id, exp)
                    .map(HeldNode::into_inner)
            };
            while *remaining > 0 {
                *remaining -= 1;
                if !plan.step::<D>(load)? {
                    ctx.wins = plan.windows()?;
                    cursor.phase = Phase::Running(ctx);
                    return Ok(());
                }
            }
            cursor.phase = Phase::Plan(ctx, plan);
        }
        Phase::Running(mut ctx) => {
            let done_win =
                run_window_step(s, cursor.pin_id, &mut ctx, &mut cursor.report, remaining)?;
            if done_win && !matches!(ctx.ws.items, Items::None) {
                read_extents(s, cursor.pin_id, &mut ctx, &mut cursor.report)?;
                cursor.phase = Phase::Running(ctx);
            } else if done_win
                && !close_window(s, cursor.pin_id, &mut ctx, &mut cursor.report, remaining)?
            {
                cursor.phase = Phase::Running(ctx);
            } else if done_win {
                let next_wi = ctx.ws.wi + 1;
                if next_wi < ctx.wins.len() {
                    ctx.ws = WindowState::new(next_wi);
                    cursor.phase = Phase::Running(ctx);
                } else {
                    cursor.phase = Phase::Finish(ctx);
                }
            } else {
                cursor.phase = Phase::Running(ctx);
            }
        }
        Phase::Finish(ctx) => {
            finish_check(&ctx, &mut cursor.report);
            finish_notes(cursor);
            cursor.done = true;
            cursor.phase = Phase::Done;
        }
        Phase::Done => {
            cursor.done = true;
            cursor.phase = Phase::Done;
        }
    }
    Ok(())
}

fn finish_notes(cursor: &mut OnlineCheckCursor) {
    for p in cursor.newest_bad.drain(..) {
        cursor.report.bad(p);
    }
    for n in cursor.newest_notes.drain(..) {
        cursor.report.notes.push(n);
    }
    cursor.report.notes.push(format!(
        "online metadata check of commit generation {} (namespace and file data not checked)",
        cursor.generation
    ));
}

#[inline(never)]
fn check_device_tree_pinned<D: BlockDevice>(s: &Store<D>, pin_id: u64, r: &mut Report) {
    let mut items = match s.pinned_range(pin_id, DEVICE_TREE, Key::MIN, Key::MAX, usize::MAX) {
        Ok(v) => v,
        Err(e) => {
            r.bad(format!("device tree unreadable: {e:?}"));
            return;
        }
    };
    let Ok(vol) = s.pinned_item_volume(pin_id) else {
        return;
    };
    items.retain(
        |(k, v)| match check_item(&vol, Tree::Plain(DEVICE_TREE), *k, v) {
            Err(why @ FormatError::Unsupported { .. }) => {
                r.odd(format!("device tree: item {k:?}"), why);
                false
            }
            _ => true,
        },
    );
    if let Some(p) = s.dev.pool() {
        for what in p.check(&s.slot_bytes, &items, s.chunks_not_committed()) {
            r.bad(format!("device tree: {what}"));
        }
    }
}

fn pinned_tree_ids<D: BlockDevice>(s: &Store<D>, pin_id: u64) -> Result<Vec<u64>> {
    let mut ids = alloc::vec![ROOT_TREE, EXTENT_TREE, GROUP_TREE];
    let mut going = Vec::new();
    for (k, _) in s.pinned_range(pin_id, ROOT_TREE, Key::MIN, Key::MAX, usize::MAX)? {
        let there =
            is_subvol_key(&k) && !matches!(s.pinned_has_tree(pin_id, k.objectid), Ok(false));
        let csums = k.objectid == CSUM_TREE && !matches!(s.pinned_has_csum_tree(pin_id), Ok(false));
        if k.ty == T_ROOT_ITEM && k.offset == 0 && csums || there {
            match there && s.pinned_is_partly_gone(pin_id, k.objectid) {
                true => try_push(&mut going, k.objectid)?,
                false => try_push(&mut ids, k.objectid)?,
            }
        }
        if k == new_tree_key(k.objectid)
            && but_no_mem(s.pinned_new_tree(pin_id, k.objectid))?.is_some()
        {
            try_push(&mut ids, new_tree_id(k.objectid))?;
        }
    }
    if s.pinned_is_pool(pin_id)? {
        try_push(&mut ids, DEVICE_TREE)?;
    }
    for id in going {
        try_push(&mut ids, id)?;
    }
    Ok(ids)
}

fn check_subvol_item_pinned(
    slot: &CommitSlot,
    later: bool,
    vol: &crate::format::items::Volume,
    id: u64,
    item: &[u8],
    subvols: &mut BTreeMap<u64, SubvolMeta>,
    r: &mut Report,
) {
    use super::fs::{SUBVOL_READ_ONLY, SUBVOL_RECEIVING};
    let next = slot.next_subvol_id;
    if id >= next {
        r.bad(format!(
            "root tree: subvolume {id} is not below the next subvolume id {next}"
        ));
    }
    let sv = match super::fs::SubvolItem::decode(item, id, later) {
        Ok(sv) => sv,
        Err(NxfsError::NotSupported) if later => {
            r.later.push(id);
            r.notes
                .push(format!("subvolume {id}: of a later version, not checked"));
            if let Ok(item) = SubvolRef::parse(item) {
                let (flags, root) = (item.flags(), item.tree().0);
                subvols.insert(id, SubvolMeta { flags, root });
            }
            return;
        }
        Err(e) => {
            r.bad(format!(
                "root tree: subvolume {id}: its fields contradict each other ({e:?})"
            ));
            return;
        }
    };
    if sv.flags & SUBVOL_RECEIVING != 0 && sv.flags & SUBVOL_READ_ONLY != 0 {
        r.bad(format!(
            "root tree: subvolume {id} is read-only, and still being received"
        ));
    }
    if let Some(field) = SubvolRef::over(item).ok().and_then(|i| i.odd_field(vol)) {
        let field = field.trim_start_matches("subvolume: ");
        r.bad_apart(format!(
            "root tree: subvolume {id}: wrong value in its item: {field}"
        ));
    }
    subvols.insert(
        id,
        SubvolMeta {
            flags: sv.flags,
            root: sv.root,
        },
    );
}

/// The windows of `fsck::windows`, to be planned step by step.
fn pinned_plan<D: BlockDevice>(
    s: &Store<D>,
    pin_id: u64,
    opts: &CheckOptions,
) -> Result<WindowPlan> {
    let root = but_no_mem(s.pinned_root_ptr(pin_id, EXTENT_TREE))?
        .map(|root| Store::<D>::root_expect_pub(EXTENT_TREE, root));
    WindowPlan::new(
        opts,
        s.group_size(),
        s.pinned_alloc_end(pin_id)?,
        root,
        LEAVES_ONLINE,
    )
}

#[inline(never)]
fn init_ctx<D: BlockDevice>(
    s: &Store<D>,
    pin_id: u64,
    opts: &CheckOptions,
    r: &mut Report,
) -> Result<Option<(Box<CheckCtx>, WindowPlan)>> {
    let slot = *s.pinned_slot(pin_id)?;
    let later = s.pinned_later(pin_id)?;
    let ids = match pinned_tree_ids(s, pin_id) {
        Ok(v) => v,
        Err(NxfsError::NoMem) => return Err(NxfsError::NoMem),
        Err(e) => {
            r.bad(format!("root tree unreadable: {e:?}"));
            return Ok(None);
        }
    };
    let mut root_subvols: BTreeMap<u64, SubvolMeta> = BTreeMap::new();
    let mut names: BTreeMap<Vec<u8>, u64> = BTreeMap::new();
    let mut received_items: Vec<u64> = Vec::new();
    let mut salvaged: Vec<u64> = Vec::new();
    let mut crypt_roots: BTreeMap<u64, CryptRootCheck> = BTreeMap::new();
    let next = slot.next_subvol_id;
    if next > END_SUBVOL {
        r.bad(format!(
            "next subvolume id {next} is no number of a subvolume"
        ));
    }
    let vol = s.pinned_item_volume(pin_id)?;
    match s.pinned_range(pin_id, ROOT_TREE, Key::MIN, Key::MAX, usize::MAX) {
        Ok(items) => {
            for (k, v) in items {
                if k.ty == T_CRYPT_ROOT && check_crypt_root_item(k, &v, &mut crypt_roots, r) {
                    continue;
                }
                if let Err(why) = check_item(&vol, Tree::Plain(ROOT_TREE), k, &v) {
                    r.odd_user(format!("root tree: item {k:?}"), why);
                    continue;
                }
                match k.ty {
                    T_ROOT_ITEM if k.objectid != CSUM_TREE => {
                        r.later.push(k.objectid);
                        r.notes.push(format!(
                            "tree {}: of a later version, not checked",
                            k.objectid
                        ));
                    }
                    T_SUBVOL => {
                        check_subvol_item_pinned(
                            &slot,
                            later,
                            &vol,
                            k.objectid,
                            &v,
                            &mut root_subvols,
                            r,
                        );
                        let name = SubvolRef::parse(&v).map_or(&[][..], |i| i.name());
                        let known = root_subvols.contains_key(&k.objectid);
                        if known && let Some(first) = names.insert(name.to_vec(), k.objectid) {
                            r.bad_apart(format!(
                                "root tree: subvolumes {first} and {} have the same name",
                                k.objectid
                            ));
                        }
                    }
                    T_RECEIVED => received_items.push(k.objectid),
                    SALVAGE => salvaged.push(k.objectid),
                    _ => {}
                }
            }
        }
        Err(NxfsError::NoMem) => return Err(NxfsError::NoMem),
        Err(e) => r.bad(format!("root tree unreadable: {e:?}")),
    }
    for sv_id in &received_items {
        match root_subvols.get(sv_id) {
            Some(sm) if sm.flags & super::fs::SUBVOL_RECEIVING == 0 => {}
            Some(_) => r.bad(format!(
                "root tree: T_RECEIVED item for subvolume {sv_id} still flagged RECEIVING"
            )),
            None => r.bad(format!(
                "root tree: T_RECEIVED item for missing subvolume {sv_id}"
            )),
        }
    }
    for id in salvaged {
        if root_subvols.contains_key(&id) {
            r.pending.push(format!(
                "a salvage of subvolume {id} is not finished; run repair with --salvage again"
            ));
        } else {
            r.bad(format!(
                "root tree: item SALVAGE for missing subvolume {id}"
            ));
        }
    }
    // Sets are filled item by item: `collect` sorts, on more of the stack than a kernel
    // thread has (see `sort`).
    let mut unlocked_encrypted: BTreeSet<u64> = BTreeSet::new();
    let mut locked_encrypted: BTreeSet<u64> = BTreeSet::new();
    for (&id, sm) in &root_subvols {
        if sm.flags & super::fs::SUBVOL_F_ENCRYPTED == 0 {
            continue;
        }
        if sm.flags & super::fs::SUBVOL_DELETING == 0 && s.pinned_is_root_unlocked(pin_id, id)? {
            unlocked_encrypted.insert(id);
        } else {
            locked_encrypted.insert(id);
        }
    }
    finish_crypt_root_checks(
        &crypt_roots,
        &root_subvols,
        &unlocked_encrypted,
        |id| s.key_commitment(id),
        slot.incompat.has(ENCRYPTION_FEATURE.bit),
        r,
    );
    if !(unlocked_encrypted.is_empty() && locked_encrypted.is_empty())
        && let Ok(Some(v)) = s.pinned_get(pin_id, ROOT_TREE, &Key::new(0, T_DEFAULT_SUBVOL, 0))
        && v.len() >= 8
        && (unlocked_encrypted.contains(&get_u64(&v, 0))
            || locked_encrypted.contains(&get_u64(&v, 0)))
    {
        r.bad(format!(
            "default subvolume {} is encrypted (a volume mounts with a plain one)",
            get_u64(&v, 0)
        ));
    }
    if let Err(e) = s.pinned_default_subvol(pin_id) {
        if e == NxfsError::NoMem {
            return Err(e);
        }
        r.bad(format!(
            "default subvolume missing, deleting or malformed: {e:?}"
        ));
    }
    r.trees = ids.len();

    let data_end = s.pinned_data_end(pin_id)?;
    let g = u64::from(s.label.block_group_blocks);
    if g == 0 {
        r.bad("label: block group size 0".into());
        return Ok(None);
    }
    let mut groups: Vec<(Key, Vec<u8>)> = Vec::new();
    let mut spaces: Vec<(u64, u64)> = Vec::new();
    let mut bitmaps: Vec<(u64, u64)> = Vec::new();
    match s.pinned_range(pin_id, GROUP_TREE, Key::MIN, Key::MAX, usize::MAX) {
        Ok(items) => {
            for (k, v) in items {
                if let Err(why @ FormatError::Unsupported { .. }) =
                    check_item(&vol, Tree::Plain(GROUP_TREE), k, &v)
                {
                    r.odd(format!("group tree: item {k:?}"), why);
                    continue;
                }
                match s.pinned_decode_group(pin_id, &k, &v) {
                    Ok(b) => {
                        try_push(&mut bitmaps, b.bitmaps(g))?;
                        let (from, to) = s.pinned_space_of(pin_id, b.start, b.len)?;
                        try_push(&mut spaces, (from, to))?;
                        for (s, e) in s.pinned_old_runs(pin_id, from, to)? {
                            try_push(&mut bitmaps, (s, e - s))?;
                        }
                        try_push(&mut groups, (k, v))?;
                    }
                    Err(NxfsError::NoMem) => return Err(NxfsError::NoMem),
                    Err(_) => r.bad(format!("block group {k:?}: malformed item")),
                }
            }
        }
        Err(NxfsError::NoMem) => return Err(NxfsError::NoMem),
        Err(e) => r.bad(format!("group tree unreadable: {e:?}")),
    }
    sort::sort(&mut bitmaps);
    let mut expected = s.pinned_expected_groups(pin_id)?;
    if s.pinned_is_pool(pin_id)?
        && let Ok(items) = s.pinned_range(pin_id, DEVICE_TREE, Key::MIN, Key::MAX, usize::MAX)
    {
        expected = items
            .iter()
            .filter(|(k, _)| k.ty == T_CHUNK)
            .map(|(k, _)| (k.objectid, k.offset))
            .collect();
    }
    let mut there: BTreeSet<(u64, u64)> = BTreeSet::new();
    for (k, _) in &groups {
        there.insert((k.objectid, k.offset));
    }
    let mut wanted: BTreeSet<(u64, u64)> = BTreeSet::new();
    for at in expected {
        wanted.insert(at);
    }
    for (gs, gl) in wanted.difference(&there) {
        r.bad(format!("block group ({gs}, {gl}) is missing"));
    }
    for (gs, gl) in there.difference(&wanted) {
        r.bad(format!("block group ({gs}, {gl}): wrong place or size"));
    }
    let space_end = spaces.last().map_or(0, |x| x.1);
    let plan = pinned_plan(s, pin_id, opts)?;
    let ctx = super::fallible::try_box(CheckCtx {
        slot,
        ids,
        root_subvols,
        unlocked_encrypted,
        locked_encrypted,
        groups,
        spaces,
        bitmaps,
        space_end,
        group_blocks: g,
        data_end,
        wins: Vec::new(),
        used: 0,
        cur: 0,
        seen_counts: SeenCounts::default(),
        ws: WindowState::new(0),
    })?;
    Ok(Some((ctx, plan)))
}

fn start_tree_walk<D: BlockDevice>(
    s: &Store<D>,
    pin_id: u64,
    ctx: &mut CheckCtx,
    t: u64,
    in_tag_tree: bool,
    r: &mut Report,
) -> Result<Option<TreeWalkState>> {
    let wi = ctx.ws.wi;
    let first_window = wi == 0;
    let goes = super::fs::SUBVOL_DELETING | super::fs::SUBVOL_RECEIVING;
    let whole_tree = !in_tag_tree
        && !ctx
            .root_subvols
            .get(&t)
            .is_some_and(|sm| sm.flags & goes != 0)
        && !s.pinned_is_going(pin_id, t);
    let fills = (first_window && (in_tag_tree || whole_tree)).then(Fills::default);
    match s.pinned_root_ptr(pin_id, t) {
        Ok(root) => {
            ctx.ws
                .pointers
                .insert(root.block, (root.generation, root.crc));
            ctx.seen_counts.height(t, root.level);
            if fills.is_some() && root.fill != 0 {
                if in_tag_tree {
                    let owner = super::store::tag_tree_owner(t);
                    r.bad(format!(
                        "tree {owner} tag tree: the pointer to its root has a fill"
                    ));
                } else {
                    r.bad(format!("tree {t}: the pointer to its root has a fill"));
                }
            }
        }
        Err(NxfsError::NoMem) => return Err(NxfsError::NoMem),
        Err(_) => {}
    }
    let root_item = match s.pinned_walk_root(pin_id, t) {
        Ok(Some(item)) => item,
        Ok(None) => {
            if is_volume_tree(t) && first_window {
                ctx.seen_counts.nodes.insert(t, Some(0));
            }
            return Ok(None);
        }
        Err(NxfsError::NoMem) => return Err(NxfsError::NoMem),
        Err(e) => {
            if first_window {
                if in_tag_tree {
                    let owner = super::store::tag_tree_owner(t);
                    r.bad(format!("tree {owner}: tag tree root lookup failed ({e:?})"));
                } else if !(e == NxfsError::NotSupported && r.later.contains(&t)) {
                    r.bad(format!("tree {t}: root lookup failed ({e:?})"));
                }
            }
            if is_volume_tree(t) && first_window {
                ctx.seen_counts.nodes.insert(t, None);
            }
            return Ok(None);
        }
    };
    let deleted = root_item.1.is_some();
    Ok(Some(TreeWalkState {
        tree: t,
        in_tag_tree,
        deleted,
        stack: alloc::vec![root_item],
        steps: 0,
        before_nodes: ctx.ws.nodes,
        whole: true,
        bad_share: false,
        unknown: false,
        fills,
        wrong_fills: Vec::new(),
        apart: Vec::new(),
    }))
}

fn finish_tree_walk<D: BlockDevice>(
    s: &Store<D>,
    pin_id: u64,
    ctx: &mut CheckCtx,
    tw: TreeWalkState,
    r: &mut Report,
) -> Result<Option<TreeWalkState>> {
    let first_window = ctx.ws.wi == 0;
    let t = tw.tree;
    if !tw.in_tag_tree {
        r.unknown_user |= tw.unknown;
        if is_volume_tree(t) && first_window {
            let n = tw.whole.then_some(ctx.ws.nodes - tw.before_nodes);
            ctx.seen_counts.nodes.insert(t, n);
        }
        for (b, said, is) in tw.wrong_fills {
            r.bad(format!(
                "tree {t}: node {b} uses {is} bytes, its pointer says {said}"
            ));
        }
        for (left, right, bytes) in tw.apart {
            r.bad(format!(
                "tree {t}: nodes {left} and {right} use {bytes} bytes together, and should be one"
            ));
        }
        if first_window && tw.bad_share {
            r.bad(format!("tree {t}: node shared outside subvolume trees"));
        }
        if ctx.unlocked_encrypted.contains(&t) {
            match s.pinned_tag_tree_root(pin_id, t) {
                Ok(Some(_)) => {
                    return start_tree_walk(s, pin_id, ctx, tag_tree_id(t), true, r);
                }
                Ok(None) => {}
                Err(NxfsError::NoMem) => return Err(NxfsError::NoMem),
                Err(NxfsError::NotSupported) => {
                    if first_window {
                        r.bad(format!(
                            "tree {t}: this version does not know its T_CRYPT_META item, tag tree not checked"
                        ));
                    }
                }
                Err(e) => {
                    if first_window {
                        r.bad(format!(
                            "tree {t}: T_CRYPT_META item missing or malformed, tag tree not checked ({e:?})"
                        ));
                    }
                }
            }
        }
    } else {
        let owner = super::store::tag_tree_owner(t);
        for (b, said, is) in tw.wrong_fills {
            r.bad(format!(
                "tree {owner} tag tree: node {b} uses {is} bytes, its pointer says {said}"
            ));
        }
        if first_window && tw.bad_share {
            r.bad(format!(
                "tree {owner} tag tree: duplicate or shared node pointer"
            ));
        }
    }
    Ok(None)
}

#[inline(never)]
fn run_window_step<D: BlockDevice>(
    s: &Store<D>,
    pin_id: u64,
    ctx: &mut CheckCtx,
    r: &mut Report,
    remaining: &mut usize,
) -> Result<bool> {
    let Some(&w) = ctx.wins.get(ctx.ws.wi) else {
        return Ok(true);
    };
    let first_window = ctx.ws.wi == 0;
    let item_vol = s.pinned_item_volume(pin_id)?;

    while *remaining > 0 {
        if ctx.ws.walk.is_none() {
            let Some(&t) = ctx.ids.get(ctx.ws.tree_idx) else {
                if first_window {
                    r.nodes = ctx.ws.nodes;
                }
                return Ok(true);
            };
            if ctx.locked_encrypted.contains(&t) {
                if first_window
                    && let Some(sm) = ctx.root_subvols.get(&t)
                    && sm.flags & super::fs::SUBVOL_DELETING == 0
                    && let Err(err) = s.pinned_check_closed_root(pin_id, t, &sm.root)
                {
                    if err == NxfsError::NoMem {
                        return Err(err);
                    }
                    r.bad(format!(
                        "tree {t}: {} encrypted root node {} ({err:?})",
                        what_it_is(err),
                        sm.root.block
                    ));
                }
                ctx.ws.tree_idx += 1;
                continue;
            }
            match start_tree_walk(s, pin_id, ctx, t, false, r)? {
                Some(tw) => ctx.ws.walk = Some(tw),
                None => {
                    if ctx.unlocked_encrypted.contains(&t) {
                        match s.pinned_tag_tree_root(pin_id, t) {
                            Ok(Some(_)) => {
                                ctx.ws.walk =
                                    start_tree_walk(s, pin_id, ctx, tag_tree_id(t), true, r)?;
                            }
                            Ok(None) => {}
                            Err(NxfsError::NoMem) => return Err(NxfsError::NoMem),
                            Err(NxfsError::NotSupported) => {
                                if first_window {
                                    r.bad(format!(
                                        "tree {t}: this version does not know its T_CRYPT_META item, tag tree not checked"
                                    ));
                                }
                            }
                            Err(e) => {
                                if first_window {
                                    r.bad(format!(
                                        "tree {t}: T_CRYPT_META item missing or malformed, tag tree not checked ({e:?})"
                                    ));
                                }
                            }
                        }
                    }
                    if ctx.ws.walk.is_none() {
                        ctx.ws.tree_idx += 1;
                    }
                }
            }
            continue;
        }

        let mut tw = match ctx.ws.walk.take() {
            Some(tw) => tw,
            None => continue,
        };
        let Some((exp, cursor)) = tw.stack.pop() else {
            let next_walk = finish_tree_walk(s, pin_id, ctx, tw, r)?;
            if let Some(nw) = next_walk {
                ctx.ws.walk = Some(nw);
            } else {
                ctx.ws.tree_idx += 1;
            }
            continue;
        };

        tw.steps += 1;
        if tw.steps > 1 << 32 {
            record_bad_node(
                tw.tree,
                tw.in_tag_tree,
                first_window,
                &exp,
                NxfsError::Corrupted,
                &w,
                &mut ctx.ws.own,
                r,
            )?;
            tw.whole = false;
            let next_walk = finish_tree_walk(s, pin_id, ctx, tw, r)?;
            if let Some(nw) = next_walk {
                ctx.ws.walk = Some(nw);
            } else {
                ctx.ws.tree_idx += 1;
            }
            continue;
        }

        *remaining = remaining.saturating_sub(1);
        let visit = s.pinned_walk_load(pin_id, &exp, cursor, tw.deleted, &mut ctx.ws.seen)?;
        match visit {
            PinnedNodeVisit::Skip => {}
            PinnedNodeVisit::Bad { exp, error } => {
                tw.whole = false;
                record_bad_node(
                    tw.tree,
                    tw.in_tag_tree,
                    first_window,
                    &exp,
                    error,
                    &w,
                    &mut ctx.ws.own,
                    r,
                )?;
            }
            PinnedNodeVisit::Ok { node, first } => {
                if first {
                    ctx.ws.nodes += 1;
                } else if tw.in_tag_tree || tw.tree < FIRST_SUBVOL || node.owner < FIRST_SUBVOL {
                    tw.bad_share = true;
                }
                if w.holds(exp.block) {
                    if !tw.in_tag_tree && is_volume_tree(tw.tree) {
                        try_push(&mut ctx.ws.own, (exp.block, tw.tree))?;
                    } else {
                        *ctx.ws.parents.entry(exp.block).or_default() += 1;
                        if first {
                            ctx.ws.meta.insert(exp.block, (node.owner, node.level));
                        }
                    }
                }
                child_pointers(&node, &w, &mut ctx.ws.pointers);
                if !tw.in_tag_tree
                    && r.explained
                    && tw.tree >= FIRST_SUBVOL
                    && let Body::Leaf(items) = &node.body
                {
                    let kind = match ctx.unlocked_encrypted.contains(&tw.tree) {
                        true => Tree::Encrypted(tw.tree),
                        false => Tree::Plain(tw.tree),
                    };
                    tw.unknown |= items.iter().any(|(k, v)| {
                        matches!(
                            check_item(&item_vol, kind, *k, v),
                            Err(FormatError::Unsupported { .. })
                        )
                    });
                }
                if let Some(said) = tw
                    .fills
                    .as_mut()
                    .and_then(|f| f.visit(exp.block, &node, first))
                    && tw.wrong_fills.len() < MAX_DAMAGED_NODES
                {
                    tw.wrong_fills.push((exp.block, said, node.fill()));
                }
                if !tw.in_tag_tree && first_window && first && tw.apart.len() < MAX_DAMAGED_NODES {
                    tw.apart
                        .extend(unjoined(tw.tree, &node).map(|(_, l, r, bytes)| (l, r, bytes)));
                }
                if first && !node.is_leaf() {
                    let cur = Store::<D>::pinned_cursor_after(&exp, cursor);
                    for i in 0..node.len() {
                        let on_path = cur.filter(|_| i == 0);
                        let child = Store::<D>::pinned_child_expect(&node, i)?;
                        try_push(&mut tw.stack, (child, on_path))?;
                    }
                }
            }
        }
        ctx.ws.walk = Some(tw);
    }

    Ok(false)
}

#[allow(clippy::too_many_arguments)]
fn record_bad_node(
    tree: u64,
    in_tag_tree: bool,
    first_window: bool,
    exp: &Expect,
    error: NxfsError,
    w: &Window,
    own: &mut Vec<(u64, u64)>,
    r: &mut Report,
) -> Result<()> {
    if !in_tag_tree && is_volume_tree(tree) && w.holds(exp.block) {
        try_push(own, (exp.block, tree))?;
    }
    if first_window {
        report_bad_node(tree, in_tag_tree, exp, error, r);
    }
    Ok(())
}

fn report_bad_node(tree: u64, in_tag_tree: bool, exp: &Expect, error: NxfsError, r: &mut Report) {
    if in_tag_tree {
        let owner = super::store::tag_tree_owner(tree);
        r.bad(format!(
            "tree {owner} tag tree: {} node {} (level {}, {error:?})",
            what_it_is(error),
            exp.block,
            exp.level
        ));
        return;
    }
    if is_new_tree_id(tree) {
        r.pending.push(format!(
            "damaged node {} in the new tree of the unfinished salvage of subvolume {} ({error:?})",
            exp.block,
            new_tree_owner(tree)
        ));
        return;
    }
    let high = exp
        .high
        .map_or_else(|| "+infinity".into(), |k| format!("{k:?}"));
    let blocks = match tree {
        EXTENT_TREE | GROUP_TREE | CSUM_TREE => {
            let end = exp
                .high
                .map_or_else(|| "+infinity".into(), |k| format!("{}", k.objectid));
            format!(", affected block range {}..{end}", exp.low.objectid)
        }
        _ => String::new(),
    };
    let how = what_it_is(error);
    r.bad(format!(
        "tree {tree}: {how} node {} (level {}, key range {:?}..{high}{blocks}, {error:?})",
        exp.block, exp.level, exp.low
    ));
    if r.damaged_nodes.len() < MAX_DAMAGED_NODES {
        r.damaged_nodes.push(DamagedNode {
            tree,
            how,
            block: exp.block,
            low: exp.low,
            high: exp.high,
        });
    } else {
        r.suppressed = r.suppressed.saturating_add(1);
    }
}

/// The next extent items of the window.
#[inline(never)]
fn read_extents<D: BlockDevice>(
    s: &Store<D>,
    pin_id: u64,
    ctx: &mut CheckCtx,
    r: &mut Report,
) -> Result<()> {
    let Some(&w) = ctx.wins.get(ctx.ws.wi) else {
        return Ok(());
    };
    let from = match core::mem::replace(&mut ctx.ws.items, Items::None) {
        Items::First => w.lo,
        Items::From(key) => key,
        Items::None => return Ok(()),
    };
    let vol = s.pinned_item_volume(pin_id)?;
    let items = match s.pinned_range(pin_id, EXTENT_TREE, from, w.hi, ITEMS_PER_STEP) {
        Ok(items) => items,
        Err(NxfsError::NoMem) => return Err(NxfsError::NoMem),
        Err(e) => {
            ctx.seen_counts.nodes.insert(EXTENT_TREE, None);
            r.bad(format!("extent tree unreadable: {e:?}"));
            return Ok(());
        }
    };
    if items.len() == ITEMS_PER_STEP
        && let Some(next) = items.last().and_then(|(k, _)| k.next())
    {
        ctx.ws.items = Items::From(next);
    }
    ctx.seen_counts.extents += items.len() as u64;
    let lz4 = |v: &[u8]| ExtentRef::over(v).is_ok_and(|e| e.flags() & EXT_LZ4 != 0);
    ctx.seen_counts.lz4 += items.iter().filter(|(_, v)| lz4(v)).count() as u64;
    ctx.ws
        .extents
        .try_reserve(items.len())
        .map_err(|_| no_mem())?;
    for (k, v) in items {
        let checked = check_item(&vol, Tree::Plain(EXTENT_TREE), k, &v);
        if k.ty != T_EXTENT {
            if let Err(why) = checked {
                r.odd(format!("extent tree: unexpected key {k:?}"), why);
            }
            continue;
        }
        if let Err(why) = checked {
            if r.explained && matches!(why, FormatError::Unsupported { .. }) {
                try_push(&mut ctx.ws.later, (k.objectid, k.offset))?;
            }
            r.odd(format!("extent {k:?}: bad item"), why);
        }
        if let Ok(e) = ExtentItem::decode(&k, &v) {
            ctx.ws.extents.push((k.objectid, k.offset, e));
        }
    }
    Ok(())
}

/// Device blocks of the bitmaps of one group, at most, as nodes of a budget.
const GROUP_NODES: usize = 8;

/// The next step of the end of a window. `true`: there is nothing left to do.
#[inline(never)]
fn close_window<D: BlockDevice>(
    s: &Store<D>,
    pin_id: u64,
    ctx: &mut CheckCtx,
    r: &mut Report,
    remaining: &mut usize,
) -> Result<bool> {
    let Some(&w) = ctx.wins.get(ctx.ws.wi) else {
        return Ok(true);
    };
    let Some(mut c) = ctx.ws.closing.take() else {
        ctx.ws.closing = Some(begin_closing(ctx, &w, r)?);
        return Ok(false);
    };
    let done = if c.group < ctx.groups.len() {
        read_group_maps(s, pin_id, ctx, &w, &mut c, r, remaining)?;
        false
    } else if !c.space_done {
        compare_space(s, pin_id, ctx, &w, &mut c, r)?;
        c.space_done = true;
        false
    } else if c.extent < c.extents.len() {
        compare_meta_extents(s, pin_id, ctx, &mut c, r, remaining)?;
        false
    } else {
        compare_nodes(ctx, &w, &c, r);
        true
    };
    ctx.ws.closing = Some(c);
    Ok(done)
}

/// What the items and nodes of the window say is in use.
#[inline(never)]
fn begin_closing(ctx: &mut CheckCtx, w: &Window, r: &mut Report) -> Result<Box<Closing>> {
    let g = ctx.group_blocks;
    let data_end = ctx.data_end;
    let gid = |x: u64| x / g;
    let in_region = |a: u64, l: u64| {
        a >= FIRST_DATA_BLOCK && l > 0 && a.checked_add(l).is_some_and(|e| e <= data_end)
    };
    let mut extents = core::mem::take(&mut ctx.ws.extents);
    let later = core::mem::take(&mut ctx.ws.later);
    r.extents += extents.len() as u64;

    extents.retain(|&(a, l, _)| {
        let ok = in_region(a, l);
        if !ok {
            r.bad(format!("extent ({a},{l}) outside the data region"));
        }
        ok
    });
    for &(a, l, _) in &extents {
        if gid(a) != gid(a + l - 1) {
            r.bad(format!("extent ({a},{l}) crosses a block group"));
        }
    }
    let mut own = core::mem::take(&mut ctx.ws.own);
    sort::sort(&mut own);
    own.dedup();
    own.retain(|&(b, tree)| {
        let ok = in_region(b, 1);
        if !ok {
            r.bad(format!("tree {tree}: node {b} outside the data region"));
        }
        ok
    });

    // (These can be too large to be allocated without fail.)
    let mut held: Vec<(u64, u64)> =
        try_vec_with_capacity(extents.len() + later.len() + ctx.bitmaps.len() + own.len())?;
    held.extend(
        extents
            .iter()
            .map(|&(a, l, _)| (a, l))
            .chain(later.into_iter().filter(|&(a, l)| in_region(a, l)))
            .chain(ctx.bitmaps.iter().copied().filter(|b| w.holds(b.0)))
            .chain(own.iter().map(|&(b, _)| (b, 1))),
    );
    let here = |k: &Key| w.holds(k.objectid);
    let groups = ctx.groups.iter().filter(|(k, _)| here(k)).count();
    super::fallible::try_box(Closing {
        most_free: most_free_runs(held.len(), groups),
        extents,
        own,
        held,
        free: Vec::new(),
        group: 0,
        extent: 0,
        space_done: false,
        meta_ext: BTreeSet::new(),
    })
}

/// The bitmaps of the next groups of the window: what they show as free.
#[inline(never)]
fn read_group_maps<D: BlockDevice>(
    s: &Store<D>,
    pin_id: u64,
    ctx: &mut CheckCtx,
    w: &Window,
    c: &mut Closing,
    r: &mut Report,
    remaining: &mut usize,
) -> Result<()> {
    let gid = |x: u64| x / ctx.group_blocks;
    let (held, free, most) = (&c.held, &mut c.free, c.most_free);
    while *remaining > 0
        && let Some((k, v)) = ctx.groups.get(c.group)
    {
        c.group += 1;
        if !w.holds(k.objectid) {
            continue;
        }
        *remaining = remaining.saturating_sub(GROUP_NODES);
        let b = match s.pinned_group_on_disk(pin_id, k, v) {
            Ok(b) => b,
            Err(NxfsError::NoMem) => return Err(NxfsError::NoMem),
            Err(e) => {
                r.bad(format!("block group {}: not checked ({e:?})", k.objectid));
                continue;
            }
        };
        if let Some(fault) = s.pinned_group_fault(pin_id, &b)? {
            r.bad(format!("block group {}: {fault}", b.start));
        }
        let (mut at, end) = s.pinned_space_of(pin_id, b.start, b.len)?;
        let counted = if b.has_lost_bits() {
            let mut taken = RangeSet::default();
            for &(a, l) in held.iter().filter(|x| gid(x.0) == gid(b.start)) {
                taken.insert(a, l);
            }
            while at < end {
                let (from, to) = taken.first_overlap(at, end).unwrap_or((end, end));
                if at < from {
                    try_push(free, (at, from - at))?;
                }
                at = to;
            }
            taken.blocks()
        } else {
            while free.len() <= most
                && let Some((from, to)) = b.free_run(at, end, u64::MAX)
            {
                try_push(free, (from, to - from))?;
                if free.len() > most {
                    r.bad(too_many_free_runs(b.start));
                }
                at = to;
            }
            s.pinned_counted(pin_id, &b)?
        };
        ctx.used = ctx.used.saturating_add(b.used);
        if b.used != counted {
            r.bad(format!(
                "block group {}: the item counts {} used blocks, there are {counted}",
                b.start, b.used
            ));
        }
    }
    Ok(())
}

/// Extents, the volume's own nodes, bitmaps and free runs fill the space exactly, and
/// each is in the right kind of space.
#[inline(never)]
fn compare_space<D: BlockDevice>(
    s: &Store<D>,
    pin_id: u64,
    ctx: &mut CheckCtx,
    w: &Window,
    c: &mut Closing,
    r: &mut Report,
) -> Result<()> {
    let skip_gap = |c: u64, spaces: &[(u64, u64)]| -> u64 {
        let next = spaces.get(spaces.partition_point(|&(_, end)| end <= c));
        next.map_or(c, |&(from, _)| c.max(from))
    };
    let (mut held, mut free) = (core::mem::take(&mut c.held), core::mem::take(&mut c.free));
    let (own, extents) = (&c.own, &c.extents);
    r.free_runs += free.len() as u64;
    if free.len() > c.most_free {
        ctx.cur = ctx.cur.max(w.end.min(ctx.space_end));
        (held, free) = (Vec::new(), Vec::new());
    }

    let mut all: Vec<(u64, u64, bool)> = try_vec_with_capacity(held.len() + free.len())?;
    all.extend(held.iter().map(|&(a, l)| (a, l, true)));
    all.extend(free.iter().map(|&(a, l)| (a, l, false)));
    sort::sort(&mut all);
    for &(a, l, is_ext) in &all {
        ctx.cur = skip_gap(ctx.cur, &ctx.spaces);
        if a != ctx.cur {
            let what = if is_ext { "blocks in use" } else { "free run" };
            let at = format!("space map: {what} at {a} (expected {})", ctx.cur);
            match a < ctx.cur {
                true => r.bad(format!("{at}: overlap (double allocation)")),
                false => r.leak(format!("{at}: gap (leak)")),
            }
        }
        ctx.cur = ctx.cur.max(a + l);
    }

    let is_pool = s.pinned_is_pool(pin_id)?;
    for &(b, tree) in own.iter().filter(|_| is_pool) {
        let (kind, typed) = s.pinned_zone_kind(pin_id, b)?;
        let ok = match kind {
            KIND_SYS => tree == DEVICE_TREE,
            k => k == KIND_MIXED || k == KIND_META,
        };
        if (typed || kind == KIND_SYS) && !ok {
            r.bad(format!(
                "tree {tree}: node {b}: wrong kind of space for its contents"
            ));
        }
    }
    for &(a, l, e) in extents {
        let (kind, typed) = s.pinned_zone_kind(pin_id, a)?;
        let meta = e.flags & EXT_META != 0;
        let ok = match (meta, kind) {
            (true, k) => k == KIND_MIXED || k == KIND_META,
            (false, k) => k == KIND_MIXED || k == KIND_DATA,
        };
        if is_pool && (typed || kind == KIND_SYS) && !ok {
            r.bad(format!(
                "extent ({a},{l}): wrong kind of space for its contents"
            ));
        }
        if let Some((cs, cl, d)) = s.pinned_raidz_at(pin_id, a)?
            && ((a - cs) % d != 0 || (l % d != 0 && a + l != cs + cl))
        {
            r.bad(format!("extent ({a},{l}): not whole raidz rows"));
        }
    }

    Ok(())
}

/// The next extent items of nodes against the nodes that were found.
#[inline(never)]
fn compare_meta_extents<D: BlockDevice>(
    s: &Store<D>,
    pin_id: u64,
    ctx: &CheckCtx,
    c: &mut Closing,
    r: &mut Report,
    remaining: &mut usize,
) -> Result<()> {
    let meta_ext = &mut c.meta_ext;
    let from = c.extent;
    for &(a, l, e) in c.extents.iter().skip(from).take(EXTENTS_PER_STEP) {
        if *remaining == 0 {
            break;
        }
        c.extent += 1;
        if e.flags & EXT_META != 0 {
            match (l, e.backref) {
                (1, BackRef::Meta { owner, level }) => {
                    meta_ext.insert(a);
                    if is_volume_tree(owner) {
                        r.bad(format!(
                            "meta extent {a}: of tree {owner}, whose nodes have no extent items"
                        ));
                        continue;
                    }
                    if ctx.locked_encrypted.contains(&owner) {
                        if let Some(sm) = ctx.root_subvols.get(&owner)
                            && sm.flags & super::fs::SUBVOL_DELETING == 0
                        {
                            let root = (sm.root.block == a).then_some(&sm.root);
                            let at = (a, level, e.generation);
                            *remaining -= 1;
                            if let Err(err) = s.pinned_check_closed(pin_id, owner, at, e.crc, root)
                            {
                                if err == NxfsError::NoMem {
                                    return Err(err);
                                }
                                r.bad(format!(
                                    "meta extent {a}: invalid encrypted node for tree {owner} ({err:?})"
                                ));
                            }
                            if e.refcount == 0 {
                                r.bad(format!(
                                    "meta extent {a}: zero refcount on locked encrypted tree {owner}"
                                ));
                            }
                        }
                        continue;
                    }
                    let p = ctx.ws.parents.get(&a).copied().unwrap_or(0);
                    let more = e.refcount > p && r.may_be_later(1);
                    match ctx.ws.meta.get(&a) {
                        None if more => {}
                        Some(&(o, lv)) if o == owner && lv == level => {}
                        Some(&(o, lv)) => r.bad(format!(
                            "meta extent {a}: backref ({owner},{level}) but node is ({o},{lv})"
                        )),
                        None if p == 0 => {
                            r.leak(format!("meta extent {a}: no live node (leak)"));
                        }
                        None => r.bad(format!("meta extent {a}: no live node")),
                    }
                    if let Some(&(g, crc)) = ctx.ws.pointers.get(&a)
                        && ctx.ws.meta.contains_key(&a)
                    {
                        if g != e.generation {
                            r.bad(format!(
                                "meta extent {a}: generation {} but the node has {g}",
                                e.generation
                            ));
                        }
                        if crc != e.crc {
                            r.bad(format!(
                                "meta extent {a}: CRC {:#010x} but the node has {crc:#010x}",
                                e.crc
                            ));
                        }
                    }
                    let leak = p == 0 && !ctx.ws.meta.contains_key(&a);
                    if e.refcount != p && !more && !leak {
                        r.bad(format!(
                            "meta extent {a}: refcount {} but {p} parent pointers",
                            e.refcount
                        ));
                    }
                }
                _ => r.bad(format!("meta extent ({a},{l}): bad length or backref")),
            }
        }
    }
    Ok(())
}

/// Nodes without an extent item.
#[inline(never)]
fn compare_nodes(ctx: &CheckCtx, w: &Window, c: &Closing, r: &mut Report) {
    let meta_ext = &c.meta_ext;
    for (&id, sm) in &ctx.root_subvols {
        if ctx.locked_encrypted.contains(&id)
            && sm.flags & super::fs::SUBVOL_DELETING == 0
            && w.holds(sm.root.block)
            && !meta_ext.contains(&sm.root.block)
        {
            r.bad(format!(
                "node {}: no metadata extent for locked encrypted root {id}",
                sm.root.block
            ));
        }
    }
    for b in ctx.ws.meta.keys() {
        if !meta_ext.contains(b) {
            r.bad(format!(
                "node {b}: no metadata extent (would be reallocated)"
            ));
        }
    }
}

fn finish_check(ctx: &CheckCtx, r: &mut Report) {
    ctx.seen_counts.compare(&ctx.slot.counts, r);
    let whole = matches!(ctx.seen_counts.nodes.get(&EXTENT_TREE), Some(Some(_)));
    let lz4 = whole.then_some(ctx.seen_counts.lz4);
    check_uses(&ctx.slot, lz4, &ctx.root_subvols, r);
    let next = ctx
        .spaces
        .get(ctx.spaces.partition_point(|&(_, end)| end <= ctx.cur));
    let cur = next.map_or(ctx.cur, |&(from, _)| ctx.cur.max(from));
    if cur != ctx.space_end {
        r.bad(format!(
            "space map ends at {cur}, expected {}",
            ctx.space_end
        ));
    }
    if ctx.used != ctx.slot.total_used_blocks {
        r.bad(format!(
            "block groups count {} used blocks, commit slot says {}",
            ctx.used, ctx.slot.total_used_blocks
        ));
    }
    r.sum_up();
}
