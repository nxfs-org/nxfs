// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Repair and salvage while a member is away, comes back, or is being rebuilt.
//! What was readable stays so, nothing is ever read wrong, and the members have
//! the same nodes afterwards.

use super::super::super::format::{CSUM_TREE, EXTENT_TREE, FIRST_SUBVOL};
use super::super::super::fs::RepairOptions;
use super::super::super::node::Node;
use super::*;

const ALL: RepairOptions = RepairOptions {
    raise_refcounts: true,
    trust_data: true,
    salvage: true,
    drop_tree: None,
};

/// What is damaged, on every member that is there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Damage {
    None,
    /// A leaf of this tree.
    Leaf(u64),
    /// The data of a file.
    Data,
    /// The bookkeeping: extents that nobody uses, a checksum that is gone.
    Items,
}
const DAMAGES: [Damage; 6] = [
    Damage::None,
    Damage::Leaf(FIRST_SUBVOL),
    Damage::Leaf(CSUM_TREE),
    Damage::Leaf(EXTENT_TREE),
    Damage::Data,
    Damage::Items,
];

/// What becomes of the member.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Way {
    /// Repair while it is away; then it comes back.
    Back,
    /// Repair while it is away; then a new one takes its place.
    New,
    /// It is back, and repair comes in the middle of its rebuild.
    BackRebuilding,
    NewRebuilding,
}
const WAYS: [Way; 4] = [Way::Back, Way::New, Way::BackRebuilding, Way::NewRebuilding];

fn files(v: &mut Vol, want: &Namespace, context: &str) -> BTreeSet<Vec<u8>> {
    let mut out = BTreeSet::new();
    let Ok(root) = v.root() else { return out };
    for (name, data) in want {
        let Ok(f) = v.lookup(root, name) else {
            continue;
        };
        let mut got = vec![0u8; data.len()];
        if v.read_at(f, 0, &mut got) == Ok(data.len()) {
            let bad = (0..data.len()).find(|&i| got[i] != data[i]);
            assert!(
                bad.is_none(),
                "{context}: {name:?} is read wrong: at {bad:?} {:x?}",
                bad.map(|i| &got[i..(i + 8).min(got.len())])
            );
            out.insert(name.clone());
        }
    }
    out
}

/// Damage the current copies of block `b` on the devices of an unmounted pool.
fn spoil(places: &[(usize, u64)], disks: &[Option<FaultDisk>]) {
    for &(m, ph) in places {
        if let Some(d) = &disks[m] {
            let mut d = d.clone();
            d.write_block(ph, &[0xaa; BLOCK_SIZE]).unwrap();
            d.flush().unwrap();
        }
    }
}

/// The places on which `b` depends: all of the row on RAID-Z would harm other
/// blocks, so there its own and those of as many parities as are left.
fn places_of(v: &Vol, b: u64, away: usize) -> Vec<(usize, u64)> {
    let all = v.store.dev.holders(b);
    let Some(z) = v.store.dev.rz_pos(b) else {
        return all;
    };
    let own = all[z.p + z.col];
    let mut out = vec![own];
    let there = |h: &&(usize, u64)| h.0 != away && h.0 != own.0;
    out.extend(all[..z.p].iter().filter(there).copied());
    out
}

fn rebuild(v: &mut Vol, context: &str) -> Result<()> {
    for _ in 0..100_000 {
        if v.rebuild(64)?.done {
            return Ok(());
        }
    }
    panic!("{context}: the rebuild does not end");
}

fn try_open(disks: &[Option<FaultDisk>]) -> core::result::Result<Vol, PoolError> {
    Volume::mount_pool_with(here(disks), T0, &MountOptions::default(), &DEGRADED)
}

/// What repair writes where file data was lost, on every member: its checksum never fits.
fn is_mark(v: &Vol, b: u64) -> bool {
    let mark = b"NXFS: the data that a file had here was lost";
    let mut buf = [0; BLOCK_SIZE];
    (0..v.members().len()).all(|m| {
        let (Some(at), Some(d)) = (v.pool().place_on(m, b), &v.members()[m].dev) else {
            return true;
        };
        d.read_block(at, &mut buf).is_ok() && buf.starts_with(mark)
    })
}

/// All copies are right, but for the blocks of which none is, and their rows: `hit`, which
/// need not be in a chunk of the member that was rebuilt, and those that are listed.
fn right(v: &mut Vol, hit: Option<u64>, context: &str) {
    let lost: Vec<u64> = v
        .lost_blocks()
        .iter()
        .flat_map(|&(s, l)| s..s + l)
        .chain(hit)
        .flat_map(|b| match v.store.dev.rz_pos(b) {
            Some(z) => v.store.dev.rz_row_blocks(&z),
            None => vec![b],
        })
        .collect();
    let mut bad = bad_copies(v);
    bad.retain(|p| {
        let b = p.split("block ").nth(1).and_then(|p| p.split(' ').next());
        let b = b.map(|b| b.parse::<u64>().unwrap_or_else(|e| panic!("{p}: {e}")));
        !b.is_some_and(|b| lost.contains(&b) || is_mark(v, b))
    });
    assert!(bad.is_empty(), "{context}: {bad:#?}, lost {lost:?}");
}

