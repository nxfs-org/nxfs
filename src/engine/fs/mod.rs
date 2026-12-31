// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Namespace items (docs/v1/NAMESPACE.md) and filesystem operations.

use alloc::boxed::Box;
use alloc::vec::Vec;

use zeroize::Zeroize;

use super::crypt::TAG_LEN;
use super::fallible::{
    but_no_mem, but_no_mem_dev, device_error, is_damaged, no_mem, no_mem_count,
    try_boxed_zero_block, try_push, try_vec_from_slice, try_vec_with_capacity, try_vec_zeroed,
};
use super::format::*;
use crate::error::NxfsError;
use crate::format::fields::Time;
use crate::format::items::subvol::{Cursor, State, Status, SubvolMut, SubvolRef};
use crate::format::items::{file_extent as extent_item, inode as inode_item};
use crate::format::ptr::Ptr40;
use crate::format::registry::DATA_LOST;
use crate::format::registry::{STATE_DELETED, STATE_LIVING, STATE_RECEIVING};

#[cfg(test)]
std::thread_local! {
    pub(crate) static TEST_UNDO_SUCCESSFUL_CALL: core::cell::Cell<bool> =
        const { core::cell::Cell::new(false) };
    pub(crate) static TEST_DECOMPRESS_CALLS: core::cell::Cell<u64> =
        const { core::cell::Cell::new(0) };
}

pub const S_IFMT: u32 = 0o170000;
pub const S_IFDIR: u32 = 0o040000;
pub const S_IFREG: u32 = 0o100000;
pub const S_IFLNK: u32 = 0o120000;

pub const S_IFCHR: u32 = 0o020000;
pub const S_IFBLK: u32 = 0o060000;
pub const S_IFIFO: u32 = 0o010000;
pub const S_IFSOCK: u32 = 0o140000;

/// Set-group-ID mode bit; directories with this bit pass their GID to new children
/// and propagate `S_ISGID` to newly created subdirectories.
pub const S_ISGID: u32 = 0o2000;

/// A timestamp is valid when its nanoseconds are below one second.
pub fn valid_time(t: (u64, u32)) -> bool {
    t.1 < 1_000_000_000
}

/// Signed timestamp ordering for seconds stored as two's-complement i64.
pub fn time_key(t: (u64, u32)) -> (i64, u32) {
    (t.0 as i64, t.1)
}

pub const INODE_LEN: usize = 160;
/// So many bytes of an inode item are known. What is behind them stays as it is.
pub(crate) const INODE_KNOWN: usize = 140;

/// The known fields of an inode item (FORMAT 7.7, NAMESPACE 1). The seconds of
/// a time are an `i64` in a `u64`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct InodeItem {
    pub generation: u64,
    pub change_seq: u64,
    pub size: u64,
    pub blocks: u64,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u32,
    pub rdev: u64,
    pub flags: u64,
    pub atime: (u64, u32),
    pub mtime: (u64, u32),
    pub ctime: (u64, u32),
    pub crtime: (u64, u32),
    pub last_txn: u64,
    pub xattr_count: u64,
    /// Directories only: next DIR_INDEX value (monotonic, never reused, so
    /// readdir cookies stay stable); 0 for every other inode type.
    pub next_index: u64,
    /// For quotas, which this version does not have: it only goes with the file, also
    /// in a send stream.
    pub project: u32,
}

impl InodeItem {
    pub fn new(tgen: u64, mode: u32, nlink: u32, t: (u64, u32)) -> Self {
        Self {
            next_index: if mode & S_IFMT == S_IFDIR {
                FIRST_INDEX
            } else {
                0
            },
            generation: tgen,
            mode,
            nlink,
            atime: t,
            mtime: t,
            ctime: t,
            crtime: t,
            last_txn: tgen,
            ..Self::default()
        }
    }
    pub fn new_dir(tgen: u64, perm: u32, t: (u64, u32)) -> Self {
        Self::new(tgen, S_IFDIR | (perm & 0o7777), 2, t)
    }
    pub fn is_dir(&self) -> bool {
        self.mode & S_IFMT == S_IFDIR
    }
    pub fn encode(&self) -> Vec<u8> {
        let mut b = alloc::vec![0u8; INODE_LEN];
        put_u64(&mut b, 0, self.generation);
        put_u64(&mut b, 8, self.change_seq);
        put_u64(&mut b, 16, self.size);
        put_u64(&mut b, 24, self.blocks);
        put_u32(&mut b, 32, self.mode);
        put_u32(&mut b, 36, self.uid);
        put_u32(&mut b, 40, self.gid);
        put_u32(&mut b, 44, self.nlink);
        put_u64(&mut b, 48, self.rdev);
        put_u64(&mut b, 56, self.flags);
        for (o, t) in [
            (64, self.atime),
            (76, self.mtime),
            (88, self.ctime),
            (100, self.crtime),
        ] {
            put_u64(&mut b, o, t.0);
            put_u32(&mut b, o + 8, t.1);
        }
        put_u64(&mut b, 112, self.last_txn);
        put_u64(&mut b, 120, self.xattr_count);
        put_u64(&mut b, 128, self.next_index);
        put_u32(&mut b, 136, self.project);
        b
    }
    /// Only an inode of which the type or the size is not known is damaged. A
    /// number that is outside its range and hides nothing gets the nearest one
    /// inside: otherwise a wrong bit in a time would cost the file.
    pub fn decode(b: &[u8]) -> Result<Self> {
        let i = inode_item::InodeRef::parse(b)?;
        let t = |t: Time| (t.seconds as u64, t.nanos.min(999_999_999));
        let mut next_index = i.next_index();
        if i.kind()? == inode_item::FileType::Folder {
            next_index = next_index.max(FIRST_INDEX);
        }
        Ok(Self {
            generation: i.created_generation(),
            change_seq: i.change_seq().min(u64::MAX - 1),
            size: i.size(),
            blocks: i.mapped_blocks(),
            mode: i.mode(),
            uid: i.uid(),
            gid: i.gid(),
            nlink: i.links(),
            rdev: i.device(),
            flags: i.flags(),
            atime: t(i.atime()),
            mtime: t(i.mtime()),
            ctime: t(i.ctime()),
            crtime: t(i.created()),
            last_txn: i.changed_generation(),
            xattr_count: i.attributes(),
            next_index,
            project: i.project(),
        })
    }

    /// `NotSupported` if a flag says that what is in it is of a later version.
    pub(crate) fn understood(self) -> Result<Self> {
        inode_item::InodeRef::understood(self.flags)?;
        Ok(self)
    }

    /// With 0 in the fields that do not belong to its type (NAMESPACE 1), and without
    /// flags that only a feature explains: for a volume that has no unknown one.
    pub(crate) fn corrected(mut self) -> Self {
        self.flags &= !inode_item::INODE_NEEDS;
        self.mode &= 0xffff;
        let fmt = self.mode & S_IFMT;
        if fmt != S_IFREG && fmt != S_IFLNK {
            self.size = 0;
        }
        if fmt != S_IFCHR && fmt != S_IFBLK {
            self.rdev = 0;
        }
        if fmt != S_IFDIR {
            self.next_index = 0;
        }
        self
    }
}

