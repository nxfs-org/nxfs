// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! `nxfs features`, `upgrade`, `new-id`, `name` and `grow`: what a volume needs, and
//! what it is called.

use super::*;
use nxfs::engine::fs::{Needs, required_features};
use nxfs::format::feature::{Access, Unknown, Used};
use nxfs::format::registry::Class;

fn class_name(c: Class) -> &'static str {
    match c {
        Class::Incompat => "incompat",
        Class::RoCompat => "ro_compat",
        Class::Compat => "compat",
    }
}

fn feature_line(f: &Used) -> String {
    let mut out = format!(
        "{} {} {}",
        class_name(f.class),
        f.bit,
        f.name.as_deref().unwrap_or("(no name)")
    );
    if f.local {
        out += ", local";
    }
    if let Some(n) = f.count {
        out += &format!(", count {n}");
    }
    if !f.known {
        out += ", NOT KNOWN to this version";
    }
    out
}

fn unknown_line(u: &Unknown) -> String {
    match u {
        Unknown::Feature { class, bit, name } => format!(
            "feature {} {bit} {}",
            class_name(*class),
            name.as_deref().unwrap_or("(no name)")
        ),
        Unknown::Record { tag, version, .. } => format!("record {tag}, version {version}"),
    }
}

/// Message shown when `mount -o compress` is requested on a volume without the
/// `lz4` incompat feature.
pub(super) const NO_LZ4_MOUNT_ERR: &str = "nxfs mount: -o compress requires the lz4 feature, \
    which this volume does not have (format with `nxfs mkfs --lz4`)";

/// True if the newest readable commit across `paths` is understood by this
/// version (not refused for an unknown feature) and does not have `lz4`.
/// Read-only; returns `false` on I/O or format errors so the caller keeps
/// its original mount error.
pub(super) fn lacks_lz4_on_paths<'a>(paths: impl IntoIterator<Item = &'a str>) -> bool {
    let mut newest: Option<Needs> = None;
    for path in paths {
        let Ok(disk) = open_disk(path, true, IN_USE_WAIT) else {
            continue;
        };
        let Ok(n) = required_features(&disk) else {
            continue;
        };
        if newest.as_ref().is_none_or(|b| b.generation < n.generation) {
            newest = Some(n);
        }
    }
    let Some(n) = newest else {
        return false;
    };
    if matches!(n.access, Access::Refused(_)) {
        return false;
    }
    !n.features
        .iter()
        .any(|f| f.class == Class::Incompat && f.bit == nxfs::format::registry::LZ4_FEATURE.bit)
}

/// What the newest commit on the devices of `spec` needs.
fn needs(spec: &str) -> Result<Needs, String> {
    let mut newest: Option<Needs> = None;
    for path in super::members(spec) {
        let disk = open_disk(path, true, IN_USE_WAIT)?;
        let n = required_features(&disk).map_err(|e| format!("{path}: {e}"))?;
        if newest.as_ref().is_none_or(|b| b.generation < n.generation) {
            newest = Some(n);
        }
    }
    newest.ok_or_else(|| USAGE.to_string())
}

pub(super) fn cmd_features(spec: &str) -> Result<(), String> {
    let n = needs(spec)?;
    if n.features.is_empty() {
        println!("no features beyond the first version of the format");
    }
    for f in &n.features {
        println!("{}", feature_line(f));
    }
    let (what, unknown) = match &n.access {
        Access::ReadWrite => ("read and write", &[][..]),
        Access::ReadOnly(u) => ("only read", &u[..]),
        Access::Refused(u) => ("not open", &u[..]),
    };
    println!("this version can {what} the volume");
    for u in unknown {
        println!("  because of {}", unknown_line(u));
    }
    Ok(())
}

pub(super) fn cmd_upgrade(rest: &[String]) -> Result<(), String> {
    let spec = rest.first().ok_or(USAGE)?;
    if let Some(extra) = rest.get(2) {
        return Err(format!("upgrade: unexpected argument {extra}\n{USAGE}"));
    }
    match rest.get(1).map(String::as_str) {
        None => Err(format!("upgrade: --drop-unused is missing\n{USAGE}")),
        Some("--drop-unused") => {
            let mut vol = mount(spec, false)?;
            let off = with_vol!(vol, v => v.drop_unused_features()).map_err(|e| match e {
                NxfsError::Corrupted => "nxfs upgrade: nothing was changed: the volume has \
                                         damage; run nxfs fsck"
                    .to_string(),
                e => err(e),
            })?;
            close(vol)?;
            for name in &off {
                println!("turned off: {name}");
            }
            if off.is_empty() {
                println!("no unused features");
            }
            Ok(())
        }
        Some(other) => Err(format!("upgrade: unexpected argument {other}\n{USAGE}")),
    }
}

pub(super) fn cmd_new_id(spec: &str) -> Result<(), String> {
    let mut vol = mount(spec, false)?;
    let id = with_vol!(vol, v => v.new_public_uuid()).map_err(err)?;
    close(vol)?;
    println!("{}", fmt_uuid(&id));
    Ok(())
}

pub(super) fn cmd_name(spec: &str, name: Option<&String>) -> Result<(), String> {
    let mut vol = mount(spec, name.is_none())?;
    match name {
        Some(name) => {
            with_vol!(vol, v => v.set_volume_name(name)).map_err(err)?;
            close(vol)
        }
        None => {
            println!("{}", with_vol!(vol, v => v.volume_name()));
            Ok(())
        }
    }
}

pub(super) fn cmd_grow(spec: &str, blocks: Option<&String>) -> Result<(), String> {
    let wish = match blocks {
        Some(n) => Some(n.parse::<u64>().map_err(|_| format!("{n}: not a number"))?),
        None => None,
    };
    // (A pool is refused before it is mounted: that could change it already.)
    let is_pool = match members(spec)[..] {
        [path] => is_pool_member(&open_disk(path, true, IN_USE_WAIT)?),
        _ => true,
    };
    if is_pool {
        return Err(
            "grow: a pool gets more space with nxfs add, or with nxfs replace and \
                    larger devices (docs/GUIDE.md 6: one is not always enough)"
                .into(),
        );
    }
    let Vol::Single(mut v) = mount(spec, false)? else {
        return Err("grow: a pool".into());
    };
    if let Some(why) = v.why_read_only() {
        return Err(format!("grow: this volume can only be read: {why}"));
    }
    let (old, device) = (v.total_blocks(), v.store.dev.total_blocks());
    let new = wish.unwrap_or(device);
    if new == old {
        println!("{spec} has {old} blocks already");
        return close(Vol::Single(v));
    }
    let least = old + nxfs::engine::format::TAIL_BLOCKS;
    if new < least {
        return Err(match new < old {
            true => format!("grow: {spec} has {old} blocks: a volume cannot be made smaller"),
            false => format!("grow: {spec} has {old} blocks, and needs {least} or more to grow"),
        });
    }
    v.grow(new).map_err(|e| match e {
        NxfsError::Invalid => format!(
            "grow: {spec} has {old} blocks and cannot get {new}: its device has {device}, and \
             a volume grows 32 times at most, to {MAX_TOTAL_BLOCKS} blocks at most"
        ),
        NxfsError::Corrupted => "grow: the volume has damage: run nxfs repair first".to_string(),
        e => err(e),
    })?;
    close(Vol::Single(v))?;
    println!("{spec}: {old} blocks before, {new} now");
    Ok(())
}
