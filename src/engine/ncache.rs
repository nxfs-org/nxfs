// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! The store's node cache and read scratch, kept behind one cell so the
//! B-tree read path can take `&self` (shared-reads design, step 1).
//!
//! Without the `shared-reads` feature the cell is a `RefCell`-free `Cell`: no
//! locking, and `&mut Store` callers reach the contents with `get_mut` at no
//! cost. With the feature (hosted builds only) it is a `Mutex`, so several
//! readers holding `&Store` may run at once; the lock is held only for map
//! operations, never across a device read or a caller's closure.
//!
//! All cache allocations are fallible: [`NodeArc::try_new`] returns
//! `Err(NxfsError::NoMem)` on OOM, and [`NodeCache::put`] never aborts if its
//! hash table cannot grow (it evicts to make a slot or skips caching). This
//! keeps the read paths of the Linux kernel module (`kmod/linux`) free of
//! the global allocation-error handler; hosted and NexOS builds use the same
//! code.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::alloc::Layout;
use core::ops::Deref;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicUsize, Ordering, fence};

use super::fallible::{no_mem, try_boxed_zero_block};
use super::format::{BLOCK, TreePtr};
use super::node::{HeldNode, Node};
use crate::error::{NxfsError, Result};

struct NodeArcInner {
    strong: AtomicUsize,
    value: HeldNode,
}

/// Fallible reference-counted pointer to a cached B-tree [`Node`] (an
/// `Arc<Node>` whose allocation reports `NoMem` instead of aborting).
pub(crate) struct NodeArc(NonNull<NodeArcInner>);

// SAFETY: `Node` owns all its data (`Send + Sync`), and the strong count uses
// atomic Release/Acquire synchronization on drop.
unsafe impl Send for NodeArc {}
// SAFETY: same as above.
unsafe impl Sync for NodeArc {}

impl NodeArc {
    pub(crate) fn try_new(value: impl Into<HeldNode>) -> Result<Self> {
        Self::try_new_optional(value).ok_or_else(no_mem)
    }

    /// For the cache alone, which can do without: a failure is not counted as a
    /// lack of memory (`fallible`).
    pub(crate) fn try_new_optional(value: impl Into<HeldNode>) -> Option<Self> {
        let value = value.into();
        let layout = Layout::new::<NodeArcInner>();
        if super::fallible::refused() {
            return None;
        }
        // SAFETY: `NodeArcInner` has non-zero size.
        let raw = unsafe { alloc::alloc::alloc(layout) }.cast::<NodeArcInner>();
        let ptr = NonNull::new(raw)?;
        // SAFETY: `ptr` is aligned and came from the global allocator with `layout`.
        unsafe {
            ptr.as_ptr().write(NodeArcInner {
                strong: AtomicUsize::new(1),
                value,
            });
        }
        Some(Self(ptr))
    }

    #[cfg(test)]
    pub(crate) fn strong_count(this: &Self) -> usize {
        // SAFETY: `this.0` is live for `&Self`.
        unsafe { this.0.as_ref() }.strong.load(Ordering::Acquire)
    }

    /// The node, moved out if this is the only reference, otherwise a
    /// fallible deep copy (as `Arc::unwrap_or_clone`).
    pub(crate) fn try_unwrap_or_clone(this: Self) -> Result<HeldNode> {
        // SAFETY: `this.0` is live while `this` exists.
        let inner = unsafe { this.0.as_ref() };
        if inner
            .strong
            .compare_exchange(1, 0, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            let ptr = this.0.as_ptr();
            core::mem::forget(this);
            // SAFETY: sole strong reference transferred; read `value` out and
            // free the backing allocation without dropping it.
            let node = unsafe { core::ptr::read(&raw const (*ptr).value) };
            // SAFETY: `ptr` came from `alloc` with `Layout::new::<NodeArcInner>()`.
            unsafe { alloc::alloc::dealloc(ptr.cast::<u8>(), Layout::new::<NodeArcInner>()) };
            return Ok(node);
        }
        inner.value.try_clone()
    }
}

