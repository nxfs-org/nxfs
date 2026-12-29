// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

pub const DEFAULT_COMMIT_SECS: u32 = 5;

pub(super) const MIN_COMMIT_SECS: u32 = 1;

pub(super) const MAX_COMMIT_SECS: u32 = 300;

pub(super) const BATCH_MAX_DIRTY_NODES: usize = 2048;

pub(super) const TTL: Duration = Duration::from_secs(1);

pub(super) const MAX_NEGATIVE_TTL_SECS: u32 = 300;

/// Default name/attribute cache time. The volume lock makes this daemon
/// the only writer, and the kernel invalidates cached attributes on its
/// own changes, so a longer cache is coherent and saves round trips.
pub(super) const ATTR_TTL: Duration = Duration::from_secs(30);

/// FUSE's root inode number.
pub(super) const FUSE_ROOT: u64 = 1;

/// Controls whether `MountOption::AllowOther` is added alongside `DefaultPermissions`.
///
/// - `Auto` (default): enables `AllowOther` when invoked as effective root (`geteuid() == 0`)
///   so multi-user access works under kernel `default_permissions`, while keeping unprivileged
///   mounts owner-only so systems without `user_allow_other` in `/etc/fuse.conf` continue to mount.
/// - `Always` (`--allow-other`): forces `AllowOther` (and matching `fuser` `SessionACL::All`);
///   non-root mounts still require `user_allow_other` in `/etc/fuse.conf`.
/// - `Never` (`--no-allow-other`): forces owner-only (`SessionACL::Owner`), even as root.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AllowOtherMode {
    Auto,
    Always,
    Never,
}

/// Kernel VFS mount flags forwarded via `fuser::MountOption`.
///
/// Defaults to safe FUSE posture (`nodev,nosuid`, `exec`, `async`), matching `fuser` and
/// `mount.fuse3(8)` so device-node access and setuid/setgid execution require explicit opt-in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VfsMountFlags {
    pub suid: bool,
    pub dev: bool,
    pub no_exec: bool,
    pub sync: bool,
    pub dir_sync: bool,
}

/// Control socket configuration for `nxfs mount`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlSocketOpt {
    /// Default `$XDG_RUNTIME_DIR/nxfs/<id>.sock` (or `/run/nxfs/<id>.sock` for root).
    Default,
    /// Explicit override from `-o control=PATH`.
    Path(String),
    /// Disabled via `-o nocontrol`.
    Disabled,
}

/// Subvolume selected at mount time via `-o subvol=NAME` or `-o subvolid=N`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubvolOpt {
    Name(String),
    Id(u64),
}

impl std::fmt::Display for SubvolOpt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Name(name) => write!(f, "subvol={name}"),
            Self::Id(id) => write!(f, "subvolid={id}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountArgs {
    pub mountpoint: String,
    pub read_only: bool,
    pub allow_other: AllowOtherMode,
    pub atime: AtimeMode,
    pub no_dir_atime: bool,
    pub locality: bool,
    /// Data of small files goes into the tree (`-o noinline`: not).
    pub inline: bool,
    /// Compress new file writes with LZ4 (`-o compress`; default off).
    pub compress: bool,
    /// Tell the device about blocks that are free (`-o nodiscard`: not).
    pub discard: bool,
    pub degraded: bool,
    /// Go on with the part of a pool that this device belongs to.
    pub part: Option<String>,
    pub vfs: VfsMountFlags,
    pub commit_secs: Option<u32>,
    pub threads: usize,
    pub negative_ttl: Duration,
    pub attr_ttl: Duration,
    pub writeback: bool,
    pub control: ControlSocketOpt,
    /// Subvolume or snapshot selected by `-o subvol=` or `-o subvolid=`.
    pub subvol: Option<SubvolOpt>,
    /// The encrypted subvolume to mount instead of the default one.
    pub unlock: Option<crate::crypt_cli::UnlockArg>,
}

pub fn mount_durability(args: &MountArgs) -> (Durability, Option<Duration>) {
    if args.read_only || args.vfs.sync {
        (Durability::PerCall, None)
    } else {
        let secs = args.commit_secs.unwrap_or(DEFAULT_COMMIT_SECS);
        (
            Durability::Batched {
                max_dirty_nodes: BATCH_MAX_DIRTY_NODES,
            },
            Some(Duration::from_secs(u64::from(secs))),
        )
    }
}

