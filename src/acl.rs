// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! POSIX ACLs for the FUSE frontend.
//!
//! With `FUSE_POSIX_ACL` the kernel enforces ACLs, but the daemon keeps them:
//! it stores the `system.posix_acl_*` xattrs, keeps the file mode in step
//! with the access ACL, rewrites the ACL on chmod and applies a directory's
//! default ACL to new entries. The kernel does all of this itself for a
//! native filesystem (and for the NXFS kernel module); these are ports of
//! its `posix_acl_valid`, `posix_acl_equiv_mode`, `__posix_acl_chmod` and
//! `posix_acl_create_masq` (fs/posix_acl.c), on the xattr form.

use std::vec::Vec;

/// The access ACL xattr.
pub const ACCESS: &[u8] = b"system.posix_acl_access";
/// The default ACL xattr (directories only).
pub const DEFAULT: &[u8] = b"system.posix_acl_default";

const VERSION: u32 = 2;
const HEADER_LEN: usize = 4;
const ENTRY_LEN: usize = 8;

const USER_OBJ: u16 = 0x01;
const USER: u16 = 0x02;
const GROUP_OBJ: u16 = 0x04;
const GROUP: u16 = 0x08;
const MASK: u16 = 0x10;
const OTHER: u16 = 0x20;

const RWX: u16 = 0o7;
const S_IRWXUGO: u32 = 0o777;
const S_IRWXG: u32 = 0o070;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Entry {
    tag: u16,
    perm: u16,
    id: u32,
}

/// A parsed, valid ACL in xattr order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Acl(Vec<Entry>);

impl Acl {
    /// Parse and validate an ACL xattr value. `EINVAL` for anything the
    /// kernel would not accept.
    pub fn parse(b: &[u8]) -> Result<Acl, i32> {
        if b.len() < HEADER_LEN || !(b.len() - HEADER_LEN).is_multiple_of(ENTRY_LEN) {
            return Err(libc::EINVAL);
        }
        if u32::from_le_bytes([b[0], b[1], b[2], b[3]]) != VERSION {
            return Err(libc::EOPNOTSUPP);
        }
        let entries = b[HEADER_LEN..]
            .as_chunks::<ENTRY_LEN>()
            .0
            .iter()
            .map(|c| Entry {
                tag: u16::from_le_bytes([c[0], c[1]]),
                perm: u16::from_le_bytes([c[2], c[3]]),
                id: u32::from_le_bytes([c[4], c[5], c[6], c[7]]),
            })
            .collect();
        let acl = Acl(entries);
        if acl.valid() {
            Ok(acl)
        } else {
            Err(libc::EINVAL)
        }
    }