impl Clone for NodeArc {
    fn clone(&self) -> Self {
        // SAFETY: `self.0` is live for `&self`.
        let prev = unsafe { self.0.as_ref() }
            .strong
            .fetch_add(1, Ordering::Relaxed);
        assert!(prev <= isize::MAX as usize, "NodeArc refcount overflow");
        Self(self.0)
    }
}

impl Deref for NodeArc {
    type Target = Node;

    #[inline]
    fn deref(&self) -> &Node {
        // SAFETY: `self.0` is live for `&self`.
        &unsafe { self.0.as_ref() }.value
    }
}

impl Drop for NodeArc {
    fn drop(&mut self) {
        // SAFETY: `self.0` is live until the last strong reference drops.
        if unsafe { self.0.as_ref() }
            .strong
            .fetch_sub(1, Ordering::Release)
            != 1
        {
            return;
        }
        fence(Ordering::Acquire);
        let ptr = self.0.as_ptr();
        // SAFETY: last reference; Release/Acquire synchronizes prior reads.
        unsafe {
            core::ptr::drop_in_place(&raw mut (*ptr).value);
            alloc::alloc::dealloc(ptr.cast::<u8>(), Layout::new::<NodeArcInner>());
        }
    }
}

/// Overwrite a decrypted node that is not kept (`HeldNode` does it by itself).
pub(crate) fn zeroize_node_plaintext(node: &mut Node) {
    node.wipe();
}

/// Which node on the disk a cached one is: the pointer to it, but for `fill`,
/// and whether it was seen to have no limits of its own, as a root must.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Origin {
    pub(crate) ptr: TreePtr,
    pub(crate) as_root: bool,
}

/// One cached clean node, and the heap bytes counted for it.
pub(crate) struct CacheEntry {
    origin: Origin,
    pub(crate) node: NodeArc,
    pub(crate) size: usize,
    /// Read since it was cached or last passed over by `evict_one`.
    used: bool,
}

impl CacheEntry {
    fn block(&self) -> u64 {
        self.origin.ptr.block
    }
}

/// Clean nodes by block in an open-addressed table (linear probing,
/// backward-shift deletion; grown fallibly), evicted by second chance
/// (`evict_one`).
pub(crate) struct NodeCache {
    slots: Vec<Option<CacheEntry>>,
    count: usize,
    /// Slot where the next eviction starts looking.
    evict_hand: usize,
    /// Nodes and heap bytes taken out to be changed (`take`). Their room is
    /// kept for the new versions, which come in at the commit; otherwise
    /// leaves read meanwhile would fill it and push those out again.
    pub(crate) out: (usize, usize),
    /// Capacity in nodes (`set_cache_limit`; 0 disables the cache).
    pub(crate) limit: usize,
    /// Capacity in heap bytes (`usize::MAX`: no byte limit).
    pub(crate) bytes_limit: usize,
    /// Heap bytes held now (sum of `Node::heap_bytes`).
    pub(crate) bytes: usize,
    /// The one block scratch: node reads, commit-slot and node writes.
    /// `None` only while a shared reader has it out; a concurrent reader
    /// then uses a block of its own.
    scratch: Option<Box<[u8; BLOCK]>>,
    /// Reads served from another copy (pool mirrors) after a failed check.
    pub(crate) corrected_reads: u64,
    /// The last node that could not be read, although nothing says that it is
    /// damaged: the device failed, or memory was short.
    pub(crate) unread: Option<(u64, NxfsError)>,
    /// The last bad blocks that reads met, and whether `take_fault` gave them out.
    faults: Vec<(Fault, bool)>,
}

/// How many bad blocks are remembered.
const MAX_FAULTS: usize = 16;

/// A bad block that a read met (`Volume::take_fault`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fault {
    pub block: u64,
    /// The block is a node of this tree. `None`: it has data of a file.
    pub tree: Option<u64>,
    /// `None`: another copy was good, and the read got that. `Io`: the device could not
    /// read every copy. `Corrupted`: all were read, and none is right.
    pub error: Option<NxfsError>,
}