/// Subvolume item (FORMAT 7.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubvolItem {
    /// None if it is encrypted and being deleted.
    pub root: TreePtr,
    pub uuid: [u8; 16],
    pub parent: u64,
    /// Number of birth: the commit that made it.
    pub parent_generation: u64,
    pub created: (u64, u32),
    /// Also flags that this version does not know. What the field `state` says
    /// follows from them.
    pub flags: u32,
    pub next_ino: u64,
    /// Generation of the last snapshot taken of (or creating) this
    /// subvolume: older extents may be shared with another subvolume.
    pub last_snapshot: u64,
    /// Key for the hashes of names. 0 if it is encrypted.
    pub dir_hash_key: [u8; 16],
    pub pending_ino: u64,
    /// How far a deletion has come (FORMAT 7.5).
    pub cursor: Cursor,
    /// The subvolume whose key slots count: itself, or 0 if not encrypted.
    pub crypt_root: u64,
    pub name: Vec<u8>,
}

impl Default for SubvolItem {
    fn default() -> Self {
        Self {
            root: TreePtr::NONE,
            uuid: [0; 16],
            parent: 0,
            parent_generation: 0,
            created: (0, 0),
            flags: 0,
            next_ino: 0,
            last_snapshot: 0,
            dir_hash_key: [0; 16],
            pending_ino: 0,
            cursor: Cursor::BEGIN,
            crypt_root: 0,
            name: Vec::new(),
        }
    }
}

impl SubvolItem {
    /// The first subvolume of a volume, made by its first commit.
    pub fn first(next_ino: u64, time: u64, dir_hash_key: [u8; 16]) -> Self {
        Self {
            parent_generation: 1,
            next_ino,
            created: (time, 0),
            dir_hash_key,
            ..Self::default()
        }
    }

    /// A new item.
    pub fn encode(&self) -> Vec<u8> {
        let mut b = SubvolRef::blank();
        if let Ok(mut m) = SubvolMut::over(&mut b) {
            m.set_fixed_len(SubvolRef::LEN as u16);
        }
        self.fields_over(b)
    }

    /// `b` is a fixed part with its right length. What this version does not
    /// know in it stays.
    fn fields_over(&self, mut b: Vec<u8>) -> Vec<u8> {
        // (It is long enough.)
        if let Ok(mut m) = SubvolMut::over(&mut b) {
            m.set_tree(Ptr40(self.root))
                .set_uuid(self.uuid)
                .set_parent(self.parent)
                .set_birth(self.parent_generation)
                .set_created_seconds(self.created.0 as i64)
                .set_created_nanos(self.created.1)
                .set_flags(self.flags)
                .set_next_ino(self.next_ino)
                .set_last_snapshot(self.last_snapshot)
                .set_name_len(self.name.len() as u8)
                .set_state(match self.flags & (SUBVOL_DELETING | SUBVOL_RECEIVING) {
                    0 => STATE_LIVING,
                    SUBVOL_RECEIVING => STATE_RECEIVING,
                    _ => STATE_DELETED,
                })
                .set_dir_hash_key(self.dir_hash_key)
                .set_pending_ino(self.pending_ino)
                .set_cursor(self.cursor)
                .set_crypt_root(self.crypt_root);
        }
        b.extend_from_slice(&self.name);
        b
    }

    /// The item over `current`, its present value, with the root pointer that
    /// stands there: the commit maintains that pointer.
    pub fn encode_over(&self, current: &[u8]) -> Result<Vec<u8>> {
        let mut b = self.encode_with_root(current)?;
        b[..TAGGED_PTR_LEN].copy_from_slice(field(current, 0, TAGGED_PTR_LEN)?);
        Ok(b)
    }

    /// The same with the root pointer of `self`.
    pub fn encode_with_root(&self, current: &[u8]) -> Result<Vec<u8>> {
        let old = SubvolRef::parse(current)?;
        let fixed = field(current, 0, old.fixed_len().into())?;
        Ok(self.fields_over(try_vec_from_slice(fixed)?))
    }

    /// Validation without allocation, shared with the boot reader: the places
    /// that tell what subvolume `id` is must agree (FORMAT 7.1). Returns the
    /// root pointer and the flags. (Whether the pointer leads anywhere, the
    /// reading of the node says.) `later`: the volume has a feature that this
    /// version does not know, which can explain what is strange here.
    pub fn validate(b: &[u8], id: u64, later: bool) -> Result<(TreePtr, u32)> {
        let s = SubvolRef::parse(b)?;
        s.status(&Self::any_volume(later), id)?;
        let root = s.tree().0;
        let root = if root.is_none() { TreePtr::NONE } else { root };
        Ok((root, s.flags()))
    }

    /// What opening subvolume `id` needs: the root pointer and the flags. One whose
    /// places do not agree can still be read, as long as its root is a plain node
    /// and no deletion has begun (FORMAT 7.1).
    pub(crate) fn to_open(b: &[u8], id: u64, later: bool) -> Result<(TreePtr, u32)> {
        match Self::validate(b, id, later) {
            Err(NxfsError::Corrupted) => {
                let any = Self::any_volume(later);
                let s = SubvolRef::parse(b)?;
                match s.is_still_readable(&any) {
                    true => Ok((s.tree().0, SUBVOL_READ_ONLY)),
                    false => Err(NxfsError::Corrupted),
                }
            }
            r => r,
        }
    }

    /// `NotSupported` if one of these flags says that what is in the subvolume is of a
    /// later version.
    pub(crate) fn understood(flags: u32) -> Result<()> {
        Ok(SubvolRef::understood(flags)?)
    }

    fn any_volume(later: bool) -> crate::format::items::Volume {
        crate::format::items::Volume {
            generation: MAX_GENERATION,
            end_block: u64::MAX,
            group_blocks: DEFAULT_GROUP_BLOCKS,
            later,
        }
    }

    /// Key for the hashes of names, in an item that `to_open` took.
    pub(super) fn dir_hash_key_of(b: &[u8]) -> Result<[u8; 16]> {
        Ok(SubvolRef::parse(b)?.dir_hash_key())
    }

    /// `last_snapshot` of an item that `to_open` took.
    pub(super) fn last_snapshot_of(b: &[u8]) -> Result<u64> {
        Ok(SubvolRef::parse(b)?.last_snapshot())
    }

    /// The item of subvolume `id`.
    pub fn decode(b: &[u8], id: u64, later: bool) -> Result<Self> {
        let (root, flags) = Self::validate(b, id, later)?;
        let s = SubvolRef::parse(b)?;
        Ok(Self {
            root,
            uuid: s.uuid(),
            parent: s.parent(),
            parent_generation: s.birth(),
            created: (
                s.created_seconds() as u64,
                s.created_nanos().min(999_999_999),
            ),
            flags,
            next_ino: s.next_ino(),
            last_snapshot: s.last_snapshot(),
            dir_hash_key: s.dir_hash_key(),
            pending_ino: s.pending_ino(),
            cursor: s.cursor(),
            crypt_root: s.crypt_root(),
            name: try_vec_from_slice(s.name())?,
        })
    }
}

pub const CRYPT_META_VERSION: u8 = 1;
pub const CRYPT_META_LEN: usize = 64;

/// The item `(0, CRYPT_META, 0)` in the tree of an encrypted subvolume
/// (ENCRYPTION 8): what its plain subvolume item must not tell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CryptMetaItem {
    /// Also flags that this version does not know.
    pub flags: u32,
    pub next_ino: u64,
    /// The pointer to the tag tree; none: there is no written data.
    pub tags: TreePtr,
    pub pending_ino: u64,
}

