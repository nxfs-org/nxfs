// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Makes the reference volumes of this version. Together they hold everything that
//! the registry has numbers for (see `everything_registered_is_in_a_volume`).

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use super::super::crypt::{
    Argon2Params, CRYPT_FLAG_LZ4, KEY_LEN, KdfParams, NONCE_LEN, NewSlot, SALT_LEN, SlotKey,
    SlotType,
};
use super::super::crypt_store_tests::{keyfile_spec, recovery_spec, test_master};
use super::super::format::*;
use super::super::fs::*;
use super::super::pool::{Pool, PoolOptions, PoolShape};
use super::super::repair_lost_tests::{extent_leaves, hurt, scattered};
use super::super::send::{ReceiveOptions, SendOptions};
use crate::error::NxfsError;
use crate::storage::{BlockDevice, MemoryDisk};

/// The group size of real volumes.
const GROUP: u32 = 1 << 15;
const BLOCKS: usize = 40_000;
const T0: (u64, u32) = (1_800_000_000, 123_456_789);

pub(super) struct Made {
    pub name: &'static str,
    pub devs: Vec<MemoryDisk>,
    /// A change that the volume can still receive.
    pub stream: Option<Vec<u8>>,
}

fn uuid(n: u8) -> [u8; 16] {
    core::array::from_fn(|i| (i as u8).wrapping_mul(29) ^ n.wrapping_mul(83) ^ 0x5a)
}

/// Bytes that no packer makes smaller.
fn noise(seed: u64, len: usize) -> Vec<u8> {
    let word = |i: usize| siphash24(b"reference volume", &(seed << 32 | i as u64).to_le_bytes());
    let all = (0..len.div_ceil(8)).flat_map(|i| word(i).to_le_bytes());
    all.take(len).collect()
}

/// Lines with numbers.
fn text(seed: u64, len: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for i in 0.. {
        if out.len() >= len {
            break;
        }
        out.extend(format!("line {i} of text {seed}\n").bytes());
    }
    out.truncate(len);
    out
}

fn put<D: BlockDevice>(v: &mut Volume<D>, dir: InodeRef, name: &str, data: &[u8]) -> InodeRef {
    let f = v.create(dir, name.as_bytes(), 0o640).unwrap();
    write(v, f, 0, data);
    f
}

fn write<D: BlockDevice>(v: &mut Volume<D>, f: InodeRef, at: u64, data: &[u8]) {
    let mut done = 0;
    while done < data.len() {
        done += v.write_at(f, at + done as u64, &data[done..]).unwrap();
    }
}

