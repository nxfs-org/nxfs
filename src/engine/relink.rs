// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! For tests that change nodes behind the engine's back. A pointer has the CRC
//! of its node, so a changed node is refused before anything in it is looked
//! at. `relink` gives the changed nodes to their parents again, up to the
//! commit slots: then only what is *in* a node can still tell that it is wrong.

use alloc::collections::BTreeMap;

use super::format::*;
use super::node::{HEADER_LEN, INTERNAL_ENTRY, LEAF_ENTRY, NODE_MAGIC};
use crate::format::node::is_the_copy;
use crate::format::registry::SALVAGE;
use crate::format::slot::SLOT_MAGIC;
use crate::storage::crc32c;

/// A device, seen by `relink`.
pub(crate) trait Blocks {
    fn get(&mut self, block: u64) -> Option<[u8; BLOCK]>;
    fn set(&mut self, block: u64, b: &[u8; BLOCK]);
}

/// Where the slot has the pointers to the root, extent, group and device tree.
const SLOT_POINTERS: [usize; 4] = [144, 168, 192, 216];

/// Every pointer below the commit slots in the blocks `slots` gets the CRC of
/// its node, if that is right in itself. Other nodes and slots stay damaged.
pub(crate) fn relink(dev: &mut dyn Blocks, slots: &[u64]) {
    let mut seen = BTreeMap::new();
    for &at in slots {
        let Some(mut b) = dev.get(at) else { continue };
        if b[..8] != SLOT_MAGIC || get_u32(&b, BLOCK - 4) != crc32c(&b[..BLOCK - 4]) {
            continue;
        }
        let mut changed = false;
        for p in SLOT_POINTERS {
            changed |= link(dev, &mut b[p..p + PTR_LEN], &mut seen, 0);
        }
        if changed {
            let c = crc32c(&b[..BLOCK - 4]);
            put_u32(&mut b, BLOCK - 4, c);
            dev.set(at, &b);
        }
    }
}

/// Changes every good slot of a volume of `total` blocks, as another version may
/// have written it.
#[cfg(test)]
pub(crate) fn change_slots(dev: &mut dyn Blocks, total: u64, change: &dyn Fn(&mut [u8; BLOCK])) {
    for at in (0..RING_SLOTS).flat_map(|i| slot_blocks(total, i)) {
        let Some(mut b) = dev.get(at) else { continue };
        if b[..8] == SLOT_MAGIC && get_u32(&b, BLOCK - 4) == crc32c(&b[..BLOCK - 4]) {
            change(&mut b);
            crate::format::slot::seal_slot(&mut b);
            dev.set(at, &b);
        }
    }
}

/// Renews the CRC in one pointer; whether it is another one now.
fn link(
    dev: &mut dyn Blocks,
    ptr: &mut [u8],
    seen: &mut BTreeMap<u64, Option<u32>>,
    depth: u8,
) -> bool {
    let Ok(mut p) = TreePtr::decode(ptr) else {
        return false;
    };
    if p.is_none() || p.kind != NODE_PLAIN || depth > 2 * MAX_TREE_DEPTH {
        return false;
    }
    match node(dev, p.block, seen, depth) {
        Some(crc) if crc != p.crc => {
            p.crc = crc;
            p.encode(ptr);
            true
        }
        _ => false,
    }
}

/// The CRC of the node in `block`, after the pointers in it were renewed.
fn node(
    dev: &mut dyn Blocks,
    block: u64,
    seen: &mut BTreeMap<u64, Option<u32>>,
    depth: u8,
) -> Option<u32> {
    if let Some(&crc) = seen.get(&block) {
        return crc;
    }
    let mut b = dev.get(block)?;
    let mut crc = get_u32(&b, 4);
    let itself = TreePtr {
        crc,
        ..TreePtr::NONE
    };
    if b[..4] != NODE_MAGIC || !is_the_copy(&b, &itself) {
        seen.insert(block, None);
        return None;
    }
    // (A cycle ends here.)
    seen.insert(block, Some(crc));
    let mut changed = false;
    let count = usize::from(get_u16(&b, 52));
    if b[48] > 0 {
        for i in 0..count {
            let at = HEADER_LEN + i * INTERNAL_ENTRY + KEY_LEN;
            if at + PTR_LEN <= BLOCK {
                changed |= link(dev, &mut b[at..at + PTR_LEN], seen, depth + 1);
            }
        }
    } else if get_u64(&b, 32) == ROOT_TREE {
        for i in 0..count {
            let at = HEADER_LEN + i * LEAF_ENTRY;
            if at + LEAF_ENTRY > BLOCK {
                break;
            }
            let from = usize::from(get_u16(&b, at + KEY_LEN));
            if [T_ROOT_ITEM, T_SUBVOL, SALVAGE].contains(&b[at + 8])
                && from + TAGGED_PTR_LEN <= BLOCK
            {
                changed |= link(dev, &mut b[from..from + PTR_LEN], seen, depth + 1);
            }
            // (Its second pointer is that of the old tree.)
            let from = from + TAGGED_PTR_LEN;
            if b[at + 8] == SALVAGE && from + TAGGED_PTR_LEN <= BLOCK {
                changed |= link(dev, &mut b[from..from + PTR_LEN], seen, depth + 1);
            }
        }
    }
    if changed {
        crc = crate::format::node::seal_node(&mut b);
        seen.insert(block, Some(crc));
        dev.set(block, &b);
    }
    Some(crc)
}

impl Blocks for crate::storage::MemoryDisk {
    fn get(&mut self, block: u64) -> Option<[u8; BLOCK]> {
        use crate::storage::BlockDevice;
        let mut b = [0; BLOCK];
        self.read_block(block, &mut b).ok().map(|()| b)
    }
    fn set(&mut self, block: u64, b: &[u8; BLOCK]) {
        use crate::storage::BlockDevice;
        self.write_block(block, b).expect("test device");
    }
}

/// `relink` for a volume on one device of `total` blocks.
pub(crate) fn relink_disk(dev: &mut dyn Blocks, total: u64) {
    let slots: alloc::vec::Vec<u64> = (0..RING_SLOTS)
        .flat_map(|i| slot_blocks(total, i))
        .collect();
    relink(dev, &slots);
}
