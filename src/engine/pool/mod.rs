// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! A pool: several devices with one volume (POOLS). `Pool<D>` is the device that
//! the store of a pool runs on. Its blocks have logical addresses, which chunks
//! map to places on members. What a slot says about members, and which slot
//! counts, the store asks through `PoolHooks`.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use super::fallible::{
    Noted, but_no_mem, but_no_mem_dev, device_error, try_boxed_zero_block, try_push,
};
use super::format::*;
use crate::error::NxfsError;
pub use crate::format::MAX_MEMBERS;
use crate::format::pool_choice::Known;
use crate::storage::{BLOCK_SIZE, BlockDevice};

mod change;
mod create;
mod hooks;
mod members;
mod open;
mod plan;
mod raidz;
mod rebuild;
mod slots;
mod write;

pub(crate) use change::moved_item;
pub use create::PoolShape;
pub use hooks::{CommitIds, PoolHooks, SlotPut};
pub use open::{DeviceId, Note, Part, PoolError, PoolOptions};

type DevResult<T> = core::result::Result<T, i32>;

/// What a member is in this session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemberState {
    /// Current: read and written.
    Online,
    /// Not current, but steps 1 to 3 of its rebuild are done: it gets every new
    /// block, and no slots.
    Rebuilding,
    /// It is here, but not current, and nothing is written to it.
    Behind,
    /// Neither read nor written; `MemberFault` says why.
    Missing,
}

/// Why a member is `Missing`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MemberFault {
    /// Its device was not given, or could not be used (`Pool::unusable`).
    #[default]
    Absent,
    /// A write or a flush failed in this session.
    Failed,
}

/// A member: a seat, and the device that has it.
pub struct Member<D> {
    pub dev: Option<D>,
    /// What stripes name it by.
    pub seat: u16,
    pub uuid: [u8; 16],
    /// Blocks of its device, as label and record say.
    pub size: u64,
    pub state: MemberState,
    pub fault: MemberFault,
    /// It is being removed: it gets no new chunks.
    pub removing: bool,
    /// The last slot counts it as current.
    current: bool,
    /// It has not had such a slot completely yet (POOLS 4, step 3).
    joining: bool,
    /// Nothing is known about what it has: no base is recorded for it.
    unknown: bool,
    /// Id of the newest slot on its device (0: none).
    newest: u64,
    base_gen: u64,
    known: Known,
    /// Up to where it is rebuilt.
    cursor: u64,
    /// `Pool::leaves` when its rebuild began.
    since: u32,
    /// Slots in a row that it did not take in both rings, and how many it took
    /// since the last commit was done.
    refused: u8,
    taken: u8,
    /// A flush of it failed, and it is used all the same. What was written before that can
    /// be in a cache only: a read shows it, and no later flush writes it.
    doubtful: bool,
}

impl<D> Member<D> {
    /// Whether it is here, but failed since the mount.
    pub fn has_failed(&self) -> bool {
        let out = self.state == MemberState::Missing;
        out && self.dev.is_some() && self.fault == MemberFault::Failed
    }

    fn new(dev: Option<D>, seat: u16, uuid: [u8; 16], size: u64) -> Self {
        Member {
            dev,
            seat,
            uuid,
            size,
            state: MemberState::Missing,
            fault: MemberFault::Absent,
            removing: false,
            current: false,
            joining: false,
            unknown: false,
            newest: 0,
            base_gen: 0,
            known: Known::default(),
            cursor: 0,
            since: 0,
            refused: 0,
            taken: 0,
            doubtful: false,
        }
    }

    /// Up to which logical address its rebuild has come.
    pub fn cursor(&self) -> u64 {
        self.cursor
    }

    /// Whether it gets new blocks.
    pub fn is_written(&self) -> bool {
        matches!(self.state, MemberState::Online | MemberState::Rebuilding)
    }

    /// Whether it was ever current, as far as the record says, which the next slot
    /// changes if it has just failed. (A new device has only what it got from the others.)
    fn had_something(&self) -> bool {
        self.current || self.unknown || self.known.base_id != 0 || self.known.given_up != 0
    }

    /// Whether everything on it counts.
    pub fn is_online(&self) -> bool {
        self.state == MemberState::Online
    }

    /// Where its slots and labels end.
    fn slot_blocks(&self, place: u64) -> [u64; 2] {
        crate::format::slot::slot_blocks(place, self.size)
    }
}