impl core::fmt::Display for Fault {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "block {}, ", self.block)?;
        match self.tree {
            Some(tree) => write!(f, "a node of tree {tree}, ")?,
            None => write!(f, "data of a file, ")?,
        }
        f.write_str(match self.error {
            None => "has a bad copy; another one was read",
            Some(NxfsError::Io) => "cannot be read",
            Some(_) => "is damaged",
        })
    }
}

impl Default for NodeCache {
    /// An empty, disabled cache with no scratch (allocates nothing); only
    /// seen while `Cell::with` has the real one out.
    fn default() -> Self {
        NodeCache {
            slots: Vec::new(),
            count: 0,
            evict_hand: 0,
            out: (0, 0),
            limit: 0,
            bytes_limit: 0,
            bytes: 0,
            scratch: None,
            corrected_reads: 0,
            unread: None,
            faults: Vec::new(),
        }
    }
}

pub(crate) fn boxed_zero_block() -> Box<[u8; BLOCK]> {
    super::fallible::alloc_zero_block().expect("fixed block allocation length")
}

impl NodeCache {
    #[inline]
    fn slot_index(block: u64, mask: usize) -> usize {
        ((block.wrapping_mul(0x9e37_79b9_7f4a_7c15)) >> 32) as usize & mask
    }

    pub(crate) fn new(limit: usize, bytes_limit: usize) -> Self {
        NodeCache {
            limit,
            bytes_limit,
            scratch: Some(boxed_zero_block()),
            ..NodeCache::default()
        }
    }

    pub(crate) fn try_new(limit: usize, bytes_limit: usize) -> Result<Self> {
        Ok(NodeCache {
            limit,
            bytes_limit,
            scratch: Some(try_boxed_zero_block()?),
            ..NodeCache::default()
        })
    }

    /// Cached nodes.
    pub(crate) fn len(&self) -> usize {
        self.count
    }

    /// The scratch block, for callers holding `&mut Store`.
    pub(crate) fn scratch(&mut self) -> &mut [u8; BLOCK] {
        self.scratch.get_or_insert_with(boxed_zero_block)
    }

    /// Take the scratch out for a read done without the cell borrowed.
    pub(crate) fn try_take_scratch(&mut self) -> Result<Box<[u8; BLOCK]>> {
        match self.scratch.take() {
            Some(b) => Ok(b),
            None => try_boxed_zero_block(),
        }
    }

    /// Remember why the node at `block` could not be read.
    pub(crate) fn note_unread(&mut self, block: u64, e: NxfsError) {
        if matches!(e, NxfsError::Io | NxfsError::NoSpace | NxfsError::NoMem) {
            self.unread = Some((block, e));
        }
    }

    /// A read got its block from another copy than the first one.
    pub(crate) fn note_corrected(&mut self, block: u64, tree: Option<u64>) {
        self.corrected_reads += 1;
        self.note_fault(block, tree, None);
    }

    /// A read of `block` ended with `e`.
    pub(crate) fn note_bad(&mut self, block: u64, tree: Option<u64>, e: NxfsError) {
        if matches!(e, NxfsError::Io | NxfsError::Corrupted) {
            self.note_fault(block, tree, Some(e));
        }
    }

    /// (Each block once, as long as it is remembered: a program may try it for ever.)
    fn note_fault(&mut self, block: u64, tree: Option<u64>, error: Option<NxfsError>) {
        let fault = Fault { block, tree, error };
        if self.faults.iter().any(|(f, _)| *f == fault) {
            return;
        }
        if self.faults.len() >= MAX_FAULTS {
            let Some(old) = self.faults.iter().position(|&(_, given)| given) else {
                return;
            };
            self.faults.remove(old);
        }
        if self.faults.try_reserve(1).is_ok() {
            self.faults.push((fault, false));
        }
    }

    pub(crate) fn take_fault(&mut self) -> Option<Fault> {
        let (fault, given) = self.faults.iter_mut().find(|(_, given)| !given)?;
        *given = true;
        Some(*fault)
    }

