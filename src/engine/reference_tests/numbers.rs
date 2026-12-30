// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Which numbers of the registry a volume has in it, as the lines of `registry.lock`
//! begin.

use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use super::super::format::*;
use super::super::fs::Volume;
use super::super::node::Body;
use super::super::store::tag_tree_id;
use crate::format::items::device::ChunkRef;
use crate::format::items::extent::{ExtentRef, GroupRef};
use crate::format::items::file_extent::FileExtentRef;
use crate::format::items::subvol::SubvolRef;
use crate::format::items::xattr::Attributes;
use crate::format::records_pool::Members;
use crate::format::registry::{FEATURES, RECORD_MEMBERS, RECORDS};
use crate::storage::BlockDevice;

pub(super) fn numbers_in<D: BlockDevice>(v: &mut Volume<D>, found: &mut BTreeSet<String>) {
    super::unlock(v);
    for f in FEATURES {
        if v.store.committed.incompat.has(f.bit) {
            found.insert(format!("feature {:?} {} ", f.class, f.bit));
        }
    }
    for (tag, ..) in RECORDS {
        if v.store.record(*tag).is_some() {
            found.insert(format!("record {tag} "));
        }
    }
    if let Some(r) = v.store.record(RECORD_MEMBERS) {
        let members = Members::parse(&r, v.store.committed.generation).unwrap();
        found.extend(members.iter().map(|m| format!("member {} ", m.state())));
    }
    let mut trees = vec![ROOT_TREE, EXTENT_TREE, GROUP_TREE, CSUM_TREE, DEVICE_TREE];
    let subvols: Vec<u64> = v.subvol_ids().unwrap().iter().map(|s| s.0).collect();
    trees.extend(subvols.iter().flat_map(|&s| [s, tag_tree_id(s)]));
    for id in trees {
        // One that does not exist, is locked or is damaged says nothing more.
        let _ = v.store.walk(id, &mut |_, n| {
            if id <= DEVICE_TREE {
                found.insert(format!("tree {id} "));
            }
            if let Body::Leaf(items) = &n.body {
                for (k, item) in items {
                    found.insert(format!("item {} ", k.ty));
                    kinds_in(*k, item, found);
                }
            }
            Ok(())
        });
    }
}

fn kinds_in(k: Key, item: &[u8], found: &mut BTreeSet<String>) {
    let mut add = |what: &str, n: u64| {
        found.insert(format!("{what} {n} "));
    };
    match k.ty {
        T_SUBVOL => {
            let s = SubvolRef::over(item).unwrap();
            add("state", s.state().into());
            if !s.tree().0.is_none() {
                add("node", s.tree().0.kind.into());
            }
        }
        T_EXTENT => add("owner", ExtentRef::over(item).unwrap().owner_kind().into()),
        T_GROUP => add("group", GroupRef::over(item).unwrap().kind().into()),
        T_CHUNK => add("profile", ChunkRef::over(item).unwrap().profile().into()),
        T_EXTENT_DATA => {
            let e = FileExtentRef::over(item).unwrap();
            add("data", e.kind().into());
            add("compression", e.compression().into());
        }
        T_XATTR => {
            for a in Attributes::parse(item).unwrap().entries.iter() {
                add("value", a.kind.into());
            }
        }
        _ => {}
    }
}