/// A device that is not in the member record and will get a GONE item, so that
/// it is known tomorrow, too (POOLS 5, "What is known only for now").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stranger {
    pub uuid: [u8; 16],
    /// The number in its label.
    pub number: u16,
    /// Its newest slot.
    pub given_up: u64,
}

/// The pool.
pub struct Pool<D> {
    pub members: Vec<Member<D>>,
    /// Devices that were given, but are not used.
    pub(crate) spare: Vec<(D, [u8; 16])>,
    /// Devices that were replaced in this session, by seat, until the new one has
    /// everything: they are only read, by who can prove what it gets (POOLS 9).
    replaced: Vec<(u16, D)>,
    /// The same, not needed any more.
    given_back: Vec<D>,
    pub(crate) strangers: Vec<Stranger>,
    /// Devices that take no part, and why (for the user).
    pub notes: Vec<open::Note>,
    /// Chunks by logical start.
    pub chunks: BTreeMap<u64, ChunkItem>,
    /// Stripes that are being moved: a write to one goes to its new place, too.
    pub(crate) moves: Vec<MigrateItem>,
    /// Blocks of a group.
    pub(crate) group: u64,
    label: Label,
    /// Records 16 and 17 as the last slot has them.
    record: Vec<u8>,
    system: Vec<u8>,
    opened: open::Opened,
    /// Slots of all devices, as long as an older one may be needed.
    history: Option<Box<open::History>>,
    /// RAID-Z rows of the running transaction whose parity is not on the devices
    /// yet, by (start of the chunk, row).
    pending: BTreeMap<(u64, u64), RowAcc>,
    pending_seq: u64,
    /// Write wherever reading is possible: a member failed in this session, or the
    /// user asked for it.
    write_degraded: bool,
    /// Only the device tree is being changed: the same for this transaction.
    device_tree_only: bool,
    /// See `PoolHooks::use_leaving`.
    use_leaving: bool,
    /// Chunks can be written that could not before, and the store does not know.
    unblocked: bool,
    /// Blocks of which a rebuild found no good copy.
    pub(crate) lost: super::store::RangeSet,
    /// How often a current member has left.
    leaves: u32,
    /// Something in the member record has to change.
    fence: bool,
    /// Seat of a member that gets no new chunk now.
    avoid: Option<u16>,
    /// Slots since the last commit was done.
    slots_tried: u8,
    /// Called with the seat of a member that failed, at that moment.
    pub on_member_failed: Option<fn(u16)>,
}

/// Parity of one RAID-Z row that is being written.
struct RowAcc {
    p: Box<[u8; BLOCK_SIZE]>,
    q: Box<[u8; BLOCK_SIZE]>,
    /// Columns that were written, one bit each.
    cols: u64,
    /// When the row was first written.
    seq: u64,
}

/// Where a logical block is in a RAID-Z chunk.
#[derive(Clone, Copy, Debug)]
pub struct RzPos {
    pub chunk: u64,
    pub row: u64,
    /// Data column (0..d).
    pub col: usize,
    pub p: usize,
    pub d: usize,
    pub w: usize,
    /// Data columns in this row.
    pub cols_in_row: usize,
}

/// The factor of data column `c` in Q.
fn qcoef(c: usize) -> u8 {
    crate::gf256::gf_pow2(c as u8)
}

fn xor_into(a: &mut [u8; BLOCK_SIZE], b: &[u8; BLOCK_SIZE]) {
    for (x, y) in a.iter_mut().zip(b.iter()) {
        *x ^= *y;
    }
}

fn mul_xor_into(a: &mut [u8; BLOCK_SIZE], b: &[u8; BLOCK_SIZE], k: u8) {
    if k == 1 {
        return xor_into(a, b);
    }
    for (x, y) in a.iter_mut().zip(b.iter()) {
        *x ^= crate::gf256::gf_mul(*y, k);
    }
}

impl<D: BlockDevice> BlockDevice for Pool<D> {
    fn read_block(&self, b: u64, buf: &mut [u8; BLOCK_SIZE]) -> DevResult<()> {
        if let Some(z) = self.rz_pos(b) {
            let first = self.rz_alternatives(&z).into_iter().next().ok_or(-5)?;
            *buf = self.rz_solve(&z, &first)?;
            return Ok(());
        }
        let mut err = -5;
        for (m, p) in self.readable(b) {
            let Some(d) = self.members[m].dev.as_ref() else {
                continue;
            };
            match d.read_block(p, buf) {
                Ok(()) => return Ok(()),
                // (Then it is not said that no copy can be read.)
                Err(e) if err != crate::storage::ENOMEM => err = e,
                Err(_) => {}
            }
        }
        Err(err)
    }

