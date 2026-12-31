// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use nxfs::NxfsError;
use nxfs::engine::fs::{Class, Cost, Durability, InodeRef, Volume};
use nxfs::storage::{BLOCK_SIZE, BlockDevice, MemoryDisk};

use super::{
    AllowOtherMode, AtimeMode, Committer, FuseStats, MountOption, Op, POOL_SPIN, Pool, PrivCache,
    SEC_CAP_XATTR, Shared, TimeOrNow, VfsMountFlags, build_mount_options, commit_tick,
    default_threads, mount_durability, or_unmounted, parse_mount_args, resolve_lookup, stamp,
    strip_privileges_then, time, write_after_privilege_strip, write_cached_after_privilege_strip,
};

#[test]
fn export_lookup_resolves_dot_and_dotdot() {
    let mut v = Volume::format(MemoryDisk::new(4096), [1; 16], [2; 16], (1, 0)).unwrap();
    let root = v.root().unwrap();
    let dir = v.mkdir(root, b"dir", 0o755).unwrap();
    let file = v.create(dir, b"file", 0o644).unwrap();

    assert_eq!(resolve_lookup(&v, 1, b".").unwrap(), root);
    assert_eq!(resolve_lookup(&v, 1, b"..").unwrap(), root);
    assert_eq!(resolve_lookup(&v, dir.ino, b".").unwrap(), dir);
    assert_eq!(resolve_lookup(&v, dir.ino, b"..").unwrap(), root);
    assert_eq!(resolve_lookup(&v, file.ino, b".").unwrap(), file);
    assert_eq!(resolve_lookup(&v, file.ino, b".."), Err(libc::ENOTDIR));
}

#[test]
fn fuse_times_round_trip_before_epoch_and_at_signed_limits() {
    // What the kernel sends as (-1 s, n) comes from fuser as the
    // distance of 1 s and n to 1970, and goes back the same way.
    for (before, expected) in [
        (Duration::new(1, 999_999_999), (-1i64 as u64, 999_999_999)),
        (Duration::new(1, 250_000_000), (-1i64 as u64, 250_000_000)),
        (Duration::new(5, 0), (-5i64 as u64, 0)),
    ] {
        let t = UNIX_EPOCH.checked_sub(before).unwrap();
        assert_eq!(stamp(TimeOrNow::SpecificTime(t)), expected);
        assert_eq!(time(expected), t);
    }
    let new_year_1960 = UNIX_EPOCH
        .checked_sub(Duration::from_secs(315_619_200))
        .unwrap();
    assert_eq!(
        stamp(TimeOrNow::SpecificTime(new_year_1960)),
        (-315_619_200i64 as u64, 0)
    );
    for encoded in [(i64::MIN as u64, 0), (i64::MAX as u64, 999_999_999)] {
        assert_eq!(stamp(TimeOrNow::SpecificTime(time(encoded))), encoded);
    }
}

#[test]
fn mount_options_match_privilege_and_keep_acl_coherent() {
    let unpriv = build_mount_options(
        false,
        false,
        AllowOtherMode::Auto,
        AtimeMode::Relatime,
        VfsMountFlags::default(),
    );
    assert!(unpriv.contains(&MountOption::DefaultPermissions));
    assert!(unpriv.contains(&MountOption::RW));
    assert!(unpriv.contains(&MountOption::Atime));
    assert!(unpriv.contains(&MountOption::NoDev));
    assert!(unpriv.contains(&MountOption::NoSuid));
    assert!(!unpriv.contains(&MountOption::Dev));
    assert!(!unpriv.contains(&MountOption::Suid));
    assert!(!unpriv.contains(&MountOption::NoExec));
    assert!(!unpriv.contains(&MountOption::AllowOther));
    assert!(!unpriv.contains(&MountOption::AllowRoot));

    let root = build_mount_options(
        false,
        true,
        AllowOtherMode::Auto,
        AtimeMode::Relatime,
        VfsMountFlags::default(),
    );
    assert!(root.contains(&MountOption::DefaultPermissions));
    assert!(root.contains(&MountOption::AllowOther));
    assert!(root.contains(&MountOption::RW));
    assert!(root.contains(&MountOption::Atime));
    assert!(root.contains(&MountOption::NoDev));
    assert!(root.contains(&MountOption::NoSuid));
    assert!(!root.contains(&MountOption::AllowRoot));
}

#[test]
fn mount_options_honor_explicit_overrides_ro_atime_and_vfs_flags() {
    let forced_unpriv = build_mount_options(
        true,
        false,
        AllowOtherMode::Always,
        AtimeMode::NoAtime,
        VfsMountFlags {
            suid: false,
            dev: false,
            no_exec: true,
            sync: true,
            dir_sync: true,
        },
    );
    assert!(forced_unpriv.contains(&MountOption::DefaultPermissions));
    assert!(forced_unpriv.contains(&MountOption::AllowOther));
    assert!(forced_unpriv.contains(&MountOption::RO));
    assert!(forced_unpriv.contains(&MountOption::NoAtime));
    assert!(forced_unpriv.contains(&MountOption::NoDev));
    assert!(forced_unpriv.contains(&MountOption::NoSuid));
    assert!(forced_unpriv.contains(&MountOption::NoExec));
    assert!(forced_unpriv.contains(&MountOption::Sync));
    assert!(forced_unpriv.contains(&MountOption::DirSync));
    assert!(!forced_unpriv.contains(&MountOption::AllowRoot));

    let forced_root_dev_suid = build_mount_options(
        false,
        true,
        AllowOtherMode::Never,
        AtimeMode::StrictAtime,
        VfsMountFlags {
            suid: true,
            dev: true,
            no_exec: false,
            sync: false,
            dir_sync: false,
        },
    );
    assert!(forced_root_dev_suid.contains(&MountOption::DefaultPermissions));
    assert!(!forced_root_dev_suid.contains(&MountOption::AllowOther));
    assert!(forced_root_dev_suid.contains(&MountOption::RW));
    assert!(forced_root_dev_suid.contains(&MountOption::Atime));
    assert!(forced_root_dev_suid.contains(&MountOption::Dev));
    assert!(forced_root_dev_suid.contains(&MountOption::Suid));
    assert!(!forced_root_dev_suid.contains(&MountOption::NoDev));
    assert!(!forced_root_dev_suid.contains(&MountOption::NoSuid));
    assert!(!forced_root_dev_suid.contains(&MountOption::NoExec));
    assert!(!forced_root_dev_suid.contains(&MountOption::Sync));
    assert!(!forced_root_dev_suid.contains(&MountOption::DirSync));
}

#[test]
fn parse_mount_args_validates_flags_atime_and_vfs_options() {
    let s = |vals: &[&str]| vals.iter().map(|v| (*v).to_string()).collect::<Vec<_>>();

    let def = parse_mount_args(&s(&["/mnt"]), "usage").unwrap();
    assert_eq!(def.mountpoint, "/mnt");
    assert!(!def.read_only);
    assert_eq!(def.allow_other, AllowOtherMode::Auto);
    assert_eq!(def.atime, AtimeMode::Relatime);
    assert!(!def.no_dir_atime);
    assert_eq!(def.vfs, VfsMountFlags::default());
    assert_eq!(def.commit_secs, None);
    assert_eq!(def.threads, default_threads());
    assert!((1..=4).contains(&def.threads));
    assert_eq!(def.negative_ttl, Duration::from_secs(1));
    assert_eq!(def.attr_ttl, Duration::from_secs(30));
    for (opt, secs) in [("attr_ttl=0", 0), ("attr_ttl=300", 300)] {
        let a = parse_mount_args(&s(&["/mnt", "-o", opt]), "usage").unwrap();
        assert_eq!(a.attr_ttl, Duration::from_secs(secs));
    }
    for bad in ["attr_ttl=301", "attr_ttl=x", "attr_ttl="] {
        let err = parse_mount_args(&s(&["/mnt", "-o", bad]), "usage").unwrap_err();
        assert!(err.contains("attr_ttl="), "{bad}: {err}");
    }
    // `--unlock` takes one subvolume with one key.
    assert!(def.unlock.is_none());
    let key = ["--unlock", "vault", "--key-file", "k"];
    let args = [&["/mnt", "--read-only"][..], &key, &["-o", "noatime"]].concat();
    let a = parse_mount_args(&s(&args), "usage").unwrap();
    assert!(a.unlock.is_some() && a.read_only && a.atime == AtimeMode::NoAtime);
    for (bad, want) in [
        (&["/mnt", "--unlock", "vault"][..], "needs a key option"),
        (&["/mnt", "--key-file", "k"], "needs --unlock"),
        (&["/mnt", "--unlock"], "requires a subvolume"),
        (&[&["/mnt"][..], &key, &key].concat(), "once"),
        (
            &[&["/mnt"][..], &key, &["--passphrase"]].concat(),
            "only one",
        ),
    ] {
        let err = parse_mount_args(&s(bad), "usage").unwrap_err();
        assert!(err.contains(want), "{bad:?}: {err}");
    }
    assert!(!def.writeback);
    let writeback = parse_mount_args(&s(&["/mnt", "-o", "writeback"]), "usage").unwrap();
    assert!(writeback.writeback);
    let nowriteback =
        parse_mount_args(&s(&["/mnt", "-o", "writeback,nowriteback"]), "usage").unwrap();
    assert!(!nowriteback.writeback);

    let ro_allow =
        parse_mount_args(&s(&["/mnt", "--allow-other", "--read-only"]), "usage").unwrap();
    assert!(ro_allow.read_only);
    assert_eq!(ro_allow.allow_other, AllowOtherMode::Always);

    let no_allow = parse_mount_args(&s(&["/mnt", "--no-allow-other"]), "usage").unwrap();
    assert!(!no_allow.read_only);
    assert_eq!(no_allow.allow_other, AllowOtherMode::Never);

    let strict_ro = parse_mount_args(&s(&["/mnt", "-o", "ro,strictatime"]), "usage").unwrap();
    assert!(strict_ro.read_only);
    assert_eq!(strict_ro.atime, AtimeMode::StrictAtime);
    assert!(!strict_ro.no_dir_atime);

    let noa = parse_mount_args(&s(&["/mnt", "-onoatime"]), "usage").unwrap();
    assert_eq!(noa.atime, AtimeMode::NoAtime);
    assert!(noa.no_dir_atime);

    let nodir = parse_mount_args(&s(&["/mnt", "-o", "relatime,nodiratime"]), "usage").unwrap();
    assert_eq!(nodir.atime, AtimeMode::Relatime);
    assert!(nodir.no_dir_atime);

    let nosuid = parse_mount_args(&s(&["/mnt", "-o", "nosuid"]), "usage").unwrap();
    assert!(!nosuid.vfs.suid);
    assert!(!nosuid.vfs.dev);

    let xfs_129_with_dev =
        parse_mount_args(&s(&["/mnt", "-o", "dev", "-o", "nosuid"]), "usage").unwrap();
    assert!(xfs_129_with_dev.vfs.dev);
    assert!(!xfs_129_with_dev.vfs.suid);

    let all_vfs =
        parse_mount_args(&s(&["/mnt", "-o", "suid,dev,noexec,sync,dirsync"]), "usage").unwrap();
    assert_eq!(
        all_vfs.vfs,
        VfsMountFlags {
            suid: true,
            dev: true,
            no_exec: true,
            sync: true,
            dir_sync: true,
        }
    );

    // Standard mount(8) last-wins semantics for opposite VFS flags.
    let toggled = parse_mount_args(
        &s(&["/mnt", "-o", "suid,nosuid,dev,nodev,noexec,exec,sync,async"]),
        "usage",
    )
    .unwrap();
    assert_eq!(toggled.vfs, VfsMountFlags::default());

    let negative = parse_mount_args(&s(&["/mnt", "-o", "negative_ttl=0"]), "usage").unwrap();
    assert_eq!(negative.negative_ttl, Duration::ZERO);
    for bad in ["negative_ttl=301", "negative_ttl=x"] {
        let err = parse_mount_args(&s(&["/mnt", "-o", bad]), "usage").unwrap_err();
        assert!(err.contains("negative_ttl="), "{bad}: {err}");
    }

    assert!(parse_mount_args(&s(&[]), "usage").is_err());
    assert!(parse_mount_args(&s(&["/mnt", "--bogus"]), "usage").is_err());
    assert!(parse_mount_args(&s(&["/mnt", "-o"]), "usage").is_err());
    assert!(parse_mount_args(&s(&["/mnt", "-o", ""]), "usage").is_err());
    assert!(parse_mount_args(&s(&["/mnt", "-o", "nosuid,"]), "usage").is_err());
    assert!(parse_mount_args(&s(&["/mnt", "-o", "bogusopt"]), "usage").is_err());
    assert!(parse_mount_args(&s(&["/mnt", "-o", "nosuid,bogusopt"]), "usage").is_err());
    assert!(parse_mount_args(&s(&["/mnt", "--allow-other", "--no-allow-other"]), "usage").is_err());
}

#[test]
fn threads_option_parsing() {
    let s = |v: &str| vec!["/mnt".to_string(), "-o".to_string(), v.to_string()];
    assert_eq!(
        parse_mount_args(&s("threads=1"), "usage").unwrap().threads,
        1
    );
    assert_eq!(
        parse_mount_args(&s("threads=16"), "usage").unwrap().threads,
        16
    );
    for bad in ["threads=0", "threads=17"] {
        let err = parse_mount_args(&s(bad), "usage").unwrap_err();
        assert!(err.contains("threads= must be 1..16"), "{bad}: {err}");
    }
}

#[test]
fn pool_runs_jobs_concurrently() {
    let pool = Pool::new(4);
    let barrier = Arc::new(Barrier::new(4));
    for _ in 0..4 {
        let barrier = Arc::clone(&barrier);
        pool.submit(Box::new(move || {
            barrier.wait();
        }));
    }
    pool.drain();
}

#[test]
fn pool_wakes_sleeping_workers() {
    // Workers that polled past POOL_SPIN are asleep on the condvar;
    // a later job must still wake one, every time.
    let pool = Pool::new(2);
    let (tx, rx) = std::sync::mpsc::channel();
    for i in 0..3 {
        // A busy machine can delay the workers well past POOL_SPIN.
        let deadline = Instant::now() + Duration::from_secs(10);
        while pool.inner.state.lock().unwrap().sleeping != 2 {
            assert!(
                Instant::now() < deadline,
                "round {i}: workers never fell asleep"
            );
            std::thread::sleep(POOL_SPIN);
        }
        let tx = tx.clone();
        pool.submit(Box::new(move || tx.send(i).unwrap()));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(i));
    }
    pool.drain();
    assert_eq!(pool.inner.queued.load(Ordering::SeqCst), 0);
}

#[test]
fn pool_survives_a_panicking_job() {
    let pool = Pool::new(1);
    let done = Arc::new(AtomicBool::new(false));
    pool.submit(Box::new(|| panic!("job panics")));
    let d = Arc::clone(&done);
    pool.submit(Box::new(move || d.store(true, Ordering::SeqCst)));
    pool.drain();
    assert!(
        done.load(Ordering::SeqCst),
        "worker kept running after a panic"
    );
}

