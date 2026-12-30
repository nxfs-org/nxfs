// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! What a device or file holds before `mkfs`, `add` and `replace` write to it.

use super::*;
use std::fs::File;
use std::io::{Seek, SeekFrom};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;

/// So many blocks at each end of a device are looked at, and cleared with `--force`:
/// the marks of other file systems, of partition tables and of RAID all lie there.
const ENDS: usize = 128;

/// Marks at a fixed place: byte, mark, name. The first one that fits counts.
const MARKS: &[(usize, &[u8], &str)] = &[
    (16 * BLOCK, b"NXFSLBL\0", "an NXFS volume"),
    (48 * BLOCK, b"NXFSLBL\0", "an NXFS volume"),
    (0, b"NXFSV12\0", "an NXFS volume (from before version 1)"),
    (0, b"LUKS\xba\xbe", "a LUKS encrypted volume"),
    (3, b"-FVE-FS-", "a BitLocker encrypted volume"),
    (3, b"NTFS    ", "an NTFS file system"),
    (3, b"EXFAT   ", "an exFAT file system"),
    (82, b"FAT32   ", "a FAT file system"),
    (54, b"FAT16   ", "a FAT file system"),
    (54, b"FAT12   ", "a FAT file system"),
    (0, b"XFSB", "an XFS file system"),
    (0, b"hsqs", "a squashfs file system"),
    (32, b"NXSB", "an APFS container"),
    (1024, b"\x10\x20\xf5\xf2", "an F2FS file system"),
    (1024, b"\xe2\xe1\xf5\xe0", "an EROFS file system"),
    (1024, b"H+", "an HFS+ file system"),
    (1024, b"HX", "an HFS+ file system"),
    (1080, b"\x53\xef", "an ext2, ext3 or ext4 file system"),
    (0x10040, b"_BHRfS_M", "a Btrfs file system"),
    (
        4096 + 24,
        b"\xc6\x85\x73\xf6\x4e\x1a\x45\xca\x82\x65\xf5\x7f\x48\xba\x6d\x81",
        "a bcache device or bcachefs file system",
    ),
    (
        4096 + 24,
        b"\xc6\x85\x73\xf6\x66\xce\x90\xa9\xd9\x6a\x60\xcf\x80\x3d\xf7\xef",
        "a bcachefs file system",
    ),
    (4086, b"SWAPSPACE2", "swap space"),
    (32769, b"CD001", "an ISO 9660 file system"),
    (32768, b"JFS1", "a JFS file system"),
    (0, b"LABELONE", "an LVM physical volume"),
    (512, b"LABELONE", "an LVM physical volume"),
    (1024, b"LABELONE", "an LVM physical volume"),
    (1536, b"LABELONE", "an LVM physical volume"),
    (0, b"\xfc\x4e\x2b\xa9", "a member of a Linux RAID"),
    (4096, b"\xfc\x4e\x2b\xa9", "a member of a Linux RAID"),
    (512, b"EFI PART", "a partition table (GPT)"),
    (4096, b"EFI PART", "a partition table (GPT)"),
    // (The second header, if the first one is damaged.)
    (0x4000, b"SKUL\xba\xbe", "a LUKS encrypted volume"),
];

/// Marks that lie so many bytes before the end.
const END_MARKS: &[(usize, &[u8], &str)] = &[
    (17 * BLOCK, b"NXFSLBL\0", "an NXFS volume"),
    (512, b"EFI PART", "a partition table (GPT)"),
    (4096, b"EFI PART", "a partition table (GPT)"),
    (
        1024,
        b"Intel Raid ISM Cfg Sig. ",
        "a member of a RAID of the firmware",
    ),
    (
        512,
        b"\xde\x11\xde\x11",
        "a member of a RAID of the firmware",
    ),
];

/// The mark of a ZFS root block, 1 KiB apart from byte 131,072 on.
const ZFS: u64 = 0x00ba_b10c;