/// Who frees deleted files, and who tells the device about blocks that are free: the
/// thread that commits, if there is one, so that no program waits for it.
pub fn background_work(args: &MountArgs, opts: &mut MountOptions) {
    let thread = mount_durability(args).1.is_some();
    opts.defer_reclaim = thread;
    opts.discards = match (args.discard, thread) {
        (false, _) => Discards::Never,
        (true, true) => Discards::OnRequest,
        (true, false) => Discards::InCommit,
    };
}

pub(super) fn apply_comma_mount_options(
    spec: &str,
    usage: &str,
    out: &mut MountArgs,
) -> Result<(), String> {
    if spec.is_empty() {
        return Err(format!("empty -o option list\n{usage}"));
    }
    for opt in spec.split(',') {
        if let Some(val) = opt.strip_prefix("commit=") {
            let n = val
                .parse::<u32>()
                .ok()
                .filter(|n| (MIN_COMMIT_SECS..=MAX_COMMIT_SECS).contains(n));
            let Some(n) = n else {
                return Err(format!(
                    "invalid mount option '{opt}': commit= must be in {MIN_COMMIT_SECS}..={MAX_COMMIT_SECS}\n{usage}"
                ));
            };
            out.commit_secs = Some(n);
            continue;
        }
        if let Some(val) = opt.strip_prefix("threads=") {
            let n = val.parse::<usize>().ok().filter(|n| (1..=16).contains(n));
            let Some(n) = n else {
                return Err(format!(
                    "invalid mount option '{opt}': threads= must be 1..16\n{usage}"
                ));
            };
            out.threads = n;
            continue;
        }
        if let Some(val) = opt.strip_prefix("negative_ttl=") {
            let Some(n) = val
                .parse::<u32>()
                .ok()
                .filter(|n| *n <= MAX_NEGATIVE_TTL_SECS)
            else {
                return Err(format!(
                    "invalid mount option '{opt}': negative_ttl= must be in 0..={MAX_NEGATIVE_TTL_SECS}\n{usage}"
                ));
            };
            out.negative_ttl = Duration::from_secs(u64::from(n));
            continue;
        }
        if let Some(val) = opt.strip_prefix("attr_ttl=") {
            let Some(n) = val
                .parse::<u32>()
                .ok()
                .filter(|n| *n <= MAX_NEGATIVE_TTL_SECS)
            else {
                return Err(format!(
                    "invalid mount option '{opt}': attr_ttl= must be in 0..={MAX_NEGATIVE_TTL_SECS}\n{usage}"
                ));
            };
            out.attr_ttl = Duration::from_secs(u64::from(n));
            continue;
        }
        if let Some(val) = opt.strip_prefix("part=") {
            out.part = Some(val.to_string());
            continue;
        }
        if let Some(val) = opt.strip_prefix("control=") {
            if val.is_empty() {
                return Err(format!(
                    "invalid mount option '{opt}': control= requires a socket path\n{usage}"
                ));
            }
            out.control = ControlSocketOpt::Path(val.to_string());
            continue;
        }
        if let Some(val) = opt.strip_prefix("subvol=") {
            if val.is_empty() {
                return Err(format!(
                    "invalid mount option '{opt}': subvol= requires a subvolume name \
                     (use subvolid=256 for the unnamed initial subvolume)\n{usage}"
                ));
            }
            if out.subvol.is_some() {
                return Err(format!(
                    "subvol=/subvolid= cannot be specified more than once\n{usage}"
                ));
            }
            out.subvol = Some(SubvolOpt::Name(val.to_string()));
            continue;
        }
        if let Some(val) = opt.strip_prefix("subvolid=") {
            let id = (!val.is_empty() && val.bytes().all(|b| b.is_ascii_digit()))
                .then(|| val.parse::<u64>().ok())
                .flatten();
            let Some(id) = id else {
                return Err(format!(
                    "invalid mount option '{opt}': subvolid= must be a non-negative integer\n{usage}"
                ));
            };
            if out.subvol.is_some() {
                return Err(format!(
                    "subvol=/subvolid= cannot be specified more than once\n{usage}"
                ));
            }
            out.subvol = Some(SubvolOpt::Id(id));
            continue;
        }
        match opt {
            "ro" => out.read_only = true,
            "rw" => out.read_only = false,
            "relatime" => out.atime = AtimeMode::Relatime,
            "strictatime" | "atime" => out.atime = AtimeMode::StrictAtime,
            "noatime" => {
                out.atime = AtimeMode::NoAtime;
                out.no_dir_atime = true;
            }
            "nodiratime" => out.no_dir_atime = true,
            "diratime" => out.no_dir_atime = false,
            "locality" => out.locality = true,
            "nolocality" => out.locality = false,
            "inline" => out.inline = true,
            "noinline" => out.inline = false,
            "compress" => out.compress = true,
            "nocompress" => out.compress = false,
            "discard" => out.discard = true,
            "nodiscard" => out.discard = false,
            "degraded" => out.degraded = true,
            "suid" => out.vfs.suid = true,
            "nosuid" => out.vfs.suid = false,
            "dev" => out.vfs.dev = true,
            "nodev" => out.vfs.dev = false,
            "noexec" => out.vfs.no_exec = true,
            "exec" => out.vfs.no_exec = false,
            "sync" => out.vfs.sync = true,
            "async" => out.vfs.sync = false,
            "dirsync" => out.vfs.dir_sync = true,
            "writeback" => out.writeback = true,
            "nowriteback" => out.writeback = false,
            "nocontrol" => out.control = ControlSocketOpt::Disabled,
            "allow_other" => {
                if out.allow_other == AllowOtherMode::Never {
                    return Err(format!(
                        "allow_other cannot be combined with --no-allow-other\n{usage}"
                    ));
                }
                out.allow_other = AllowOtherMode::Always;
            }
            "default_permissions" => {}
            "" => return Err(format!("empty entry in -o option list '{spec}'\n{usage}")),
            other => return Err(format!("unknown mount option '{other}'\n{usage}")),
        }
    }
    Ok(())
}