/// Every kind of file, in the selected subvolume.
fn fill<D: BlockDevice>(v: &mut Volume<D>, seed: u64, compress: bool, clone: bool) {
    const B: u64 = BLOCK as u64;
    let top = v.root().unwrap();
    v.set_now((T0.0 + seed, T0.1)).unwrap();
    v.set_creator(1000, 100);

    let docs = v.mkdir(top, b"docs", 0o755).unwrap();
    for i in 0..30 {
        put(
            v,
            docs,
            &format!("small {i}"),
            &text(seed + i, i as usize * 61),
        );
    }
    put(v, docs, "a block", &noise(seed + 1, BLOCK));
    let part = put(v, docs, "not a block", &noise(seed + 2, 3 * BLOCK + 700));
    if compress {
        let f = v.create(docs, b"text", 0o644).unwrap();
        v.set_compression(f, true).unwrap();
        write(v, f, 0, &text(seed, 180_000));
        write(v, f, 70_000, &noise(seed + 3, 9_000));
    } else {
        put(v, docs, "text", &text(seed, 60_000));
    }

    let space = v.mkdir(top, b"space", 0o700).unwrap();
    let f = put(v, space, "holes", &text(1, 5000));
    write(v, f, 1 << 20, b"behind a hole");
    write(v, f, (1 << 41) + 77, b"far behind a hole");
    let f = v.create(space, b"unwritten", 0o600).unwrap();
    v.fallocate(f, 0, 0, 16 * B).unwrap();
    write(v, f, 3 * B + 5, &noise(seed + 4, 6000));
    v.fallocate(f, FALLOC_KEEP_SIZE, 16 * B, 8 * B).unwrap();
    let f = put(v, space, "punched", &text(2, 20 * BLOCK));
    let punch = FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE;
    v.fallocate(f, punch, 5 * B - 100, 4 * B).unwrap();
    v.fallocate(f, FALLOC_ZERO_RANGE, 12 * B, 2 * B).unwrap();
    // Many short pieces: the tree gets another level.
    let f = v.create(space, b"scattered", 0o600).unwrap();
    for i in 0..150 {
        write(v, f, 2 * i * B, &[i as u8 + 1; 100]);
    }
    if clone {
        let f = v.create(space, b"clone", 0o600).unwrap();
        v.clone_range(part, 0, f, 0, 3 * B).unwrap();
        write(v, f, B, b"no longer the same");
    }

    let names = v.mkdir(top, b"names", 0o755).unwrap();
    let f = put(v, names, "linked", b"one file with many names");
    for i in 0..40 {
        v.link(f, names, format!("{i:0>200}").as_bytes()).unwrap();
    }
    v.link(f, docs, b"linked").unwrap();
    put(v, names, &"n".repeat(255), b"the longest name");
    let f = v.create(names, b"\xff\xfe\n\\ \"", 0o644).unwrap();
    write(v, f, 0, b"not UTF-8");
    v.symlink(names, b"short", b"../docs/text").unwrap();
    v.symlink(names, b"long", "d/".repeat(900).as_bytes())
        .unwrap();
    v.symlink(names, b"longest", &[b'x'; 4095]).unwrap();
    v.mknod(names, b"fifo", S_IFIFO | 0o600, 0).unwrap();
    v.mknod(names, b"socket", S_IFSOCK | 0o600, 0).unwrap();
    let large = u64::from(u32::MAX);
    let r = v.mknod(names, b"char", S_IFCHR | 0o600, large + 1);
    assert_eq!(r.err(), Some(NxfsError::Invalid));
    v.mknod(names, b"char", S_IFCHR | 0o600, large).unwrap();
    v.mknod(names, b"block", S_IFBLK | 0o600, 0x801).unwrap();
    let mut dir = names;
    for i in 0..12 {
        dir = v.mkdir(dir, format!("deep {i}").as_bytes(), 0o755).unwrap();
    }
    put(v, dir, "at the bottom", b"found");
    // Moved to another folder, and over another file.
    put(v, docs, "moved", b"I was in docs");
    v.rename(docs, b"moved", names, b"moved", 0).unwrap();
    put(v, docs, "winner", b"new");
    put(v, docs, "loser", b"old");
    v.rename(docs, b"winner", docs, b"loser", 0).unwrap();

    let attrs = v.mkdir(top, b"attributes", 0o1777).unwrap();
    v.set_xattr(attrs, b"user.of a folder", b"yes", 0).unwrap();
    let f = put(v, attrs, "xattrs", b"");
    for i in 0..30 {
        let name = format!("user.number {i}");
        v.set_xattr(f, name.as_bytes(), &text(i, 100), 0).unwrap();
    }
    v.set_xattr(f, b"user.empty", b"", 0).unwrap();
    v.set_xattr(f, b"user.large", &text(3, 1025), 0).unwrap();
    v.set_xattr(f, b"trusted.largest", &noise(5, 65_536), 0)
        .unwrap();
    let f = put(v, attrs, "old and new", b"times");
    let late = (u32::MAX as u64 + 9, 999_999_999);
    v.setattr(
        f,
        Some(0o7777),
        Some(u32::MAX - 1),
        Some(0),
        Some((1, 1)),
        Some(late),
    )
    .unwrap();

    let many = v.mkdir(top, b"many", 0o755).unwrap();
    for i in 0..200 {
        put(v, many, &format!("file number {i}"), b"");
    }
    for i in (0..200).step_by(3) {
        v.unlink(many, format!("file number {i}").as_bytes())
            .unwrap();
    }
}

fn new_single(n: u8, options: u64) -> Volume<MemoryDisk> {
    let dev = MemoryDisk::new(BLOCKS);
    let mut v = Volume::format_features(dev, uuid(n), uuid(n + 100), T0, GROUP, options).unwrap();
    // As the programs do it.
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 256,
    })
    .unwrap();
    v
}

