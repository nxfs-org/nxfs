// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Changes of extended attributes, and ACLs that come with the change they belong to.

use super::*;

const ENOENT: i32 = 2;
const EEXIST: i32 = 17;
const ENOSPC: i32 = 28;
const ENODATA: i32 = 61;

struct Mount {
    img: Box<TestImage>,
    nblocks: u64,
    fs: *mut NxfsK,
    clock: i64,
}

impl Mount {
    fn new(nblocks: usize) -> Self {
        let mut m = Self {
            img: Box::new(TestImage {
                disk: Mutex::new(formatted_disk(nblocks)),
            }),
            nblocks: nblocks as u64,
            fs: ptr::null_mut(),
            clock: 10_000,
        };
        m.mount();
        m
    }

    fn mount(&mut self) {
        let opts = rw_opts(NXFS_K_MNT_DEFER_RECLAIM, self.clock, 0);
        let dev = (&mut *self.img as *mut TestImage).cast();
        let rc = unsafe { nxfs_k_mount_ex(dev, self.nblocks, &opts, &mut self.fs) };
        assert_eq!(rc, 0);
    }

    fn remount(&mut self) {
        let t = self.tick();
        assert_eq!(unsafe { nxfs_k_umount_clean(self.fs, t, 0) }, 0);
        self.fs = ptr::null_mut();
        let mut v =
            Volume::mount(self.img.disk.lock().unwrap().clone(), false, (t as u64, 0)).unwrap();
        let rep = v.check();
        assert!(rep.ok(), "{:?}", rep.problems);
        self.mount();
    }

    fn tick(&mut self) -> i64 {
        self.clock += 1;
        self.clock
    }

    fn root(&self) -> u64 {
        let mut root = NxfsKAttr::default();
        assert_eq!(unsafe { nxfs_k_root(self.fs, &mut root) }, 0);
        root.ino
    }

    fn create(&mut self, name: &[u8]) -> Result<u64, i32> {
        let (t, root, mut a) = (self.tick(), self.root(), NxfsKAttr::default());
        let (n, len) = (name.as_ptr(), name.len());
        match unsafe { nxfs_k_create(self.fs, root, n, len, 0o640, 0, 0, t, 0, &mut a) } {
            0 => Ok(a.ino),
            rc => Err(rc),
        }
    }

    fn mkdir(&mut self, name: &[u8]) -> u64 {
        let (t, root, mut a) = (self.tick(), self.root(), NxfsKAttr::default());
        let (n, len) = (name.as_ptr(), name.len());
        let rc = unsafe { nxfs_k_mkdir(self.fs, root, n, len, 0o750, 0, 0, t, 0, &mut a) };
        assert_eq!(rc, 0);
        a.ino
    }

    fn exists(&self, name: &[u8]) -> bool {
        let mut a = NxfsKAttr::default();
        let (n, len) = (name.as_ptr(), name.len());
        match unsafe { nxfs_k_lookup(self.fs, self.root(), n, len, &mut a) } {
            0 => true,
            rc => {
                assert_eq!(rc, -ENOENT);
                false
            }
        }
    }

    fn chmod(&mut self, ino: u64, mode: u32) -> i32 {
        let t = self.tick();
        let req = NxfsKSetAttr {
            valid: NXFS_K_ATTR_MODE,
            mode,
            ..NxfsKSetAttr::default()
        };
        unsafe { nxfs_k_setattr(self.fs, ino, &req, t, 0, &mut NxfsKAttr::default()) }
    }

    fn mode(&self, ino: u64) -> u32 {
        let mut a = NxfsKAttr::default();
        assert_eq!(unsafe { nxfs_k_getattr(self.fs, ino, &mut a) }, 0);
        a.mode
    }

    fn acls(&mut self, access: Option<&[u8]>, default: Option<&[u8]>) -> i32 {
        let raw = |v: Option<&[u8]>| v.map_or((ptr::null(), 0), |v| (v.as_ptr(), v.len()));
        let ((a, alen), (d, dlen)) = (raw(access), raw(default));
        unsafe { nxfs_k_next_acls(self.fs, a, alen, d, dlen) }
    }

    fn next_xattrs(&mut self, items: &[(&[u8], &[u8])]) -> i32 {
        let raw: Vec<NxfsKXattr> = items
            .iter()
            .map(|(n, v)| NxfsKXattr {
                name: n.as_ptr(),
                name_len: n.len(),
                value: if v.is_empty() {
                    ptr::null()
                } else {
                    v.as_ptr()
                },
                value_len: v.len(),
            })
            .collect();
        let ptr = if raw.is_empty() {
            ptr::null()
        } else {
            raw.as_ptr()
        };
        unsafe { nxfs_k_next_xattrs(self.fs, ptr, raw.len()) }
    }

