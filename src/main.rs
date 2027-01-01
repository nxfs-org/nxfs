// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! `nxfs`: command-line tools and the FUSE frontend for NXFS.
//!
//! An image argument names one device or a pool's members as a comma-separated list
//! (`a.img,b.img,c.img`); pools are recognised from their labels.

use nxfs::NxfsError;
use nxfs::engine::format::{
    BLOCK, DEFAULT_GROUP_BLOCKS, MAX_TOTAL_BLOCKS, MIN_GROUP_BLOCKS, MIN_TOTAL_BLOCKS,
    PROFILE_MIRROR2, PROFILE_MIRROR3, PROFILE_RAIDZ1, PROFILE_RAIDZ2, PROFILE_SINGLE, WITH_BASIC,
    WITH_LZ4,
};
use nxfs::engine::fs::{
    InodeRef, MountOptions, RepairOptions, S_IFDIR, S_IFLNK, S_IFMT, SubvolInfo, Volume,
};
use nxfs::engine::pool::{
    MAX_MEMBERS, Member, MemberFault, MemberState, Pool, PoolError, PoolOptions, PoolShape,
};
use nxfs::engine::send::{
    FLAG_FINAL, FLAG_LZ4, RECORD_CRC_LEN, RECORD_HEADER_LEN, ReceiveOptions, Record,
    STREAM_VERSION, SendOptions, StreamReader, StreamSink, StreamSource,
};
use nxfs::storage::{BlockDevice, FileDisk};
use std::cell::Cell;
use std::env;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

macro_rules! println {
    ($($t:tt)*) => { crate::print_line(format_args!($($t)*)) };
}

macro_rules! print {
    ($($t:tt)*) => { crate::print_text(format_args!($($t)*)) };
}

/// `eprintln!` that does not panic when standard error is closed: a mount
/// goes on after its terminal is gone.
macro_rules! eprintln {
    ($($t:tt)*) => {{
        let _ = ::std::io::Write::write_fmt(
            &mut ::std::io::stderr(),
            format_args!("{}\n", format_args!($($t)*)),
        );
    }};
}

/// Run `$body` with `$v` bound to the mounted volume of either kind.
macro_rules! with_vol {
    ($vol:expr, $v:ident => $body:expr) => {
        match $vol {
            Vol::Single(ref mut $v) => $body,
            Vol::Pool(ref mut $v, _) => $body,
        }
    };
}

#[path = "cli/clock.rs"]
mod clock;
#[path = "cli/devices.rs"]
mod devices;
#[path = "cli/features.rs"]
mod features;
#[path = "cli/format.rs"]
mod format;
#[path = "cli/members.rs"]
mod members;
#[cfg(target_os = "linux")]
#[path = "cli/module.rs"]
mod module;
#[path = "cli/old_data.rs"]
mod old_data;
#[path = "cli/output.rs"]
mod output;
#[path = "cli/stream.rs"]
mod stream;
#[path = "cli/stream_info.rs"]
mod stream_info;
#[path = "cli/stream_io.rs"]
mod stream_io;
#[path = "cli/subvolumes.rs"]
mod subvolumes;
#[path = "cli/volume.rs"]
mod volume;

use clock::*;
use devices::*;
use format::*;
use members::*;
use old_data::*;
use output::*;
use stream::*;
use stream_info::*;
use stream_io::*;
use subvolumes::*;
use volume::*;