/// A partition table in the first sector with a partition in it (boot code alone is none).
fn has_partitions(head: &[u8]) -> bool {
    let Some(sector) = head.get(..512) else {
        return false;
    };
    let entry =
        |e: &[u8; 16]| e[0] & 0x7f == 0 && e[4] != 0 && e[8..12] != [0; 4] && e[12..16] != [0; 4];
    sector[510..] == [0x55, 0xaa] && sector[446..510].as_chunks::<16>().0.iter().any(entry)
}

/// What the first blocks of a device show.
fn known(head: &[u8]) -> Option<&'static str> {
    let at = |&&(at, mark, _): &&(usize, &[u8], &str)| head.get(at..at + mark.len()) == Some(mark);
    if let Some((_, _, name)) = MARKS.iter().find(at) {
        return Some(name);
    }
    let zfs = head.get(1 << 17..1 << 18).is_some_and(|roots| {
        let mut all = roots.as_chunks::<1024>().0.iter();
        all.any(|r| r.starts_with(&ZFS.to_le_bytes()) || r.starts_with(&ZFS.to_be_bytes()))
    });
    if zfs {
        return Some("a member of a ZFS pool");
    }
    has_partitions(head).then_some("a partition table")
}

/// What the last blocks of a device of `size` bytes show.
fn known_at_end(tail: &[u8], size: u64) -> Option<&'static str> {
    let has = |back: u64, mark: &[u8]| {
        let at = (tail.len() as u64).checked_sub(back);
        at.is_some_and(|at| tail[at as usize..].starts_with(mark))
    };
    let mut marks = END_MARKS.iter();
    if let Some((_, _, name)) = marks.find(|(back, mark, _)| has(*back as u64, mark)) {
        return Some(name);
    }
    // Two formats of Linux RAID: 0.90 in the last whole 64 KiB but one, 1.0 at least 8 KiB
    // before the end.
    const KIB64: u64 = 64 << 10;
    let old = size.checked_sub(size % KIB64 + KIB64);
    let one = size.checked_sub(8 << 10).map(|at| at - at % 4096);
    let mut raid = [old, one].into_iter().flatten();
    raid.any(|at| has(size - at, b"\xfc\x4e\x2b\xa9"))
        .then_some("a member of a Linux RAID")
}

/// The bytes from `at` on, fewer at the end of the file.
fn read_some(file: &File, at: u64, len: usize) -> std::io::Result<Vec<u8>> {
    let mut buf = vec![0; len];
    let mut have = 0;
    while have < len {
        match file.read_at(&mut buf[have..], at + have as u64) {
            Ok(0) => break,
            Ok(n) => have += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    buf.truncate(have);
    Ok(buf)
}

/// Whether a regular file has a byte that is not 0 anywhere. Holes are not read.
fn has_data(mut file: &File) -> std::io::Result<bool> {
    let end = file.seek(SeekFrom::End(0))?;
    let mut at = 0;
    while at < end {
        // (`ENXIO`: no more data. If the file system cannot tell, all of it is read.)
        let next = unsafe { libc::lseek(file.as_raw_fd(), at as libc::off_t, libc::SEEK_DATA) };
        if next >= 0 {
            at = at.max(next as u64);
        } else if std::io::Error::last_os_error().raw_os_error() == Some(libc::ENXIO) {
            return Ok(false);
        }
        let some = read_some(file, at, ENDS * BLOCK)?;
        if some.iter().any(|&b| b != 0) {
            return Ok(true);
        }
        if some.is_empty() {
            break;
        }
        at += some.len() as u64;
    }
    Ok(false)
}

/// What is in `file` now, or `None`. In a regular file, anything but zeros counts.
fn holds(mut file: &File) -> std::io::Result<Option<&'static str>> {
    let head = read_some(file, 0, ENDS * BLOCK)?;
    let size = file.seek(SeekFrom::End(0))?;
    let last = size.saturating_sub((ENDS * BLOCK) as u64);
    let tail = read_some(file, last, ENDS * BLOCK)?;
    let found = known(&head).or_else(|| known_at_end(&tail, size));
    if found.is_none() && file.metadata()?.is_file() && has_data(file)? {
        return Ok(Some("other data"));
    }
    Ok(found)
}

/// Whether there is something in `file` that has to be cleared; an error if that may not
/// be, because `force` was not given. (What cannot be read may be cured by writing.)
fn look(cmd: &str, path: &str, file: &File, force: bool) -> Result<bool, String> {
    match holds(file) {
        Ok(None) => Ok(false),
        _ if force => Ok(true),
        Ok(Some(what)) => Err(format!(
            "{cmd}: {path} holds {what}. Nothing was changed. With --force it is used \
             all the same, and what is on it is lost"
        )),
        Err(e) => Err(format!("{cmd}: {path} cannot be read: {e}")),
    }
}

/// Stop before something that is on `path` is overwritten, if `force` was not given. This
/// is for an answer before anything else is done: `take_over` looks again.
pub(super) fn may_overwrite(cmd: &str, path: &str, force: bool) -> Result<(), String> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("{path} cannot be read: {e}")),
    };
    let Err(why) = look(cmd, path, &file, force) else {
        return Ok(());
    };
    // A volume in use is not one to use --force on.
    let busy = when_free(path, IN_USE_WAIT, || FileDisk::open_read_only(path));
    Err(match busy {
        Err(libc::EBUSY) => in_use(path),
        _ => why,
    })
}