    fn mknod(&mut self, name: &[u8], mode: u32, rdev: u64) -> Result<u64, i32> {
        let (t, root, mut a) = (self.tick(), self.root(), NxfsKAttr::default());
        let (n, len) = (name.as_ptr(), name.len());
        match unsafe { nxfs_k_mknod(self.fs, root, n, len, mode, rdev, 0, 0, t, 0, &mut a) } {
            0 => Ok(a.ino),
            rc => Err(rc),
        }
    }

    fn symlink(&mut self, name: &[u8], target: &[u8]) -> Result<u64, i32> {
        let (t, root, mut a) = (self.tick(), self.root(), NxfsKAttr::default());
        let (n, nlen, tg, tlen) = (name.as_ptr(), name.len(), target.as_ptr(), target.len());
        match unsafe { nxfs_k_symlink(self.fs, root, n, nlen, tg, tlen, 0, 0, t, 0, &mut a) } {
            0 => Ok(a.ino),
            rc => Err(rc),
        }
    }

    fn readlink(&self, ino: u64, len: usize) -> Vec<u8> {
        let mut buf = vec![0u8; len];
        let got = unsafe { nxfs_k_readlink(self.fs, ino, buf.as_mut_ptr(), buf.len()) };
        buf.truncate(usize::try_from(got).unwrap());
        buf
    }

    fn set(&mut self, ino: u64, name: &[u8], value: &[u8], flags: u32) -> i32 {
        let t = self.tick();
        let (n, nlen, v, len) = (name.as_ptr(), name.len(), value.as_ptr(), value.len());
        unsafe { nxfs_k_setxattr(self.fs, ino, n, nlen, v, len, flags, t, 0) }
    }

    fn get(&self, ino: u64, name: &[u8]) -> Option<Vec<u8>> {
        let mut buf = vec![0; 65536];
        let (n, nlen) = (name.as_ptr(), name.len());
        let len = unsafe { nxfs_k_getxattr(self.fs, ino, n, nlen, buf.as_mut_ptr(), buf.len()) };
        if len == -ENODATA as isize {
            return None;
        }
        buf.truncate(usize::try_from(len).unwrap());
        Some(buf)
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        if !self.fs.is_null() {
            unsafe { nxfs_k_umount(self.fs) };
        }
    }
}

#[test]
fn xattr_changes() {
    let mut m = Mount::new(8192);
    let f = m.create(b"f").unwrap();
    for name in [&b"user.a"[..], b"trusted.a", b"security.a"] {
        assert_eq!(
            m.set(f, name, b"one", 2),
            -ENODATA,
            "replace what is not there"
        );
        assert_eq!(m.set(f, name, b"one", 1), 0);
        assert_eq!(m.set(f, name, b"two", 1), -EEXIST);
        assert_eq!(m.get(f, name).unwrap(), b"one");
        assert_eq!(m.set(f, name, b"", 2), 0);
        assert_eq!(m.get(f, name).unwrap(), b"");
        assert_eq!(m.set(f, name, b"three", 0), 0);
    }
    for name in [&b"nex.a"[..], b"system.a", ACL_ACCESS, b"a", b""] {
        assert!(m.set(f, name, b"x", 0) < 0, "{name:?}");
    }
    let big: Vec<u8> = (0..65536u32).map(|i| (i % 251) as u8).collect();
    assert_eq!(m.set(f, b"user.big", &big, 0), 0);
    let bigger = vec![0; nxfs::engine::fs::XATTR_VALUE_MAX + 1];
    assert!(m.set(f, b"user.bigger", &bigger, 0) < 0);
    m.remount();
    let f = m.create(b"f").map(|_| ()).unwrap_err();
    assert_eq!(f, -EEXIST);
    let f = lookup(m.fs, m.root(), b"f").ino;
    assert_eq!(m.get(f, b"user.a").unwrap(), b"three");
    assert_eq!(m.get(f, b"user.big").unwrap(), big);
    assert_eq!(m.get(f, b"user.bigger"), None);
}

