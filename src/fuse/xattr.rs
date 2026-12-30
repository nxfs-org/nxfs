// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

/// `nex.*` attributes are reserved for NexOS services and are never
/// written through the user-facing mount (NAMESPACE.md 4). They stay readable.
pub(super) fn reserved_xattr(name: &OsStr, acls: bool) -> Result<(), i32> {
    if name.as_bytes().starts_with(b"nex.") {
        Err(libc::EPERM)
    } else {
        known_xattr(name.as_bytes(), acls)
    }
}

/// New attributes only in the namespaces that the kernel knows, as on
/// other file systems: for any other it checks no more than the mode, not
/// who owns a sticky directory. One that is there already (`receive`,
/// earlier versions) can be read, listed and removed.
pub(super) fn settable_xattr(name: &OsStr, acls: bool) -> Result<(), i32> {
    reserved_xattr(name, acls)?;
    let prefixes: [&[u8]; 4] = [b"user.", b"trusted.", b"security.", b"system."];
    if prefixes.iter().any(|p| name.as_bytes().starts_with(p)) {
        Ok(())
    } else {
        Err(libc::EOPNOTSUPP)
    }
}

/// The kernel checks who may use an attribute by its namespace, but leaves
/// `system.*` to the file system: anyone could write it on any file. The
/// ACLs are the only ones there, and the kernel checks those itself, if it
/// takes them for what they are (`acls`).
pub(super) fn known_xattr(name: &[u8], acls: bool) -> Result<(), i32> {
    let is_acl = name == acl::ACCESS || name == acl::DEFAULT;
    if name.starts_with(b"system.") && !(acls && is_acl) {
        return Err(libc::EOPNOTSUPP);
    }
    Ok(())
}

/// The kernel's `in_group_p` for the caller of a request: its primary
/// or a supplementary group (read from /proc; unreadable counts as not
/// a member, which only ever drops SGID).
pub(super) fn caller_in_group(pid: u32, req_gid: u32, gid: u32) -> bool {
    if req_gid == gid {
        return true;
    }
    std::fs::read_to_string(format!("/proc/{pid}/status")).is_ok_and(|s| {
        s.lines()
            .find_map(|l| l.strip_prefix("Groups:"))
            .is_some_and(|g| g.split_whitespace().any(|x| x.parse() == Ok(gid)))
    })
}
