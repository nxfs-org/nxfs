// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

/// Target for commands that accept either an image path or `--mount <DIR>`.
pub(super) enum Target<'a> {
    Image(&'a str),
    Mount(&'a str),
}

pub(super) fn parse_target(rest: &[String]) -> Result<(Target<'_>, &[String]), String> {
    let first = rest.first().ok_or(USAGE)?.as_str();
    if first == "--mount" {
        let dir = rest
            .get(1)
            .ok_or_else(|| format!("--mount requires a mountpoint directory\n{USAGE}"))?;
        Ok((Target::Mount(dir.as_str()), &rest[2..]))
    } else if let Some(dir) = first.strip_prefix("--mount=") {
        if dir.is_empty() {
            return Err(format!("--mount requires a mountpoint directory\n{USAGE}"));
        }
        Ok((Target::Mount(dir), &rest[1..]))
    } else {
        Ok((Target::Image(first), &rest[1..]))
    }
}

pub(super) fn format_subvols(list: &[SubvolInfo], def: u64) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    for s in list {
        let _ = writeln!(
            out,
            "{:>6} {}{}{}{}{}{} parent {} {}",
            s.id,
            if s.id == def { "default " } else { "" },
            if s.read_only { "read-only " } else { "" },
            if s.encrypted { "encrypted " } else { "" },
            if s.basic { "basic " } else { "" },
            if s.deleting { "deleting " } else { "" },
            if s.damaged { "damaged " } else { "" },
            s.parent,
            String::from_utf8_lossy(&s.name)
        );
    }
    out
}

/// Resolve any subvolume (writable or read-only) by name or numeric id.
/// Name matches take precedence over numeric id matches.
pub(super) fn resolve_subvol_any<'a>(
    subs: &'a [SubvolInfo],
    spec: &str,
) -> Result<&'a SubvolInfo, (i32, String)> {
    if spec.is_empty() {
        return Err((libc::EINVAL, "subvolume name cannot be empty".into()));
    }
    let found = subs.iter().find(|s| s.name == spec.as_bytes()).or_else(|| {
        spec.parse::<u64>()
            .ok()
            .and_then(|id| subs.iter().find(|s| s.id == id))
    });
    match found {
        Some(sv) => Ok(sv),
        None => Err((libc::ENOENT, format!("subvolume '{spec}' not found"))),
    }
}

/// Resolve a read-only subvolume argument by name or numeric id from
/// `list_subvols`, returning `(errno, message)` on failure.
///
/// If an all-digit string matches an existing subvolume name, the name match
/// takes precedence over interpreting the argument as a numeric subvolume id.
pub(super) fn resolve_subvol_errno<'a>(
    subs: &'a [SubvolInfo],
    spec: &str,
    role: &str,
) -> Result<&'a SubvolInfo, (i32, String)> {
    if spec.is_empty() {
        return Err((libc::EINVAL, format!("send: {role} name cannot be empty")));
    }
    let found = subs.iter().find(|s| s.name == spec.as_bytes()).or_else(|| {
        spec.parse::<u64>()
            .ok()
            .and_then(|id| subs.iter().find(|s| s.id == id))
    });
    let Some(sv) = found else {
        return Err((libc::ENOENT, format!("send: {role} '{spec}' not found")));
    };
    if sv.deleting {
        return Err((
            libc::ENOENT,
            format!("send: {role} '{spec}' (id {}) is being deleted", sv.id),
        ));
    }
    if !sv.read_only {
        return Err((
            libc::EINVAL,
            format!(
                "send: {role} '{spec}' (id {}) is writable; only read-only snapshots can be sent",
                sv.id
            ),
        ));
    }
    Ok(sv)
}

/// Resolve a subvolume argument by name or numeric id from `list_subvols`.
///
/// If an all-digit string matches an existing subvolume name, the name match
/// takes precedence over interpreting the argument as a numeric subvolume id.
pub(super) fn resolve_subvol<'a>(
    subs: &'a [SubvolInfo],
    spec: &str,
    role: &str,
) -> Result<&'a SubvolInfo, String> {
    resolve_subvol_errno(subs, spec, role).map_err(|(_, msg)| msg)
}

