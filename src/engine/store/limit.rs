// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! How many blocks a commit can take at most, and how many must stay free so
//! that a full volume can always be emptied (docs/v1/SPACE.md 3 to 5). Only
//! numbers here; `room.rs` puts those of the volume in.

/// The largest number of levels that `i` insertions add to a tree.
pub(super) fn levels(i: u64, encrypted: bool) -> u64 {
    let mut most: u64 = if encrypted { 68 } else { 96 };
    if i == 0 {
        return 0;
    }
    let mut e = 1;
    while i > most {
        most = most.saturating_mul(8);
        e += 1;
    }
    e
}

/// The most new nodes that `k` changes make in a tree of `h` levels (0: there
/// is none yet), `i` of them insertions. `nodes`: how many it has, if known.
pub(super) fn new_nodes(h: u64, nodes: Option<u64>, k: u64, i: u64) -> u64 {
    let copied = match h {
        0 | 1 => k.min(h),
        _ => k.saturating_mul(h),
    };
    // (A tree that does not exist yet first gets an empty leaf.)
    let split = i.saturating_mul(h.max(1) + 1);
    copied.min(nodes.unwrap_or(u64::MAX)).saturating_add(split)
}

/// The same in the extent tree or the device tree, where small neighbours are
/// always joined.
pub(super) fn new_nodes_joined(h: u64, nodes: u64, k: u64, i: u64) -> u64 {
    let split = i.saturating_mul(h.max(1) + 1);
    k.saturating_mul(joins(h)).min(nodes).saturating_add(split)
}

/// The most nodes that one change copies in a tree of `h` levels where small
/// neighbours are always joined.
pub(super) fn joins(h: u64) -> u64 {
    h + h.saturating_sub(1) * h.saturating_sub(2)
}

/// The fewest items below a node `k` levels above the leaves with `n` entries,
/// where two neighbours always have more than 38 items or 73 children.
const fn least(k: u32, n: u64) -> u64 {
    if k == 0 {
        return n;
    }
    let both = if k == 1 { 38 } else { 73 };
    let (one, many) = (least(k - 1, 1), least(k - 1, both));
    (n.div_ceil(2) * one).saturating_add((n / 2).saturating_mul(many))
}

/// The fewest items of an extent tree with 2, 3, … levels.
const LEAST_ITEMS: [u64; 9] = {
    let mut t = [0; 9];
    let mut i = 0;
    while i < t.len() {
        t[i] = least(i as u32 + 1, 2);
        i += 1;
    }
    t
};

/// The most levels that an extent tree of so many items can have.
pub(super) fn height_of(items: u64) -> u64 {
    1 + LEAST_ITEMS.iter().filter(|&&least| least <= items).count() as u64
}

/// The most nodes that an extent tree of so many items can have.
pub(super) fn most_nodes(items: u64) -> u64 {
    items / 18 + 2
}

/// What the floors depend on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Shape {
    /// Items and nodes of the extent tree. (The nodes are those of now, all
    /// else is that of after the transaction.)
    pub items: u64,
    pub extent_nodes: u64,
    /// Nodes of the group tree.
    pub group_nodes: u64,
    /// Levels: the checksum tree, the root tree, the highest subvolume tree
    /// and the highest tag tree.
    pub csum: u64,
    pub root: u64,
    pub subvol: u64,
    pub tags: u64,
}

impl Shape {
    /// What the extent tree can still grow without more items.
    pub fn growth(&self) -> u64 {
        most_nodes(self.items).saturating_sub(self.extent_nodes)
    }

    /// The same with `n` more items, and the nodes for them.
    pub fn with_items(&self, n: u64) -> Self {
        Self {
            items: self.items.saturating_add(n),
            extent_nodes: self.extent_nodes.saturating_add(n / 18),
            ..*self
        }
    }

    /// The limit of one step of freeing a subvolume.
    pub fn drop_step(&self) -> u64 {
        joins(height_of(self.items)) + 17 * self.csum + 2 * self.root + self.group_nodes
    }

    /// The limit of one step of a deletion that inserts nothing.
    pub fn delete_step(&self) -> u64 {
        let (f, n) = (6 * self.subvol, 5 * self.tags);
        let (x, xi) = (2 * f + 2 * n + 2, f + n + 1);
        let h = height_of(self.items);
        f + n
            + (x * joins(h)).min(most_nodes(self.items))
            + xi * (h + 1)
            + 2 * self.csum
            + 2 * self.root
            + self.group_nodes
    }

    /// `R2`: what work that gives space back leaves.
    pub fn low(&self) -> u64 {
        self.drop_step()
            .max(self.delete_step())
            .saturating_add(self.growth())
    }

