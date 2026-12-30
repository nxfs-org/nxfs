// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Seeded model comparison for the namespace, xattr and small-write paths.

use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;

use super::format::{ROOT_INO, WITH_INLINE};
use super::fs::{
    Durability, InodeRef, RENAME_EXCHANGE, RENAME_NOREPLACE, S_IFLNK, Volume, XATTR_CREATE,
};
use super::tests::{HKEY, Rng, UUID};
use crate::error::NxfsError;
use crate::storage::MemoryDisk;

const SEEDS: [u64; 3] = [0xA11C_E551, 0xC0FF_EE17, 0x5EED_1234];
const XNAMES: [&[u8]; 4] = [b"user.a", b"user.b", b"user.c", b"user.d"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    File,
    Dir,
    Symlink,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ModelNode {
    kind: Kind,
    nlink: u32,
    bytes: Vec<u8>,
    xattrs: BTreeMap<Vec<u8>, Vec<u8>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Model {
    next_ino: u64,
    nodes: BTreeMap<u64, ModelNode>,
    dirs: BTreeMap<u64, BTreeMap<Vec<u8>, u64>>,
}

impl Model {
    pub(crate) fn from_volume<D: crate::storage::BlockDevice>(v: &mut Volume<D>) -> Self {
        let root = v.root().unwrap();
        let i = v.getattr(root).unwrap();
        Self {
            next_ino: 0,
            nodes: BTreeMap::from([(
                ROOT_INO,
                ModelNode {
                    kind: Kind::Dir,
                    nlink: i.nlink,
                    bytes: Vec::new(),
                    xattrs: BTreeMap::new(),
                },
            )]),
            dirs: BTreeMap::from([(ROOT_INO, BTreeMap::new())]),
        }
    }

    fn add(&mut self, ino: u64, kind: Kind, bytes: Vec<u8>) {
        self.nodes.insert(
            ino,
            ModelNode {
                kind,
                nlink: if kind == Kind::Dir { 2 } else { 1 },
                bytes,
                xattrs: BTreeMap::new(),
            },
        );
        if kind == Kind::Dir {
            self.dirs.insert(ino, BTreeMap::new());
        }
        self.next_ino = self.next_ino.max(ino + 1);
    }

    fn all_dirs(&self) -> Vec<u64> {
        self.dirs.keys().copied().collect()
    }

    fn files(&self) -> Vec<u64> {
        self.nodes
            .iter()
            .filter_map(|(&ino, n)| (n.kind == Kind::File).then_some(ino))
            .collect()
    }

    fn links(&self, kind: Option<Kind>) -> Vec<(u64, Vec<u8>, u64)> {
        self.dirs
            .iter()
            .flat_map(|(&dir, entries)| {
                entries
                    .iter()
                    .filter(move |&(_, ino)| kind.is_none_or(|want| self.nodes[ino].kind == want))
                    .map(move |(name, &ino)| (dir, name.clone(), ino))
            })
            .collect()
    }

    fn is_ancestor(&self, anc: u64, mut dir: u64) -> bool {
        loop {
            if dir == anc {
                return true;
            }
            let Some((parent, _)) = self
                .dirs
                .iter()
                .find(|(_, entries)| entries.values().any(|&ino| ino == dir))
            else {
                return false;
            };
            dir = *parent;
        }
    }

    fn remove_link(&mut self, dir: u64, name: &[u8]) -> u64 {
        let ino = self.dirs.get_mut(&dir).unwrap().remove(name).unwrap();
        let n = self.nodes.get_mut(&ino).unwrap();
        n.nlink -= 1;
        if n.nlink == 0 {
            self.nodes.remove(&ino);
            self.dirs.remove(&ino);
        }
        ino
    }

    fn rename(&mut self, sdir: u64, sname: &[u8], ddir: u64, dname: &[u8], exchange: bool) {
        let src = self.dirs[&sdir][sname];
        let dst = self.dirs[&ddir].get(dname).copied();
        if dst == Some(src) {
            return;
        }
        if exchange {
            let dst = dst.unwrap();
            *self.dirs.get_mut(&sdir).unwrap().get_mut(sname).unwrap() = dst;
            *self.dirs.get_mut(&ddir).unwrap().get_mut(dname).unwrap() = src;
            if sdir != ddir {
                let src_dir = self.nodes[&src].kind == Kind::Dir;
                let dst_dir = self.nodes[&dst].kind == Kind::Dir;
                if src_dir != dst_dir {
                    let (from, to) = if src_dir { (sdir, ddir) } else { (ddir, sdir) };
                    self.nodes.get_mut(&from).unwrap().nlink -= 1;
                    self.nodes.get_mut(&to).unwrap().nlink += 1;
                }
            }
            return;
        }
        self.dirs.get_mut(&sdir).unwrap().remove(sname);
        if let Some(victim) = dst {
            self.dirs.get_mut(&ddir).unwrap().remove(dname);
            if self.nodes[&victim].kind == Kind::Dir {
                self.nodes.remove(&victim);
                self.dirs.remove(&victim);
                self.nodes.get_mut(&ddir).unwrap().nlink -= 1;
            } else {
                let n = self.nodes.get_mut(&victim).unwrap();
                n.nlink -= 1;
                if n.nlink == 0 {
                    self.nodes.remove(&victim);
                }
            }
        }
        self.dirs
            .get_mut(&ddir)
            .unwrap()
            .insert(dname.to_vec(), src);
        let is_dir = self.nodes[&src].kind == Kind::Dir;
        if is_dir && sdir != ddir {
            self.nodes.get_mut(&sdir).unwrap().nlink -= 1;
            self.nodes.get_mut(&ddir).unwrap().nlink += 1;
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum Op {
    Create(u64, Vec<u8>),
    Mkdir(u64, Vec<u8>),
    Symlink(u64, Vec<u8>, Vec<u8>),
    Link(u64, u64, Vec<u8>),
    Unlink(u64, Vec<u8>),
    Rmdir(u64, Vec<u8>),
    Rename(u64, Vec<u8>, u64, Vec<u8>, u32),
    Exchange(u64, Vec<u8>, u64, Vec<u8>),
    SetX(u64, Vec<u8>, Vec<u8>, u32),
    RemoveX(u64, Vec<u8>),
    Write(u64, u64, Vec<u8>),
    Clone(u64, u64, u64, u64, u64),
    Truncate(u64, u64),
    Invalid(InvalidOp),
}

#[derive(Clone, Debug)]
pub(crate) enum InvalidOp {
    Missing(u64),
    Exists(u64, Vec<u8>),
    NotEmpty(u64, Vec<u8>),
    IsDir(u64, Vec<u8>),
    NotDir(u64),
    NoReplace(u64, Vec<u8>, u64, Vec<u8>),
    DirIntoSelf(u64, Vec<u8>, u64, Vec<u8>),
}

pub(crate) enum Effect {
    None,
    Created(InodeRef, Kind, Vec<u8>),
}

fn reference<D: crate::storage::BlockDevice>(v: &mut Volume<D>, ino: u64) -> InodeRef {
    v.inode_ref(ino)
        .unwrap_or_else(|e| panic!("missing inode {ino}: {e:?}"))
}

pub(crate) fn execute<D: crate::storage::BlockDevice>(
    v: &mut Volume<D>,
    op: &Op,
) -> Result<Effect, NxfsError> {
    match op {
        Op::Create(d, n) => {
            let d = reference(v, *d);
            v.create(d, n, 0o644)
                .map(|r| Effect::Created(r, Kind::File, Vec::new()))
        }
        Op::Mkdir(d, n) => {
            let d = reference(v, *d);
            v.mkdir(d, n, 0o755)
                .map(|r| Effect::Created(r, Kind::Dir, Vec::new()))
        }
        Op::Symlink(d, n, target) => {
            let d = reference(v, *d);
            v.symlink(d, n, target)
                .map(|r| Effect::Created(r, Kind::Symlink, target.clone()))
        }
        Op::Link(ino, d, n) => {
            let ino = reference(v, *ino);
            let d = reference(v, *d);
            v.link(ino, d, n)?;
            Ok(Effect::None)
        }
        Op::Unlink(d, n) => {
            let d = reference(v, *d);
            v.unlink(d, n)?;
            Ok(Effect::None)
        }
        Op::Rmdir(d, n) => {
            let d = reference(v, *d);
            v.rmdir(d, n)?;
            Ok(Effect::None)
        }
        Op::Rename(sd, sn, dd, dn, flags) => {
            let sd = reference(v, *sd);
            let dd = reference(v, *dd);
            v.rename(sd, sn, dd, dn, *flags)?;
            Ok(Effect::None)
        }
        Op::Exchange(sd, sn, dd, dn) => {
            let sd = reference(v, *sd);
            let dd = reference(v, *dd);
            v.rename(sd, sn, dd, dn, RENAME_EXCHANGE)?;
            Ok(Effect::None)
        }
        Op::SetX(ino, n, value, flags) => {
            let ino = reference(v, *ino);
            v.set_xattr(ino, n, value, *flags)?;
            Ok(Effect::None)
        }
        Op::RemoveX(ino, n) => {
            let ino = reference(v, *ino);
            v.remove_xattr(ino, n)?;
            Ok(Effect::None)
        }
        Op::Write(ino, off, data) => {
            let ino = reference(v, *ino);
            v.write_at(ino, *off, data)?;
            Ok(Effect::None)
        }
        Op::Clone(src, src_off, dst, dst_off, len) => {
            let src = reference(v, *src);
            let dst = reference(v, *dst);
            v.clone_range(src, *src_off, dst, *dst_off, *len)?;
            Ok(Effect::None)
        }
        Op::Truncate(ino, size) => {
            let ino = reference(v, *ino);
            v.truncate(ino, *size)?;
            Ok(Effect::None)
        }
        Op::Invalid(i) => match i {
            InvalidOp::Missing(d) => {
                let d = reference(v, *d);
                v.unlink(d, b"missing").map(|_| Effect::None)
            }
            InvalidOp::Exists(d, n) => {
                let d = reference(v, *d);
                v.create(d, n, 0o644).map(|_| Effect::None)
            }
            InvalidOp::NotEmpty(d, n) => {
                let d = reference(v, *d);
                v.rmdir(d, n).map(|_| Effect::None)
            }
            InvalidOp::IsDir(d, n) => {
                let d = reference(v, *d);
                v.unlink(d, n).map(|_| Effect::None)
            }
            InvalidOp::NotDir(ino) => {
                let ino = reference(v, *ino);
                v.create(ino, b"bad", 0o644).map(|_| Effect::None)
            }
            InvalidOp::NoReplace(sd, sn, dd, dn) => {
                let sd = reference(v, *sd);
                let dd = reference(v, *dd);
                v.rename(sd, sn, dd, dn, RENAME_NOREPLACE)
                    .map(|_| Effect::None)
            }
            InvalidOp::DirIntoSelf(sd, sn, dd, dn) => {
                let sd = reference(v, *sd);
                let dd = reference(v, *dd);
                v.rename(sd, sn, dd, dn, 0).map(|_| Effect::None)
            }
        },
    }
}

pub(crate) fn apply(model: &mut Model, op: &Op, effect: Effect) {
    match op {
        Op::Create(d, n) | Op::Mkdir(d, n) => {
            let Effect::Created(r, kind, bytes) = effect else {
                panic!("create effect")
            };
            model.add(r.ino, kind, bytes);
            model.dirs.get_mut(d).unwrap().insert(n.clone(), r.ino);
            if kind == Kind::Dir {
                model.nodes.get_mut(d).unwrap().nlink += 1;
            }
        }
        Op::Symlink(d, n, target) => {
            let Effect::Created(r, kind, bytes) = effect else {
                panic!("symlink effect")
            };
            model.add(r.ino, kind, bytes);
            model.dirs.get_mut(d).unwrap().insert(n.clone(), r.ino);
            debug_assert_eq!(model.nodes[&r.ino].bytes, *target);
        }
        Op::Link(ino, d, n) => {
            model.dirs.get_mut(d).unwrap().insert(n.clone(), *ino);
            model.nodes.get_mut(ino).unwrap().nlink += 1;
        }
        Op::Unlink(d, n) => {
            model.remove_link(*d, n);
        }
        Op::Rmdir(d, n) => {
            let ino = model.dirs.get_mut(d).unwrap().remove(n).unwrap();
            model.nodes.remove(&ino);
            model.dirs.remove(&ino);
            model.nodes.get_mut(d).unwrap().nlink -= 1;
        }
        Op::Rename(sd, sn, dd, dn, flags) => {
            assert_eq!(*flags, 0);
            model.rename(*sd, sn, *dd, dn, false);
        }
        Op::Exchange(sd, sn, dd, dn) => model.rename(*sd, sn, *dd, dn, true),
        Op::SetX(ino, n, value, _) => {
            model
                .nodes
                .get_mut(ino)
                .unwrap()
                .xattrs
                .insert(n.clone(), value.clone());
        }
        Op::RemoveX(ino, n) => {
            model.nodes.get_mut(ino).unwrap().xattrs.remove(n);
        }
        Op::Write(ino, off, data) => {
            let bytes = &mut model.nodes.get_mut(ino).unwrap().bytes;
            let end = *off as usize + data.len();
            bytes.resize(bytes.len().max(end), 0);
            bytes[*off as usize..end].copy_from_slice(data);
        }
        Op::Clone(src, src_off, dst, dst_off, len) => {
            if *len == 0 {
                return;
            }
            let data =
                model.nodes[src].bytes[*src_off as usize..(*src_off + len) as usize].to_vec();
            let bytes = &mut model.nodes.get_mut(dst).unwrap().bytes;
            let end = (*dst_off + len) as usize;
            bytes.resize(bytes.len().max(end), 0);
            bytes[*dst_off as usize..end].copy_from_slice(&data);
        }
        Op::Truncate(ino, size) => model
            .nodes
            .get_mut(ino)
            .unwrap()
            .bytes
            .resize(*size as usize, 0),
        Op::Invalid(_) => panic!("invalid operation cannot affect model"),
    }
}

fn expected_error(op: &Op) -> NxfsError {
    match op {
        Op::Invalid(InvalidOp::Missing(_)) => NxfsError::NotFound,
        Op::Invalid(InvalidOp::Exists(_, _)) => NxfsError::Exist,
        Op::Invalid(InvalidOp::NotEmpty(_, _)) => NxfsError::NotEmp,
        Op::Invalid(InvalidOp::IsDir(_, _)) => NxfsError::IsDir,
        Op::Invalid(InvalidOp::NotDir(_)) => NxfsError::NotDir,
        Op::Invalid(InvalidOp::NoReplace(_, _, _, _)) => NxfsError::Exist,
        Op::Invalid(InvalidOp::DirIntoSelf(_, _, _, _)) => NxfsError::Invalid,
        _ => panic!("not an invalid op"),
    }
}

fn choose<T: Clone>(rng: &mut Rng, values: &[T]) -> T {
    values[rng.below(values.len() as u64) as usize].clone()
}

fn fresh_name(rng: &mut Rng, step: usize) -> Vec<u8> {
    alloc::format!("n{:04x}-{step}", rng.next() & 0xffff).into_bytes()
}

pub(crate) fn generate(model: &Model, rng: &mut Rng, step: usize) -> Op {
    let dirs = model.all_dirs();
    let links = model.links(None);
    let file_links = model.links(Some(Kind::File));
    let dir_links = model.links(Some(Kind::Dir));
    let files = model.files();
    let xfiles: Vec<(u64, Vec<u8>)> = model
        .nodes
        .iter()
        .flat_map(|(&ino, n)| n.xattrs.keys().map(move |name| (ino, name.clone())))
        .collect();
    let empty_dirs: Vec<(u64, Vec<u8>, u64)> = dir_links
        .iter()
        .filter(|(_, _, ino)| model.dirs[ino].is_empty())
        .cloned()
        .collect();
    let populated_dirs: Vec<(u64, Vec<u8>, u64)> = dir_links
        .iter()
        .filter(|(_, _, ino)| !model.dirs[ino].is_empty())
        .cloned()
        .collect();

    match step % 24 {
        0 => Op::Create(choose(rng, &dirs), fresh_name(rng, step)),
        1 if dir_links.len() < 12 => Op::Mkdir(choose(rng, &dirs), fresh_name(rng, step)),
        2 => Op::Symlink(
            choose(rng, &dirs),
            fresh_name(rng, step),
            b"target".to_vec(),
        ),
        3 if !file_links.is_empty() => {
            let (_, _, ino) = choose(rng, &file_links);
            Op::Link(ino, choose(rng, &dirs), fresh_name(rng, step))
        }
        4 if !file_links.is_empty() => {
            let (dir, name, ino) = choose(rng, &file_links);
            let refs = model
                .links(None)
                .iter()
                .filter(|(_, _, other)| *other == ino)
                .count();
            if refs > 1 || file_links.len() > 3 {
                Op::Unlink(dir, name)
            } else {
                Op::Create(choose(rng, &dirs), fresh_name(rng, step))
            }
        }
        5 if !empty_dirs.is_empty() => {
            let (dir, name, _) = choose(rng, &empty_dirs);
            Op::Rmdir(dir, name)
        }
        6 if file_links.len() >= 2 => {
            let (sd, sn, sino) = choose(rng, &file_links);
            let targets: Vec<_> = file_links
                .iter()
                .filter(|(_, _, ino)| *ino != sino)
                .cloned()
                .collect();
            let (dd, dn, _) = choose(rng, &targets);
            Op::Rename(sd, sn, dd, dn, 0)
        }
        7 if !file_links.is_empty() => {
            let (sd, sn, _) = choose(rng, &file_links);
            Op::Rename(sd, sn, choose(rng, &dirs), fresh_name(rng, step), 0)
        }
        8 if !file_links.is_empty() => {
            let (sd, sn, _) = choose(rng, &file_links);
            let target = choose(rng, &file_links);
            Op::Invalid(InvalidOp::NoReplace(sd, sn, target.0, target.1))
        }
        9 if !empty_dirs.is_empty() && !dir_links.is_empty() => {
            let (sd, sn, ino) = choose(rng, &empty_dirs);
            let candidates: Vec<_> = empty_dirs
                .iter()
                .filter(|(_, _, target)| *target != ino)
                .cloned()
                .collect();
            if candidates.is_empty() {
                Op::Mkdir(choose(rng, &dirs), fresh_name(rng, step))
            } else {
                let (dd, dn, _) = choose(rng, &candidates);
                Op::Rename(sd, sn, dd, dn, 0)
            }
        }
        10 if file_links.len() >= 2 => {
            let (sd, sn, sino) = choose(rng, &file_links);
            let candidates: Vec<_> = file_links
                .iter()
                .filter(|(_, _, ino)| *ino != sino)
                .cloned()
                .collect();
            if candidates.is_empty() {
                Op::Create(ROOT_INO, fresh_name(rng, step))
            } else {
                let (dd, dn, _) = choose(rng, &candidates);
                Op::Exchange(sd, sn, dd, dn)
            }
        }
        11 if !files.is_empty() => {
            let ino = choose(rng, &files);
            let name = choose(rng, &XNAMES);
            let len = if step % 48 == 11 {
                5 * 1024
            } else {
                3 + step % 19
            };
            Op::SetX(
                ino,
                name.to_vec(),
                vec![step as u8; len],
                if model.nodes[&ino].xattrs.contains_key(name) {
                    0
                } else {
                    XATTR_CREATE
                },
            )
        }
        12 if !xfiles.is_empty() => {
            let (ino, name) = choose(rng, &xfiles);
            Op::RemoveX(ino, name)
        }
        13 if !files.is_empty() => {
            let ino = choose(rng, &files);
            let off = (step % 97) as u64;
            let len = 1 + step % 64;
            Op::Write(ino, off, vec![step as u8; len])
        }
        14 if !files.is_empty() => {
            let ino = choose(rng, &files);
            let off = model.nodes[&ino].bytes.len() as u64;
            Op::Write(ino, off, vec![(step / 3) as u8; 1 + step % 127])
        }
        15 if !files.is_empty() => {
            let ino = choose(rng, &files);
            Op::Write(ino, (step % 5) as u64 * 4096, vec![step as u8; 6 * 1024])
        }
        23 if files.len() >= 2 => {
            let src = choose(rng, &files);
            let dst = choose(rng, &files);
            let src_len = model.nodes[&src].bytes.len();
            let len = (src_len.min(4096)) as u64;
            if src == dst || len == 0 {
                let other = files.iter().copied().find(|&ino| ino != src).unwrap();
                Op::Clone(src, 0, other, (step % 3) as u64 * 4096, len)
            } else {
                Op::Clone(src, 0, dst, (step % 3) as u64 * 4096, len)
            }
        }
        16 if !files.is_empty() => {
            let ino = choose(rng, &files);
            Op::Truncate(ino, (step % 13) as u64 * 1024 / 2)
        }
        17 => Op::Invalid(InvalidOp::Missing(choose(rng, &dirs))),
        18 if !links.is_empty() => {
            let (dir, name, _) = choose(rng, &links);
            Op::Invalid(InvalidOp::Exists(dir, name))
        }
        19 if !populated_dirs.is_empty() => {
            let (dir, name, _) = choose(rng, &populated_dirs);
            Op::Invalid(InvalidOp::NotEmpty(dir, name))
        }
        20 if !dir_links.is_empty() => {
            let (dir, name, _) = choose(rng, &dir_links);
            Op::Invalid(InvalidOp::IsDir(dir, name))
        }
        21 if !model.files().is_empty() => {
            Op::Invalid(InvalidOp::NotDir(choose(rng, &model.files())))
        }
        22 if dir_links
            .iter()
            .any(|(_, _, ino)| !model.dirs[ino].is_empty()) =>
        {
            let (_, _, parent) = choose(rng, &populated_dirs);
            let (sd, sn, ino) = choose(rng, &dir_links);
            if !model.is_ancestor(ino, parent) {
                Op::Create(ROOT_INO, fresh_name(rng, step))
            } else {
                Op::Invalid(InvalidOp::DirIntoSelf(
                    sd,
                    sn,
                    parent,
                    fresh_name(rng, step),
                ))
            }
        }
        _ => Op::Create(choose(rng, &dirs), fresh_name(rng, step)),
    }
}

pub(crate) fn matches_model<D: crate::storage::BlockDevice>(
    v: &mut Volume<D>,
    expected: &Model,
) -> bool {
    let got = snapshot_model(v);
    got.nodes == expected.nodes && got.dirs == expected.dirs
}

fn snapshot_model<D: crate::storage::BlockDevice>(v: &mut Volume<D>) -> Model {
    let root = v.root().unwrap();
    let mut model = Model::from_volume(v);
    let mut queue = vec![(ROOT_INO, root)];
    while let Some((dir, r)) = queue.pop() {
        let mut got = BTreeMap::new();
        let mut cookie = 0;
        loop {
            let batch = v.readdir(r, cookie, 32).unwrap();
            let Some(last) = batch.last() else { break };
            cookie = last.next;
            for entry in batch {
                let duplicate = got.insert(entry.name.clone(), entry.ino).is_some();
                assert!(!duplicate, "duplicate directory entry in {dir}");
                let child = v.inode_ref(entry.ino).unwrap();
                if let alloc::collections::btree_map::Entry::Vacant(slot) =
                    model.nodes.entry(entry.ino)
                {
                    let actual = v.getattr(child).unwrap();
                    let kind = if actual.is_dir() {
                        Kind::Dir
                    } else if actual.mode & 0o170000 == S_IFLNK {
                        Kind::Symlink
                    } else {
                        Kind::File
                    };
                    let bytes = match kind {
                        Kind::Symlink => v.readlink(child).unwrap(),
                        Kind::File => {
                            let mut bytes = vec![0; actual.size as usize];
                            let n = v.read_at(child, 0, &mut bytes).unwrap();
                            bytes.truncate(n);
                            bytes
                        }
                        Kind::Dir => Vec::new(),
                    };
                    let mut xattrs = BTreeMap::new();
                    let mut names = v.list_xattr(child).unwrap();
                    names.sort();
                    for name in names {
                        let value = v.get_xattr(child, &name).unwrap();
                        xattrs.insert(name, value);
                    }
                    slot.insert(ModelNode {
                        kind,
                        nlink: actual.nlink,
                        bytes,
                        xattrs,
                    });
                    if kind == Kind::Dir {
                        model.dirs.insert(entry.ino, BTreeMap::new());
                        queue.push((entry.ino, child));
                    }
                }
            }
        }
        model.dirs.insert(dir, got);
    }
    model
}

pub(crate) fn setup_model<D: crate::storage::BlockDevice>(v: &mut Volume<D>) -> Model {
    let root = v.root().unwrap();
    let mut model = Model::from_volume(v);
    for (name, kind) in [(b"a".as_slice(), Kind::Dir), (b"b".as_slice(), Kind::Dir)] {
        let r = match kind {
            Kind::Dir => v.mkdir(root, name, 0o755).unwrap(),
            _ => unreachable!(),
        };
        model.add(r.ino, kind, Vec::new());
        model
            .dirs
            .get_mut(&ROOT_INO)
            .unwrap()
            .insert(name.to_vec(), r.ino);
        model.nodes.get_mut(&ROOT_INO).unwrap().nlink += 1;
    }
    for i in 0..6 {
        let name = alloc::format!("f{i}");
        let r = v.create(root, name.as_bytes(), 0o644).unwrap();
        model.add(r.ino, Kind::File, Vec::new());
        model
            .dirs
            .get_mut(&ROOT_INO)
            .unwrap()
            .insert(name.into_bytes(), r.ino);
    }
    model
}

fn setup() -> (Volume<MemoryDisk>, Model) {
    let mut v = Volume::format_features(
        MemoryDisk::new(65_536),
        UUID,
        HKEY,
        (1000, 0),
        1024,
        WITH_INLINE,
    )
    .unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 50_000,
    })
    .unwrap();
    let model = setup_model(&mut v);
    (v, model)
}

fn run(seed: u64, steps: usize) {
    let mut rng = Rng(seed | 1);
    let (mut v, mut model) = setup();
    for step in 0..steps {
        let op = generate(&model, &mut rng, step);
        if !matches!(op, Op::Invalid(_)) && step % 73 == 0 {
            Volume::<MemoryDisk>::test_enable_undo_successful_call(true);
            let forced = execute(&mut v, &op);
            Volume::<MemoryDisk>::test_enable_undo_successful_call(false);
            // (A clone from behind the end of a file has nothing to do.)
            let nothing = matches!(op, Op::Clone(..)) && forced.is_ok();
            assert!(
                nothing || matches!(forced, Err(NxfsError::Invalid)),
                "seed={seed:#x} step={step} op={op:?}"
            );
            v.sync().unwrap();
            assert!(
                matches_model(&mut v, &model),
                "rollback mismatch seed={seed:#x} step={step} op={op:?}"
            );
        }

        let result = execute(&mut v, &op);
        if matches!(op, Op::Invalid(_)) {
            assert_eq!(
                result.map(|_| ()),
                Err(expected_error(&op)),
                "seed={seed:#x} step={step} op={op:?}"
            );
        } else {
            let effect =
                result.unwrap_or_else(|e| panic!("seed={seed:#x} step={step} error={e:?}"));
            apply(&mut model, &op, effect);
            if matches!(op, Op::Clone(..)) {
                v.sync().unwrap();
                assert!(
                    matches_model(&mut v, &model),
                    "clone mismatch seed={seed:#x} step={step} op={op:?}"
                );
            }
        }

        if step % 91 == 0 {
            v.sync().unwrap();
        }
        if step % 150 == 0 && step != 0 {
            let dev = v.unmount().unwrap();
            v = Volume::mount(dev, false, (5000, 0)).unwrap();
            v.set_durability(Durability::Batched {
                max_dirty_nodes: 50_000,
            })
            .unwrap();
        }
        if step % 100 == 99 || step + 1 == steps {
            v.sync().unwrap();
            assert!(
                matches_model(&mut v, &model),
                "seed={seed:#x} step={step} op={op:?}"
            );
            let report = v.check();
            assert!(report.ok(), "fsck: {:#?}", report.problems);
        }
    }
}

#[test]
fn seeded_model_ops_with_forced_rollbacks() {
    let start = std::time::Instant::now();
    for seed in SEEDS {
        run(seed, 600);
    }
    std::println!("MODEL_OPS elapsed {:?}", start.elapsed());
}

#[test]
#[ignore = "long seeded namespace/model run"]
fn seeded_model_ops_long() {
    for seed in 0..6 {
        run(SEEDS[seed as usize % SEEDS.len()] ^ seed, 3_000);
    }
}
