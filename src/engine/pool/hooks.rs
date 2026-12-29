// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;
use crate::format::records::Records;
use alloc::string::String;

/// The numbers that name a commit (POOLS 2: a base).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CommitIds {
    pub generation: u64,
    pub id: u64,
    pub parent: u64,
    /// Effective `trees_id`s.
    pub trees: u64,
    pub parent_trees: u64,
}

/// What became of a slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotPut {
    /// Every member that it calls current has it in both rings.
    Done,
    /// It may be on some of them, but another one with the same trees has to follow
    /// before the commit is done.
    Again,
    /// Nobody knows whether the next mount finds it: no more changes until then.
    Lost,
    /// The same, and only because memory was missing.
    NoMemory,
}

/// What the store asks a pool, besides reading and writing blocks.
pub trait PoolHooks {
    /// The label of a member. Volume uuid and group size are the same on all.
    fn label(&self) -> Label;
    /// The slot that the pool was opened with (POOLS 5).
    fn opened_slot(&self) -> &[u8; BLOCK_SIZE];
    /// Generation of a newer one that is damaged.
    fn damaged_head(&self) -> Option<u64>;
    /// The trees of that one are damaged: go back to the one before (POOLS 5,
    /// step 4). `false`: there is none. Nothing may be written then.
    fn older_slot(&mut self) -> Result<bool>;
    /// Members that a session uses, in the order of their numbers.
    fn device_uuids(&self) -> Vec<[u8; 16]>;

    /// How many rings can be read, and place `place` of one of them. All slots there
    /// are of the line of the head.
    fn rings(&self) -> usize;
    fn read_ring(&self, ring: usize, place: u64, buf: &mut [u8; BLOCK_SIZE]) -> DevResult<()>;

    /// The members that count as good: number and blocks; and a block of the `i`-th.
    fn devices(&self) -> Vec<(u16, u64)>;
    fn read_device(&self, i: usize, b: u64, buf: &mut [u8; BLOCK_SIZE]) -> DevResult<()>;
    /// What is wrong with the items of the device tree under `slot`. `made`: chunks
    /// that are mapped, but not in it, because their transaction is still open.
    fn check(
        &self,
        slot: &[u8; BLOCK_SIZE],
        items: &[(Key, Vec<u8>)],
        made: &[ChunkItem],
    ) -> Vec<String>;

    /// A device that is explained only for now, and is to get a `GONE` item before
    /// anything else is changed (POOLS 5); `stranger_known`: it has it.
    fn stranger(&self) -> Option<Stranger>;
    fn stranger_known(&mut self);

    /// Before anything else is written in a session: the opened slot goes to all
    /// current members. Whether another slot must follow at once (the fence).
    fn begin(&mut self) -> Result<bool>;
    /// After that: bad copies of slots and labels are made again. Gives the greatest
    /// `may_come_back` of the places that take none.
    fn mend(&mut self) -> Result<u64>;
    /// Whether metadata has a place where nothing new is missing (POOLS 5.2). `soon`:
    /// count members whose rebuild can begin.
    fn metadata_writable(&self, soon: bool) -> bool;
    /// The first member that is here and behind. Its rebuild begins with two commits
    /// of slots: before the first one `begin_rebuild`, before the second one
    /// `name_slot` with what the first one was, and after it `first_slot`. `false`:
    /// again from the start.
    fn behind(&self) -> Option<usize>;
    fn begin_rebuild(&mut self, m: usize);
    fn name_slot(&mut self, m: usize, id: u64);
    fn first_slot(&mut self, m: usize, slot: &[u8; BLOCK_SIZE]) -> Result<bool>;
    /// It failed too often.
    fn cannot_rebuild(&mut self, m: usize);
    /// Whether the member record has to change.
    fn wants_slot(&self) -> bool;
    /// Bring the records of the next slot up to date. `last`: the slot before.
    fn next_records(&mut self, last: &CommitIds, records: &mut Records) -> Result<()>;
    /// Write a slot to the members (POOLS 4, steps 2 to 4).
    fn put_slot(&mut self, slot: &[u8; BLOCK_SIZE]) -> SlotPut;

    /// All chunks, and the ranges where nothing new may be put (POOLS 7).
    fn chunk_list(&self) -> Vec<ChunkItem>;
    fn blocked(&self) -> Vec<(u64, u64)>;
    /// `blocked`, if it has changed since the last call.
    fn newly_blocked(&mut self) -> Option<Vec<(u64, u64)>>;
    /// The next transaction changes the device tree only, and may use every chunk that
    /// can be read (POOLS 7); or it is over.
    fn device_tree_only(&mut self, on: bool);
    /// The chunks on members that are being removed can take new blocks, or cannot any
    /// more. Returns whether that changes anything.
    fn use_leaving(&mut self, on: bool) -> bool;

    /// Nothing has changed what may be written since `newly_blocked`.
    #[cfg(test)]
    fn test_is_settled(&self) -> bool;
    /// Plan a chunk for allocation mode `mode` and map it at once: (start, length,
    /// value of the item). `None`: no place. One for the device tree is in record 17
    /// from the next slot on.
    fn grow_chunk(&mut self, mode: usize) -> Option<(u64, u64, Vec<u8>)>;
    /// Blocks of file data that `grow_chunk` could still map.
    fn growable(&self) -> u64;
    /// Take back a chunk of `grow_chunk` whose transaction did not commit.
    fn drop_chunk(&mut self, logical: u64);
}