/// A device or image for `mkfs`, `add` or `replace`, open and locked.
pub(super) struct NewDevice<'a> {
    path: &'a str,
    disk: FileDisk,
    /// Something is on it that has to go.
    clear: bool,
}

impl NewDevice<'_> {
    pub(super) fn blocks(&self) -> u64 {
        self.disk.total_blocks()
    }

    /// The device, without the marks of what was on it.
    pub(super) fn cleared(self) -> Result<FileDisk, String> {
        if self.clear {
            clear_ends(self.path)?;
        }
        Ok(self.disk)
    }
}

/// Open `path`: created with, or cut to, `blocks` blocks if given, else as it is. What is
/// on it is looked for again when nobody else can use it any more, before it changes:
/// another program can have made something of it since `may_overwrite`.
pub(super) fn take_over<'a>(
    cmd: &str,
    path: &'a str,
    blocks: Option<u64>,
    force: bool,
) -> Result<NewDevice<'a>, String> {
    if let Some(blocks) = blocks {
        possible_size(path, blocks)?;
    }
    let mut seen = Ok(false);
    let disk = when_free(path, IN_USE_WAIT, || {
        let look = |file: &File| {
            seen = look(cmd, path, file, force);
            seen.as_ref().map_or(Err(libc::EEXIST), |_| Ok(()))
        };
        match blocks {
            Some(blocks) => FileDisk::open_after(path, blocks, look),
            None => FileDisk::open_existing_after(path, look),
        }
    });
    let clear = seen?;
    let disk = disk.map_err(|e| match blocks {
        Some(blocks) => create_error(path, blocks, e),
        None => open_error(path, e),
    })?;
    Ok(NewDevice { path, disk, clear })
}

