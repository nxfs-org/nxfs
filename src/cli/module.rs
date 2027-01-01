// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! `--mount DIR` for a volume that the Linux kernel module has mounted: the calls of
//! `kmod/linux/shim/nxfs_ioctl.h`. A FUSE mount has a control socket instead (`ctl`).

use std::fs::File;
use std::io;
use std::mem::size_of;
use std::os::fd::{AsRawFd, FromRawFd};

use super::*;

/// `f_type` of statfs(2) for a mount of the module; one through FUSE has that of FUSE.
const MAGIC: u32 = 0x4e58_4653;

const NAME_MAX: usize = 255;
const READ_ONLY: u32 = 1 << 0;

const SUBVOL_READ_ONLY: u32 = 1 << 0;
const SUBVOL_ENCRYPTED: u32 = 1 << 1;
const SUBVOL_BASIC: u32 = 1 << 2;
const SUBVOL_DELETING: u32 = 1 << 3;
const SUBVOL_DAMAGED: u32 = 1 << 4;

#[repr(C)]
struct Snapshot {
    id: u64,
    flags: u32,
    name_len: u32,
    name: [u8; 256],
}

#[repr(C)]
struct Delete {
    id: u64,
    reserved: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Subvol {
    id: u64,
    parent: u64,
    created_sec: i64,
    created_nsec: u32,
    flags: u32,
    name_len: u32,
    reserved: u32,
    name: [u8; 256],
}

#[repr(C)]
struct List {
    after: u64,
    subvols: u64,
    count: u32,
    reserved: u32,
    default_id: u64,
    mounted_id: u64,
}

#[repr(C)]
struct Send {
    id: u64,
    parent: u64,
    flags: u32,
    reserved: u32,
}

const SEND_LZ4: u32 = 1 << 0;

#[repr(C)]
struct Check {
    flags: u32,
    reserved: u32,
}

const WRITE: u32 = 1;
const READ_WRITE: u32 = 3;

/// `_IOC` of <asm-generic/ioctl.h>, for x86-64 and ARM.
const fn code<T>(dir: u32, nr: u32) -> u32 {
    dir << 30 | (size_of::<T>() as u32) << 16 | 0xe9 << 8 | nr
}

const IOC_SNAPSHOT: u32 = code::<Snapshot>(READ_WRITE, 1);
const IOC_DELETE: u32 = code::<Delete>(WRITE, 2);
const IOC_LIST: u32 = code::<List>(READ_WRITE, 3);
const IOC_SEND: u32 = code::<Send>(WRITE, 4);
const IOC_CHECK: u32 = code::<Check>(WRITE, 5);

const _: () = assert!(size_of::<Subvol>() == 296 && size_of::<Snapshot>() == 272);

/// The directory, if the module serves it.
pub(super) fn open(dir: &str) -> Option<File> {
    let file = File::open(dir).ok()?;
    // SAFETY: all zeros is a valid `statfs`, and the call writes no more than one.
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: as above; the descriptor is open.
    let rc = unsafe { libc::fstatfs(file.as_raw_fd(), &mut st) };
    (rc == 0 && st.f_type as u32 == MAGIC).then_some(file)
}

/// `T` must be the structure that `code` was made from.
fn call<T>(file: &File, code: u32, arg: &mut T) -> io::Result<i32> {
    // SAFETY: the module reads and writes one `T` there, and what it points to
    // (`list`) is as large as it says.
    match unsafe { libc::ioctl(file.as_raw_fd(), code as _, arg as *mut T) } {
        -1 => Err(io::Error::last_os_error()),
        n => Ok(n),
    }
}

/// All subvolumes, and the number of the default one.
pub(super) fn list(file: &File) -> io::Result<(Vec<SubvolInfo>, u64)> {
    let none = Subvol {
        id: 0,
        parent: 0,
        created_sec: 0,
        created_nsec: 0,
        flags: 0,
        name_len: 0,
        reserved: 0,
        name: [0; 256],
    };
    let mut buf = vec![none; 256];
    let mut out: Vec<SubvolInfo> = Vec::new();
    loop {
        let mut req = List {
            after: out.last().map_or(0, |s| s.id),
            subvols: buf.as_mut_ptr() as u64,
            count: buf.len() as u32,
            reserved: 0,
            default_id: 0,
            mounted_id: 0,
        };
        call(file, IOC_LIST, &mut req)?;
        let got = &buf[..buf.len().min(req.count as usize)];
        out.extend(got.iter().map(|s| SubvolInfo {
            id: s.id,
            name: s.name[..s.name.len().min(s.name_len as usize)].to_vec(),
            parent: s.parent,
            read_only: s.flags & SUBVOL_READ_ONLY != 0,
            deleting: s.flags & SUBVOL_DELETING != 0,
            encrypted: s.flags & SUBVOL_ENCRYPTED != 0,
            basic: s.flags & SUBVOL_BASIC != 0,
            created: (s.created_sec as u64, s.created_nsec),
            damaged: s.flags & SUBVOL_DAMAGED != 0,
        }));
        if got.len() < buf.len() {
            return Ok((out, req.default_id));
        }
    }
}

/// Snapshot of the mounted subvolume. Returns its number.
pub(super) fn snapshot(file: &File, name: &str, read_only: bool) -> io::Result<u64> {
    let mut req = Snapshot {
        id: 0,
        flags: if read_only { READ_ONLY } else { 0 },
        name_len: name.len() as u32,
        name: [0; 256],
    };
    if name.len() > NAME_MAX {
        return Err(io::Error::from_raw_os_error(libc::ENAMETOOLONG));
    }
    req.name[..name.len()].copy_from_slice(name.as_bytes());
    call(file, IOC_SNAPSHOT, &mut req)?;
    Ok(req.id)
}

pub(super) fn delete(file: &File, id: u64) -> io::Result<()> {
    call(file, IOC_DELETE, &mut Delete { id, reserved: 0 }).map(|_| ())
}

/// The stream of a read-only snapshot, or of what has changed since `parent`.
pub(super) fn send(file: &File, id: u64, parent: Option<u64>, lz4: bool) -> io::Result<File> {
    let mut req = Send {
        id,
        parent: parent.unwrap_or(0),
        flags: if lz4 { SEND_LZ4 } else { 0 },
        reserved: 0,
    };
    let fd = call(file, IOC_SEND, &mut req)?;
    // SAFETY: the call returned it, and nobody else has it.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Check the metadata of the last commit while the volume is in use, and print the report.
pub(super) fn check(file: &File) -> Result<(), String> {
    let fail = |e: io::Error| {
        match e.raw_os_error() {
        Some(libc::EBUSY) => "fsck: an online check is already running".into(),
        Some(libc::ENOTTY) => "fsck --online: the kernel module is too old for this".into(),
        Some(libc::EUCLEAN) => "nxfs fsck: problems found".into(),
        Some(libc::ENOMEM) => "nxfs fsck: not enough memory".into(),
        Some(libc::ENOSPC) => {
            "fsck: stopped because writes needed the space that the check had kept; run it again later".into()
        }
        Some(libc::ECANCELED) => "fsck: stopped because volume state changed; retry".into(),
        _ => format!("fsck --online: {e}"),
    }
    };
    let mut req = Check {
        flags: 0,
        reserved: 0,
    };
    let fd = call(file, IOC_CHECK, &mut req).map_err(fail)?;
    // SAFETY: the call returned it, and nobody else has it.
    let mut report = unsafe { File::from_raw_fd(fd) };
    let mut out = io::stdout().lock();
    let mut buf = [0; 4096];
    loop {
        match report.read(&mut buf).map_err(fail)? {
            0 => return out.flush().map_err(|e| format!("write stdout: {e}")),
            n => out
                .write_all(&buf[..n])
                .map_err(|e| format!("write stdout: {e}"))?,
        }
    }
}
