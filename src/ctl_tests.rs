// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use std::io::Cursor;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use super::ctl;

#[test]
fn default_socket_path_derivation_and_hash_stability() {
    let p1 = Path::new("/home/user/nxfs");
    let p2 = Path::new("/home/user/other");
    let id1 = ctl::mountpoint_id(p1);
    let id2 = ctl::mountpoint_id(p2);
    assert_eq!(id1.len(), 16);
    assert!(id1.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(id1, ctl::mountpoint_id(p1));
    assert_ne!(id1, id2);

    // XDG_RUNTIME_DIR set -> $XDG_RUNTIME_DIR/nxfs/<id>.sock
    let sock = ctl::default_socket_path_for(p1, Some("/run/user/1000"), 1000).unwrap();
    assert_eq!(
        sock,
        PathBuf::from(format!("/run/user/1000/nxfs/{id1}.sock"))
    );

    // XDG_RUNTIME_DIR unset as root -> /run/nxfs/<id>.sock
    let root_sock = ctl::default_socket_path_for(p1, None, 0).unwrap();
    assert_eq!(root_sock, PathBuf::from(format!("/run/nxfs/{id1}.sock")));

    // Empty XDG_RUNTIME_DIR treated as unset.
    let root_empty = ctl::default_socket_path_for(p1, Some(""), 0).unwrap();
    assert_eq!(root_empty, root_sock);

    // XDG_RUNTIME_DIR unset as non-root -> error.
    assert!(ctl::default_socket_path_for(p1, None, 1000).is_err());
    assert!(ctl::default_socket_path_for(p1, Some(""), 1000).is_err());
}

#[test]
fn dir_permission_and_ownership_checks() {
    // Pure metadata policy checks (including foreign uid without needing root).
    assert!(ctl::validate_dir_meta(true, 1000, 0o40700, 1000).is_ok());
    assert!(ctl::validate_dir_meta(true, 1000, 0o40755, 1000).is_ok());
    assert!(ctl::validate_dir_meta(false, 1000, 0o120700, 1000).is_err());
    assert!(ctl::validate_dir_meta(true, 0, 0o40700, 1000).is_err());
    assert!(ctl::validate_dir_meta(true, 1000, 0o40770, 1000).is_err());
    assert!(ctl::validate_dir_meta(true, 1000, 0o40702, 1000).is_err());
    assert!(ctl::validate_dir_meta(true, 1000, 0o40777, 1000).is_err());

    // Real filesystem checks via ensure_secure_socket_dir.
    // SAFETY: geteuid has no preconditions and cannot fail.
    let euid = unsafe { libc::geteuid() };
    let base = std::env::temp_dir().join(format!("nxfs-ctl-perm-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let dir = base.join("nxfs");

    ctl::ensure_secure_socket_dir(&dir, euid).unwrap();
    let meta = std::fs::symlink_metadata(&dir).unwrap();
    assert_eq!(meta.mode() & 0o7777, 0o700);
    assert_eq!(meta.uid(), euid);

    // Group-writable or world-writable directory must be refused.
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o770)).unwrap();
    assert!(ctl::ensure_secure_socket_dir(&dir, euid).is_err());
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o707)).unwrap();
    assert!(ctl::ensure_secure_socket_dir(&dir, euid).is_err());
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(ctl::ensure_secure_socket_dir(&dir, euid).is_ok());

    // Symlink in place of directory must be refused.
    let link = base.join("symdir");
    std::os::unix::fs::symlink(&dir, &link).unwrap();
    assert!(ctl::ensure_secure_socket_dir(&link, euid).is_err());

    // Foreign euid mismatch must be refused.
    let other_uid = if euid == 0 { 1 } else { 0 };
    assert!(ctl::ensure_secure_socket_dir(&dir, other_uid).is_err());

    std::fs::remove_dir_all(&base).unwrap();
}

#[test]
fn peer_uid_policy_allows_owner_and_root_only() {
    assert!(ctl::peer_uid_allowed(1000, 1000));
    assert!(ctl::peer_uid_allowed(0, 1000));
    assert!(!ctl::peer_uid_allowed(1001, 1000));
    assert!(ctl::peer_uid_allowed(0, 0));
    assert!(!ctl::peer_uid_allowed(1000, 0));
}

