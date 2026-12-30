// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

/// The root directory belongs to the user who ran mkfs (as v11's images
/// did), so that user can populate it through a FUSE mount whose
/// permissions the kernel enforces.
pub(super) fn own_root<D: BlockDevice>(v: &mut Volume<D>) -> Result<(), String> {
    let (uid, gid) = invoking_user();
    let root = v.root().map_err(err)?;
    v.setattr(root, None, Some(uid), Some(gid), None, None)
        .map(|_| ())
        .map_err(err)
}

pub(super) fn parse_profile(s: &str) -> Result<u8, String> {
    Ok(match s {
        "single" => PROFILE_SINGLE,
        "mirror2" => PROFILE_MIRROR2,
        "mirror3" => PROFILE_MIRROR3,
        "raidz1" => PROFILE_RAIDZ1,
        "raidz2" => PROFILE_RAIDZ2,
        _ => return Err(format!("unknown profile {s}")),
    })
}

pub(super) fn profile_name(p: u8) -> &'static str {
    match p {
        PROFILE_SINGLE => "single",
        PROFILE_MIRROR2 => "mirror2",
        PROFILE_MIRROR3 => "mirror3",
        PROFILE_RAIDZ1 => "raidz1",
        PROFILE_RAIDZ2 => "raidz2",
        _ => "unknown",
    }
}

/// Blocks of a group on small pools (128 MiB).
const SMALL_GROUP_BLOCKS: u32 = 1 << 15;

/// What a new pool of `n` members of `blocks` blocks is like. Groups have the usual
/// size if each member has room for several of them, else the smallest one.
fn pool_shape(n: usize, blocks: u64, profile: u8, group: Option<u32>) -> Result<PoolShape, String> {
    let needed = match profile {
        PROFILE_SINGLE => 1,
        PROFILE_MIRROR2 => 2,
        PROFILE_MIRROR3 | PROFILE_RAIDZ1 => 3,
        _ => 4,
    };
    if n < needed {
        return Err(format!(
            "this profile needs at least {needed} members (got {n})"
        ));
    }
    if n > MAX_MEMBERS {
        return Err(format!(
            "a pool has at most {MAX_MEMBERS} members (got {n})"
        ));
    }
    let usual = if blocks >= 8 * u64::from(DEFAULT_GROUP_BLOCKS) {
        DEFAULT_GROUP_BLOCKS
    } else {
        SMALL_GROUP_BLOCKS
    };
    let shape = PoolShape::of(profile, group.unwrap_or(usual)).ok_or("unknown profile")?;
    if !shape.fits(&vec![blocks; n]) {
        return Err(format!(
            "members of {blocks} blocks are too small for this pool"
        ));
    }
    Ok(shape)
}

pub(super) fn cmd_mkfs(args: &[String]) -> Result<(), String> {
    let spec = args.first().ok_or(USAGE)?;
    let blocks: u64 = args
        .get(1)
        .ok_or(USAGE)?
        .parse()
        .map_err(|_| "blocks must be a number".to_string())?;
    let (mut lz4, mut basic, mut force) = (false, false, false);
    let (mut profile, mut group, mut name) = (None, None, None);
    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "--lz4" => lz4 = true,
            "--basic" => basic = true,
            "--force" => force = true,
            "--name" => {
                i += 1;
                let new = args.get(i).ok_or(USAGE)?;
                // (Before anything is written.)
                nxfs::format::records_volume::new_volume_name(new)
                    .ok_or("--name: at most 128 bytes")?;
                name = Some(new);
            }
            "--profile" => {
                i += 1;
                profile = Some(parse_profile(args.get(i).ok_or(USAGE)?)?);
            }
            "--group" => {
                i += 1;
                group = Some(
                    args.get(i)
                        .ok_or(USAGE)?
                        .parse::<u32>()
                        .map_err(|_| "group must be a number".to_string())?,
                );
            }
            other => return Err(format!("unknown option {other}\n{USAGE}")),
        }
        i += 1;
    }
    if let Some(g) = group
        && !((MIN_GROUP_BLOCKS..=DEFAULT_GROUP_BLOCKS).contains(&g) && g.is_power_of_two())
    {
        return Err(format!(
            "--group must be a power of two from {MIN_GROUP_BLOCKS} to {DEFAULT_GROUP_BLOCKS} (got {g})"
        ));
    }
    let paths = members(spec);
    let pool = paths.len() > 1 || profile.is_some();
    if pool && basic {
        return Err("--basic: a small reader cannot open a pool".into());
    }
    // Before any image is created or resized.
    for (i, p) in paths.iter().enumerate() {
        possible_size(p, blocks)?;
        if paths[..i].iter().any(|q| same_place(q, p)) {
            return Err(format!("mkfs: {p} is given twice"));
        }
    }
    let shape = if pool {
        let profile = profile.unwrap_or(PROFILE_MIRROR2);
        for p in &paths {
            fills_device(p, blocks)?;
        }
        Some(pool_shape(paths.len(), blocks, profile, group)?)
    } else {
        None
    };
    for p in &paths {
        may_overwrite("mkfs", p, force)?;
    }
    let new = (paths.iter())
        .map(|p| take_over("mkfs", p, Some(blocks), force))
        .collect::<Result<Vec<_>, _>>()?;
    let disks = (new.into_iter())
        .map(NewDevice::cleared)
        .collect::<Result<Vec<_>, _>>()?;
    let (uuid, key) = (random16()?, random16()?);
    let now = clock();
    let mut features = 0;
    if lz4 {
        features |= WITH_LZ4;
    }
    if basic {
        features |= WITH_BASIC;
    }
    if let Some(shape) = shape {
        let mut v = Volume::format_pool(disks, &shape, uuid, key, now, features).map_err(err)?;
        own_root(&mut v)?;
        if let Some(name) = name {
            v.set_volume_name(name).map_err(err)?;
        }
        v.unmount().map_err(err)?;
        println!("nxfs: formatted pool {spec} ({} members)", paths.len());
        return Ok(());
    }
    let d = disks.into_iter().next().ok_or("no image")?;
    let g = group.unwrap_or(DEFAULT_GROUP_BLOCKS);
    let mut v = Volume::format_features(d, uuid, key, now, g, features).map_err(err)?;
    own_root(&mut v)?;
    if let Some(name) = name {
        v.set_volume_name(name).map_err(err)?;
    }
    v.unmount().map_err(err)?;
    println!("nxfs: formatted {spec} ({blocks} blocks)");
    Ok(())
}