impl CryptMetaItem {
    pub const fn empty(next_ino: u64) -> Self {
        Self {
            flags: 0,
            next_ino,
            tags: TreePtr::NONE,
            pending_ino: 0,
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut b = alloc::vec![0u8; CRYPT_META_LEN];
        b[0] = CRYPT_META_VERSION;
        self.put(&mut b);
        b
    }

    /// Over `current`, its present value, of which everything stays that this
    /// version does not know.
    pub fn encode_over(&self, mut current: Vec<u8>) -> Result<Vec<u8>> {
        Self::decode(&current)?;
        self.put(&mut current);
        Ok(current)
    }

    fn put(&self, b: &mut [u8]) {
        put_u32(b, 4, self.flags);
        put_u64(b, 8, self.next_ino);
        self.tags.encode_tagged(&mut b[16..56]);
        put_u64(b, 56, self.pending_ino);
    }

    pub fn decode(b: &[u8]) -> Result<Self> {
        let b = field(b, 0, CRYPT_META_LEN)?;
        match b[0] {
            CRYPT_META_VERSION => {}
            0 => return Err(NxfsError::Corrupted),
            _ => return Err(NxfsError::NotSupported),
        }
        let next_ino = get_u64(b, 8);
        if next_ino < FIRST_FREE_INO || next_ino == u64::MAX {
            return Err(NxfsError::Corrupted);
        }
        let tags = TreePtr::decode_tagged(&b[16..56])?;
        if !tags.is_none() && tags.kind != NODE_ENCRYPTED {
            return Err(NxfsError::Corrupted);
        }
        Ok(Self {
            flags: get_u32(b, 4),
            next_ino,
            tags,
            pending_ino: get_u64(b, 56),
        })
    }
}

/// Access-time update policy (`MountOptions::atime`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AtimeMode {
    /// Never implicitly update `atime` on reads or directory listings.
    ///
    /// Core `Volume::mount` defaults to `NoAtime` so read-heavy callers keep
    /// strict bounded-heap reads with zero metadata writes; the FUSE frontend
    /// defaults to `Relatime` unless `-o noatime` is requested.
    #[default]
    NoAtime,
    /// Update `atime` on access when `atime <= mtime`, `atime <= ctime`, or
    /// at least 24 hours (86,400 s) have passed since `atime`.
    Relatime,
    /// Update `atime` on every access when the clock differs from `atime`.
    StrictAtime,
}

const RELATIME_AGE_SECS: u64 = 86_400;

fn should_update_atime(
    mode: AtimeMode,
    no_dir_atime: bool,
    is_dir: bool,
    i: &InodeItem,
    now: (u64, u32),
) -> bool {
    if mode == AtimeMode::NoAtime || (is_dir && no_dir_atime) || now == i.atime {
        return false;
    }
    match mode {
        AtimeMode::NoAtime => false,
        AtimeMode::StrictAtime => true,
        AtimeMode::Relatime => {
            time_key(i.atime) <= time_key(i.mtime)
                || time_key(i.atime) <= time_key(i.ctime)
                || match time_key(i.atime).0.checked_add(RELATIME_AGE_SECS as i64) {
                    Some(day_later) => time_key(now) >= (day_later, i.atime.1),
                    None => false,
                }
        }
    }
}

/// Options for `Volume::mount_with` / `mount_pool_with`.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct MountOptions {
    /// Node-cache capacity, in nodes, in force from the first node read
    /// (`set_cache_limit` later changes it). At most about 9 KiB per
    /// cached node (`docs/API.md` 7). Below 256 it is also about the
    /// number of tree nodes one commit of a truncate or a reclamation step
    /// may change (at least 32): such work then takes more, smaller commits.
    pub cache_limit: usize,
    /// Node-cache capacity in heap bytes, in force from the first node read
    /// (`set_cache_bytes` later changes it); `None`: no byte limit.
    /// Whichever of this and `cache_limit` is reached first evicts, so the
    /// cache never holds more than this many bytes (`Node::heap_bytes`:
    /// requested bytes, allocator overhead excluded).
    pub cache_bytes: Option<usize>,
    /// Most heap bytes for the bitmaps of the free space, which are not part of the
    /// cache (`set_bitmap_bytes` later changes it). `None`: those of each block group
    /// that was used once stay, with the usual group size 32 KiB for each GiB. With a limit
    /// some are read again; what one transaction changes stays all the same.
    pub bitmap_bytes: Option<usize>,
    /// Skip mount-time reclamation: pending items stay durable and are
    /// reclaimed by later `reclaim(budget)` calls (`reclaim_pending`
    /// tells whether any remain).
    pub defer_reclaim: bool,
    /// Reclamation only on request: nothing reclaims
    /// implicitly, neither mount (as `defer_reclaim`), `sync` and the
    /// calls that sync (unmount, select_subvol, snapshot, scrub, resilver), nor
    /// `delete_subvol` (it returns after its marking commit), nor the
    /// per-call reclamation of unlink, rename-over, rmdir, the last release
    /// and a shrinking truncate's tail. All pending work is done by
    /// `reclaim(budget)`; `repair` is the exception (it reclaims first).
    /// Work that grows with what is pending: see `docs/API.md` 7.
    pub reclaim_on_request: bool,
    /// Access-time update policy for reads and directory listings.
    pub atime: AtimeMode,
    /// Suppress implicit directory `atime` updates (`nodiratime`).
    pub no_dir_atime: bool,
    /// Maximum tree/extent items dropped per internal reclamation transaction
    /// (orphan reclamation, truncate-tail reclamation, shrinking truncate's
    /// inline prefix, and subvolume drop). Defaults to
    /// [`RECLAIM_ITEMS_PER_TXN`] (64); must be at least
    /// [`MIN_RECLAIM_ITEMS_PER_TXN`] (4). Smaller values trade more
    /// transactions for lower peak reclamation heap.
    pub reclaim_items_per_txn: usize,
    /// Placement policy: on single-device volumes keep data in the lower and
    /// metadata in the upper half of the device, falling back to the whole
    /// device when a half is full. Bounds the extent-tree work of reclaim on
    /// fragmented snapshot-shared files. Default off.
    pub locality: bool,
    /// Put the data of small files into the tree. Files that have it there keep it
    /// without this too.
    pub inline_data: bool,
    /// Compress new file writes with LZ4 (requires the volume's `lz4` feature;
    /// mounting a volume without it fails with `NotSupported` without modifying
    /// the volume). Data that does not save at least one 4 KiB block is stored
    /// uncompressed. Has no effect in a basic subvolume (FORMAT 9); refused on
    /// an encrypted subvolume without `CRYPT_FLAG_LZ4` (ENCRYPTION 7). Default off.
    pub compress: bool,
    /// When the device is told about blocks that are free. Default: in each commit.
    pub discards: Discards,
    /// Where random numbers come from. Default: the system, where there is one.
    pub random: Option<RandomSource>,
}

/// Fills all bytes with random numbers that nobody can guess; `false`: there are
/// none (yet).
pub type RandomSource = fn(&mut [u8]) -> bool;

/// The source of the system.
#[cfg(all(unix, not(test)))]
pub const RANDOM: Option<RandomSource> = Some(|mut out| {
    while !out.is_empty() {
        // SAFETY: `out` is writable for `out.len()` bytes.
        let n = unsafe { libc::getrandom(out.as_mut_ptr().cast(), out.len(), 0) };
        if n > 0 {
            out = &mut out[n as usize..];
        } else if n == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            return false;
        }
    }
    true
});
#[cfg(all(not(unix), not(test)))]
pub const RANDOM: Option<RandomSource> = None;
/// In tests: always the same numbers, for each thread.
#[cfg(test)]
pub const RANDOM: Option<RandomSource> = Some(|out| {
    std::thread_local! {
        static NEXT: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
    }
    for part in out.chunks_mut(8) {
        let n = NEXT.with(|n| n.replace(n.get() + 1));
        let word = siphash24(b"numbers for test", &n.to_le_bytes()).to_le_bytes();
        part.copy_from_slice(&word[..part.len()]);
    }
    true
});