    /// Return a scratch taken with `try_take_scratch` (a second one is dropped).
    pub(crate) fn put_scratch(&mut self, b: Box<[u8; BLOCK]>) {
        if self.scratch.is_none() {
            self.scratch = Some(b);
        }
    }

    /// Slot holding `block`, if cached.
    fn find(&self, block: u64) -> Option<usize> {
        if self.slots.is_empty() {
            return None;
        }
        let mask = self.slots.len() - 1;
        let mut idx = Self::slot_index(block, mask);
        for _ in 0..self.slots.len() {
            match &self.slots[idx] {
                Some(e) if e.block() == block => return Some(idx),
                Some(_) => idx = (idx + 1) & mask,
                None => return None,
            }
        }
        None
    }

    /// The cached node at `block`. Whether it is the one that is meant, the
    /// caller asks.
    pub(crate) fn get(&mut self, block: u64) -> Option<(Origin, NodeArc)> {
        let idx = self.find(block)?;
        let e = self.slots[idx].as_mut()?;
        e.used = true;
        Some((e.origin, NodeArc::clone(&e.node)))
    }

    /// Read-only lookup at `block` without touching `used` or mutating the cache.
    pub(crate) fn peek(&self, block: u64) -> Option<(Origin, NodeArc)> {
        let idx = self.find(block)?;
        let e = self.slots[idx].as_ref()?;
        Some((e.origin, NodeArc::clone(&e.node)))
    }

    /// Is `block` cached? Does not count as a use.
    pub(crate) fn has(&self, block: u64) -> bool {
        self.find(block).is_some()
    }

    /// Double the table (or make the first 4 slots). False if the
    /// allocation fails; the table is unchanged then.
    fn try_grow(&mut self) -> bool {
        let new_cap = if self.slots.is_empty() {
            4
        } else {
            match self.slots.len().checked_mul(2) {
                Some(c) => c,
                None => return false,
            }
        };
        let mut next: Vec<Option<CacheEntry>> = Vec::new();
        if next.try_reserve_exact(new_cap).is_err() {
            return false;
        }
        for _ in 0..new_cap {
            next.push(None);
        }
        let mask = new_cap - 1;
        for entry in self.slots.drain(..).flatten() {
            let mut idx = Self::slot_index(entry.block(), mask);
            while next[idx].is_some() {
                idx = (idx + 1) & mask;
            }
            next[idx] = Some(entry);
        }
        self.slots = next;
        self.evict_hand = 0;
        true
    }

    /// Keep a clean node, within both caps: entries are evicted until it
    /// fits (never more than `limit` nodes or `bytes_limit` bytes, counting
    /// the room kept for nodes being changed; a node larger than that is not
    /// cached; a cap of 0 disables it). If the table cannot grow, a slot is
    /// made by eviction or the node is not cached: nothing here aborts.
    pub(crate) fn put(&mut self, origin: Origin, node: NodeArc) {
        let block = origin.ptr.block;
        if self.limit == 0 {
            return;
        }
        self.remove(block);
        let size = node.heap_bytes();
        // At most half, so that a long batch still has a cache.
        let nodes = self.count + self.out.0.min(self.limit / 2);
        let mut over = (nodes + 1).saturating_sub(self.limit);
        let kept = self.out.1.min(self.bytes_limit / 2);
        if size.saturating_add(kept) > self.bytes_limit {
            return; // would not fit into an empty cache either
        }
        while over > 0 || self.bytes.saturating_add(size + kept) > self.bytes_limit {
            if !self.evict_one() {
                return;
            }
            over = over.saturating_sub(1);
        }
        // Load factor at most 3/4; when the table cannot grow, the entry
        // still goes in while one slot stays empty (probe termination).
        if (self.slots.is_empty() || (self.count + 1) * 4 > self.slots.len() * 3)
            && !self.try_grow()
            && (self.slots.is_empty()
                || (self.count + 1 >= self.slots.len()
                    && (!self.evict_one() || self.count + 1 >= self.slots.len())))
        {
            return;
        }
        let mask = self.slots.len() - 1;
        let mut idx = Self::slot_index(block, mask);
        while self.slots[idx].is_some() {
            idx = (idx + 1) & mask;
        }
        self.slots[idx] = Some(CacheEntry {
            origin,
            // Every call that needs a leaf goes through the inner nodes.
            used: !node.is_leaf(),
            node,
            size,
        });
        self.count += 1;
        self.bytes += size;
    }

