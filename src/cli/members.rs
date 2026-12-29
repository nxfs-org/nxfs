// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;
use nxfs::engine::pool::DeviceId;

/// How a pool is to be opened (`-o degraded`, `-o part=`).
#[derive(Clone, Debug, Default)]
pub(super) struct PoolWish {
    pub(super) degraded: bool,
    /// A path of the list, or a device uuid.
    pub(super) part: Option<String>,
}

/// What stood before the command: `nxfs --degraded --part DEV fsck ...`.
pub(super) static WISH: std::sync::OnceLock<PoolWish> = std::sync::OnceLock::new();

pub(super) fn wish() -> PoolWish {
    WISH.get().cloned().unwrap_or_default()
}

/// Whether two paths name the same file (symlinks followed): the same device
/// number for device nodes, else the same (dev, inode). False if either
/// cannot be stat'ed.
pub(super) fn same_file(a: &str, b: &str) -> bool {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let (Ok(x), Ok(y)) = (std::fs::metadata(a), std::fs::metadata(b)) else {
        return false;
    };
    let dev = |m: &std::fs::Metadata| {
        let t = m.file_type();
        (t.is_block_device() || t.is_char_device()).then(|| m.rdev())
    };
    match (dev(&x), dev(&y)) {
        (Some(r), Some(s)) => r == s,
        _ => (x.dev(), x.ino()) == (y.dev(), y.ino()),
    }
}

/// Whether two paths are the same file, or will be when it is created.
pub(super) fn same_place(a: &str, b: &str) -> bool {
    let place = |p: &str| {
        let p = std::path::Path::new(p);
        let dir = p.parent().filter(|d| !d.as_os_str().is_empty());
        let dir = std::fs::canonicalize(dir.unwrap_or(".".as_ref())).ok()?;
        Some((dir, p.file_name()?.to_owned()))
    };
    a == b || same_file(a, b) || place(a).is_some_and(|x| place(b) == Some(x))
}

/// The devices of a pool that were given, and what they call themselves.
pub(super) struct Given(Vec<(String, Option<[u8; 16]>)>);

impl Given {
    pub(super) fn of(paths: &[&str], disks: &[FileDisk]) -> Self {
        let named = paths.iter().zip(disks);
        Given(
            named
                .map(|(p, d)| (p.to_string(), Volume::device_uuid(d)))
                .collect(),
        )
    }

    /// The path of a device.
    pub(super) fn path(&self, uuid: &[u8; 16]) -> Option<&str> {
        let found = self.0.iter().find(|g| g.1.as_ref() == Some(uuid))?;
        Some(&found.0)
    }

    pub(super) fn paths(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|(p, _)| p.as_str())
    }

    /// One line for each, below a message that names devices by their uuid.
    fn list(&self) -> String {
        let line = |(p, id): &(String, Option<[u8; 16]>)| match id {
            Some(id) => format!("\n  {p}: device {}", DeviceId(id)),
            None => format!("\n  {p}: no good label"),
        };
        self.0.iter().map(line).collect()
    }

    /// The device that `part` names.
    fn uuid_of(&self, part: &str) -> Result<[u8; 16], String> {
        let same = |p: &str| p == part || same_file(p, part);
        if let Some((p, id)) = self.0.iter().find(|g| same(&g.0)) {
            return id.ok_or_else(|| format!("part: {p} has no good label"));
        }
        parse_uuid(part).ok_or_else(|| {
            format!("part: {part} is neither one of the devices that were given nor a device uuid")
        })
    }
}

pub(super) fn parse_uuid(s: &str) -> Option<[u8; 16]> {
    let hex: Vec<u8> = s.bytes().filter(|&b| b != b'-').collect();
    if hex.len() != 32 || !hex.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    let mut out = [0; 16];
    for (o, two) in out.iter_mut().zip(hex.chunks(2)) {
        *o = u8::from_str_radix(std::str::from_utf8(two).ok()?, 16).ok()?;
    }
    Some(out)
}