impl Default for MountOptions {
    fn default() -> Self {
        Self {
            cache_limit: super::store::CACHE_LIMIT,
            cache_bytes: None,
            bitmap_bytes: None,
            defer_reclaim: false,
            reclaim_on_request: false,
            atime: AtimeMode::NoAtime,
            no_dir_atime: false,
            reclaim_items_per_txn: RECLAIM_ITEMS_PER_TXN,
            locality: false,
            inline_data: false,
            compress: false,
            discards: Discards::default(),
            random: RANDOM,
        }
    }
}

/// Attribute changes for `setattr_with` and `truncate_setattr` (`None`:
/// unchanged, except `ctime`, which is then the volume's clock).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SetAttr {
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub atime: Option<(u64, u32)>,
    pub mtime: Option<(u64, u32)>,
    /// Only for a frontend whose kernel keeps the change time itself (FUSE
    /// writeback caching); users must not be able to choose it.
    pub ctime: Option<(u64, u32)>,
}

impl SetAttr {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
    fn apply(&self, i: &mut InodeItem) {
        if let Some(m) = self.mode {
            i.mode = (i.mode & S_IFMT) | (m & 0o7777);
        }
        if let Some(u) = self.uid {
            i.uid = u;
        }
        if let Some(g) = self.gid {
            i.gid = g;
        }
        if let Some(t) = self.atime {
            i.atime = t;
        }
        if let Some(t) = self.mtime {
            i.mtime = t;
        }
        if let Some(t) = self.ctime {
            i.ctime = t;
        }
    }
    fn times_valid(&self) -> bool {
        [self.atime, self.mtime, self.ctime]
            .into_iter()
            .flatten()
            .all(valid_time)
    }
}

/// What a file loses when its contents, size or owner change: its set-id bits
/// (`mode`: the bits to clear) and its file capabilities. The change does this
/// in its own transaction, so it is done with the change or not at all.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Strip {
    pub mode: u32,
    pub capability: bool,
}

pub use crate::format::items::subvol::{
    SUBVOL_BASIC, SUBVOL_DELETED as SUBVOL_DELETING, SUBVOL_ENCRYPTED as SUBVOL_F_ENCRYPTED,
    SUBVOL_NEEDS, SUBVOL_READ_ONLY, SUBVOL_RECEIVING, SUBVOL_UNKNOWN, SUBVOL_WORK,
};

/// One mapping of physical blocks, as a run (the data pass
/// keeps one entry per mapping item, never one per block).
#[derive(Clone, Copy, Debug)]
pub(crate) struct MapRun {
    pub start: u64,
    pub len: u64,
    pub ino: u64,
    pub kind: u8,
    pub subvol: u64,
    pub generation: u64,
}

pub(crate) const RUN_PLAIN: u8 = 0;
pub(crate) const RUN_PREALLOC: u8 = 1;
pub(crate) const RUN_XATTR: u8 = 2;
pub(crate) const RUN_COMPRESSED: u8 = 3;

/// Mappings collected from every subvolume for the volume-wide data pass.
#[derive(Default)]
pub(crate) struct DataAgg {
    /// Every mapping run of every subvolume.
    pub runs: Vec<MapRun>,
    /// First block of each mapping item, per distinct leaf (refcounts).
    pub map_starts: Vec<u64>,
}

/// Root item length (FORMAT 7.1): the pointer with its tag, flags, reserved.
pub const ROOT_ITEM_LEN: usize = 48;

// ======================================================================
// Directory, reference and file-extent item encodings
// ======================================================================

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;

use super::fsck::Report;

mod cached;
mod crypt;
mod lost;
pub use cached::Piece;
pub use crypt::UnlockedRoot;
mod pool;
mod pool_change;
mod pool_copy;
mod pool_rebuild;
pub use pool_change::RemoveProgress;
pub use pool_rebuild::{RebuildProgress, ScrubReport};
mod prealloc;
mod repair;
pub use repair::{RepairLog, RepairOptions};
mod subvol;
pub use subvol::SubvolInfo;
mod xattr;
use super::ncache::Cell;
use super::store::{BackRef, COMMIT_MIN_FREES, CommitBudget, Mapping, RangeSet, SavePoint, Store};
pub use super::store::{Class, Cost, Discards};
pub use super::store::{Needs, WhyReadOnly, required_features};
use crate::storage::{BlockDevice, crc32c};

mod attr;
mod check;
mod check_data;
mod check_names;
mod clone;
mod csum;
mod dir;
mod enlarge;
mod extent;
mod features;
mod free;
mod identity;
use extent::Ready;
use free::{Freed, inode_key};
#[cfg(test)]
pub(crate) use free::{TEST_ONLY_PIECES, TEST_PIECES};
mod inline;
mod inode;
mod link;
mod make;
mod open;
mod open_files;
mod punch;
mod read;
mod reclaim;
mod release;
mod tail;
mod truncate;
mod txn;
mod work;
mod write;
pub(crate) use dir::WayUp;
pub use prealloc::{FALLOC_KEEP_SIZE, FALLOC_PUNCH_HOLE, FALLOC_ZERO_RANGE, FileRun};
pub(crate) use xattr::valid_xattr_name;
pub(crate) use xattr::{XATTR_BACKREF, XEntry, XValue, decode_xattrs, without_runs};
pub use xattr::{XATTR_CREATE, XATTR_INLINE_MAX, XATTR_REPLACE, XATTR_VALUE_MAX};

/// Tree id of the *selected* subvolume (an alias the store maps to the
/// real id). Keys and back-references use `store.selected()`.
pub const SV: u64 = super::store::CUR_SUBVOL;
/// First DIR_INDEX value (0 and 1 are "." and "..", synthesized).
pub const FIRST_INDEX: u64 = 2;
/// Blocks per checksum item (array of CRC32C).
pub const CSUM_PER_ITEM: u64 = 256;
/// Extent items dropped per reclamation transaction by default.
pub const RECLAIM_ITEMS_PER_TXN: usize = 64;
/// Minimum item budget accepted for `MountOptions::reclaim_items_per_txn` and
/// `Volume::set_reclaim_items_per_txn`. Must be at least 4 so an orphan step
/// can always cover the 2-to-3-item metadata tail removal (inode,
/// mark, and flag of the subvolume) without livelock.
pub const MIN_RECLAIM_ITEMS_PER_TXN: usize = 4;

pub const EXT_REGULAR: u8 = 0;
pub const EXT_INLINE: u8 = 1;
/// Preallocated, unwritten extent: blocks reserved, reads return zeros, no
/// checksums (NAMESPACE.md 2).
pub const EXT_PREALLOC: u8 = 2;
/// Here was data, or perhaps a hole, and nobody knows it any more: reading fails. No
/// disk blocks (REPAIR 5).
pub const EXT_LOST: u8 = DATA_LOST;
pub const FILE_EXTENT_LEN: usize = 48;
/// Largest inline payload: what one leaf item can hold after the file
/// extent header (the old constant 2048 did not fit).
pub const MAX_INLINE: usize = super::node::MAX_ITEM - FILE_EXTENT_LEN;
/// Longest symlink target (PATH_MAX - 1). Targets longer than
/// `MAX_INLINE` are stored in a regular one-block extent (NAMESPACE.md 5).
pub const MAX_SYMLINK: usize = 4095;

pub const RENAME_NOREPLACE: u32 = 1;
pub const RENAME_EXCHANGE: u32 = 2;
/// Leave a character device 0/0 at the old name (for overlayfs).
pub const RENAME_WHITEOUT: u32 = 4;