#[test]
fn pool_drain_waits_for_queued_jobs() {
    let pool = Pool::new(1);
    let completed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    for _ in 0..4 {
        let completed = Arc::clone(&completed);
        pool.submit(Box::new(move || {
            std::thread::sleep(Duration::from_millis(5));
            completed.fetch_add(1, Ordering::Relaxed);
        }));
    }
    pool.drain();
    assert_eq!(completed.load(Ordering::Relaxed), 4);
}

#[test]
fn mount_args_commit_interval_and_durability() {
    let s = |vals: &[&str]| vals.iter().map(|v| (*v).to_string()).collect::<Vec<_>>();

    let def = parse_mount_args(&s(&["/mnt"]), "usage").unwrap();
    assert_eq!(
        mount_durability(&def),
        (
            Durability::Batched {
                max_dirty_nodes: 2048
            },
            Some(Duration::from_secs(5))
        )
    );

    let c30 = parse_mount_args(&s(&["/mnt", "-o", "commit=30"]), "usage").unwrap();
    assert_eq!(
        mount_durability(&c30),
        (
            Durability::Batched {
                max_dirty_nodes: 2048
            },
            Some(Duration::from_secs(30))
        )
    );

    let c1 = parse_mount_args(&s(&["/mnt", "-o", "commit=1"]), "usage").unwrap();
    assert_eq!(mount_durability(&c1).1, Some(Duration::from_secs(1)));

    let c300 = parse_mount_args(&s(&["/mnt", "-o", "commit=300"]), "usage").unwrap();
    assert_eq!(mount_durability(&c300).1, Some(Duration::from_secs(300)));

    let sync = parse_mount_args(&s(&["/mnt", "-o", "sync"]), "usage").unwrap();
    assert_eq!(mount_durability(&sync), (Durability::PerCall, None));

    let ro = parse_mount_args(&s(&["/mnt", "--read-only"]), "usage").unwrap();
    assert_eq!(mount_durability(&ro), (Durability::PerCall, None));

    for bad in ["commit=0", "commit=301", "commit=x"] {
        let err = parse_mount_args(&s(&["/mnt", "-o", bad]), "usage").unwrap_err();
        assert!(err.contains("commit="), "{bad}: {err}");
    }

    for args in [
        &["/mnt", "-o", "commit=5,sync"][..],
        &["/mnt", "-o", "sync,commit=5"][..],
        &["/mnt", "-o", "commit=5", "-o", "sync"][..],
        &["/mnt", "-o", "sync", "-o", "commit=5"][..],
    ] {
        let err = parse_mount_args(&s(args), "usage").unwrap_err();
        assert!(
            err.contains("commit= cannot be combined with sync"),
            "{args:?}: {err}"
        );
    }
}

fn batched_vol() -> Shared<MemoryDisk> {
    let v = Volume::format(MemoryDisk::new(4096), [1; 16], [2; 16], (1000, 0)).unwrap();
    let mut v = Volume::mount(v.into_dev(), false, (1000, 0)).unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 2048,
    })
    .unwrap();
    Arc::new(super::VolLock::new(Some(v)))
}

struct FailDisk {
    inner: MemoryDisk,
    fail_write: Arc<AtomicBool>,
    fail_flush: Arc<AtomicBool>,
}

impl BlockDevice for FailDisk {
    fn read_block(&self, block_id: u64, buf: &mut [u8; BLOCK_SIZE]) -> Result<(), i32> {
        self.inner.read_block(block_id, buf)
    }

    fn write_block(&mut self, block_id: u64, buf: &[u8; BLOCK_SIZE]) -> Result<(), i32> {
        if self.fail_write.load(Ordering::Relaxed) {
            return Err(libc::EIO);
        }
        self.inner.write_block(block_id, buf)
    }

    fn total_blocks(&self) -> u64 {
        self.inner.total_blocks()
    }

    fn flush(&mut self) -> Result<(), i32> {
        if self.fail_flush.load(Ordering::Relaxed) {
            return Err(libc::EIO);
        }
        self.inner.flush()
    }

    fn discard(&mut self, start_block: u64, count: u64) -> Result<(), i32> {
        self.inner.discard(start_block, count)
    }
}

fn privileged_file<D: BlockDevice>(v: &mut Volume<D>) -> InodeRef {
    let root = v.root().unwrap();
    let f = v.create(root, b"privileged", 0o644).unwrap();
    v.write_at(f, 0, b"old content").unwrap();
    v.setattr(f, Some(0o6755), None, None, None, None).unwrap();
    v.set_xattr(f, SEC_CAP_XATTR, b"capability", 0).unwrap();
    f
}

#[test]
fn failed_final_commit_is_recorded() {
    for fail in [false, true] {
        let fail_flush = Arc::new(AtomicBool::new(false));
        let disk = FailDisk {
            inner: MemoryDisk::new(4096),
            fail_write: Arc::new(AtomicBool::new(false)),
            fail_flush: Arc::clone(&fail_flush),
        };
        let mut v = Volume::format(disk, [3; 16], [4; 16], (1000, 0)).unwrap();
        v.set_durability(Durability::Batched {
            max_dirty_nodes: 2048,
        })
        .unwrap();
        let root = v.root().unwrap();
        v.create(root, b"a", 0o644).unwrap();
        fail_flush.store(fail, Ordering::Relaxed);
        let failed = AtomicBool::new(false);
        super::close_volume(v, &failed);
        assert_eq!(failed.load(Ordering::Relaxed), fail);
    }
}

/// A write takes the file's privileges with it, in one transaction: a
/// failed one leaves both as they were.
#[test]
fn a_failed_write_leaves_content_and_privileges() {
    let fail_write = Arc::new(AtomicBool::new(false));
    let disk = FailDisk {
        inner: MemoryDisk::new(4096),
        fail_write: Arc::clone(&fail_write),
        fail_flush: Arc::new(AtomicBool::new(false)),
    };
    let mut v = Volume::format(disk, [11; 16], [12; 16], (1000, 0)).unwrap();
    let f = privileged_file(&mut v);
    let privs = Mutex::new(PrivCache::default());
    for fail in [true, false] {
        fail_write.store(fail, Ordering::Relaxed);
        let res = write_after_privilege_strip(&mut v, &privs, f, 0, b"new", true, true);
        assert_eq!(res, if fail { Err(libc::EIO) } else { Ok(3) });
        fail_write.store(false, Ordering::Relaxed);
        let mut buf = [0u8; 32];
        let n = v.read_at(f, 0, &mut buf).unwrap();
        let want: &[u8] = if fail { b"old content" } else { b"new content" };
        assert_eq!(&buf[..n], want);
        assert_eq!(v.get_xattr(f, SEC_CAP_XATTR).is_ok(), fail);
        assert_eq!(v.getattr(f).unwrap().mode & 0o6000 != 0, fail);
        assert!(!privs.lock().unwrap().is_known_no_cap(f.ino));
        assert!(!privs.lock().unwrap().is_known_no_suid(f.ino));
    }
    // The next one finds that there is nothing left to take.
    write_after_privilege_strip(&mut v, &privs, f, 0, b"x", true, true).unwrap();
    assert!(privs.lock().unwrap().is_known_no_cap(f.ino));
    assert!(privs.lock().unwrap().is_known_no_suid(f.ino));
}

/// Calls that are refused, or change nothing, take no privileges; those
/// that change something do.
#[test]
fn only_a_change_strips_privileges() {
    use nxfs::engine::fs::{FALLOC_KEEP_SIZE, FALLOC_PUNCH_HOLE};
    let vol = |blocks| {
        let mut v = Volume::format(MemoryDisk::new(blocks), [1; 16], [2; 16], (1000, 0)).unwrap();
        let f = privileged_file(&mut v);
        (v, f)
    };
    let has = |v: &mut Volume<MemoryDisk>, f| {
        let cap = v.get_xattr(f, SEC_CAP_XATTR).is_ok();
        let set_id = v.getattr(f).unwrap().mode & 0o6000 != 0;
        assert_eq!(cap, set_id);
        cap
    };
    type Call = fn(&mut Volume<MemoryDisk>, InodeRef) -> nxfs::Result<u64>;
    let other = |v: &mut Volume<MemoryDisk>, size: usize| {
        let root = v.root().unwrap();
        let o = v.create(root, b"other", 0o644).unwrap();
        v.write_at(o, 0, &vec![5; size]).unwrap();
        o
    };
    let calls: [(&str, bool, Call); 9] = [
        ("copy of nothing", false, |v, f| {
            let root = v.root().unwrap();
            let empty = v.create(root, b"empty", 0o644).unwrap();
            v.clone_range(empty, 0, f, 0, 4096)
        }),
        ("overlapping copy", false, |v, f| {
            v.clone_range(f, 0, f, 1, 5)
        }),
        ("unknown fallocate", false, |v, f| {
            v.fallocate(f, 0x40, 0, 4096).map(|()| 0)
        }),
        ("too much fallocate", false, |v, f| {
            v.fallocate(f, 0, 0, 1 << 40).map(|()| 0)
        }),
        ("truncate too far", false, |v, f| {
            v.truncate(f, u64::MAX).map(|()| 0)
        }),
        ("fallocate", true, |v, f| {
            v.fallocate(f, 0, 0, 4096).map(|()| 0)
        }),
        ("punch", true, |v, f| {
            let mode = FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE;
            v.fallocate(f, mode, 0, 4096).map(|()| 0)
        }),
        ("truncate", true, |v, f| v.truncate(f, 3).map(|()| 0)),
        ("chown", true, |v, f| {
            v.setattr(f, None, Some(5), None, None, None).map(|_| 0)
        }),
    ];
    for (what, strips, call) in calls {
        let (mut v, f) = vol(4096);
        let privs = Mutex::new(PrivCache::default());
        let _ = strip_privileges_then(&mut v, &privs, f, true, true, |v| {
            call(v, f).map_err(|err| err.errno())
        });
        assert_eq!(has(&mut v, f), !strips, "{what}");
        assert!(v.check().ok(), "{what}");
    }
    for size in [100, 4096, 40_000] {
        let (mut v, f) = vol(4096);
        let o = other(&mut v, size);
        let privs = Mutex::new(PrivCache::default());
        let n = strip_privileges_then(&mut v, &privs, f, true, true, |v| {
            v.clone_range(o, 0, f, 0, 1 << 20)
                .map_err(|err| err.errno())
        });
        assert_eq!(n, Ok(size as u64));
        assert!(!has(&mut v, f), "copy of {size} bytes");
        assert!(v.check().ok());
    }
}

/// A volume on which no ordinary call works any more.
fn fill(v: &mut Volume<MemoryDisk>) {
    let root = v.root().unwrap();
    let f = v.create(root, b"filler", 0o644).unwrap();
    let mut at = 0;
    for size in [1 << 18, 4096] {
        while v.write_at(f, at, &vec![1; size]).is_ok() {
            at += size as u64;
        }
    }
    let mut n = 0;
    while v.create(root, format!("n{n}").as_bytes(), 0o644).is_ok() {
        n += 1;
    }
    // What is left would be enough for smaller changes.
    let any = Cost::NONE.guessed();
    while v
        .grouped(Class::Adding, any, |v| {
            v.create(root, format!("n{n}").as_bytes(), 0o644)
        })
        .is_ok()
    {
        n += 1;
    }
}

/// `setfacl -s u::rw-,g::---,o::---` on a file whose group class in the
/// mode is the mask of the old ACL: the ACL must not go without it.
/// The kernel looks only for an error when it writes its cache back. A short count was
/// taken for success: the rest was gone, and `fsync` said that all is well.
#[test]
fn a_write_from_the_cache_is_never_short() {
    let mut v = Volume::format(MemoryDisk::new(4096), [1; 16], [2; 16], (1, 0)).unwrap();
    let root = v.root().unwrap();
    let privs = Mutex::new(PrivCache::default());
    let big = v.create(root, b"big", 0o600).unwrap();
    let f = v.create(root, b"f", 0o600).unwrap();
    let mut off = 0;
    while let Ok(n) = v.write_at(big, off, &[1; BLOCK_SIZE]) {
        off += n as u64;
    }
    // Room for some of it.
    v.truncate(big, off - 24 * BLOCK_SIZE as u64).unwrap();
    v.sync().unwrap();
    let data = vec![7; 64 * BLOCK_SIZE];
    let n = write_after_privilege_strip(&mut v, &privs, f, 0, &data, true, true).unwrap();
    assert!(0 < n && n < data.len(), "the test needs this: {n}");
    v.truncate(f, 0).unwrap();
    v.sync().unwrap();
    let r = write_cached_after_privilege_strip(&mut v, &privs, f, 0, &data, true, true);
    assert_eq!(r, Err(libc::ENOSPC));
    v.truncate(f, 0).unwrap();
    v.truncate(big, 0).unwrap();
    v.sync().unwrap();
    let r = write_cached_after_privilege_strip(&mut v, &privs, f, 0, &data, true, true);
    assert_eq!(r, Ok(data.len()));
}

#[test]
fn an_acl_and_the_mode_change_together_on_a_full_volume() {
    let entries = |list: &[(u16, u16, u32)]| {
        let mut raw = 2u32.to_le_bytes().to_vec();
        for (tag, perm, id) in list {
            raw.extend_from_slice(&tag.to_le_bytes());
            raw.extend_from_slice(&perm.to_le_bytes());
            raw.extend_from_slice(&id.to_le_bytes());
        }
        raw
    };
    const NONE: u32 = u32::MAX;
    let with_mask = entries(&[
        (1, 6, NONE),
        (2, 7, 1000),
        (4, 0, NONE),
        (0x10, 7, NONE),
        (0x20, 0, NONE),
    ]);
    let plain = entries(&[(1, 6, NONE), (4, 0, NONE), (0x20, 0, NONE)]);
    for batched in [false, true] {
        let mut v = Volume::format(MemoryDisk::new(4096), [1; 16], [2; 16], (1, 0)).unwrap();
        if batched {
            let max_dirty_nodes = 2048;
            v.set_durability(Durability::Batched { max_dirty_nodes })
                .unwrap();
        }
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o600).unwrap();
        super::set_acl(&mut v, f, crate::acl::ACCESS, &with_mask, (0, 0, 0)).unwrap();
        assert_eq!(v.getattr(f).unwrap().mode & 0o777, 0o670);
        fill(&mut v);
        let more = v.create(root, b"more", 0o600);
        assert_eq!(more.err(), Some(NxfsError::NoSpace), "the test needs this");
        let res = super::set_acl(&mut v, f, crate::acl::ACCESS, &plain, (0, 0, 0));
        assert!(res.is_ok(), "less rights need no space: {res:?}");
        assert_eq!(v.getattr(f).unwrap().mode & 0o777, 0o600);
        let left = v.get_xattr(f, crate::acl::ACCESS);
        assert_eq!(left, Err(NxfsError::NoData));
        // An ACL to store does need space: nothing of it is done.
        let res = super::set_acl(&mut v, f, crate::acl::ACCESS, &with_mask, (0, 0, 0));
        assert_eq!(res.err(), Some(libc::ENOSPC));
        assert_eq!(v.getattr(f).unwrap().mode & 0o777, 0o600);
        assert!(v.get_xattr(f, crate::acl::ACCESS).is_err());
        v.sync().unwrap();
        assert!(v.check().ok());
    }
}

