// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

/// Store an ACL the kernel passed down (`setfacl`). For the access ACL
/// the mode follows (`posix_acl_update_mode`): its group class shows the
/// mask, an ACL the mode says in full is not stored, and SGID drops for
/// a caller outside the file's group. Both change in one transaction: the
/// mask in the mode without the ACL would let the group do too much.
/// Returns the new attributes when the mode changed.
pub(super) fn set_acl<D: BlockDevice>(
    v: &mut Volume<D>,
    r: InodeRef,
    name: &[u8],
    value: &[u8],
    caller: (u32, u32, u32),
) -> Result<Option<InodeItem>, i32> {
    let parsed = Acl::parse(value)?;
    let cur = v.getattr(r).map_err(e)?;
    if name == acl::DEFAULT && cur.mode & S_IFMT != S_IFDIR {
        return Err(libc::EACCES);
    }
    let (mut mode, mut store) = (cur.mode, !parsed.is_empty());
    if store && name == acl::ACCESS {
        (mode, store) = parsed.equiv_mode(cur.mode);
        let (uid, gid, pid) = caller;
        if mode & S_ISGID != 0 && uid != 0 && !caller_in_group(pid, gid, cur.gid) {
            mode &= !S_ISGID;
        }
    }
    let remove = match v.get_xattr(r, name) {
        _ if store => None,
        Ok(old) => Some(old.len()),
        Err(NxfsError::NoData) => None,
        Err(err) => return Err(e(err)),
    };
    if !store && remove.is_none() && mode == cur.mode {
        return Ok(None);
    }
    let value = parsed.encode();
    let (class, cost) = match (store, remove) {
        (true, _) => (Class::Adding, Cost::attribute(value.len()) + Cost::INODE),
        // (It looks itself what it may use. The mode is in the same items.)
        (_, Some(old)) => (
            Class::Freeing,
            Cost::items(2, 0) + Cost::attribute_freed(old),
        ),
        _ => (Class::Giving, Cost::INODE),
    };
    let change = |v: &mut Volume<D>| {
        if store {
            v.set_xattr(r, name, &value, 0)?;
        } else if remove.is_some() {
            v.remove_xattr(r, name)?;
        }
        if mode == cur.mode {
            return Ok(None);
        }
        v.setattr(r, Some(mode & 0o7777), None, None, None, None)
            .map(Some)
    };
    match v.grouped(class, cost, change) {
        // (One that is not longer than the old one needs no more room.)
        Err(NxfsError::NoSpace) if store => v.grouped(Class::Freeing, Cost::items(2, 0), change),
        r => r,
    }
    .map_err(e)
}

/// What a chmod changes that stores an ACL of `len` bytes and can also cut the file, and
/// take its capabilities away.
pub(super) fn chmod_cost(len: usize, strip: &Strip) -> Cost {
    Cost::attribute(len)
        + Cost::INODE
        + Cost::INLINE
        + Cost::items(1, 1)
        + Cost::write(1, 1, 1)
        + capability_cost(strip)
}

/// The same with an ACL that takes the place of one as long as it, and no new size.
pub(super) fn chmod_cost_in_place(strip: &Strip) -> Cost {
    Cost::items(2, 0) + capability_cost(strip)
}

fn capability_cost(strip: &Strip) -> Cost {
    match strip.capability {
        true => Cost::items(1, 0) + Cost::old_attribute(),
        false => Cost::NONE,
    }
}

/// The access ACL of the inode, if it has one, after a chmod to `mode`.
pub(super) fn chmod_acl<D: BlockDevice>(
    v: &Volume<D>,
    r: InodeRef,
    mode: u32,
) -> Result<Option<Vec<u8>>, i32> {
    let val = match v.get_xattr_shared(r, acl::ACCESS) {
        Ok(val) => val,
        Err(NxfsError::NoData) => return Ok(None),
        Err(err) => return Err(e(err)),
    };
    let mut a = Acl::parse(&val).map_err(|_| libc::EIO)?;
    a.chmod(mode);
    Ok(Some(a.encode()))
}

/// The mode and ACLs of a new entry in directory `p`
/// (`posix_acl_create`): the directory's default ACL, if it has one,
/// takes the place of the umask.
pub(super) struct NewAcls {
    pub(super) mode: u32,
    pub(super) access: Option<Vec<u8>>,
    pub(super) default: Option<Vec<u8>>,
}

impl NewAcls {
    /// Create the entry (`make`) with its ACLs in one transaction: it is
    /// never there without them.
    pub(super) fn create<D: BlockDevice>(
        &self,
        v: &mut Volume<D>,
        make: impl FnOnce(&mut Volume<D>) -> nxfs::Result<InodeRef>,
    ) -> Result<InodeRef, i32> {
        let acls = [
            (acl::ACCESS, self.access.as_ref()),
            (acl::DEFAULT, self.default.as_ref()),
        ];
        if self.access.is_none() && self.default.is_none() {
            return make(v).map_err(e);
        }
        let mut cost = Cost::CREATE;
        for val in acls.iter().filter_map(|a| a.1) {
            cost = cost + Cost::attribute(val.len());
        }
        v.grouped(Class::Adding, cost, |v| {
            let r = make(v)?;
            for (name, val) in acls {
                if let Some(val) = val {
                    v.set_xattr(r, name, val, 0)?;
                }
            }
            Ok(r)
        })
        .map_err(e)
    }
}

pub(super) fn new_entry_acls<D: BlockDevice>(
    v: &mut Volume<D>,
    p: InodeRef,
    mode: u32,
    umask: u32,
    is_dir: bool,
) -> Result<NewAcls, i32> {
    let umasked = NewAcls {
        mode: mode & !umask,
        access: None,
        default: None,
    };
    let dacl = match v.get_xattr(p, acl::DEFAULT) {
        Ok(val) => val,
        Err(NxfsError::NoData) => return Ok(umasked),
        Err(err) => return Err(e(err)),
    };
    let mut a = Acl::parse(&dacl).map_err(|_| libc::EIO)?;
    if a.is_empty() {
        return Ok(umasked);
    }
    let (mode, needs_access) = a.create_masq(mode);
    Ok(NewAcls {
        mode,
        access: needs_access.then(|| a.encode()),
        default: is_dir.then_some(dacl),
    })
}
