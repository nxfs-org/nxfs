// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

/// 16 random bytes (volume UUID, pool UUID, directory hash key).
pub(super) fn random16() -> Result<[u8; 16], String> {
    let mut b = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut b))
        .map_err(|e| format!("Read /dev/urandom: {e}"))?;
    Ok(b)
}

pub(super) fn err(e: NxfsError) -> String {
    format!("{e}")
}

pub(super) fn members(spec: &str) -> Vec<&str> {
    spec.split(',').filter(|s| !s.is_empty()).collect()
}

/// How long a command waits for a volume another program has open. Long
/// enough for a short-lived holder (udev locks a block device while it
/// probes it).
pub(super) const IN_USE_WAIT: Duration = Duration::from_secs(2);

/// How long `mount` waits: `umount` returns before the previous mount's
/// process has saved everything, which can take a while after a large
/// deletion.
#[cfg(feature = "fuse")]
pub(super) const MOUNT_IN_USE_WAIT: Duration = Duration::from_secs(120);

/// Run `open` until the volume is free or `wait` is over.
pub(super) fn when_free(
    path: &str,
    wait: Duration,
    mut open: impl FnMut() -> Result<FileDisk, i32>,
) -> Result<FileDisk, i32> {
    let start = Instant::now();
    let mut told = false;
    loop {
        match open() {
            Err(libc::EBUSY) if start.elapsed() < wait => {
                if !told && start.elapsed() > Duration::from_millis(500) {
                    eprintln!("nxfs: {path} is in use by another process, waiting for it");
                    told = true;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            r => return r,
        }
    }
}

pub(super) fn os_error(errno: i32) -> io::Error {
    io::Error::from_raw_os_error(errno)
}

pub(super) fn in_use(path: &str) -> String {
    format!(
        "{path} is in use: it is mounted, or another nxfs command is working on it (for a mounted volume, use --mount <dir>)"
    )
}

pub(super) fn open_disk(path: &str, ro: bool, wait: Duration) -> Result<FileDisk, String> {
    when_free(path, wait, || {
        if ro {
            FileDisk::open_read_only(path)
        } else {
            FileDisk::open_existing(path)
        }
    })
    .map_err(|e| open_error(path, e))
}

pub(super) fn open_error(path: &str, errno: i32) -> String {
    match errno {
        libc::EBUSY => in_use(path),
        libc::EINVAL => format!("Open {path}: empty, or not a whole number of blocks"),
        _ => format!("Open {path}: {}", os_error(errno)),
    }
}

/// Whether a volume may have so many blocks.
pub(super) fn possible_size(path: &str, blocks: u64) -> Result<(), String> {
    if !(MIN_TOTAL_BLOCKS..=MAX_TOTAL_BLOCKS).contains(&blocks) {
        return Err(format!(
            "Create {path}: a volume has {MIN_TOTAL_BLOCKS} to {MAX_TOTAL_BLOCKS} blocks of 4096 bytes (got {blocks})"
        ));
    }
    Ok(())
}

/// The size in blocks of `path` if it is a block device.
pub(super) fn block_device_blocks(path: &str) -> Option<u64> {
    use std::io::{Seek, SeekFrom};
    use std::os::unix::fs::FileTypeExt;
    let meta = std::fs::metadata(path).ok()?;
    if !meta.file_type().is_block_device() {
        return None;
    }
    let len = std::fs::File::open(path)
        .ok()?
        .seek(SeekFrom::End(0))
        .ok()?;
    Some(len / BLOCK as u64)
}

/// `mkfs` error for one device: a block count larger than a block device
/// gets a message with the device's size.
pub(super) fn create_error(path: &str, blocks: u64, errno: i32) -> String {
    if errno == libc::EBUSY {
        return in_use(path);
    }
    match block_device_blocks(path) {
        Some(n) if errno == libc::EINVAL && n < blocks => {
            format!("Create {path}: block device has only {n} blocks (asked for {blocks})")
        }
        _ => format!("Create {path}: {}", os_error(errno)),
    }
}

/// Whether the device is a member of a pool.
pub(super) fn is_pool_member(d: &FileDisk) -> bool {
    Volume::is_pool_member(d)
}