/// An entry with an inherited ACL is never on disk without it.
#[test]
fn an_entry_and_its_acls_are_one_commit() {
    let mut v = Volume::format(MemoryDisk::new(4096), [1; 16], [2; 16], (1, 0)).unwrap();
    let root = v.root().unwrap();
    let d = v.mkdir(root, b"d", 0o755).unwrap();
    let acl = sample_acl_bytes();
    super::set_acl(&mut v, d, crate::acl::DEFAULT, &acl, (0, 0, 0)).unwrap();
    for is_dir in [false, true] {
        let na = super::new_entry_acls(&mut v, d, 0o777, 0, is_dir).unwrap();
        assert!(na.access.is_some() && na.default.is_some() == is_dir);
        let before = v.statfs().2;
        let r = na
            .create(&mut v, |v| {
                if is_dir {
                    v.mkdir(d, b"sub", na.mode)
                } else {
                    v.create(d, b"file", na.mode)
                }
            })
            .unwrap();
        assert_eq!(v.statfs().2, before + 1);
        assert!(v.get_xattr(r, crate::acl::ACCESS).is_ok());
        assert_eq!(v.get_xattr(r, crate::acl::DEFAULT).is_ok(), is_dir);
        // A second one of that name: nothing is left of the attempt.
        let again = na.create(&mut v, |v| {
            let r = v.create(d, b"other", 0o600)?;
            v.set_xattr(r, b"user.x", b"1", 0)?;
            v.create(d, if is_dir { b"sub" } else { b"file" }, 0o600)
        });
        assert_eq!(again, Err(libc::EEXIST));
        assert_eq!(v.lookup(d, b"other"), Err(NxfsError::NotFound));
    }
    assert!(v.check().ok());
}

/// A deleted file that is not reclaimed yet cannot be reached by its
/// NFS-style handle; one that is still open can.
#[test]
fn a_deleted_file_has_no_handle() {
    let max_dirty_nodes = 1000;
    let mut v = Volume::format(MemoryDisk::new(4096), [1; 16], [2; 16], (1, 0)).unwrap();
    v.set_durability(Durability::Batched { max_dirty_nodes })
        .unwrap();
    let root = v.root().unwrap();
    for open in [false, true] {
        let f = v.create(root, b"f", 0o644).unwrap();
        let d = v.mkdir(root, b"d", 0o755).unwrap();
        v.set_xattr(d, b"user.x", b"1", 0).unwrap();
        if open {
            v.open(f).unwrap();
            v.open(d).unwrap();
        }
        assert_eq!(resolve_lookup(&v, d.ino, b".."), Ok(root));
        v.unlink(root, b"f").unwrap();
        v.rmdir(root, b"d").unwrap();
        for r in [f, d] {
            assert_eq!(v.getattr(r).unwrap().nlink, 0, "the test needs this");
            let want = if open { Ok(r) } else { Err(libc::ENOENT) };
            assert_eq!(resolve_lookup(&v, r.ino, b"."), want);
        }
        assert_eq!(resolve_lookup(&v, d.ino, b".."), Err(libc::ENOENT));
    }
}

#[test]
fn a_long_list_of_attributes_is_cut_off() {
    let vol = batched_vol();
    let ino = {
        let mut guard = vol.write().unwrap();
        let v = guard.as_mut().unwrap();
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        for i in 0..600 {
            let name = format!("user.{i:0200}");
            v.set_xattr(f, name.as_bytes(), b"", 0).unwrap();
        }
        assert_eq!(v.list_xattr(f).unwrap().len(), 600);
        f.ino
    };
    let len = test_nxfs(vol).listxattr_body(ino, false).unwrap().len();
    assert!((65_537..66_000).contains(&len), "{len}");
}

/// Attributes in namespaces that Linux does not know cannot be made, but
/// one that is there can be read, listed and removed. ACLs only if the
/// kernel checks who may change them.
#[test]
fn only_known_namespaces_take_new_attributes() {
    let vol = batched_vol();
    let ino = {
        let mut guard = vol.write().unwrap();
        let v = guard.as_mut().unwrap();
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        v.set_xattr(f, b"x.a", b"old", 0).unwrap();
        v.set_xattr(f, crate::acl::ACCESS, &sample_acl_bytes(), 0)
            .unwrap();
        f.ino
    };
    let mut fs = test_nxfs(vol);
    let set = |n: &str, acls| super::settable_xattr(n.as_ref(), acls);
    let remove = |n: &str, acls| super::reserved_xattr(n.as_ref(), acls);
    for acls in [true, false] {
        fs.posix_acl.store(acls, Ordering::Relaxed);
        for name in ["user.a", "trusted.a", "security.capability"] {
            assert_eq!((set(name, acls), remove(name, acls)), (Ok(()), Ok(())));
        }
        for name in ["x.a", "foo", "com.apple.x", "User.a"] {
            assert_eq!(set(name, acls), Err(libc::EOPNOTSUPP), "{name}");
            assert_eq!(remove(name, acls), Ok(()), "{name}");
        }
        assert_eq!(set("nex.sys.a", acls), Err(libc::EPERM));
        assert_eq!(remove("nex.sys.a", acls), Err(libc::EPERM));
        assert_eq!(set("system.a", acls), Err(libc::EOPNOTSUPP));
        assert_eq!(fs.getxattr_body(ino, b"x.a").unwrap(), b"old");
        let want = if acls { Ok(()) } else { Err(libc::EOPNOTSUPP) };
        for name in ["system.posix_acl_access", "system.posix_acl_default"] {
            assert_eq!((set(name, acls), remove(name, acls)), (want, want));
        }
        let got = fs.getxattr_body(ino, crate::acl::ACCESS);
        assert_eq!(got.map(|_| ()), want);
        let list = fs.listxattr_body(ino, false).unwrap();
        let names: Vec<_> = list.split(|&b| b == 0).collect();
        assert!(names.contains(&&b"x.a"[..]));
        assert_eq!(names.contains(&crate::acl::ACCESS), acls);
    }
}

/// Whoever has the volume when a commit fails: `close` hears of it,
/// also while the volume is busy.
#[test]
fn a_lost_batch_is_known_without_the_volume_lock() {
    for (writes, flushes) in [(true, false), (false, true)] {
        let fail_write = Arc::new(AtomicBool::new(false));
        let fail_flush = Arc::new(AtomicBool::new(false));
        let disk = FailDisk {
            inner: MemoryDisk::new(4096),
            fail_write: Arc::clone(&fail_write),
            fail_flush: Arc::clone(&fail_flush),
        };
        let mut v = Volume::format(disk, [1; 16], [2; 16], (1, 0)).unwrap();
        let max_dirty_nodes = 1000;
        v.set_durability(Durability::Batched { max_dirty_nodes })
            .unwrap();
        let root = v.root().unwrap();
        let gone = v.create(root, b"gone", 0o644).unwrap().ino;
        let a = v.create(root, b"a", 0o644).unwrap().ino;
        v.unlink(root, b"gone").unwrap();
        let vol: Shared<FailDisk> = Arc::new(super::VolLock::new(Some(v)));
        assert_eq!(commit_tick(&vol, &mut false), None);
        assert!(!vol.changes_lost());
        let made = vol.write().unwrap().as_mut().unwrap().create(root, b"b", 0);
        let b = made.unwrap().ino;
        fail_write.store(writes, Ordering::Relaxed);
        fail_flush.store(flushes, Ordering::Relaxed);
        assert!(commit_tick(&vol, &mut false).is_some());
        let busy = vol.write().unwrap();
        assert!(vol.changes_lost());
        drop(busy);
        // `b` is not a file that somebody deleted, but one that was
        // lost; `gone` was deleted before.
        let mut v = vol.write().unwrap();
        let v = v.as_mut().unwrap();
        assert_eq!(super::inode_of(v, b), Err(libc::EIO));
        assert!(super::inode_of(v, a).is_ok());
        assert_eq!(super::inode_of(v, gone), Err(libc::ENOENT));
    }
}

#[test]
fn failed_writes_are_found_by_inode() {
    let mut f = super::FailedWrites::default();
    assert!(!f.since(0, 7));
    f.add(7);
    assert!(f.since(0, 7) && !f.since(0, 8) && !f.since(1, 7));
    f.add(8);
    assert!(f.since(0, 7) && f.since(1, 8) && !f.since(1, 7));
    for _ in 0..200 {
        f.add(9);
    }
    // Too many to remember: 7 may be among them.
    assert!(f.since(0, 7) && !f.since(200, 7) && f.since(200, 9));
    // Every file is closed at the end, and nobody was told of these.
    assert!(f.lost_at_end());
    // What the programs know of is no loss at the end, nor by a signal.
    for ino in 7..10 {
        f.told(ino);
    }
    assert!(!f.lost_at_end());
    assert_eq!(f.signal(), 202);
    assert!(!f.lost_at_end());
    f.add(9);
    assert!(f.lost_at_end());
}

/// The kernel can write pages back, and fail, just before the signal.
#[test]
fn a_failed_write_that_nobody_knows_of_is_reported_at_the_end() {
    let mut f = super::FailedWrites::default();
    assert!(f.add(7), "a line in the log");
    assert!(!f.add(7) && !f.add(8), "not one for each write");
    f.told(8);
    f.signal();
    assert!(f.lost_at_end());
    // Who closes the file later was told, but by an ended mount.
    f.told(7);
    assert!(f.lost_at_end());
}

/// A mapping goes on writing when the file is closed; nobody hears of an error then.
#[test]
fn a_failed_write_after_the_close_is_reported_at_the_end() {
    // Closed without an error, then the mapping failed, then it went.
    let mut f = super::FailedWrites::default();
    f.flushed(1, 7);
    f.add(7);
    f.released(1, 7, || false);
    assert!(f.lost_at_end());
    // The `close` itself reported the error: no `flush` came.
    let mut f = super::FailedWrites::default();
    f.add(7);
    f.released(1, 7, || true);
    assert!(f.lost_at_end(), "another program still writes");
    f.released(2, 7, || false);
    assert!(!f.lost_at_end());
    // An `fsync` reported it: the `close` after it had no error.
    let mut f = super::FailedWrites::default();
    f.add(7);
    f.flushed(1, 7);
    f.released(1, 7, || false);
    assert!(!f.lost_at_end());
    // The number of a handle that is gone says nothing.
    f.add(7);
    f.released(1, 7, || false);
    assert!(!f.lost_at_end());
}

/// The kernel may not answer: a second signal ends the wait.
#[test]
fn writing_open_files_back_can_be_stopped() {
    let flags = [(1, (300, libc::O_RDWR)), (2, (301, libc::O_RDONLY))];
    let open = Mutex::new(std::collections::HashMap::from(flags));
    let (tx, rx) = std::sync::mpsc::channel::<super::Inval>();
    let long = Duration::from_secs(60);
    let start = Instant::now();
    assert!(!super::flush_open_files(&open, &tx, long, &|| true));
    assert!(!super::flush_open_files(
        &open,
        &tx,
        Duration::ZERO,
        &|| false
    ));
    assert!(start.elapsed() < Duration::from_secs(10));
    for ok in [true, false] {
        let jobs: Vec<_> = rx.try_iter().collect();
        assert!(jobs.iter().all(|j| j.ino == 300));
        drop(jobs);
        std::thread::scope(|s| {
            let all = s.spawn(|| super::flush_open_files(&open, &tx, long, &|| false));
            rx.recv().unwrap().then.unwrap()(ok);
            assert_eq!(all.join().unwrap(), ok);
        });
    }
}

#[test]
fn zero_length_write_does_not_strip_privileges() {
    let mut v = Volume::format(MemoryDisk::new(4096), [15; 16], [16; 16], (1000, 0)).unwrap();
    let f = privileged_file(&mut v);
    let privs = Mutex::new(PrivCache::default());
    assert_eq!(
        write_after_privilege_strip(&mut v, &privs, f, 0, b"", true, true),
        Ok(0)
    );
    assert_eq!(v.get_xattr(f, SEC_CAP_XATTR).unwrap(), b"capability");
    assert_ne!(v.getattr(f).unwrap().mode & 0o6000, 0);
}

#[test]
fn committer_commits_a_pending_batch_within_the_interval() {
    let vol = batched_vol();
    let g0 = {
        let mut guard = vol.write().unwrap();
        let v = guard.as_mut().unwrap();
        let root = v.root().unwrap();
        v.create(root, b"a", 0o644).unwrap();
        assert!(v.batch_pending());
        v.statfs().2
    };
    let c = Committer::start(Arc::clone(&vol), Duration::from_millis(50), None);
    let started = Instant::now();
    let mut committed = false;
    for _ in 0..500 {
        std::thread::sleep(Duration::from_millis(10));
        let guard = vol.write().unwrap();
        let v = guard.as_ref().unwrap();
        if !v.batch_pending() && v.statfs().2 > g0 {
            committed = true;
            break;
        }
    }
    c.stop();
    println!(
        "committer pending-batch commit observed after {:?}",
        started.elapsed()
    );
    assert!(committed, "committer did not commit");
}

#[test]
fn committer_stops_promptly_on_shutdown() {
    let vol = batched_vol();
    let c = Committer::start(vol, Duration::from_secs(60), None);
    std::thread::sleep(Duration::from_millis(10));
    let t0 = Instant::now();
    c.stop();
    println!("committer shutdown completed in {:?}", t0.elapsed());
    // The interval is 60 s: stopping must not wait for it. 30 s leaves
    // room for a loaded machine while still proving that.
    assert!(t0.elapsed() < Duration::from_secs(30));
}

