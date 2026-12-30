// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Deterministic POSIX ACL and extended `statx()` fixture generator and
//! on-disk `statx()` oracle for `kmod/linux/test/run-statx.sh`.
//!
//! Subcommands:
//!   acl_statx_fixtures generate --out-dir <DIR> [--host-uid <U>] [--host-gid <G>] [--host-groups <CSV>]
//!   acl_statx_fixtures dump-engine-statx <IMG> [display-prefix]

use std::collections::BTreeMap;
use std::env;
use std::fmt::Write as FmtWrite;
use std::fs::{self, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use nxfs::engine::format::{DEFAULT_GROUP_BLOCKS, WITH_INLINE, WITH_LZ4};
use nxfs::engine::fs::{
    INODE_COMPRESS, InodeItem, InodeRef, S_IFBLK, S_IFCHR, S_IFDIR, S_IFIFO, S_IFMT, S_IFREG,
    S_IFSOCK, Volume,
};
use nxfs::storage::{BLOCK_SIZE, BlockDevice, FileDisk, MemoryDisk};

const TOTAL_BLOCKS: u64 = 8192;
const BASE_TIME: u64 = 1_700_000_000;

const ACL_USER_OBJ: u16 = 0x01;
const ACL_USER: u16 = 0x02;
const ACL_GROUP_OBJ: u16 = 0x04;
const ACL_GROUP: u16 = 0x08;
const ACL_MASK: u16 = 0x10;
const ACL_OTHER: u16 = 0x20;

const PERM_R: u16 = 4;
const PERM_W: u16 = 2;
const PERM_X: u16 = 1;

#[derive(Clone, Debug)]
struct Persona {
    name: String,
    uid: u32,
    gid: u32,
    supp: Vec<u32>,
}

impl Persona {
    fn in_group(&self, g: u32) -> bool {
        self.gid == g || self.supp.contains(&g)
    }
}

#[derive(Clone, Debug)]
struct PosixAcl {
    user_obj: u16,
    users: BTreeMap<u32, u16>,
    group_obj: u16,
    groups: BTreeMap<u32, u16>,
    mask: Option<u16>,
    other: u16,
}

impl PosixAcl {
    fn new(user_obj: u16, group_obj: u16, other: u16, mask: Option<u16>) -> Self {
        Self {
            user_obj: user_obj & 7,
            users: BTreeMap::new(),
            group_obj: group_obj & 7,
            groups: BTreeMap::new(),
            mask: mask.map(|m| m & 7),
            other: other & 7,
        }
    }

    fn add_user(&mut self, uid: u32, perm: u16) -> &mut Self {
        self.users.insert(uid, perm & 7);
        self
    }

    fn add_group(&mut self, gid: u32, perm: u16) -> &mut Self {
        self.groups.insert(gid, perm & 7);
        self
    }

    fn is_extended(&self) -> bool {
        !self.users.is_empty() || !self.groups.is_empty()
    }

    fn effective_mask(&self) -> u16 {
        self.mask.unwrap_or(7)
    }

    /// Permission mode bits matching POSIX.1e (`USER_OBJ`, `MASK`/`GROUP_OBJ`, `OTHER`).
    fn mode_perm(&self) -> u32 {
        let g = self.mask.unwrap_or(self.group_obj);
        (u32::from(self.user_obj) << 6) | (u32::from(g) << 3) | u32::from(self.other)
    }

    fn encode(&self) -> Result<Vec<u8>, String> {
        if self.is_extended() && self.mask.is_none() {
            return Err("extended POSIX ACL requires ACL_MASK".into());
        }
        let count = 3 + self.users.len() + self.groups.len() + usize::from(self.mask.is_some());
        let mut out = Vec::with_capacity(4 + count * 8);
        out.extend_from_slice(&2u32.to_le_bytes());
        let push = |buf: &mut Vec<u8>, tag: u16, perm: u16, id: u32| {
            buf.extend_from_slice(&tag.to_le_bytes());
            buf.extend_from_slice(&perm.to_le_bytes());
            buf.extend_from_slice(&id.to_le_bytes());
        };
        push(&mut out, ACL_USER_OBJ, self.user_obj, u32::MAX);
        for (&uid, &perm) in &self.users {
            push(&mut out, ACL_USER, perm, uid);
        }
        push(&mut out, ACL_GROUP_OBJ, self.group_obj, u32::MAX);
        for (&gid, &perm) in &self.groups {
            push(&mut out, ACL_GROUP, perm, gid);
        }
        if let Some(m) = self.mask {
            push(&mut out, ACL_MASK, m, u32::MAX);
        }
        push(&mut out, ACL_OTHER, self.other, u32::MAX);
        Ok(out)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TargetKind {
    File,
    Script,
    Dir,
}

impl TargetKind {
    fn as_str(self) -> &'static str {
        match self {
            TargetKind::File => "file",
            TargetKind::Script => "script",
            TargetKind::Dir => "dir",
        }
    }
}

struct AclTarget {
    rel_path: String,
    kind: TargetKind,
    uid: u32,
    gid: u32,
    mode_perm: u32,
    access_acl: Option<PosixAcl>,
}

/// Evaluate IEEE 1003.1e POSIX ACL access check (as implemented by Linux
/// `acl_permission_check` + `posix_acl_permission`) for a non-root subject.
fn eval_posix_acl(target: &AclTarget, subject: &Persona, want: u16) -> bool {
    if subject.uid == target.uid {
        let perm = ((target.mode_perm >> 6) & 7) as u16;
        return (perm & want) == want;
    }
    if let Some(acl) = &target.access_acl {
        let mask = acl.effective_mask();
        if let Some(&uperm) = acl.users.get(&subject.uid) {
            return (uperm & mask & want) == want;
        }
        let mut matched_group = false;
        if subject.in_group(target.gid) {
            matched_group = true;
            if (acl.group_obj & mask & want) == want {
                return true;
            }
        }
        for (&gid, &gperm) in &acl.groups {
            if subject.in_group(gid) {
                matched_group = true;
                if (gperm & mask & want) == want {
                    return true;
                }
            }
        }
        if matched_group {
            return false;
        }
        return (acl.other & want) == want;
    }
    eval_mode_only(target, subject, want)
}

/// Evaluate plain Unix mode bits only (ignoring ACL xattrs, matching FUSE
/// `DefaultPermissions` when `FUSE_POSIX_ACL` is not negotiated).
fn eval_mode_only(target: &AclTarget, subject: &Persona, want: u16) -> bool {
    let perm = if subject.uid == target.uid {
        ((target.mode_perm >> 6) & 7) as u16
    } else if subject.in_group(target.gid) {
        ((target.mode_perm >> 3) & 7) as u16
    } else {
        (target.mode_perm & 7) as u16
    };
    (perm & want) == want
}

fn encode_rdev(major: u32, minor: u32) -> u64 {
    u64::from((minor & 0xff) | ((major & 0xfff) << 8) | ((minor & 0xfff00) << 12))
}

fn decode_rdev(mode: u32, rdev: u64) -> (u32, u32) {
    let ty = mode & S_IFMT;
    if ty != S_IFCHR && ty != S_IFBLK {
        return (0, 0);
    }
    let d = rdev as u32;
    let major = (d & 0xfff00) >> 8;
    let minor = (d & 0xff) | ((d >> 12) & 0xfff00);
    (major, minor)
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn quote_path(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if b == b'\\' {
            out.push_str("\\\\");
        } else if !(0x20..0x7f).contains(&b) {
            let _ = write!(out, "\\{b:03o}");
        } else {
            out.push(b as char);
        }
    }
    out
}

fn write_disk_image(disk: &MemoryDisk, path: &Path) -> Result<(), String> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(path)
        .map_err(|e| format!("create {}: {e}", path.display()))?;
    let total = disk.total_blocks();
    file.set_len(total * BLOCK_SIZE as u64)
        .map_err(|e| format!("set_len {}: {e}", path.display()))?;
    let mut blk = [0u8; BLOCK_SIZE];
    for b in 0..total {
        disk.read_block(b, &mut blk)
            .map_err(|e| format!("read_block {b}: errno {e}"))?;
        if blk.iter().all(|&x| x == 0) {
            continue;
        }
        file.write_all_at(&blk, b * BLOCK_SIZE as u64)
            .map_err(|e| format!("write block {b} to {}: {e}", path.display()))?;
    }
    file.sync_data()
        .map_err(|e| format!("sync {}: {e}", path.display()))?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn create_acl_file(
    vol: &mut Volume<MemoryDisk>,
    parent: InodeRef,
    name: &str,
    uid: u32,
    gid: u32,
    content: &[u8],
    kind: TargetKind,
    mode_perm: u32,
    access_acl: Option<PosixAcl>,
    targets: &mut Vec<AclTarget>,
) -> Result<(), String> {
    vol.set_creator(uid, gid);
    let mode = access_acl.as_ref().map_or(mode_perm, PosixAcl::mode_perm);
    let f = vol
        .create(parent, name.as_bytes(), mode)
        .map_err(|e| format!("create {name}: {e}"))?;
    vol.write_at(f, 0, content)
        .map_err(|e| format!("write {name}: {e}"))?;
    if let Some(ref acl) = access_acl {
        let bytes = acl.encode()?;
        vol.set_xattr(f, b"system.posix_acl_access", &bytes, 0)
            .map_err(|e| format!("set_xattr access ACL on {name}: {e}"))?;
    }
    targets.push(AclTarget {
        rel_path: format!("/acl/{name}"),
        kind,
        uid,
        gid,
        mode_perm: mode,
        access_acl,
    });
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn create_acl_dir(
    vol: &mut Volume<MemoryDisk>,
    parent: InodeRef,
    name: &str,
    uid: u32,
    gid: u32,
    mode_perm: u32,
    access_acl: Option<PosixAcl>,
    default_acl: Option<PosixAcl>,
    targets: &mut Vec<AclTarget>,
    default_acls: &mut Vec<(String, Vec<u8>)>,
) -> Result<(), String> {
    vol.set_creator(uid, gid);
    let mode = access_acl.as_ref().map_or(mode_perm, PosixAcl::mode_perm);
    let d = vol
        .mkdir(parent, name.as_bytes(), mode)
        .map_err(|e| format!("mkdir {name}: {e}"))?;
    let probe = vol
        .create(d, b"probe", 0o644)
        .map_err(|e| format!("create {name}/probe: {e}"))?;
    vol.write_at(probe, 0, b"probe\n")
        .map_err(|e| format!("write {name}/probe: {e}"))?;
    if let Some(ref acl) = access_acl {
        let bytes = acl.encode()?;
        vol.set_xattr(d, b"system.posix_acl_access", &bytes, 0)
            .map_err(|e| format!("set_xattr access ACL on {name}: {e}"))?;
    }
    if let Some(ref def) = default_acl {
        let bytes = def.encode()?;
        vol.set_xattr(d, b"system.posix_acl_default", &bytes, 0)
            .map_err(|e| format!("set_xattr default ACL on {name}: {e}"))?;
        default_acls.push((format!("/acl/{name}"), bytes));
    }
    targets.push(AclTarget {
        rel_path: format!("/acl/{name}"),
        kind: TargetKind::Dir,
        uid,
        gid,
        mode_perm: mode,
        access_acl,
    });
    Ok(())
}

fn build_acl_statx_fixture(
    out_dir: &Path,
    host_uid: Option<u32>,
    host_gid: Option<u32>,
    host_groups: &[u32],
) -> Result<(), String> {
    let host_pair = match (host_uid, host_gid) {
        (Some(u), Some(g)) if u != 0 => Some((u, g)),
        _ => None,
    };

    let collides = |base_u: u32, base_g: u32| -> bool {
        let in_u = |v: u32| v >= base_u && v <= base_u + 99;
        let in_g = |v: u32| v >= base_g && v <= base_g + 99;
        if let Some((hu, hg)) = host_pair
            && (in_u(hu) || in_u(hg) || in_g(hu) || in_g(hg))
        {
            return true;
        }
        host_groups.iter().any(|&g| in_u(g) || in_g(g))
    };

    let (u_base, g_base) = if collides(20_000, 30_000) {
        (40_000u32, 50_000u32)
    } else {
        (20_000u32, 30_000u32)
    };

    let uid_owner = u_base;
    let gid_owner = u_base;
    let uid_alice = u_base + 1;
    let uid_bob = u_base + 2;
    let uid_carol = u_base + 3;
    let uid_dave = u_base + 4;
    let uid_eve = u_base + 5;
    let uid_frank = u_base + 6;
    let gid_other = u_base + 99;
    let gid_named = g_base + 1;

    let mut personas = vec![
        Persona {
            name: "owner".into(),
            uid: uid_owner,
            gid: gid_owner,
            supp: Vec::new(),
        },
        Persona {
            name: "alice".into(),
            uid: uid_alice,
            gid: gid_other,
            supp: Vec::new(),
        },
        Persona {
            name: "bob".into(),
            uid: uid_bob,
            gid: gid_owner,
            supp: vec![gid_named],
        },
        Persona {
            name: "carol".into(),
            uid: uid_carol,
            gid: gid_named,
            supp: Vec::new(),
        },
        Persona {
            name: "dave".into(),
            uid: uid_dave,
            gid: gid_other,
            supp: vec![gid_named],
        },
        Persona {
            name: "eve".into(),
            uid: uid_eve,
            gid: gid_owner,
            supp: Vec::new(),
        },
        Persona {
            name: "frank".into(),
            uid: uid_frank,
            gid: gid_other,
            supp: Vec::new(),
        },
    ];
    if let Some((hu, hg)) = host_pair {
        let mut supp = host_groups.to_vec();
        supp.sort_unstable();
        supp.dedup();
        personas.push(Persona {
            name: "host".into(),
            uid: hu,
            gid: hg,
            supp,
        });
    }

    let uuid = [0x91u8; 16];
    let hkey = [0xa2u8; 16];
    let mut vol = Volume::format_features(
        MemoryDisk::new(TOTAL_BLOCKS as usize),
        uuid,
        hkey,
        (BASE_TIME, 123_456_789),
        DEFAULT_GROUP_BLOCKS,
        WITH_LZ4 | WITH_INLINE,
    )
    .map_err(|e| format!("format acl-statx fixture: {e}"))?;
    let root = vol.root().map_err(|e| format!("root: {e}"))?;

    // ------------------------------------------------------------------
    // 1. /statx subtree: device nodes, FIFOs, sockets, compression flag,
    //    sub-second distinct timestamps, pre-1970 timestamps, hard links,
    //    short/long symlinks, special mode bits.
    // ------------------------------------------------------------------
    vol.set_creator(uid_owner, gid_owner);
    vol.set_now((BASE_TIME + 1, 111_222_333))
        .map_err(|e| format!("set_now: {e}"))?;
    let statx_dir = vol
        .mkdir(root, b"statx", 0o755)
        .map_err(|e| format!("mkdir statx: {e}"))?;

    let compressed = vol
        .create(statx_dir, b"compressed", 0o644)
        .map_err(|e| format!("create compressed: {e}"))?;
    vol.set_compression(compressed, true)
        .map_err(|e| format!("set_compression: {e}"))?;
    let comp_data = vec![0x5au8; 3 * BLOCK_SIZE];
    vol.write_at(compressed, 0, &comp_data)
        .map_err(|e| format!("write compressed: {e}"))?;

    let uncompressed = vol
        .create(statx_dir, b"uncompressed", 0o644)
        .map_err(|e| format!("create uncompressed: {e}"))?;
    let plain_data: Vec<u8> = (0..BLOCK_SIZE)
        .map(|i| (i.wrapping_mul(37)) as u8)
        .collect();
    vol.write_at(uncompressed, 0, &plain_data)
        .map_err(|e| format!("write uncompressed: {e}"))?;

    let inline_small = vol
        .create(statx_dir, b"inline_small", 0o644)
        .map_err(|e| format!("create inline_small: {e}"))?;
    vol.write_at(inline_small, 0, b"small inline bytes\n")
        .map_err(|e| format!("write inline_small: {e}"))?;

    // Distinct crtime / atime / mtime / ctime with non-zero nanoseconds.
    vol.set_now((BASE_TIME + 10, 101_202_303))
        .map_err(|e| format!("set_now: {e}"))?;
    let times_distinct = vol
        .create(statx_dir, b"times_distinct", 0o644)
        .map_err(|e| format!("create times_distinct: {e}"))?;
    vol.set_now((BASE_TIME + 20, 404_505_606))
        .map_err(|e| format!("set_now: {e}"))?;
    vol.write_at(times_distinct, 0, b"timestamps\n")
        .map_err(|e| format!("write times_distinct: {e}"))?;
    vol.set_now((BASE_TIME + 40, 707_808_909))
        .map_err(|e| format!("set_now: {e}"))?;
    vol.setattr(
        times_distinct,
        None,
        None,
        None,
        Some((BASE_TIME + 25, 222_333_444)),
        Some((BASE_TIME + 30, 555_666_777)),
    )
    .map_err(|e| format!("setattr times_distinct: {e}"))?;

    // Pre-1970 whole-second timestamps (FUSE fuser 0.14 handles whole-second
    // negative timestamps accurately; sub-second negative timestamps hit a
    // fuser 0.14 time_from_system_time() bug, so those live in /kmod_extra).
    vol.set_now((-315_619_200i64 as u64, 0))
        .map_err(|e| format!("set_now pre1970: {e}"))?;
    let times_pre1970 = vol
        .create(statx_dir, b"times_pre1970", 0o644)
        .map_err(|e| format!("create times_pre1970: {e}"))?;
    vol.set_now((-10i64 as u64, 0))
        .map_err(|e| format!("set_now pre1970 ctime: {e}"))?;
    vol.setattr(
        times_pre1970,
        None,
        None,
        None,
        Some((-1i64 as u64, 0)),
        Some((-86_400i64 as u64, 0)),
    )
    .map_err(|e| format!("setattr times_pre1970: {e}"))?;

    // Sub-second pre-1970 timestamps in /kmod_extra (verified in VM against
    // the engine oracle; excluded from FUSE comparison due to fuser 0.14's
    // time_from_system_time() bug on non-zero subsec_nanos before UNIX_EPOCH).
    vol.set_now((BASE_TIME + 45, 0))
        .map_err(|e| format!("set_now kmod_extra: {e}"))?;
    let kmod_extra = vol
        .mkdir(root, b"kmod_extra", 0o755)
        .map_err(|e| format!("mkdir kmod_extra: {e}"))?;
    vol.set_now((-315_619_200i64 as u64, 500_000_000))
        .map_err(|e| format!("set_now pre1970 subsec: {e}"))?;
    let times_pre1970_subsec = vol
        .create(kmod_extra, b"times_pre1970_subsec", 0o644)
        .map_err(|e| format!("create times_pre1970_subsec: {e}"))?;
    vol.set_now((-10i64 as u64, 999_999_999))
        .map_err(|e| format!("set_now pre1970 subsec ctime: {e}"))?;
    vol.setattr(
        times_pre1970_subsec,
        None,
        None,
        None,
        Some((-1i64 as u64, 750_000_000)),
        Some((-86_400i64 as u64, 125_000_000)),
    )
    .map_err(|e| format!("setattr times_pre1970_subsec: {e}"))?;

    vol.set_now((BASE_TIME + 50, 987_654_321))
        .map_err(|e| format!("set_now: {e}"))?;
    vol.mknod(statx_dir, b"chr_null", S_IFCHR | 0o666, encode_rdev(1, 3))
        .map_err(|e| format!("mknod chr_null: {e}"))?;
    vol.mknod(
        statx_dir,
        b"chr_ext",
        S_IFCHR | 0o640,
        encode_rdev(259, 300),
    )
    .map_err(|e| format!("mknod chr_ext: {e}"))?;
    vol.mknod(statx_dir, b"blk_sda", S_IFBLK | 0o660, encode_rdev(8, 16))
        .map_err(|e| format!("mknod blk_sda: {e}"))?;
    vol.mknod(
        statx_dir,
        b"blk_ext",
        S_IFBLK | 0o600,
        encode_rdev(259, 512),
    )
    .map_err(|e| format!("mknod blk_ext: {e}"))?;
    vol.mknod(statx_dir, b"fifo_node", S_IFIFO | 0o644, 0)
        .map_err(|e| format!("mknod fifo_node: {e}"))?;
    vol.mknod(statx_dir, b"sock_node", S_IFSOCK | 0o755, 0)
        .map_err(|e| format!("mknod sock_node: {e}"))?;

    let hard_a = vol
        .create(statx_dir, b"hard_a", 0o640)
        .map_err(|e| format!("create hard_a: {e}"))?;
    vol.write_at(hard_a, 0, b"shared hard link\n")
        .map_err(|e| format!("write hard_a: {e}"))?;
    vol.link(hard_a, statx_dir, b"hard_b")
        .map_err(|e| format!("link hard_b: {e}"))?;

    vol.symlink(statx_dir, b"sym_short", b"uncompressed")
        .map_err(|e| format!("symlink sym_short: {e}"))?;
    let long_target = format!("/{}end", "p/".repeat(1500));
    vol.symlink(statx_dir, b"sym_long", long_target.as_bytes())
        .map_err(|e| format!("symlink sym_long: {e}"))?;

    let setuid = vol
        .create(statx_dir, b"setuid_exec", 0o4755)
        .map_err(|e| format!("create setuid_exec: {e}"))?;
    vol.write_at(setuid, 0, b"#!/bin/sh\nexit 0\n")
        .map_err(|e| format!("write setuid_exec: {e}"))?;
    vol.mkdir(statx_dir, b"sticky_dir", 0o1777)
        .map_err(|e| format!("mkdir sticky_dir: {e}"))?;
    vol.mkdir(statx_dir, b"sgid_dir", 0o2755)
        .map_err(|e| format!("mkdir sgid_dir: {e}"))?;

    // ------------------------------------------------------------------
    // 2. /acl subtree: comprehensive POSIX ACL enforcement matrix.
    // ------------------------------------------------------------------
    vol.set_creator(uid_owner, gid_owner);
    vol.set_now((BASE_TIME + 100, 0))
        .map_err(|e| format!("set_now acl: {e}"))?;
    let acl_dir = vol
        .mkdir(root, b"acl", 0o755)
        .map_err(|e| format!("mkdir acl: {e}"))?;

    let mut targets: Vec<AclTarget> = Vec::new();
    let mut default_acls: Vec<(String, Vec<u8>)> = Vec::new();
    let script_body = b"#!/bin/sh\nexit 0\n";

    // (1) Named user grants read denied by mode bits; GROUP_OBJ=--- denies owning group
    // despite mode group bits being r-- (because mode group bits mirror MASK).
    {
        let mut acl = PosixAcl::new(PERM_R | PERM_W, 0, 0, Some(PERM_R));
        acl.add_user(uid_alice, PERM_R);
        if let Some((hu, _)) = host_pair {
            acl.add_user(hu, PERM_R);
        }
        create_acl_file(
            &mut vol,
            acl_dir,
            "f_named_user_allow",
            uid_owner,
            gid_owner,
            b"named user allow\n",
            TargetKind::File,
            0,
            Some(acl),
            &mut targets,
        )?;
    }

    // (2) Named user denies read that mode bits (group=r--, other=r--) would allow.
    {
        let mut acl = PosixAcl::new(PERM_R | PERM_W, PERM_R, PERM_R, Some(PERM_R));
        acl.add_user(uid_bob, 0);
        acl.add_group(gid_named, PERM_R);
        if let Some((hu, _)) = host_pair {
            acl.add_user(hu, 0);
        }
        create_acl_file(
            &mut vol,
            acl_dir,
            "f_named_user_deny",
            uid_owner,
            gid_owner,
            b"named user deny\n",
            TargetKind::File,
            0,
            Some(acl),
            &mut targets,
        )?;
    }

    // (3) Named group grants read (via primary gid or supplementary gid) denied by mode bits.
    {
        let mut acl = PosixAcl::new(PERM_R | PERM_W, 0, 0, Some(PERM_R));
        acl.add_group(gid_named, PERM_R);
        if let Some((_, hg)) = host_pair {
            acl.add_group(hg, PERM_R);
        }
        create_acl_file(
            &mut vol,
            acl_dir,
            "f_named_group_allow",
            uid_owner,
            gid_owner,
            b"named group allow\n",
            TargetKind::File,
            0,
            Some(acl),
            &mut targets,
        )?;
    }

    // (4) Owning group explicitly denied by GROUP_OBJ=--- even though mode group bits = r--
    // (mirrors MASK=r--); owned by (uid_owner, host_gid) when host_gid is present so the
    // unprivileged host user directly observes this case on FUSE vs nxfs.ko.
    {
        let g_own = host_pair.map_or(gid_owner, |(_, hg)| hg);
        let mut acl = PosixAcl::new(PERM_R | PERM_W, 0, 0, Some(PERM_R));
        acl.add_user(uid_alice, PERM_R);
        create_acl_file(
            &mut vol,
            acl_dir,
            "f_group_obj_deny",
            uid_owner,
            g_own,
            b"group obj deny\n",
            TargetKind::File,
            0,
            Some(acl),
            &mut targets,
        )?;
    }

    // (5) Mask limiting on an executable script: named user / owning group / named group
    // all hold r-x, but MASK=r-- strips X (open_ro/access_r ALLOW, access_x/exec DENY),
    // while owner (USER_OBJ=rwx) is NOT limited by MASK.
    {
        let mut acl = PosixAcl::new(PERM_R | PERM_W | PERM_X, PERM_R | PERM_X, 0, Some(PERM_R));
        acl.add_user(uid_alice, PERM_R | PERM_X);
        acl.add_group(gid_named, PERM_R | PERM_X);
        if let Some((hu, _)) = host_pair {
            acl.add_user(hu, PERM_R | PERM_X);
        }
        create_acl_file(
            &mut vol,
            acl_dir,
            "f_mask_limit_script",
            uid_owner,
            gid_owner,
            script_body,
            TargetKind::Script,
            0,
            Some(acl),
            &mut targets,
        )?;
    }

    // (6) Executable script granted via ACL (named user + named group) and denied to bob
    // (named user deny overrides named group) and eve (GROUP_OBJ=---).
    {
        let mut acl = PosixAcl::new(PERM_R | PERM_W | PERM_X, 0, 0, Some(PERM_R | PERM_X));
        acl.add_user(uid_alice, PERM_R | PERM_X);
        acl.add_user(uid_bob, 0);
        acl.add_group(gid_named, PERM_R | PERM_X);
        if let Some((hu, _)) = host_pair {
            acl.add_user(hu, PERM_R | PERM_X);
        }
        create_acl_file(
            &mut vol,
            acl_dir,
            "f_acl_exec_script",
            uid_owner,
            gid_owner,
            script_body,
            TargetKind::Script,
            0,
            Some(acl),
            &mut targets,
        )?;
    }

    // (7) Execute-only ACL entry (--x): access_x ALLOW, open_ro/access_r DENY.
    {
        let mut acl = PosixAcl::new(PERM_R | PERM_W | PERM_X, 0, 0, Some(PERM_X));
        acl.add_user(uid_alice, PERM_X);
        create_acl_file(
            &mut vol,
            acl_dir,
            "f_acl_x_only",
            uid_owner,
            gid_owner,
            b"exec-only probe\n",
            TargetKind::File,
            0,
            Some(acl),
            &mut targets,
        )?;
    }

    // (8)-(10) Mode-only baseline files (no ACL): FUSE and nxfs.ko must agree identically.
    {
        let (o_u, o_g) = host_pair.unwrap_or((uid_owner, gid_owner));
        create_acl_file(
            &mut vol,
            acl_dir,
            "f_mode_only_owner",
            o_u,
            o_g,
            b"mode only owner\n",
            TargetKind::File,
            0o600,
            None,
            &mut targets,
        )?;
        create_acl_file(
            &mut vol,
            acl_dir,
            "f_mode_only_other_allow",
            uid_owner,
            gid_owner,
            b"mode only other allow\n",
            TargetKind::File,
            0o644,
            None,
            &mut targets,
        )?;
        create_acl_file(
            &mut vol,
            acl_dir,
            "f_mode_only_other_deny",
            uid_owner,
            gid_owner,
            b"mode only other deny\n",
            TargetKind::File,
            0o600,
            None,
            &mut targets,
        )?;
    }

    // (11) Directory: named user grants r-x; GROUP_OBJ=--- denies owning group.
    {
        let mut acl = PosixAcl::new(PERM_R | PERM_W | PERM_X, 0, 0, Some(PERM_R | PERM_X));
        acl.add_user(uid_alice, PERM_R | PERM_X);
        if let Some((hu, _)) = host_pair {
            acl.add_user(hu, PERM_R | PERM_X);
        }
        create_acl_dir(
            &mut vol,
            acl_dir,
            "d_named_user_allow",
            uid_owner,
            gid_owner,
            0,
            Some(acl),
            None,
            &mut targets,
            &mut default_acls,
        )?;
    }

    // (12) Directory: named group grants r-x; bob explicitly denied despite supp group.
    {
        let mut acl = PosixAcl::new(PERM_R | PERM_W | PERM_X, 0, 0, Some(PERM_R | PERM_X));
        acl.add_user(uid_bob, 0);
        acl.add_group(gid_named, PERM_R | PERM_X);
        if let Some((_, hg)) = host_pair {
            acl.add_group(hg, PERM_R | PERM_X);
        }
        create_acl_dir(
            &mut vol,
            acl_dir,
            "d_named_group_allow",
            uid_owner,
            gid_owner,
            0,
            Some(acl),
            None,
            &mut targets,
            &mut default_acls,
        )?;
    }

    // (13) Directory: named user denies what mode bits (0o755) allow.
    {
        let mut acl = PosixAcl::new(
            PERM_R | PERM_W | PERM_X,
            PERM_R | PERM_X,
            PERM_R | PERM_X,
            Some(PERM_R | PERM_X),
        );
        acl.add_user(uid_bob, 0);
        if let Some((hu, _)) = host_pair {
            acl.add_user(hu, 0);
        }
        create_acl_dir(
            &mut vol,
            acl_dir,
            "d_named_user_deny",
            uid_owner,
            gid_owner,
            0,
            Some(acl),
            None,
            &mut targets,
            &mut default_acls,
        )?;
    }

    // (14) Directory: mask limits r-x to r-- (opendir ALLOW, search DENY).
    {
        let mut acl = PosixAcl::new(PERM_R | PERM_W | PERM_X, PERM_R | PERM_X, 0, Some(PERM_R));
        acl.add_user(uid_alice, PERM_R | PERM_X);
        if let Some((hu, _)) = host_pair {
            acl.add_user(hu, PERM_R | PERM_X);
        }
        create_acl_dir(
            &mut vol,
            acl_dir,
            "d_mask_r_only",
            uid_owner,
            gid_owner,
            0,
            Some(acl),
            None,
            &mut targets,
            &mut default_acls,
        )?;
    }

    // (15) Directory: mask limits r-x to --x (opendir DENY, search ALLOW).
    {
        let mut acl = PosixAcl::new(PERM_R | PERM_W | PERM_X, PERM_R | PERM_X, 0, Some(PERM_X));
        acl.add_user(uid_alice, PERM_R | PERM_X);
        if let Some((hu, _)) = host_pair {
            acl.add_user(hu, PERM_R | PERM_X);
        }
        create_acl_dir(
            &mut vol,
            acl_dir,
            "d_mask_x_only",
            uid_owner,
            gid_owner,
            0,
            Some(acl),
            None,
            &mut targets,
            &mut default_acls,
        )?;
    }

    // (16) Directory with ONLY a default ACL (mode 0o700, no access ACL):
    // default ACL must NOT grant access to the directory itself.
    {
        let mut def = PosixAcl::new(
            PERM_R | PERM_W | PERM_X,
            PERM_R | PERM_X,
            PERM_R | PERM_X,
            Some(PERM_R | PERM_X),
        );
        def.add_user(uid_alice, PERM_R | PERM_X);
        if let Some((hu, _)) = host_pair {
            def.add_user(hu, PERM_R | PERM_X);
        }
        create_acl_dir(
            &mut vol,
            acl_dir,
            "d_default_only",
            uid_owner,
            gid_owner,
            0o700,
            None,
            Some(def),
            &mut targets,
            &mut default_acls,
        )?;
    }

    // (17) Directory with BOTH an access ACL (alice only) and a broader default ACL
    // (frank + other): access ACL governs; default ACL must not grant frank access.
    {
        let mut acc = PosixAcl::new(PERM_R | PERM_W | PERM_X, 0, 0, Some(PERM_R | PERM_X));
        acc.add_user(uid_alice, PERM_R | PERM_X);
        let mut def = PosixAcl::new(
            PERM_R | PERM_W | PERM_X,
            PERM_R | PERM_X,
            PERM_R | PERM_X,
            Some(PERM_R | PERM_X),
        );
        def.add_user(uid_frank, PERM_R | PERM_X);
        create_acl_dir(
            &mut vol,
            acl_dir,
            "d_access_and_default",
            uid_owner,
            gid_owner,
            0,
            Some(acc),
            Some(def),
            &mut targets,
            &mut default_acls,
        )?;
    }

    // Finalize image.
    let disk = vol
        .unmount()
        .map_err(|e| format!("unmount acl-statx fixture: {e}"))?;
    write_disk_image(&disk, &out_dir.join("acl-statx.img"))?;

    // Write personas TSV.
    let mut personas_txt = String::new();
    for p in &personas {
        let supp = if p.supp.is_empty() {
            "-".to_string()
        } else {
            p.supp
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(",")
        };
        let _ = writeln!(personas_txt, "{}\t{}\t{}\t{}", p.name, p.uid, p.gid, supp);
    }
    fs::write(out_dir.join("acl-statx.personas.tsv"), personas_txt)
        .map_err(|e| format!("write personas.tsv: {e}"))?;

    // Write targets TSV.
    let mut targets_txt = String::new();
    for t in &targets {
        let _ = writeln!(targets_txt, "{}\t{}", t.rel_path, t.kind.as_str());
    }
    fs::write(out_dir.join("acl-statx.targets.tsv"), targets_txt)
        .map_err(|e| format!("write targets.tsv: {e}"))?;

    // Write expected ACL matrix TSV (computed directly from fixture definitions).
    let mut expected_txt = String::new();
    let label = |ok: bool| if ok { "ALLOW" } else { "DENY" };
    for p in &personas {
        for t in &targets {
            match t.kind {
                TargetKind::File => {
                    for (op, want) in [
                        ("open_ro", PERM_R),
                        ("access_r", PERM_R),
                        ("access_x", PERM_X),
                    ] {
                        let posix = eval_posix_acl(t, p, want);
                        let mode = eval_mode_only(t, p, want);
                        let _ = writeln!(
                            expected_txt,
                            "{}\t{}\t{}\t{}\t{}",
                            t.rel_path,
                            p.name,
                            op,
                            label(posix),
                            label(mode)
                        );
                    }
                }
                TargetKind::Script => {
                    for (op, posix, mode) in [
                        (
                            "open_ro",
                            eval_posix_acl(t, p, PERM_R),
                            eval_mode_only(t, p, PERM_R),
                        ),
                        (
                            "access_r",
                            eval_posix_acl(t, p, PERM_R),
                            eval_mode_only(t, p, PERM_R),
                        ),
                        (
                            "access_x",
                            eval_posix_acl(t, p, PERM_X),
                            eval_mode_only(t, p, PERM_X),
                        ),
                        (
                            "exec",
                            eval_posix_acl(t, p, PERM_R) && eval_posix_acl(t, p, PERM_X),
                            eval_mode_only(t, p, PERM_R) && eval_mode_only(t, p, PERM_X),
                        ),
                    ] {
                        let _ = writeln!(
                            expected_txt,
                            "{}\t{}\t{}\t{}\t{}",
                            t.rel_path,
                            p.name,
                            op,
                            label(posix),
                            label(mode)
                        );
                    }
                }
                TargetKind::Dir => {
                    for (op, want) in [
                        ("opendir", PERM_R),
                        ("search", PERM_X),
                        ("access_r", PERM_R),
                        ("access_x", PERM_X),
                    ] {
                        let posix = eval_posix_acl(t, p, want);
                        let mode = eval_mode_only(t, p, want);
                        let _ = writeln!(
                            expected_txt,
                            "{}\t{}\t{}\t{}\t{}",
                            t.rel_path,
                            p.name,
                            op,
                            label(posix),
                            label(mode)
                        );
                    }
                }
            }
        }
    }
    fs::write(out_dir.join("acl-statx.expected-acl.tsv"), expected_txt)
        .map_err(|e| format!("write expected-acl.tsv: {e}"))?;

    // Write expected default ACL xattr hex table.
    let mut def_txt = String::new();
    for (path, bytes) in &default_acls {
        let _ = writeln!(def_txt, "{path}\t{}", hex_encode(bytes));
    }
    fs::write(out_dir.join("acl-statx.expected-default-acl.tsv"), def_txt)
        .map_err(|e| format!("write expected-default-acl.tsv: {e}"))?;

    Ok(())
}

fn walk_engine_statx(
    vol: &mut Volume<FileDisk>,
    dir: InodeRef,
    path: Vec<u8>,
    out: &mut Vec<(Vec<u8>, u64, InodeItem)>,
    depth: usize,
) -> Result<(), String> {
    if depth > 64 {
        return Err("max directory depth exceeded".into());
    }
    let item = vol
        .getattr(dir)
        .map_err(|e| format!("getattr ino {}: {e}", dir.ino))?;
    let is_dir = item.mode & S_IFMT == S_IFDIR;
    out.push((path.clone(), dir.ino, item));
    if !is_dir {
        return Ok(());
    }
    let mut cookie = 0u64;
    loop {
        let ents = vol
            .readdir(dir, cookie, 256)
            .map_err(|e| format!("readdir ino {}: {e}", dir.ino))?;
        if ents.is_empty() {
            break;
        }
        for e in ents {
            cookie = e.next;
            let mut child_path = path.clone();
            if !child_path.ends_with(b"/") {
                child_path.push(b'/');
            }
            child_path.extend_from_slice(&e.name);
            let child_ref = vol
                .inode_ref(e.ino)
                .map_err(|err| format!("inode_ref {}: {err}", e.ino))?;
            walk_engine_statx(vol, child_ref, child_path, out, depth + 1)?;
        }
    }
    Ok(())
}

fn dump_engine_statx(img: &Path, prefix: &str) -> Result<(), String> {
    let disk = FileDisk::open_read_only(img)
        .map_err(|e| format!("open_read_only {}: errno {e}", img.display()))?;
    let mut vol =
        Volume::mount(disk, true, (0, 0)).map_err(|e| format!("mount {}: {e}", img.display()))?;
    let root = vol.root().map_err(|e| format!("root: {e}"))?;
    let mut rows = Vec::new();
    walk_engine_statx(&mut vol, root, prefix.as_bytes().to_vec(), &mut rows, 0)?;
    rows.sort_by(|a, b| a.0.cmp(&b.0));

    let mut out = String::new();
    for (path, ino, item) in rows {
        let (rmaj, rmin) = decode_rdev(item.mode, item.rdev);
        let compressed = u8::from(item.flags & INODE_COMPRESS != 0);
        // The rule of both frontends (`attr` in src/main.rs and in the kernel
        // core): a regular file whose data takes no blocks (inline) reports
        // one sector, or `tar -S` would take it for a hole.
        let sectors = match item.blocks.saturating_mul(8) {
            0 if item.mode & S_IFMT == S_IFREG && item.size > 0 => 1,
            n => n,
        };
        let _ = writeln!(
            out,
            "{}\t{}\t{:07o}\t{}\t{}\t{}\t{}\t{}\t{}\t{}.{}\t{}.{}\t{}.{}\t{}.{}\t{}:{}\t{}",
            quote_path(&path),
            ino,
            item.mode,
            item.nlink,
            item.uid,
            item.gid,
            item.size,
            sectors,
            BLOCK_SIZE,
            item.atime.0 as i64,
            item.atime.1,
            item.mtime.0 as i64,
            item.mtime.1,
            item.ctime.0 as i64,
            item.ctime.1,
            item.crtime.0 as i64,
            item.crtime.1,
            rmaj,
            rmin,
            compressed,
        );
    }
    print!("{out}");
    Ok(())
}

fn parse_groups(spec: &str) -> Result<Vec<u32>, String> {
    if spec.is_empty() || spec == "-" {
        return Ok(Vec::new());
    }
    spec.split(',')
        .filter(|s| !s.is_empty())
        .map(|s| {
            s.parse::<u32>()
                .map_err(|_| format!("invalid group id '{s}'"))
        })
        .collect()
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let cmd = args.get(1).map(String::as_str).unwrap_or("");
    let res = match cmd {
        "generate" => {
            let mut out_dir: Option<PathBuf> = None;
            let mut host_uid: Option<u32> = None;
            let mut host_gid: Option<u32> = None;
            let mut host_groups: Vec<u32> = Vec::new();
            let mut i = 2;
            let mut parse_err: Option<String> = None;
            while i < args.len() {
                match args[i].as_str() {
                    "--out-dir" => {
                        i += 1;
                        match args.get(i) {
                            Some(v) => out_dir = Some(PathBuf::from(v)),
                            None => {
                                parse_err = Some("missing argument for --out-dir".into());
                                break;
                            }
                        }
                    }
                    "--host-uid" => {
                        i += 1;
                        match args.get(i).and_then(|v| v.parse::<u32>().ok()) {
                            Some(v) => host_uid = Some(v),
                            None => {
                                parse_err = Some("invalid argument for --host-uid".into());
                                break;
                            }
                        }
                    }
                    "--host-gid" => {
                        i += 1;
                        match args.get(i).and_then(|v| v.parse::<u32>().ok()) {
                            Some(v) => host_gid = Some(v),
                            None => {
                                parse_err = Some("invalid argument for --host-gid".into());
                                break;
                            }
                        }
                    }
                    "--host-groups" => {
                        i += 1;
                        match args.get(i).map(String::as_str).map(parse_groups) {
                            Some(Ok(g)) => host_groups = g,
                            Some(Err(e)) => {
                                parse_err = Some(e);
                                break;
                            }
                            None => {
                                parse_err = Some("missing argument for --host-groups".into());
                                break;
                            }
                        }
                    }
                    other => {
                        parse_err = Some(format!("unknown argument: {other}"));
                        break;
                    }
                }
                i += 1;
            }
            if let Some(e) = parse_err {
                Err(e)
            } else if let Some(dir) = out_dir {
                fs::create_dir_all(&dir)
                    .map_err(|e| format!("create_dir_all {}: {e}", dir.display()))
                    .and_then(|()| build_acl_statx_fixture(&dir, host_uid, host_gid, &host_groups))
            } else {
                Err(
                    "usage: acl_statx_fixtures generate --out-dir <DIR> [--host-uid U] [--host-gid G] [--host-groups CSV]"
                        .into(),
                )
            }
        }
        "dump-engine-statx" => match args.get(2) {
            Some(img) => {
                let prefix = args.get(3).map(String::as_str).unwrap_or("/mnt/n");
                dump_engine_statx(Path::new(img), prefix)
            }
            None => Err("usage: acl_statx_fixtures dump-engine-statx <IMG> [prefix]".into()),
        },
        _ => Err(
            "usage: acl_statx_fixtures generate --out-dir <DIR> ... | dump-engine-statx <IMG> [prefix]"
                .into(),
        ),
    };
    if let Err(err) = res {
        eprintln!("{err}");
        std::process::exit(1);
    }
}