/// Open the pool on `disks`.
pub(super) fn open_pool(
    disks: Vec<FileDisk>,
    given: &Given,
    read_only: bool,
    opts: &MountOptions,
    wish: &PoolWish,
) -> Result<Volume<Pool<FileDisk>>, String> {
    let part = wish.part.as_deref().map(|p| given.uuid_of(p)).transpose()?;
    let pool = PoolOptions {
        read_only,
        degraded: wish.degraded,
        part,
    };
    let mut v = Volume::mount_pool_with(disks, clock(), opts, &pool).map_err(|e| {
        let named;
        let hint = match e.reason() {
            PoolError::Fs(NxfsError::NotSupported)
                if opts.compress && features::lacks_lz4_on_paths(given.paths()) =>
            {
                return features::NO_LZ4_MOUNT_ERR.to_string();
            }
            PoolError::Fs(_) => return format!("{e}"),
            // (To name a part could give up the newest commits.)
            PoolError::TreeDamaged { .. } => "\nThese are here:",
            PoolError::NewerElsewhere(p) => {
                let ids: Vec<_> = p.devices.iter().map(|d| DeviceId(d).to_string()).collect();
                named = format!(
                    "\nAdd the devices that are missing. If they are lost, go on from {p}: name one \
                     of its devices with `part` ({}). What only the others have is given up then.\
                     \nThese are here:",
                    ids.join(", ")
                );
                &named
            }
            PoolError::UsedInParts(_) => {
                "\nEach part has changes that the others lack. Name a device of the one to go on \
                 with, with `part`; what only the others have is given up when it is written. (A device \
                 that was replaced or removed long ago can look like a part as well: take it out, \
                 or add the members that are missing, and nothing is given up.)"
            }
            _ => "",
        };
        format!("{e}{hint}{}", given.list())
    })?;
    v.on_member_failed(member_failed);
    Ok(v)
}

/// A member of a pool in use failed, and the pool goes on without it.
fn member_failed(number: u16) {
    eprintln!(
        "nxfs: WARNING: pool degraded: writing to member {number} failed, it is not used any \
         more. New data has less redundancy until it is replaced with `nxfs replace` or, \
         if it works again, brought up to date with `nxfs rebuild`"
    );
}

/// `1 (b.img)`, or its uuid if it is not here.
fn name_of(m: &Member<FileDisk>, given: &Given) -> String {
    match given.path(&m.uuid) {
        Some(p) => format!("{} ({p})", m.seat),
        None => format!("{} (device {})", m.seat, DeviceId(&m.uuid)),
    }
}

/// Whether a member is here that lacks something.
#[cfg(feature = "fuse")]
pub(super) fn has_to_catch_up(v: &Volume<Pool<FileDisk>>) -> bool {
    let lacks = [MemberState::Behind, MemberState::Rebuilding];
    v.members().iter().any(|m| lacks.contains(&m.state))
}

/// One line for each pool member that is not in full use, and for each device that is
/// not one.
pub(super) fn member_warnings(vol: &Vol) -> Vec<String> {
    let Vol::Pool(v, given) = vol else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for m in v.members() {
        let name = name_of(m, given);
        match (m.state, m.fault) {
            (MemberState::Online, _) => {}
            (MemberState::Behind, _) => out.push(format!(
                "WARNING: pool degraded: member {name} missed changes; bring it up to date \
                 with `nxfs rebuild`"
            )),
            (MemberState::Rebuilding, _) => out.push(format!(
                "WARNING: pool degraded: member {name} is being rebuilt: a mount or `nxfs rebuild` goes on"
            )),
            (MemberState::Missing, MemberFault::Failed) => out.push(format!(
                "WARNING: pool degraded: member {name} failed and is not used any more; \
                 replace it with `nxfs replace`"
            )),
            (MemberState::Missing, MemberFault::Absent) => out.push(format!(
                "WARNING: pool degraded: member {name} is missing; replace it with \
                 `nxfs replace`"
            )),
        }
        if m.removing {
            out.push(format!(
                "WARNING: member {name} is being removed: `nxfs remove` goes on, `nxfs keep` \
                 calls it off"
            ));
        }
    }
    let notes: Vec<_> = v.pool().notes.iter().map(|n| format!("{n}")).collect();
    if !notes.is_empty() {
        out.extend(notes.into_iter().map(|n| format!("note: {n}")));
        out.push(format!("note: these devices were given:{}", given.list()));
    }
    out
}

