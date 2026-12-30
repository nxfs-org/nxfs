// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Work on a volume without knowing what it holds.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use super::super::format::*;
use super::super::fs::*;
use super::look::{List, all_paths, contents};
use crate::error::NxfsError;
use crate::storage::BlockDevice;

/// Files up to this size are compared byte by byte.
const SMALL: u64 = 1 << 20;

/// What must be there after `change`.
pub(super) struct Changed {
    /// By subvolume and path. None: it is gone.
    files: BTreeMap<(u64, Vec<u8>), Option<Vec<u8>>>,
    /// Subvolumes that were written to.
    written: BTreeSet<u64>,
}

fn read<D: BlockDevice>(v: &mut Volume<D>, r: InodeRef) -> Result<Vec<u8>> {
    let mut b = vec![0; v.getattr(r)?.size as usize];
    let n = v.read_at(r, 0, &mut b)?;
    assert_eq!(n, b.len());
    Ok(b)
}

fn parent_and_name<D: BlockDevice>(v: &mut Volume<D>, path: &[u8]) -> (InodeRef, Vec<u8>) {
    let mut parts: Vec<&[u8]> = path[1..].split(|&c| c == b'/').collect();
    let name = parts.pop().unwrap().to_vec();
    let top = v.root().unwrap();
    let dir = parts.iter().fold(top, |d, n| v.lookup(d, n).unwrap());
    (dir, name)
}

fn write<D: BlockDevice>(v: &mut Volume<D>, r: InodeRef, at: usize, new: &[u8], all: &mut Vec<u8>) {
    let mut done = 0;
    while done < new.len() {
        done += v.write_at(r, (at + done) as u64, &new[done..]).unwrap();
    }
    all.resize(all.len().max(at + new.len()), 0);
    all[at..at + new.len()].copy_from_slice(new);
}

/// Change some files of every subvolume that can be written, each in another way.
pub(super) fn change<D: BlockDevice>(v: &mut Volume<D>) -> Changed {
    let mut out = Changed {
        files: BTreeMap::new(),
        written: BTreeSet::new(),
    };
    for s in v.list_subvols().unwrap() {
        if s.read_only || s.deleting || s.damaged {
            continue;
        }
        v.select_subvol(s.id).unwrap();
        out.written.insert(s.id);
        let mut n = 0;
        for (path, r) in all_paths(v) {
            let i = v.getattr(r).unwrap();
            if i.mode & S_IFMT != S_IFREG || i.nlink != 1 || i.size > SMALL {
                continue;
            }
            let Ok(mut all) = read(v, r) else {
                continue; // a part of it is lost
            };
            n += 1;
            let (dir, name) = parent_and_name(v, &path);
            let len = all.len();
            let mut place = path.clone();
            match n % 8 {
                0 => write(v, r, len, &[0xa5; 9000], &mut all),
                1 => write(v, r, len / 2, b"changed", &mut all),
                2 => write(v, r, len + 50_000, b"behind", &mut all),
                3 => {
                    v.truncate(r, len as u64 / 2).unwrap();
                    all.truncate(len / 2);
                }
                4 => {
                    v.unlink(dir, &name).unwrap();
                    out.files.insert((s.id, path), None);
                    continue;
                }
                5 => {
                    let top = v.root().unwrap();
                    let new = format!("renamed {n}");
                    v.rename(dir, &name, top, new.as_bytes(), 0).unwrap();
                    out.files.insert((s.id, path), None);
                    place = format!("/{new}").into_bytes();
                }
                6 => {
                    v.set_xattr(r, b"user.later", &[n as u8; 3000], 0).unwrap();
                    let top = v.root().unwrap();
                    v.link(r, top, format!("link {n}").as_bytes()).unwrap();
                }
                _ => {
                    let mode = FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE;
                    v.fallocate(r, mode, 1000, 9000).unwrap();
                    let end = len.min(10_000);
                    all[1000.min(end)..end].fill(0);
                }
            }
            out.files.insert((s.id, place), Some(all));
        }
        let top = v.root().unwrap();
        let dir = v.mkdir(top, b"made later", 0o755).unwrap();
        for i in 0..150 {
            let name = format!("later {i}");
            let f = v.create(dir, name.as_bytes(), 0o644).unwrap();
            let mut all = Vec::new();
            write(v, f, 0, name.repeat(i * 7).as_bytes(), &mut all);
            let path = format!("/made later/{name}").into_bytes();
            out.files.insert((s.id, path), Some(all));
        }
        if !s.encrypted {
            v.snapshot(format!("after {}", s.id).as_bytes(), true)
                .unwrap();
        }
    }
    out
}

impl Changed {
    /// Everything that was written is there, and nothing else has changed.
    pub(super) fn check<D: BlockDevice>(&self, v: &mut Volume<D>, before: &List, ctx: &str) {
        for ((id, path), want) in &self.files {
            v.select_subvol(*id).unwrap();
            let top = v.root().unwrap();
            let mut parts = path[1..].split(|&c| c == b'/');
            let r = parts.try_fold(top, |d, n| v.lookup(d, n));
            let what = format!("{ctx}: subvolume {id} {}", path.escape_ascii());
            match want {
                None => assert_eq!(r.err(), Some(NxfsError::NotFound), "{what}"),
                Some(all) => assert!(read(v, r.unwrap()).unwrap() == *all, "{what}"),
            }
        }
        let after = contents(v);
        let touched = |line: &str| {
            let id = |id: &u64| line.starts_with(&format!("subvolume {id} "));
            self.written.iter().any(id)
        };
        for (k, line) in before {
            assert!(touched(k) || after.get(k) == Some(line), "{ctx}: {k}");
        }
        let news: Vec<&String> = after.keys().filter(|k| !before.contains_key(*k)).collect();
        assert!(!news.is_empty());
        let new = |k: &str| touched(k) || k.contains(" after ");
        assert!(news.iter().all(|k| new(k)), "{ctx}: {news:#?}");
    }
}

/// Delete everything. Only what an empty volume needs may stay in use.
pub(super) fn remove_all<D: BlockDevice>(v: &mut Volume<D>, ctx: &str) {
    let all = v.list_subvols().unwrap();
    v.select_subvol(FIRST_SUBVOL).unwrap();
    v.set_default_subvol(FIRST_SUBVOL).unwrap();
    for s in all.iter().filter(|s| s.id != FIRST_SUBVOL && !s.deleting) {
        v.delete_subvol(s.id).unwrap();
    }
    let mut paths = all_paths(v);
    while let Some((path, r)) = paths.pop() {
        if path == b"/" {
            continue;
        }
        let (dir, name) = parent_and_name(v, &path);
        if v.getattr(r).unwrap().is_dir() {
            v.rmdir(dir, &name).unwrap();
        } else {
            v.unlink(dir, &name).unwrap();
        }
    }
    v.sync().unwrap();
    while v.reclaim_pending().unwrap() {
        v.reclaim(1000).unwrap();
    }
    v.sync().unwrap();
    let used = v.store.committed.total_used_blocks;
    assert!(used < 60, "{ctx}: {used} blocks in use on an empty volume");
}