    pub(crate) fn clear(&mut self) {
        for slot in &mut self.slots {
            *slot = None;
        }
        self.count = 0;
        self.bytes = 0;
        self.evict_hand = 0;
        self.unread = None;
    }

    /// Remove `block`'s entry and return it. Backward-shift deletion keeps
    /// linear-probe chains intact without tombstones.
    fn take_entry(&mut self, block: u64) -> Option<CacheEntry> {
        let idx = self.find(block)?;
        let removed = self.slots[idx].take()?;
        self.bytes = self.bytes.saturating_sub(removed.size);
        self.count = self.count.saturating_sub(1);
        let mask = self.slots.len() - 1;
        let mut hole = idx;
        let mut cur = (hole + 1) & mask;
        while let Some(e) = &self.slots[cur] {
            let home = Self::slot_index(e.block(), mask);
            let dist_cur = cur.wrapping_sub(home) & mask;
            let dist_hole = hole.wrapping_sub(home) & mask;
            if dist_hole < dist_cur {
                self.slots[hole] = self.slots[cur].take();
                hole = cur;
            }
            cur = (cur + 1) & mask;
        }
        Some(removed)
    }

    /// Take a node out to change it.
    pub(crate) fn take(&mut self, block: u64) -> Option<(Origin, NodeArc)> {
        let e = self.take_entry(block)?;
        self.keep_room(e.size);
        Some((e.origin, e.node))
    }

    /// Keep room for the new version of a node that is being changed.
    pub(crate) fn keep_room(&mut self, size: usize) {
        self.out.0 += 1;
        self.out.1 = self.out.1.saturating_add(size);
    }

    /// The transaction is over: its new versions can come in.
    pub(crate) fn free_room(&mut self) {
        self.out = (0, 0);
    }

    pub(crate) fn remove(&mut self, block: u64) {
        drop(self.take_entry(block));
    }

    /// Remove every cached entry with block in `[start, end)`.
    pub(crate) fn remove_range(&mut self, start: u64, end: u64) {
        if self.count == 0 || start >= end {
            return;
        }
        // Per-block removal costs the range; a slot scan costs the table:
        // take the cheaper one.
        if end - start <= self.slots.len() as u64 {
            for b in start..end {
                self.remove(b);
            }
            return;
        }
        self.remove_where(|e| (start..end).contains(&e.block()));
    }

    /// Evict every cached node owned by `owner` (used when locking an
    /// encrypted root so no decrypted plaintext remains cached).
    pub(crate) fn evict_owner(&mut self, owner: u64) {
        self.remove_where(|e| e.node.owner == owner);
    }

    /// Remove every entry matching `pred` by one slot scan (nothing is
    /// allocated). An entry shifted back into the slot just
    /// emptied is examined next; entries shifted from a wrapped chain may
    /// be examined twice, which is harmless.
    fn remove_where(&mut self, pred: impl Fn(&CacheEntry) -> bool) {
        let mut i = 0;
        while i < self.slots.len() {
            if let Some(e) = &self.slots[i]
                && pred(e)
            {
                let block = e.block();
                self.remove(block);
                if self.slots[i].is_some() {
                    continue;
                }
            }
            i += 1;
        }
    }

    /// Evict one entry; false if the cache is empty. Second chance: going
    /// round the slots, an entry read since the last pass is kept once more.
    /// So the tree nodes most calls go through stay, and the leaves of a
    /// scan leave. (Evicting the lowest block instead threw a root out on
    /// every miss when it was the lowest block cached.)
    pub(crate) fn evict_one(&mut self) -> bool {
        if self.count == 0 || self.slots.is_empty() {
            return false;
        }
        let mask = self.slots.len() - 1;
        let mut idx = self.evict_hand & mask;
        // Two rounds at most: the first may only clear `used` flags.
        for _ in 0..self.slots.len().saturating_mul(2) {
            if let Some(e) = &mut self.slots[idx] {
                if e.used {
                    e.used = false;
                } else {
                    let block = e.block();
                    self.remove(block);
                    // The slot may now hold an entry shifted back from
                    // further on, not yet passed this round: look there next.
                    self.evict_hand = idx;
                    return true;
                }
            }
            idx = (idx + 1) & mask;
        }
        false
    }

