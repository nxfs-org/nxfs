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