/// Subvolumes and snapshots, and work that a power cut has left.
fn plain() -> Made {
    let mut v = new_single(1, WITH_INLINE | WITH_BASIC);
    v.set_volume_name("Größe 1").unwrap();
    fill(&mut v, 10, false, true);
    let home = v.snapshot(b"home", false).unwrap();
    v.clear_basic(home).unwrap();
    v.select_subvol(home).unwrap();
    let top = v.root().unwrap();
    let dir = v.mkdir(top, b"second", 0o755).unwrap();
    // The same again one folder deeper would need a top: files of its own are enough.
    let f = v.create(dir, b"compressed", 0o644).unwrap();
    v.set_compression(f, true).unwrap();
    write(&mut v, f, 0, &text(8, 300_000));
    v.snapshot(b"monday", true).unwrap();
    let docs = v.lookup(top, b"docs").unwrap();
    let f = v.lookup(docs, b"text").unwrap();
    write(&mut v, f, 30_000, b"changed after monday");
    v.unlink(docs, b"small 7").unwrap();
    v.snapshot(b"tuesday", true).unwrap();
    v.truncate(f, 20_000).unwrap();
    let old = v.snapshot(b"to be deleted", false).unwrap();
    v.set_default_subvol(home).unwrap();
    v.new_public_uuid().unwrap();
    v.sync().unwrap();
    // A deleted file that is still open, a large file that is being cut off, and a
    // subvolume that is being deleted. Then the power goes.
    v.set_reclaim_on_request(true);
    let f = v.lookup(docs, b"a block").unwrap();
    v.open(f).unwrap();
    v.unlink(docs, b"a block").unwrap();
    let space = v.lookup(top, b"space").unwrap();
    let f = v.lookup(space, b"scattered").unwrap();
    v.truncate(f, 1).unwrap();
    v.delete_subvol(old).unwrap();
    v.sync().unwrap();
    Made {
        name: "plain",
        devs: vec![v.into_dev()],
        stream: None,
    }
}

/// Made larger two times: inside its last group, and then by more groups. There are files
/// from before and after.
fn grown() -> Made {
    let mut v = new_single(11, WITH_INLINE);
    let small = v.total_blocks();
    fill(&mut v, 60, false, false);
    v.grow(small + 50).unwrap();
    let top = v.root().unwrap();
    let dir = v.mkdir(top, b"after", 0o755).unwrap();
    put(&mut v, dir, "first", &noise(61, 700_000));
    v.grow(small + 2100).unwrap();
    put(&mut v, dir, "second", &noise(62, 700_000));
    Made {
        name: "grown",
        devs: vec![v.unmount().unwrap()],
        stream: None,
    }
}

pub(super) const PASSPHRASE: &[u8] = b"reference volume";
pub(super) const ARGON: Argon2Params = Argon2Params {
    m_cost_kib: 64,
    t_cost: 2,
    lanes: 1,
    salt: [0x33; SALT_LEN],
};

/// All reference volumes have this passphrase, and Argon2id with little memory.
pub(super) fn passphrase_key(params: &Argon2Params) -> SlotKey {
    use argon2::{Algorithm, Argon2, Params, Version};
    let p = Params::new(
        params.m_cost_kib,
        params.t_cost,
        params.lanes,
        Some(KEY_LEN),
    )
    .unwrap();
    let mut key = [0; KEY_LEN];
    Argon2::new(Algorithm::Argon2id, Version::V0x13, p)
        .hash_password_into(PASSPHRASE, &params.salt, &mut key)
        .unwrap();
    SlotKey::from_bytes(SlotType::Passphrase, &key).unwrap()
}

/// The key file of all encrypted subvolumes is 64 bytes of this, and the recovery
/// key 32 bytes of the next number.
pub(super) const KEY: u8 = 9;