    /// Evict up to `nr` clean nodes without allocating; returns how many were
    /// evicted. Frees the slot table when the cache becomes empty.
    pub(crate) fn shrink(&mut self, nr: usize) -> usize {
        let mut freed = 0;
        while freed < nr && self.evict_one() {
            freed += 1;
        }
        if self.count == 0 && !self.slots.is_empty() {
            self.slots = Vec::new();
            self.evict_hand = 0;
        }
        freed
    }

    pub(crate) fn set_limit(&mut self, n: usize) {
        self.limit = n;
        while self.count > n {
            if !self.evict_one() {
                break;
            }
        }
        if n == 0 {
            self.slots = Vec::new();
            self.evict_hand = 0;
        }
    }

    pub(crate) fn set_bytes_limit(&mut self, n: usize) {
        self.bytes_limit = n;
        while self.bytes > n {
            if !self.evict_one() {
                break;
            }
        }
        if self.count == 0 && n < core::mem::size_of::<Node>() {
            self.slots = Vec::new();
            self.evict_hand = 0;
        }
    }

    /// No cached node is held anywhere else (on the `&mut` path no `NodeArc`
    /// outlives the call, so `bytes` counts every cached node's heap).
    #[cfg(test)]
    pub(crate) fn unshared(&self) -> bool {
        let mut cached = self.slots.iter().flatten();
        cached.all(|entry| NodeArc::strong_count(&entry.node) == 1)
    }

    #[cfg(test)]
    pub(crate) fn accounting_ok(&self) -> bool {
        let mut seen = 0usize;
        let mut sum = 0usize;
        for e in self.slots.iter().flatten() {
            if e.node.heap_bytes() != e.size {
                return false;
            }
            seen += 1;
            sum += e.size;
        }
        seen == self.count && sum == self.bytes
    }
}

/// Interior cell around the cache. Without `shared-reads` it is a plain
/// `core::cell::Cell`: `with` moves the contents out, runs `f`, and moves
/// them back, so there is no lock, no borrow flag and nothing that can
/// panic (a re-entrant call would only see an empty cache). With the
/// feature (hosted builds) it is a `Mutex`; a poisoned mutex is recovered,
/// as every update leaves the cache consistent before any call that could
/// panic.
#[cfg(not(feature = "shared-reads"))]
pub(crate) struct Cell<T: Default>(core::cell::Cell<T>);
#[cfg(feature = "shared-reads")]
pub(crate) struct Cell<T: Default>(std::sync::Mutex<T>);

impl<T: Default> Cell<T> {
    pub(crate) fn new(v: T) -> Self {
        #[cfg(not(feature = "shared-reads"))]
        {
            Cell(core::cell::Cell::new(v))
        }
        #[cfg(feature = "shared-reads")]
        {
            Cell(std::sync::Mutex::new(v))
        }
    }

    /// Run `f` with the contents; `f` must not re-enter the cell.
    #[inline]
    pub(crate) fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        #[cfg(not(feature = "shared-reads"))]
        {
            let mut v = self.0.take();
            let r = f(&mut v);
            self.0.set(v);
            r
        }
        #[cfg(feature = "shared-reads")]
        {
            f(&mut self.0.lock().unwrap_or_else(|p| p.into_inner()))
        }
    }

    /// The contents, through exclusive access (no lock).
    #[inline]
    pub(crate) fn get_mut(&mut self) -> &mut T {
        #[cfg(not(feature = "shared-reads"))]
        {
            self.0.get_mut()
        }
        #[cfg(feature = "shared-reads")]
        {
            self.0.get_mut().unwrap_or_else(|p| p.into_inner())
        }
    }
}