    /// The xattr form.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER_LEN + self.0.len() * ENTRY_LEN);
        out.extend_from_slice(&VERSION.to_le_bytes());
        for e in &self.0 {
            out.extend_from_slice(&e.tag.to_le_bytes());
            out.extend_from_slice(&e.perm.to_le_bytes());
            out.extend_from_slice(&e.id.to_le_bytes());
        }
        out
    }

    /// True for an ACL with no entries (`setfacl -k` style values).
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// `posix_acl_valid`: one owner, group and other entry, in order, a mask
    /// when there are named entries, permissions within rwx.
    fn valid(&self) -> bool {
        if self.0.is_empty() {
            return true;
        }
        // States: expecting USER_OBJ, then USER*, GROUP_OBJ, GROUP*, MASK?,
        // OTHER, then nothing.
        let mut state = USER_OBJ;
        let mut needs_mask = false;
        for e in &self.0 {
            if e.perm & !RWX != 0 {
                return false;
            }
            match e.tag {
                USER_OBJ if state == USER_OBJ => state = USER,
                USER if state == USER => needs_mask = true,
                GROUP_OBJ if state == USER => state = GROUP,
                GROUP if state == GROUP => needs_mask = true,
                MASK if state == GROUP => state = OTHER,
                OTHER if state == OTHER || (state == GROUP && !needs_mask) => state = 0,
                _ => return false,
            }
        }
        state == 0
    }

    /// `posix_acl_equiv_mode`: the permission bits the ACL implies (the
    /// mask stands for the group class), and whether the ACL says more than
    /// the mode can (named entries or a mask).
    pub fn equiv_mode(&self, mode: u32) -> (u32, bool) {
        let mut bits = 0u32;
        let mut not_equiv = false;
        for e in &self.0 {
            let p = u32::from(e.perm & RWX);
            match e.tag {
                USER_OBJ => bits |= p << 6,
                GROUP_OBJ => bits |= p << 3,
                OTHER => bits |= p,
                MASK => {
                    bits = (bits & !S_IRWXG) | (p << 3);
                    not_equiv = true;
                }
                _ => not_equiv = true,
            }
        }
        ((mode & !S_IRWXUGO) | bits, not_equiv)
    }

    /// `__posix_acl_chmod`: carry a chmod into the ACL. The group class
    /// bits go to the mask when there is one, else to the owning group.
    pub fn chmod(&mut self, mode: u32) {
        let has_mask = self.0.iter().any(|e| e.tag == MASK);
        for e in &mut self.0 {
            match e.tag {
                USER_OBJ => e.perm = ((mode >> 6) & 0o7) as u16,
                OTHER => e.perm = (mode & 0o7) as u16,
                MASK => e.perm = ((mode >> 3) & 0o7) as u16,
                GROUP_OBJ if !has_mask => e.perm = ((mode >> 3) & 0o7) as u16,
                _ => {}
            }
        }
    }

    /// `posix_acl_create_masq`: a directory's default ACL applied to a new
    /// entry created with `mode` (umask not applied). Narrows both the ACL
    /// and the mode to what both allow; returns the new mode and whether
    /// the new entry needs an access ACL at all.
    pub fn create_masq(&mut self, mode: u32) -> (u32, bool) {
        let mut m = mode;
        let mut not_equiv = false;
        let mut group_obj = None;
        let mut mask_obj = None;
        for (i, e) in self.0.iter_mut().enumerate() {
            match e.tag {
                USER_OBJ => {
                    e.perm &= ((m >> 6) & 0o7) as u16;
                    m &= (u32::from(e.perm) << 6) | !0o700;
                }
                USER | GROUP => not_equiv = true,
                GROUP_OBJ => group_obj = Some(i),
                OTHER => {
                    e.perm &= (m & 0o7) as u16;
                    m &= u32::from(e.perm) | !0o007;
                }
                MASK => {
                    mask_obj = Some(i);
                    not_equiv = true;
                }
                _ => {}
            }
        }
        // A valid ACL has an owning group entry; the mask wins over it.
        if let Some(i) = mask_obj.or(group_obj) {
            let e = &mut self.0[i];
            e.perm &= ((m >> 3) & 0o7) as u16;
            m &= (u32::from(e.perm) << 3) | !S_IRWXG;
        }
        ((mode & !S_IRWXUGO) | (m & S_IRWXUGO), not_equiv)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acl(entries: &[(u16, u16, u32)]) -> Acl {
        Acl(entries
            .iter()
            .map(|&(tag, perm, id)| Entry { tag, perm, id })
            .collect())
    }

    const U: u32 = u32::MAX;

    #[test]
    fn parse_round_trip_and_reject() {
        let a = acl(&[
            (USER_OBJ, 7, U),
            (USER, 5, 1000),
            (GROUP_OBJ, 5, U),
            (MASK, 7, U),
            (OTHER, 0, U),
        ]);
        assert_eq!(Acl::parse(&a.encode()), Ok(a.clone()));
        // Truncated entry, bad version, named entry without a mask,
        // out-of-order entries, perm beyond rwx.
        let enc = a.encode();
        assert_eq!(Acl::parse(&enc[..enc.len() - 1]), Err(libc::EINVAL));
        let mut v1 = enc.clone();
        v1[0] = 1;
        assert_eq!(Acl::parse(&v1), Err(libc::EOPNOTSUPP));
        let no_mask = acl(&[
            (USER_OBJ, 7, U),
            (USER, 5, 1),
            (GROUP_OBJ, 5, U),
            (OTHER, 0, U),
        ]);
        assert_eq!(Acl::parse(&no_mask.encode()), Err(libc::EINVAL));
        let order = acl(&[(GROUP_OBJ, 5, U), (USER_OBJ, 7, U), (OTHER, 0, U)]);
        assert_eq!(Acl::parse(&order.encode()), Err(libc::EINVAL));
        let perm = acl(&[(USER_OBJ, 8, U), (GROUP_OBJ, 5, U), (OTHER, 0, U)]);
        assert_eq!(Acl::parse(&perm.encode()), Err(libc::EINVAL));
        // A header alone is an empty ACL.
        assert!(Acl::parse(&VERSION.to_le_bytes()).unwrap().is_empty());
    }

    #[test]
    fn equiv_mode_uses_mask_for_group_class() {
        let minimal = acl(&[(USER_OBJ, 6, U), (GROUP_OBJ, 4, U), (OTHER, 4, U)]);
        assert_eq!(minimal.equiv_mode(0o100_777), (0o100_644, false));
        let masked = acl(&[
            (USER_OBJ, 7, U),
            (USER, 7, 1000),
            (GROUP_OBJ, 5, U),
            (MASK, 6, U),
            (OTHER, 0, U),
        ]);
        // setfacl -m u:1000:rwx on a 0750 file: group bits show the mask.
        assert_eq!(masked.equiv_mode(0o102_750), (0o102_760, true));
    }

    #[test]
    fn chmod_rewrites_mask_not_group() {
        let mut a = acl(&[
            (USER_OBJ, 7, U),
            (USER, 7, 1000),
            (GROUP_OBJ, 5, U),
            (MASK, 7, U),
            (OTHER, 5, U),
        ]);
        a.chmod(0o640);
        assert_eq!(
            a,
            acl(&[
                (USER_OBJ, 6, U),
                (USER, 7, 1000),
                (GROUP_OBJ, 5, U),
                (MASK, 4, U),
                (OTHER, 0, U),
            ])
        );
        let mut m = acl(&[(USER_OBJ, 7, U), (GROUP_OBJ, 5, U), (OTHER, 5, U)]);
        m.chmod(0o600);
        assert_eq!(
            m,
            acl(&[(USER_OBJ, 6, U), (GROUP_OBJ, 0, U), (OTHER, 0, U)])
        );
    }

    #[test]
    fn create_masq_narrows_both() {
        // Default u::rwx,u:1000:rwx,g::r-x,m::rwx,o::--- applied to
        // open(O_CREAT, 0666): the mode loses x and other bits, the mask
        // loses x.
        let mut d = acl(&[
            (USER_OBJ, 7, U),
            (USER, 7, 1000),
            (GROUP_OBJ, 5, U),
            (MASK, 7, U),
            (OTHER, 0, U),
        ]);
        let (mode, needs) = d.create_masq(0o100_666);
        assert_eq!((mode, needs), (0o100_660, true));
        assert_eq!(
            d,
            acl(&[
                (USER_OBJ, 6, U),
                (USER, 7, 1000),
                (GROUP_OBJ, 5, U),
                (MASK, 6, U),
                (OTHER, 0, U),
            ])
        );
        // A minimal default ACL acts as a umask and needs no access ACL.
        let mut min = acl(&[(USER_OBJ, 7, U), (GROUP_OBJ, 5, U), (OTHER, 0, U)]);
        assert_eq!(min.create_masq(0o040_777), (0o040_750, false));
    }
}