pub(crate) fn file_type(mode: u32) -> u8 {
    ((mode & S_IFMT) >> 12) as u8
}

pub fn valid_name(name: &[u8]) -> Result<()> {
    if name.len() > MAX_NAME {
        return Err(NxfsError::NameTooLong);
    }
    if name.is_empty() || name == b"." || name == b".." || name.iter().any(|&c| c == b'/' || c == 0)
    {
        return Err(NxfsError::Invalid);
    }
    Ok(())
}

/// One entry of a DIR_HASH item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HashEntry {
    pub ino: u64,
    pub ty: u8,
    pub index: u64,
    pub name: Vec<u8>,
}

pub(crate) struct LocatedEntry {
    pub(crate) key: Key,
    pub(crate) entry: HashEntry,
    pub(crate) cont: Chain,
    pub(crate) list: Vec<HashEntry>,
}

/// DIR_HASH item flag: names hashing to this or an earlier key may continue
/// in the item at key + 1 (NAMESPACE.md 3, collision continuation).
pub const HASH_CONT: u8 = 1;
/// Bound on a collision chain walked by lookups and fsck.
pub const MAX_HASH_CHAIN: u64 = 1 << 16;

/// The flags of a DIR_HASH or XATTR item. Those that are not known stay.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Chain(u8);

impl Chain {
    /// More names of this hash can be in the item at key + 1.
    pub(crate) fn goes_on(self) -> bool {
        self.0 & HASH_CONT != 0
    }
    pub(crate) fn going_on(self) -> Self {
        Self(self.0 | HASH_CONT)
    }
}

/// DIR_HASH value: `flags 1 | entries`. A continued item may be empty; any other
/// one without entries is superfluous.
pub(crate) fn encode_hash(cont: Chain, v: &[HashEntry]) -> Vec<u8> {
    let mut b = alloc::vec![cont.0];
    for e in v {
        b.extend_from_slice(&e.ino.to_le_bytes());
        b.push(e.ty);
        b.extend_from_slice(&e.index.to_le_bytes());
        b.push(e.name.len() as u8);
        b.extend_from_slice(&e.name);
    }
    b
}

pub(crate) fn decode_hash(b: &[u8]) -> Result<(Chain, Vec<HashEntry>)> {
    let cont = Chain(*b.first().ok_or(NxfsError::Corrupted)?);
    let mut v = Vec::new();
    let mut p = 1;
    while p < b.len() {
        let h = field(b, p, 18)?;
        let nl = usize::from(h[17]);
        let name = field(b, p + 18, nl)?;
        if nl == 0 {
            return Err(NxfsError::Corrupted);
        }
        let entry = HashEntry {
            ino: get_u64(h, 0),
            ty: h[8],
            index: get_u64(h, 9),
            name: try_vec_from_slice(name)?,
        };
        try_push(&mut v, entry)?;
        p += 18 + nl;
    }
    Ok((cont, v))
}

/// Allocation-free lookup inside a `DIR_HASH` item; validates every entry in
/// the item identically to [`decode_hash`] and returns `(cont, Some(ino))` on
/// a match.
fn scan_hash_ino(b: &[u8], target: &[u8]) -> Result<(Chain, Option<u64>)> {
    let cont = Chain(*b.first().ok_or(NxfsError::Corrupted)?);
    let mut found = None;
    let mut p = 1;
    while p < b.len() {
        let h = field(b, p, 18)?;
        let nl = usize::from(h[17]);
        let name = field(b, p + 18, nl)?;
        if nl == 0 {
            return Err(NxfsError::Corrupted);
        }
        if found.is_none() && name == target {
            found = Some(get_u64(h, 0));
        }
        p += 18 + nl;
    }
    Ok((cont, found))
}

/// INODE_EXTREF value: list of (parent, index, name) for links that did not
/// fit in their parent's INODE_REF item (NAMESPACE.md 1).
pub(crate) fn encode_extrefs(v: &[(u64, u64, Vec<u8>)]) -> Vec<u8> {
    let mut b = Vec::new();
    for (p, i, n) in v {
        b.extend_from_slice(&p.to_le_bytes());
        b.extend_from_slice(&i.to_le_bytes());
        b.push(n.len() as u8);
        b.extend_from_slice(n);
    }
    b
}

pub(crate) fn decode_extrefs(b: &[u8]) -> Result<Vec<(u64, u64, Vec<u8>)>> {
    let mut v = Vec::new();
    let mut p = 0;
    while p < b.len() {
        let h = field(b, p, 17)?;
        let nl = usize::from(h[16]);
        if nl == 0 {
            return Err(NxfsError::Corrupted);
        }
        let name = try_vec_from_slice(field(b, p + 17, nl)?)?;
        try_push(&mut v, (get_u64(h, 0), get_u64(h, 8), name))?;
        p += 17 + nl;
    }
    if v.is_empty() {
        return Err(NxfsError::Corrupted);
    }
    Ok(v)
}

pub(crate) fn encode_index(ino: u64, ty: u8, name: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(10 + name.len());
    b.extend_from_slice(&ino.to_le_bytes());
    b.push(ty);
    b.push(name.len() as u8);
    b.extend_from_slice(name);
    b
}

fn decode_index_ref(b: &[u8]) -> Result<(u64, u8, &[u8])> {
    let h = field(b, 0, 10)?;
    let nl = usize::from(h[9]);
    if nl == 0 || b.len() != 10 + nl {
        return Err(NxfsError::Corrupted);
    }
    Ok((get_u64(h, 0), h[8], &b[10..]))
}

pub(crate) fn decode_index(b: &[u8]) -> Result<(u64, u8, Vec<u8>)> {
    let (ino, ty, name) = decode_index_ref(b)?;
    Ok((ino, ty, try_vec_from_slice(name)?))
}

/// INODE_REF value: list of (index, name) for links from one parent.
pub(crate) fn encode_refs(v: &[(u64, Vec<u8>)]) -> Vec<u8> {
    let mut b = Vec::new();
    for (i, n) in v {
        b.extend_from_slice(&i.to_le_bytes());
        b.push(n.len() as u8);
        b.extend_from_slice(n);
    }
    b
}

pub(crate) fn decode_refs(b: &[u8]) -> Result<Vec<(u64, Vec<u8>)>> {
    let mut v = Vec::new();
    let mut p = 0;
    while p < b.len() {
        let h = field(b, p, 9)?;
        let nl = usize::from(h[8]);
        if nl == 0 {
            return Err(NxfsError::Corrupted);
        }
        let name = try_vec_from_slice(field(b, p + 9, nl)?)?;
        try_push(&mut v, (get_u64(h, 0), name))?;
        p += 9 + nl;
    }
    if v.is_empty() {
        return Err(NxfsError::Corrupted);
    }
    Ok(v)
}

/// File extent item (NAMESPACE 2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileExtent {
    pub kind: u8,
    pub disk_start: u64,
    pub disk_len: u64,
    pub num_bytes: u64,
    /// In which the blocks were written (of preallocated ones: allocated).
    pub generation: u64,
    /// 0 = none, 1 = LZ4 (regular extents only).
    pub compression: u8,
    /// Logical byte offset of this item's data inside the (decompressed)
    /// extent: 0 except for trimmed pieces of a compressed extent.
    pub extent_offset: u64,
    pub inline: InlineData,
    pub kept: KeptExtent,
}

/// The content of a small file, or the target of a link. It can be from an
/// encrypted subvolume, so it is overwritten before its memory is given back.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InlineData(Vec<u8>);

impl InlineData {
    /// The caller has to overwrite what it gets.
    pub fn take(&mut self) -> Vec<u8> {
        core::mem::take(&mut self.0)
    }
}