pub(super) fn cmd_snapshot(args: &[String]) -> Result<(), String> {
    let (target, tail) = parse_target(args)?;
    let name = tail.first().ok_or(USAGE)?;
    let mut ro = false;
    for opt in tail.get(1..).unwrap_or(&[]) {
        match opt.as_str() {
            "--read-only" => ro = true,
            other => return Err(format!("unknown option {other}\n{USAGE}")),
        }
    }
    match target {
        Target::Image(img) => {
            let mut vol = mount(img, false)?;
            let id = with_vol!(vol, v => v.snapshot(name.as_bytes(), ro)).map_err(err)?;
            close(vol)?;
            println!("nxfs: snapshot {name} is subvolume {id}");
        }
        #[cfg(target_os = "linux")]
        Target::Mount(dir) if let Some(on) = module::open(dir) => {
            let id = module::snapshot(&on, name, ro).map_err(|e| match e.raw_os_error() {
                Some(libc::EIO) => format!(
                    "snapshot: {e}: data of a file could not be written since the last snapshot \
                     (see the kernel log). No snapshot was created"
                ),
                _ => format!("snapshot: {e}"),
            })?;
            println!("nxfs: snapshot {name} is subvolume {id}");
        }
        Target::Mount(dir) => {
            // The daemon has the kernel write its page cache back first, so
            // the snapshot holds every write that already returned.
            let mut req = vec!["snapshot", name.as_str()];
            if ro {
                req.push("--read-only");
            }
            let out = ctl::call_simple(dir, &req)?;
            print!("{out}");
        }
    }
    Ok(())
}

pub(super) fn cmd_subvols(args: &[String]) -> Result<(), String> {
    let (target, tail) = parse_target(args)?;
    if let Some(extra) = tail.first() {
        return Err(format!("unknown option {extra}\n{USAGE}"));
    }
    match target {
        Target::Image(img) => {
            let mut vol = mount(img, true)?;
            let (list, def) = with_vol!(vol, v => (v.list_subvols(), v.default_subvol()));
            let def = def.map_err(err)?;
            print!("{}", format_subvols(&list.map_err(err)?, def));
        }
        #[cfg(target_os = "linux")]
        Target::Mount(dir) if let Some(on) = module::open(dir) => {
            let (list, def) = module::list(&on).map_err(|e| format!("subvols: {e}"))?;
            print!("{}", format_subvols(&list, def));
        }
        Target::Mount(dir) => {
            let out = ctl::call_simple(dir, &["subvols"])?;
            print!("{out}");
        }
    }
    Ok(())
}

pub(super) fn cmd_delete_subvol(args: &[String]) -> Result<(), String> {
    let (target, tail) = parse_target(args)?;
    let spec = tail.first().ok_or(USAGE)?;
    if let Some(extra) = tail.get(1) {
        return Err(format!("unknown option {extra}\n{USAGE}"));
    }
    match target {
        Target::Image(img) => {
            let mut vol = mount(img, false)?;
            let subs = with_vol!(vol, v => v.list_subvols()).map_err(err)?;
            let id = resolve_subvol_any(&subs, spec)
                .map_err(|(_, m)| format!("delete-subvol: {m}"))?
                .id;
            with_vol!(vol, v => v.delete_subvol(id)).map_err(err)?;
            close(vol)?;
        }
        #[cfg(target_os = "linux")]
        Target::Mount(dir) if let Some(on) = module::open(dir) => {
            let (subs, def) = module::list(&on).map_err(|e| format!("delete-subvol: {e}"))?;
            let sv =
                resolve_subvol_any(&subs, spec).map_err(|(_, m)| format!("delete-subvol: {m}"))?;
            let id = sv.id;
            module::delete(&on, id).map_err(|e| {
                let why = match e.raw_os_error() {
                    Some(libc::EBUSY) => "is currently mounted or being sent".to_string(),
                    Some(libc::EINVAL) if id == def => "is the default subvolume".to_string(),
                    Some(libc::ENOENT) => "is already being deleted".to_string(),
                    _ => format!("cannot be deleted: {e}"),
                };
                format!("delete-subvol: subvolume '{spec}' (id {id}) {why}")
            })?;
        }
        Target::Mount(dir) => {
            let out = ctl::call_simple(dir, &["delete-subvol", spec.as_str()])?;
            if !out.is_empty() {
                print!("{out}");
            }
        }
    }
    Ok(())
}