/// A list is whole or an error; a long error text ends with a character.
#[test]
fn a_long_status_is_never_cut_in_silence() {
    let send = |errno: i32, msg: &str| {
        let mut wire = Vec::new();
        ctl::write_status(&mut wire, errno as u32, msg).unwrap();
        ctl::read_status(&mut Cursor::new(wire)).unwrap()
    };
    let long = "x".repeat(ctl::MAX_MSG_LEN);
    assert_eq!(send(0, &long), (0, long.clone()));
    let (errno, msg) = send(0, &format!("{long}x"));
    assert_eq!(errno, libc::E2BIG as u32);
    assert!(msg.contains("too long"), "{msg}");
    let odd = format!("x{}", "\u{e4}".repeat(ctl::MAX_MSG_LEN));
    let (errno, msg) = send(libc::EIO, &odd);
    assert_eq!((errno, msg.len()), (libc::EIO as u32, ctl::MAX_MSG_LEN - 1));
    assert!(odd.starts_with(&msg));
}

#[test]
fn protocol_request_status_and_stream_framing() {
    // Request round-trip.
    let mut wire = Vec::new();
    ctl::write_request(
        &mut wire,
        &["send", "snap-1", "--parent", "snap-0", "--lz4"],
    )
    .unwrap();
    assert!(wire.starts_with(ctl::MAGIC_LINE));
    let mut cur = Cursor::new(&wire);
    assert_eq!(
        ctl::read_request(&mut cur).unwrap(),
        vec!["send", "snap-1", "--parent", "snap-0", "--lz4"]
    );

    // Bad magic rejected.
    let mut bad_magic = wire.clone();
    bad_magic[7] = b'2';
    assert!(ctl::read_request(&mut Cursor::new(&bad_magic)).is_err());

    // Zero argc rejected.
    let mut zero_argc = ctl::MAGIC_LINE.to_vec();
    zero_argc.extend_from_slice(&0u32.to_le_bytes());
    assert!(ctl::read_request(&mut Cursor::new(&zero_argc)).is_err());

    // Oversized arg rejected.
    let mut big_arg = ctl::MAGIC_LINE.to_vec();
    big_arg.extend_from_slice(&1u32.to_le_bytes());
    big_arg.extend_from_slice(&((ctl::MAX_ARG_LEN as u32) + 1).to_le_bytes());
    assert!(ctl::read_request(&mut Cursor::new(&big_arg)).is_err());

    // Status round-trip (ok and errno).
    let mut st_wire = Vec::new();
    ctl::write_status(&mut st_wire, 0, "ok-body").unwrap();
    ctl::write_status(&mut st_wire, libc::EBUSY as u32, "busy").unwrap();
    let mut cur = Cursor::new(&st_wire);
    assert_eq!(ctl::read_status(&mut cur).unwrap(), (0, "ok-body".into()));
    assert_eq!(
        ctl::read_status(&mut cur).unwrap(),
        (libc::EBUSY as u32, "busy".into())
    );

    // Framed send stream: multiple chunks + 0-length terminator + final status.
    let mut s_wire = Vec::new();
    ctl::write_stream_chunk(&mut s_wire, b"chunk-one-").unwrap();
    ctl::write_stream_chunk(&mut s_wire, b"chunk-two").unwrap();
    ctl::write_stream_chunk(&mut s_wire, &[]).unwrap();
    ctl::write_status(&mut s_wire, 0, "").unwrap();
    let mut got = Vec::new();
    let (errno, msg) = ctl::read_stream_chunks(&mut Cursor::new(&s_wire), |c| {
        got.extend_from_slice(c);
        Ok(())
    })
    .unwrap();
    assert_eq!(errno, 0);
    assert_eq!(msg, "");
    assert_eq!(got, b"chunk-one-chunk-two");

    // Mid-send failure: partial chunks followed by 0-length + nonzero status.
    let mut fail_wire = Vec::new();
    ctl::write_stream_chunk(&mut fail_wire, b"partial-bytes").unwrap();
    ctl::write_stream_chunk(&mut fail_wire, &[]).unwrap();
    ctl::write_status(&mut fail_wire, libc::ENODEV as u32, "unmounted").unwrap();
    let mut partial = Vec::new();
    let (errno, msg) = ctl::read_stream_chunks(&mut Cursor::new(&fail_wire), |c| {
        partial.extend_from_slice(c);
        Ok(())
    })
    .unwrap();
    assert_eq!(errno, libc::ENODEV as u32);
    assert_eq!(msg, "unmounted");
    assert_eq!(partial, b"partial-bytes");

    // Truncated framed stream without terminator fails cleanly.
    let mut trunc_wire = Vec::new();
    ctl::write_stream_chunk(&mut trunc_wire, b"incomplete").unwrap();
    assert!(ctl::read_stream_chunks(&mut Cursor::new(&trunc_wire), |_| Ok(())).is_err());
}