#[test]
fn committer_exits_when_the_volume_is_gone() {
    let vol = batched_vol();
    let c = Committer::start(Arc::clone(&vol), Duration::from_millis(50), None);
    *vol.write().unwrap() = None;
    let started = Instant::now();
    let mut finished = false;
    for _ in 0..500 {
        if c.handle.as_ref().is_some_and(|h| h.is_finished()) {
            finished = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    println!(
        "committer observed missing volume after {:?}",
        started.elapsed()
    );
    assert!(finished, "committer did not exit");
    c.stop();
}

#[test]
fn committer_and_calls_interleave_without_losing_writes() {
    let vol = batched_vol();
    let c = Committer::start(Arc::clone(&vol), Duration::from_millis(10), None);
    for i in 0..500u32 {
        let mut guard = vol.write().unwrap();
        let v = guard.as_mut().unwrap();
        let root = v.root().unwrap();
        let name = format!("f{i:03}");
        let f = v.create(root, name.as_bytes(), 0o644).unwrap();
        v.write_at(f, 0, format!("payload-{i:03}").as_bytes())
            .unwrap();
    }
    c.stop();
    let mut v = vol.write().unwrap().take().unwrap();
    v.sync().unwrap();

    // Crash-remount (no unmount) and verify all 500 files and fsck.
    let mut v = Volume::mount(v.into_dev(), false, (2000, 0)).unwrap();
    let root = v.root().unwrap();
    for i in 0..500u32 {
        let name = format!("f{i:03}");
        let want = format!("payload-{i:03}");
        let f = v.lookup(root, name.as_bytes()).unwrap();
        let mut buf = vec![0u8; want.len() + 8];
        let n = v.read_at(f, 0, &mut buf).unwrap();
        assert_eq!(&buf[..n], want.as_bytes(), "mismatch on {name}");
    }
    let r = v.check();
    assert!(r.ok(), "fsck failed: {:#?}", r.problems);
}

#[test]
fn committer_logs_a_failed_commit_once() {
    // Case A: write + flush failure logs once; latch suppresses repeat messages.
    let fail_write = Arc::new(AtomicBool::new(false));
    let fail_flush = Arc::new(AtomicBool::new(false));
    let disk = FailDisk {
        inner: MemoryDisk::new(4096),
        fail_write: Arc::clone(&fail_write),
        fail_flush: Arc::clone(&fail_flush),
    };
    let v = Volume::format(disk, [1; 16], [2; 16], (1000, 0)).unwrap();
    let mut v = Volume::mount(v.into_dev(), false, (1000, 0)).unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 2048,
    })
    .unwrap();
    let vol: Shared<FailDisk> = Arc::new(super::VolLock::new(Some(v)));
    {
        let mut guard = vol.write().unwrap();
        let v = guard.as_mut().unwrap();
        let root = v.root().unwrap();
        v.create(root, b"a", 0o644).unwrap();
    }
    fail_write.store(true, Ordering::Relaxed);
    fail_flush.store(true, Ordering::Relaxed);
    let mut failed = false;
    let msg1 = commit_tick(&vol, &mut failed);
    assert!(
        msg1.as_deref()
            .is_some_and(|m| m.contains("background commit failed")),
        "expected failure log message, got {msg1:?}"
    );
    assert!(failed);
    {
        let mut guard = vol.write().unwrap();
        let v = guard.as_mut().unwrap();
        let root = v.root().unwrap();
        assert_eq!(v.create(root, b"b", 0o644), Err(NxfsError::Io));
    }
    assert_eq!(commit_tick(&vol, &mut failed), None);

    // Case B: flush-only failure sets needs_remount, refuses further writes, logs once.
    let fail_write = Arc::new(AtomicBool::new(false));
    let fail_flush = Arc::new(AtomicBool::new(false));
    let disk = FailDisk {
        inner: MemoryDisk::new(4096),
        fail_write,
        fail_flush: Arc::clone(&fail_flush),
    };
    let v = Volume::format(disk, [3; 16], [4; 16], (1000, 0)).unwrap();
    let mut v = Volume::mount(v.into_dev(), false, (1000, 0)).unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 2048,
    })
    .unwrap();
    let vol: Shared<FailDisk> = Arc::new(super::VolLock::new(Some(v)));
    {
        let mut guard = vol.write().unwrap();
        let v = guard.as_mut().unwrap();
        let root = v.root().unwrap();
        v.create(root, b"a", 0o644).unwrap();
    }
    fail_flush.store(true, Ordering::Relaxed);
    let mut failed = false;
    let msg1 = commit_tick(&vol, &mut failed);
    assert!(msg1.is_some());
    {
        let mut guard = vol.write().unwrap();
        let v = guard.as_mut().unwrap();
        assert!(v.needs_remount());
        let root = v.root().unwrap();
        assert_eq!(v.create(root, b"b", 0o644), Err(NxfsError::Io));
    }
    assert_eq!(commit_tick(&vol, &mut failed), None);
}

/// Damage that reclamation meets first (here a leaf of the root tree) does
/// not keep what programs write from being committed in time.
#[test]
fn committer_commits_though_reclamation_fails() {
    use nxfs::engine::format::{Key, ROOT_TREE};
    let vol = batched_vol();
    let change = |name: &[u8], damage: bool| {
        let mut guard = vol.write().unwrap();
        let v = guard.as_mut().unwrap();
        let root = v.root().unwrap();
        v.create(root, name, 0o644).unwrap();
        if damage {
            // Items that a later version may have, in leaves of their own.
            for i in 0..400 {
                let key = Key::new(10_000 + i, 200, 0);
                v.store.insert(ROOT_TREE, key, &[1; 100]).unwrap();
            }
            v.commit_batch().unwrap();
            v.set_cache_limit(0);
            let mut leaves = Vec::new();
            let mut add = |b, n: &nxfs::engine::node::Node| {
                leaves.extend(n.is_leaf().then_some(b));
                Ok(())
            };
            v.store.walk(ROOT_TREE, &mut add).unwrap();
            let middle = leaves[leaves.len() / 2];
            v.store.dev.write_block(middle, &[7; BLOCK_SIZE]).unwrap();
            v.create(root, b"more", 0o644).unwrap();
        }
        assert!(v.batch_pending());
    };
    let mut log = super::TickLog::default();
    change(b"a", true);
    let line = super::commit_tick_inner(&vol, &mut log, None, Some(16)).line;
    assert!(line.unwrap().contains("cannot free the space"));
    change(b"b", false);
    // Said once; and it was no failed commit.
    let line = super::commit_tick_inner(&vol, &mut log, None, Some(16)).line;
    assert_eq!(line, None);
    assert!(!log.commit);
    let mut guard = vol.write().unwrap();
    let v = guard.as_mut().unwrap();
    assert!(v.reclaim_pending().is_err(), "the test needs this");
    assert!(!v.batch_pending(), "the second change was not committed");
    assert!(!v.changes_lost());
}

#[test]
fn committer_tick_bounds_reclaim_work() {
    let v = Volume::format(MemoryDisk::new(16384), [5; 16], [6; 16], (1000, 0)).unwrap();
    let mut v = Volume::mount(v.into_dev(), false, (1000, 0)).unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 2048,
    })
    .unwrap();
    let vol: Shared<MemoryDisk> = Arc::new(super::VolLock::new(Some(v)));

    {
        let mut guard = vol.write().unwrap();
        let v = guard.as_mut().unwrap();
        let root = v.root().unwrap();
        for i in 0..3000u32 {
            let name = format!("f{i:04}");
            let f = v.create(root, name.as_bytes(), 0o644).unwrap();
            v.write_at(f, 0, &[0x33; 4096]).unwrap();
        }
        v.sync().unwrap();
        for i in 0..3000u32 {
            let name = format!("f{i:04}");
            v.unlink(root, name.as_bytes()).unwrap();
        }
    }

    let g0 = vol.write().unwrap().as_ref().unwrap().statfs().2;
    let mut failed = false;
    assert_eq!(commit_tick(&vol, &mut failed), None);

    {
        let mut guard = vol.write().unwrap();
        let v = guard.as_mut().unwrap();
        let delta = v.statfs().2 - g0;
        assert!(
            delta <= 1 + 16,
            "first tick did too much work: delta={delta}"
        );
        assert!(!v.batch_pending());
        assert!(
            v.reclaim_pending().unwrap(),
            "backlog should still be pending after one tick"
        );
    }

    let mut drained = false;
    for _ in 0..200 {
        assert_eq!(commit_tick(&vol, &mut failed), None);
        let mut guard = vol.write().unwrap();
        let v = guard.as_mut().unwrap();
        if !v.reclaim_pending().unwrap() {
            drained = true;
            break;
        }
    }
    assert!(drained, "backlog did not drain within 200 ticks");

    let v = vol.write().unwrap().take().unwrap();
    let dev = v.unmount().unwrap();
    let mut v = Volume::mount(dev, false, (3000, 0)).unwrap();
    assert!(!v.reclaim_pending().unwrap());
    let r = v.check();
    assert!(r.ok(), "fsck failed: {:#?}", r.problems);
}

/// 200 deleted files, none of them freed yet, in transactions of 4 items.
fn backlog() -> Shared<MemoryDisk> {
    let vol = batched_vol();
    let mut guard = vol.write().unwrap();
    let v = guard.as_mut().unwrap();
    v.set_reclaim_items_per_txn(4).unwrap();
    let root = v.root().unwrap();
    for i in 0..200 {
        let f = v.create(root, format!("f{i}").as_bytes(), 0o644).unwrap();
        v.write_at(f, 0, &[0x33; 4096]).unwrap();
    }
    v.sync().unwrap();
    for i in 0..200 {
        v.unlink(root, format!("f{i}").as_bytes()).unwrap();
    }
    v.commit_batch().unwrap();
    assert!(v.reclaim_pending().unwrap());
    drop(guard);
    vol
}

/// Before a snapshot what was deleted is freed in parts, but not for ever.
#[test]
fn a_snapshot_waits_for_the_freeing_but_not_for_ever() {
    let vol = backlog();
    let pending = || {
        let mut guard = vol.write().unwrap();
        guard.as_mut().unwrap().reclaim_pending().unwrap()
    };
    let unmounting = AtomicBool::new(true);
    let free = |most| super::free_in_parts(&vol, &unmounting, most);
    let g0 = vol.write().unwrap().as_ref().unwrap().statfs().2;
    free(Duration::from_secs(600));
    let g1 = vol.write().unwrap().as_ref().unwrap().statfs().2;
    assert_eq!(g1, g0, "an unmount does not wait");
    unmounting.store(false, Ordering::Release);
    free(Duration::ZERO);
    let g2 = vol.write().unwrap().as_ref().unwrap().statfs().2;
    assert!(g2 > g1 && pending(), "one part");
    // Neither what is deleted later counts, nor what is still open.
    let (now, open) = {
        let mut guard = vol.write().unwrap();
        let v = guard.as_mut().unwrap();
        let root = v.root().unwrap();
        let open = v.create(root, b"open", 0o644).unwrap();
        v.open(open).unwrap();
        v.unlink(root, b"open").unwrap();
        let now = v.next_file_number().unwrap();
        v.create(root, b"new", 0o644).unwrap();
        v.unlink(root, b"new").unwrap();
        assert!(v.reclaim_pending_before(now).unwrap(), "the backlog");
        (now, open)
    };
    free(Duration::from_secs(600));
    let mut guard = vol.write().unwrap();
    let v = guard.as_mut().unwrap();
    assert!(!v.reclaim_pending_before(now).unwrap());
    assert!(v.reclaim_pending().unwrap(), "the open file has a mark");
    // (The last release frees it, and here nobody deletes any more.)
    v.release(open).unwrap();
    v.reclaim(u64::MAX).unwrap();
    assert!(!v.reclaim_pending().unwrap());
}

/// Freeing a large backlog goes on between the ticks, in short parts, as long as no program
/// changes anything; and it does not commit for each part what a busy program changes.
#[test]
fn the_committer_goes_on_freeing_while_nobody_is_busy() {
    let vol = backlog();
    let g0 = vol.write().unwrap().as_ref().unwrap().statfs().2;
    let mut log = super::TickLog::default();
    let first = super::commit_tick_inner(&vol, &mut log, None, Some(16));
    assert!(first.done.more);
    let pending = || {
        let mut guard = vol.write().unwrap();
        guard.as_mut().unwrap().reclaim_pending().unwrap()
    };
    // Somebody is busy: nothing is done, nor committed.
    let make = |name: &[u8]| {
        let mut guard = vol.write().unwrap();
        let v = guard.as_mut().unwrap();
        let root = v.root().unwrap();
        v.create(root, name, 0o644).unwrap();
        v.statfs().2
    };
    let g1 = make(b"busy");
    assert!(g1 > g0);
    let end = super::commit_tick_inner(&vol, &mut log, None, None);
    assert!(end.alive && end.line.is_none() && !end.done.more);
    let mut guard = vol.write().unwrap();
    let v = guard.as_mut().unwrap();
    assert!(v.batch_pending() && v.statfs().2 == g1);
    v.commit_batch().unwrap();
    drop(guard);
    // Nobody is.
    let mut parts = 0;
    while super::commit_tick_inner(&vol, &mut log, None, None)
        .done
        .more
    {
        parts += 1;
        assert!(parts < 1000);
    }
    assert!(!pending());

    let vol = backlog();
    let c = Committer::start(Arc::clone(&vol), Duration::from_secs(2), None);
    let start = Instant::now();
    let mut pending = true;
    while pending && start.elapsed() < Duration::from_secs(60) {
        std::thread::sleep(Duration::from_millis(5));
        let mut guard = vol.write().unwrap();
        pending = guard.as_mut().unwrap().reclaim_pending().unwrap();
    }
    c.stop();
    assert!(!pending, "the committer stopped freeing");
    // (With 16 transactions in each tick it needs more than 20 s.)
    assert!(
        start.elapsed() < Duration::from_secs(20),
        "{:?}",
        start.elapsed()
    );
}

/// `chown(-1, -1)` takes the set-id bits only if the owner sends it: the kernel lets
/// everybody send it.
#[test]
fn an_empty_request_is_a_chown_only_from_the_owner() {
    use super::is_chown;
    assert!(is_chown(false, true, 1000, 1000));
    assert!(!is_chown(false, true, 1001, 1000));
    assert!(!is_chown(false, true, 0, 1000) && !is_chown(false, true, 0, 0));
    assert!(!is_chown(false, false, 1000, 1000));
    // (The kernel has checked these.)
    assert!(is_chown(true, false, 0, 1000) && is_chown(true, false, 1000, 1000));
}

#[test]
fn stats_record_and_report() {
    let s = FuseStats::new(true);
    for _ in 0..3 {
        s.record(
            Op::Lookup,
            Duration::from_micros(5),
            Duration::from_micros(50),
            0,
        );
    }
    s.record(
        Op::Write,
        Duration::from_micros(10),
        Duration::from_micros(200),
        4096,
    );
    let rep = s.report();
    let mut lines = rep.lines();
    let header = lines.next().expect("header line");
    assert!(header.contains("op") && header.contains("wait_ms") && header.contains("bytes"));
    let data: Vec<&str> = lines.collect();
    let lookup = data
        .iter()
        .find(|l| l.starts_with("lookup"))
        .expect("lookup line");
    let write = data
        .iter()
        .find(|l| l.starts_with("write"))
        .expect("write line");
    let lookup_cols: Vec<&str> = lookup.split_whitespace().collect();
    let write_cols: Vec<&str> = write.split_whitespace().collect();
    assert_eq!(lookup_cols[1], "3");
    assert_eq!(write_cols[1], "1");
    assert_eq!(write_cols[5], "4096");
    assert!(
        data[0].starts_with("write"),
        "expected sort by work_ms desc: {rep}"
    );
}

#[test]
fn stats_disabled_records_nothing() {
    let s = FuseStats::new(false);
    assert!(!s.is_enabled());
    s.record(
        Op::Lookup,
        Duration::from_micros(5),
        Duration::from_micros(50),
        0,
    );
    s.record(
        Op::Write,
        Duration::from_micros(10),
        Duration::from_micros(200),
        4096,
    );
    let rep = s.report();
    assert!(
        !rep.lines()
            .any(|l| l.starts_with("lookup") || l.starts_with("write"))
    );
}

#[test]
fn kill_suid_sgid_mask_rules() {
    use super::{S_ISGID, S_ISUID, kill_suid_sgid_mask};
    use nxfs::engine::fs::{S_IFDIR, S_IFREG};
    assert_eq!(kill_suid_sgid_mask(S_IFREG | 0o4755), S_ISUID);
    assert_eq!(kill_suid_sgid_mask(S_IFREG | 0o2755), S_ISGID);
    assert_eq!(kill_suid_sgid_mask(S_IFREG | 0o6755), S_ISUID | S_ISGID);
    // SGID without group-exec (mandatory locking bit) is preserved.
    assert_eq!(kill_suid_sgid_mask(S_IFREG | 0o2644), 0);
    // Non-regular files never have SUID/SGID cleared on write.
    assert_eq!(kill_suid_sgid_mask(S_IFDIR | 0o6755), 0);
    // pjdfstest chown/00.t: named pipes, devices and sockets too.
    for kind in [0o010000, 0o020000, 0o060000, 0o140000] {
        assert_eq!(kill_suid_sgid_mask(kind | 0o6555), S_ISUID | S_ISGID);
    }
}