const USAGE: &str = "\
Usage (IMG = an image, a device, or pool members as a,b,c):
  nxfs help | version
  nxfs mkfs <IMG> <blocks> [--lz4] [--profile mirror2|mirror3|raidz1|raidz2|single] [--group <blocks>] [--name <name>] [--basic] [--force]
                                        --basic: keep the first subvolume readable by boot
                                        loaders (no compression, no pool)
                                        --force: overwrite existing content
  nxfs fsck <IMG> [--unlock ...]        read-only check
  nxfs fsck --online <MOUNT>            read-only metadata check of a mounted volume
  nxfs repair <IMG> [--raise-refcounts] [--trust-data] [--salvage] [--drop-tree=<number>] [--unlock ...]
  nxfs statfs <IMG>
  nxfs features <IMG>                   list the features required to open the volume
  nxfs upgrade <IMG> --drop-unused      remove features that are no longer in use
  nxfs name <IMG> [new-name]            show or change the name of the volume ('' for none)
  nxfs new-id <IMG>                     assign a new UUID to a copy of a volume
  nxfs grow <IMG> [blocks]              enlarge the volume to the size of its device, or to the
                                        given number of blocks (extends an image file)
  nxfs ls <IMG> [path]
  nxfs cat <IMG> <path>
  nxfs write <IMG> <path> <content>
  nxfs mkdir <IMG> <path>
  nxfs rm <IMG> <path>
  nxfs snapshot <IMG|--mount DIR> <name> [--read-only]
  nxfs subvols <IMG|--mount DIR>
  nxfs set-default <IMG> <subvol-id>
  nxfs delete-subvol <IMG|--mount DIR> <name|id>
  nxfs send <IMG|--mount DIR> <snapshot> [--parent <snapshot>] [--lz4] [-o FILE|-]
  nxfs receive <IMG> [-i FILE|-] [--name <new-name>] [--basic]
  nxfs send-info [-i FILE|-]
  nxfs crypt create <IMG> <name> [--passphrase | --passphrase-fd N] [--key-file F] [--argon2-mem-mib M] [--recovery-key-out FILE] [--lz4]
  nxfs crypt add-slot <IMG> <name|id> (--key-file F | --passphrase | --passphrase-fd N | --recovery-key | --recovery-key-fd N) (--new-key-file F | --new-passphrase | --new-passphrase-fd N) [--argon2-mem-mib M]
  nxfs crypt remove-slot <IMG> <name|id> <index> (--key-file F | --passphrase | --passphrase-fd N | --recovery-key | --recovery-key-fd N)
  nxfs crypt list-slots <IMG> <name|id>
  nxfs scrub <IMG>                      pools: verify every copy and repair damaged ones
  nxfs members <IMG>                    pools: list the members with their numbers and states
  nxfs rebuild <IMG>                    pools: resynchronise members that missed changes
  nxfs replace <IMG> <number> <NEW> [blocks] [--force]  pools: replace a member with a new device and rebuild it
  nxfs add <IMG> <NEW> [blocks] [--force]  pools: add a member
  nxfs remove <IMG> <number>            pools: move the data off a member and remove it
  nxfs keep <IMG> <number>              pools: cancel an unfinished removal
  nxfs mount <IMG> <mountpoint> [--read-only] [--allow-other|--no-allow-other] [-o <opts>] [--unlock ...]
    --unlock <name|id> (--key-file F | --passphrase | --passphrase-fd N | --recovery-key | --recovery-key-fd N)
              mount: mount this encrypted subvolume; unmounting locks it
              fsck, repair: include its contents (can be repeated)
    mount -o: commit=N  seconds between automatic commits (1-300, default 5)
              degraded  pools: permit writes while members are missing, with reduced redundancy
              part=DEV  pools with diverged members: continue with the part that contains this
                        device (path or uuid) and discard changes that exist only on the others
              ro, dirsync, noatime, strictatime, nodiratime, suid, dev, noexec  as for other
                    file systems (default: relatime, nosuid, nodev)
              sync  commit every call (no batching)
              threads=N  frontend workers for file reads (1-16, default min(4, cores))
              negative_ttl=N  negative dentry cache seconds (0-300, default 1)
              attr_ttl=N  name/attribute cache seconds (0-300, default 30)
              noinline  store the data of small files in separate blocks, not in the tree
              compress  compress new file writes with LZ4 (requires a volume formatted with --lz4)
              nodiscard  do not report freed blocks to the device
              writeback  enable kernel writeback caching (default off)
              control=PATH  override control socket path
              nocontrol  disable the control socket
              subvol=NAME  mount this subvolume or snapshot instead of the default
              subvolid=N  mount subvolume number N instead of the default
  --degraded, --part DEV  before any other command: same as the mount options";

/// Control socket protocol (`NXFSCTL1`, `docs/CONTROL.md`):
/// socket path derivation, directory/peer security checks, wire framing, and
/// client helpers.
mod ctl;

/// The options before the command, and the rest.
fn pool_wish(mut args: &[String]) -> Result<(PoolWish, &[String]), String> {
    let mut wish = PoolWish::default();
    loop {
        match args {
            [a, rest @ ..] if a == "--degraded" => {
                wish.degraded = true;
                args = rest;
            }
            [a, dev, rest @ ..] if a == "--part" => {
                wish.part = Some(dev.clone());
                args = rest;
            }
            _ => return Ok((wish, args)),
        }
    }
}