#[test]
fn xattr_acls_come_with_the_change() {
    let mut m = Mount::new(8192);
    assert_eq!(m.acls(Some(b"access"), Some(b"default")), 0);
    let d = m.mkdir(b"d");
    assert_eq!(m.get(d, ACL_ACCESS).unwrap(), b"access");
    assert_eq!(m.get(d, ACL_DEFAULT).unwrap(), b"default");
    // Only for one change.
    let f = m.create(b"f").unwrap();
    assert_eq!(m.get(f, ACL_ACCESS), None);
    assert_eq!(m.get(f, ACL_DEFAULT), None);
    // Also if that one fails.
    assert_eq!(m.acls(Some(b"access"), None), 0);
    assert_eq!(m.create(b"f"), Err(-EEXIST));
    let g = m.create(b"g").unwrap();
    assert_eq!(m.get(g, ACL_ACCESS), None);

    // chmod: a new one, none given, and no more ACL, also where there is none.
    assert_eq!(m.acls(Some(b"narrow"), None), 0);
    assert_eq!(m.chmod(d, 0o700), 0);
    assert_eq!(m.mode(d) & 0o7777, 0o700);
    assert_eq!(m.get(d, ACL_ACCESS).unwrap(), b"narrow");
    assert_eq!(m.get(d, ACL_DEFAULT).unwrap(), b"default");
    assert_eq!(m.chmod(d, 0o711), 0);
    assert_eq!(m.get(d, ACL_ACCESS).unwrap(), b"narrow");
    m.remount();
    let d = lookup(m.fs, m.root(), b"d").ino;
    for _ in 0..2 {
        assert_eq!(m.acls(Some(b""), Some(b"")), 0);
        assert_eq!(m.chmod(d, 0o755), 0);
        assert_eq!(m.get(d, ACL_ACCESS), None);
        assert_eq!(m.get(d, ACL_DEFAULT), None);
    }
    assert_eq!(m.mode(d) & 0o7777, 0o755);
    m.remount();
}

/// Until the volume is full: then there is no file without its ACL.
#[test]
fn xattr_acls_need_space() {
    let acl = [0x5a; 60000];
    let mut m = Mount::new(8192);
    let full = (0..10_000).find(|i| {
        let name = format!("s{i}");
        assert_eq!(m.acls(Some(&acl), None), 0);
        let made = m.create(name.as_bytes());
        let Err(rc) = made else { return false };
        assert_eq!(rc, -ENOSPC);
        assert!(!m.exists(name.as_bytes()));
        true
    });
    assert!(full.is_some_and(|n| n > 50), "{full:?}");
    m.remount();
}

/// The shim sets `NXFS_CALL_CHARGE` (80) blocks aside for a call.
#[test]
fn xattr_changes_keep_within_the_charge_of_a_call() {
    let mut m = Mount::new(32768);
    for i in 0..3000 {
        m.create(format!("f{i}").as_bytes()).unwrap();
    }
    m.remount();
    let f = lookup(m.fs, m.root(), b"f1500").ino;
    let most = [0x77; 65536];
    let mut before = unsafe { nxfs_k_room(m.fs) };
    let mut used = |m: &Mount, what: &str| {
        let now = unsafe { nxfs_k_room(m.fs) };
        assert!(now + 80 >= before, "{what}: {}", before - now);
        before = now;
    };
    assert_eq!(m.set(f, b"user.big", &most, 0), 0);
    used(&m, "new");
    assert_eq!(m.set(f, b"user.big", &most, 0), 0);
    used(&m, "replaced");
    assert_eq!(m.acls(Some(&most), Some(&most)), 0);
    m.mkdir(b"d");
    used(&m, "directory with ACLs");
    assert_eq!(m.acls(Some(&most), Some(&most)), 0);
    assert_eq!(m.chmod(f, 0o600), 0);
    used(&m, "chmod");
}

/// A name that cannot be set cannot be removed either, whoever made it.
#[test]
fn xattr_of_no_known_kind_stays() {
    let mut m = Mount::new(4096);
    let ino = m.create(b"f").unwrap();
    let v = unsafe { &mut (*m.fs).volume };
    let f = v.inode_ref(ino).unwrap();
    for name in [&b"other.x"[..], b"user.x"] {
        v.set_xattr(f, name, b"value", 0).unwrap();
    }
    let remove = |name: &[u8]| unsafe {
        nxfs_k_removexattr(m.fs, ino, name.as_ptr(), name.len(), 20_000, 0)
    };
    assert_eq!((remove(b"other.x"), remove(b"user.x")), (-95, 0));
    let v = unsafe { &mut (*m.fs).volume };
    assert_eq!(v.list_xattr(f).unwrap(), [b"other.x"]);
}

/// The list has the length that was asked for before, it is right in a buffer of
/// exactly that length, and nothing is written behind a shorter one.
#[test]
fn xattr_lists_fit_the_buffer_exactly() {
    let mut m = Mount::new(4096);
    let ino = m.create(b"f").unwrap();
    let list = |fs, len: usize, trusted| {
        let mut buf = vec![0xAA_u8; len + 8];
        let got = unsafe { nxfs_k_listxattr(fs, ino, buf.as_mut_ptr(), len, trusted) };
        assert_eq!(buf[len..], [0xAA; 8]);
        (got, buf)
    };
    assert_eq!(list(m.fs, 0, 1).0, 0);
    assert_eq!(list(m.fs, 10, 1).0, 0);
    for name in [&b"user.first"[..], b"trusted.t", b"security.s", b"user.b"] {
        assert_eq!(m.set(ino, name, b"value", 0), 0);
    }
    for (trusted, count, len) in [(0, 3, 11 + 11 + 7), (1, 4, 11 + 10 + 11 + 7)] {
        assert_eq!(list(m.fs, 0, trusted).0, len as isize);
        for short in 1..len {
            assert_eq!(list(m.fs, short, trusted).0, -34, "{short}");
        }
        for size in [len, len + 1, 65_536] {
            let (got, buf) = list(m.fs, size, trusted);
            assert_eq!(got, len as isize);
            assert_eq!(buf[len - 1], 0);
            let names: Vec<_> = buf[..len - 1].split(|&c| c == 0).collect();
            assert_eq!(names.len(), count);
            assert!(names.contains(&&b"user.first"[..]) && names.contains(&&b"user.b"[..]));
            assert_eq!(names.contains(&&b"trusted.t"[..]), trusted == 1);
        }
    }
}