    /// `R1`: what all other work leaves.
    pub fn high(&self, reserve: u64) -> u64 {
        let low = self.low();
        reserve.max(low.saturating_add(low / 4))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_are_those_of_the_table() {
        for (encrypted, first) in [(false, 96), (true, 68)] {
            assert_eq!(levels(0, encrypted), 0);
            assert_eq!(levels(1, encrypted), 1);
            let mut most = first;
            for e in 1..6 {
                assert_eq!(levels(most, encrypted), e);
                assert_eq!(levels(most + 1, encrypted), e + 1);
                most *= 8;
            }
            assert!(levels(u64::MAX, encrypted) < 64);
        }
        assert_eq!((levels(49_152, false), levels(34_816, true)), (4, 4));
    }

    #[test]
    fn heights_are_those_of_the_table() {
        let table = [
            39,
            1_406,
            50_618,
            1_822_250,
            65_601_002,
            2_361_636_074,
            85_018_898_666,
            3_060_680_351_978,
        ];
        for (at, &items) in table.iter().enumerate() {
            let h = at as u64 + 2;
            assert_eq!(height_of(items), h, "{items} items");
            assert_eq!(height_of(items - 1), h - 1, "{items} items");
        }
        assert_eq!(height_of(0), 1);
    }

    #[test]
    fn joins_are_those_of_the_text() {
        assert_eq!([1, 2, 3, 4, 5, 6].map(joins), [1, 2, 5, 10, 17, 26]);
        assert_eq!(joins(0), 0);
    }

    #[test]
    fn new_nodes_of_small_and_large_trees() {
        // None yet: an empty leaf, and its split.
        assert_eq!(new_nodes(0, Some(0), 1, 1), 2);
        // A leaf is copied once, however many items change.
        assert_eq!(new_nodes(1, None, 9, 0), 1);
        assert_eq!(new_nodes(3, None, 4, 2), 12 + 8);
        assert_eq!(new_nodes(3, Some(7), 4, 2), 7 + 8);
        assert_eq!(new_nodes(3, None, 0, 0), 0);
        assert_eq!(new_nodes_joined(4, 1_000, 3, 1), 30 + 5);
        assert_eq!(new_nodes_joined(4, 20, 3, 1), 20 + 5);
        assert_eq!(new_nodes(9, None, u64::MAX, u64::MAX), u64::MAX);
    }

    /// The highest trees with the fewest items have no more nodes than
    /// `most_nodes` says.
    #[test]
    fn a_sparse_tree_stays_under_the_most_nodes() {
        fn nodes(k: u32, n: u64) -> u64 {
            if k == 0 {
                return 1;
            }
            let both = if k == 1 { 38 } else { 73 };
            1 + n.div_ceil(2) * nodes(k - 1, 1) + n / 2 * nodes(k - 1, both)
        }
        for k in 1..7 {
            for n in 2..=97 {
                let (items, nodes) = (least(k, n), nodes(k, n));
                assert!(
                    nodes <= most_nodes(items),
                    "{k} {n}: {nodes}, {items} items"
                );
            }
        }
    }

    /// What was promised before the extent tree can be a level higher is not covered
    /// by the difference between the floors.
    #[test]
    fn a_level_more_is_seen_before_the_items_are_there() {
        let s = Shape {
            items: 50_600,
            extent_nodes: 2_700,
            group_nodes: 3,
            csum: 3,
            root: 2,
            subvol: 4,
            tags: 0,
        };
        // (One node may be rounded.)
        assert!(s.with_items(17).low() <= s.low() + 1);
        let then = s.with_items(18);
        assert_eq!(then.growth(), s.growth());
        // x = 50 and xi = 25.
        assert_eq!(then.low() - s.low(), 50 * (10 - 5) + 25);
        assert!(then.low() > s.high(0));
    }

    #[test]
    fn floors_of_a_small_volume() {
        let s = Shape {
            items: 1_406,
            extent_nodes: 40,
            group_nodes: 3,
            csum: 2,
            root: 1,
            subvol: 2,
            tags: 0,
        };
        assert_eq!(s.growth(), 1_406 / 18 + 2 - 40);
        assert_eq!(s.drop_step(), 5 + 34 + 2 + 3);
        // F = 12, x = 26, xi = 13; 26 · 5 is more than the 80 nodes.
        assert_eq!(s.delete_step(), 12 + 80 + 13 * 4 + 4 + 2 + 3);
        assert_eq!(s.low(), 153 + 40);
        assert_eq!(s.high(0), 193 + 48);
        assert_eq!(s.high(1_000), 1_000);
        // An extent tree with more nodes than its items need: nothing to add.
        let full = Shape {
            extent_nodes: 90,
            ..s
        };
        assert_eq!((full.growth(), full.low()), (0, 153));
    }
}
