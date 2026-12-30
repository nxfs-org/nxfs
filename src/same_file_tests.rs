// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::same_file;

#[test]
fn device_nodes_compare_by_device_number() {
    let dir = std::env::temp_dir().join(format!("nxfs-same-file-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let link = dir.join("null-link");
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink("/dev/null", &link).unwrap();
    let file = dir.join("plain");
    std::fs::write(&file, b"x").unwrap();
    let (link, file) = (link.to_str().unwrap(), file.to_str().unwrap());
    // Another name for the same device node matches.
    assert!(same_file("/dev/null", link));
    // Different devices, a device and a file, or a missing path never match.
    assert!(!same_file("/dev/null", "/dev/zero"));
    assert!(!same_file("/dev/null", file));
    assert!(!same_file(file, "/nonexistent-nxfs-path"));
    assert!(!same_file(
        "/nonexistent-nxfs-path",
        "/nonexistent-nxfs-path"
    ));
    std::fs::remove_dir_all(&dir).unwrap();
}