/// Clear both ends of `path`, so that no other program takes it for what it was. The
/// caller has it open and locked.
fn clear_ends(path: &str) -> Result<(), String> {
    let clear = || -> std::io::Result<()> {
        let mut file = File::options().write(true).open(path)?;
        let end = file.seek(SeekFrom::End(0))?;
        let len = (ENDS * BLOCK) as u64;
        let zeros = vec![0u8; ENDS * BLOCK];
        for at in [0, end.saturating_sub(len)] {
            file.write_all_at(&zeros[..len.min(end - at) as usize], at)?;
        }
        file.sync_data()
    };
    clear().map_err(|e| format!("{path} cannot be cleared: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each mark is found at its place, and by its own name.
    #[test]
    fn every_mark_is_known() {
        assert_eq!(known(&[]), None);
        assert_eq!(known(&vec![0; ENDS * BLOCK]), None);
        for &(at, mark, name) in MARKS {
            let mut head = vec![0; ENDS * BLOCK];
            head[at..at + mark.len()].copy_from_slice(mark);
            assert_eq!(known(&head), Some(name));
            // A file that ends in the middle of it.
            assert_eq!(known(&head[..at + mark.len() - 1]), None, "{name}");
        }
        for mark in [ZFS.to_le_bytes(), ZFS.to_be_bytes()] {
            let mut head = vec![0; ENDS * BLOCK];
            head[(1 << 17) + 5 * 1024..][..8].copy_from_slice(&mark);
            assert_eq!(known(&head), Some("a member of a ZFS pool"));
        }
    }

    /// Marks before the end, for sizes that fit no unit.
    #[test]
    fn every_mark_at_the_end_is_known() {
        for size in [ENDS * BLOCK, ENDS * BLOCK + 3 * 512, 300 * BLOCK + 512] {
            let len = ENDS * BLOCK;
            assert_eq!(known_at_end(&vec![0; len], size as u64), None);
            for &(back, mark, name) in END_MARKS {
                let mut tail = vec![0; len];
                tail[len - back..][..mark.len()].copy_from_slice(mark);
                assert_eq!(known_at_end(&tail, size as u64), Some(name));
            }
            for at in [size / 65536 * 65536 - 65536, (size - 8192) / 4096 * 4096] {
                let mut tail = vec![0; len];
                tail[at + len - size..][..4].copy_from_slice(b"\xfc\x4e\x2b\xa9");
                let found = known_at_end(&tail, size as u64);
                assert_eq!(found, Some("a member of a Linux RAID"), "{size} {at}");
            }
        }
        assert_eq!(known_at_end(&[], 0), None);
        assert_eq!(known_at_end(&[0; 100], 100), None);
    }

    /// What came onto it after the first look counts, and stays as it is.
    #[test]
    fn it_is_looked_at_again_when_it_is_locked() {
        let name = format!("nxfs-take-over-{}", std::process::id());
        let path = std::env::temp_dir().join(name);
        let p = path.to_str().unwrap();
        let empty = vec![0; 200 * BLOCK];
        // Data that begins behind what is looked at for marks.
        let mut late = empty.clone();
        late[150 * BLOCK] = 1;
        for blocks in [None, Some(MIN_TOTAL_BLOCKS)] {
            std::fs::write(&path, &empty).unwrap();
            may_overwrite("add", p, false).unwrap();
            std::fs::write(&path, &late).unwrap();
            let e = take_over("add", p, blocks, false).err().unwrap();
            assert!(e.contains("holds other data"), "{e}");
            assert!(std::fs::read(&path).unwrap() == late, "changed");
            let new = take_over("add", p, blocks, true).ok().unwrap();
            assert!(new.clear);
            drop(new.cleared().unwrap());
            std::fs::write(&path, &empty).unwrap();
            assert!(!take_over("add", p, blocks, false).ok().unwrap().clear);
        }
        std::fs::remove_file(&path).unwrap();
    }

    /// Boot code is no partition table; one partition makes it one.
    #[test]
    fn boot_code_alone_is_no_partition_table() {
        let mut head = vec![0x90; 446];
        head.resize(512, 0);
        head[510..].copy_from_slice(&[0x55, 0xaa]);
        assert_eq!(known(&head), None);
        // Bootable, type 0x83, from sector 2048 on, 4096 sectors.
        head[446] = 0x80;
        head[450] = 0x83;
        head[454..458].copy_from_slice(&2048u32.to_le_bytes());
        head[458..462].copy_from_slice(&4096u32.to_le_bytes());
        assert_eq!(known(&head), Some("a partition table"));
    }
}