fn vault<D: BlockDevice>(v: &mut Volume<D>, name: &str, flags: u32) -> u64 {
    let slots = [
        keyfile_spec(KEY).0,
        recovery_spec(KEY + 1).0,
        NewSlot {
            slot_key: passphrase_key(&ARGON),
            kdf: KdfParams::Argon2id(ARGON),
            nonce: [0x44; NONCE_LEN],
        },
    ];
    let master = test_master(name.len() as u8);
    let id = v.crypt_create_with(name.as_bytes(), &master, &slots, flags, (1000, 100));
    let id = id.unwrap();
    v.crypt_unlock(id, &keyfile_spec(KEY).1).unwrap();
    v.select_subvol(id).unwrap();
    fill(v, id, flags & CRYPT_FLAG_LZ4 != 0, false);
    v.select_subvol(FIRST_SUBVOL).unwrap();
    id
}

fn encrypted() -> Made {
    let mut v = new_single(2, WITH_INLINE);
    let top = v.root().unwrap();
    put(&mut v, top, "open", &text(1, 9000));
    vault(&mut v, "vault", 0);
    vault(&mut v, "packed vault", CRYPT_FLAG_LZ4);
    let old = vault(&mut v, "old vault", 0);
    v.sync().unwrap();
    // Its deletion has begun, and goes on without the key.
    v.set_reclaim_on_request(true);
    v.delete_subvol(old).unwrap();
    v.reclaim(20).unwrap();
    Made {
        name: "encrypted",
        devs: vec![v.unmount().unwrap()],
        stream: None,
    }
}

/// Subvolumes from a backup, and one that has not arrived completely.
fn received() -> Made {
    let mut from = new_single(3, WITH_INLINE);
    fill(&mut from, 20, true, true);
    let one = from.snapshot(b"backup 1", true).unwrap();
    let top = from.root().unwrap();
    let docs = from.lookup(top, b"docs").unwrap();
    put(&mut from, docs, "new", &text(5, 30_000));
    from.unlink(docs, b"small 9").unwrap();
    from.rename(docs, b"text", top, b"text", 0).unwrap();
    let two = from.snapshot(b"backup 2", true).unwrap();
    put(&mut from, docs, "newer", b"and");
    let three = from.snapshot(b"backup 3", true).unwrap();
    let mut send = |to, parent| {
        let mut out = Vec::new();
        let opts = SendOptions::new().with_lz4(true);
        from.send(to, parent, &opts, &mut out).unwrap();
        out
    };
    let mut v = new_single(4, WITH_INLINE);
    let opts = ReceiveOptions::new();
    let full = send(one, None);
    let basic = opts
        .clone()
        .with_basic(true)
        .with_name(b"for a small reader".to_vec());
    v.receive(&mut &full[..], &opts).unwrap();
    v.receive(&mut &full[..], &basic).unwrap();
    let change = send(two, Some(one));
    v.receive(&mut &change[..], &opts).unwrap();
    let last = send(three, Some(two));
    assert!(v.receive(&mut &last[..last.len() - 60], &opts).is_err());
    Made {
        name: "received",
        devs: vec![v.into_dev()],
        stream: Some(last),
    }
}

const SALVAGE: RepairOptions = RepairOptions {
    raise_refcounts: false,
    trust_data: false,
    salvage: true,
    drop_tree: None,
};

fn damaged(n: u8) -> Volume<MemoryDisk> {
    let mut v = new_single(n, WITH_INLINE);
    fill(&mut v, 30, true, true);
    let f = scattered(&mut v, "database", 300);
    v.sync().unwrap();
    let hit = extent_leaves(&mut v, FIRST_SUBVOL, f.ino)[1].0;
    hurt(v, &[hit])
}

/// Some data of a file is lost, and repair has marked where.
fn lost() -> Made {
    let mut v = damaged(5);
    let log = v.repair(SALVAGE).unwrap();
    assert!(!log.lost.is_empty() && log.refused.is_empty(), "{log:?}");
    Made {
        name: "lost",
        devs: vec![v.unmount().unwrap()],
        stream: None,
    }
}

/// The same damage, and a salvage that was cut off after a part of the files.
fn salvage() -> Made {
    let mut v = damaged(6);
    Volume::<MemoryDisk>::test_set_salvage_batch_items(400);
    Volume::<MemoryDisk>::test_stop_salvage_after_batch(true);
    assert!(v.repair(SALVAGE).is_err());
    Volume::<MemoryDisk>::test_stop_salvage_after_batch(false);
    Volume::<MemoryDisk>::test_set_salvage_batch_items(0);
    Made {
        name: "salvage",
        devs: vec![v.into_dev()],
        stream: None,
    }
}