/// `members <IMG>`: who they are.
pub(super) fn cmd_members(spec: &str) -> Result<(), String> {
    let vol = mount(spec, true)?;
    let Vol::Pool(v, given) = &vol else {
        return Err("members: not a pool".into());
    };
    let (data, metadata) = v.pool().profiles();
    println!(
        "data {}, metadata {}, {} chunks",
        profile_name(data),
        profile_name(metadata),
        v.pool().chunks.len()
    );
    for m in v.members() {
        let state = match (m.state, m.fault) {
            (MemberState::Online, _) => "online",
            (MemberState::Behind, _) => "behind",
            (MemberState::Rebuilding, _) => "rebuilding",
            (MemberState::Missing, MemberFault::Failed) => "failed",
            (MemberState::Missing, MemberFault::Absent) => "missing",
        };
        let removing = if m.removing { ", being removed" } else { "" };
        println!(
            "member {}: {state}{removing}, {} blocks, device {}, {}",
            m.seat,
            m.size,
            DeviceId(&m.uuid),
            given.path(&m.uuid).unwrap_or("not here"),
        );
    }
    for w in member_warnings(&vol) {
        println!("{w}");
    }
    Ok(())
}

/// Take `--force` out of the arguments of `replace` and `add`; whether it was there.
pub(super) fn without_force(args: &[String]) -> (Vec<String>, bool) {
    let rest: Vec<String> = args.iter().filter(|a| *a != "--force").cloned().collect();
    let force = rest.len() < args.len();
    (rest, force)
}

/// Whether the device `path` may become a member of the pool `spec`, before anything is
/// opened for writing: not if it is one already (by file identity: `./a.img`, a symlink, a hard link or
/// /dev/disk/by-id/... name the same member under another name), because opening with a block
/// count resizes an image and may write to a block device. Nor if there is something on it,
/// without `force`.
fn check_new_member(cmd: &str, spec: &str, path: &str, force: bool) -> Result<(), String> {
    if members(spec)
        .iter()
        .any(|p| *p == path || same_file(p, path))
    {
        return Err(format!("{path} is already a member"));
    }
    may_overwrite(cmd, path, force)
}

/// Open the device `path` that `replace` or `add` puts into a pool: created with `blocks`
/// blocks if given, else opened as it is. A block-device member must fill its device.
fn open_new_member<'a>(
    cmd: &str,
    path: &'a str,
    blocks: Option<u64>,
    force: bool,
) -> Result<NewDevice<'a>, String> {
    if let Some(blocks) = blocks {
        fills_device(path, blocks)?;
    }
    take_over(cmd, path, blocks, force)
}

/// The size that a new member is to have, if one is given.
fn wanted_blocks(arg: Option<&String>) -> Result<Option<u64>, String> {
    let number = |b: &String| b.parse().map_err(|_| "blocks must be a number".to_string());
    arg.map(number).transpose()
}

/// A member fills its device: else its last label would not be where it is looked for.
pub(super) fn fills_device(path: &str, blocks: u64) -> Result<(), String> {
    match block_device_blocks(path) {
        Some(n) if n != blocks => Err(format!(
            "Create {path}: pool member block device has {n} blocks; a pool member fills the \
             whole device, so pass {n} (got {blocks})"
        )),
        _ => Ok(()),
    }
}

fn number(s: &str) -> Result<u16, String> {
    s.parse()
        .map_err(|_| "a member number must be a number".to_string())
}

/// The pool for a command that changes its members, and its other half.
fn pool_of<'a>(
    cmd: &str,
    vol: &'a mut Vol,
) -> Result<(&'a mut Volume<Pool<FileDisk>>, &'a Given), String> {
    match vol {
        Vol::Pool(v, given) => match v.why_read_only() {
            Some(why) => Err(format!("{cmd}: this pool can only be read: {why}")),
            None => Ok((v, given)),
        },
        Vol::Single(_) => Err(format!("{cmd}: not a pool")),
    }
}

/// At most 16 of the ranges `blocks`, as text.
fn block_list(blocks: &[(u64, u64)]) -> String {
    let (shown, more) = blocks.split_at(blocks.len().min(16));
    let shown: Vec<String> = shown
        .iter()
        .map(|&(s, n)| match n {
            1 => s.to_string(),
            _ => format!("{s}-{}", s + n - 1),
        })
        .collect();
    match more.iter().map(|r| r.1).sum::<u64>() {
        0 => shown.join(", "),
        more => format!("{} and {more} more", shown.join(", ")),
    }
}

/// An error if a rebuild or a removal went past blocks without a good copy.
fn lost_result(cmd: &str, v: &Volume<Pool<FileDisk>>) -> Option<String> {
    let lost = v.lost_blocks();
    let n = lost.iter().map(|r| r.1).sum::<u64>();
    (n > 0).then(|| {
        format!(
            "nxfs {cmd}: done, and everything else has its redundancy back, but {n} block(s) \
             have no good copy on any member: {}. Reading the files that hold them fails with an \
             I/O error (`nxfs fsck` names them)",
            block_list(&lost)
        )
    })
}