/// Default worker count: file reads from up to four clients run at
/// once. Measured equal to `threads=1` for a single client once only
/// file reads go to the pool (see `dispatch_shared`).
pub(super) fn default_threads() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get().min(4))
}

pub fn parse_mount_args(args: &[String], usage: &str) -> Result<MountArgs, String> {
    let mountpoint = args.first().ok_or(usage)?.clone();
    let mut out = MountArgs {
        mountpoint,
        read_only: false,
        allow_other: AllowOtherMode::Auto,
        atime: AtimeMode::Relatime,
        no_dir_atime: false,
        locality: false,
        inline: true,
        compress: false,
        discard: true,
        degraded: false,
        part: None,
        vfs: VfsMountFlags::default(),
        commit_secs: None,
        threads: default_threads(),
        negative_ttl: TTL,
        attr_ttl: ATTR_TTL,
        writeback: false,
        control: ControlSocketOpt::Default,
        subvol: None,
        unlock: None,
    };
    let mut unlock = Vec::new();
    let mut i = 1usize;
    while i < args.len() {
        if crate::crypt_cli::parse_unlock(args, &mut i, &mut unlock)? {
            i += 1;
            continue;
        }
        let arg = args[i].as_str();
        match arg {
            "--read-only" => out.read_only = true,
            "--allow-other" => {
                if out.allow_other == AllowOtherMode::Never {
                    return Err(format!(
                        "--allow-other cannot be combined with --no-allow-other\n{usage}"
                    ));
                }
                out.allow_other = AllowOtherMode::Always;
            }
            "--no-allow-other" => {
                if out.allow_other == AllowOtherMode::Always {
                    return Err(format!(
                        "--no-allow-other cannot be combined with --allow-other\n{usage}"
                    ));
                }
                out.allow_other = AllowOtherMode::Never;
            }
            "-o" => {
                i += 1;
                let spec = args
                    .get(i)
                    .ok_or_else(|| format!("-o requires an argument\n{usage}"))?;
                apply_comma_mount_options(spec, usage, &mut out)?;
            }
            s if s.starts_with("-o") && s.len() > 2 => {
                apply_comma_mount_options(&s[2..], usage, &mut out)?;
            }
            other => return Err(format!("unknown option {other}\n{usage}")),
        }
        i += 1;
    }
    if out.commit_secs.is_some() && out.vfs.sync {
        return Err(format!("commit= cannot be combined with sync\n{usage}"));
    }
    crate::crypt_cli::check_unlock_args(&unlock)?;
    out.unlock = unlock.pop();
    if !unlock.is_empty() {
        return Err("a mount shows one subvolume: give --unlock once".into());
    }
    Ok(out)
}

