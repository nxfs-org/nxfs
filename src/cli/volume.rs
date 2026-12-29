// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

/// A mounted volume: one device or a pool.
#[allow(clippy::large_enum_variant)] // there is one of it
pub(super) enum Vol {
    Single(Volume<FileDisk>),
    Pool(Volume<Pool<FileDisk>>, Given),
}

pub(super) fn mount_with_opts(
    spec: &str,
    ro: bool,
    opts: &MountOptions,
    wait: Duration,
    wish: &PoolWish,
) -> Result<Vol, String> {
    let paths = members(spec);
    let mut disks = paths
        .iter()
        .map(|p| open_disk(p, ro, wait))
        .collect::<Result<Vec<_>, _>>()?;
    if disks.len() == 1 && !is_pool_member(&disks[0]) {
        let d = disks.pop().ok_or("no image")?;
        return Volume::mount_with(d, ro, clock(), opts)
            .map(Vol::Single)
            .map_err(|e| {
                if opts.compress
                    && e == NxfsError::NotSupported
                    && features::lacks_lz4_on_paths([paths[0]])
                {
                    features::NO_LZ4_MOUNT_ERR.to_string()
                } else {
                    err(e)
                }
            });
    }
    let given = Given::of(&paths, &disks);
    let v = open_pool(disks, &given, ro, opts, wish)?;
    Ok(Vol::Pool(v, given))
}

/// Data of small files goes into the tree, as in a mount.
pub(super) fn usual_options() -> MountOptions {
    let mut opts = MountOptions::default();
    opts.inline_data = true;
    opts
}

pub(super) fn mount(spec: &str, ro: bool) -> Result<Vol, String> {
    mount_with_opts(spec, ro, &usual_options(), IN_USE_WAIT, &wish())
}

/// The pool `spec`, for a command that changes it. A single volume is refused before it
/// is mounted: that could change it already.
pub(super) fn mount_pool(cmd: &str, spec: &str, wish: &PoolWish) -> Result<Vol, String> {
    if let [path] = members(spec)[..]
        && !is_pool_member(&open_disk(path, true, IN_USE_WAIT)?)
    {
        return Err(format!("{cmd}: not a pool"));
    }
    mount_with_opts(spec, false, &usual_options(), IN_USE_WAIT, wish)
}

pub(super) fn close(vol: Vol) -> Result<(), String> {
    match vol {
        Vol::Single(v) => v.unmount().map(|_| ()).map_err(err),
        Vol::Pool(v, _) => v.unmount().map(|_| ()).map_err(err),
    }
}

/// Resolve an absolute or relative path from the root of the selected
/// subvolume.
pub(super) fn resolve<D: BlockDevice>(v: &mut Volume<D>, path: &str) -> Result<InodeRef, String> {
    let mut cur = v.root().map_err(err)?;
    for part in path.split('/').filter(|p| !p.is_empty() && *p != ".") {
        cur = v
            .lookup(cur, part.as_bytes())
            .map_err(|e| format!("{path}: {e}"))?;
    }
    Ok(cur)
}

/// Parent directory and final name of a path.
pub(super) fn split_parent<'a, D: BlockDevice>(
    v: &mut Volume<D>,
    path: &'a str,
) -> Result<(InodeRef, &'a str), String> {
    let trimmed = path.trim_end_matches('/');
    let (dir, name) = match trimmed.rfind('/') {
        Some(i) => (&trimmed[..i], &trimmed[i + 1..]),
        None => ("", trimmed),
    };
    if name.is_empty() {
        return Err(format!("{path}: no file name"));
    }
    Ok((resolve(v, dir)?, name))
}

pub(super) fn print_report(report: &nxfs::engine::fsck::Report) {
    use nxfs::engine::fsck::Severity;
    for (i, p) in report.problems.iter().enumerate() {
        if report.no_memory {
            println!("error: {p}");
            continue;
        }
        match report.severity(i) {
            Severity::Leak => println!("leak: {p}"),
            Severity::Corruption => println!("CORRUPT: {p}"),
        }
    }
    if report.suppressed > 0 {
        println!("... {} more problem(s) not shown", report.suppressed);
    }
    for p in &report.pending {
        println!("pending: {p}");
    }
    for n in &report.notes {
        println!("note: {n}");
    }
    if let Some(g) = report.fallback_from {
        println!(
            "WARNING: newest commit (generation {g}) cannot be read or has damaged trees; \
             checked an older commit, read-only"
        );
    }
    if !report.older_slots.is_empty() {
        println!("older commit slots: {:?}", report.older_slots);
    }
    if report.no_memory {
        println!("nxfs fsck: not complete");
        return;
    }
    println!(
        "nxfs fsck: {} corruption finding(s), {} leak(s), {} pending",
        report.count(Severity::Corruption),
        report.count(Severity::Leak),
        report.pending.len()
    );
}

/// User and group of this process.
pub(super) fn invoking_user() -> (u32, u32) {
    // SAFETY: getuid/getgid have no preconditions and cannot fail.
    unsafe { (libc::getuid(), libc::getgid()) }
}