struct Seen {
    stopped: usize,
    refused: usize,
    whole: usize,
    /// Pools that cannot be mounted writable.
    unmountable: usize,
    /// Rebuilds that could not go on.
    ended: usize,
    runs: usize,
}

fn repaired(p: &Profile, away: usize, damage: Damage, way: Way, seen: &mut Seen) {
    let context = &alloc::format!("{} without {away} {damage:?} {way:?}", p.name);
    let mut rng = Rng(31);
    let disks = FaultDisk::group(p.members, MEMBER_BLOCKS);
    let mut v = setup_volume(p, false, &disks);
    let mut want = Namespace::new();
    let batched = Durability::Batched {
        max_dirty_nodes: 1000,
    };
    v.set_durability(batched).unwrap();
    for i in 0..200 {
        let data = bytes(&mut rng, 5_000);
        put(&mut v, &mut want, &alloc::format!("f{i:03}"), data).unwrap();
    }
    if damage == Damage::Leaf(CSUM_TREE) {
        // The checksums need more than one leaf.
        let data = bytes(&mut rng, 1200 * BLOCK_SIZE);
        put(&mut v, &mut want, "large", data).unwrap();
    }
    v.snapshot(b"snap", true).unwrap();
    v.unmount().unwrap();

    // Changes while the member is away: what it has is outdated.
    let mut there = restarted(&disks);
    there[away] = None;
    let mut v = open(&there, true);
    v.set_durability(batched).unwrap();
    for i in 0..40 {
        let data = bytes(&mut rng, 5_000);
        put(&mut v, &mut want, &alloc::format!("f{i:03}"), data).unwrap();
    }
    v.sync().unwrap();
    let hit = match damage {
        Damage::None => None,
        Damage::Leaf(tree) => {
            let mut leaves = Vec::new();
            let mut note = |b: u64, n: &Node| {
                if n.is_leaf() {
                    leaves.push(b);
                }
                Ok(())
            };
            v.store.walk(tree, &mut note).unwrap();
            // (Without the root of a tree a mount takes an older commit.)
            assert!(leaves.len() > 1, "{context}");
            Some(leaves[leaves.len() / 2])
        }
        Damage::Data | Damage::Items => {
            let maps = v.extent_maps();
            let n = maps.data_extents.len();
            maps.data_extents.keys().nth(n / 2).copied()
        }
    };
    if let (Damage::Items, Some(b)) = (damage, hit) {
        v.store.begin().unwrap();
        v.store.csum_clear(b, 1).unwrap();
        v.store.commit(T0).unwrap();
    }
    let hit = hit.filter(|_| damage != Damage::Items);
    let no_copy = hit.filter(|_| damage == Damage::Data);
    let hit = hit.map(|b| places_of(&v, b, away));
    v.unmount().unwrap();
    if let Some(places) = &hit {
        spoil(places, &there);
    }
    if let Err(e) = try_open(&there) {
        // Nothing was changed: no repair can begin.
        assert_eq!(damage, Damage::Leaf(EXTENT_TREE), "{context}: {e:?}");
        seen.unmountable += 1;
        return;
    }
    // The member as it is to be: its own device, or a new one.
    let new = || FaultDisk::group(1, MEMBER_BLOCKS).remove(0);
    let join = |there: &mut Vec<Option<FaultDisk>>| -> Vol {
        if matches!(way, Way::Back | Way::BackRebuilding) {
            there[away] = Some(disks[away].recovered());
            return try_open(there).unwrap_or_else(|e| panic!("{context}: join {e:?}"));
        }
        let mut v = try_open(there).unwrap_or_else(|e| panic!("{context}: open {e:?}"));
        let r = v.replace_member(away as u16, new(), [0x33; 16]);
        r.unwrap_or_else(|e| panic!("{context}: replace {e:?}"));
        v
    };
    let early = matches!(way, Way::BackRebuilding | Way::NewRebuilding);
    let mut v = if early {
        let mut v = join(&mut there);
        for _ in 0..4 {
            let _ = v.rebuild(20);
        }
        v
    } else {
        try_open(&there).unwrap_or_else(|e| panic!("{context}: open {e:?}"))
    };
    assert_eq!(v.mounted_fallback(), None, "{context}");
    let mut before = files(&mut v, &want, &alloc::format!("{context} at first"));
    let mut look = |v: &mut Vol, what: &str| {
        let now = files(v, &want, &alloc::format!("{context} {what}"));
        let lost: Vec<_> = before.difference(&now).collect();
        assert!(lost.is_empty(), "{context} {what}: lost {lost:?}");
        before = now;
    };
    let log = v.repair(ALL).unwrap_or_else(|e| panic!("{context}: {e:?}"));
    seen.runs += 1;
    seen.stopped += usize::from(log.stopped.is_some());
    seen.refused += usize::from(!log.refused.is_empty());
    look(&mut v, "after the repair");
    let pool = devices(&v);
    v.unmount().unwrap();
    // The member takes part again.
    let mut v = if early {
        try_open(&pool).unwrap_or_else(|e| panic!("{context}: again {e:?}"))
    } else {
        join(&mut there)
    };
    look(&mut v, "mounted again");
    // A rebuild needs these trees itself (POOLS.md 8): without a good copy it
    // ends, also beside a new member and after a salvage. What could be read
    // still can.
    let needed = matches!(damage, Damage::Leaf(CSUM_TREE | EXTENT_TREE));
    if let Err(e) = rebuild(&mut v, context) {
        assert!(needed, "{context}: rebuild {e:?}");
        seen.ended += 1;
        look(&mut v, "after a rebuild that ended");
        if way != Way::Back {
            return;
        }
        v.replace_member(away as u16, new(), [0x44; 16])
            .unwrap_or_else(|e| panic!("{context}: replace {e:?}"));
        let log = v.repair(ALL).unwrap_or_else(|e| panic!("{context}: {e:?}"));
        assert!(log.stopped.is_none(), "{context}: {log:#?}");
        look(&mut v, "after a salvage beside a new member");
        if rebuild(&mut v, context).is_err() {
            look(&mut v, "after another rebuild that ended");
            return;
        }
    }
    // (What is in no chunk of the member is not looked at: the leaf can still be bad.)
    let all = |v: &mut Vol, tree| v.store.walk(tree, &mut |_, _| Ok(())).is_ok();
    if !needed || all(&mut v, CSUM_TREE) && all(&mut v, EXTENT_TREE) {
        right(&mut v, no_copy, context);
    }
    look(&mut v, "rebuilt");
    let log = v.repair(ALL).unwrap_or_else(|e| panic!("{context}: {e:?}"));
    assert!(log.stopped.is_none(), "{context}: {log:#?}");
    look(&mut v, "repaired");
    if needed {
        return; // repair rebuilds only the trees of subvolumes
    }
    let r = v.check();
    let marked = |p: &String| p.contains("checksum mismatch") || p.contains(": lost data, bytes ");
    assert!(r.problems.iter().all(marked), "{context}: {log:#?}");
    right(&mut v, no_copy, context);
    let s = v.scrub().unwrap();
    if damage == Damage::None || damage == Damage::Items {
        assert!(r.ok(), "{context}: {log:#?}");
        assert_eq!((s.bad, s.unrecoverable), (0, 0), "{context}: {s:?}");
    }
    let least = if matches!(damage, Damage::Leaf(FIRST_SUBVOL | CSUM_TREE)) {
        1
    } else if damage == Damage::Data {
        want.len() - 1
    } else {
        want.len()
    };
    assert!(before.len() >= least, "{context}: only {}", before.len());
    seen.whole += usize::from(before.len() == want.len());
    // Each member can go now.
    v.sync().unwrap();
    let members = devices(&v);
    drop(v);
    for m in 0..members.len() {
        let mut some: Vec<_> = members
            .iter()
            .map(|d| d.as_ref().map(FaultDisk::fork))
            .collect();
        some[m] = None;
        let mut v = try_open(&some).unwrap_or_else(|e| panic!("{context}: without {m} {e:?}"));
        let now = files(&mut v, &want, &alloc::format!("{context}, then {m}"));
        assert!(now == before, "{context}: without {m} {}", now.len());
    }
}

#[test]
fn repair_beside_an_absent_member_loses_nothing_more() {
    let mut seen = Seen {
        stopped: 0,
        refused: 0,
        whole: 0,
        ended: 0,
        unmountable: 0,
        runs: 0,
    };
    for (p, _) in redundant() {
        for damage in DAMAGES {
            for way in WAYS {
                for away in [0, p.members - 1] {
                    repaired(&p, away, damage, way, &mut seen);
                }
            }
        }
    }
    std::println!(
        "{} runs, {} stopped, {} ended, {} not mounted, {} refused, {} whole",
        seen.runs,
        seen.stopped,
        seen.ended,
        seen.unmountable,
        seen.refused,
        seen.whole
    );
    assert!(seen.stopped > 0 && seen.refused > 0);
}
