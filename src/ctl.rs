// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use std::env;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use nxfs::engine::format::siphash24;

/// Protocol magic header line sent at the start of every request.
pub const MAGIC_LINE: &[u8] = b"NXFSCTL1\n";
/// Fixed 16-byte SipHash-2-4 domain key for deriving the default control
/// socket id from a canonical mountpoint path.
const HASH_KEY: &[u8; 16] = b"NXFSCTL1-MNTID00";
/// Maximum argument count accepted in a single control request.
pub const MAX_ARGS: usize = 16;
/// Maximum byte length of a single control request argument.
pub const MAX_ARG_LEN: usize = 4096;
/// Maximum byte length of a control status message (1 MiB).
pub const MAX_MSG_LEN: usize = 1 << 20;
/// Maximum byte length of a single framed send chunk (16 MiB).
pub const MAX_SEND_CHUNK: usize = 16 << 20;

/// Stable 16-hex-character identifier for a canonical mountpoint path
/// (SipHash-2-4 with domain key `NXFSCTL1-MNTID00`).
pub fn mountpoint_id(canonical_path: &Path) -> String {
    let h = siphash24(HASH_KEY, canonical_path.as_os_str().as_bytes());
    format!("{h:016x}")
}

/// Derive the default control socket path for `canonical_mountpoint` given
/// an optional `XDG_RUNTIME_DIR` value and effective user id.
///
/// Uses `$XDG_RUNTIME_DIR/nxfs/<id>.sock` when `XDG_RUNTIME_DIR` is set and
/// non-empty, `/run/nxfs/<id>.sock` when unset and `euid == 0`, and fails
/// otherwise.
pub fn default_socket_path_for(
    canonical_mountpoint: &Path,
    xdg_runtime_dir: Option<&str>,
    euid: u32,
) -> Result<PathBuf, String> {
    let dir = match xdg_runtime_dir {
        Some(d) if !d.is_empty() => PathBuf::from(d).join("nxfs"),
        _ if euid == 0 => PathBuf::from("/run/nxfs"),
        _ => {
            return Err(
                "XDG_RUNTIME_DIR is unset (and not running as root); cannot determine control socket directory"
                    .into(),
            );
        }
    };
    Ok(dir.join(format!("{}.sock", mountpoint_id(canonical_mountpoint))))
}

/// Resolve the socket path a CLI client connects to for `--mount <arg>`.
///
/// If `<arg>` already names a Unix domain socket (for example a custom
/// `-o control=PATH`), connect to it directly; otherwise `<arg>` must be an
/// existing mountpoint directory, which is canonicalized and hashed to the
/// default socket path.
pub fn resolve_client_socket_path(mount_arg: &str) -> Result<PathBuf, String> {
    let meta =
        std::fs::metadata(mount_arg).map_err(|e| format!("mountpoint '{mount_arg}': {e}"))?;
    if meta.file_type().is_socket() {
        return Ok(PathBuf::from(mount_arg));
    }
    if !meta.file_type().is_dir() {
        return Err(format!(
            "mountpoint '{mount_arg}' is not a directory or control socket"
        ));
    }
    let canon =
        std::fs::canonicalize(mount_arg).map_err(|e| format!("canonicalize '{mount_arg}': {e}"))?;
    let xdg = env::var("XDG_RUNTIME_DIR").ok();
    // SAFETY: geteuid has no preconditions and cannot fail.
    let euid = unsafe { libc::geteuid() };
    default_socket_path_for(&canon, xdg.as_deref(), euid)
}

/// Pure metadata check for a control socket parent directory: must be a
/// real directory (never a symlink), owned by `euid`, and neither group-
/// nor world-writable.
#[cfg(any(feature = "fuse", test))]
pub fn validate_dir_meta(is_dir: bool, uid: u32, mode: u32, euid: u32) -> Result<(), String> {
    if !is_dir {
        return Err("control socket directory is not a directory (or is a symlink)".into());
    }
    if uid != euid {
        return Err(format!(
            "control socket directory is owned by uid {uid}, expected {euid}"
        ));
    }
    if mode & 0o022 != 0 {
        return Err(format!(
            "control socket directory has unsafe mode {:04o} (group/world-writable)",
            mode & 0o7777
        ));
    }
    Ok(())
}