impl core::ops::Deref for InlineData {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for InlineData {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

/// What a later version has put into a file extent item. It goes into each
/// part of the item, and stays when the item changes (COMPATIBILITY 4).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct KeptExtent {
    pub reserved: [u8; 4],
    /// From the fields that are known to `fixed_len`.
    pub fields: Vec<u8>,
    /// Behind `fixed_len`, if the item has no inline data.
    pub rest: Vec<u8>,
}

impl KeptExtent {
    fn try_clone(&self) -> Result<Self> {
        Ok(Self {
            reserved: self.reserved,
            fields: try_vec_from_slice(&self.fields)?,
            rest: try_vec_from_slice(&self.rest)?,
        })
    }
}

/// Inode flag: nobody can change the file or directory. (Obeyed by who offers it to users,
/// like the next one, and not by this engine: NAMESPACE 1.)
pub const INODE_IMMUTABLE: u64 = 1 << 0;
/// Inode flag: data or names can only be added.
pub const INODE_APPEND: u64 = 1 << 1;
/// Inode flag: compress new data with LZ4.
pub const INODE_COMPRESS: u64 = 1 << 4;

/// File-extent compression value for LZ4.
pub const COMPRESS_LZ4: u8 = 1;
/// Largest logical size of one compressed extent, in blocks (64 KiB: one
/// LZ4 block: NAMESPACE 2).
pub const COMPRESS_MAX_BLOCKS: u64 = 16;
/// Header of a compressed extent's stored data: logical_len u32, comp_len u32.
pub const COMPRESS_HDR: usize = 8;

/// Borrowed, validated view of a file extent item (`FileExtent::parse`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileExtentRef<'a> {
    pub kind: u8,
    pub disk_start: u64,
    pub disk_len: u64,
    pub num_bytes: u64,
    pub generation: u64,
    pub compression: u8,
    pub extent_offset: u64,
    pub inline: &'a [u8],
    reserved: [u8; 4],
    fields: &'a [u8],
    rest: &'a [u8],
}

impl FileExtentRef<'_> {
    pub(super) fn try_to_owned(&self) -> Result<FileExtent> {
        Ok(FileExtent {
            kind: self.kind,
            disk_start: self.disk_start,
            disk_len: self.disk_len,
            num_bytes: self.num_bytes,
            generation: self.generation,
            compression: self.compression,
            extent_offset: self.extent_offset,
            inline: InlineData(try_vec_from_slice(self.inline)?),
            kept: KeptExtent {
                reserved: self.reserved,
                fields: try_vec_from_slice(self.fields)?,
                rest: try_vec_from_slice(self.rest)?,
            },
        })
    }
}

impl FileExtent {
    fn mapped(kind: u8, disk_start: u64, disk_len: u64, generation: u64) -> Self {
        Self {
            kind,
            disk_start,
            disk_len,
            num_bytes: disk_len * BLOCK as u64,
            generation,
            compression: 0,
            extent_offset: 0,
            inline: InlineData::default(),
            kept: KeptExtent::default(),
        }
    }

    /// `blocks` written blocks, not compressed.
    pub fn written(disk_start: u64, blocks: u64, generation: u64) -> Self {
        Self::mapped(EXT_REGULAR, disk_start, blocks, generation)
    }

    /// `blocks` preallocated blocks.
    pub fn unwritten(disk_start: u64, blocks: u64, generation: u64) -> Self {
        Self::mapped(EXT_PREALLOC, disk_start, blocks, generation)
    }

    /// `blocks` blocks of the file, compressed to `stored`.
    pub fn compressed(disk_start: u64, stored: u64, blocks: u64, generation: u64) -> Self {
        Self {
            compression: COMPRESS_LZ4,
            num_bytes: blocks * BLOCK as u64,
            ..Self::written(disk_start, stored, generation)
        }
    }

    /// `blocks` blocks of the file that a repair could not find.
    pub fn lost(blocks: u64, generation: u64) -> Self {
        Self {
            num_bytes: blocks * BLOCK as u64,
            ..Self::mapped(EXT_LOST, 0, 0, generation)
        }
    }

    /// The whole content of a small file, or the target of a link.
    pub fn inline(content: Vec<u8>, generation: u64) -> Self {
        Self {
            kind: EXT_INLINE,
            num_bytes: content.len() as u64,
            inline: InlineData(content),
            ..Self::written(0, 0, generation)
        }
    }

    /// `blocks` blocks of the file from block `skip` of this mapping on, as a
    /// mapping of their own. What it does not know, a part has as well.
    pub fn part(&self, skip: u64, blocks: u64) -> Result<Self> {
        let bs = BLOCK as u64;
        if skip.checked_add(blocks).is_none_or(|e| e > self.lblocks()) {
            return Err(NxfsError::Corrupted);
        }
        let mut p = Self {
            kept: self.kept.try_clone()?,
            num_bytes: blocks * bs,
            ..Self::mapped(self.kind, self.disk_start, self.disk_len, self.generation)
        };
        if self.kind == EXT_LOST {
            // (It has none on the disk.)
        } else if self.compression != 0 {
            // (Its blocks can be read only together.)
            p.compression = self.compression;
            p.extent_offset = self.extent_offset + skip * bs;
        } else {
            p.disk_start = self.disk_start + skip;
            p.disk_len = blocks;
        }
        Ok(p)
    }

    /// The longest content that this item can have inline.
    pub fn max_inline(&self) -> usize {
        MAX_INLINE.saturating_sub(self.kept.fields.len())
    }

    /// The blocks that this item maps on the disk.
    pub fn mapping(&self) -> Option<Mapping> {
        self.is_mapped().then_some(Mapping {
            start: self.disk_start,
            len: self.disk_len,
            generation: self.generation,
        })
    }

    /// The blocks of the file that this item stands for: mapped ones, or lost ones.
    pub fn lblocks(&self) -> u64 {
        match self.kind {
            EXT_INLINE => 0,
            _ => self.num_bytes / BLOCK as u64,
        }
    }

    /// The part of `lblocks` that the inode counts: lost blocks are not mapped.
    pub fn blocks(&self) -> u64 {
        match self.is_mapped() {
            true => self.lblocks(),
            false => 0,
        }
    }

    /// What was written here counts as data, also if it is lost.
    pub fn is_data(&self) -> bool {
        self.kind == EXT_REGULAR || self.kind == EXT_LOST
    }

    /// Maps disk blocks (regular or preallocated).
    pub fn is_mapped(&self) -> bool {
        self.kind == EXT_REGULAR || self.kind == EXT_PREALLOC
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut b = alloc::vec![0u8; FILE_EXTENT_LEN];
        b[0] = self.kind;
        b[1] = self.compression;
        let fixed_len = FILE_EXTENT_LEN + self.kept.fields.len();
        b[2..4].copy_from_slice(&(fixed_len as u16).to_le_bytes());
        b[4..8].copy_from_slice(&self.kept.reserved);
        put_u64(&mut b, 8, self.disk_start);
        put_u64(&mut b, 16, self.disk_len);
        put_u64(&mut b, 24, self.extent_offset);
        put_u64(&mut b, 32, self.num_bytes);
        put_u64(&mut b, 40, self.generation);
        b.extend_from_slice(&self.kept.fields);
        b.extend_from_slice(match self.kind {
            EXT_INLINE => &self.inline,
            _ => &self.kept.rest,
        });
        b
    }