/// Resolve `-o subvol=NAME` or `-o subvolid=N` against `subs`.
///
/// `SubvolOpt::Name` matches only by exact subvolume name (never falling
/// back to numeric id); `SubvolOpt::Id` matches only by subvolume id.
/// Subvolumes that are being deleted are refused.
pub fn resolve_mount_subvol<'a>(
    subs: &'a [SubvolInfo],
    spec: &SubvolOpt,
) -> Result<&'a SubvolInfo, String> {
    match spec {
        SubvolOpt::Name(name) => {
            let Some(sv) = subs.iter().find(|s| s.name == name.as_bytes()) else {
                return Err(format!("nxfs mount: subvolume '{name}' not found"));
            };
            if sv.deleting {
                return Err(format!(
                    "nxfs mount: subvolume '{name}' (id {}) is being deleted",
                    sv.id
                ));
            }
            Ok(sv)
        }
        SubvolOpt::Id(id) => {
            let Some(sv) = subs.iter().find(|s| s.id == *id) else {
                return Err(format!("nxfs mount: subvolume id {id} not found"));
            };
            if sv.deleting {
                return Err(format!("nxfs mount: subvolume id {id} is being deleted"));
            }
            Ok(sv)
        }
    }
}

/// Select the subvolume requested by `-o subvol=` / `-o subvolid=` and/or
/// `--unlock` on an already-opened volume.
pub fn select_mount_subvol<D: BlockDevice>(
    v: &mut Volume<D>,
    subvol: Option<&SubvolOpt>,
    unlock: Option<&crate::crypt_cli::UnlockArg>,
) -> Result<(), String> {
    match (subvol, unlock) {
        (None, None) => Ok(()),
        (None, Some(arg)) => crate::crypt_cli::unlock_for_mount(v, arg),
        (Some(spec), Some(arg)) => {
            let subs = v.list_subvols().map_err(super::super::err)?;
            let sv = resolve_mount_subvol(&subs, spec)?;
            let unlock_id = crate::crypt_cli::resolve_unlock_target(v, arg)?;
            if sv.id != unlock_id {
                return Err(format!(
                    "nxfs mount: a mount shows one subvolume: {spec} (id {}) and --unlock {} (id {unlock_id}) select different subvolumes",
                    sv.id,
                    arg.target()
                ));
            }
            crate::crypt_cli::unlock_for_mount(v, arg)
        }
        (Some(spec), None) => {
            let subs = v.list_subvols().map_err(super::super::err)?;
            let sv = resolve_mount_subvol(&subs, spec)?;
            let id = sv.id;
            match v.select_subvol_now(id) {
                Ok(()) => Ok(()),
                Err(NxfsError::Locked) => {
                    let target = match spec {
                        SubvolOpt::Name(name) => name.clone(),
                        SubvolOpt::Id(_) => id.to_string(),
                    };
                    Err(format!(
                        "nxfs mount: subvolume {spec} (id {id}) is encrypted and locked; mount it with --unlock {target} and a key option"
                    ))
                }
                Err(e) => Err(format!(
                    "nxfs mount: cannot select {spec} (id {id}): {}",
                    super::super::err(e)
                )),
            }
        }
    }
}

pub(super) fn effective_allow_other(mode: AllowOtherMode, is_root: bool) -> bool {
    match mode {
        AllowOtherMode::Auto => is_root,
        AllowOtherMode::Always => true,
        AllowOtherMode::Never => false,
    }
}

/// Build FUSE mount options so kernel mount options and `fuser`'s `SessionACL` match.
///
/// Note: `AllowOther` is never combined with `AllowRoot`, because `fuser::Session::new`
/// selects `SessionACL::RootAndOwner` if `AllowRoot` is present and only selects
/// `SessionACL::All` when `AllowOther` is used without `AllowRoot`.
pub(super) fn build_mount_options(
    ro: bool,
    is_root: bool,
    allow_other: AllowOtherMode,
    atime: AtimeMode,
    vfs: VfsMountFlags,
) -> Vec<MountOption> {
    let mut options = vec![
        MountOption::FSName("nxfs".to_string()),
        MountOption::Subtype("nxfs".to_string()),
        // The kernel enforces mode/uid/gid permission checks.
        MountOption::DefaultPermissions,
    ];
    if effective_allow_other(allow_other, is_root) {
        options.push(MountOption::AllowOther);
    }
    options.push(if ro { MountOption::RO } else { MountOption::RW });
    options.push(if vfs.dev {
        MountOption::Dev
    } else {
        MountOption::NoDev
    });
    options.push(if vfs.suid {
        MountOption::Suid
    } else {
        MountOption::NoSuid
    });
    if vfs.no_exec {
        options.push(MountOption::NoExec);
    }
    if vfs.sync {
        options.push(MountOption::Sync);
    }
    if vfs.dir_sync {
        options.push(MountOption::DirSync);
    }
    match atime {
        AtimeMode::NoAtime => options.push(MountOption::NoAtime),
        AtimeMode::Relatime | AtimeMode::StrictAtime => options.push(MountOption::Atime),
    }
    options
}