/// Create `dir` with mode `0700` if absent, then verify via
/// `symlink_metadata` that it is a real directory owned by `euid` and not
/// group- or world-writable.
#[cfg(any(feature = "fuse", test))]
pub fn ensure_secure_socket_dir(dir: &Path, euid: u32) -> Result<(), String> {
    use std::fs::{DirBuilder, Permissions};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

    match std::fs::symlink_metadata(dir) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if let Some(parent) = dir.parent()
                && !parent.as_os_str().is_empty()
                && !parent.exists()
            {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("create {}: {e}", parent.display()))?;
            }
            match DirBuilder::new().mode(0o700).create(dir) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(format!("create {}: {e}", dir.display())),
            }
            let _ = std::fs::set_permissions(dir, Permissions::from_mode(0o700));
        }
        Err(e) => return Err(format!("stat {}: {e}", dir.display())),
    }
    let meta =
        std::fs::symlink_metadata(dir).map_err(|e| format!("stat {}: {e}", dir.display()))?;
    validate_dir_meta(meta.file_type().is_dir(), meta.uid(), meta.mode(), euid)
        .map_err(|msg| format!("{}: {msg}", dir.display()))
}

/// True when `peer_uid` is allowed to talk to a daemon running as
/// `daemon_euid` (own euid or root).
#[cfg(any(feature = "fuse", test))]
pub fn peer_uid_allowed(peer_uid: u32, daemon_euid: u32) -> bool {
    peer_uid == daemon_euid || peer_uid == 0
}

