// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Deterministic extended-attribute fixture generator for the NXFS Linux
//! kernel module xattr parity test suite (`kmod/linux/test/run-xattr.sh`).
//!
//! Produces two raw 4 KiB-aligned single-device images plus their expected
//! `getfattr -d -m - --absolute-names -e hex` dumps and name lists:
//!   1. `engine-readable.img`: attributes readable by both unprivileged FUSE
//!      and root `nxfs.ko` (`user.*`, `security.nxfs_*`, `system.nxfs_*`,
//!      `nex.sys.*`, `nex.prov.*`, `nex.idx.*` across files, directories,
//!      symlinks, hard links, and a FIFO; 0 B to 64 KiB and binary values).
//!   2. `engine-priv-acl.img`: adds `trusted.*` (0 B to 64 KiB, binary) and
//!      raw `system.posix_acl_access` / `system.posix_acl_default` bytes for
//!      privileged in-VM `nxfs.ko` verification (with `llistxattr` parity
//!      against FUSE).
//!
//! Usage:
//!   cargo run --release --example xattr_fixtures -- --out-dir <DIR>

use std::collections::BTreeMap;
use std::env;
use std::fmt::Write as FmtWrite;
use std::fs::{self, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use nxfs::engine::format::{DEFAULT_GROUP_BLOCKS, WITH_INLINE, WITH_LZ4};
use nxfs::engine::fs::{InodeRef, S_IFIFO, Volume};
use nxfs::storage::{BLOCK_SIZE, BlockDevice, MemoryDisk};

const TOTAL_BLOCKS: u64 = 8192;
const BASE_TIME: u64 = 1_700_000_000;

type ExpectedMap = BTreeMap<String, BTreeMap<String, Vec<u8>>>;

fn pattern_bytes(len: usize, mul: usize, xor: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i.wrapping_mul(mul).wrapping_add(i >> 8) as u8) ^ xor)
        .collect()
}

fn posix_acl_entry(tag: u16, perm: u16, id: u32) -> [u8; 8] {
    let mut out = [0u8; 8];
    out[0..2].copy_from_slice(&tag.to_le_bytes());
    out[2..4].copy_from_slice(&perm.to_le_bytes());
    out[4..8].copy_from_slice(&id.to_le_bytes());
    out
}

fn encode_posix_acl(entries: &[(u16, u16, u32)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + entries.len() * 8);
    out.extend_from_slice(&2u32.to_le_bytes());
    for &(tag, perm, id) in entries {
        out.extend_from_slice(&posix_acl_entry(tag, perm, id));
    }
    out
}

