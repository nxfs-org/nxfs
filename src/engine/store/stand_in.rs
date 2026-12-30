// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! What repair needs to build a damaged inner node of a plain tree again
//! (REPAIR 4.1).

use core::cell::Cell;

use super::*;
use crate::format::node::{Expect as OnDisk, Limits, NodeRef, Tree};

impl<D: BlockDevice> Store<D> {
    /// The plain node of `owner` that `ptr` means, with the limits in its own header,
    /// as no parent is known. `None`: it is damaged.
    pub(crate) fn node_without_parent(&self, owner: u64, ptr: TreePtr) -> Result<Option<Node>> {
        let expect = OnDisk {
            volume_uuid: self.label.volume_uuid,
            tree: Tree::Plain(owner),
            ptr,
            limits: Some(Limits::ALL),
            later: self.later,
        };
        let found = Cell::new(None);
        let r = self.look_at(ptr.block, |b| {
            let node = NodeRef::parse(b, &expect)?;
            if node.owner() != owner {
                return Err(NxfsError::Corrupted);
            }
            let Limits { low, high } = node.limits();
            let high = (high != Key::NO_LIMIT).then_some(high);
            let exp = Expect::child(owner, ptr, low, high);
            found.set(Some(Node::of(&node, &exp)?));
            Ok(())
        });
        match r {
            Ok(()) => Ok(found.take()),
            Err(NxfsError::Corrupted | NxfsError::NotSupported) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Write the node that `ptr` means where it stood. `b` must have its CRC: then these
    /// are the bytes that were there, and nothing else on the volume changes. `false`:
    /// the device does not take them.
    pub(crate) fn put_back_node(&mut self, ptr: &TreePtr, b: &[u8; BLOCK]) -> Result<bool> {
        if self.read_only || self.txn.is_some() || !crate::format::node::is_the_copy(b, ptr) {
            return Err(NxfsError::Invalid);
        }
        let r = self.write_raw(ptr.block, b);
        if r.is_ok()
            && let Err(e) = self.dev.flush()
        {
            // (What was written, now or before, may never get there.)
            self.needs_remount = true;
            return Err(device_error(e));
        }
        match r.and_then(|()| self.look_at(ptr.block, |b| proves(b, ptr))) {
            Err(NxfsError::NoMem) => Err(NxfsError::NoMem),
            r => Ok(r.is_ok()),
        }
    }

    /// From now on, and until `forget_stand_ins`, `n` is read where `ptr` leads to a
    /// damaged node. Only for reading: a change of the tree fails there.
    pub(crate) fn set_stand_in(&mut self, ptr: TreePtr, n: Node) {
        self.stand_ins.insert(ptr.block, (ptr, n));
    }

    pub(crate) fn stand_in_blocks(&self) -> BTreeSet<u64> {
        self.stand_ins.keys().copied().collect()
    }

    pub(crate) fn forget_stand_ins(&mut self) {
        self.stand_ins.clear();
    }

    /// The one for `exp`, with the limits that its parent gives it.
    pub(super) fn stand_in_for(&self, exp: &Expect) -> Result<Option<HeldNode>> {
        let Some((ptr, n)) = self.stand_ins.get(&exp.block) else {
            return Ok(None);
        };
        let same = ptr.same_node(&exp.ptr()) && ptr.crc == exp.crc;
        if !same || !exp.may_have_node_of(n.sort, n.owner) {
            return Ok(None);
        }
        let mut n = n.try_clone()?;
        n.set_limits(exp.low, exp.high);
        Ok(Some(n))
    }
}

fn proves(b: &[u8; BLOCK], ptr: &TreePtr) -> Result<()> {
    match crate::format::node::is_the_copy(b, ptr) {
        true => Ok(()),
        false => Err(NxfsError::Corrupted),
    }
}