    /// Allocation-free decode and validation (the boot reader uses it);
    /// `decode` is this plus a copy of what is not a field.
    pub fn parse(b: &[u8]) -> Result<FileExtentRef<'_>> {
        let e = extent_item::FileExtentRef::parse_alone(b)?;
        let (fixed, behind) = b
            .split_at_checked(e.fixed_len().into())
            .ok_or(NxfsError::Corrupted)?;
        let (inline, rest) = match e.kind() {
            EXT_INLINE => (behind, &[][..]),
            _ => (&[][..], behind),
        };
        Ok(FileExtentRef {
            kind: e.kind(),
            disk_start: e.first_block(),
            disk_len: e.blocks(),
            num_bytes: e.length(),
            generation: e.generation(),
            compression: e.compression(),
            extent_offset: e.offset(),
            inline,
            reserved: [b[4], b[5], b[6], b[7]],
            fields: &fixed[FILE_EXTENT_LEN..],
            rest,
        })
    }

    pub fn decode(b: &[u8]) -> Result<Self> {
        Self::parse(b)?.try_to_owned()
    }
}

// ======================================================================
// Volume
// ======================================================================

/// Durability mode (docs/API.md 4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Durability {
    /// Every mutating call is durable when it returns (default).
    PerCall,
    /// Calls join one transaction; durable after `sync`/`fsync`/`unmount`
    /// or when the batch holds `max_dirty_nodes` dirty nodes. A crash
    /// loses at most the uncommitted batch, never part of it.
    Batched { max_dirty_nodes: usize },
}

/// Stable inode handle within a subvolume.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct InodeRef {
    pub ino: u64,
    pub generation: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntry {
    pub name: Vec<u8>,
    pub ino: u64,
    pub ty: u8,
    /// Cookie to pass to continue after this entry.
    pub next: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirEntryRef<'a> {
    pub name: &'a [u8],
    pub ino: u64,
    pub ty: u8,
    pub next: u64,
}

/// A compressed extent (encryption root or 0, first block, length, generation),
/// and what it holds. What the key of one subvolume has opened is not an answer
/// for another one, which would have to prove the same blocks itself.
type Decompressed = ((u64, u64, u64, u64), Vec<u8>);

pub struct Volume<D: BlockDevice> {
    pub store: Box<Store<D>>,
    /// Reusable block for verified reads and copy-on-write output. `Volume`
    /// methods never re-enter while it is borrowed.
    /// One block of file-data scratch. `None` only while a shared reader
    /// has it out (`take_io`); `&mut` paths reach it through `io`.
    pub(crate) io_block: Held<Box<[u8; BLOCK]>>,
    /// Where the last `send` failed: snapshot and inode.
    pub(crate) send_failed_at: Option<(u64, u64)>,
    /// Caller-supplied clock (the `no_std` core has none).
    /// Caller-supplied clock; set through `set_now` (validated).
    pub(crate) now: (u64, u32),
    /// Open handles: ino -> (generation, count).
    open: BTreeMap<u64, (u64, u32)>,
    /// Reclamation errors deferred after a committed unlink/rename
    /// (retried by `reclaim` and at mount).
    /// Reclamation only on request (`MountOptions::reclaim_on_request`).
    pub(crate) reclaim_on_request: bool,
    pub deferred_reclaim_errors: u64,
    /// Marks of pending work (keys of the orphan tree, or of the subvolume
    /// item) that reclamation passed over in this mount, because something it needs is damaged. The
    /// file or subvolume stays as it is, with its space, until a repair.
    pub(crate) stuck: BTreeSet<Key>,
    /// Encrypted subvolumes whose deletion has gone on in this mount.
    dropping: BTreeSet<u64>,
    /// Repair has seen all that is in use, and has corrected the owners: a
    /// deletion takes along what the extent items name, whatever is there.
    pub(crate) owners_are_right: bool,
    /// During a repair: what trees that can be read use. Nothing of it goes with
    /// an encrypted subvolume, whatever its extent item says.
    pub(crate) known_use: RangeSet,
    /// Per subvolume: no inode has this number or a higher one, unless it was
    /// made after this was found out (`refuse_used_ino`).
    ino_floor: BTreeMap<u64, u64>,
    /// Durability mode (docs/API.md 4; D1: per-call by default).
    pub(crate) durability: Durability,
    /// A failed batch commit dropped calls that had already returned
    /// success: `sync` and `fsync` fail until the volume is mounted again,
    /// so the loss is never reported as durable.
    lost_batch: bool,
    /// The same of the running `receive`, which then ends with an error.
    pub(crate) receive_lost: bool,
    /// Mask applied to name hashes: 63 bits; test builds can narrow it to
    /// force collisions.
    hash_mask: u64,
    /// The selected subvolume is read-only (a read-only snapshot).
    pub(crate) sv_read_only: bool,
    /// The selected subvolume's `last_snapshot` generation.
    pub(crate) sv_last_snapshot: u64,
    /// It is a basic one (FORMAT 9): nothing in it is ever compressed.
    pub(crate) sv_basic: bool,
    /// See `MountOptions::inline_data`.
    inline: bool,
    /// See `MountOptions::compress`.
    compress: bool,
    /// See `MountOptions::random`.
    random: Option<RandomSource>,
    /// See `set_tell_lost`.
    pub(super) tell_lost: Option<fn(&str)>,
    /// Owner of newly created inodes (`set_creator`).
    creator: (u32, u32),
    /// See `set_client_keeps_times`.
    client_keeps_times: bool,
    /// See `with_strip`.
    pub(crate) strip: Strip,
    /// The running call is part of a larger one (`grouped`).
    grouped: bool,
    /// Last decompressed extent (by first stored block); dropped whenever
    /// a transaction starts, since freed blocks may be reused.
    pub(crate) zcache: Held<Decompressed>,
    /// Access-time update policy.
    atime: AtimeMode,
    /// Suppress implicit directory `atime` updates.
    no_dir_atime: bool,
    /// Per-transaction item budget for internal reclamation steps.
    pub(crate) reclaim_items_per_txn: usize,
    /// True while inside `read_in` (must never write).
    in_read_in: bool,
    /// In-memory subvolume pin counts held by live [`crate::engine::send::SendCursor`]
    /// instances: `(subvol_id, pin_count)`. Pinned subvolumes cannot be deleted
    /// until [`Self::send_end`] releases the pin (or the volume is unmounted).
    send_pins: Vec<(u64, u32)>,
    /// Inode lookups made by `touch_atime` (test builds only).
    #[cfg(test)]
    pub(crate) atime_lookups: u64,
}

/// The place of a compressed chunk, which must be in one piece. `None`: free
/// space has no such run, and the chunk is stored uncompressed.
fn contig(r: Result<u64>) -> Result<Option<u64>> {
    match r {
        Err(NxfsError::NoSpace) => Ok(None),
        r => r.map(Some),
    }
}

impl<D: BlockDevice> Volume<D> {}

/// Test helper result (see `Volume::extent_maps`).
#[cfg(test)]
#[derive(Default)]
pub(crate) struct ExtentMaps {
    pub data_extents: BTreeMap<u64, (u64, BackRef)>,
    pub data_refcounts: BTreeMap<u64, u64>,
}

/// A data extent in the windowed data pass, with the mapping items found.
#[derive(Clone, Copy, Debug)]
struct DataExt {
    start: u64,
    len: u64,
    flags: u32,
    generation: u64,
    backref: BackRef,
    refcount: u64,
    items: u64,
}

/// One name of an inode: parent, name, index.
type NameRef = (u64, Vec<u8>, u64);

/// The name of an entry or an attribute, for a message. For one in an encrypted
/// subvolume its number `n` stands there: the index of the entry, or the key of
/// the attribute (`names_are_public`).
fn shown(name: &[u8], n: u64, encrypted: bool) -> alloc::string::String {
    if encrypted {
        format!("#{n}")
    } else {
        format!("{name:?}")
    }
}