fn test_nxfs(vol: Shared<MemoryDisk>) -> super::Nxfs<MemoryDisk> {
    let (inval_tx, _inval_rx) = std::sync::mpsc::channel();
    super::Nxfs {
        vol,
        stats: Arc::new(FuseStats::new(false)),
        privs: Arc::new(Mutex::new(PrivCache::default())),
        handle_killpriv: Arc::new(AtomicBool::new(false)),
        posix_acl: Arc::new(AtomicBool::new(true)),
        handles: Arc::new(Mutex::new(std::collections::HashMap::new())),
        next_handle: Arc::new(std::sync::atomic::AtomicU64::new(1)),
        moved: Arc::default(),
        pool: None,
        unmount_failed: Arc::new(AtomicBool::new(false)),
        unmounting: Arc::new(AtomicBool::new(false)),
        negative_ttl: Duration::ZERO,
        attr_ttl: Duration::ZERO,
        inval: inval_tx,
        notifier: Arc::default(),
        writeback: false,
        dir_sync: false,
        failed_writes: Arc::default(),
        closing_now: Arc::default(),
    }
}

/// A call that panics in the middle of a change: closing must not commit
/// the half of it, and must say that something was lost.
#[test]
fn half_a_change_is_not_committed_after_a_panic() {
    struct Disk(Arc<Mutex<MemoryDisk>>);
    impl nxfs::storage::BlockDevice for Disk {
        fn read_block(&self, b: u64, buf: &mut [u8; 4096]) -> Result<(), i32> {
            self.0.lock().unwrap().read_block(b, buf)
        }
        fn write_block(&mut self, b: u64, buf: &[u8; 4096]) -> Result<(), i32> {
            self.0.lock().unwrap().write_block(b, buf)
        }
        fn total_blocks(&self) -> u64 {
            self.0.lock().unwrap().total_blocks()
        }
        fn flush(&mut self) -> Result<(), i32> {
            Ok(())
        }
    }
    let disk = Arc::new(Mutex::new(MemoryDisk::new(4096)));
    let dev = Disk(Arc::clone(&disk));
    let mut v = Volume::format(dev, [1; 16], [2; 16], (1, 0)).unwrap();
    let root = v.root().unwrap();
    v.create(root, b"saved", 0o644).unwrap();
    v.sync().unwrap();
    let batched = nxfs::engine::fs::Durability::Batched {
        max_dirty_nodes: 1000,
    };
    v.set_durability(batched).unwrap();
    let vol: Shared<Disk> = Arc::new(super::VolLock::new(Some(v)));
    let other = Arc::clone(&vol);
    let died = std::thread::spawn(move || {
        let mut open = other.write().unwrap();
        let v = open.as_mut().unwrap();
        let root = v.root().unwrap();
        v.create(root, b"half", 0o644).unwrap();
        panic!("in the middle of a change (expected in this test)");
    });
    assert!(died.join().is_err());
    let failed = AtomicBool::new(false);
    super::take_and_close(&vol, &failed);
    assert!(failed.load(Ordering::Relaxed));
    let mut v = Volume::mount(Disk(disk), false, (9, 0)).unwrap();
    let root = v.root().unwrap();
    assert!(v.lookup(root, b"saved").is_ok());
    assert!(v.lookup(root, b"half").is_err());
    assert!(v.check().ok());
}

fn sample_acl_bytes() -> Vec<u8> {
    let mut acl_raw = Vec::with_capacity(4 + 5 * 8);
    acl_raw.extend_from_slice(&2u32.to_le_bytes());
    for (tag, perm, id) in [
        (0x01u16, 7u16, u32::MAX),
        (0x02u16, 5u16, 1000u32),
        (0x04u16, 5u16, u32::MAX),
        (0x10u16, 7u16, u32::MAX),
        (0x20u16, 0u16, u32::MAX),
    ] {
        acl_raw.extend_from_slice(&tag.to_le_bytes());
        acl_raw.extend_from_slice(&perm.to_le_bytes());
        acl_raw.extend_from_slice(&id.to_le_bytes());
    }
    acl_raw
}

#[test]
fn getxattr_uses_shared_read_lock() {
    let vol = batched_vol();
    let acl_raw = sample_acl_bytes();
    let extent_val = vec![0xABu8; 8192];
    let ino = {
        let mut guard = vol.write().unwrap();
        let v = guard.as_mut().unwrap();
        let root = v.root().unwrap();
        let f = v.create(root, b"x", 0o644).unwrap();
        v.set_xattr(f, b"user.inline", b"small", 0).unwrap();
        v.set_xattr(f, b"user.extent", &extent_val, 0).unwrap();
        super::set_acl(v, f, crate::acl::ACCESS, &acl_raw, (0, 0, 0)).unwrap();
        f.ino
    };
    let mut fs = test_nxfs(Arc::clone(&vol));
    let privs = Arc::clone(&fs.privs);
    let reader = vol.read().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let out = (
            fs.getxattr_body(ino, b"user.inline"),
            fs.getxattr_body(ino, b"user.extent"),
            fs.getxattr_body(ino, crate::acl::ACCESS),
            fs.getxattr_body(ino, SEC_CAP_XATTR),
        );
        let _ = tx.send(out);
    });
    let res = rx.recv_timeout(Duration::from_millis(500));
    drop(reader);
    handle.join().unwrap();
    let (inline, extent, acl, sec_cap) = res.expect("getxattr blocked on a held read lock");
    assert_eq!(inline, Ok(b"small".to_vec()));
    assert_eq!(extent, Ok(extent_val));
    assert_eq!(acl, Ok(acl_raw));
    assert_eq!(sec_cap, Err(libc::ENODATA));
    assert!(privs.lock().unwrap().is_known_no_cap(ino));
}

#[test]
fn listxattr_uses_shared_read_lock() {
    let vol = batched_vol();
    let acl_raw = sample_acl_bytes();
    let ino = {
        let mut guard = vol.write().unwrap();
        let v = guard.as_mut().unwrap();
        let root = v.root().unwrap();
        let f = v.create(root, b"x", 0o644).unwrap();
        v.set_xattr(f, b"user.inline", b"small", 0).unwrap();
        v.set_xattr(f, b"user.extent", &[0xCDu8; 8192], 0).unwrap();
        super::set_acl(v, f, crate::acl::ACCESS, &acl_raw, (0, 0, 0)).unwrap();
        f.ino
    };
    let mut fs = test_nxfs(Arc::clone(&vol));
    let reader = vol.read().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let _ = tx.send(fs.listxattr_body(ino, false));
    });
    let res = rx.recv_timeout(Duration::from_millis(500));
    drop(reader);
    handle.join().unwrap();
    let buf = res
        .expect("listxattr blocked on a held read lock")
        .expect("listxattr failed");
    assert!(buf.ends_with(&[0]));
    let mut names: Vec<&[u8]> = buf.split(|&b| b == 0).filter(|s| !s.is_empty()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        vec![crate::acl::ACCESS, b"user.extent", b"user.inline"]
    );
}

#[test]
fn lseek_uses_shared_read_lock() {
    use nxfs::engine::fs::FALLOC_KEEP_SIZE;

    let vol = batched_vol();
    let ino = {
        let mut guard = vol.write().unwrap();
        let v = guard.as_mut().unwrap();
        let root = v.root().unwrap();
        let f = v.create(root, b"sparse", 0o644).unwrap();
        v.write_at(f, 8192, &[0x11u8; 4096]).unwrap();
        v.fallocate(f, FALLOC_KEEP_SIZE, 12288, 4096).unwrap();
        v.write_at(f, 16384, &[0x22u8; 4096]).unwrap();
        v.truncate(f, 24576).unwrap();
        f.ino
    };
    let mut fs = test_nxfs(Arc::clone(&vol));
    let reader = vol.read().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let out = [
            fs.lseek_body(ino, 0, libc::SEEK_DATA),
            fs.lseek_body(ino, 8192, libc::SEEK_HOLE),
            fs.lseek_body(ino, 12288, libc::SEEK_DATA),
            fs.lseek_body(ino, 16384, libc::SEEK_HOLE),
            fs.lseek_body(ino, 20480, libc::SEEK_DATA),
            fs.lseek_body(ino, 24576, libc::SEEK_HOLE),
            fs.lseek_body(ino, -1, libc::SEEK_DATA),
            fs.lseek_body(ino, 0, libc::SEEK_SET),
        ];
        let _ = tx.send(out);
    });
    let res = rx.recv_timeout(Duration::from_millis(500));
    drop(reader);
    handle.join().unwrap();
    let out = res.expect("lseek blocked on a held read lock");
    assert_eq!(
        out,
        [
            Ok(8192),
            Ok(12288),
            Ok(16384),
            Ok(20480),
            Err(libc::ENXIO),
            Err(libc::ENXIO),
            Err(libc::ENXIO),
            Err(libc::ENOSYS),
        ]
    );
}

#[test]
fn statfs_uses_shared_read_lock() {
    let vol = batched_vol();
    let (inval_tx, _inval_rx) = std::sync::mpsc::channel();
    let mut fs = super::Nxfs {
        vol: Arc::clone(&vol),
        stats: Arc::new(FuseStats::new(false)),
        privs: Arc::new(Mutex::new(PrivCache::default())),
        handle_killpriv: Arc::new(AtomicBool::new(false)),
        posix_acl: Arc::new(AtomicBool::new(true)),
        handles: Arc::new(Mutex::new(std::collections::HashMap::new())),
        next_handle: Arc::new(std::sync::atomic::AtomicU64::new(1)),
        moved: Arc::default(),
        pool: None,
        unmount_failed: Arc::new(AtomicBool::new(false)),
        negative_ttl: Duration::ZERO,
        attr_ttl: Duration::ZERO,
        inval: inval_tx,
        notifier: Arc::default(),
        writeback: false,
        dir_sync: false,
        failed_writes: Arc::default(),
        closing_now: Arc::default(),
        unmounting: Arc::new(AtomicBool::new(false)),
    };
    // Hold a shared read lock while statfs_body runs on another thread:
    // with_vol_read succeeds concurrently; with_vol would block.
    let reader = vol.read().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let _ = tx.send(fs.statfs_body());
    });
    let res = rx.recv_timeout(Duration::from_millis(200));
    drop(reader);
    handle.join().unwrap();
    let (total, free, avail) = res
        .expect("statfs blocked on a held read lock")
        .expect("statfs failed");
    assert!(total > 0 && free <= total && avail <= free);
}

#[test]
fn parse_mount_args_control_options() {
    use super::ControlSocketOpt;

    let s = |vals: &[&str]| vals.iter().map(|v| (*v).to_string()).collect::<Vec<_>>();
    let def = parse_mount_args(&s(&["/mnt"]), "usage").unwrap();
    assert_eq!(def.control, ControlSocketOpt::Default);

    let custom =
        parse_mount_args(&s(&["/mnt", "-o", "control=/run/custom.sock"]), "usage").unwrap();
    assert_eq!(
        custom.control,
        ControlSocketOpt::Path("/run/custom.sock".to_string())
    );

    assert!(def.inline);
    let blocks = parse_mount_args(&s(&["/mnt", "-o", "noinline"]), "usage").unwrap();
    assert!(!blocks.inline);

    let work = |given: &[&str]| {
        let mut opts = nxfs::engine::fs::MountOptions::default();
        super::background_work(&parse_mount_args(&s(given), "usage").unwrap(), &mut opts);
        (opts.defer_reclaim, opts.discards)
    };
    use nxfs::engine::fs::Discards;
    assert_eq!(work(&["/mnt"]), (true, Discards::OnRequest));
    assert_eq!(work(&["/mnt", "-o", "nodiscard"]), (true, Discards::Never));
    // Nobody commits in the background then.
    assert_eq!(work(&["/mnt", "-o", "sync"]), (false, Discards::InCommit));

    let disabled = parse_mount_args(&s(&["/mnt", "-o", "nocontrol"]), "usage").unwrap();
    assert_eq!(disabled.control, ControlSocketOpt::Disabled);

    let toggled =
        parse_mount_args(&s(&["/mnt", "-o", "control=/a.sock,nocontrol"]), "usage").unwrap();
    assert_eq!(toggled.control, ControlSocketOpt::Disabled);

    let err = parse_mount_args(&s(&["/mnt", "-o", "control="]), "usage").unwrap_err();
    assert!(err.contains("control="), "{err}");
}