/// After a shutdown nothing changes any more. A new mount has the calls before it, or
/// only those before the last commit.
#[test]
fn a_shutdown_keeps_or_drops_the_open_batch() {
    for commit in [true, false] {
        let mut m = Mount::new(4096);
        m.create(b"old").unwrap();
        assert_eq!(unsafe { nxfs_k_commit_batch(m.fs, 20_000, 0) }, 0);
        m.create(b"new").unwrap();
        assert_eq!(unsafe { nxfs_k_shut_down(m.fs, commit, 20_001, 0) }, 0);
        assert_eq!(unsafe { nxfs_k_is_aborted(m.fs) }, 1);
        assert_eq!(m.create(b"more"), Err(-EIO));
        assert_eq!(m.exists(b"new"), commit);
        assert_eq!(unsafe { nxfs_k_umount_clean(m.fs, 20_002, 0) }, -EIO);
        m.fs = ptr::null_mut();
        m.mount();
        assert!(m.exists(b"old") && !m.exists(b"more"));
        assert_eq!(m.exists(b"new"), commit);
        m.create(b"more").unwrap();
    }
}

/// Without the mount option no commit tells the device anything. A trim does, in both cases.
#[test]
fn discards_follow_the_mount_option_and_trim_works_without_it() {
    let calls = || WRITE_HOOK.with(|s| core::mem::take(&mut s.borrow_mut().discard_calls));
    reset_write_hook();
    let mut m = Mount::new(4096);
    let mut told = [(0, 0); 4];
    let flags = [
        0,
        NXFS_K_MNT_DISCARD,
        0,
        NXFS_K_MNT_DISCARD | NXFS_K_MNT_SYNC,
    ];
    for (round, more) in flags.into_iter().enumerate() {
        let t = m.tick();
        let opts = rw_opts(NXFS_K_MNT_DEFER_RECLAIM | more, t, 0);
        assert_eq!(unsafe { nxfs_k_remount(m.fs, &opts) }, 0);
        for i in 0..12 {
            let t = m.tick();
            m.create(format!("{round}-{i}").as_bytes()).unwrap();
            assert_eq!(unsafe { nxfs_k_commit_batch(m.fs, t, 0) }, 0);
        }
        let by_commits = calls();
        let mut left = u64::MAX;
        while left > 0 {
            let before = left;
            assert_eq!(unsafe { nxfs_k_discard_some(m.fs, 2, &mut left) }, 0);
            assert!(
                left < before && WRITE_HOOK.with(|s| s.borrow().discard_calls) > 0 || left == 0
            );
        }
        told[round] = (by_commits, calls());
    }
    // Not at all, after the commits, and by them when each call commits.
    assert!(told[0] == (0, 0) && told[2] == (0, 0), "{told:?}");
    assert!(told[1].0 == 0 && told[1].1 > 0 && told[3].0 > 0, "{told:?}");

    let (mut at, mut all) = (0, 0);
    while at < 4096 {
        let (mut next, mut blocks) = (0, 0);
        let rc = unsafe { nxfs_k_trim(m.fs, at, 4096, 1, &mut next, &mut blocks) };
        assert_eq!(rc, 0);
        assert!(next > at);
        (at, all) = (next, all + blocks);
    }
    assert!(calls() > 0 && all > 2000 && all < 4096, "{all}");
    m.remount();
    assert!(m.exists(b"0-0") && m.exists(b"2-11"));

    let (mut next, mut blocks) = (0, 0);
    WRITE_HOOK.with(|s| s.borrow_mut().fail_discard_err = Some(-5));
    let rc = unsafe { nxfs_k_trim(m.fs, 0, 4096, 1, &mut next, &mut blocks) };
    assert_eq!(rc, -EIO);
    reset_write_hook();
    // (The device refused a hint: nothing is wrong with the volume.)
    m.create(b"after").unwrap();
    assert_eq!(unsafe { nxfs_k_shut_down(m.fs, false, 40_000, 0) }, 0);
    let rc = unsafe { nxfs_k_trim(m.fs, 0, 4096, 1, &mut next, &mut blocks) };
    assert_eq!(rc, -EIO);
}