/// Hash entries, and refs of an inode, that are there twice: the numbers of
/// items can agree although one is missing.
#[inline(never)]
fn find_duplicates(
    hash_items: &[(u64, u64, HashEntry)],
    refs: &BTreeMap<u64, Vec<NameRef>>,
    encrypted: bool,
    r: &mut Report,
) {
    let mut seen: BTreeSet<(u64, u64)> = BTreeSet::new();
    for (dir, _, e) in hash_items {
        if !seen.insert((*dir, e.index)) {
            r.bad(format!(
                "dir {dir}: duplicate hash entry {}",
                shown(&e.name, e.index, encrypted)
            ));
        }
    }
    for (ino, list) in refs {
        seen.clear();
        for (parent, name, idx) in list {
            if !seen.insert((*parent, *idx)) {
                r.bad(format!(
                    "inode ref {ino} <- {parent}/{} is there twice",
                    shown(name, *idx, encrypted)
                ));
            }
        }
    }
}

/// Findings for one data extent once all its mapping items are counted.
fn data_verdict(
    r: &mut Report,
    e: &DataExt,
    locked_enc: &BTreeSet<u64>,
    unlocked_enc: &BTreeSet<u64>,
) {
    let (start, len) = (e.start, e.len);
    let sv = e.backref.data_subvol();
    let is_locked = sv.is_some_and(|s| locked_enc.contains(&s));
    let encrypted = matches!(e.backref, BackRef::Encrypted { .. });
    if let Some(sv) = sv
        && encrypted != (is_locked || unlocked_enc.contains(&sv))
    {
        r.bad(format!(
            "data extent {start}: {} back-reference for subvolume {sv}",
            if encrypted { "encrypted" } else { "plain" }
        ));
    }
    if !is_locked {
        let more = e.refcount > e.items && r.may_be_later(len);
        if more {
            // (Whether that is right, only the later version knows.)
        } else if e.items == 0 {
            r.leak(format!(
                "data extent ({start},{len}): allocated, unreferenced (leak)"
            ));
            return;
        } else if e.refcount != e.items {
            r.bad(format!(
                "data extent {start}: refcount {} but {} mapping items",
                e.refcount, e.items
            ));
        }
    } else if e.refcount == 0 {
        r.bad(format!(
            "data extent ({start},{len}): zero refcount on locked encrypted subvolume"
        ));
    }
    match e.backref {
        BackRef::Data { offset, .. } => {
            if offset % BLOCK as u64 != 0 {
                r.bad(format!(
                    "data extent {start}: backref offset {offset} not block aligned"
                ));
            }
        }
        BackRef::Meta { .. } => r.bad(format!("data extent {start}: metadata backref")),
        BackRef::Encrypted { .. } => {}
    }
}

/// Largest run allocated per write step (one checksum item set per run).
pub const MAX_WRITE_RUN: u64 = 1024;

/// Blocks a read or write moves to or from the device in one call. The
/// buffer is on the heap, which is small in NexOS (2 MiB): 128 KiB keeps it
/// well inside, and already makes one device call of 32.
pub const IO_RUN_BLOCKS: u64 = 32;
/// The same for reads that need no buffer of their own.
const IO_DIRECT_BLOCKS: u64 = 256;
/// `map_read` of a run this long announces the checksum leaves behind it.
const MAP_AHEAD_BLOCKS: u64 = 32;
/// A leaf holds the checksums of 2 to 4 MiB.
const MAP_AHEAD_LEAVES: usize = 8;

/// Whole blocks in a row that a write takes from the caller's memory instead
/// of through its buffer.
const MIN_DIRECT_BLOCKS: u64 = 4;

/// Common write-range context passed to out-of-line `write_inner` helpers.
struct WriteCtx<'a> {
    ino: u64,
    /// Of the file, before the write.
    old_size: u64,
    off: u64,
    end: u64,
    data: &'a [u8],
}

fn zero_block() -> Box<[u8; BLOCK]> {
    alloc::vec![0u8; BLOCK]
        .into_boxed_slice()
        .try_into()
        .expect("fixed block allocation length")
}

/// A buffer of the volume that can have file data. It is overwritten when the
/// volume is dropped.
pub(crate) struct Held<T>(Cell<Option<T>>, fn(&mut T));

impl<T> Held<T> {
    fn new(value: Option<T>, wipe: fn(&mut T)) -> Self {
        Self(Cell::new(value), wipe)
    }
}

impl<T> core::ops::Deref for Held<T> {
    type Target = Cell<Option<T>>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T> core::ops::DerefMut for Held<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl<T> Drop for Held<T> {
    fn drop(&mut self) {
        if let Some(value) = self.0.get_mut() {
            (self.1)(value);
        }
    }
}

fn wipe_block(b: &mut Box<[u8; BLOCK]>) {
    b.as_mut_slice().zeroize();
}

fn wipe_decompressed(d: &mut Decompressed) {
    d.1.zeroize();
}

/// The I/O block, through exclusive access (always present then).
#[inline]
pub(crate) fn io(cell: &mut Cell<Option<Box<[u8; BLOCK]>>>) -> &mut [u8; BLOCK] {
    cell.get_mut().get_or_insert_with(zero_block)
}

/// Reserve room in `buf` for a run of up to `want` blocks: the largest of
/// `want`, `want / 2`, ... 1 blocks the heap can supply (a fragmented heap
/// fails a large contiguous request first; smaller runs only mean more
/// device calls). `NoMem` only if one block cannot be had.
fn reserve_run(buf: &mut Vec<u8>, want: u64) -> Result<u64> {
    let mut blocks = want.max(1);
    loop {
        let bytes = blocks as usize * BLOCK;
        if buf.capacity() >= bytes {
            return Ok(blocks);
        }
        #[cfg(test)]
        let refused = blocks > RUN_RESERVE_LIMIT.with(|l| l.get());
        #[cfg(not(test))]
        let refused = false;
        if !refused && buf.try_reserve_exact(bytes - buf.len()).is_ok() {
            return Ok(blocks);
        }
        if blocks == 1 {
            return Err(no_mem());
        }
        blocks /= 2;
    }
}

#[cfg(test)]
std::thread_local! {
    /// Tests: refuse run reservations above this many blocks, as a
    /// fragmented heap would (`reserve_run`).
    pub(crate) static RUN_RESERVE_LIMIT: core::cell::Cell<u64> =
        const { core::cell::Cell::new(u64::MAX) };
}

/// Largest write that `write_at` does in one transaction (16 MiB of 4 KiB
/// blocks); larger writes are split (G7b).
pub const WRITE_TXN_BLOCKS: u64 = 4096;

/// The file block at which the extent item with key `k` starts. Only a damaged
/// one starts inside a block.
fn extent_block(k: &Key) -> Result<u64> {
    if !k.offset.is_multiple_of(BLOCK as u64) {
        return Err(NxfsError::Corrupted);
    }
    Ok(k.offset / BLOCK as u64)
}

/// The mappings in an item of a subvolume leaf: each holds one reference to a
/// data extent.
pub(crate) fn leaf_data_refs(k: &Key, v: &[u8]) -> Result<Vec<Mapping>> {
    match k.ty {
        T_EXTENT_DATA => Ok(FileExtent::decode(v)?.mapping().into_iter().collect()),
        T_XATTR => {
            let mut out = Vec::new();
            for e in decode_xattrs(v)?.1 {
                out.extend(e.value.mappings());
            }
            Ok(out)
        }
        _ => Ok(Vec::new()),
    }
}