#[test]
fn control_server_round_trip_permissions_and_cleanup() {
    use std::os::unix::fs::MetadataExt;

    use super::super::ctl;
    use super::{BoundControl, ControlSocketOpt};
    use nxfs::engine::send::SendOptions;

    let base = std::env::temp_dir().join(format!("nxfs-ctl-srv-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let sock_dir = base.join("sockdir");
    let sock_path = sock_dir.join("test.sock");
    let sock_str = sock_path.to_str().unwrap();

    let mut v = Volume::format(MemoryDisk::new(8192), [7; 16], [8; 16], (1000, 0)).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"hello.txt", 0o644).unwrap();
    v.write_at(f, 0, b"mounted-control-payload").unwrap();
    let vol: Shared<MemoryDisk> = Arc::new(super::VolLock::new(Some(v)));
    let unmounting = Arc::new(AtomicBool::new(false));

    let bound = BoundControl::bind(
        "/unused",
        &ControlSocketOpt::Path(sock_str.to_string()),
        Arc::clone(&unmounting),
    )
    .unwrap()
    .expect("expected bound control socket");
    let lost = Arc::new(AtomicBool::new(false));
    let failing = Arc::clone(&lost);
    let write_back = move || match failing.load(Ordering::Relaxed) {
        true => Err(std::io::Error::from_raw_os_error(libc::ENOSPC)),
        false => Ok(()),
    };
    let server = bound.start(Arc::clone(&vol), Arc::new(write_back)).unwrap();

    // Verify 0700 directory and 0600 socket permissions.
    let dir_mode = std::fs::symlink_metadata(&sock_dir).unwrap().mode() & 0o7777;
    let sock_mode = std::fs::symlink_metadata(&sock_path).unwrap().mode() & 0o7777;
    assert_eq!(dir_mode, 0o700, "dir mode {:04o}", dir_mode);
    assert_eq!(sock_mode, 0o600, "sock mode {:04o}", sock_mode);

    // Snapshot read-only via control socket.
    let snap_out = ctl::call_simple(sock_str, &["snapshot", "s1", "--read-only"]).unwrap();
    assert!(snap_out.contains("snapshot s1 is subvolume "), "{snap_out}");
    ctl::call_simple(sock_str, &["snapshot", "s2"]).unwrap();
    // None without the changes that the kernel could not write back.
    lost.store(true, Ordering::Relaxed);
    let err = ctl::call_simple(sock_str, &["snapshot", "s3"]).unwrap_err();
    assert!(err.contains("page cache"), "{err}");

    // List subvols via control socket.
    let list_out = ctl::call_simple(sock_str, &["subvols"]).unwrap();
    assert!(
        list_out.contains("s1") && list_out.contains("read-only") && !list_out.contains("s3"),
        "{list_out}"
    );

    // Send s1 over control socket and verify byte-for-byte identity with engine send.
    let mut conn = ctl::connect(sock_str).unwrap();
    ctl::write_request(&mut conn, &["send", "s1", "--lz4"]).unwrap();
    let mut ctl_bytes = Vec::new();
    let (errno, msg) = ctl::read_stream_chunks(&mut conn, |chunk| {
        ctl_bytes.extend_from_slice(chunk);
        Ok(())
    })
    .unwrap();
    assert_eq!(errno, 0, "send failed: {msg}");

    let direct_bytes = {
        let mut guard = vol.write().unwrap();
        let v = guard.as_mut().unwrap();
        let subs = v.list_subvols().unwrap();
        let s1_id = subs.iter().find(|s| s.name == b"s1").unwrap().id;
        let mut out = Vec::new();
        v.send(s1_id, None, &SendOptions::new().with_lz4(true), &mut out)
            .unwrap();
        out
    };
    assert_eq!(ctl_bytes, direct_bytes);

    // Delete snapshot by name via control socket.
    ctl::call_simple(sock_str, &["delete-subvol", "s1"]).unwrap();
    let list_after = ctl::call_simple(sock_str, &["subvols"]).unwrap();
    assert!(!list_after.contains("s1"), "{list_after}");

    // Stop server -> socket file is removed.
    server.stop();
    assert!(!sock_path.exists(), "socket file must be removed on stop");
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn an_unmount_while_a_request_is_taken_is_no_failure() {
    let end = |code| or_unmounted(Err(std::io::Error::from_raw_os_error(code)));
    assert!(end(libc::ECONNABORTED).is_ok());
    assert_eq!(end(libc::EIO).unwrap_err().raw_os_error(), Some(libc::EIO));
    assert!(or_unmounted(Ok(())).is_ok());
}

#[test]
fn parse_mount_args_subvol_and_subvolid() {
    use super::SubvolOpt;

    let s = |vals: &[&str]| vals.iter().map(|v| (*v).to_string()).collect::<Vec<_>>();
    let def = parse_mount_args(&s(&["/mnt"]), "usage").unwrap();
    assert_eq!(def.subvol, None);

    let by_name = parse_mount_args(&s(&["/mnt", "-o", "subvol=snap1"]), "usage").unwrap();
    assert_eq!(by_name.subvol, Some(SubvolOpt::Name("snap1".to_string())));

    let by_id = parse_mount_args(&s(&["/mnt", "-o", "subvolid=257"]), "usage").unwrap();
    assert_eq!(by_id.subvol, Some(SubvolOpt::Id(257)));

    let combo = parse_mount_args(&s(&["/mnt", "-o", "subvolid=256,ro,noatime"]), "usage").unwrap();
    assert_eq!(combo.subvol, Some(SubvolOpt::Id(256)));
    assert!(combo.read_only);
    assert_eq!(combo.atime, AtimeMode::NoAtime);

    // All-digit name in subvol= stays a name, never coerced to an id.
    let digits = parse_mount_args(&s(&["/mnt", "-o", "subvol=257"]), "usage").unwrap();
    assert_eq!(digits.subvol, Some(SubvolOpt::Name("257".to_string())));

    for (args, want) in [
        (&["/mnt", "-o", "subvol="][..], "subvol="),
        (&["/mnt", "-o", "subvolid="], "subvolid="),
        (&["/mnt", "-o", "subvolid=abc"], "subvolid="),
        (&["/mnt", "-o", "subvolid=-1"], "subvolid="),
        (&["/mnt", "-o", "subvolid=+256"], "subvolid="),
        (&["/mnt", "-o", "subvol=a,subvol=b"], "more than once"),
        (&["/mnt", "-o", "subvol=a,subvolid=257"], "more than once"),
        (
            &["/mnt", "-o", "subvolid=256,subvolid=257"],
            "more than once",
        ),
        (
            &["/mnt", "-o", "subvol=a", "-o", "subvolid=257"],
            "more than once",
        ),
    ] {
        let err = parse_mount_args(&s(args), "usage").unwrap_err();
        assert!(err.contains(want), "{args:?}: {err}");
    }

    let with_unlock = parse_mount_args(
        &s(&[
            "/mnt",
            "-o",
            "subvol=vault",
            "--unlock",
            "vault",
            "--key-file",
            "k",
        ]),
        "usage",
    )
    .unwrap();
    assert_eq!(
        with_unlock.subvol,
        Some(SubvolOpt::Name("vault".to_string()))
    );
    assert!(with_unlock.unlock.is_some());
}

#[test]
fn select_mount_subvol_handles_name_id_missing_deleting_locked_and_unlock() {
    use nxfs::engine::crypt::{
        KdfParams, MasterKey, NONCE_LEN, NewSlot, derive_keyfile_slot_key, derive_recovery_slot_key,
    };
    use nxfs::engine::format::FIRST_SUBVOL;

    use super::{SubvolOpt, select_mount_subvol};

    let s = |vals: &[&str]| vals.iter().map(|v| (*v).to_string()).collect::<Vec<_>>();
    let key_path = std::env::temp_dir().join(format!("nxfs-subvol-key-{}", std::process::id()));
    let key_bytes = [0x42u8; 64];
    std::fs::write(&key_path, key_bytes).unwrap();
    let key_str = key_path.to_str().unwrap();

    let mut v = Volume::format(MemoryDisk::new(8192), [3; 16], [4; 16], (100, 0)).unwrap();
    let root = v.root().unwrap();
    v.create(root, b"origin", 0o644).unwrap();
    let work = v.snapshot(b"work", false).unwrap(); // 257
    // Snapshot literally named after `work`'s numeric id to test exact matching.
    let named_257 = v.snapshot(work.to_string().as_bytes(), true).unwrap(); // 258
    let gone = v.snapshot(b"gone", false).unwrap(); // 259
    let master = MasterKey::from_bytes(&[0x55; 32]).unwrap();
    let slots = [
        NewSlot {
            slot_key: derive_keyfile_slot_key(&key_bytes).unwrap(),
            kdf: KdfParams::None,
            nonce: [1u8; NONCE_LEN],
        },
        NewSlot {
            slot_key: derive_recovery_slot_key(&[0x66; 32]).unwrap(),
            kdf: KdfParams::None,
            nonce: [2u8; NONCE_LEN],
        },
    ];
    let vault = v.crypt_create(b"vault", &master, &slots).unwrap(); // 260
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 1000,
    })
    .unwrap();
    v.delete_subvol_later(gone).unwrap();
    v.set_durability(Durability::PerCall).unwrap();

    // Name "257" selects the read-only snapshot named "257", not id 257.
    select_mount_subvol(&mut v, Some(&SubvolOpt::Name(work.to_string())), None).unwrap();
    assert_eq!(v.selected_subvol(), named_257);
    assert!(v.is_read_only() && !v.is_volume_read_only());

    // Id 257 selects the writable clone `work`.
    select_mount_subvol(&mut v, Some(&SubvolOpt::Id(work)), None).unwrap();
    assert_eq!(v.selected_subvol(), work);
    assert!(!v.is_read_only() && !v.is_volume_read_only());

    // Unnamed initial subvolume is selected by id.
    select_mount_subvol(&mut v, Some(&SubvolOpt::Id(FIRST_SUBVOL)), None).unwrap();
    assert_eq!(v.selected_subvol(), FIRST_SUBVOL);

    // Missing name and id.
    let err =
        select_mount_subvol(&mut v, Some(&SubvolOpt::Name("missing".into())), None).unwrap_err();
    assert!(err.contains("not found"), "{err}");
    let err = select_mount_subvol(&mut v, Some(&SubvolOpt::Id(999)), None).unwrap_err();
    assert!(err.contains("not found"), "{err}");

    // Deleting subvolume by name and id.
    let err = select_mount_subvol(&mut v, Some(&SubvolOpt::Name("gone".into())), None).unwrap_err();
    assert!(err.contains("being deleted"), "{err}");
    let err = select_mount_subvol(&mut v, Some(&SubvolOpt::Id(gone)), None).unwrap_err();
    assert!(err.contains("being deleted"), "{err}");

    // Locked encrypted subvolume without --unlock.
    let err =
        select_mount_subvol(&mut v, Some(&SubvolOpt::Name("vault".into())), None).unwrap_err();
    assert!(
        err.contains("encrypted and locked") && err.contains("--unlock"),
        "{err}"
    );
    let err = select_mount_subvol(&mut v, Some(&SubvolOpt::Id(vault)), None).unwrap_err();
    assert!(
        err.contains("encrypted and locked") && err.contains("--unlock"),
        "{err}"
    );

    // Conflicting subvol= and --unlock are rejected before reading the key file.
    let mismatch = parse_mount_args(
        &s(&[
            "/mnt",
            "-o",
            "subvol=work",
            "--unlock",
            "vault",
            "--key-file",
            "/nonexistent-nxfs-key",
        ]),
        "usage",
    )
    .unwrap();
    let err = select_mount_subvol(&mut v, mismatch.subvol.as_ref(), mismatch.unlock.as_ref())
        .unwrap_err();
    assert!(err.contains("select different subvolumes"), "{err}");

    // Matching subvol= and --unlock succeeds and selects the encrypted subvolume.
    let matching = parse_mount_args(
        &s(&[
            "/mnt",
            "-o",
            "subvol=vault",
            "--unlock",
            "vault",
            "--key-file",
            key_str,
        ]),
        "usage",
    )
    .unwrap();
    select_mount_subvol(&mut v, matching.subvol.as_ref(), matching.unlock.as_ref()).unwrap();
    assert_eq!(v.selected_subvol(), vault);

    let _ = std::fs::remove_file(&key_path);
}

#[test]
fn a_read_only_snapshot_keeps_its_inode_numbers() {
    use nxfs::engine::format::ROOT_INO;

    let mut v = Volume::format(MemoryDisk::new(4096), [5; 16], [6; 16], (200, 0)).unwrap();
    let origin_root = v.root().unwrap();
    let origin_file = v.create(origin_root, b"f", 0o644).unwrap();
    let ro = v.snapshot(b"ro", true).unwrap();
    let clone = v.snapshot(b"clone", false).unwrap();

    // Read-only snapshot on a writable volume mounts RO in kernel options.
    v.select_subvol_now(ro).unwrap();
    assert!(v.is_read_only() && !v.is_volume_read_only());
    let opts = build_mount_options(
        v.is_read_only(),
        false,
        AllowOtherMode::Auto,
        AtimeMode::Relatime,
        VfsMountFlags::default(),
    );
    assert!(opts.contains(&MountOption::RO));

    let snap_root = v.root().unwrap();
    let snap_file = v.lookup(snap_root, b"f").unwrap();
    // Inode numbers map root 256 -> FUSE 1 and preserve origin inode/generation.
    assert_eq!(super::fuse_ino(snap_root.ino), 1);
    assert_eq!(super::engine_ino(1), ROOT_INO);
    assert_eq!(resolve_lookup(&v, 1, b".").unwrap(), snap_root);
    assert_eq!(resolve_lookup(&v, 1, b"..").unwrap(), snap_root);
    assert_eq!(snap_file, origin_file);

    // A new file created in a writable clone gets an independent inode number.
    v.select_subvol_now(clone).unwrap();
    let clone_root = v.root().unwrap();
    let extra = v.create(clone_root, b"only-in-clone", 0o644).unwrap();
    assert!(extra.ino > origin_file.ino);
    assert_eq!(super::fuse_ino(extra.ino), extra.ino);
    assert_eq!(super::engine_ino(extra.ino), extra.ino);
}