/// Query the connected Unix socket peer's effective uid using `SO_PEERCRED`.
#[cfg(all(feature = "fuse", target_os = "linux"))]
pub fn peer_uid(stream: &UnixStream) -> Result<u32, String> {
    use std::os::unix::io::AsRawFd;

    let mut cred = libc::ucred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` and `len` are valid writable pointers matching `SO_PEERCRED`.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast::<libc::c_void>(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(format!(
            "getsockopt(SO_PEERCRED): {}",
            io::Error::last_os_error()
        ));
    }
    if len as usize != std::mem::size_of::<libc::ucred>() {
        return Err("getsockopt(SO_PEERCRED): truncated ucred".into());
    }
    Ok(cred.uid)
}

#[cfg(all(feature = "fuse", not(target_os = "linux")))]
pub fn peer_uid(stream: &UnixStream) -> Result<u32, String> {
    use std::os::unix::io::AsRawFd;

    let mut uid: libc::uid_t = u32::MAX;
    let mut gid: libc::gid_t = u32::MAX;
    // SAFETY: `uid` and `gid` are valid writable pointers for `getpeereid`.
    let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) };
    if rc != 0 {
        return Err(format!("getpeereid: {}", io::Error::last_os_error()));
    }
    Ok(uid)
}

fn read_u32_le<R: Read>(r: &mut R) -> io::Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

/// Encode and write one `NXFSCTL1` request (`MAGIC_LINE`, `argc: u32`,
/// repeated `[len: u32][utf8 bytes]`).
pub fn write_request<W: Write>(w: &mut W, args: &[&str]) -> io::Result<()> {
    if args.is_empty() || args.len() > MAX_ARGS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid control request argument count",
        ));
    }
    w.write_all(MAGIC_LINE)?;
    w.write_all(&(args.len() as u32).to_le_bytes())?;
    for a in args {
        if a.len() > MAX_ARG_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "control request argument too long",
            ));
        }
        w.write_all(&(a.len() as u32).to_le_bytes())?;
        w.write_all(a.as_bytes())?;
    }
    w.flush()
}

/// Read and validate one `NXFSCTL1` request.
#[cfg(any(feature = "fuse", test))]
pub fn read_request<R: Read>(r: &mut R) -> Result<Vec<String>, String> {
    let mut magic = [0u8; MAGIC_LINE.len()];
    r.read_exact(&mut magic)
        .map_err(|e| format!("read control header: {e}"))?;
    if magic != MAGIC_LINE {
        return Err("invalid control protocol magic".into());
    }
    let argc = read_u32_le(r).map_err(|e| format!("read control argc: {e}"))? as usize;
    if argc == 0 || argc > MAX_ARGS {
        return Err(format!("invalid control argc {argc}"));
    }
    let mut args = Vec::with_capacity(argc);
    for _ in 0..argc {
        let len = read_u32_le(r).map_err(|e| format!("read control arg len: {e}"))? as usize;
        if len > MAX_ARG_LEN {
            return Err(format!("control argument too long ({len} bytes)"));
        }
        let mut buf = vec![0u8; len];
        r.read_exact(&mut buf)
            .map_err(|e| format!("read control arg: {e}"))?;
        let s = String::from_utf8(buf)
            .map_err(|_| "control argument is not valid UTF-8".to_string())?;
        args.push(s);
    }
    Ok(args)
}

/// Write a status response frame (`errno: u32`, `len: u32`, `utf8 msg`).
/// An answer (`errno` 0) that is too long becomes an error: nobody would
/// see that a part is missing. The text of an error is cut.
#[cfg(any(feature = "fuse", test))]
pub fn write_status<W: Write>(w: &mut W, errno: u32, msg: &str) -> io::Result<()> {
    let (errno, msg) = if errno == 0 && msg.len() > MAX_MSG_LEN {
        (libc::E2BIG as u32, "the answer is too long (over 1 MiB)")
    } else {
        (errno, &msg[..msg.floor_char_boundary(MAX_MSG_LEN)])
    };
    w.write_all(&errno.to_le_bytes())?;
    w.write_all(&(msg.len() as u32).to_le_bytes())?;
    w.write_all(msg.as_bytes())?;
    w.flush()
}

/// Read a status response frame (`errno: u32`, `len: u32`, `utf8 msg`).
pub fn read_status<R: Read>(r: &mut R) -> Result<(u32, String), String> {
    let errno = read_u32_le(r).map_err(|e| format!("read control status: {e}"))?;
    let len = read_u32_le(r).map_err(|e| format!("read control message length: {e}"))? as usize;
    if len > MAX_MSG_LEN {
        return Err(format!("control status message too long ({len} bytes)"));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)
        .map_err(|e| format!("read control message: {e}"))?;
    let msg = String::from_utf8(buf)
        .map_err(|_| "control status message is not valid UTF-8".to_string())?;
    Ok((errno, msg))
}

/// Write a framed send chunk (`[len: u32][bytes]`). An empty slice writes
/// the zero-length stream terminator `[0u32]`.
#[cfg(any(feature = "fuse", test))]
pub fn write_stream_chunk<W: Write>(w: &mut W, data: &[u8]) -> io::Result<()> {
    if data.is_empty() {
        w.write_all(&0u32.to_le_bytes())?;
        return w.flush();
    }
    for slice in data.chunks(MAX_SEND_CHUNK) {
        w.write_all(&(slice.len() as u32).to_le_bytes())?;
        w.write_all(slice)?;
    }
    w.flush()
}

/// Read framed send chunks (`[len: u32][bytes]`) until the `0u32`
/// terminator, invoking `on_chunk` on streamed bytes, then read and return
/// the trailing status `(errno, msg)`.
pub fn read_stream_chunks<R: Read>(
    r: &mut R,
    mut on_chunk: impl FnMut(&[u8]) -> Result<(), String>,
) -> Result<(u32, String), String> {
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let len =
            read_u32_le(r).map_err(|e| format!("control stream ended unexpectedly: {e}"))? as usize;
        if len == 0 {
            break;
        }
        if len > MAX_SEND_CHUNK {
            return Err(format!("control stream chunk too large ({len} bytes)"));
        }
        let mut rem = len;
        while rem > 0 {
            let take = rem.min(buf.len());
            r.read_exact(&mut buf[..take])
                .map_err(|e| format!("control stream read error: {e}"))?;
            on_chunk(&buf[..take])?;
            rem -= take;
        }
    }
    read_status(r)
}

/// Open a Unix socket connection to the FUSE daemon serving `mount_arg`.
pub fn connect(mount_arg: &str) -> Result<UnixStream, String> {
    let sock = resolve_client_socket_path(mount_arg)?;
    // The kernel shows the mount a moment before the daemon listens.
    let mut res = UnixStream::connect(&sock);
    for _ in 0..40 {
        use std::io::ErrorKind::{ConnectionRefused, NotFound};
        match &res {
            Err(e) if matches!(e.kind(), NotFound | ConnectionRefused) => {
                std::thread::sleep(std::time::Duration::from_millis(25));
                res = UnixStream::connect(&sock);
            }
            _ => break,
        }
    }
    res.map_err(|e| {
        format!(
            "connect control socket {} for mount '{mount_arg}': {e}",
            sock.display()
        )
    })
}

/// Send a non-streaming control command (`subvols`, `snapshot`,
/// `delete-subvol`) and return its response message on status `0`.
pub fn call_simple(mount_arg: &str, args: &[&str]) -> Result<String, String> {
    let mut stream = connect(mount_arg)?;
    write_request(&mut stream, args).map_err(|e| format!("write control request: {e}"))?;
    let (errno, msg) = read_status(&mut stream)?;
    if errno == 0 {
        Ok(msg)
    } else if msg.is_empty() {
        Err(format!("control request failed: errno {errno}"))
    } else {
        Err(msg)
    }
}