fn put_xattr(
    vol: &mut Volume<MemoryDisk>,
    exp: &mut ExpectedMap,
    ino: InodeRef,
    paths: &[&str],
    name: &str,
    value: &[u8],
) -> Result<(), String> {
    vol.set_xattr(ino, name.as_bytes(), value, 0)
        .map_err(|e| format!("set_xattr({name}): {e}"))?;
    // Unknown `system.*` names are on the volume, but no mount shows them.
    if name.starts_with("system.") && !name.starts_with("system.posix_acl_") {
        return Ok(());
    }
    for path in paths {
        exp.entry((*path).to_string())
            .or_default()
            .insert(name.to_string(), value.to_vec());
    }
    Ok(())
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

fn format_expected_dump(exp: &ExpectedMap) -> String {
    let mut out = String::new();
    for (path, attrs) in exp {
        if attrs.is_empty() {
            continue;
        }
        let _ = writeln!(out, "# file: {path}");
        for (name, val) in attrs {
            let _ = write!(out, "{name}=0x");
            for &b in val {
                let _ = write!(out, "{b:02x}");
            }
            out.push('\n');
        }
        out.push('\n');
    }
    out
}

fn format_expected_list(exp: &ExpectedMap) -> String {
    let mut out = String::new();
    for (path, attrs) in exp {
        if attrs.is_empty() {
            continue;
        }
        let _ = write!(out, "{path}|");
        for (idx, name) in attrs.keys().enumerate() {
            if idx > 0 {
                out.push(',');
            }
            out.push_str(name);
        }
        out.push('\n');
    }
    out
}

fn write_outputs(
    out_dir: &Path,
    stem: &str,
    disk: &MemoryDisk,
    exp: &ExpectedMap,
) -> Result<(), String> {
    write_disk_image(disk, &out_dir.join(format!("{stem}.img")))?;
    fs::write(
        out_dir.join(format!("{stem}.expected.txt")),
        format_expected_dump(exp),
    )
    .map_err(|e| format!("write {stem}.expected.txt: {e}"))?;
    fs::write(
        out_dir.join(format!("{stem}.expected-list.txt")),
        format_expected_list(exp),
    )
    .map_err(|e| format!("write {stem}.expected-list.txt: {e}"))?;
    Ok(())
}

fn build_readable_fixture(out_dir: &Path) -> Result<(), String> {
    let uuid = [0x51u8; 16];
    let hkey = [0x62u8; 16];
    let mut vol = Volume::format_features(
        MemoryDisk::new(TOTAL_BLOCKS as usize),
        uuid,
        hkey,
        (BASE_TIME, 0),
        DEFAULT_GROUP_BLOCKS,
        WITH_LZ4 | WITH_INLINE,
    )
    .map_err(|e| format!("format readable fixture: {e}"))?;
    let mut exp = ExpectedMap::new();

    let root = vol.root().map_err(|e| format!("root: {e}"))?;
    put_xattr(
        &mut vol,
        &mut exp,
        root,
        &["/mnt/n"],
        "user.root_u",
        b"root-user",
    )?;
    put_xattr(
        &mut vol,
        &mut exp,
        root,
        &["/mnt/n"],
        "security.nxfs_root",
        b"root-sec",
    )?;
    put_xattr(
        &mut vol,
        &mut exp,
        root,
        &["/mnt/n"],
        "system.nxfs_root",
        b"root-sys",
    )?;
    put_xattr(
        &mut vol,
        &mut exp,
        root,
        &["/mnt/n"],
        "nex.sys.root",
        b"root-nex",
    )?;

    let all_ns = vol
        .create(root, b"all_ns.bin", 0o644)
        .map_err(|e| format!("create all_ns.bin: {e}"))?;
    vol.write_at(all_ns, 0, b"payload for xattr parity\n")
        .map_err(|e| format!("write all_ns.bin: {e}"))?;
    vol.link(all_ns, root, b"all_ns_hard")
        .map_err(|e| format!("link all_ns_hard: {e}"))?;

    let both = ["/mnt/n/all_ns.bin", "/mnt/n/all_ns_hard"];
    let all_bytes: Vec<u8> = (0u8..=255u8).collect();
    let v255 = pattern_bytes(255, 17, 0x33);
    let v1024 = pattern_bytes(1024, 31, 0x5a);
    let v1025 = pattern_bytes(1025, 37, 0xa5);
    let v4k = pattern_bytes(4096, 53, 0x11);
    let v64k = pattern_bytes(65_536, 131, 0x77);
    let sec_bin: [u8; 8] = [0x00, 0x01, 0x0a, 0x0d, 0x7f, 0x80, 0xfe, 0xff];
    let sec_4k = pattern_bytes(4096, 71, 0xc3);
    let prov_digest = pattern_bytes(32, 97, 0x00);
    let nex_4k = pattern_bytes(4096, 113, 0x42);

    put_xattr(&mut vol, &mut exp, all_ns, &both, "user.empty", b"")?;
    put_xattr(&mut vol, &mut exp, all_ns, &both, "user.one_nul", b"\x00")?;
    put_xattr(&mut vol, &mut exp, all_ns, &both, "user.len255", &v255)?;
    put_xattr(&mut vol, &mut exp, all_ns, &both, "user.inline_max", &v1024)?;
    put_xattr(&mut vol, &mut exp, all_ns, &both, "user.extent_min", &v1025)?;
    put_xattr(&mut vol, &mut exp, all_ns, &both, "user.large_4k", &v4k)?;
    put_xattr(&mut vol, &mut exp, all_ns, &both, "user.large_64k", &v64k)?;
    put_xattr(&mut vol, &mut exp, all_ns, &both, "user.binary", &all_bytes)?;
    put_xattr(
        &mut vol,
        &mut exp,
        all_ns,
        &both,
        "security.nxfs_tag",
        b"sec-tag-value",
    )?;
    put_xattr(
        &mut vol,
        &mut exp,
        all_ns,
        &both,
        "security.nxfs_bin",
        &sec_bin,
    )?;
    put_xattr(
        &mut vol,
        &mut exp,
        all_ns,
        &both,
        "security.nxfs_4k",
        &sec_4k,
    )?;
    put_xattr(
        &mut vol,
        &mut exp,
        all_ns,
        &both,
        "system.nxfs_meta",
        b"sys-meta-value",
    )?;
    put_xattr(
        &mut vol,
        &mut exp,
        all_ns,
        &both,
        "nex.sys.service",
        b"nexos-init",
    )?;
    put_xattr(&mut vol, &mut exp, all_ns, &both, "nex.sys.empty", b"")?;
    put_xattr(
        &mut vol,
        &mut exp,
        all_ns,
        &both,
        "nex.prov.origin",
        &prov_digest,
    )?;
    put_xattr(&mut vol, &mut exp, all_ns, &both, "nex.idx.vector", &nex_4k)?;

    let sub = vol
        .mkdir(root, b"sub", 0o755)
        .map_err(|e| format!("mkdir sub: {e}"))?;
    put_xattr(
        &mut vol,
        &mut exp,
        sub,
        &["/mnt/n/sub"],
        "user.dir_u",
        b"dir-user",
    )?;
    put_xattr(
        &mut vol,
        &mut exp,
        sub,
        &["/mnt/n/sub"],
        "security.nxfs_dir",
        b"dir-sec",
    )?;
    put_xattr(
        &mut vol,
        &mut exp,
        sub,
        &["/mnt/n/sub"],
        "system.nxfs_dir",
        b"dir-sys",
    )?;
    put_xattr(
        &mut vol,
        &mut exp,
        sub,
        &["/mnt/n/sub"],
        "nex.sys.dir",
        b"dir-nex",
    )?;

    let sym = vol
        .symlink(root, b"sym_target", b"all_ns.bin")
        .map_err(|e| format!("symlink sym_target: {e}"))?;
    put_xattr(
        &mut vol,
        &mut exp,
        sym,
        &["/mnt/n/sym_target"],
        "security.nxfs_sym",
        b"sym-sec",
    )?;
    put_xattr(
        &mut vol,
        &mut exp,
        sym,
        &["/mnt/n/sym_target"],
        "system.nxfs_sym",
        b"sym-sys",
    )?;
    put_xattr(
        &mut vol,
        &mut exp,
        sym,
        &["/mnt/n/sym_target"],
        "nex.prov.sym",
        b"sym-nex-prov",
    )?;
    put_xattr(
        &mut vol,
        &mut exp,
        sym,
        &["/mnt/n/sym_target"],
        "nex.sys.sym_4k",
        &pattern_bytes(4096, 19, 0x2d),
    )?;

    let dangling = vol
        .symlink(root, b"sym_dangling", b"does-not-exist")
        .map_err(|e| format!("symlink sym_dangling: {e}"))?;
    put_xattr(
        &mut vol,
        &mut exp,
        dangling,
        &["/mnt/n/sym_dangling"],
        "nex.sys.dangling",
        b"dangling-nex",
    )?;

    let fifo = vol
        .mknod(root, b"pipe_node", S_IFIFO | 0o644, 0)
        .map_err(|e| format!("mknod pipe_node: {e}"))?;
    put_xattr(
        &mut vol,
        &mut exp,
        fifo,
        &["/mnt/n/pipe_node"],
        "security.nxfs_fifo",
        b"fifo-sec",
    )?;
    put_xattr(
        &mut vol,
        &mut exp,
        fifo,
        &["/mnt/n/pipe_node"],
        "nex.sys.fifo",
        b"fifo-nex",
    )?;

    let _no_xattrs = vol
        .create(root, b"no_xattrs", 0o644)
        .map_err(|e| format!("create no_xattrs: {e}"))?;

    let many = vol
        .create(root, b"many_names", 0o644)
        .map_err(|e| format!("create many_names: {e}"))?;
    for i in 0..60u32 {
        let prefix = match i % 6 {
            0 => "user",
            1 => "security.nxfs",
            2 => "system.nxfs",
            3 => "nex.sys",
            4 => "nex.prov",
            _ => "nex.idx",
        };
        let name = format!("{prefix}.attr_{i:03}");
        let val = format!("value-{i:03}");
        put_xattr(
            &mut vol,
            &mut exp,
            many,
            &["/mnt/n/many_names"],
            &name,
            val.as_bytes(),
        )?;
    }

    let disk = vol
        .unmount()
        .map_err(|e| format!("unmount readable: {e}"))?;
    write_outputs(out_dir, "engine-readable", &disk, &exp)
}

fn build_priv_acl_fixture(out_dir: &Path) -> Result<(), String> {
    let uuid = [0x73u8; 16];
    let hkey = [0x84u8; 16];
    let mut vol = Volume::format_features(
        MemoryDisk::new(TOTAL_BLOCKS as usize),
        uuid,
        hkey,
        (BASE_TIME + 10, 0),
        DEFAULT_GROUP_BLOCKS,
        WITH_LZ4 | WITH_INLINE,
    )
    .map_err(|e| format!("format priv-acl fixture: {e}"))?;
    let mut exp = ExpectedMap::new();

    let root = vol.root().map_err(|e| format!("root: {e}"))?;
    put_xattr(
        &mut vol,
        &mut exp,
        root,
        &["/mnt/n"],
        "trusted.root_t",
        b"trusted-root",
    )?;
    put_xattr(
        &mut vol,
        &mut exp,
        root,
        &["/mnt/n"],
        "user.root_u",
        b"user-root",
    )?;
    put_xattr(
        &mut vol,
        &mut exp,
        root,
        &["/mnt/n"],
        "nex.sys.root",
        b"nex-root",
    )?;

    let priv_file = vol
        .create(root, b"priv.dat", 0o644)
        .map_err(|e| format!("create priv.dat: {e}"))?;
    let all_bytes: Vec<u8> = (0u8..=255u8).collect();
    let t_4k = pattern_bytes(4096, 43, 0x99);
    let t_64k = pattern_bytes(65_536, 139, 0x5c);
    let file_acl = encode_posix_acl(&[
        (0x01, 6, u32::MAX),
        (0x02, 4, 1234),
        (0x04, 4, u32::MAX),
        (0x10, 4, u32::MAX),
        (0x20, 4, u32::MAX),
    ]);

    put_xattr(
        &mut vol,
        &mut exp,
        priv_file,
        &["/mnt/n/priv.dat"],
        "trusted.empty",
        b"",
    )?;
    put_xattr(
        &mut vol,
        &mut exp,
        priv_file,
        &["/mnt/n/priv.dat"],
        "trusted.inline",
        b"trusted-inline",
    )?;
    put_xattr(
        &mut vol,
        &mut exp,
        priv_file,
        &["/mnt/n/priv.dat"],
        "trusted.binary",
        &all_bytes,
    )?;
    put_xattr(
        &mut vol,
        &mut exp,
        priv_file,
        &["/mnt/n/priv.dat"],
        "trusted.large_4k",
        &t_4k,
    )?;
    put_xattr(
        &mut vol,
        &mut exp,
        priv_file,
        &["/mnt/n/priv.dat"],
        "trusted.large_64k",
        &t_64k,
    )?;
    put_xattr(
        &mut vol,
        &mut exp,
        priv_file,
        &["/mnt/n/priv.dat"],
        "security.nxfs_priv",
        b"sec-priv",
    )?;
    put_xattr(
        &mut vol,
        &mut exp,
        priv_file,
        &["/mnt/n/priv.dat"],
        "system.posix_acl_access",
        &file_acl,
    )?;
    put_xattr(
        &mut vol,
        &mut exp,
        priv_file,
        &["/mnt/n/priv.dat"],
        "nex.sys.priv",
        b"nex-priv",
    )?;
    put_xattr(
        &mut vol,
        &mut exp,
        priv_file,
        &["/mnt/n/priv.dat"],
        "user.plain",
        b"plain-val",
    )?;

    let acl_dir = vol
        .mkdir(root, b"acl_dir", 0o755)
        .map_err(|e| format!("mkdir acl_dir: {e}"))?;
    let dir_acl = encode_posix_acl(&[
        (0x01, 7, u32::MAX),
        (0x04, 5, u32::MAX),
        (0x20, 5, u32::MAX),
    ]);
    put_xattr(
        &mut vol,
        &mut exp,
        acl_dir,
        &["/mnt/n/acl_dir"],
        "trusted.dir_t",
        b"trusted-dir",
    )?;
    put_xattr(
        &mut vol,
        &mut exp,
        acl_dir,
        &["/mnt/n/acl_dir"],
        "system.posix_acl_access",
        &dir_acl,
    )?;
    put_xattr(
        &mut vol,
        &mut exp,
        acl_dir,
        &["/mnt/n/acl_dir"],
        "system.posix_acl_default",
        &dir_acl,
    )?;
    put_xattr(
        &mut vol,
        &mut exp,
        acl_dir,
        &["/mnt/n/acl_dir"],
        "nex.prov.dir",
        b"nex-dir",
    )?;

    let sym = vol
        .symlink(root, b"sym_priv", b"priv.dat")
        .map_err(|e| format!("symlink sym_priv: {e}"))?;
    put_xattr(
        &mut vol,
        &mut exp,
        sym,
        &["/mnt/n/sym_priv"],
        "trusted.sym_t",
        b"trusted-sym",
    )?;
    put_xattr(
        &mut vol,
        &mut exp,
        sym,
        &["/mnt/n/sym_priv"],
        "security.nxfs_sym",
        b"sec-sym",
    )?;
    put_xattr(
        &mut vol,
        &mut exp,
        sym,
        &["/mnt/n/sym_priv"],
        "nex.sys.sym",
        b"nex-sym",
    )?;

    let fifo = vol
        .mknod(root, b"fifo_priv", S_IFIFO | 0o644, 0)
        .map_err(|e| format!("mknod fifo_priv: {e}"))?;
    put_xattr(
        &mut vol,
        &mut exp,
        fifo,
        &["/mnt/n/fifo_priv"],
        "trusted.fifo_t",
        b"trusted-fifo",
    )?;

    let _no_xattrs = vol
        .create(root, b"no_xattrs", 0o644)
        .map_err(|e| format!("create no_xattrs: {e}"))?;

    let disk = vol
        .unmount()
        .map_err(|e| format!("unmount priv-acl: {e}"))?;
    write_outputs(out_dir, "engine-priv-acl", &disk, &exp)
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let mut out_dir: Option<PathBuf> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--out-dir" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("missing argument for --out-dir");
                    std::process::exit(2);
                }
                out_dir = Some(PathBuf::from(&args[i]));
            }
            other => {
                eprintln!("unknown argument: {other}");
                std::process::exit(2);
            }
        }
        i += 1;
    }
    let Some(out_dir) = out_dir else {
        eprintln!("usage: xattr_fixtures --out-dir <DIR>");
        std::process::exit(2);
    };
    if let Err(err) = fs::create_dir_all(&out_dir) {
        eprintln!("create_dir_all {}: {err}", out_dir.display());
        std::process::exit(1);
    }
    if let Err(err) = build_readable_fixture(&out_dir) {
        eprintln!("build_readable_fixture: {err}");
        std::process::exit(1);
    }
    if let Err(err) = build_priv_acl_fixture(&out_dir) {
        eprintln!("build_priv_acl_fixture: {err}");
        std::process::exit(1);
    }
}
