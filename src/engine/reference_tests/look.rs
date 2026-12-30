// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! What a volume holds, one line for each file and subvolume, as the list next to a
//! reference volume has it. It says only what a user can see, so that later versions
//! can keep their volumes in another way and still get the same list.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use super::super::format::*;
use super::super::fs::*;
use crate::error::NxfsError;
use crate::storage::BlockDevice;

/// Lines by "subvolume, path".
pub(super) type List = BTreeMap<String, String>;

pub(super) fn all_entries<D: BlockDevice>(v: &mut Volume<D>, dir: InodeRef) -> Vec<DirEntry> {
    let mut all: Vec<DirEntry> = Vec::new();
    loop {
        let from = all.last().map_or(0, |e| e.next);
        let more = v.readdir(dir, from, 100).unwrap();
        if more.is_empty() {
            return all;
        }
        all.extend(more);
    }
}

/// Everything below the top of the selected subvolume: path, and what it is.
pub(super) fn all_paths<D: BlockDevice>(v: &mut Volume<D>) -> Vec<(Vec<u8>, InodeRef)> {
    let top = v.root().unwrap();
    let mut out = alloc::vec![(b"/".to_vec(), top)];
    let mut next = 0;
    while next < out.len() {
        let (path, r) = out[next].clone();
        next += 1;
        if !v.getattr(r).is_ok_and(|i| i.is_dir()) {
            continue;
        }
        for e in all_entries(v, r) {
            let child = v.lookup(r, &e.name).unwrap();
            assert_eq!(child.ino, e.ino);
            let mut p = path.clone();
            if p != b"/" {
                p.push(b'/');
            }
            p.extend(&e.name);
            out.push((p, child));
        }
    }
    out
}

/// A number for all blocks of a file that hold something, and where they are. It
/// does not tell a hole from zeros. Blocks that cannot be read are named.
fn content<D: BlockDevice>(v: &mut Volume<D>, r: InodeRef, size: u64) -> String {
    let mut sum = [0u8; 16];
    let mut bad = String::new();
    let mut at = 0;
    while let Ok(start) = v.seek_data(r, at) {
        let end = v.seek_hole(r, start).unwrap();
        at = start / BLOCK as u64 * BLOCK as u64;
        while at < end {
            let mut b = [0; BLOCK];
            match v.read_at(r, at, &mut b) {
                Ok(n) => assert_eq!(n as u64, (size - at).min(BLOCK as u64)),
                Err(e) => bad += &format!(" {e:?} at {at}"),
            }
            if b != [0; BLOCK] {
                let h = siphash24_two(&sum, &at.to_le_bytes(), &b);
                sum.copy_within(8.., 0);
                sum[8..].copy_from_slice(&h.to_le_bytes());
            }
            at += BLOCK as u64;
        }
    }
    format!("{:032x}{bad}", u128::from_be_bytes(sum))
}

fn time(t: (u64, u32)) -> String {
    format!("{}.{:09}", t.0, t.1)
}

fn line<D: BlockDevice>(v: &mut Volume<D>, r: InodeRef) -> String {
    let i = match v.getattr(r) {
        Ok(i) => i,
        Err(e) => return format!("{e:?}"),
    };
    let mut out = format!(
        "mode {:o} owner {}:{} links {} size {} blocks {} flags {:#x} project {} times {} {} {} {}",
        i.mode,
        i.uid,
        i.gid,
        i.nlink,
        i.size,
        i.blocks,
        i.flags,
        i.project,
        time(i.atime),
        time(i.mtime),
        time(i.ctime),
        time(i.crtime),
    );
    match i.mode & S_IFMT {
        S_IFREG => out += &format!(" data {}", content(v, r, i.size)),
        S_IFLNK => {
            let to = v.readlink(r).unwrap();
            out += &format!(" to {}", to.escape_ascii());
        }
        S_IFCHR | S_IFBLK => out += &format!(" device {:#x}", i.rdev),
        _ => {}
    }
    let mut names = v.list_xattr(r).unwrap();
    names.sort();
    for n in names {
        let value = v.get_xattr(r, &n).unwrap();
        let sum = siphash24(&[0; 16], &value);
        out += &format!(" [{} {} {sum:016x}]", n.escape_ascii(), value.len());
    }
    out
}

/// The list. Files in an encrypted subvolume that is locked are not in it.
pub(super) fn contents<D: BlockDevice>(v: &mut Volume<D>) -> List {
    let mut out = List::new();
    let was = v.selected_subvol();
    let default = v.default_subvol().unwrap();
    out.insert("volume".into(), format!("name {:?}", v.volume_name()));
    for s in v.list_subvols().unwrap() {
        if s.deleting {
            continue;
        }
        let name = s.name.escape_ascii();
        let head = format!("subvolume {} {name}", s.id);
        let mut line = format!("parent {} made {}", s.parent, time(s.created));
        for (on, what) in [
            (s.read_only, "read-only"),
            (s.basic, "basic"),
            (s.encrypted, "encrypted"),
            (s.id == default, "default"),
            (s.damaged, "damaged"),
        ] {
            if on {
                line += &format!(", {what}");
            }
        }
        out.insert(head.clone(), line);
        if s.damaged {
            continue;
        }
        if s.encrypted && !v.crypt_is_unlocked(s.id) {
            assert_eq!(v.select_subvol(s.id), Err(NxfsError::Locked));
            continue;
        }
        v.select_subvol(s.id).unwrap();
        for (path, r) in all_paths(v) {
            let line = self::line(v, r);
            let old = out.insert(format!("{head} {}", path.escape_ascii()), line);
            assert!(old.is_none());
        }
    }
    v.select_subvol(was).unwrap();
    out
}

/// The list as text, and back.
pub(super) fn to_text(l: &List) -> String {
    l.iter().map(|(k, v)| format!("{k} | {v}\n")).collect()
}

/// The list without what work that is still to be done will change: blocks that a file
/// had behind its end.
pub(super) fn but_blocks(l: &List) -> List {
    let line = |v: &String| match v.split_once(" blocks ") {
        Some((a, b)) => format!("{a}{}", b.split_once(' ').map_or("", |b| b.1)),
        None => v.clone(),
    };
    l.iter().map(|(k, v)| (k.clone(), line(v))).collect()
}

/// Panics with the lines that differ.
pub(super) fn assert_same(got: &List, want: &List, ctx: &str) {
    let differ = |a: &List, b: &List| -> Vec<String> {
        let only = a.iter().filter(|(k, v)| b.get(*k) != Some(v));
        only.map(|(k, v)| format!("{k} | {v}")).take(10).collect()
    };
    let (new, gone) = (differ(got, want), differ(want, got));
    assert!(
        new.is_empty() && gone.is_empty(),
        "{ctx}: found {new:#?}, expected {gone:#?}"
    );
}