pub(super) type PoolVol = Volume<Pool<MemoryDisk>>;

fn new_pool(n: u8, profile: u8, members: usize) -> PoolVol {
    let shape = PoolShape::of(profile, GROUP).unwrap();
    let devs = vec![MemoryDisk::new(MEMBER); members];
    let sizes = vec![MEMBER as u64; members];
    assert!(shape.fits(&sizes));
    let v = Volume::format_pool(devs, &shape, uuid(n), uuid(n + 100), T0, WITH_INLINE);
    let mut v = v.unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 256,
    })
    .unwrap();
    v
}

const MEMBER: usize = 110_000;

fn pool(name: &'static str, n: u8, profile: u8, members: usize) -> Made {
    let mut v = new_pool(n, profile, members);
    fill(&mut v, u64::from(n), true, true);
    v.snapshot(b"snapshot", true).unwrap();
    vault(&mut v, "vault", CRYPT_FLAG_LZ4);
    Made {
        name,
        devs: v.unmount().unwrap().into_devices(),
        stream: None,
    }
}

/// One member was away while the others were written: it is behind.
fn pool_behind() -> Made {
    let all = pool("", 11, PROFILE_MIRROR2, 3).devs;
    let old = all[1].clone();
    let some = vec![all[0].clone(), all[2].clone()];
    let opts = PoolOptions {
        degraded: true,
        ..PoolOptions::default()
    };
    let mut v = PoolVol::mount_pool_with(some, T0, &MountOptions::default(), &opts).unwrap();
    let top = v.root().unwrap();
    put(&mut v, top, "without one", &noise(7, 50_000));
    let some = v.unmount().unwrap().into_devices();
    // It is back, and nothing has been copied to it yet.
    let mut v = Volume::mount_pool([some, vec![old]].concat(), false, T0).unwrap();
    let top = v.root().unwrap();
    put(&mut v, top, "with all", &noise(8, 50_000));
    v.sync().unwrap();
    Made {
        name: "pool-mirror2-behind",
        devs: v.into_dev().into_devices(),
        stream: None,
    }
}

/// One member was replaced, and another one is being removed.
fn pool_moving() -> Made {
    let all = pool("", 12, PROFILE_MIRROR2, 4).devs;
    let mut v = Volume::mount_pool(all, false, T0).unwrap();
    let new = MemoryDisk::new(MEMBER);
    v.replace_member(1, new, uuid(200)).unwrap();
    while !v.rebuild(100_000).unwrap().done {}
    for _ in 0..200 {
        let left = v.remove_member(2, 40).unwrap();
        assert!(!left.done, "nothing is left to be moved");
        if v.store.dev.moves.iter().any(|m| m.cursor != m.chunk) {
            break;
        }
    }
    Made {
        name: "pool-mirror2-moving",
        devs: v.into_dev().into_devices(),
        stream: None,
    }
}

/// One after the other: together they would need much memory.
pub(super) fn all() -> impl Iterator<Item = Made> {
    let each: [fn() -> Made; 12] = [
        plain,
        grown,
        encrypted,
        received,
        lost,
        salvage,
        || pool("pool-single", 7, PROFILE_SINGLE, 2),
        || pool("pool-mirror3", 8, PROFILE_MIRROR3, 3),
        || pool("pool-raidz1", 10, PROFILE_RAIDZ1, 3),
        || pool("pool-raidz2", 9, PROFILE_RAIDZ2, 5),
        pool_behind,
        pool_moving,
    ];
    each.into_iter().map(|make| make())
}

/// What a reader of the files must know, for the list of each volume.
pub(super) fn about(m: &Made) -> String {
    format!(
        "# {} device(s). Key file of encrypted subvolumes: 64 bytes {KEY:#04x}; recovery key: 32\n\
         # bytes {:#04x}; passphrase: {:?}.\n",
        m.devs.len(),
        KEY + 1,
        core::str::from_utf8(PASSPHRASE).unwrap(),
    )
}