/// Rebuild all members that are here and behind; how many blocks were written.
fn rebuild_all(cmd: &str, v: &mut Volume<Pool<FileDisk>>) -> Result<u64, String> {
    let mut copied = 0;
    let begun = v.members().iter().any(|m| m.cursor() > 0);
    loop {
        let p = v.rebuild(4096).map_err(|e| match e {
            NxfsError::Corrupted => format!(
                "nxfs {cmd}: {e}: a tree of the volume that a rebuild needs is damaged on all \
                 members (`nxfs fsck` tells which)"
            ),
            NxfsError::Io => format!(
                "nxfs {cmd}: {e}: a member has failed, or so many that the rebuild cannot go on"
            ),
            e => format!("nxfs {cmd}: {e}"),
        })?;
        copied += p.copied;
        if p.done {
            if begun {
                println!(
                    "{cmd}: a part of this was done before; `nxfs scrub` finds every block \
                     that has no good copy"
                );
            }
            return Ok(copied);
        }
    }
}

/// `rebuild <IMG>`: bring every member that is here and missed changes up to date.
pub(super) fn cmd_rebuild(spec: &str) -> Result<(), String> {
    let mut vol = mount_pool("rebuild", spec, &wish())?;
    let (v, _) = pool_of("rebuild", &mut vol)?;
    let copied = rebuild_all("rebuild", v)?;
    let (all, lost) = (states(v), lost_result("rebuild", v));
    let warnings = member_warnings(&vol);
    close_whole(vol)?;
    println!("rebuild: {copied} blocks written; members {all}");
    for w in warnings {
        println!("{w}");
    }
    lost.map_or(Ok(()), Err)
}

/// `scrub <IMG>`: read every copy, and write good over bad.
pub(super) fn cmd_scrub(spec: &str) -> Result<(), String> {
    let vol = mount_pool("scrub", spec, &wish());
    let mut vol = vol.map_err(|e| match e.ends_with("not a pool") {
        true => format!("{e} (single devices are checked by fsck)"),
        false => e,
    })?;
    let Vol::Pool(ref mut v, _) = vol else {
        return Err("scrub: not a pool".into());
    };
    let r = v.scrub().map_err(err)?;
    println!(
        "scrub: {} blocks, {} copies, {} bad, {} healed, {} unrecoverable, {} unverifiable mismatches",
        r.blocks, r.copies, r.bad, r.healed, r.unrecoverable, r.unverifiable_mismatch
    );
    if r.unverifiable_mismatch > 0 {
        println!(
            "scrub: a mismatch in a block without a checksum is no error: such blocks are \
             preallocated or unused (`nxfs fsck` reports file data that lost its checksum)"
        );
    }
    for w in member_warnings(&vol) {
        println!("{w}");
    }
    close_whole(vol)?;
    scrub_result(&r).map_or(Ok(()), Err)
}

/// What a scrub leaves in disorder, if anything.
fn scrub_result(r: &nxfs::engine::fs::ScrubReport) -> Option<String> {
    let bad = r.bad.saturating_sub(r.healed);
    if r.unrecoverable > 0 {
        return Some(format!(
            "nxfs scrub: {} block(s) have no good copy left; \
             reading the files that hold them fails with an I/O error (`nxfs fsck` names them)",
            r.unrecoverable
        ));
    }
    if r.failed > 0 {
        return Some(format!(
            "nxfs scrub: {} member(s) failed and are not in use any more: what was checked \
             there does not count (see `nxfs members`)",
            r.failed
        ));
    }
    (bad > 0).then(|| {
        if r.read_only {
            format!(
                "nxfs scrub: {bad} bad copies were found and not healed, as the pool is mounted \
                 read-only; each has another good copy. Bring the pool back to full use \
                 (see `nxfs members`) and scrub again"
            )
        } else {
            format!(
                "nxfs scrub: {bad} bad copies could not be rewritten; each has another good \
                 copy, but a member may be failing"
            )
        }
    })
}

/// The states of all members, as text.
fn states(v: &Volume<Pool<FileDisk>>) -> String {
    let all = v.members().iter().map(|m| format!("{:?}", m.state));
    all.collect::<Vec<_>>().join(", ")
}

