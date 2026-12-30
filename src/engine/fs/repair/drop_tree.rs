// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! `--drop-tree=NUMBER` (REPAIR 3.1): what stands in the root tree and is not right in
//! itself can be all that is left of a whole tree. Only the user can give that up.

use super::*;
use crate::format::items::is_subvol;

impl RepairLog {
    /// What an earlier part of the same repair did and lost. (What it refused is
    /// looked at again by the later one.)
    fn put_before(&mut self, mut first: RepairLog) {
        first.actions.append(&mut self.actions);
        self.actions = first.actions;
        // (Those that were told are always the first ones. One may be told twice.)
        self.lost_told = match first.lost_told == first.lost.len() {
            true => first.lost_told + self.lost_told,
            false => first.lost_told,
        };
        first.lost.append(&mut self.lost);
        self.lost = first.lost;
    }
}

#[cfg(test)]
#[test]
fn what_the_first_part_lost_is_told() {
    let lines = |l: &[&str]| l.iter().map(|&s| String::from(s)).collect::<Vec<_>>();
    // Told while it worked: of the first part, of the second, and then of both.
    for (one, two, both) in [(0, 0, 0), (2, 0, 2), (2, 1, 3), (1, 1, 1), (0, 1, 0)] {
        let mut log = RepairLog {
            actions: lines(&["c"]),
            lost: lines(&["z"]),
            lost_told: two,
            ..RepairLog::default()
        };
        log.put_before(RepairLog {
            actions: lines(&["a", "b"]),
            lost: lines(&["x", "y"]),
            lost_told: one,
            ..RepairLog::default()
        });
        assert_eq!(log.actions, ["a", "b", "c"]);
        assert_eq!(
            (&log.lost[..], log.lost_told),
            (&lines(&["x", "y", "z"])[..], both)
        );
    }
}

impl<D: BlockDevice> Volume<D> {
    /// Repair as far as anything new can be made, give up what is left of the tree with
    /// this number, and then repair anew: only now can it be seen what nobody needs.
    pub(super) fn drop_tree_and_repair(
        &mut self,
        id: u64,
        opts: RepairOptions,
    ) -> Result<RepairLog> {
        let mut first = self.repair_inner(opts)?;
        let Some(dropped) = first.dropped.take() else {
            first.refused.push(format!(
                "--drop-tree={id}: not done, as repair stopped before it"
            ));
            return Ok(first);
        };
        let why_not = match dropped {
            Ok(done) => {
                first.actions.push(done);
                None
            }
            Err(why) => Some(format!("--drop-tree={id}: {why}")),
        };
        let again = self.repair_inner(RepairOptions {
            drop_tree: None,
            ..opts
        });
        let mut log = match again {
            Ok(log) => log,
            // What was given up and lost is told all the same: nobody can find it out
            // again.
            Err(e) => {
                first.refused.extend(why_not);
                first.stopped = Some(format!(
                    "the repair after --drop-tree={id} ended with an error: {e}. What was done before it stays; run repair again"
                ));
                return Ok(first);
            }
        };
        if let Some(why) = why_not {
            log.refused.insert(0, why);
        }
        log.put_before(first);
        Ok(log)
    }

    /// What was done, or why nothing was.
    pub(super) fn drop_tree(
        &mut self,
        id: u64,
        off: &OffLimits,
    ) -> Result<core::result::Result<String, String>> {
        let key = Key::new(id, T_SUBVOL, 0);
        let item = self.store.get(ROOT_TREE, &key)?;
        let unread = item.is_some_and(|v| SubvolRef::parse(&v).is_err());
        let undecided = !unread && self.store.seen_through.get(&id) == Some(&None);
        if undecided && id == self.store.selected() {
            return Ok(Err("this subvolume is selected".into()));
        }
        let odd = off.odd.in_root.iter().map(|o| o.0);
        let odd = odd.chain(off.odd.harmless.iter().copied());
        let odd = odd.filter(|k| k.objectid == id && *k != key);
        let odd: Vec<Key> = odd.chain(unread.then_some(key)).collect();
        let lost = off.lost.contains(&id);
        let others = off.others_than(id);
        if odd.is_empty() && !undecided && !others.is_empty() {
            return Ok(Err(format!(
                "not done. This can be data of the encrypted subvolume {}, with a wrong number: unlock it, or give it up, and repair again",
                off_limits::any_of(&others)
            )));
        }
        self.txn_now(Class::Freeing, |v| {
            let encrypted = lost || v.has_key_items(id)?;
            for k in &odd {
                v.store.delete(ROOT_TREE, k)?;
            }
            if undecided {
                v.begin_drop(id)?;
                return Ok(Ok(format!(
                    "subvolume {id} is being deleted now, as --drop-tree says"
                )));
            }
            let mut there = false;
            for k in [T_SUBVOL, T_ROOT_ITEM].map(|ty| Key::new(id, ty, 0)) {
                there |= v.store.get(ROOT_TREE, &k)?.is_some();
            }
            let n = odd.len();
            if n == 0 && (there || !lost) {
                return Ok(Err(match there {
                    true => {
                        "this tree can be found, and is not given up. A subvolume can be deleted"
                            .into()
                    }
                    false => "there is nothing with this number that could be given up".into(),
                }));
            }
            let removed = format!("removed {n} items of the root tree with the number {id}");
            if there || !is_subvol(id) {
                return Ok(Ok(removed));
            }
            // What names it as its owner is found like that of every deleted one.
            let mut sv = SubvolItem {
                uuid: v.new_subvol_uuid(id),
                parent_generation: v.store.txn_gen(),
                created: v.now,
                flags: SUBVOL_DELETING,
                next_ino: FIRST_FREE_INO,
                name: v.free_subvol_name(&format!("dropped-{id}"))?,
                ..SubvolItem::default()
            };
            if encrypted {
                sv.flags |= SUBVOL_F_ENCRYPTED;
                sv.crypt_root = id;
                sv.next_ino = 0;
            }
            v.store.insert_new(ROOT_TREE, key, &sv.encode())?;
            Ok(Ok(format!("{removed}; what is left of it is deleted")))
        })
    }
}