fn run() -> Result<(), String> {
    let argv: Vec<OsString> = env::args_os().collect();
    let args: Vec<String> = argv
        .iter()
        .map(|a| {
            a.to_str()
                .map(str::to_string)
                .ok_or("arguments must be UTF-8".to_string())
        })
        .collect::<Result<_, _>>()?;
    let (before, args) = pool_wish(args.get(1..).unwrap_or(&[]))?;
    let _ = WISH.set(before);
    let cmd = args.first().map(String::as_str).unwrap_or("");
    let rest = args.get(1..).unwrap_or(&[]);
    let (new_member, force) = match cmd {
        "add" | "replace" => without_force(rest),
        _ => (Vec::new(), false),
    };
    let rest = if force { &new_member } else { rest };
    let img = || rest.first().map(String::as_str).ok_or(USAGE.to_string());
    // Commands with a fixed number of arguments refuse more, instead of
    // doing a part of what was asked.
    let most = match cmd {
        "statfs" | "scrub" | "rebuild" | "members" | "features" | "new-id" => 1,
        "ls" | "cat" | "mkdir" | "rm" | "set-default" | "remove" | "keep" | "name" | "grow" => 2,
        "write" | "add" => 3,
        "replace" => 4,
        _ => usize::MAX,
    };
    if let Some(extra) = rest.get(most) {
        return Err(format!("{cmd}: unexpected argument {extra}\n{USAGE}"));
    }
    match cmd {
        "help" | "--help" | "-h" => println!("{USAGE}"),
        "version" | "--version" | "-V" => println!("nxfs {}", env!("CARGO_PKG_VERSION")),
        "mkfs" => cmd_mkfs(rest)?,
        "fsck" => {
            if rest.first().map(String::as_str) == Some("--online") {
                if let Some(opt) = rest.get(2) {
                    if opt.starts_with("--unlock")
                        || opt == "--key-file"
                        || opt == "--passphrase"
                        || opt == "--passphrase-fd"
                        || opt == "--recovery-key"
                    {
                        return Err(
                            "nxfs fsck --online: --unlock is not used online; locked encrypted subvolumes are checked from their open headers and unlocked ones from the mount"
                                .into(),
                        );
                    }
                    return Err(format!(
                        "nxfs fsck --online: unexpected argument {opt}\n{USAGE}"
                    ));
                }
                let wish = WISH.get();
                if wish.is_some_and(|w| w.degraded || w.part.is_some()) {
                    return Err(
                        "nxfs fsck --online: --degraded and --part do not apply to a mounted volume"
                            .into(),
                    );
                }
                let mount = rest.get(1).map(String::as_str).ok_or_else(|| {
                    format!("nxfs fsck --online requires a mountpoint or control socket\n{USAGE}")
                })?;
                #[cfg(target_os = "linux")]
                if let Some(on) = module::open(mount) {
                    return module::check(&on);
                }
                let mut stream = ctl::connect(mount)?;
                ctl::write_request(&mut stream, &["fsck"])
                    .map_err(|e| format!("write control request: {e}"))?;
                let mut out = io::stdout();
                let (errno, msg) = ctl::read_stream_chunks(&mut stream, |chunk| {
                    out.write_all(chunk)
                        .map_err(|e| format!("write stdout: {e}"))
                })?;
                let _ = out.flush();
                if errno != 0 {
                    return Err(if msg.is_empty() {
                        format!("nxfs fsck --online: failed (errno {errno})")
                    } else {
                        msg
                    });
                }
                return Ok(());
            }
            let mut unlock = Vec::new();
            let mut i = 1;
            while i < rest.len() {
                if rest[i] == "--online" {
                    return Err(format!(
                        "nxfs fsck: --online must come before <MOUNT>\n{USAGE}"
                    ));
                }
                if !crypt_cli::parse_unlock(rest, &mut i, &mut unlock)? {
                    return Err(format!("unknown option {}\n{USAGE}", rest[i]));
                }
                i += 1;
            }
            crypt_cli::check_unlock_args(&unlock)?;
            let mut vol = mount(img()?, true)?;
            let damaged = with_vol!(vol, v => crypt_cli::unlock_for_check(v, &unlock, false))?;
            let r = with_vol!(vol, v => v.check());
            for d in &damaged {
                println!("CORRUPT: {d}");
            }
            print_report(&r);
            for w in member_warnings(&vol) {
                println!("{w}");
            }
            if !r.ok() || !damaged.is_empty() {
                return Err(if r.no_memory && damaged.is_empty() {
                    "nxfs fsck: not enough memory".into()
                } else {
                    "nxfs fsck: problems found".into()
                });
            }
        }
        "repair" => {
            let mut opts = RepairOptions::default();
            let mut unlock = Vec::new();
            let mut i = 1;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--raise-refcounts" => opts.raise_refcounts = true,
                    "--trust-data" => opts.trust_data = true,
                    "--salvage" => opts.salvage = true,
                    o if o.starts_with("--drop-tree=") => {
                        let n = &o["--drop-tree=".len()..];
                        let n = n.parse().map_err(|_| format!("{o}: not a number"))?;
                        opts.drop_tree = Some(n);
                    }
                    _ if crypt_cli::parse_unlock(rest, &mut i, &mut unlock)? => {}
                    other => return Err(format!("unknown option {other}\n{USAGE}")),
                }
                i += 1;
            }
            crypt_cli::check_unlock_args(&unlock)?;
            // Only repair itself reclaims, once free space is right: not the
            // mount, and not the close after a repair that had to stop.
            let mut mount_opts = usual_options();
            mount_opts.reclaim_on_request = true;
            let mut vol = mount_with_opts(img()?, false, &mount_opts, IN_USE_WAIT, &wish())?;
            let damaged = with_vol!(vol, v => crypt_cli::unlock_for_check(v, &unlock, true))?;
            for d in &damaged {
                println!("refused: {d}");
            }
            let before = with_vol!(vol, v => v.statfs()).2;
            // Told before the old tree goes. (If nobody can read it, this panics, and
            // the next salvage tells it again.)
            let tell: fn(&str) = |l| println!("LOST: {l}");
            with_vol!(vol, v => v.set_tell_lost(Some(tell)));
            let log = with_vol!(vol, v => v.repair(opts).map_err(|e| match v.why_read_only() {
                Some(why) => format!("nxfs repair: nothing was written: {why}"),
                None => err(e),
            }))?;
            let changed = with_vol!(vol, v => v.statfs()).2 != before;
            for a in &log.actions {
                println!("repaired: {a}");
            }
            for r in &log.refused {
                println!("refused: {r}");
            }
            for l in &log.lost[log.lost_told..] {
                println!("LOST: {l}");
            }
            // Before the close, which would write to a device that may fail.
            if let Some(why) = &log.stopped {
                return Err(format!("nxfs repair: {why}"));
            }
            print_report(&log.after);
            let ok = log.after.ok() && damaged.is_empty();
            // A close writes a commit slot over the oldest one: not after a
            // repair that stopped without a change.
            if changed {
                close(vol)?;
            }
            if !ok {
                return Err("nxfs repair: problems remain".into());
            }
            if log.refused.iter().any(|r| r.starts_with("--drop-tree=")) {
                return Err("nxfs repair: the volume is in order, and nothing was given up".into());
            }
            if !log.lost.is_empty() {
                return Err(
                    "nxfs repair: the volume is in order, but data is lost: see LOST above".into(),
                );
            }
        }
        "features" => features::cmd_features(img()?)?,
        "upgrade" => features::cmd_upgrade(rest)?,
        "name" => features::cmd_name(img()?, rest.get(1))?,
        "new-id" => features::cmd_new_id(img()?)?,
        "grow" => features::cmd_grow(img()?, rest.get(1))?,
        "statfs" => {
            let mut vol = mount(img()?, true)?;
            let (total, used, generation) = with_vol!(vol, v => v.statfs());
            // (A pool makes chunks when it needs them.)
            let total = total.saturating_add(with_vol!(vol, v => v.store.growable()));
            // (Free for file data, without what the volume keeps for itself.)
            let available = with_vol!(vol, v => v.store.data_available());
            println!(
                "blocks {total} used {used} free {} generation {generation} available {}",
                total - used,
                available.min(total - used)
            );
            if let Some(why) = with_vol!(vol, v => v.why_read_only().cloned()) {
                println!("WARNING: this volume can only be read: {why}");
            }
            for w in member_warnings(&vol) {
                println!("{w}");
            }
        }
        "ls" => {
            let mut vol = mount(img()?, true)?;
            let path = rest.get(1).map(String::as_str).unwrap_or("/");
            with_vol!(vol, v => {
                let dir = resolve(v, path)?;
                let mut cookie = 0;
                loop {
                    let ents = v.readdir(dir, cookie, 256).map_err(err)?;
                    if ents.is_empty() {
                        break;
                    }
                    for e in &ents {
                        let r = v.inode_ref(e.ino).map_err(err)?;
                        let a = v.getattr(r).map_err(err)?;
                        let kind = match a.mode & S_IFMT {
                            S_IFDIR => 'd',
                            S_IFLNK => 'l',
                            _ => '-',
                        };
                        println!("{kind} {:o} {:>10} {}", a.mode & 0o7777, a.size, String::from_utf8_lossy(&e.name));
                        cookie = e.next;
                    }
                }
                Ok::<(), String>(())
            })?;
        }
        "cat" => {
            let mut vol = mount(img()?, true)?;
            let path = rest.get(1).ok_or(USAGE)?;
            with_vol!(vol, v => {
                let f = resolve(v, path)?;
                let a = v.getattr(f).map_err(err)?;
                if a.mode & S_IFMT == S_IFDIR {
                    return Err(format!("{path}: {}", NxfsError::IsDir));
                }
                let size = a.size;
                let mut out = io::stdout().lock();
                let mut off = 0u64;
                let mut buf = vec![0u8; 1 << 20];
                while off < size {
                    let n = v.read_at(f, off, &mut buf).map_err(err)?;
                    if n == 0 {
                        break;
                    }
                    out.write_all(&buf[..n]).map_err(|e| e.to_string())?;
                    off += n as u64;
                }
                Ok::<(), String>(())
            })?;
        }
        "write" => {
            let (path, content) = (rest.get(1).ok_or(USAGE)?, rest.get(2).ok_or(USAGE)?);
            let mut vol = mount(img()?, false)?;
            let done = with_vol!(vol, v => {
                let (dir, name) = split_parent(v, path)?;
                let f = match v.lookup(dir, name.as_bytes()) {
                    Ok(f) => {
                        v.truncate(f, 0).map_err(err)?;
                        f
                    }
                    Err(NxfsError::NotFound) => v.create(dir, name.as_bytes(), 0o644).map_err(err)?,
                    Err(e) => return Err(err(e)),
                };
                v.write_at(f, 0, content.as_bytes()).map_err(err)
            })?;
            close(vol)?;
            // (A long write that fails later on says how far it came.)
            if done < content.len() {
                return Err(format!(
                    "{path}: only {done} of {} bytes were written: no space left, or an I/O error",
                    content.len()
                ));
            }
        }
        "mkdir" => {
            let path = rest.get(1).ok_or(USAGE)?;
            let mut vol = mount(img()?, false)?;
            with_vol!(vol, v => {
                let (dir, name) = split_parent(v, path)?;
                v.mkdir(dir, name.as_bytes(), 0o755).map_err(err)?;
                Ok::<(), String>(())
            })?;
            close(vol)?;
        }
        "rm" => {
            let path = rest.get(1).ok_or(USAGE)?;
            let mut vol = mount(img()?, false)?;
            with_vol!(vol, v => {
                let (dir, name) = split_parent(v, path)?;
                let t = v.lookup(dir, name.as_bytes()).map_err(err)?;
                if v.getattr(t).map_err(err)?.mode & S_IFMT == S_IFDIR {
                    v.rmdir(dir, name.as_bytes()).map_err(err)?;
                } else {
                    v.unlink(dir, name.as_bytes()).map_err(err)?;
                }
                Ok::<(), String>(())
            })?;
            close(vol)?;
        }
        "snapshot" => cmd_snapshot(rest)?,
        "subvols" => cmd_subvols(rest)?,
        "crypt" => crypt_cli::cmd_crypt(rest)?,
        "set-default" => {
            let id: u64 = rest
                .get(1)
                .ok_or(USAGE)?
                .parse()
                .map_err(|_| "subvolume id must be a number".to_string())?;
            let mut vol = mount(img()?, false)?;
            with_vol!(vol, v => v.set_default_subvol(id)).map_err(err)?;
            close(vol)?;
        }
        "delete-subvol" => cmd_delete_subvol(rest)?,
        "send" => cmd_send(rest)?,
        "receive" => cmd_receive(rest)?,
        "send-info" => cmd_send_info(rest)?,
        "scrub" => cmd_scrub(img()?)?,
        "rebuild" => cmd_rebuild(img()?)?,
        "members" => cmd_members(img()?)?,
        "keep" => cmd_keep(rest)?,
        "replace" => cmd_replace(rest, force)?,
        "add" => cmd_add(rest, force)?,
        "remove" => cmd_remove(rest)?,
        #[cfg(feature = "fuse")]
        shutdown::GUARD_COMMAND => shutdown::guard_main(rest)?,
        #[cfg(feature = "fuse")]
        "mount" => {
            let args = fuse::parse_mount_args(rest.get(1..).ok_or(USAGE)?, USAGE)?;
            let (durability, commit_every) = fuse::mount_durability(&args);
            let mut vol_opts = MountOptions::default();
            vol_opts.atime = args.atime;
            vol_opts.no_dir_atime = args.no_dir_atime;
            vol_opts.locality = args.locality;
            vol_opts.inline_data = args.inline;
            vol_opts.compress = args.compress;
            fuse::background_work(&args, &mut vol_opts);
            let before = wish();
            let wish = PoolWish {
                degraded: args.degraded || before.degraded,
                part: args.part.clone().or(before.part),
            };
            let mut vol =
                mount_with_opts(img()?, args.read_only, &vol_opts, MOUNT_IN_USE_WAIT, &wish)?;
            if let Err(e) = with_vol!(
                vol,
                v => fuse::select_mount_subvol(v, args.subvol.as_ref(), args.unlock.as_ref())
            ) {
                // The reason matters more than a failing close after it.
                let _ = close(vol);
                return Err(e);
            }
            if !with_vol!(vol, v => v.is_any_selected()) {
                let _ = close(vol);
                return Err(format!("nxfs mount: {}", NxfsError::NoDefaultSubvolume));
            }
            for w in member_warnings(&vol) {
                eprintln!("nxfs: {w}");
            }
            for s in with_vol!(vol, v => v.list_subvols()).map_err(err)? {
                if s.damaged {
                    eprintln!(
                        "nxfs: WARNING: subvolume {} is damaged, and can at most be read: run `nxfs repair`",
                        s.id
                    );
                }
            }
            println!("nxfs: mounting {} at {}", img()?, args.mountpoint);
            let rebuild: Option<fuse::RebuildStep<_>> = match &vol {
                Vol::Pool(v, _) if has_to_catch_up(v) => Some(Volume::rebuild),
                _ => None,
            };
            match vol {
                Vol::Single(v) => fuse::serve(
                    v,
                    &args.mountpoint,
                    args.read_only,
                    args.allow_other,
                    args.vfs,
                    durability,
                    commit_every,
                    args.threads,
                    args.negative_ttl,
                    args.attr_ttl,
                    args.writeback,
                    &args.control,
                    None,
                )?,
                Vol::Pool(v, _) => fuse::serve(
                    v,
                    &args.mountpoint,
                    args.read_only,
                    args.allow_other,
                    args.vfs,
                    durability,
                    commit_every,
                    args.threads,
                    args.negative_ttl,
                    args.attr_ttl,
                    args.writeback,
                    &args.control,
                    rebuild,
                )?,
            }
        }
        _ => return Err(USAGE.to_string()),
    }
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("{e}");
        std::process::exit(1);
    }
    if let Err(e) = io::stdout().flush() {
        output_failed(&e);
    }
    if OUTPUT_FAILED.load(std::sync::atomic::Ordering::Relaxed) {
        std::process::exit(1);
    }
}

mod crypt_cli;

#[cfg(feature = "fuse")]
mod acl;

#[cfg(feature = "fuse")]
mod shutdown;

/// The FUSE frontend (feature `fuse`). Access to the mounted volume is
/// synchronised behind `Arc<RwLock<Option<Volume<D>>>>`, shared with the
/// optional background committer thread: `&self`-capable read handlers run
/// concurrently under the read lock while mutating calls and commits take
/// the exclusive write lock (G7a).
#[cfg(feature = "fuse")]
mod fuse;

#[cfg(test)]
mod ctl_tests;

#[cfg(test)]
mod same_file_tests;