#[test]
fn control_server_non_default_and_read_only_subvols() {
    use super::super::ctl;
    use super::{BoundControl, ControlSocketOpt};

    let base = std::env::temp_dir().join(format!("nxfs-ctl-subvol-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let sock_path = base.join("sockdir").join("test.sock");
    let sock_str = sock_path.to_str().unwrap();

    let call_errno = |args: &[&str]| -> (u32, String) {
        let mut conn = ctl::connect(sock_str).unwrap();
        ctl::write_request(&mut conn, args).unwrap();
        ctl::read_status(&mut conn).unwrap()
    };

    let mut v = Volume::format(MemoryDisk::new(8192), [9; 16], [10; 16], (300, 0)).unwrap();
    let work = v.snapshot(b"work", false).unwrap();
    v.select_subvol_now(work).unwrap();
    let work_root = v.root().unwrap();
    let f = v.create(work_root, b"only-in-work", 0o644).unwrap();
    v.write_at(f, 0, b"work-data").unwrap();
    let ro_snap = v.snapshot(b"ro-snap", true).unwrap();

    // Case 1: writable non-default subvolume mounted.
    let vol: Shared<MemoryDisk> = Arc::new(super::VolLock::new(Some(v)));
    let unmounting = Arc::new(AtomicBool::new(false));
    let bound = BoundControl::bind(
        "/unused",
        &ControlSocketOpt::Path(sock_str.to_string()),
        Arc::clone(&unmounting),
    )
    .unwrap()
    .unwrap();
    let server = bound.start(Arc::clone(&vol), Arc::new(|| Ok(()))).unwrap();

    let out = ctl::call_simple(sock_str, &["snapshot", "from-work", "--read-only"]).unwrap();
    assert!(out.contains("snapshot from-work is subvolume "), "{out}");
    {
        let mut guard = vol.write().unwrap();
        let v = guard.as_mut().unwrap();
        let subs = v.list_subvols().unwrap();
        let fw = subs.iter().find(|s| s.name == b"from-work").unwrap();
        assert_eq!(fw.parent, work);
        let fw_root = v.root_in(fw.id).unwrap();
        assert!(v.lookup_in(fw.id, fw_root, b"only-in-work").is_ok());
    }

    let (code, msg) = call_errno(&["delete-subvol", "work"]);
    assert_eq!(code, libc::EBUSY as u32, "{msg}");
    assert!(msg.contains("currently mounted"), "{msg}");
    let (code, msg) = call_errno(&["delete-subvol", &work.to_string()]);
    assert_eq!(code, libc::EBUSY as u32, "{msg}");
    assert!(msg.contains("currently mounted"), "{msg}");
    let (code, msg) = call_errno(&["delete-subvol", "256"]);
    assert_eq!(code, libc::EINVAL as u32, "{msg}");
    assert!(msg.contains("default subvolume"), "{msg}");
    ctl::call_simple(sock_str, &["delete-subvol", "from-work"]).unwrap();
    server.stop();

    // Case 2: read-only snapshot mounted on RW volume in batched mode.
    // (`stop` has set the flag of the server before.)
    let unmounting = Arc::new(AtomicBool::new(false));
    {
        let mut guard = vol.write().unwrap();
        let v = guard.as_mut().unwrap();
        v.select_subvol_now(ro_snap).unwrap();
        v.set_durability(Durability::Batched {
            max_dirty_nodes: 1000,
        })
        .unwrap();
    }
    let bound = BoundControl::bind(
        "/unused",
        &ControlSocketOpt::Path(sock_str.to_string()),
        Arc::clone(&unmounting),
    )
    .unwrap()
    .unwrap();
    let fail_wb = || Err(std::io::Error::from_raw_os_error(libc::EIO));
    let server = bound.start(Arc::clone(&vol), Arc::new(fail_wb)).unwrap();

    // RO subvolume skips write_back and still permits snapshotting on an RW volume.
    ctl::call_simple(sock_str, &["snapshot", "clone-of-ro"]).unwrap();
    let (code, msg) = call_errno(&["delete-subvol", "ro-snap"]);
    assert_eq!(code, libc::EBUSY as u32, "{msg}");
    assert!(msg.contains("currently mounted"), "{msg}");
    // Deleting another subvolume finishes dropping even while an RO snapshot is mounted.
    ctl::call_simple(sock_str, &["delete-subvol", "clone-of-ro"]).unwrap();
    let list_after = ctl::call_simple(sock_str, &["subvols"]).unwrap();
    assert!(!list_after.contains("clone-of-ro"), "{list_after}");
    server.stop();

    // Case 3: volume itself mounted read-only.
    // (`stop` has set the flag of the server before.)
    let unmounting = Arc::new(AtomicBool::new(false));
    let v = vol.write().unwrap().take().unwrap();
    let dev = v.unmount().unwrap();
    let v_ro = Volume::mount(dev, true, (400, 0)).unwrap();
    let vol_ro: Shared<MemoryDisk> = Arc::new(super::VolLock::new(Some(v_ro)));
    let bound = BoundControl::bind(
        "/unused",
        &ControlSocketOpt::Path(sock_str.to_string()),
        Arc::clone(&unmounting),
    )
    .unwrap()
    .unwrap();
    let server = bound.start(Arc::clone(&vol_ro), Arc::new(fail_wb)).unwrap();

    let (code, msg) = call_errno(&["snapshot", "nope"]);
    assert_eq!(code, libc::EROFS as u32, "{msg}");
    assert!(msg.contains("read-only file system"), "{msg}");
    let (code, msg) = call_errno(&["delete-subvol", "ro-snap"]);
    assert_eq!(code, libc::EROFS as u32, "{msg}");
    assert!(msg.contains("read-only file system"), "{msg}");
    let list_ro = ctl::call_simple(sock_str, &["subvols"]).unwrap();
    assert!(list_ro.contains("ro-snap"), "{list_ro}");
    server.stop();
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn parse_mount_args_compress_options() {
    let s = |vals: &[&str]| vals.iter().map(|v| (*v).to_string()).collect::<Vec<_>>();
    let def = parse_mount_args(&s(&["/mnt"]), "usage").unwrap();
    assert!(!def.compress);
    let on = parse_mount_args(&s(&["/mnt", "-o", "compress"]), "usage").unwrap();
    assert!(on.compress);
    let off = parse_mount_args(&s(&["/mnt", "-o", "compress,nocompress"]), "usage").unwrap();
    assert!(!off.compress);
    let back_on = parse_mount_args(&s(&["/mnt", "-o", "nocompress,compress"]), "usage").unwrap();
    assert!(back_on.compress);
    let both = parse_mount_args(&s(&["/mnt", "-o", "compress,writeback"]), "usage").unwrap();
    assert!(both.compress && both.writeback);
}

#[test]
fn writeback_with_compress_compresses_and_handles_enospc() {
    use nxfs::engine::format::WITH_LZ4;
    use nxfs::engine::fs::MountOptions;

    let dev = Volume::format_features(
        MemoryDisk::new(4096),
        [1; 16],
        [2; 16],
        (1000, 0),
        1024,
        WITH_LZ4,
    )
    .unwrap()
    .unmount()
    .unwrap();
    let mut opts = MountOptions::default();
    opts.compress = true;
    let mut v = Volume::mount_with(dev, false, (2000, 0), &opts).unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 4096,
    })
    .unwrap();
    let privs = Mutex::new(PrivCache::default());
    let root = v.root().unwrap();
    let base = v.statfs().1;
    let f = v.create(root, b"wb_comp", 0o644).unwrap();
    let data: Vec<u8> = (0..128 * 1024)
        .map(|i| ((i / 512) as u8).wrapping_add(7))
        .collect();
    let n = write_cached_after_privilege_strip(&mut v, &privs, f, 0, &data, false, false).unwrap();
    assert_eq!(n, data.len());
    v.sync().unwrap();
    assert!(v.statfs().1 - base < 20);
    assert_eq!(v.getattr(f).unwrap().blocks, 32);
    let mut out = vec![0u8; data.len()];
    assert_eq!(v.read_at(f, 0, &mut out).unwrap(), data.len());
    assert_eq!(out, data);

    // Fill the volume with pseudo-random data until ENOSPC and verify
    // write_cached_after_privilege_strip returns ENOSPC rather than a short write.
    let mut state = 1u64;
    let noise: Vec<u8> = (0..64 * BLOCK_SIZE)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect();
    let mut saw_enospc = false;
    for i in 0..200usize {
        let name = format!("fill_{i}");
        let Ok(ff) = v.create(root, name.as_bytes(), 0o644) else {
            saw_enospc = true;
            break;
        };
        match write_cached_after_privilege_strip(&mut v, &privs, ff, 0, &noise, false, false) {
            Ok(w) => assert_eq!(w, noise.len()),
            Err(libc::ENOSPC) => {
                saw_enospc = true;
                break;
            }
            Err(code) => panic!("unexpected errno {code}"),
        }
    }
    assert!(saw_enospc, "expected ENOSPC");
    assert!(v.check().ok());
}

#[test]
fn control_fsck_clean_corrupted_and_concurrent_writer() {
    use super::super::ctl;
    use super::{BoundControl, ControlSocketOpt};

    let base = std::env::temp_dir().join(format!("nxfs-ctl-fsck-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let sock_path = base.join("fsck.sock");
    let sock_str = sock_path.to_str().unwrap();

    let mut v = Volume::format(MemoryDisk::new(8192), [9; 16], [10; 16], (1000, 0)).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"seed.txt", 0o644).unwrap();
    v.write_at(f, 0, b"seed-payload").unwrap();
    v.sync().unwrap();
    let vol: Shared<MemoryDisk> = Arc::new(super::VolLock::new(Some(v)));
    let unmounting = Arc::new(AtomicBool::new(false));

    let bound = BoundControl::bind(
        "/unused",
        &ControlSocketOpt::Path(sock_str.to_string()),
        Arc::clone(&unmounting),
    )
    .unwrap()
    .expect("expected bound control socket");
    let server = bound.start(Arc::clone(&vol), Arc::new(|| Ok(()))).unwrap();

    // Clean check while a writer thread concurrently commits.
    let writer_vol = Arc::clone(&vol);
    let writer = std::thread::spawn(move || {
        for i in 0..8 {
            let mut guard = writer_vol.write().unwrap();
            let v = guard.as_mut().unwrap();
            let root = v.root().unwrap();
            let g = v.create(root, format!("w{i}").as_bytes(), 0o644).unwrap();
            v.write_at(g, 0, &[i as u8; 4096]).unwrap();
            v.sync().unwrap();
        }
    });

    let mut conn = ctl::connect(sock_str).unwrap();
    ctl::write_request(&mut conn, &["fsck"]).unwrap();
    let mut out = Vec::new();
    let (errno, msg) = ctl::read_stream_chunks(&mut conn, |chunk| {
        out.extend_from_slice(chunk);
        Ok(())
    })
    .unwrap();
    writer.join().unwrap();
    let text = String::from_utf8_lossy(&out);
    assert_eq!(errno, 0, "clean fsck failed: {msg}\n{text}");
    assert!(
        text.contains("online metadata check of commit generation"),
        "{text}"
    );
    assert!(!vol.read().unwrap().as_ref().unwrap().has_check_pin());

    // Corrupt the primary label (block 16) on the underlying disk; remounting
    // still succeeds via the backup label (block 48), and control fsck reports
    // non-zero errno plus a CORRUPT finding.
    {
        let v = vol.write().unwrap().take().unwrap();
        let mut disk = v.unmount().unwrap();
        let mut blk = [0u8; BLOCK_SIZE];
        disk.read_block(16, &mut blk).unwrap();
        blk[0] ^= 0xff;
        disk.write_block(16, &blk).unwrap();
        let v = Volume::mount(disk, true, (2000, 0)).unwrap();
        *vol.write().unwrap() = Some(v);
    }
    let mut conn = ctl::connect(sock_str).unwrap();
    ctl::write_request(&mut conn, &["fsck"]).unwrap();
    let mut out = Vec::new();
    let (errno, msg) = ctl::read_stream_chunks(&mut conn, |chunk| {
        out.extend_from_slice(chunk);
        Ok(())
    })
    .unwrap();
    let text = String::from_utf8_lossy(&out);
    assert_ne!(errno, 0, "corrupted fsck unexpectedly succeeded: {text}");
    assert!(msg.contains("problems found"), "{msg}");
    assert!(text.contains("CORRUPT:"), "{text}");

    server.stop();
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn control_fsck_disconnect_unmount_and_busy_release_pin() {
    use super::super::ctl;
    use std::os::unix::net::UnixStream;

    let mut v = Volume::format(MemoryDisk::new(8192), [11; 16], [12; 16], (1000, 0)).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"seed", 0o644).unwrap();
    v.write_at(f, 0, b"payload").unwrap();
    v.sync().unwrap();
    let vol: Shared<MemoryDisk> = Arc::new(super::VolLock::new(Some(v)));

    // 1. Peer disconnect releases pin immediately via OnlineCheckGuard.
    let (mut server_s, client_s) = UnixStream::pair().unwrap();
    drop(client_s);
    let active_checks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let unmounting = Arc::new(AtomicBool::new(false));
    super::handle_ctl_fsck(
        &mut server_s,
        &[],
        Arc::clone(&vol),
        Arc::clone(&active_checks),
        Arc::clone(&unmounting),
    );
    assert_eq!(active_checks.load(Ordering::Acquire), 0);
    assert!(!vol.read().unwrap().as_ref().unwrap().has_check_pin());

    // 2. Unmounting aborts with ENODEV and releases pin.
    unmounting.store(true, Ordering::Release);
    let (mut server_s, mut client_s) = UnixStream::pair().unwrap();
    super::handle_ctl_fsck(
        &mut server_s,
        &[],
        Arc::clone(&vol),
        Arc::clone(&active_checks),
        Arc::clone(&unmounting),
    );
    let (errno, _) = ctl::read_stream_chunks(&mut client_s, |_| Ok(())).unwrap();
    assert_eq!(errno, libc::ENODEV as u32);
    assert_eq!(active_checks.load(Ordering::Acquire), 0);
    assert!(!vol.read().unwrap().as_ref().unwrap().has_check_pin());

    // 3. Second concurrent online check fails with EBUSY.
    unmounting.store(false, Ordering::Release);
    let busy_checks = Arc::new(std::sync::atomic::AtomicUsize::new(1));
    let (mut server_s, mut client_s) = UnixStream::pair().unwrap();
    super::handle_ctl_fsck(
        &mut server_s,
        &[],
        Arc::clone(&vol),
        Arc::clone(&busy_checks),
        Arc::clone(&unmounting),
    );
    let (errno, _) = ctl::read_stream_chunks(&mut client_s, |_| Ok(())).unwrap();
    assert_eq!(errno, libc::EBUSY as u32);
}

#[test]
fn ioctl_gets_and_sets_compress_immutable_and_append_flags() {
    use super::calls::{
        FLAG_APPEND, FLAG_COMPRESS, FLAG_IMMUTABLE, FSXATTR_LEN, GET_FLAGS, GET_FSXATTR, SET_FLAGS,
        SET_FSXATTR, XFLAG_APPEND, XFLAG_IMMUTABLE,
    };
    use nxfs::engine::fs::{INODE_APPEND, INODE_COMPRESS, INODE_IMMUTABLE, S_IFIFO};

    let vol = batched_vol();
    let (file, dir, fifo) = {
        let mut guard = vol.write().unwrap();
        let v = guard.as_mut().unwrap();
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        let d = v.mkdir(root, b"d", 0o755).unwrap();
        let p = v.mknod(root, b"p", S_IFIFO | 0o600, 0).unwrap();
        (f, d, p)
    };
    let mut fs = test_nxfs(Arc::clone(&vol));

    let get_flags = |fs: &mut super::Nxfs<MemoryDisk>, ino| {
        let out = fs.ioctl_body((ino, 0), 0, GET_FLAGS, &[], 4).unwrap();
        u32::from_ne_bytes(out.try_into().unwrap())
    };
    let get_xflags = |fs: &mut super::Nxfs<MemoryDisk>, ino| {
        let out = fs
            .ioctl_body((ino, 0), 0, GET_FSXATTR, &[], FSXATTR_LEN as u32)
            .unwrap();
        assert!(out[4..].iter().all(|&b| b == 0));
        u32::from_ne_bytes(out[..4].try_into().unwrap())
    };
    let set_flags = |fs: &mut super::Nxfs<MemoryDisk>, ino, flags: u32| {
        fs.ioctl_body((ino, 0), 0, SET_FLAGS, &flags.to_ne_bytes(), 0)
    };
    let set_xflags = |fs: &mut super::Nxfs<MemoryDisk>, ino, xflags: u32, extra: u32| {
        let mut buf = vec![0u8; FSXATTR_LEN];
        buf[..4].copy_from_slice(&xflags.to_ne_bytes());
        buf[4..8].copy_from_slice(&extra.to_ne_bytes());
        fs.ioctl_body((ino, 0), 0, SET_FSXATTR, &buf, 0)
    };

    assert_eq!(get_flags(&mut fs, file.ino), 0);
    assert_eq!(get_xflags(&mut fs, file.ino), 0);

    // SET_FLAGS sets all three flags in one step.
    let all = FLAG_COMPRESS | FLAG_IMMUTABLE | FLAG_APPEND;
    set_flags(&mut fs, file.ino, all).unwrap();
    assert_eq!(get_flags(&mut fs, file.ino), all);
    assert_eq!(
        get_xflags(&mut fs, file.ino),
        XFLAG_IMMUTABLE | XFLAG_APPEND
    );
    assert_eq!(
        vol.read()
            .unwrap()
            .as_ref()
            .unwrap()
            .getattr_shared(file)
            .unwrap()
            .flags
            & (INODE_COMPRESS | INODE_IMMUTABLE | INODE_APPEND),
        INODE_COMPRESS | INODE_IMMUTABLE | INODE_APPEND
    );

    // SET_FSXATTR updates immutable/append while keeping INODE_COMPRESS.
    set_xflags(&mut fs, file.ino, XFLAG_IMMUTABLE, 0).unwrap();
    assert_eq!(get_flags(&mut fs, file.ino), FLAG_COMPRESS | FLAG_IMMUTABLE);
    assert_eq!(get_xflags(&mut fs, file.ino), XFLAG_IMMUTABLE);

    set_xflags(&mut fs, file.ino, 0, 0).unwrap();
    assert_eq!(get_flags(&mut fs, file.ino), FLAG_COMPRESS);
    assert_eq!(get_xflags(&mut fs, file.ino), 0);

    // Only root changes the two, on every kernel; the rest is not refused here.
    let as_user = |fs: &mut super::Nxfs<MemoryDisk>, flags: u32| {
        fs.ioctl_body((file.ino, 0), 1000, SET_FLAGS, &flags.to_ne_bytes(), 0)
    };
    set_flags(&mut fs, file.ino, FLAG_IMMUTABLE).unwrap();
    for flags in [0, FLAG_COMPRESS, FLAG_APPEND, FLAG_IMMUTABLE | FLAG_APPEND] {
        assert_eq!(as_user(&mut fs, flags), Err(libc::EPERM));
        assert_eq!(get_flags(&mut fs, file.ino), FLAG_IMMUTABLE);
    }
    set_flags(&mut fs, file.ino, 0).unwrap();
    assert_eq!(as_user(&mut fs, FLAG_COMPRESS), Ok(Vec::new()));
    assert_eq!(get_flags(&mut fs, file.ino), FLAG_COMPRESS);

    // Unsupported bits, non-zero fsxattr fields, short buffers and unknown cmds.
    assert_eq!(set_flags(&mut fs, file.ino, 0x40), Err(libc::EOPNOTSUPP));
    assert_eq!(set_xflags(&mut fs, file.ino, 0x1, 0), Err(libc::EOPNOTSUPP));
    assert_eq!(
        set_xflags(&mut fs, file.ino, XFLAG_IMMUTABLE, 1),
        Err(libc::EOPNOTSUPP)
    );
    assert_eq!(
        fs.ioctl_body((file.ino, 0), 0, GET_FLAGS, &[], 3),
        Err(libc::EINVAL)
    );
    assert_eq!(
        fs.ioctl_body((file.ino, 0), 0, GET_FSXATTR, &[], (FSXATTR_LEN - 1) as u32),
        Err(libc::EINVAL)
    );
    assert_eq!(
        fs.ioctl_body((file.ino, 0), 0, SET_FLAGS, &[0; 3], 0),
        Err(libc::EINVAL)
    );
    assert_eq!(
        fs.ioctl_body((file.ino, 0), 0, SET_FSXATTR, &[0; 4], 0),
        Err(libc::EINVAL)
    );
    assert_eq!(
        fs.ioctl_body((file.ino, 0), 0, 0x1234_5678, &[], 0),
        Err(libc::ENOTTY)
    );

    // Directories allow immutable and append-only, refuse compress.
    set_flags(&mut fs, dir.ino, FLAG_IMMUTABLE | FLAG_APPEND).unwrap();
    assert_eq!(get_flags(&mut fs, dir.ino), FLAG_IMMUTABLE | FLAG_APPEND);
    assert_eq!(get_xflags(&mut fs, dir.ino), XFLAG_IMMUTABLE | XFLAG_APPEND);
    assert_eq!(
        set_flags(&mut fs, dir.ino, FLAG_COMPRESS),
        Err(libc::EOPNOTSUPP)
    );
    assert_eq!(
        set_flags(&mut fs, dir.ino, FLAG_COMPRESS | FLAG_IMMUTABLE),
        Err(libc::EOPNOTSUPP)
    );
    set_xflags(&mut fs, dir.ino, XFLAG_APPEND, 0).unwrap();
    assert_eq!(get_flags(&mut fs, dir.ino), FLAG_APPEND);

    // Non-file, non-directory inodes refuse all flags, while 0 is a no-op.
    assert_eq!(set_flags(&mut fs, fifo.ino, 0), Ok(Vec::new()));
    assert_eq!(set_xflags(&mut fs, fifo.ino, 0, 0), Ok(Vec::new()));
    for flag in [FLAG_COMPRESS, FLAG_IMMUTABLE, FLAG_APPEND] {
        assert_eq!(set_flags(&mut fs, fifo.ino, flag), Err(libc::EOPNOTSUPP));
    }
    for xflag in [XFLAG_IMMUTABLE, XFLAG_APPEND] {
        assert_eq!(
            set_xflags(&mut fs, fifo.ino, xflag, 0),
            Err(libc::EOPNOTSUPP)
        );
    }
}

#[test]
fn protected_immutable_and_append_enforce_vfs_rules() {
    use super::calls::is_late_times;
    use super::protected::{
        check_create, check_fallocate, check_immutable_or_append, check_link, check_open,
        check_remove, check_rename, check_setattr,
    };
    use nxfs::engine::fs::{
        FALLOC_KEEP_SIZE, FALLOC_PUNCH_HOLE, FALLOC_ZERO_RANGE, INODE_APPEND, INODE_IMMUTABLE,
        RENAME_EXCHANGE, RENAME_NOREPLACE,
    };

    let mut v = Volume::format(MemoryDisk::new(4096), [1; 16], [2; 16], (1000, 0)).unwrap();
    let root = v.root().unwrap();
    let imm_file = v.create(root, b"imm_file", 0o644).unwrap();
    let app_file = v.create(root, b"app_file", 0o644).unwrap();
    let other = v.create(root, b"other", 0o644).unwrap();
    let imm_dir = v.mkdir(root, b"imm_dir", 0o755).unwrap();
    let imm_inside = v.create(imm_dir, b"inside", 0o644).unwrap();
    let _imm_sub = v.mkdir(imm_dir, b"sub", 0o755).unwrap();
    let app_dir = v.mkdir(root, b"app_dir", 0o755).unwrap();
    let _app_inside = v.create(app_dir, b"inside", 0o644).unwrap();
    let _app_sub = v.mkdir(app_dir, b"sub", 0o755).unwrap();
    let plain_dir = v.mkdir(root, b"plain_dir", 0o755).unwrap();

    v.set_file_flags(imm_file, INODE_IMMUTABLE, 0).unwrap();
    v.set_file_flags(imm_dir, INODE_IMMUTABLE, 0).unwrap();
    v.set_file_flags(app_file, INODE_APPEND, 0).unwrap();
    v.set_file_flags(app_dir, INODE_APPEND, 0).unwrap();

    // open
    assert_eq!(check_open(&v, imm_file, libc::O_RDONLY), Ok(()));
    for f in [
        libc::O_WRONLY,
        libc::O_RDWR,
        libc::O_WRONLY | libc::O_APPEND,
        libc::O_RDONLY | libc::O_TRUNC,
        libc::O_WRONLY | libc::O_TRUNC,
    ] {
        assert_eq!(check_open(&v, imm_file, f), Err(libc::EPERM), "imm {f:#x}");
    }
    for f in [
        libc::O_RDONLY,
        libc::O_WRONLY | libc::O_APPEND,
        libc::O_RDWR | libc::O_APPEND,
    ] {
        assert_eq!(check_open(&v, app_file, f), Ok(()), "app ok {f:#x}");
    }
    for f in [
        libc::O_WRONLY,
        libc::O_RDWR,
        libc::O_RDONLY | libc::O_TRUNC,
        libc::O_WRONLY | libc::O_APPEND | libc::O_TRUNC,
    ] {
        assert_eq!(check_open(&v, app_file, f), Err(libc::EPERM), "app {f:#x}");
    }

    // setattr and late_times
    let t = Some(TimeOrNow::SpecificTime(UNIX_EPOCH + Duration::from_secs(5)));
    let now = Some(TimeOrNow::Now);
    for r in [imm_file, imm_dir] {
        assert_eq!(
            check_setattr(&v, r, None, (None, None), None, (None, None)),
            Err(libc::EPERM)
        );
        assert_eq!(
            check_setattr(&v, r, Some(0o600), (None, None), None, (None, None)),
            Err(libc::EPERM)
        );
        assert_eq!(
            check_setattr(&v, r, None, (None, None), Some(0), (None, None)),
            Err(libc::EPERM)
        );
        assert_eq!(
            check_setattr(&v, r, None, (None, None), None, (now, now)),
            Err(libc::EPERM)
        );
    }
    for r in [app_file, app_dir] {
        assert!(check_setattr(&v, r, None, (None, None), None, (None, None)).is_ok());
        assert!(check_setattr(&v, r, None, (None, None), None, (now, now)).is_ok());
        assert_eq!(
            check_setattr(&v, r, Some(0o600), (None, None), None, (None, None)),
            Err(libc::EPERM)
        );
        assert_eq!(
            check_setattr(&v, r, None, (Some(1), None), None, (None, None)),
            Err(libc::EPERM)
        );
        assert_eq!(
            check_setattr(&v, r, None, (None, Some(1)), None, (None, None)),
            Err(libc::EPERM)
        );
        assert_eq!(
            check_setattr(&v, r, None, (None, None), Some(10), (None, None)),
            Err(libc::EPERM)
        );
        assert_eq!(
            check_setattr(&v, r, None, (None, None), None, (t, None)),
            Err(libc::EPERM)
        );
        assert_eq!(
            check_setattr(&v, r, None, (None, None), None, (None, t)),
            Err(libc::EPERM)
        );
    }
    assert!(is_late_times(
        true,
        None,
        (None, None),
        None,
        (None, t),
        None
    ));
    assert!(is_late_times(
        true,
        None,
        (None, None),
        None,
        (None, None),
        Some(UNIX_EPOCH)
    ));
    assert!(!is_late_times(true, None, (None, None), None, (t, t), None));
    assert!(!is_late_times(
        false,
        None,
        (None, None),
        None,
        (None, t),
        None
    ));
    assert!(!is_late_times(
        true,
        None,
        (None, None),
        Some(0),
        (None, t),
        None
    ));

    let at = |s| UNIX_EPOCH + Duration::from_secs(s);
    let is_now = |m, c| matches!(super::calls::asked_mtime(m, c), Some(TimeOrNow::Now));
    assert!(is_now(t, Some(at(5))) && is_now(now, None));
    assert!(!is_now(t, Some(at(6))) && !is_now(t, None) && !is_now(None, Some(at(5))));

    // xattrs / copy_file_range target
    for r in [imm_file, imm_dir, app_file, app_dir] {
        assert_eq!(check_immutable_or_append(&v, r), Err(libc::EPERM));
    }
    assert_eq!(check_immutable_or_append(&v, other), Ok(()));

    // fallocate
    for mode in [
        0,
        FALLOC_KEEP_SIZE as i32,
        (FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE) as i32,
        FALLOC_ZERO_RANGE as i32,
    ] {
        assert_eq!(check_fallocate(&v, imm_file, mode), Err(libc::EPERM));
    }
    assert_eq!(check_fallocate(&v, app_file, 0), Ok(()));
    assert_eq!(
        check_fallocate(&v, app_file, FALLOC_KEEP_SIZE as i32),
        Ok(())
    );
    for mode in [
        (FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE) as i32,
        FALLOC_ZERO_RANGE as i32,
        (FALLOC_ZERO_RANGE | FALLOC_KEEP_SIZE) as i32,
        0x40,
    ] {
        assert_eq!(check_fallocate(&v, app_file, mode), Err(libc::EPERM));
    }

    // create and link
    assert_eq!(check_create(&v, imm_dir), Err(libc::EPERM));
    assert_eq!(check_create(&v, app_dir), Ok(()));
    assert_eq!(check_link(&v, imm_file, root), Err(libc::EPERM));
    assert_eq!(check_link(&v, app_file, root), Err(libc::EPERM));
    assert_eq!(check_link(&v, other, imm_dir), Err(libc::EPERM));
    assert_eq!(check_link(&v, other, app_dir), Ok(()));
    // Unprotected file inside an immutable directory can still be opened for writing.
    assert_eq!(check_open(&v, imm_inside, libc::O_WRONLY), Ok(()));

    // unlink and rmdir: missing name is ENOENT before EPERM
    assert_eq!(check_remove(&v, imm_dir, b"missing"), Err(libc::ENOENT));
    assert_eq!(check_remove(&v, app_dir, b"missing"), Err(libc::ENOENT));
    assert_eq!(check_remove(&v, imm_dir, b"inside"), Err(libc::EPERM));
    assert_eq!(check_remove(&v, imm_dir, b"sub"), Err(libc::EPERM));
    assert_eq!(check_remove(&v, app_dir, b"inside"), Err(libc::EPERM));
    assert_eq!(check_remove(&v, app_dir, b"sub"), Err(libc::EPERM));
    for name in [&b"imm_file"[..], b"app_file", b"imm_dir", b"app_dir"] {
        assert_eq!(check_remove(&v, root, name), Err(libc::EPERM));
    }

    // rename and RENAME_EXCHANGE
    assert_eq!(
        check_rename(&v, imm_dir, b"missing", root, b"x", 0),
        Err(libc::ENOENT)
    );
    assert_eq!(
        check_rename(&v, root, b"other", imm_dir, b"missing", RENAME_EXCHANGE),
        Err(libc::ENOENT)
    );
    assert_eq!(
        check_rename(&v, root, b"other", root, b"imm_file", RENAME_NOREPLACE),
        Err(libc::EEXIST)
    );
    assert_eq!(
        check_rename(&v, imm_dir, b"inside", root, b"x", 0),
        Err(libc::EPERM)
    );
    assert_eq!(
        check_rename(&v, root, b"other", imm_dir, b"new", 0),
        Err(libc::EPERM)
    );
    assert_eq!(
        check_rename(&v, app_dir, b"inside", root, b"x", 0),
        Err(libc::EPERM)
    );
    assert_eq!(
        check_rename(&v, root, b"other", app_dir, b"inside", 0),
        Err(libc::EPERM)
    );
    assert_eq!(
        check_rename(&v, root, b"other", app_dir, b"inside", RENAME_EXCHANGE),
        Err(libc::EPERM)
    );
    for name in [&b"imm_file"[..], b"app_file", b"imm_dir", b"app_dir"] {
        assert_eq!(
            check_rename(&v, root, name, root, b"moved", 0),
            Err(libc::EPERM)
        );
        assert_eq!(
            check_rename(&v, root, b"other", root, name, 0),
            Err(libc::EPERM)
        );
        assert_eq!(
            check_rename(&v, root, b"other", root, name, RENAME_EXCHANGE),
            Err(libc::EPERM)
        );
    }
    // Moving into an append-only directory at a new name is allowed, and
    // check_rename reports the target's type for moved-directory tracking.
    assert_eq!(
        check_rename(&v, root, b"other", app_dir, b"new_entry", 0),
        Ok(((other, false), None))
    );
    assert_eq!(
        check_rename(&v, root, b"plain_dir", app_dir, b"new_dir", 0),
        Ok(((plain_dir, true), None))
    );

    // Clearing the flags restores full mutability.
    v.set_file_flags(imm_file, 0, INODE_IMMUTABLE).unwrap();
    v.set_file_flags(imm_dir, 0, INODE_IMMUTABLE).unwrap();
    v.set_file_flags(app_file, 0, INODE_APPEND).unwrap();
    v.set_file_flags(app_dir, 0, INODE_APPEND).unwrap();
    for r in [imm_file, app_file] {
        assert_eq!(check_open(&v, r, libc::O_WRONLY | libc::O_TRUNC), Ok(()));
        assert!(check_setattr(&v, r, Some(0o600), (None, None), Some(0), (t, t)).is_ok());
        assert_eq!(check_immutable_or_append(&v, r), Ok(()));
        assert_eq!(
            check_fallocate(&v, r, (FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE) as i32),
            Ok(())
        );
        assert_eq!(check_link(&v, r, root), Ok(()));
    }
    for d in [imm_dir, app_dir] {
        assert_eq!(check_create(&v, d), Ok(()));
        assert_eq!(check_remove(&v, d, b"inside"), Ok(()));
        assert_eq!(check_remove(&v, d, b"sub"), Ok(()));
    }
    assert_eq!(
        check_rename(&v, root, b"imm_file", root, b"moved", 0),
        Ok(((imm_file, false), None))
    );
}