    fn write_block(&mut self, b: u64, buf: &[u8; BLOCK_SIZE]) -> DevResult<()> {
        if let Some(z) = self.rz_pos(b) {
            return self.rz_write(&z, buf);
        }
        for (m, p) in self.targets(b)? {
            self.put(m, p, buf)?;
        }
        Ok(())
    }

    fn write_in_place(&mut self, b: u64, buf: &[u8; BLOCK_SIZE]) -> DevResult<()> {
        // (Bitmaps are never in a RAID-Z chunk.)
        let Some(c) = self.chunk_of(b).filter(|c| c.raidz().is_none()) else {
            return self.write_block(b, buf);
        };
        let at = b - c.logical;
        let places: Vec<_> = c.stripes.iter().map(|s| (self.at(s.0), s.1 + at)).collect();
        if places.iter().all(|&(m, _)| self.used(m).is_none()) {
            return Err(-5);
        }
        for (m, p) in places {
            self.put(m, p, buf)?;
        }
        Ok(())
    }

    fn total_blocks(&self) -> u64 {
        POOL_TOTAL_BLOCKS
    }

    fn copies(&self, b: u64) -> usize {
        self.copies_of(b)
    }

    fn copies_missing(&self, b: u64) -> bool {
        // (One that is here and behind is read like the others: `old_places`.)
        let away = |m: usize| !self.members[m].is_online() && self.members[m].dev.is_none();
        self.holders(b).into_iter().any(|(m, _)| away(m))
    }

    fn read_copy(&self, b: u64, i: usize, buf: &mut [u8; BLOCK_SIZE]) -> DevResult<()> {
        Pool::read_copy(self, b, i, buf)
    }

    // A row is written only by the call that allocated it, for whole rows are
    // allocated and never written in place. So the rows that were first written
    // after a savepoint belong to calls that are undone.
    fn txn_mark(&self) -> u64 {
        self.pending_seq
    }

    fn txn_rollback_to(&mut self, mark: u64) {
        self.pending.retain(|_, a| a.seq < mark);
    }

    fn txn_discard(&mut self) {
        self.pending.clear();
    }

    /// Freed blocks. In RAID-Z only whole rows, with their parity. Errors are
    /// ignored: it is a hint.
    fn discard(&mut self, start: u64, count: u64) -> DevResult<()> {
        let end = start.saturating_add(count);
        let mut out: Vec<(usize, u64, u64)> = Vec::new(); // member, place, blocks
        let mut b = start;
        while b < end {
            let Some(c) = self.chunk_of(b) else {
                match self.chunks.range(b + 1..).next() {
                    Some((&next, _)) => b = next,
                    None => break,
                }
                continue;
            };
            let to = end.min(c.logical + c.len);
            let d = c.raidz().map_or(1, |(_, d)| d);
            let (first, last) = ((b - c.logical).div_ceil(d), (to - c.logical) / d);
            if first < last {
                let places = c.stripes.iter();
                out.extend(places.map(|s| (self.at(s.0), s.1 + first, last - first)));
            }
            b = to;
        }
        for (m, at, n) in out {
            if let Some(d) = self.used_mut(m) {
                let _ = d.discard(at, n);
            }
        }
        Ok(())
    }

    fn flush(&mut self) -> DevResult<()> {
        // The parity of every row, before the members and so before any slot that
        // refers to it.
        let keys: Vec<(u64, u64)> = self.pending.keys().copied().collect();
        for k in keys {
            self.rz_finish_row(k)?;
        }
        for m in 0..self.members.len() {
            let mem = &mut self.members[m];
            if mem.is_written()
                && let Some(d) = mem.dev.as_mut()
                && let Err(e) = d.flush()
            {
                // Nobody knows which of its blocks are durable, whatever the
                // reason was. But a lack of memory is no fault of the member: the
                // commit fails, and the volume has to be mounted again.
                mem.doubtful = true;
                if e == crate::storage::ENOMEM {
                    return Err(e);
                }
                self.fail_member(m, -5).map_err(|_| e)?;
            }
        }
        Ok(())
    }

    fn pool(&self) -> Option<&dyn PoolHooks> {
        Some(self)
    }

    fn pool_mut(&mut self) -> Option<&mut dyn PoolHooks> {
        Some(self)
    }
}