/// `remount,rw` of a mount that is writable already works with changes that are
/// not committed yet, and `remount,ro` commits them.
#[test]
fn remount_works_while_a_batch_is_open() {
    let mut m = Mount::new(4096);
    m.create(b"f").unwrap();
    let opts = |flags| NxfsKMountOpts {
        flags,
        max_dirty_nodes: 1024,
        now_sec: 30_000,
        now_nsec: 0,
        cache_mib: 0,
        subvol: ptr::null(),
    };
    for flags in [
        NXFS_K_MNT_DEFER_RECLAIM,
        NXFS_K_MNT_RDONLY,
        NXFS_K_MNT_DEFER_RECLAIM,
    ] {
        assert_eq!(unsafe { nxfs_k_remount(m.fs, &opts(flags)) }, 0, "{flags}");
        assert!(m.exists(b"f"));
    }
}

/// `O_TMPFILE`: pinned from the start, with the ACL and the label of its creation, and
/// deleted by the release unless it got a name.
#[test]
fn an_unnamed_file_is_pinned_until_it_has_a_name() {
    let mut m = Mount::new(4096);
    let root = m.root();
    for named in [false, true] {
        assert_eq!(m.acls(Some(b"acl"), None), 0);
        assert_eq!(m.next_xattrs(&[(SELINUX, b"label")]), 0);
        let (t, mut a) = (m.tick(), NxfsKAttr::default());
        let rc = unsafe { nxfs_k_create(m.fs, root, ptr::null(), 0, 0o600, 7, 8, t, 0, &mut a) };
        assert_eq!(rc, 0);
        assert_eq!((a.nlink, a.uid, a.gid, a.mode & 0o777), (0, 7, 8, 0o600));
        assert_eq!(m.get(a.ino, ACL_ACCESS).unwrap(), b"acl");
        assert_eq!(m.get(a.ino, SELINUX).unwrap(), b"label");
        assert_eq!(unsafe { nxfs_k_commit_batch(m.fs, t, 0) }, 0);

        let link = |unnamed| {
            let (t, mut a2) = (t + 1, NxfsKAttr::default());
            let (name, len) = (b"name".as_ptr(), 4);
            let rc = unsafe { nxfs_k_link(m.fs, a.ino, root, name, len, unnamed, t, 0, &mut a2) };
            (rc, a2.nlink)
        };
        assert_eq!(link(false).0, -ENOENT);
        if named {
            assert_eq!(link(true), (0, 1));
        }
        assert_eq!(unsafe { nxfs_k_release_pin(m.fs, a.ino, t + 2, 0) }, 0);
        assert_eq!(unsafe { nxfs_k_commit_batch(m.fs, t + 3, 0) }, 0);
        let mut more = 1;
        while more != 0 {
            let rc = unsafe { nxfs_k_reclaim_step(m.fs, 100, 0, t + 3, 0, &mut more) };
            assert_eq!(rc, 0);
        }
        assert_eq!(m.exists(b"name"), named);
        let mut now = NxfsKAttr::default();
        let rc = unsafe { nxfs_k_getattr(m.fs, a.ino, &mut now) };
        assert_eq!(rc, if named { 0 } else { -ENOENT });
        m.remount();
        assert_eq!(m.exists(b"name"), named);
    }
}

#[test]
fn a_whiteout_has_an_owner_and_a_label() {
    let mut m = Mount::new(4096);
    let root = m.root();
    let f = m.create(b"f").unwrap();
    m.create(b"there").unwrap();
    let rename = |m: &mut Mount, to: &[u8], flags| {
        let label = m.next_xattrs(&[(SELINUX, b"label")]);
        assert_eq!(label, 0);
        let (from, to, len) = (b"f".as_ptr(), to.as_ptr(), to.len());
        let t = m.tick();
        unsafe { nxfs_k_rename(m.fs, root, from, 1, root, to, len, flags, 7, 8, t, 0) }
    };
    let noreplace = NXFS_K_RENAME_WHITEOUT | NXFS_K_RENAME_NOREPLACE;
    assert_eq!(rename(&mut m, b"there", noreplace), -EEXIST);
    assert_eq!(rename(&mut m, b"g", NXFS_K_RENAME_WHITEOUT), 0);
    let lookup = |m: &Mount, name: &[u8]| {
        let mut a = NxfsKAttr::default();
        let rc = unsafe { nxfs_k_lookup(m.fs, root, name.as_ptr(), name.len(), &mut a) };
        assert_eq!(rc, 0);
        a
    };
    assert_eq!(lookup(&m, b"g").ino, f);
    assert_eq!(m.get(f, SELINUX), None);
    let w = lookup(&m, b"f");
    assert_eq!((w.mode, w.rdev, w.uid, w.gid), (0o020_000, 0, 7, 8));
    assert_eq!(m.get(w.ino, SELINUX).unwrap(), b"label");
    // A rename without a whiteout drops what was meant for one.
    assert_eq!(rename(&mut m, b"h", 0), 0);
    let plain = m.create(b"plain").unwrap();
    assert_eq!(m.get(plain, SELINUX), None);
}

