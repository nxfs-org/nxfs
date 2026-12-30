// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Writes a small image for `kmod/linux/test/run-rw-data.sh` with what only
//! the engine can set up: a file with `security.capability` and one that is
//! stored compressed.
//!
//! Usage: `rw_data_fixture OUT.img`

use nxfs::Volume;
use nxfs::engine::format::{DEFAULT_GROUP_BLOCKS, WITH_INLINE, WITH_LZ4};
use nxfs::storage::{BLOCK_SIZE, BlockDevice, MemoryDisk};

const BLOCKS: usize = 8192;

fn build(out: &str) -> Result<(), String> {
    let at = |what: &'static str| move |e: nxfs::NxfsError| format!("{what}: {e}");
    let mut vol = Volume::format_features(
        MemoryDisk::new(BLOCKS),
        [0x5a; 16],
        [0xa5; 16],
        (1_700_000_000, 0),
        DEFAULT_GROUP_BLOCKS,
        WITH_LZ4 | WITH_INLINE,
    )
    .map_err(at("format"))?;
    let root = vol.root().map_err(at("root"))?;
    let cap = vol.create(root, b"cap", 0o755).map_err(at("create"))?;
    vol.write_at(cap, 0, b"program").map_err(at("write"))?;
    // VFS_CAP_REVISION_2 with CAP_NET_RAW permitted.
    let mut value = [0u8; 20];
    value[3] = 2;
    value[5] = 0x20;
    vol.set_xattr(cap, b"security.capability", &value, 0)
        .map_err(at("security.capability"))?;
    vol.set_xattr(cap, b"user.keep", b"kept", 0)
        .map_err(at("user.keep"))?;
    let comp = vol.create(root, b"comp", 0o644).map_err(at("create"))?;
    vol.set_compression(comp, true)
        .map_err(at("set_compression"))?;
    let disk = vol.unmount().map_err(at("unmount"))?;

    let mut image = vec![0u8; BLOCKS * BLOCK_SIZE];
    for (i, block) in image.as_chunks_mut::<BLOCK_SIZE>().0.iter_mut().enumerate() {
        disk.read_block(i as u64, block)
            .map_err(|e| format!("read block {i}: errno {e}"))?;
    }
    std::fs::write(out, image).map_err(|e| format!("{out}: {e}"))
}

fn main() {
    let Some(out) = std::env::args().nth(1) else {
        eprintln!("usage: rw_data_fixture OUT.img");
        std::process::exit(2);
    };
    if let Err(err) = build(&out) {
        eprintln!("rw_data_fixture: {err}");
        std::process::exit(1);
    }
}