/// Unmount; a member that fails there is an error.
fn close_whole(vol: Vol) -> Result<(), String> {
    let Vol::Pool(v, _) = vol else {
        return close(vol);
    };
    let online = |all: &[Member<FileDisk>]| -> Vec<u16> {
        let on = all.iter().filter(|m| m.state == MemberState::Online);
        on.map(|m| m.seat).collect()
    };
    let before = online(v.members());
    let pool = v.unmount().map_err(err)?;
    let after = online(&pool.members);
    match before.iter().find(|m| !after.contains(m)) {
        Some(m) => Err(format!("member {m} failed and is not in use any more")),
        None => Ok(()),
    }
}

/// `replace <IMG> <number> <NEW> [blocks] [--force]`: open the pool from the members
/// listed, put the device `NEW` (created with `blocks` blocks if it does
/// not exist) in the place of member `number`, and rebuild it. Both may be
/// lists of equal length: several members, with one rebuild.
pub(super) fn cmd_replace(args: &[String], force: bool) -> Result<(), String> {
    let spec = args.first().ok_or(USAGE)?;
    let ids = members(args.get(1).ok_or(USAGE)?)
        .into_iter()
        .map(number)
        .collect::<Result<Vec<_>, _>>()?;
    let paths = members(args.get(2).ok_or(USAGE)?);
    if ids.is_empty() || ids.len() != paths.len() {
        return Err(format!(
            "replace: {} member number(s), but {} new device(s)",
            ids.len(),
            paths.len()
        ));
    }
    for (i, (&id, path)) in ids.iter().zip(&paths).enumerate() {
        if ids[..i].contains(&id) || paths[..i].iter().any(|p| same_place(p, path)) {
            return Err(format!("replace: member {id} or {path} is given twice"));
        }
    }
    let blocks = wanted_blocks(args.get(3))?;
    for path in &paths {
        check_new_member("replace", spec, path, force)?;
        blocks.map_or(Ok(()), |n| fills_device(path, n))?;
    }
    // (What it lacks is what the new device gets: that needs no permission.)
    let wish = PoolWish {
        degraded: true,
        ..wish()
    };
    let mut vol = mount_pool("replace", spec, &wish)?;
    let (v, given) = pool_of("replace", &mut vol)?;
    // Before a new device is touched.
    if let Some(id) = ids.iter().find(|&&id| member(v, id).is_none()) {
        return Err(format!(
            "replace: there is no member {id} (`nxfs members` lists them)"
        ));
    }
    let why = |e: NxfsError, name: &str, path: &str| match e {
        NxfsError::NoSpace => format!(
            "replace: {path} is too small: it needs room for everything that is on \
             member {name}"
        ),
        NxfsError::Io => format!(
            "replace: {e}: not everything can be read without member {name}, or {path} failed"
        ),
        e => format!("replace: {path}: {e}"),
    };
    let names: Vec<String> = (ids.iter())
        .map(|&id| member(v, id).map(|m| name_of(m, given)).unwrap_or_default())
        .collect();
    v.may_replace(&ids).map_err(|e| match e {
        NxfsError::Io => format!(
            "replace: not everything can be read without member {}: nothing has changed",
            names.join(" and ")
        ),
        e => format!("replace: {e}"),
    })?;
    if let Some(blocks) = blocks {
        for ((&id, path), name) in ids.iter().zip(&paths).zip(&names) {
            let r = v.may_be_member(blocks, Some(id));
            r.map_err(|e| why(e, name, path))?;
        }
    }
    let mut new = Vec::new();
    for (&id, path) in ids.iter().zip(&paths) {
        new.push((id, path, open_new_member("replace", path, blocks, force)?));
    }
    // What is on a device goes only when nothing speaks against it.
    for ((id, path, new), name) in new.iter().zip(&names) {
        let r = v.may_be_member(new.blocks(), Some(*id));
        r.map_err(|e| why(e, name, path))?;
    }
    let mut replaced = Vec::new();
    for ((id, path, new), name) in new.into_iter().zip(&names) {
        let disk = new.cleared()?;
        let here = member(v, id).is_some_and(|m| m.dev.is_some());
        v.replace_member(id, disk, random16()?)
            .map_err(|e| why(e, name, path))?;
        if here {
            println!("replace: the old device of member {name} is still read until this is done");
            replaced.push(name);
        }
    }
    let copied = rebuild_all("replace", v)?;
    for name in replaced {
        println!("replace: the old device of member {name} is no longer part of the pool");
    }
    let lost = lost_result("replace", v);
    // (The unmount writes to the new one, too.)
    let Vol::Pool(v, _) = vol else {
        return Ok(());
    };
    let pool = v.unmount().map_err(err)?;
    let all: Vec<String> = (pool.members.iter())
        .map(|m| format!("{:?}", m.state))
        .collect();
    let failed: Vec<String> = pool
        .members
        .iter()
        .filter(|m| ids.contains(&m.seat) && m.state != MemberState::Online)
        .map(|m| m.seat.to_string())
        .collect();
    if failed.is_empty() {
        println!(
            "replace: {copied} blocks rebuilt on {}; members {}",
            paths.join(", "),
            all.join(", ")
        );
        return lost.map_or(Ok(()), Err);
    }
    if let Some(e) = lost {
        eprintln!("{e}");
    }
    Err(format!(
        "replace: the new device of member {} failed and is not in use",
        failed.join(", ")
    ))
}