const SELINUX: &[u8] = b"security.selinux";
const SMACK64: &[u8] = b"security.SMACK64";
const SMACK_TX: &[u8] = b"security.SMACK64TRANSMUTE";

#[test]
fn xattr_security_labels_come_with_creation_of_all_types() {
    use nxfs::engine::fs::{S_IFBLK, S_IFCHR, S_IFIFO, S_IFSOCK};

    let mut m = Mount::new(8192);
    let sel_val = b"system_u:object_r:user_home_t:s0\0";
    let smack_val = b"System";
    let long_target = vec![b'T'; 4095];

    // Regular file with ACL and SELinux label.
    assert_eq!(m.acls(Some(b"f-acl"), None), 0);
    assert_eq!(m.next_xattrs(&[(SELINUX, sel_val)]), 0);
    let f = m.create(b"reg").unwrap();
    assert_eq!(m.get(f, ACL_ACCESS).unwrap(), b"f-acl");
    assert_eq!(m.get(f, SELINUX).unwrap(), sel_val);

    // Single-use staging: next creation gets neither ACL nor security label.
    let plain = m.create(b"plain").unwrap();
    assert_eq!(m.get(plain, ACL_ACCESS), None);
    assert_eq!(m.get(plain, SELINUX), None);

    // Failed creation drops staged ACL and security xattrs.
    assert_eq!(m.acls(Some(b"drop"), None), 0);
    assert_eq!(m.next_xattrs(&[(SELINUX, b"drop")]), 0);
    assert_eq!(m.create(b"plain"), Err(-EEXIST));
    let after_fail = m.create(b"after_fail").unwrap();
    assert_eq!(m.get(after_fail, ACL_ACCESS), None);
    assert_eq!(m.get(after_fail, SELINUX), None);

    // Directory with access + default ACLs and multiple Smack labels.
    assert_eq!(m.acls(Some(b"d-acc"), Some(b"d-def")), 0);
    assert_eq!(
        m.next_xattrs(&[(SMACK64, smack_val), (SMACK_TX, b"TRUE")]),
        0
    );
    let d = m.mkdir(b"dir");
    assert_eq!(m.get(d, ACL_ACCESS).unwrap(), b"d-acc");
    assert_eq!(m.get(d, ACL_DEFAULT).unwrap(), b"d-def");
    assert_eq!(m.get(d, SMACK64).unwrap(), smack_val);
    assert_eq!(m.get(d, SMACK_TX).unwrap(), b"TRUE");

    // Special files: char device, block device, FIFO, socket.
    let specials = [
        (&b"chr"[..], S_IFCHR | 0o660, 0x0501u64),
        (b"blk", S_IFBLK | 0o600, 0x0801),
        (b"fifo", S_IFIFO | 0o640, 0),
        (b"sock", S_IFSOCK | 0o660, 0),
    ];
    for (name, mode, rdev) in specials {
        assert_eq!(m.acls(Some(b"s-acl"), None), 0);
        assert_eq!(m.next_xattrs(&[(SELINUX, sel_val)]), 0);
        let ino = m.mknod(name, mode, rdev).unwrap();
        assert_eq!(m.get(ino, ACL_ACCESS).unwrap(), b"s-acl");
        assert_eq!(m.get(ino, SELINUX).unwrap(), sel_val);
    }

    // Short (inline) and 4095-byte (extent-backed) symlinks with labels.
    assert_eq!(
        m.next_xattrs(&[(SELINUX, sel_val), (SMACK64, smack_val)]),
        0
    );
    let s_short = m.symlink(b"sym_short", b"reg").unwrap();
    assert_eq!(m.readlink(s_short, 16), b"reg");
    assert_eq!(m.get(s_short, SELINUX).unwrap(), sel_val);
    assert_eq!(m.get(s_short, SMACK64).unwrap(), smack_val);

    assert_eq!(
        m.next_xattrs(&[(SELINUX, sel_val), (SMACK64, smack_val)]),
        0
    );
    let s_long = m.symlink(b"sym_long", &long_target).unwrap();
    assert_eq!(m.readlink(s_long, 4096), long_target);
    assert_eq!(m.get(s_long, SELINUX).unwrap(), sel_val);
    assert_eq!(m.get(s_long, SMACK64).unwrap(), smack_val);

    // Empty value is accepted.
    assert_eq!(m.next_xattrs(&[(SELINUX, b"")]), 0);
    let emp = m.create(b"empty_lbl").unwrap();
    assert_eq!(m.get(emp, SELINUX).unwrap(), b"");

    // Non-security and malformed names/counts are rejected.
    for bad in [
        &b"user.a"[..],
        b"trusted.a",
        b"nex.a",
        b"system.a",
        b"security.",
    ] {
        assert_eq!(m.next_xattrs(&[(bad, b"v")]), -95, "{bad:?}");
    }
    assert_eq!(m.next_xattrs(&[(b"security.a\0b", b"v")]), -EINVAL);
    let too_long_name = [b'x'; MAX_NAME + 1];
    assert_eq!(m.next_xattrs(&[(&too_long_name, b"v")]), -E2BIG);
    let too_many: Vec<(&[u8], &[u8])> = vec![(SELINUX, b"v"); MAX_NEXT_XATTRS + 1];
    assert_eq!(m.next_xattrs(&too_many), -EINVAL);

    // Verify zero-count clears any previously staged list.
    assert_eq!(m.next_xattrs(&[(SELINUX, sel_val)]), 0);
    assert_eq!(m.next_xattrs(&[]), 0);
    let cleared = m.create(b"cleared").unwrap();
    assert_eq!(m.get(cleared, SELINUX), None);

    m.remount();
    let root = m.root();
    assert_eq!(
        m.get(lookup(m.fs, root, b"reg").ino, SELINUX).unwrap(),
        sel_val
    );
    assert_eq!(
        m.get(lookup(m.fs, root, b"dir").ino, SMACK_TX).unwrap(),
        b"TRUE"
    );
    assert_eq!(
        m.get(lookup(m.fs, root, b"sym_long").ino, SELINUX).unwrap(),
        sel_val
    );
    assert_eq!(
        m.get(lookup(m.fs, root, b"fifo").ino, SELINUX).unwrap(),
        sel_val
    );
    assert_eq!(
        m.get(lookup(m.fs, root, b"empty_lbl").ino, SELINUX)
            .unwrap(),
        b""
    );
}