fn member(v: &Volume<Pool<FileDisk>>, seat: u16) -> Option<&Member<FileDisk>> {
    v.members().iter().find(|m| m.seat == seat)
}

/// `add <IMG> <NEW> [blocks] [--force]`: a new member; the next chunks made can use its space.
pub(super) fn cmd_add(args: &[String], force: bool) -> Result<(), String> {
    let spec = args.first().ok_or(USAGE)?;
    let path = args.get(1).ok_or(USAGE)?;
    let blocks = wanted_blocks(args.get(2))?;
    check_new_member("add", spec, path, force)?;
    let mut vol = mount_pool("add", spec, &wish())?;
    let (v, _) = pool_of("add", &mut vol)?;
    let why = |e| match e {
        NxfsError::NoSpace => format!("add: a pool has at most {MAX_MEMBERS} members"),
        e => format!("add: {path}: {e}"),
    };
    // (Before the device is made or cut to this size.)
    if let Some(blocks) = blocks {
        v.may_be_member(blocks, None).map_err(why)?;
    }
    let new = open_new_member("add", path, blocks, force)?;
    v.may_be_member(new.blocks(), None).map_err(why)?;
    let id = v.add_member(new.cleared()?, random16()?).map_err(why)?;
    let all = states(v);
    close_whole(vol)?;
    println!("add: {path} is member {id}; members {all}");
    Ok(())
}

/// `remove <IMG> <number>`: move everything off the member and take it out of the pool;
/// its labels are wiped, unless some of it could not be read. Run it again to go on after an interruption.
pub(super) fn cmd_remove(args: &[String]) -> Result<(), String> {
    let spec = args.first().ok_or(USAGE)?;
    let id = number(args.get(1).ok_or(USAGE)?)?;
    let mut vol = mount_pool("remove", spec, &wish())?;
    let (v, given) = pool_of("remove", &mut vol)?;
    let name = member(v, id).map(|m| name_of(m, given));
    let name =
        name.ok_or_else(|| format!("remove: there is no member {id} (`nxfs members` lists them)"))?;
    let mut copied = 0;
    let end = loop {
        let p = v.remove_member(id, 4096).map_err(|e| match e {
            NxfsError::NoSpace => format!(
                "remove: the other members have no room for what member {name} holds, or are too \
                 few. Add one first, or make room; `nxfs keep` calls a removal off"
            ),
            e => format!("remove: {e} (run it again to go on, or `nxfs keep` to call it off)"),
        })?;
        copied += p.copied;
        if p.done {
            break p;
        }
    };
    let wiped = match (end.cleared, end.device) {
        (true, _) => " and its labels wiped",
        (false, None) => "",
        (false, _) if v.lost_blocks().is_empty() => " (its labels could not be wiped)",
        (false, _) => " (its labels stay, for it may still have what could not be read)",
    };
    let (all, lost) = (states(v), lost_result("remove", v));
    let done = close_whole(vol);
    // (It is out of the pool, whatever the unmount says.)
    println!(
        "remove: member {name} removed{wiped}, {copied} blocks moved; leave it out of the member \
         list from now on; members {all}"
    );
    done?;
    lost.map_or(Ok(()), Err)
}

/// `keep <IMG> <number>`: call off a removal.
pub(super) fn cmd_keep(args: &[String]) -> Result<(), String> {
    let spec = args.first().ok_or(USAGE)?;
    let id = number(args.get(1).ok_or(USAGE)?)?;
    let mut vol = mount_pool("keep", spec, &wish())?;
    let (v, _) = pool_of("keep", &mut vol)?;
    if member(v, id).is_none() {
        return Err(format!(
            "keep: there is no member {id} (`nxfs members` lists them)"
        ));
    }
    v.keep_member(id).map_err(|e| format!("keep: {e}"))?;
    close_whole(vol)?;
    println!("keep: member {id} stays");
    Ok(())
}