#[test]
fn xattr_security_label_needs_space_and_leaves_no_unlabeled_file() {
    use nxfs::engine::fs::S_IFIFO;

    let big_lbl = [0x42u8; 60_000];
    let long_target = vec![b'P'; 4095];
    let mut m = Mount::new(8192);
    let full = (0..10_000).find(|i| {
        let name = format!("n{i}");
        let nb = name.as_bytes();
        assert_eq!(m.next_xattrs(&[(SELINUX, &big_lbl)]), 0);
        let made = match i % 3 {
            0 => m.create(nb),
            1 => m.mknod(nb, S_IFIFO | 0o640, 0),
            _ => m.symlink(nb, &long_target),
        };
        let Err(rc) = made else { return false };
        assert_eq!(rc, -ENOSPC);
        assert!(!m.exists(nb));
        true
    });
    assert!(full.is_some_and(|n| n > 50), "{full:?}");
    m.remount();
}

#[test]
fn xattr_security_label_crash_at_every_device_write() {
    use nxfs::engine::fs::S_IFIFO;

    let sel_val = b"system_u:object_r:tmp_t:s0\0";
    let smack_val = b"App";
    let long_target = vec![b'C'; 4095];

    for sync_mode in [false, true] {
        reset_write_hook();
        let base = formatted_disk(4096);
        let nblocks = base.total_blocks();
        let mut img = Box::new(TestImage {
            disk: Mutex::new(base.clone()),
        });
        let flags = NXFS_K_MNT_DEFER_RECLAIM | if sync_mode { NXFS_K_MNT_SYNC } else { 0 };
        let opts = rw_opts(flags, 20_000, 0);
        let mut fs = ptr::null_mut();
        let dev = (&mut *img as *mut TestImage).cast();
        assert_eq!(unsafe { nxfs_k_mount_ex(dev, nblocks, &opts, &mut fs) }, 0);
        WRITE_HOOK.with(|s| s.borrow_mut().record_writes = true);

        let mut m = Mount {
            img,
            nblocks,
            fs,
            clock: 20_000,
        };
        assert_eq!(m.acls(Some(b"r-acl"), None), 0);
        assert_eq!(m.next_xattrs(&[(SELINUX, sel_val)]), 0);
        let _ = m.create(b"reg").unwrap();

        assert_eq!(m.acls(Some(b"d-acl"), Some(b"d-def")), 0);
        assert_eq!(
            m.next_xattrs(&[(SMACK64, smack_val), (SMACK_TX, b"TRUE")]),
            0
        );
        let _ = m.mkdir(b"dir");

        assert_eq!(m.next_xattrs(&[(SELINUX, sel_val)]), 0);
        let _ = m.mknod(b"fifo", S_IFIFO | 0o640, 0).unwrap();

        assert_eq!(m.next_xattrs(&[(SELINUX, sel_val)]), 0);
        let _ = m.symlink(b"s_short", b"reg").unwrap();

        assert_eq!(
            m.next_xattrs(&[(SELINUX, sel_val), (SMACK64, smack_val)]),
            0
        );
        let _ = m.symlink(b"s_long", &long_target).unwrap();

        let t = m.tick();
        assert_eq!(unsafe { nxfs_k_umount_clean(m.fs, t, 0) }, 0);
        m.fs = ptr::null_mut();

        let log = WRITE_HOOK.with(|s| {
            let mut st = s.borrow_mut();
            st.record_writes = false;
            core::mem::take(&mut st.write_log)
        });
        assert!(log.len() >= 10, "expected >=10 writes, got {}", log.len());

        let mut replay = base;
        for (step, rec) in log.iter().enumerate() {
            match rec {
                WriteRecord::Block(b, data) => replay.write_block(*b, data).unwrap(),
                WriteRecord::Blocks(b, data) => replay.write_blocks(*b, data).unwrap(),
                WriteRecord::Flush => replay.flush().unwrap(),
            }
            let mut cimg = Box::new(TestImage {
                disk: Mutex::new(replay.clone()),
            });
            let cfs = unsafe { mount(&mut cimg, nblocks) };
            let cm = Mount {
                img: cimg,
                nblocks,
                fs: cfs,
                clock: 30_000,
            };
            let croot = cm.root();
            let check_opt = |name: &[u8]| -> Option<u64> {
                let mut a = NxfsKAttr::default();
                match unsafe { nxfs_k_lookup(cm.fs, croot, name.as_ptr(), name.len(), &mut a) } {
                    0 => Some(a.ino),
                    rc => {
                        assert_eq!(rc, -ENOENT, "sync={sync_mode} step={step} {name:?}");
                        None
                    }
                }
            };
            if let Some(ino) = check_opt(b"reg") {
                assert_eq!(cm.get(ino, ACL_ACCESS).as_deref(), Some(&b"r-acl"[..]));
                assert_eq!(cm.get(ino, SELINUX).as_deref(), Some(&sel_val[..]));
            }
            if let Some(ino) = check_opt(b"dir") {
                assert_eq!(cm.get(ino, ACL_ACCESS).as_deref(), Some(&b"d-acl"[..]));
                assert_eq!(cm.get(ino, ACL_DEFAULT).as_deref(), Some(&b"d-def"[..]));
                assert_eq!(cm.get(ino, SMACK64).as_deref(), Some(&smack_val[..]));
                assert_eq!(cm.get(ino, SMACK_TX).as_deref(), Some(&b"TRUE"[..]));
            }
            if let Some(ino) = check_opt(b"fifo") {
                assert_eq!(cm.get(ino, SELINUX).as_deref(), Some(&sel_val[..]));
            }
            if let Some(ino) = check_opt(b"s_short") {
                assert_eq!(cm.readlink(ino, 16), b"reg");
                assert_eq!(cm.get(ino, SELINUX).as_deref(), Some(&sel_val[..]));
            }
            if let Some(ino) = check_opt(b"s_long") {
                assert_eq!(cm.readlink(ino, 4096), long_target);
                assert_eq!(cm.get(ino, SELINUX).as_deref(), Some(&sel_val[..]));
                assert_eq!(cm.get(ino, SMACK64).as_deref(), Some(&smack_val[..]));
            }
            drop(cm);
            let mut v = Volume::mount(replay.clone(), false, (90_000, 0)).unwrap();
            let rep = v.check();
            assert!(rep.ok(), "sync={sync_mode} step={step}: {:?}", rep.problems);
        }
    }
}

#[test]
fn xattr_security_labels_keep_within_call_charge() {
    let mut m = Mount::new(32768);
    for i in 0..3000 {
        m.create(format!("f{i}").as_bytes()).unwrap();
    }
    m.remount();
    let most = [0x77; 65536];
    let sel_val = b"system_u:object_r:user_home_t:s0\0";
    let long_target = vec![b'Z'; 4095];
    let mut before = unsafe { nxfs_k_room(m.fs) };
    let mut used = |m: &Mount, what: &str| {
        let now = unsafe { nxfs_k_room(m.fs) };
        assert!(now + 80 >= before, "{what}: {}", before - now);
        before = now;
    };
    assert_eq!(m.acls(Some(&most), Some(&most)), 0);
    assert_eq!(m.next_xattrs(&[(SELINUX, sel_val), (SMACK64, b"App")]), 0);
    let _ = m.mkdir(b"d_lbl");
    used(&m, "dir with ACLs and security labels");
    assert_eq!(m.next_xattrs(&[(SELINUX, sel_val)]), 0);
    let _ = m.symlink(b"s_lbl", &long_target).unwrap();
    used(&m, "long symlink with security label");
}
