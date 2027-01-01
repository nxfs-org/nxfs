// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! The `nxfs` command line.

use std::collections::BTreeMap;
use std::process::{Command, Stdio};

use nxfs::engine::fs::{MountOptions, Volume};
use nxfs::storage::FileDisk;

fn nxfs(args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_nxfs"))
        .args(args)
        .output()
        .expect("run nxfs");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

fn ok(args: &[&str]) -> String {
    let (good, out) = nxfs(args);
    assert!(good, "nxfs {args:?}: {out}");
    out
}

fn tmpdir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("nxfs-cli-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn help_goes_to_the_output_and_a_mistake_does_not() {
    for how in ["help", "--help", "-h"] {
        let out = Command::new(env!("CARGO_BIN_EXE_nxfs")).arg(how).output();
        let out = out.unwrap();
        assert!(out.status.success() && out.stderr.is_empty(), "{how}");
        let text = String::from_utf8(out.stdout).unwrap();
        for command in [
            "mkfs",
            "fsck",
            "repair",
            "snapshot",
            "send",
            "crypt create",
            "mount",
        ] {
            assert!(
                text.contains(&format!("\n  nxfs {command} ")),
                "{how}: {command}"
            );
        }
    }
    let version = concat!("nxfs ", env!("CARGO_PKG_VERSION"), "\n");
    assert_eq!(ok(&["--version"]), version);
    for wrong in [&[][..], &["mkfz"]] {
        let out = Command::new(env!("CARGO_BIN_EXE_nxfs"))
            .args(wrong)
            .output();
        let out = out.unwrap();
        assert!(!out.status.success() && out.stdout.is_empty(), "{wrong:?}");
    }
}

#[test]
fn mkfs_fsck_repair_round_trip() {
    let dir = tmpdir("fsck");
    for lz4 in [false, true] {
        let img = dir.join(format!("cli-{lz4}.img"));
        let img = img.to_str().unwrap();
        let mut args = vec!["mkfs", img, "4096"];
        if lz4 {
            args.push("--lz4");
        }
        ok(&args);
        let before = std::fs::read(img).unwrap();
        let out = ok(&["fsck", img]);
        assert!(out.contains("0 corruption finding(s), 0 leak(s)"), "{out}");
        assert_eq!(std::fs::read(img).unwrap(), before, "fsck must not write");
        let out = ok(&["repair", img]);
        assert!(
            out.contains("repaired: bitmaps and numbers of used blocks"),
            "{out}"
        );
        ok(&["fsck", img]);
        let (good, _) = nxfs(&["repair", img, "--bogus"]);
        assert!(!good);
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn file_and_subvolume_commands() {
    let dir = tmpdir("files");
    let img = dir.join("v.img");
    let img = img.to_str().unwrap();
    ok(&["mkfs", img, "8192"]);
    ok(&["mkdir", img, "/docs"]);
    ok(&["write", img, "/docs/a.txt", "hello you"]);
    assert_eq!(ok(&["cat", img, "/docs/a.txt"]), "hello you");
    let ls = ok(&["ls", img, "/docs"]);
    assert!(ls.contains("a.txt") && ls.contains(" 9 "), "{ls}");
    ok(&["write", img, "/docs/a.txt", "replaced"]);
    assert_eq!(ok(&["cat", img, "/docs/a.txt"]), "replaced");
    let snap = ok(&["snapshot", img, "before", "--read-only"]);
    assert!(snap.contains("subvolume 257"), "{snap}");
    ok(&["rm", img, "/docs/a.txt"]);
    let (good, out) = nxfs(&["cat", img, "/docs/a.txt"]);
    assert!(!good, "{out}");
    let subs = ok(&["subvols", img]);
    assert!(
        subs.contains("before") && subs.contains("read-only"),
        "{subs}"
    );
    // Roll back by making the snapshot the default subvolume.
    ok(&["set-default", img, "257"]);
    assert_eq!(ok(&["cat", img, "/docs/a.txt"]), "replaced");
    let statfs = ok(&["statfs", img]);
    let number = |name: &str| -> u64 {
        let mut words = statfs.split_whitespace();
        words.find(|w| *w == name).expect(name);
        words.next().unwrap().parse().unwrap()
    };
    assert!(number("available") > 0 && number("available") < number("free"));
    assert_eq!(number("blocks"), number("used") + number("free"));
    ok(&["fsck", img]);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The data of small files takes no blocks of its own, without any option.
#[test]
fn small_files_are_kept_in_the_tree() {
    let dir = tmpdir("small");
    let img = dir.join("a.img");
    let img = img.to_str().unwrap();
    ok(&["mkfs", img, "4096"]);
    let used = || -> u64 {
        let out = ok(&["statfs", img]);
        let mut words = out.split_whitespace();
        words.find(|w| *w == "used").unwrap();
        words.next().unwrap().parse().unwrap()
    };
    let before = used();
    for i in 0..30 {
        ok(&["write", img, &format!("/f{i}"), "hello"]);
    }
    assert_eq!(ok(&["cat", img, "/f7"]), "hello");
    let after = used();
    assert!(after < before + 15, "{before} {after}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn raidz_pool_commands() {
    let dir = tmpdir("pool");
    let imgs: Vec<String> = (0..4)
        .map(|i| dir.join(format!("m{i}.img")).to_str().unwrap().to_string())
        .collect();
    let spec = imgs.join(",");
    // A production-size block group (FORMAT.md 2: at least 32,768 blocks),
    // so the test passes with and without `test-internals`. The member files are sparse: about 1 MB is written.
    let out = ok(&[
        "mkfs",
        &spec,
        "140000",
        "--profile",
        "raidz1",
        "--group",
        "32768",
    ]);
    assert!(out.contains("4 members"), "{out}");
    let payload = "x".repeat(70_000);
    ok(&["write", &spec, "/big", &payload]);
    assert_eq!(ok(&["cat", &spec, "/big"]), payload);
    let scrub = ok(&["scrub", &spec]);
    assert!(
        scrub.contains("0 bad") && scrub.contains("0 unrecoverable"),
        "{scrub}"
    );
    ok(&["rebuild", &spec]);
    ok(&["fsck", &spec]);
    // Members in any order.
    let rev: Vec<&str> = imgs.iter().rev().map(String::as_str).collect();
    assert_eq!(ok(&["cat", &rev.join(","), "/big"]), payload);
    // Member 1 dies; a new image takes its place and is rebuilt.
    std::fs::remove_file(&imgs[1]).unwrap();
    let left = [imgs[0].as_str(), imgs[2].as_str(), imgs[3].as_str()].join(",");
    let new = dir.join("new.img").to_str().unwrap().to_string();
    let out = ok(&["replace", &left, "1", &new, "140000"]);
    assert!(out.contains("Online, Online, Online, Online"), "{out}");
    let spec2 = [
        imgs[0].as_str(),
        new.as_str(),
        imgs[2].as_str(),
        imgs[3].as_str(),
    ]
    .join(",");
    ok(&["fsck", &spec2]);
    // The new member serves reads in member 0's absence.
    let without0 = [new.as_str(), imgs[2].as_str(), imgs[3].as_str()].join(",");
    assert_eq!(ok(&["cat", &without0, "/big"]), payload);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn lz4_pools_from_the_command_line() {
    let dir = tmpdir("lz4pool");
    let imgs: Vec<String> = (0..2)
        .map(|i| dir.join(format!("m{i}.img")).to_str().unwrap().to_string())
        .collect();
    let spec = imgs.join(",");
    ok(&[
        "mkfs",
        &spec,
        "70000",
        "--profile",
        "mirror2",
        "--group",
        "32768",
        "--lz4",
    ]);
    ok(&["write", &spec, "/f", "hello"]);
    assert_eq!(ok(&["cat", &spec, "/f"]), "hello");
    ok(&["fsck", &spec]);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn images_of_older_formats_are_refused_and_not_written() {
    // The first bytes of a label of an older format in every block: nothing
    // in such an image is taken for a volume, and it is left as it is.
    let dir = tmpdir("old-format");
    let img = dir.join("old.img");
    let mut old = vec![0u8; 4096 * 4096];
    for (i, b) in old.chunks_mut(4096).enumerate() {
        b[..8].copy_from_slice([b"NXFSV12\0", b"NXFS0001"][i % 2]);
    }
    std::fs::write(&img, &old).unwrap();
    let img = img.to_str().unwrap();
    let before = std::fs::read(img).unwrap();
    for cmd in [&["fsck", img][..], &["ls", img], &["statfs", img]] {
        let (good, out) = nxfs(cmd);
        assert!(!good, "{cmd:?} must refuse an older format: {out}");
    }
    assert_eq!(
        std::fs::read(img).unwrap(),
        before,
        "a refused image is not written"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[cfg(feature = "fuse")]
#[test]
fn mount_cli_validates_vfs_options_before_opening_image() {
    // Supported options pass argument parsing (and only fail here because the image does not exist).
    let (good, out) = nxfs(&[
        "mount",
        "/nonexistent-nxfs-test.img",
        "/nonexistent-mnt",
        "-o",
        "nosuid,nodev,noexec,ro,sync,dirsync",
    ]);
    assert!(!good);
    assert!(
        !out.contains("unknown mount option"),
        "expected VFS options to be accepted by CLI parser: {out}"
    );

    // Unsupported options fail explicitly instead of being stripped silently.
    let (good, out) = nxfs(&[
        "mount",
        "/nonexistent-nxfs-test.img",
        "/nonexistent-mnt",
        "-o",
        "nosuid,unsupported_vfs_opt",
    ]);
    assert!(!good);
    assert!(
        out.contains("unknown mount option 'unsupported_vfs_opt'"),
        "expected explicit rejection of unsupported mount option: {out}"
    );

    // Valid commit= passes CLI option parsing (fails only on missing image).
    let (good, out) = nxfs(&[
        "mount",
        "/nonexistent-nxfs-test.img",
        "/nonexistent-mnt",
        "-o",
        "commit=10",
    ]);
    assert!(!good);
    assert!(
        !out.contains("unknown mount option") && !out.contains("commit="),
        "expected commit=10 to pass CLI parser: {out}"
    );

    // Out-of-range commit= fails and names commit=.
    let (good, out) = nxfs(&[
        "mount",
        "/nonexistent-nxfs-test.img",
        "/nonexistent-mnt",
        "-o",
        "commit=0",
    ]);
    assert!(!good);
    assert!(
        out.contains("commit="),
        "expected commit=0 rejection naming commit=: {out}"
    );

    // commit= combined with sync fails with explicit conflict error.
    let (good, out) = nxfs(&[
        "mount",
        "/nonexistent-nxfs-test.img",
        "/nonexistent-mnt",
        "-o",
        "commit=5,sync",
    ]);
    assert!(!good);
    assert!(
        out.contains("commit= cannot be combined with sync"),
        "expected commit=/sync conflict message: {out}"
    );
}

/// `replace` with a block count must refuse a NEW device that is already a
/// member before opening it: opening with a block count resizes an image
/// (and may write to a block device), which would damage the member.
#[test]
fn replace_refuses_an_existing_member_without_touching_it() {
    let dir = tmpdir("replace-member");
    let imgs: Vec<String> = (0..2)
        .map(|i| dir.join(format!("m{i}.img")).to_str().unwrap().to_string())
        .collect();
    let spec = imgs.join(",");
    ok(&[
        "mkfs",
        &spec,
        "70000",
        "--profile",
        "mirror2",
        "--group",
        "32768",
    ]);
    ok(&["write", &spec, "/f", "kept"]);
    let before = std::fs::read(&imgs[1]).unwrap();
    // The same member under other names: the check is by file identity,
    // not by path string.
    let dotted = dir.join(".").join("m1.img").to_str().unwrap().to_string();
    let link = dir.join("link.img");
    std::os::unix::fs::symlink(&imgs[1], &link).unwrap();
    let hard = dir.join("hard.img");
    std::fs::hard_link(&imgs[1], &hard).unwrap();
    for new in [
        imgs[1].clone(),
        dotted,
        link.to_str().unwrap().to_string(),
        hard.to_str().unwrap().to_string(),
    ] {
        let (good, out) = nxfs(&["replace", &spec, "0", &new, "4096"]);
        assert!(
            !good,
            "replace with a member as NEW ({new}) must fail: {out}"
        );
        assert!(out.contains("already a member"), "{new}: {out}");
        let after = std::fs::read(&imgs[1]).unwrap();
        assert!(
            before == after,
            "member image changed via {new} ({} -> {} bytes)",
            before.len(),
            after.len()
        );
    }
    assert_eq!(ok(&["cat", &spec, "/f"]), "kept");
    ok(&["fsck", &spec]);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A block-device pool member must fill its device: `replace`
/// with fewer blocks than a block device has is refused, before anything is
/// written. Needs a disposable block device (root): NXFS_TEST_BLOCKDEV.
#[test]
fn replace_refuses_a_partial_block_device_member() {
    let Ok(dev) = std::env::var("NXFS_TEST_BLOCKDEV") else {
        return;
    };
    let dir = tmpdir("replace-blk");
    let imgs: Vec<String> = (0..2)
        .map(|i| dir.join(format!("m{i}.img")).to_str().unwrap().to_string())
        .collect();
    let spec = imgs.join(",");
    ok(&[
        "mkfs",
        &spec,
        "70000",
        "--profile",
        "mirror2",
        "--group",
        "32768",
    ]);
    let (good, out) = nxfs(&["replace", &spec, "1", &dev, "4096", "--force"]);
    assert!(!good && out.contains("fills the whole device"), "{out}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn members_from_the_command_line() {
    let dir = tmpdir("dynpool");
    let imgs: Vec<String> = (0..2)
        .map(|i| dir.join(format!("m{i}.img")).to_str().unwrap().to_string())
        .collect();
    let spec = imgs.join(",");
    ok(&[
        "mkfs",
        &spec,
        "110000",
        "--profile",
        "mirror2",
        "--group",
        "32768",
    ]);
    ok(&["write", &spec, "/f", "hello"]);
    assert_eq!(ok(&["cat", &spec, "/f"]), "hello");
    ok(&["fsck", &spec]);
    // A larger replacement is accepted and rebuilt.
    let new = dir.join("big.img").to_str().unwrap().to_string();
    let out = ok(&["replace", &spec, "1", &new, "150000"]);
    assert!(out.contains("Online, Online"), "{out}");
    let spec2 = [imgs[0].as_str(), new.as_str()].join(",");
    assert_eq!(ok(&["cat", &spec2, "/f"]), "hello");
    ok(&["fsck", &spec2]);
    // Add a third member.
    let third = dir.join("third.img").to_str().unwrap().to_string();
    let out = ok(&["add", &spec2, &third, "110000"]);
    assert!(out.contains("member 2"), "{out}");
    let spec3 = [spec2.as_str(), third.as_str()].join(",");
    ok(&["write", &spec3, "/g", "world"]);
    assert_eq!(ok(&["cat", &spec3, "/f"]), "hello");
    assert_eq!(ok(&["cat", &spec3, "/g"]), "world");
    ok(&["fsck", &spec3]);
    // Remove it again: the pool then mounts without it.
    let out = ok(&["remove", &spec3, "2"]);
    assert!(
        out.contains(&format!("member 2 ({third}) removed and its labels wiped")),
        "{out}"
    );
    // It is nothing any more, and says so if it is given all the same.
    let out = ok(&["members", &spec2]);
    assert!(out.contains("data mirror2, metadata mirror2"), "{out}");
    assert!(
        out.contains(&format!("{new}\n")) && !out.contains("member 2"),
        "{out}"
    );
    assert!(ok(&["fsck", &spec3]).contains("has no good label"));
    // Nor is the one that was replaced.
    let old = [spec2.as_str(), imgs[1].as_str()].join(",");
    let out = ok(&["members", &old]);
    assert!(out.contains("is no member any more"), "{out}");
    for (cmd, id) in [("remove", "7"), ("keep", "7"), ("replace", "7")] {
        let args = [cmd, &spec2, id, &third, "110000"];
        let n = if cmd == "replace" { 5 } else { 3 };
        let (good, out) = nxfs(&args[..n]);
        assert!(
            !good && out.contains("there is no member 7"),
            "{cmd}: {out}"
        );
    }
    let (good, out) = nxfs(&["remove", &spec2, "0"]);
    assert!(!good && out.contains("no room"), "{out}");
    ok(&["keep", &spec2, "0"]);
    assert_eq!(ok(&["cat", &spec2, "/f"]), "hello");
    assert_eq!(ok(&["cat", &spec2, "/g"]), "world");
    ok(&["fsck", &spec2]);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// `add` with a block count must refuse a NEW device that is already a
/// member, under any name, before opening it: opening with a block count
/// resizes an image (and may write to a block device), which would damage
/// the member.
#[test]
fn add_refuses_an_existing_member_without_touching_it() {
    let dir = tmpdir("add-member");
    let imgs: Vec<String> = (0..2)
        .map(|i| dir.join(format!("m{i}.img")).to_str().unwrap().to_string())
        .collect();
    let spec = imgs.join(",");
    ok(&[
        "mkfs",
        &spec,
        "110000",
        "--profile",
        "mirror2",
        "--group",
        "32768",
    ]);
    ok(&["write", &spec, "/f", "kept"]);
    let before = std::fs::read(&imgs[1]).unwrap();
    let dotted = dir.join(".").join("m1.img").to_str().unwrap().to_string();
    let link = dir.join("link.img");
    std::os::unix::fs::symlink(&imgs[1], &link).unwrap();
    let hard = dir.join("hard.img");
    std::fs::hard_link(&imgs[1], &hard).unwrap();
    for new in [
        imgs[1].clone(),
        dotted,
        link.to_str().unwrap().to_string(),
        hard.to_str().unwrap().to_string(),
    ] {
        let (good, out) = nxfs(&["add", &spec, &new, "4096"]);
        assert!(!good, "add with a member as NEW ({new}) must fail: {out}");
        assert!(out.contains("already a member"), "{new}: {out}");
        let after = std::fs::read(&imgs[1]).unwrap();
        assert!(
            before == after,
            "member image changed via {new} ({} -> {} bytes)",
            before.len(),
            after.len()
        );
    }
    assert_eq!(ok(&["cat", &spec, "/f"]), "kept");
    ok(&["fsck", &spec]);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A block-device pool member must fill its device: `add`
/// with fewer blocks than a block device has is refused, before anything is
/// written. Needs a disposable block device (root): NXFS_TEST_BLOCKDEV.
#[test]
fn add_refuses_a_partial_block_device_member() {
    let Ok(dev) = std::env::var("NXFS_TEST_BLOCKDEV") else {
        return;
    };
    let dir = tmpdir("add-blk");
    let imgs: Vec<String> = (0..2)
        .map(|i| dir.join(format!("m{i}.img")).to_str().unwrap().to_string())
        .collect();
    let spec = imgs.join(",");
    ok(&[
        "mkfs",
        &spec,
        "110000",
        "--profile",
        "mirror2",
        "--group",
        "32768",
    ]);
    let (good, out) = nxfs(&["add", &spec, &dev, "4096", "--force"]);
    assert!(!good && out.contains("fills the whole device"), "{out}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The README example: a pool of 1 GiB members, without `--group`. The
/// default 1 GiB group needs several groups per member, so small pools get
/// smaller groups instead of "invalid argument".
#[test]
fn small_pools_need_no_group_option() {
    let dir = tmpdir("smallpool");
    let path = |n: &str| dir.join(n).to_str().unwrap().to_string();
    let imgs: Vec<String> = (0..4).map(|i| path(&format!("m{i}.img"))).collect();
    for (n, blocks, extra) in [
        (2, "262144", vec!["--profile", "mirror2"]),
        (2, "262144", vec![]),
        (2, "524288", vec![]),
        (3, "262144", vec!["--profile", "mirror3"]),
        (3, "262144", vec!["--profile", "raidz1"]),
        (4, "262144", vec!["--profile", "raidz2"]),
    ] {
        let spec = imgs[..n].join(",");
        let mut args = vec!["mkfs", &spec, blocks];
        args.extend(&extra);
        ok(&args);
        let payload = "y".repeat(70_000);
        ok(&["write", &spec, "/f", &payload]);
        assert_eq!(ok(&["cat", &spec, "/f"]), payload);
        ok(&["scrub", &spec]);
        ok(&["fsck", &spec]);
        for i in &imgs[..n] {
            std::fs::remove_file(i).unwrap();
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A pool that cannot be made is refused before any image is created or
/// resized.
#[test]
fn refused_pool_mkfs_touches_no_image() {
    let dir = tmpdir("poolrefuse");
    let a = dir.join("a.img").to_str().unwrap().to_string();
    let b = dir.join("b.img").to_str().unwrap().to_string();
    std::fs::write(&a, b"keep me").unwrap();
    let spec = format!("{a},{b}");
    // (Without `test-internals` a member has at least 4096 blocks.)
    let (good, out) = nxfs(&["mkfs", &spec, "2000"]);
    let why = ["2000 blocks are too small", "a volume has 4096 to"];
    assert!(!good && why.iter().any(|w| out.contains(w)), "{out}");
    let (good, out) = nxfs(&["mkfs", &spec, "262144", "--group", "40000"]);
    assert!(!good && out.contains("power of two"), "{out}");
    let (good, out) = nxfs(&["mkfs", &spec, "262144", "--group", "0"]);
    assert!(!good, "{out}");
    assert!(out.contains("--group must be"), "{out}");
    let (good, out) = nxfs(&["mkfs", &spec, "262144", "--profile", "raidz2"]);
    assert!(!good, "{out}");
    assert!(out.contains("at least 4 members"), "{out}");
    assert_eq!(std::fs::read(&a).unwrap(), b"keep me");
    assert!(!std::path::Path::new(&b).exists());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Two programs writing one volume destroy it (a quick `umount` + `mount`
/// did this before the volume lock), so a volume in use is refused, by
/// `mkfs` too, and nothing in it changes.
#[test]
fn a_volume_in_use_is_refused() {
    let d = tmpdir("in-use");
    let img = d.join("v.img");
    let img = img.to_str().unwrap();
    ok(&["mkfs", img, "4096"]);
    ok(&["write", img, "/a", "kept"]);
    let before = std::fs::read(img).unwrap();

    let holder = std::fs::File::options()
        .read(true)
        .write(true)
        .open(img)
        .unwrap();
    holder.lock().unwrap();
    for args in [
        &["write", img, "/b", "x"][..],
        &["cat", img, "/a"],
        &["fsck", img],
        &["repair", img],
        &["mkfs", img, "8192"],
    ] {
        let (done, out) = nxfs(args);
        assert!(!done, "{args:?} went on: {out}");
        assert!(out.contains("is in use"), "{args:?}: {out}");
    }
    assert!(std::fs::read(img).unwrap() == before, "the image changed");

    // A holder that goes away is waited for.
    let t = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(700));
        drop(holder);
    });
    assert!(ok(&["cat", img, "/a"]).contains("kept"));
    t.join().unwrap();
    ok(&["fsck", img]);
    std::fs::remove_dir_all(&d).unwrap();
}

fn nxfs_with_stdin(args: &[&str], stdin_data: &[u8]) -> (bool, String) {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = Command::new(env!("CARGO_BIN_EXE_nxfs"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn nxfs");
    if let Some(mut stdin) = child.stdin.take() {
        // A command that refuses its arguments may end before it reads.
        match stdin.write_all(stdin_data) {
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {}
            r => r.expect("write stdin"),
        }
    }
    let out = child.wait_with_output().expect("wait nxfs");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

#[test]
fn crypt_cli_end_to_end() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tmpdir("crypt-e1");
    let img_path = dir.join("enc.img");
    let img = img_path.to_str().unwrap();
    let kf1_path = dir.join("kf1.bin");
    let kf2_path = dir.join("kf2.bin");
    let rk_path = dir.join("recovery.key");
    std::fs::write(&kf1_path, [0x41u8; 64]).unwrap();
    std::fs::write(&kf2_path, [0x42u8; 64]).unwrap();
    let kf1 = kf1_path.to_str().unwrap();
    let kf2 = kf2_path.to_str().unwrap();
    let rk = rk_path.to_str().unwrap();

    ok(&["mkfs", img, "4096"]);

    // --argon2-mem-mib 32 is refused (minimum is 64 MiB per L1).
    let (good, out) = nxfs_with_stdin(
        &[
            "crypt",
            "create",
            img,
            "vault_low_mem",
            "--passphrase-fd",
            "0",
            "--argon2-mem-mib",
            "32",
            "--recovery-key-out",
            rk,
        ],
        b"low-mem-passphrase\n",
    );
    assert!(!good, "--argon2-mem-mib 32 must be refused: {out}");
    assert!(
        out.contains("--argon2-mem-mib") && out.contains("64"),
        "expected clear minimum-memory error, got: {out}"
    );
    assert!(
        !rk_path.exists(),
        "refused create must not write recovery key file"
    );

    // Create with --passphrase-fd 0 + --key-file + --recovery-key-out + --argon2-mem-mib 64 + --lz4.
    let secret_pass = "correct-horse-battery-staple-e1";
    let (good, out) = nxfs_with_stdin(
        &[
            "crypt",
            "create",
            img,
            "vault",
            "--passphrase-fd",
            "0",
            "--key-file",
            kf1,
            "--argon2-mem-mib",
            "64",
            "--recovery-key-out",
            rk,
            "--lz4",
        ],
        format!("{secret_pass}\n").as_bytes(),
    );
    assert!(good, "crypt create failed: {out}");
    assert!(!out.contains(secret_pass), "passphrase leaked: {out}");
    // (It has one byte 64 times.)
    assert!(
        out.contains(kf1) && out.contains("does not look random"),
        "no warning about the key file: {out}"
    );

    // Recovery key file has mode 0600 and 11 groups of 5 Crockford chars.
    let meta = std::fs::metadata(&rk_path).unwrap();
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    let rk_content = std::fs::read_to_string(&rk_path).unwrap();
    let rk_trimmed = rk_content.trim();
    assert_eq!(rk_trimmed.len(), 65, "unexpected recovery key length");
    assert_eq!(rk_trimmed.split('-').count(), 11);
    assert!(rk_trimmed.split('-').all(|g| g.len() == 5));
    assert!(!out.contains(rk_trimmed), "recovery key leaked to output");

    // Refuses to overwrite an existing recovery key file.
    let (good, out) = nxfs_with_stdin(
        &[
            "crypt",
            "create",
            img,
            "vault2",
            "--passphrase-fd",
            "0",
            "--argon2-mem-mib",
            "64",
            "--recovery-key-out",
            rk,
        ],
        b"another-passphrase\n",
    );
    assert!(!good, "must refuse to overwrite recovery key file: {out}");
    assert_eq!(std::fs::read_to_string(&rk_path).unwrap(), rk_content);

    // `subvols` marks encrypted subvolume.
    let subs = ok(&["subvols", img]);
    assert!(
        subs.contains("encrypted") && subs.contains("vault"),
        "{subs}"
    );

    // `list-slots` shows passphrase, key-file and recovery without key bytes.
    let slots = ok(&["crypt", "list-slots", img, "vault"]);
    assert!(
        slots.contains("slot 0: passphrase")
            && slots.contains("m=65536 KiB")
            && slots.contains("slot 1: key-file")
            && slots.contains("slot 2: recovery")
            && slots.contains("cipher aes-256-gcm-siv"),
        "{slots}"
    );
    assert!(!slots.contains(secret_pass));
    assert!(!slots.contains(rk_trimmed));

    // `add-slot` via recovery key fd adds a new key-file slot (slot 3).
    let (good, out) = nxfs_with_stdin(
        &[
            "crypt",
            "add-slot",
            img,
            "vault",
            "--recovery-key-fd",
            "0",
            "--new-key-file",
            kf2,
        ],
        format!("{rk_trimmed}\n").as_bytes(),
    );
    assert!(good, "add-slot via recovery key failed: {out}");
    let slots = ok(&["crypt", "list-slots", img, "vault"]);
    assert!(slots.contains("slot 3: key-file"), "{slots}");

    // Wrong passphrase -> non-zero exit with "wrong key" and no echo of the input.
    let bogus = "wrong-secret-input-never-echo-98765";
    let (good, out) = nxfs_with_stdin(
        &[
            "crypt",
            "add-slot",
            img,
            "vault",
            "--passphrase-fd",
            "0",
            "--new-key-file",
            kf1,
        ],
        format!("{bogus}\n").as_bytes(),
    );
    assert!(!good, "wrong passphrase must fail: {out}");
    assert!(
        out.to_ascii_lowercase().contains("wrong key"),
        "expected 'wrong key' message, got: {out}"
    );
    assert!(
        !out.contains(bogus),
        "error must not echo passphrase: {out}"
    );

    // `remove-slot` removes slot 1 (kf1) using kf2 to unlock.
    ok(&["crypt", "remove-slot", img, "vault", "1", "--key-file", kf2]);
    let slots = ok(&["crypt", "list-slots", img, "vault"]);
    assert!(!slots.contains("slot 1:"), "{slots}");
    assert!(slots.contains("slot 3: key-file"), "{slots}");

    // Removed key-file no longer unlocks; recovery slot cannot be removed.
    let (good, out) = nxfs(&["crypt", "remove-slot", img, "vault", "0", "--key-file", kf1]);
    assert!(
        !good && out.to_ascii_lowercase().contains("wrong key"),
        "{out}"
    );
    let (good, _) = nxfs(&["crypt", "remove-slot", img, "vault", "2", "--key-file", kf2]);
    assert!(!good, "recovery slot removal must be refused");

    // `fsck` is clean and honestly reports encrypted subvolume.
    let check = ok(&["fsck", img]);
    assert!(
        check.contains("0 corruption finding(s), 0 leak(s)")
            && check.contains("encrypted, contents not checked"),
        "{check}"
    );

    // With each kind of key it is checked inside as well.
    let by_file = ok(&["fsck", img, "--unlock", "vault", "--key-file", kf2]);
    let id = by_file_id(&subs, "vault");
    let with_pass = ["fsck", img, "--unlock", &id, "--passphrase-fd", "0"];
    let (good_pass, by_pass) = nxfs_with_stdin(&with_pass, format!("{secret_pass}\n").as_bytes());
    let with_rk = ["fsck", img, "--unlock", "vault", "--recovery-key-fd", "0"];
    let (good_rk, by_rk) = nxfs_with_stdin(&with_rk, format!("{rk_trimmed}\n").as_bytes());
    assert!(good_pass && good_rk, "{by_pass}{by_rk}");
    for out in [&by_file, &by_pass, &by_rk] {
        assert!(
            out.contains("0 corruption finding(s), 0 leak(s)") && !out.contains("not checked"),
            "{out}"
        );
        assert!(!out.contains(secret_pass) && !out.contains(rk_trimmed));
    }

    // Repair names a locked subvolume, and not an unlocked one.
    let locked = ok(&["repair", img, "--trust-data"]);
    assert!(
        locked.contains("refused: encrypted subvolume") && locked.contains("locked"),
        "{locked}"
    );
    let unlocked = ok(&["repair", img, "--unlock", "vault", "--key-file", kf2]);
    assert!(!unlocked.contains("refused"), "{unlocked}");

    // Mistakes are refused, and a wrong key is not reported as damage.
    let bad: [(&[&str], &str); 7] = [
        (
            &["fsck", img, "--unlock", "vault", "--key-file", kf1],
            "wrong key",
        ),
        (
            &["repair", img, "--unlock", "vault", "--key-file", kf1],
            "wrong key",
        ),
        (&["fsck", img, "--unlock", "vault"], "needs a key option"),
        (&["fsck", img, "--key-file", kf2], "needs --unlock"),
        (&["fsck", img, "--unlock"], "requires a subvolume"),
        (
            &["fsck", img, "--unlock", "256", "--key-file", kf2],
            "not encrypted",
        ),
        (
            &["fsck", img, "--unlock", "nope", "--key-file", kf2],
            "not found",
        ),
    ];
    for (args, want) in bad {
        let (good, out) = nxfs(args);
        assert!(!good && out.contains(want), "{args:?}: {out}");
        assert!(!out.contains("CORRUPT"), "{args:?}: {out}");
    }
    ok(&["fsck", img]);

    std::fs::remove_dir_all(&dir).unwrap();
}

/// The id `nxfs subvols` shows for `name`.
fn by_file_id(subvols: &str, name: &str) -> String {
    let line = subvols.lines().find(|l| l.contains(name)).unwrap();
    let id = line.split(|c: char| !c.is_ascii_digit());
    id.into_iter().find(|s| !s.is_empty()).unwrap().to_string()
}

fn parse_received_id(out: &str) -> u64 {
    let line = out
        .lines()
        .find(|l| l.starts_with("nxfs: received "))
        .unwrap_or_else(|| panic!("missing received line in: {out}"));
    line.rsplit_once(" as subvolume ")
        .unwrap_or_else(|| panic!("unexpected received line: {line}"))
        .1
        .trim()
        .parse()
        .unwrap_or_else(|e| panic!("bad subvolume id in '{line}': {e}"))
}

/// Open an image in this test process. Another test thread may be starting
/// a child process at this moment; until the child execs it holds copies of
/// every open file of this process, including an image this test just
/// closed, and with them that image's volume lock. Retry EBUSY briefly.
fn open_img(img: &str, write: bool) -> FileDisk {
    for _ in 0..200 {
        let r = if write {
            FileDisk::open_existing(img)
        } else {
            FileDisk::open_read_only(img)
        };
        match r {
            Err(16) => std::thread::sleep(std::time::Duration::from_millis(10)),
            other => return other.unwrap(),
        }
    }
    panic!("{img}: volume lock still held after 2 s");
}

fn resolve_in_vol(v: &mut Volume<FileDisk>, path: &str) -> nxfs::InodeRef {
    let mut cur = v.root().unwrap();
    for part in path.split('/').filter(|p| !p.is_empty()) {
        cur = v.lookup(cur, part.as_bytes()).unwrap();
    }
    cur
}

fn set_xattr_on_img(img: &str, path: &str, name: &[u8], val: &[u8]) {
    let disk = open_img(img, true);
    let mut v = Volume::mount(disk, false, (1_700_000_000, 0)).unwrap();
    let r = resolve_in_vol(&mut v, path);
    v.set_xattr(r, name, val, 0).unwrap();
    v.unmount().unwrap();
}

fn read_xattrs_on_img(img: &str, subvol: u64, path: &str) -> BTreeMap<Vec<u8>, Vec<u8>> {
    let disk = open_img(img, false);
    let mut v = Volume::mount(disk, true, (1_700_000_000, 0)).unwrap();
    v.select_subvol(subvol).unwrap();
    let r = resolve_in_vol(&mut v, path);
    let mut out = BTreeMap::new();
    for name in v.list_xattr(r).unwrap() {
        let val = v.get_xattr(r, &name).unwrap();
        out.insert(name, val);
    }
    out
}

#[test]
fn send_receive_full_to_file_preserves_tree_contents_and_xattrs() {
    let dir = tmpdir("sr-full");
    let src = dir.join("src.img");
    let dst = dir.join("dst.img");
    let stream = dir.join("snap1.nxfs");
    let src = src.to_str().unwrap();
    let dst = dst.to_str().unwrap();
    let stream = stream.to_str().unwrap();

    ok(&["mkfs", src, "8192"]);
    ok(&["mkfs", dst, "8192"]);
    ok(&["mkdir", src, "/docs"]);
    ok(&["mkdir", src, "/docs/sub"]);
    ok(&["write", src, "/top.txt", "top-level"]);
    ok(&["write", src, "/docs/a.txt", "alpha content"]);
    ok(&["write", src, "/docs/sub/b.txt", "beta content"]);
    set_xattr_on_img(src, "/docs/a.txt", b"user.tag", b"v1");
    set_xattr_on_img(src, "/docs/a.txt", b"nex.role", b"doc");
    set_xattr_on_img(src, "/docs", b"user.dir", b"yes");
    ok(&["snapshot", src, "snap1", "--read-only"]);

    let send_out = ok(&["send", src, "snap1", "-o", stream]);
    assert!(
        send_out.contains("full") && send_out.contains("records") && send_out.contains("bytes"),
        "{send_out}"
    );
    assert!(
        !std::path::Path::new(&format!("{stream}.partial")).exists(),
        "partial file left behind"
    );

    let info = ok(&["send-info", "-i", stream]);
    assert!(info.contains("stream version: 1"), "{info}");
    assert!(info.contains("kind: full"), "{info}");
    assert!(info.contains("subvol: snap1"), "{info}");
    assert!(info.contains("HEADER:") && info.contains("END:"), "{info}");
    assert!(info.contains("payload bytes"), "{info}");

    let recv_out = ok(&["receive", dst, "-i", stream]);
    assert!(
        recv_out.contains("nxfs: received snap1 as subvolume "),
        "{recv_out}"
    );
    let recv_id = parse_received_id(&recv_out);
    let recv_id_s = recv_id.to_string();
    ok(&["set-default", dst, &recv_id_s]);

    assert_eq!(ok(&["cat", dst, "/top.txt"]), "top-level");
    assert_eq!(ok(&["cat", dst, "/docs/a.txt"]), "alpha content");
    assert_eq!(ok(&["cat", dst, "/docs/sub/b.txt"]), "beta content");
    let ls_root = ok(&["ls", dst, "/"]);
    assert!(
        ls_root.contains("docs") && ls_root.contains("top.txt"),
        "{ls_root}"
    );
    let ls_docs = ok(&["ls", dst, "/docs"]);
    assert!(
        ls_docs.contains("a.txt") && ls_docs.contains("sub"),
        "{ls_docs}"
    );

    assert_eq!(
        read_xattrs_on_img(dst, recv_id, "/docs/a.txt"),
        read_xattrs_on_img(src, 257, "/docs/a.txt")
    );
    assert_eq!(
        read_xattrs_on_img(dst, recv_id, "/docs"),
        read_xattrs_on_img(src, 257, "/docs")
    );

    let src_fsck = ok(&["fsck", src]);
    assert!(
        src_fsck.contains("0 corruption finding(s), 0 leak(s)"),
        "{src_fsck}"
    );
    let dst_fsck = ok(&["fsck", dst]);
    assert!(
        dst_fsck.contains("0 corruption finding(s), 0 leak(s)"),
        "{dst_fsck}"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn send_receive_incremental_and_missing_base_failure() {
    let dir = tmpdir("sr-inc");
    let src = dir.join("src.img");
    let dst = dir.join("dst.img");
    let s1_file = dir.join("s1.nxfs");
    let s2_file = dir.join("s2.nxfs");
    let src = src.to_str().unwrap();
    let dst = dst.to_str().unwrap();
    let s1_file = s1_file.to_str().unwrap();
    let s2_file = s2_file.to_str().unwrap();

    ok(&["mkfs", src, "8192"]);
    ok(&["mkfs", dst, "8192"]);
    ok(&["write", src, "/keep.txt", "unchanged"]);
    ok(&["write", src, "/edit.txt", "v1"]);
    ok(&["write", src, "/drop.txt", "gone-soon"]);
    set_xattr_on_img(src, "/edit.txt", b"user.ver", b"1");
    ok(&["snapshot", src, "s1", "--read-only"]);

    ok(&["write", src, "/edit.txt", "v2-updated"]);
    ok(&["rm", src, "/drop.txt"]);
    ok(&["write", src, "/added.txt", "brand-new"]);
    set_xattr_on_img(src, "/edit.txt", b"user.ver", b"2");
    ok(&["snapshot", src, "s2", "--read-only"]);

    ok(&["send", src, "s1", "-o", s1_file]);
    let inc_out = ok(&["send", src, "s2", "--parent", "s1", "-o", s2_file]);
    assert!(inc_out.contains("incremental"), "{inc_out}");

    let info = ok(&["send-info", "-i", s2_file]);
    assert!(
        info.contains("kind: incremental") && info.contains("parent uuid:"),
        "{info}"
    );

    // Receiving the incremental without its base must fail cleanly.
    let (good, out) = nxfs(&["receive", dst, "-i", s2_file]);
    assert!(!good, "incremental without base must fail: {out}");
    assert!(out.contains("RECEIVING"), "{out}");
    let fsck = ok(&["fsck", dst]);
    assert!(fsck.contains("0 corruption finding(s)"), "{fsck}");

    // Receive base then incremental.
    ok(&["receive", dst, "-i", s1_file]);
    let recv2 = ok(&["receive", dst, "-i", s2_file]);
    assert!(recv2.contains("nxfs: received s2 as subvolume "), "{recv2}");
    let id2 = parse_received_id(&recv2);
    let id2_s = id2.to_string();
    ok(&["set-default", dst, &id2_s]);

    assert_eq!(ok(&["cat", dst, "/keep.txt"]), "unchanged");
    assert_eq!(ok(&["cat", dst, "/edit.txt"]), "v2-updated");
    assert_eq!(ok(&["cat", dst, "/added.txt"]), "brand-new");
    let (good, _) = nxfs(&["cat", dst, "/drop.txt"]);
    assert!(!good, "/drop.txt should be deleted in incremental");
    assert_eq!(
        read_xattrs_on_img(dst, id2, "/edit.txt").get(b"user.ver".as_slice()),
        Some(&b"2".to_vec())
    );

    ok(&["fsck", src]);
    ok(&["fsck", dst]);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn send_receive_pipe_stdin_stdout() {
    let dir = tmpdir("sr-pipe");
    let src = dir.join("src.img");
    let dst = dir.join("dst.img");
    let (src, dst) = (src.to_str().unwrap(), dst.to_str().unwrap());

    ok(&["mkfs", src, "8192"]);
    ok(&["mkfs", dst, "8192"]);
    ok(&["mkdir", src, "/dir"]);
    ok(&["write", src, "/pipe.txt", "through-pipe"]);
    ok(&["write", src, "/dir/nested.txt", "nested-pipe"]);
    ok(&["snapshot", src, "piped", "--read-only"]);

    let mut sender = Command::new(env!("CARGO_BIN_EXE_nxfs"))
        .args(["send", src, "piped", "-o", "-"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn nxfs send");
    let pipe_out = sender.stdout.take().expect("send stdout pipe");
    let receiver = Command::new(env!("CARGO_BIN_EXE_nxfs"))
        .args(["receive", dst, "-i", "-"])
        .stdin(Stdio::from(pipe_out))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn nxfs receive");

    let recv_out = receiver.wait_with_output().expect("wait nxfs receive");
    let send_out = sender.wait_with_output().expect("wait nxfs send");
    let send_err = String::from_utf8_lossy(&send_out.stderr);
    let recv_stdout = String::from_utf8_lossy(&recv_out.stdout);
    let recv_stderr = String::from_utf8_lossy(&recv_out.stderr);
    assert!(send_out.status.success(), "send failed: {send_err}");
    assert!(
        recv_out.status.success(),
        "receive failed: {recv_stdout}{recv_stderr}"
    );
    assert!(
        send_err.contains("full") && send_err.contains("records"),
        "{send_err}"
    );
    assert!(
        recv_stdout.contains("nxfs: received piped as subvolume "),
        "{recv_stdout}"
    );

    let id = parse_received_id(&recv_stdout).to_string();
    ok(&["set-default", dst, &id]);
    assert_eq!(ok(&["cat", dst, "/pipe.txt"]), "through-pipe");
    assert_eq!(ok(&["cat", dst, "/dir/nested.txt"]), "nested-pipe");
    ok(&["fsck", dst]);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn send_refuses_writable_and_unknown_snapshots_and_prefers_name() {
    let dir = tmpdir("sr-refuse");
    let src = dir.join("src.img");
    let out_path = dir.join("should-not-exist.nxfs");
    let s257 = dir.join("named-257.nxfs");
    let s258 = dir.join("id-258.nxfs");
    let src = src.to_str().unwrap();
    let out_s = out_path.to_str().unwrap();
    let s257 = s257.to_str().unwrap();
    let s258 = s258.to_str().unwrap();

    ok(&["mkfs", src, "8192"]);
    ok(&["write", src, "/f", "v1"]);
    ok(&["snapshot", src, "rw_snap"]); // id 257, writable
    ok(&["snapshot", src, "ro_snap", "--read-only"]); // id 258, read-only

    let bad_parent_rw = ["send", src, "ro_snap", "--parent", "rw_snap", "-o", out_s];
    let bad_parent_missing = [
        "send",
        src,
        "ro_snap",
        "--parent",
        "no_such_parent",
        "-o",
        out_s,
    ];
    for (args, needle) in [
        (&["send", src, "rw_snap", "-o", out_s][..], "writable"),
        (&["send", src, "256", "-o", out_s], "writable"),
        (&bad_parent_rw, "writable"),
        (&["send", src, "no_such_snap", "-o", out_s], "not found"),
        (&bad_parent_missing, "not found"),
    ] {
        let (good, out) = nxfs(args);
        assert!(!good, "{args:?} must fail: {out}");
        assert!(out.contains(needle), "{args:?}: {out}");
        assert!(!out_path.exists(), "{args:?} created output file");
        assert!(
            !std::path::Path::new(&format!("{out_s}.partial")).exists(),
            "{args:?} created partial file"
        );
    }

    // All-digit snapshot name takes precedence over matching numeric subvol id.
    ok(&["write", src, "/f", "named-257"]);
    ok(&["snapshot", src, "257", "--read-only"]); // id 259, named "257"
    ok(&["send", src, "257", "-o", s257]);
    assert!(ok(&["send-info", "-i", s257]).contains("subvol: 257"));

    // Numeric id still resolves when no subvolume has that name.
    ok(&["send", src, "258", "-o", s258]);
    assert!(ok(&["send-info", "-i", s258]).contains("subvol: ro_snap"));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn send_receive_corrupted_stream_fails_cleanly_and_recovers() {
    let dir = tmpdir("sr-corrupt");
    let src = dir.join("src.img");
    let dst = dir.join("dst.img");
    let good_stream = dir.join("good.nxfs");
    let bad_stream = dir.join("bad.nxfs");
    let src = src.to_str().unwrap();
    let dst = dst.to_str().unwrap();
    let good_s = good_stream.to_str().unwrap();
    let bad_s = bad_stream.to_str().unwrap();

    ok(&["mkfs", src, "8192"]);
    ok(&["mkfs", dst, "8192"]);
    let payload = "0123456789abcdef".repeat(4096);
    ok(&["write", src, "/big.bin", &payload]);
    ok(&["snapshot", src, "s1", "--read-only"]);
    ok(&["send", src, "s1", "-o", good_s]);

    let mut bytes = std::fs::read(&good_stream).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0x01;
    std::fs::write(&bad_stream, &bytes).unwrap();

    // send-info detects the bad CRC and reports record index and offset.
    let (info_ok, info_out) = nxfs(&["send-info", "-i", bad_s]);
    assert!(
        !info_ok,
        "send-info must reject corrupted stream: {info_out}"
    );
    assert!(
        info_out.contains("record ") && info_out.contains("offset "),
        "{info_out}"
    );

    // receive fails nonzero, notes RECEIVING cleanup, and fsck stays clean.
    let (recv_ok, recv_out) = nxfs(&["receive", dst, "-i", bad_s]);
    assert!(!recv_ok, "receive must reject corrupted stream: {recv_out}");
    assert!(recv_out.contains("RECEIVING"), "{recv_out}");
    let fsck = ok(&["fsck", dst]);
    assert!(fsck.contains("0 corruption finding(s)"), "{fsck}");

    // A later good receive reclaims the incomplete receive and succeeds.
    let ok_out = ok(&["receive", dst, "-i", good_s]);
    let id = parse_received_id(&ok_out).to_string();
    ok(&["set-default", dst, &id]);
    assert_eq!(ok(&["cat", dst, "/big.bin"]), payload);
    let fsck_after = ok(&["fsck", dst]);
    assert!(
        fsck_after.contains("0 corruption finding(s), 0 leak(s), 0 pending"),
        "{fsck_after}"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn send_output_file_failure_leaves_no_partial_or_target() {
    let dir = tmpdir("sr-outfail");
    let src = dir.join("src.img");
    let src_s = src.to_str().unwrap();

    ok(&["mkfs", src_s, "4096"]);
    ok(&["write", src_s, "/a", "hello"]);
    ok(&["snapshot", src_s, "s1", "--read-only"]);

    // Nonexistent parent directory: neither target nor .partial is created.
    let missing_out = dir.join("no-such-dir").join("out.nxfs");
    let missing_s = missing_out.to_str().unwrap();
    let (good, out) = nxfs(&["send", src_s, "s1", "-o", missing_s]);
    assert!(!good, "send to missing dir must fail: {out}");
    assert!(out.contains(missing_s), "error should name path: {out}");
    assert!(!missing_out.exists());
    assert!(!std::path::Path::new(&format!("{missing_s}.partial")).exists());

    // Target path is an existing directory: rename fails and .partial is removed.
    let target_dir = dir.join("existing-dir");
    std::fs::create_dir(&target_dir).unwrap();
    let target_dir_s = target_dir.to_str().unwrap();
    let (good, out) = nxfs(&["send", src_s, "s1", "-o", target_dir_s]);
    assert!(!good, "send over existing dir must fail: {out}");
    assert!(out.contains(target_dir_s), "error should name path: {out}");
    assert!(!std::path::Path::new(&format!("{target_dir_s}.partial")).exists());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn send_receive_rename_and_lz4_round_trip() {
    let dir = tmpdir("sr-lz4");
    let src = dir.join("src.img");
    let dst = dir.join("dst.img");
    let raw_stream = dir.join("raw.nxfs");
    let lz4_stream = dir.join("lz4.nxfs");
    let src = src.to_str().unwrap();
    let dst = dst.to_str().unwrap();
    let raw_s = raw_stream.to_str().unwrap();
    let lz4_s = lz4_stream.to_str().unwrap();

    ok(&["mkfs", src, "8192"]);
    ok(&["mkfs", dst, "8192"]);
    // 68 KB: one argv string must stay under 128 KiB.
    let payload = "nxfs-lz4-pattern-".repeat(4000);
    ok(&["write", src, "/repeat.txt", &payload]);
    ok(&["snapshot", src, "orig", "--read-only"]);

    ok(&["send", src, "orig", "-o", raw_s]);
    ok(&["send", src, "orig", "--lz4", "-o", lz4_s]);
    let raw_len = std::fs::metadata(&raw_stream).unwrap().len();
    let lz4_len = std::fs::metadata(&lz4_stream).unwrap().len();
    assert!(
        lz4_len < raw_len / 2,
        "expected lz4 stream ({lz4_len}) much smaller than raw ({raw_len})"
    );

    let info = ok(&["send-info", "-i", lz4_s]);
    assert!(info.contains("compression: lz4"), "{info}");

    let recv = ok(&["receive", dst, "-i", lz4_s, "--name", "renamed-snap"]);
    assert!(
        recv.contains("nxfs: received renamed-snap as subvolume "),
        "{recv}"
    );
    let subs = ok(&["subvols", dst]);
    assert!(
        subs.contains("renamed-snap") && !subs.contains("orig"),
        "{subs}"
    );

    let id = parse_received_id(&recv).to_string();
    ok(&["set-default", dst, &id]);
    assert_eq!(ok(&["cat", dst, "/repeat.txt"]), payload);
    let fsck = ok(&["fsck", dst]);
    assert!(
        fsck.contains("0 corruption finding(s), 0 leak(s)"),
        "{fsck}"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A copy that small readers can read, and a stream of a later version: the message
/// names what is missing, or how much was passed over.
#[test]
fn receive_basic_and_from_a_later_version() {
    use nxfs::engine::send::{FLAG_OPTIONAL, REC_END, REC_HEADER, StreamWriter};
    let dir = tmpdir("sr-later");
    let path = |n: &str| dir.join(n).to_str().unwrap().to_string();
    let (src, dst, raw) = (path("src.img"), path("dst.img"), path("raw.nxfs"));
    let (src, dst, raw) = (src.as_str(), dst.as_str(), raw.as_str());
    ok(&["mkfs", src, "8192"]);
    ok(&["mkfs", dst, "8192"]);
    ok(&["write", src, "/f", "hello"]);
    ok(&["snapshot", src, "one", "--read-only"]);
    ok(&["send", src, "one", "-o", raw]);
    ok(&["receive", dst, "-i", raw, "--basic"]);
    let subs = ok(&["subvols", dst]);
    let one = subs.lines().find(|l| l.ends_with(" one")).unwrap();
    assert!(one.contains("read-only basic "), "{subs}");
    assert_eq!(subs.matches("basic").count(), 1, "{subs}");

    // The records again, by the text: a header of 16 bytes, and 4 bytes of CRC.
    let bytes = std::fs::read(raw).unwrap();
    let later = |feature: &[u8], extra: u16| {
        let mut out = Vec::new();
        let mut w = StreamWriter::new(&mut out, false);
        let mut at = 0;
        while at < bytes.len() {
            let u16_at = |o: usize| u16::from_le_bytes([bytes[at + o], bytes[at + o + 1]]);
            let len = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
            let (fixed, rest) = bytes[at + 16..at + 16 + len].split_at(u16_at(8).into());
            let mut fixed = fixed.to_vec();
            match u16_at(0) {
                REC_END => break,
                REC_HEADER if !feature.is_empty() => {
                    fixed[10] = 1;
                    w.write_raw(REC_HEADER, 0, &fixed, &[feature]).unwrap();
                }
                ty => w.write_raw(ty, u16_at(2), &fixed, &[rest]).unwrap(),
            }
            at += 16 + len + 4;
        }
        w.write_raw(900, extra, b"new", &[]).unwrap();
        w.finish().unwrap();
        std::fs::write(raw, &out).unwrap();
    };
    later(b"", FLAG_OPTIONAL);
    let out = ok(&["receive", dst, "-i", raw, "--name", "two"]);
    assert!(out.contains("passed over: 1\n"), "{out}");
    later(b"\x08sparkles", FLAG_OPTIONAL);
    for args in [&["receive", dst, "-i", raw][..], &["send-info", "-i", raw]] {
        let (good, out) = nxfs(args);
        assert!(!good && out.contains("lacks: sparkles"), "{out}");
    }
    let fsck = ok(&["fsck", dst]);
    assert!(fsck.contains("0 corruption finding(s), 0 leak(s)"));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn locked_image_prints_mount_hint_and_delete_subvol_accepts_name() {
    let dir = tmpdir("sr-phase3-cli");
    let img = dir.join("v.img");
    let out_file = dir.join("out.nxfs");
    let img_s = img.to_str().unwrap();
    let out_s = out_file.to_str().unwrap();

    ok(&["mkfs", img_s, "8192"]);
    ok(&["write", img_s, "/f", "hello"]);
    ok(&["snapshot", img_s, "snap-keep", "--read-only"]);
    ok(&["snapshot", img_s, "snap-del", "--read-only"]);

    // Hold the volume lock as a running FUSE mount would: snapshot, subvols,
    // delete-subvol, and send must all fail with EBUSY and hint --mount <dir>.
    let holder = std::fs::File::options()
        .read(true)
        .write(true)
        .open(img_s)
        .unwrap();
    holder.lock().unwrap();
    for args in [
        &["subvols", img_s][..],
        &["snapshot", img_s, "s2", "--read-only"],
        &["delete-subvol", img_s, "snap-del"],
        &["send", img_s, "snap-keep", "-o", out_s],
    ] {
        let (good, out) = nxfs(args);
        assert!(!good, "{args:?} must fail while locked: {out}");
        assert!(
            out.contains("is in use") && out.contains("--mount <dir>"),
            "{args:?}: expected --mount <dir> hint, got: {out}"
        );
    }
    assert!(!out_file.exists());
    drop(holder);

    // delete-subvol accepts a snapshot name (not only a numeric id).
    ok(&["delete-subvol", img_s, "snap-del"]);
    let subs = ok(&["subvols", img_s]);
    assert!(
        subs.contains("snap-keep") && !subs.contains("snap-del"),
        "{subs}"
    );

    // --mount against a directory with no running daemon fails cleanly and
    // leaves no partial/output file behind.
    let mnt_stub = dir.join("empty-mnt");
    std::fs::create_dir(&mnt_stub).unwrap();
    let mnt_s = mnt_stub.to_str().unwrap();
    let (good, out) = nxfs(&["send", "--mount", mnt_s, "snap-keep", "-o", out_s]);
    assert!(!good, "send --mount without daemon must fail: {out}");
    assert!(!out_file.exists());
    assert!(!std::path::Path::new(&format!("{out_s}.partial")).exists());

    ok(&["fsck", img_s]);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Space that a pool has not made chunks of yet is free space, also for a command that
/// opens it for reading only.
#[test]
fn statfs_counts_what_a_pool_can_still_take() {
    let dir = tmpdir("pool-statfs");
    let spec = ["a", "b", "c", "d"].map(|n| dir.join(n).to_str().unwrap().to_string());
    let spec = spec.join(",");
    ok(&["mkfs", &spec, "98400", "--profile", "raidz1"]);
    let out = ok(&["statfs", &spec]);
    let words: Vec<_> = out.split_whitespace().collect();
    let number = |name: &str| -> u64 {
        let at = words.iter().position(|w| *w == name).expect("the name");
        words[at + 1].parse().expect("a number")
    };
    // (Four members, one of them parity; the metadata is a mirror.)
    assert!(number("blocks") > 2 * 98_400, "{out}");
    assert!(number("available") > 2 * 98_400 - 40_000, "{out}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A two-member mirror that lost a member can take no new blocks, so it
/// mounts read-only; `replace` must repair it all the same. The commands say
/// which member is missing.
#[test]
fn a_two_disk_mirror_is_repaired_by_replace() {
    let dir = tmpdir("mirror-replace");
    let path = |n: &str| dir.join(n).to_str().unwrap().to_string();
    let (a, b, new) = (path("a.img"), path("b.img"), path("new.img"));
    let spec = [a.as_str(), b.as_str()].join(",");
    ok(&["mkfs", &spec, "98400", "--profile", "mirror2"]);
    let payload = "x".repeat(70_000);
    ok(&["write", &spec, "/big", &payload]);
    for cmd in ["fsck", "statfs", "scrub"] {
        assert!(!ok(&[cmd, &spec]).contains("degraded"), "{cmd}");
    }
    std::fs::remove_file(&b).unwrap();
    for cmd in ["fsck", "statfs"] {
        let out = ok(&[cmd, &a]);
        assert!(
            out.contains("member 1 (device ") && out.contains("is missing"),
            "{cmd}: {out}"
        );
    }
    let out = ok(&["statfs", &a]);
    assert!(
        out.contains("can only be read: members are missing"),
        "{out}"
    );
    let (good, out) = nxfs(&["write", &a, "/no", "x"]);
    assert!(!good && out.contains("read-only"), "{out}");
    let out = ok(&["replace", &a, "1", &new, "98400"]);
    assert!(out.contains("members Online, Online"), "{out}");
    let spec = [a.as_str(), new.as_str()].join(",");
    assert!(!ok(&["fsck", &spec]).contains("degraded"));
    ok(&["write", &spec, "/more", "y"]);
    // The new member alone has everything.
    assert_eq!(ok(&["cat", &new, "/big"]), payload);
    assert_eq!(ok(&["cat", &new, "/more"]), "y");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A mirror whose halves were written without each other does not open, and the message
/// names the devices. `--part` chooses one, by path or by uuid.
#[test]
fn a_pool_that_was_used_in_parts_asks_which_one() {
    let dir = tmpdir("mirror-parts");
    let path = |n: &str| dir.join(n).to_str().unwrap().to_string();
    let (a, b) = (path("a.img"), path("b.img"));
    let spec = [a.as_str(), b.as_str()].join(",");
    ok(&["mkfs", &spec, "98400", "--profile", "mirror2"]);
    ok(&["write", &spec, "/f", "both"]);
    let (good, out) = nxfs(&["write", &a, "/f", "a"]);
    assert!(!good, "{out}");
    ok(&["--degraded", "write", &a, "/f", "only a"]);
    ok(&["--degraded", "write", &b, "/f", "only b"]);
    let before = [&a, &b].map(|p| std::fs::read(p).unwrap());
    let (good, out) = nxfs(&["cat", &spec, "/f"]);
    assert!(!good && out.contains("used in parts"), "{out}");
    let line = format!("\n  {b}: device ");
    assert!(out.contains(&line), "{out}");
    let uuid = out.split(&line).nth(1).unwrap().lines().next().unwrap();
    let (good, out) = nxfs(&["--part", "nobody", "cat", &spec, "/f"]);
    assert!(!good && out.contains("neither one of the devices"), "{out}");
    assert_eq!(ok(&["--part", &a, "cat", &spec, "/f"]), "only a");
    assert_eq!(ok(&["--part", uuid, "cat", &spec, "/f"]), "only b");
    assert!(
        [&a, &b].map(|p| std::fs::read(p).unwrap()) == before,
        "written"
    );
    // To write is to decide.
    ok(&["--part", uuid, "rebuild", &spec]);
    for p in [&a, &b, &spec] {
        assert_eq!(ok(&["cat", p, "/f"]), "only b");
    }
    ok(&["fsck", &spec]);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// `scrub` fails when a block has no good copy left.
#[test]
fn scrub_reports_lost_blocks_in_its_exit_status() {
    use std::os::unix::fs::FileExt;
    let dir = tmpdir("scrub-lost");
    let imgs = ["a.img", "b.img"].map(|n| dir.join(n).to_str().unwrap().to_string());
    let spec = imgs.join(",");
    ok(&["mkfs", &spec, "98400", "--profile", "mirror2"]);
    let payload = "unmistakable payload ".repeat(1000);
    ok(&["write", &spec, "/f", &payload]);
    for (i, img) in imgs.iter().enumerate() {
        let data = std::fs::read(img).unwrap();
        let at = (0..data.len())
            .step_by(4096)
            .find(|&o| data[o..].starts_with(&payload.as_bytes()[..200]))
            .expect("the file's first block");
        let f = std::fs::OpenOptions::new().write(true).open(img).unwrap();
        f.write_all_at(b"damage", at as u64 + 100).unwrap();
        let (good, out) = nxfs(&["scrub", &spec]);
        // One bad copy is healed; with both bad there is nothing to heal from.
        if i == 0 {
            assert!(good && out.contains("1 healed"), "{out}");
            f.write_all_at(b"damage", at as u64 + 100).unwrap();
        } else {
            assert!(!good && out.contains("1 unrecoverable"), "{out}");
            assert!(out.contains("no good copy left"), "{out}");
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A refused `mkfs` leaves the volume that is there alone.
#[test]
fn a_refused_mkfs_changes_nothing() {
    let dir = tmpdir("mkfs-refused");
    let img = dir.join("v.img").to_str().unwrap().to_string();
    ok(&["mkfs", &img, "4096"]);
    ok(&["write", &img, "/precious", "data"]);
    for blocks in ["300", "0", "1023", "99999999999999999"] {
        let (good, out) = nxfs(&["mkfs", &img, blocks]);
        assert!(!good && out.contains("a volume has "), "{out}");
        assert_eq!(ok(&["cat", &img, "/precious"]), "data", "mkfs {blocks}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// `mkfs`, `add` and `replace` stop at a device or file that holds something, say what it
/// is, and use it only with `--force`. Then nothing of the old file system can be found.
#[test]
fn what_is_on_a_device_is_not_overwritten_without_force() {
    let dir = tmpdir("old-data");
    let path = |n: &str| dir.join(n).to_str().unwrap().to_string();
    let size = 98400 * 4096;
    // An ext4 file system (what is left of one), with a mark at the end, too; a photo.
    let (ext4, photo) = (path("ext4.img"), path("photo.jpg"));
    let make = |img: &str| {
        let mut data = vec![0u8; 200 * 4096];
        data[1080..1082].copy_from_slice(&[0x53, 0xef]);
        data[199 * 4096..].fill(0xaa);
        std::fs::write(img, &data).unwrap();
        data
    };
    std::fs::write(&photo, b"\xff\xd8\xff\xe0 a picture").unwrap();
    let (a, b, c) = (path("a.img"), path("b.img"), path("c.img"));
    let pool = [a.as_str(), b.as_str()].join(",");
    ok(&["mkfs", &pool, "98400", "--profile", "mirror2"]);
    let whole = std::fs::read(&a).unwrap();
    let old = make(&ext4);
    // An empty file, or one with only zeros, is free.
    std::fs::File::create(&c).unwrap().set_len(size).unwrap();

    let mixed = [c.as_str(), ext4.as_str()].join(",");
    for (args, what) in [
        (&["mkfs", &ext4, "98400"][..], "ext4"),
        (&["mkfs", &mixed, "98400"], "ext4"),
        (&["add", &pool, &ext4, "98400"], "ext4"),
        (&["add", &pool, &ext4], "ext4"),
        (&["replace", &a, "1", &ext4, "98400"], "ext4"),
        (&["mkfs", &photo, "98400"], "other data"),
        (&["mkfs", &a, "98400"], "an NXFS volume"),
        (&["replace", &a, "1", &b], "an NXFS volume"),
    ] {
        let (good, out) = nxfs(args);
        assert!(
            !good && out.contains("Nothing was changed"),
            "{args:?}: {out}"
        );
        assert!(
            out.contains(what) && out.contains("--force"),
            "{args:?}: {out}"
        );
        assert!(std::fs::read(&ext4).unwrap() == old, "{args:?}");
        assert_eq!(std::fs::read(&photo).unwrap().len(), 14, "{args:?}");
    }
    assert!(std::fs::read(&a).unwrap() == whole, "the pool was changed");
    let free = std::fs::read(&c).unwrap();
    assert!(free.iter().all(|&b| b == 0), "a new device was changed");

    ok(&["mkfs", &ext4, "4096", "--force"]);
    let now = std::fs::read(&ext4).unwrap();
    assert!(
        now[..16 * 4096].iter().all(|&b| b == 0),
        "the old mark is there"
    );
    ok(&["fsck", &ext4]);
    make(&ext4);
    ok(&["add", &pool, &ext4, "98400", "--force"]);
    let pool = [pool.as_str(), ext4.as_str()].join(",");
    ok(&["fsck", &pool]);
    let left = [a.as_str(), ext4.as_str()].join(",");
    ok(&["replace", &left, "1", "--force", &b]);
    ok(&["fsck", &pool]);
    ok(&["mkfs", &c, "4096"]);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Arguments a command does not know are refused, not ignored, and messages
/// name the reason.
#[test]
fn wrong_arguments_are_refused_with_a_reason() {
    let dir = tmpdir("args");
    let img = dir.join("v.img").to_str().unwrap().to_string();
    ok(&["mkfs", &img, "4096"]);
    ok(&["write", &img, "/a", "1"]);
    ok(&["write", &img, "/b", "2"]);
    ok(&["mkdir", &img, "/d"]);
    for args in [
        &["rm", &img, "/a", "/b"][..],
        &["write", &img, "/a", "hello", "world"],
        &["ls", &img, "/", "/d"],
        &["cat", &img, "/a", "/b"],
        &["mkdir", &img, "/x", "/y"],
        &["set-default", &img, "256", "257"],
        &["statfs", &img, "x"],
    ] {
        let (good, out) = nxfs(args);
        assert!(
            !good && out.contains("unexpected argument"),
            "{args:?}: {out}"
        );
    }
    assert_eq!(ok(&["cat", &img, "/a"]), "1");
    let (good, out) = nxfs(&["cat", &img, "/d"]);
    assert!(!good && out.contains("is a directory"), "{out}");
    let gone = dir.join("gone.img").to_str().unwrap().to_string();
    let (good, out) = nxfs(&["ls", &gone]);
    assert!(!good && out.contains("No such file"), "{out}");
    let (good, out) = nxfs(&["mount"]);
    assert!(!good && !out.contains("panicked"), "{out}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A closed or full standard output is an error, not a panic.
#[test]
fn output_that_cannot_be_written_does_not_panic() {
    let dir = tmpdir("stdout");
    let img = dir.join("v.img").to_str().unwrap().to_string();
    ok(&["mkfs", &img, "4096"]);
    for i in 0..5 {
        ok(&["mkdir", &img, &format!("/d{i}")]);
    }
    for args in [
        &["ls", img.as_str()][..],
        &["statfs", &img],
        &["fsck", &img],
    ] {
        for closed in [false, true] {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_nxfs"));
            cmd.args(args).stderr(Stdio::piped());
            if closed {
                let (reader, writer) = std::io::pipe().unwrap();
                drop(reader);
                cmd.stdout(writer);
            } else {
                cmd.stdout(std::fs::File::create("/dev/full").unwrap());
            }
            let out = cmd.output().unwrap();
            let err = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(1), "{args:?}: {err}");
            assert!(!err.contains("panicked"), "{args:?}: {err}");
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A three-way mirror that lost two members gets both back with one command, or one
/// after the other.
#[test]
fn two_lost_mirror_members_are_replaced_in_one_command() {
    let dir = tmpdir("mirror3-replace");
    let path = |n: &str| dir.join(n).to_str().unwrap().to_string();
    let (a, b, c) = (path("a.img"), path("b.img"), path("c.img"));
    let (n1, n2) = (path("n1.img"), path("n2.img"));
    let spec = [a.as_str(), b.as_str(), c.as_str()].join(",");
    ok(&["mkfs", &spec, "98400", "--profile", "mirror3"]);
    ok(&["write", &spec, "/f", "still here"]);
    std::fs::remove_file(&b).unwrap();
    std::fs::remove_file(&c).unwrap();
    let new = [n1.as_str(), n2.as_str()].join(",");
    for (ids, devs) in [("1", new.as_str()), ("1,1", &new), ("1,2", &n1)] {
        let (good, out) = nxfs(&["replace", &a, ids, devs, "98400"]);
        assert!(!good && !out.contains("rebuilt"), "{ids} {devs}: {out}");
    }
    let out = ok(&["replace", &a, "1,2", &new, "98400"]);
    assert!(out.contains("members Online, Online, Online"), "{out}");
    for one in [&n1, &n2] {
        assert_eq!(ok(&["cat", one, "/f"]), "still here");
    }
    ok(&["fsck", &[a.as_str(), &n1, &n2].join(",")]);
    let (n3, n4) = (path("n3.img"), path("n4.img"));
    ok(&["replace", &n2, "0", &n3, "98400"]);
    let two = [n2.as_str(), n3.as_str()].join(",");
    ok(&["replace", &two, "1", &n4, "98400"]);
    assert_eq!(ok(&["cat", &n4, "/f"]), "still here");
    ok(&["fsck", &[n2.as_str(), &n3, &n4].join(",")]);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// `replace` of members that the pool cannot do without together, though without each
/// alone, touches neither new device, and does not make one either.
#[test]
fn replace_of_too_many_members_touches_no_new_device() {
    let dir = tmpdir("replace-too-many");
    let path = |n: &str| dir.join(n).to_str().unwrap().to_string();
    let (a, b, n1, n2) = (path("a.img"), path("b.img"), path("n1.img"), path("n2.img"));
    let spec = [a.as_str(), b.as_str()].join(",");
    ok(&["mkfs", &spec, "98400", "--profile", "mirror2"]);
    ok(&["write", &spec, "/f", "still here"]);
    let new = [n1.as_str(), n2.as_str()].join(",");
    let refused = |args: &[&str], what: &str| {
        let (good, out) = nxfs(args);
        assert!(!good && out.contains(what), "{args:?}: {out}");
    };
    let without = "not everything can be read";
    refused(&["replace", &spec, "0,1", &new, "98400"], without);
    // Too small for what is on the member: also seen before the file is made.
    refused(&["replace", &spec, "0", &n1, "4096"], "too small");
    refused(&["add", &spec, &n1, "100"], "add");
    assert!(!std::path::Path::new(&n1).exists());
    assert!(!std::path::Path::new(&n2).exists());
    for n in [&n1, &n2] {
        ok(&["mkfs", n, "98400"]);
        ok(&["write", n, "/mine", "not yours"]);
    }
    refused(&["replace", &spec, "0,1", &new, "--force"], without);
    refused(
        &["replace", &spec, "0,1", &new, "98400", "--force"],
        without,
    );
    refused(
        &["replace", &spec, "0", &n1, "4096", "--force"],
        "too small",
    );
    for n in [&n1, &n2] {
        assert_eq!(ok(&["cat", n, "/mine"]), "not yours");
        ok(&["fsck", n]);
    }
    let out = ok(&["members", &spec]);
    assert!(!out.contains("Rebuilding"), "{out}");
    ok(&["fsck", &spec]);
    std::fs::remove_dir_all(&dir).unwrap();
}

fn read_blk(img: &str, b: u64) -> Vec<u8> {
    use std::os::unix::fs::FileExt;
    let mut buf = vec![0u8; 4096];
    let f = std::fs::File::open(img).unwrap();
    f.read_exact_at(&mut buf, b * 4096).unwrap();
    buf
}

fn write_blk(img: &str, b: u64, data: &[u8]) {
    use std::os::unix::fs::FileExt;
    let f = std::fs::OpenOptions::new().write(true).open(img).unwrap();
    f.write_all_at(data, b * 4096).unwrap();
}

fn le64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

/// `fsck` fails when the newest commit is damaged, also if an older one is
/// whole, and when its two slot copies differ. A torn copy is what a power
/// cut leaves, and no finding.
#[test]
fn fsck_fails_when_the_newest_commit_is_damaged() {
    let dir = tmpdir("newest-commit");
    let img = dir.join("v.img").to_str().unwrap().to_string();
    let blocks = 4096;
    ok(&["mkfs", &img, "4096"]);
    ok(&["write", &img, "/a", "one"]);
    ok(&["write", &img, "/b", "two"]);
    let good = std::fs::read(&img).unwrap();
    // The first ring is at blocks 17..33, the second one at the end.
    let newest = (17..33)
        .filter(|&b| read_blk(&img, b).starts_with(b"NXFSCMT\0"))
        .max_by_key(|&b| le64(&read_blk(&img, b), 32))
        .unwrap();
    let slot = read_blk(&img, newest);
    let backup = blocks - 16 + (newest - 17);
    assert_eq!(read_blk(&img, backup), slot);

    write_blk(&img, le64(&slot, 144), &[0; 4096]);
    let (good_exit, out) = nxfs(&["fsck", &img]);
    assert!(!good_exit && out.contains("damaged trees"), "{out}");
    assert!(out.contains("1 corruption finding(s)"), "{out}");

    std::fs::write(&img, &good).unwrap();
    let mut other = slot.clone();
    other[12] ^= 1; // the flag "clean unmount"
    let crc = nxfs::storage::crc32c(&other[..4092]);
    other[4092..].copy_from_slice(&crc.to_le_bytes());
    write_blk(&img, backup, &other);
    let (good_exit, out) = nxfs(&["fsck", &img]);
    assert!(!good_exit && out.contains("valid but differ"), "{out}");

    // One copy is enough to work with, and the next mount that writes makes the other one.
    write_blk(&img, backup, &[0; 4096]);
    let (good_exit, out) = nxfs(&["fsck", &img]);
    assert!(
        !good_exit && out.contains("one of its two copies is lost"),
        "{out}"
    );
    assert!(out.contains("1 corruption finding(s)"), "{out}");
    ok(&["write", &img, "/c", "three"]);
    let out = ok(&["fsck", &img]);
    assert!(out.contains("0 corruption finding(s), 0 leak(s)"), "{out}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A repair that has to stop writes nothing, also not the mark of a clean
/// unmount, which takes the place of the oldest commit slot.
#[test]
fn a_refused_repair_changes_no_byte() {
    let dir = tmpdir("repair-refused");
    let img = dir.join("v.img").to_str().unwrap().to_string();
    ok(&["mkfs", &img, "8192"]);
    let mut v = Volume::mount(open_img(&img, true), false, (1000, 0)).unwrap();
    let root = v.root().unwrap();
    for i in 0..150 {
        let f = v.create(root, format!("f{i}").as_bytes(), 0o644).unwrap();
        v.write_at(f, 0, &[1; 4096]).unwrap();
    }
    v.unmount().unwrap();
    // A leaf of the extent tree (2) that the last commits wrote.
    let leaf = (64..8192 - 17)
        .filter(|&b| {
            let n = read_blk(&img, b);
            n.starts_with(b"NXFN") && le64(&n, 32) == 2 && n[48] == 0
        })
        .max_by_key(|&b| le64(&read_blk(&img, b), 40))
        .unwrap();
    write_blk(&img, leaf, &[0; 4096]);
    let before = std::fs::read(&img).unwrap();
    let (good, out) = nxfs(&["repair", &img, "--salvage"]);
    assert!(!good && out.contains("no change"), "{out}");
    assert!(std::fs::read(&img).unwrap() == before, "{out}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// `repair --salvage` names a file that lost data and fails. Reading that file
/// fails as well, until it is deleted.
#[test]
fn salvage_names_the_files_that_lost_data() {
    let dir = tmpdir("salvage-lost");
    let img = dir.join("v.img").to_str().unwrap().to_string();
    ok(&["mkfs", &img, "8192"]);
    let mut v = Volume::mount(open_img(&img, true), false, (1000, 0)).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"database", 0o644).unwrap();
    for i in 0..300 {
        v.write_at(f, 2 * i * 4096, &[1; 4096]).unwrap();
    }
    v.unmount().unwrap();
    // The newest nodes of the subvolume (256) that hold only extents (type 5) of
    // the file: the first key is behind the header of 96 bytes.
    let of_file = |n: &[u8]| n.starts_with(b"NXFN") && le64(n, 32) == 256 && n[48] == 0;
    let mut hit = 0;
    for b in 64..8192 - 17 {
        let n = read_blk(&img, b);
        if of_file(&n) && le64(&n, 40) > 100 && !n.windows(8).any(|w| w == b"database") {
            write_blk(&img, b, &[0; 4096]);
            hit += 1;
        }
    }
    assert!(hit > 0);
    let (good, out) = nxfs(&["repair", &img, "--salvage"]);
    assert!(
        !good && out.contains("LOST: /database (inode 257, "),
        "{out}"
    );
    assert!(out.contains("reading them now fails"), "{out}");
    let (good, out) = nxfs(&["fsck", &img]);
    assert!(!good && out.contains("damaged file: /database"), "{out}");
    assert!(!nxfs(&["cat", &img, "/database"]).0);
    ok(&["rm", &img, "/database"]);
    ok(&["fsck", &img]);
    ok(&["repair", &img, "--salvage"]);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A salvage that gives up files together with their names says so, and fails.
#[test]
fn salvage_tells_of_files_without_a_name() {
    let dir = tmpdir("salvage-gone");
    let img = dir.join("v.img").to_str().unwrap().to_string();
    ok(&["mkfs", &img, "8192"]);
    let mut v = Volume::mount(open_img(&img, true), false, (1000, 0)).unwrap();
    let root = v.root().unwrap();
    for i in 0..4 {
        let name = format!("photo{i}");
        let f = v.create(root, name.as_bytes(), 0o644).unwrap();
        v.write_at(f, 0, &[1; 5000]).unwrap();
    }
    let f = v.create(root, b"big", 0o644).unwrap();
    for i in 0..300 {
        v.write_at(f, 2 * i * 4096, &[1; 4096]).unwrap();
    }
    v.unmount().unwrap();
    // The newest leaf of the subvolume with the names.
    let names = |n: &[u8]| n.windows(6).any(|w| w == b"photo0");
    let leaf = (64..8192 - 17)
        .map(|b| (b, read_blk(&img, b)))
        .filter(|(_, n)| n.starts_with(b"NXFN") && le64(n, 32) == 256 && names(n))
        .max_by_key(|(_, n)| le64(n, 40));
    write_blk(&img, leaf.unwrap().0, &[0; 4096]);
    let (good, out) = nxfs(&["fsck", &img]);
    assert!(!good && out.contains("damaged node"), "{out}");
    let (good, out) = nxfs(&["repair", &img, "--salvage"]);
    assert!(!good && out.contains("but data is lost"), "{out}");
    for ino in 257..261 {
        let line = format!("LOST: subvolume 256: gone: inode {ino}, with 2 blocks of data");
        assert!(out.contains(&line), "{out}");
    }
    ok(&["fsck", &img]);
    ok(&["repair", &img, "--salvage"]);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// `--drop-tree` of a tree that is there, or of nothing, fails and changes nothing.
#[test]
fn repair_gives_up_no_tree_that_can_be_found() {
    let dir = tmpdir("drop-tree");
    let img = dir.join("v.img").to_str().unwrap().to_string();
    ok(&["mkfs", &img, "8192"]);
    ok(&["write", &img, "/f", "text"]);
    ok(&["snapshot", &img, "snap", "--read-only"]);
    let before = ok(&["subvols", &img]);
    for (id, why) in [("257", "can be found"), ("999", "nothing with this number")] {
        let option = format!("--drop-tree={id}");
        let (good, out) = nxfs(&["repair", &img, &option]);
        let line = format!("refused: {option}: ");
        assert!(!good && out.contains(&line) && out.contains(why), "{out}");
        assert!(out.contains("nothing was given up"), "{out}");
    }
    for bad in ["--drop-tree=", "--drop-tree=x", "--drop-tree=-1"] {
        let (good, out) = nxfs(&["repair", &img, bad]);
        assert!(!good && out.contains("not a number"), "{out}");
    }
    assert_eq!(ok(&["subvols", &img]), before);
    ok(&["fsck", &img]);
    ok(&["repair", &img]);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// `scrub` fails when it leaves a bad copy, here because the pool is
/// read-only without its third member.
#[test]
fn scrub_fails_when_it_cannot_heal() {
    let dir = tmpdir("scrub-read-only");
    let imgs = ["a.img", "b.img", "c.img"].map(|n| dir.join(n).to_str().unwrap().to_string());
    ok(&["mkfs", &imgs.join(","), "98400", "--profile", "mirror3"]);
    let payload = "unmistakable payload ".repeat(300);
    ok(&["write", &imgs.join(","), "/f", &payload]);
    std::fs::remove_file(&imgs[2]).unwrap();
    let two = imgs[..2].join(",");
    let out = ok(&["scrub", &two]);
    assert!(out.contains("0 bad"), "{out}");
    let data = std::fs::read(&imgs[1]).unwrap();
    let at = (0..data.len())
        .step_by(4096)
        .find(|&o| data[o..].starts_with(&payload.as_bytes()[..200]))
        .unwrap();
    write_blk(&imgs[1], at as u64 / 4096, &[9; 4096]);
    let (good, out) = nxfs(&["scrub", &two]);
    assert!(out.contains("1 bad, 0 healed, 0 unrecoverable"), "{out}");
    assert!(!good && out.contains("mounted read-only"), "{out}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// `repair --salvage` of a pool stops while the good copy of a damaged node is
/// on a missing member, and says so. When the member is back, nothing is lost.
#[test]
fn salvage_of_a_degraded_pool_stops_and_says_why() {
    let dir = tmpdir("salvage-degraded");
    let imgs = ["a.img", "b.img", "c.img"].map(|n| dir.join(n).to_str().unwrap().to_string());
    let all = imgs.join(",");
    ok(&["mkfs", &all, "131072", "--profile", "mirror2"]);
    ok(&["write", &all, "/f", "payload"]);
    ok(&["snapshot", &all, "snap", "--read-only"]);
    // The nodes of the snapshot (subvolume 257): its top node has two copies.
    let copies: Vec<(usize, u64)> = (0..3)
        .flat_map(|m| {
            let data = std::fs::read(&imgs[m]).unwrap();
            let at = |b: &u64| {
                let n = &data[*b as usize * 4096..][..4096];
                n.starts_with(b"NXFN") && le64(n, 32) == 257
            };
            let found: Vec<u64> = (5..data.len() as u64 / 4096).filter(at).collect();
            found.into_iter().map(move |b| (m, b))
        })
        .collect();
    assert_eq!(copies.len(), 2, "{copies:?}");
    write_blk(&imgs[copies[0].0], copies[0].1, &[0; 4096]);
    let away = copies[1].0;
    let rest: Vec<String> = (0..3)
        .filter(|&m| m != away)
        .map(|m| imgs[m].clone())
        .collect();
    let rest = rest.join(",");
    let (good, out) = nxfs(&["repair", &rest, "--salvage"]);
    assert!(!good && out.contains("nothing was written"), "{out}");
    let (good, out) = nxfs(&["--degraded", "repair", &rest, "--salvage"]);
    assert!(!good && out.contains("missing or outdated"), "{out}");
    let out = ok(&["repair", &all, "--salvage"]);
    assert!(!out.contains("LOST"), "{out}");
    ok(&["rebuild", &all]);
    ok(&["fsck", &all]);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A partition taken out of a disk image, or the partition itself, need not be
/// a whole number of blocks. What is left over is not touched.
#[test]
fn a_volume_with_a_part_of_a_block_behind_it_opens() {
    let dir = tmpdir("odd-size");
    let img = dir.join("odd.img").to_str().unwrap().to_string();
    ok(&["mkfs", &img, "4096"]);
    ok(&["write", &img, "/a", "hello"]);
    let mut f = std::fs::OpenOptions::new().append(true).open(&img).unwrap();
    std::io::Write::write_all(&mut f, &[0xab; 1536]).unwrap();
    drop(f);
    ok(&["fsck", &img]);
    ok(&["write", &img, "/b", "again"]);
    ok(&["repair", &img]);
    assert_eq!(ok(&["cat", &img, "/a"]), "hello");
    let bytes = std::fs::read(&img).unwrap();
    assert_eq!(bytes.len(), 4096 * 4096 + 1536);
    assert!(bytes[4096 * 4096..].iter().all(|b| *b == 0xab));
    // A copy that was cut off is still refused.
    std::fs::write(&img, &bytes[..2048 * 4096 + 700]).unwrap();
    let (good, out) = nxfs(&["fsck", &img]);
    assert!(!good, "{out}");
    std::fs::write(&img, [0u8; 1000]).unwrap();
    assert!(!nxfs(&["fsck", &img]).0);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Where `img` has the first block of `payload`.
fn first_block_of(img: &str, payload: &str) -> u64 {
    let data = std::fs::read(img).unwrap();
    let start = &payload.as_bytes()[..200];
    let at = (0..data.len() / 4096).find(|&b| data[b * 4096..].starts_with(start));
    at.expect("the file's first block") as u64
}

/// `replace` and `remove` finish although a block has no good copy left, say
/// which one, and fail.
#[test]
fn a_rebuild_past_a_lost_block_reports_it_and_fails() {
    let dir = tmpdir("rebuild-lost");
    let path = |n: &str| dir.join(n).to_str().unwrap().to_string();
    let (a, b, c, d) = (path("a.img"), path("b.img"), path("c.img"), path("d.img"));
    let spec = [a.as_str(), b.as_str()].join(",");
    let size = "110000";
    ok(&[
        "mkfs",
        &spec,
        size,
        "--profile",
        "mirror2",
        "--group",
        "32768",
    ]);
    let payload = "unmistakable payload ".repeat(1000);
    ok(&["write", &spec, "/lost", &payload]);
    ok(&["write", &spec, "/good", "still here"]);
    let at = first_block_of(&a, &payload);
    let mut blk = read_blk(&a, at);
    blk[100] ^= 1;
    write_blk(&a, at, &blk);
    std::fs::remove_file(&b).unwrap();

    let (good, out) = nxfs(&["replace", &a, "1", &c, size]);
    assert!(!good && out.contains("members Online, Online"), "{out}");
    let said = "1 block(s) have no good copy on any member: ";
    assert!(out.contains(said), "{out}");
    let which = out.split(said).nth(1).unwrap().split('.').next().unwrap();
    let which: u64 = which.parse().unwrap();
    // The new copy is not made to look good, and the rest has two copies.
    let left = |img: &str| {
        assert_eq!(ok(&["cat", img, "/good"]), "still here");
        let (good, out) = nxfs(&["cat", img, "/lost"]);
        assert!(!good, "{out}");
    };
    left(&a);
    left(&c);
    let spec = [a.as_str(), c.as_str()].join(",");
    let (good, out) = nxfs(&["fsck", &spec]);
    assert!(!good && out.contains(&which.to_string()), "{out}");
    let (good, out) = nxfs(&["scrub", &spec]);
    assert!(!good && out.contains("1 unrecoverable"), "{out}");
    // Nothing is stale now, so there is nothing to report again.
    assert!(ok(&["rebuild", &spec]).contains(" 0 blocks written"));

    ok(&["add", &spec, &d, size]);
    let spec = [spec.as_str(), d.as_str()].join(",");
    let (good, out) = nxfs(&["remove", &spec, "0"]);
    assert!(
        !good && out.contains(&format!("member 0 ({a}) removed")),
        "{out}"
    );
    assert!(out.contains(&format!("{said}{which}.")), "{out}");
    left(&c);
    left(&d);
    // Without the file nothing is wrong any more.
    let spec = [c.as_str(), d.as_str()].join(",");
    ok(&["rm", &spec, "/lost"]);
    ok(&["fsck", &spec]);
    ok(&["scrub", &spec]);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A volume in an image file becomes larger: by a number, and as large as its file.
#[test]
fn a_volume_is_made_larger() {
    let dir = tmpdir("grow");
    let img = dir.join("a.img");
    let img = img.to_str().unwrap();
    let blocks = || std::fs::metadata(img).unwrap().len() / 4096;
    ok(&["mkfs", img, "4096"]);
    ok(&["write", img, "/before", "small"]);
    let out = ok(&["grow", img]);
    assert!(out.contains("4096 blocks already"), "{out}");
    for (wrong, why) in [
        ("4000", "cannot be made smaller"),
        ("4100", "4113 or more"),
        ("many", "not a number"),
        ("999999999999999", "cannot get"),
    ] {
        let (good, out) = nxfs(&["grow", img, wrong]);
        assert!(!good && out.contains(why), "{wrong}: {out}");
        assert_eq!(blocks(), 4096, "{wrong}");
    }
    let out = ok(&["grow", img, "50000"]);
    assert!(out.contains("4096 blocks before, 50000 now"), "{out}");
    assert_eq!(blocks(), 50_000);
    ok(&["fsck", img]);
    ok(&["write", img, "/after", "larger"]);
    // The file (or a partition) was made longer by something else.
    let file = std::fs::OpenOptions::new().write(true).open(img).unwrap();
    file.set_len(80_000 * 4096).unwrap();
    drop(file);
    let out = ok(&["grow", img]);
    assert!(out.contains("50000 blocks before, 80000 now"), "{out}");
    ok(&["fsck", img]);
    assert_eq!(ok(&["cat", img, "/before"]), "small");
    assert_eq!(ok(&["cat", img, "/after"]), "larger");
    // Not a pool.
    let (b, c) = (dir.join("b.img"), dir.join("c.img"));
    let pool = format!("{},{}", b.to_str().unwrap(), c.to_str().unwrap());
    ok(&["mkfs", &pool, "65536", "--profile", "mirror2"]);
    for spec in [pool.as_str(), b.to_str().unwrap()] {
        let (good, out) = nxfs(&["grow", spec, "90000"]);
        assert!(!good && out.contains("nxfs add"), "{out}");
    }
    ok(&["fsck", &pool]);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Name and UUID of a volume, and the features that it needs.
#[test]
fn a_volume_says_what_it_is_and_what_it_needs() {
    let dir = tmpdir("identity");
    let img = dir.join("a.img");
    let img = img.to_str().unwrap();
    ok(&["mkfs", img, "4096", "--lz4"]);
    let before = std::fs::read(img).unwrap();
    let out = ok(&["features", img]);
    assert!(out.contains("incompat") && out.contains("lz4"), "{out}");
    assert!(out.contains("can read and write"), "{out}");
    assert_eq!(ok(&["name", img]).trim(), "");
    assert_eq!(std::fs::read(img).unwrap(), before, "these only read");
    ok(&["name", img, "photos 2026"]);
    assert_eq!(ok(&["name", img]).trim(), "photos 2026");
    let (good, _) = nxfs(&["name", img, &"x".repeat(129)]);
    assert!(!good);
    ok(&["name", img, ""]);
    assert_eq!(ok(&["name", img]).trim(), "");
    let (a, b) = (ok(&["new-id", img]), ok(&["new-id", img]));
    assert_eq!(a.trim().len(), 36, "{a}");
    assert_ne!(a, b);
    let out = ok(&["upgrade", img, "--drop-unused"]);
    assert!(out.contains("turned off: lz4"), "{out}");
    let out = ok(&["features", img]);
    assert!(!out.contains("lz4"), "{out}");
    let out = ok(&["upgrade", img, "--drop-unused"]);
    assert!(out.contains("no unused features"), "{out}");
    // The same at once, for a volume that a boot loader must read.
    ok(&["mkfs", img, "4096", "--basic", "--name", "boot", "--force"]);
    assert_eq!(ok(&["name", img]).trim(), "boot");
    let before = std::fs::read(img).unwrap();
    let long = "x".repeat(129);
    for wrong in [&["--name", &long][..], &["--basic", "--profile", "single"]] {
        let args = [&["mkfs", img, "4096"], wrong].concat();
        assert!(!nxfs(&args).0, "{args:?}");
    }
    assert_eq!(std::fs::read(img).unwrap(), before);
    for wrong in [&["features", img, "x"][..], &["upgrade", img, "x"]] {
        assert!(!nxfs(wrong).0, "{wrong:?}");
    }
    ok(&["fsck", img]);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A write that finds no room for all of its data is no success.
#[test]
fn a_short_write_is_an_error() {
    let dir = tmpdir("short-write");
    let img = dir.join("v.img").to_str().unwrap().to_string();
    ok(&["mkfs", &img, "4096"]);
    ok(&["write", &img, "/small", "x"]);
    // Until nothing fits. Then there is room for a part of a larger file, whatever the
    // layout is.
    let mut full = 0;
    while nxfs(&["write", &img, &format!("/f{full}"), &"a".repeat(60_000)]).0 {
        full += 1;
        assert!(full < 400);
    }
    ok(&["rm", &img, "/f0"]);
    let mut short = 0;
    for (path, len) in [("/small", 120_000), ("/new", 120_000), ("/last", 9000)] {
        let (good, out) = nxfs(&["write", &img, path, &"b".repeat(len)]);
        let there = nxfs(&["cat", &img, path]).1.len();
        if good {
            assert_eq!(there, len, "{path}");
        } else if out.contains("bytes were written") {
            assert!(out.contains(&format!("only {there} of {len}")), "{out}");
            short += 1;
        } else {
            assert!(out.contains("no space left"), "{out}");
        }
    }
    assert!(short > 0);
    ok(&["fsck", &img]);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A command for pools does not mount a single volume before it refuses it.
#[test]
fn a_command_for_pools_leaves_a_single_volume_alone() {
    let dir = tmpdir("no-pool");
    let path = |n: &str| dir.join(n).to_str().unwrap().to_string();
    let (img, new) = (path("v.img"), path("new.img"));
    ok(&["mkfs", &img, "4096"]);
    ok(&["snapshot", &img, "s"]);
    // With work that a mount would do: a deletion that is not finished.
    let mut opts = MountOptions::default();
    opts.reclaim_on_request = true;
    let mut v = Volume::mount_with(open_img(&img, true), false, (5, 0), &opts).unwrap();
    let id = v.list_subvols().unwrap().last().unwrap().id;
    v.delete_subvol(id).unwrap();
    drop(v);
    let before = std::fs::read(&img).unwrap();
    for args in [
        &["scrub", &img][..],
        &["rebuild", &img],
        &["add", &img, &new, "4096"],
        &["replace", &img, "0", &new, "4096"],
        &["remove", &img, "0"],
        &["keep", &img, "0"],
    ] {
        let (good, out) = nxfs(args);
        assert!(!good && out.contains("not a pool"), "{args:?}: {out}");
        assert!(std::fs::read(&img).unwrap() == before, "{args:?}");
        assert!(!std::path::Path::new(&new).exists(), "{args:?}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Two names of one file that does not exist yet: nothing is created.
#[test]
fn one_new_file_is_not_taken_for_two() {
    let dir = tmpdir("new-twice");
    let path = |n: &str| dir.join(n).to_str().unwrap().to_string();
    let new = [
        path("n.img"),
        dir.join(".").join("n.img").to_str().unwrap().to_string(),
    ];
    let new = new.join(",");
    let (good, out) = nxfs(&["mkfs", &new, "8192"]);
    assert!(!good && out.contains("given twice"), "{out}");
    assert!(!dir.join("n.img").exists());
    let pool = [path("a.img"), path("b.img"), path("c.img")].join(",");
    ok(&["mkfs", &pool, "8192", "--profile", "mirror2"]);
    let (good, out) = nxfs(&["replace", &pool, "0,1", &new, "8192"]);
    assert!(!good && out.contains("given twice"), "{out}");
    assert!(!dir.join("n.img").exists());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A device that cannot be a member keeps what is on it, also with `--force`.
#[test]
fn a_device_that_cannot_join_is_not_cleared() {
    let dir = tmpdir("no-join");
    let path = |n: &str| dir.join(n).to_str().unwrap().to_string();
    let pool = [path("a.img"), path("b.img")].join(",");
    ok(&["mkfs", &pool, "16384", "--profile", "mirror2"]);
    ok(&["write", &pool, "/f", "kept"]);
    let small = path("small.img");
    let old = vec![0x5a; 4096 * 100];
    std::fs::write(&small, &old).unwrap();
    for args in [
        &["replace", &pool, "0", &small, "--force"][..],
        &["add", &pool, &small, "--force"],
    ] {
        let (good, out) = nxfs(args);
        assert!(!good, "{args:?}: {out}");
        assert!(std::fs::read(&small).unwrap() == old, "{args:?}: {out}");
    }
    assert_eq!(ok(&["cat", &pool, "/f"]), "kept");
    ok(&["fsck", &pool]);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// `upgrade` says what is wrong with its arguments, and never succeeds without looking
/// at the volume.
#[test]
fn upgrade_checks_its_arguments() {
    let dir = tmpdir("upgrade-args");
    let img = dir.join("v.img").to_str().unwrap().to_string();
    let (good, out) = nxfs(&["upgrade", &img]);
    assert!(!good && out.contains("--drop-unused is missing"), "{out}");
    ok(&["mkfs", &img, "4096"]);
    let (good, out) = nxfs(&["upgrade", &img, "--drop-unused", "extra"]);
    assert!(!good && out.contains("argument extra"), "{out}");
    ok(&["upgrade", &img, "--drop-unused"]);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A list for a reader that has gone away ends without a panic.
#[test]
fn a_closed_output_is_no_panic() {
    let dir = tmpdir("closed-output");
    let img = dir.join("v.img").to_str().unwrap().to_string();
    ok(&["mkfs", &img, "4096"]);
    ok(&["write", &img, "/f", "text"]);
    for command in ["subvols", "ls", "statfs"] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let out = Command::new(env!("CARGO_BIN_EXE_nxfs"))
            .args([command, &img])
            .stdout(writer)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{command}: {said}");
        assert!(!said.contains("panicked"), "{command}: {said}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A key file that others can read is used, with a warning.
#[test]
fn a_key_file_for_everybody_is_told() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tmpdir("key-mode");
    let path = |n: &str| dir.join(n).to_str().unwrap().to_string();
    let (img, key) = (path("v.img"), path("k"));
    ok(&["mkfs", &img, "8192"]);
    let mut random = vec![0u8; 64];
    std::io::Read::read_exact(
        &mut std::fs::File::open("/dev/urandom").unwrap(),
        &mut random,
    )
    .unwrap();
    std::fs::write(&key, &random).unwrap();
    for (mode, name) in [(0o600, "one"), (0o644, "two")] {
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(mode)).unwrap();
        let rec = path(name);
        let args = [
            "crypt",
            "create",
            &img,
            name,
            "--key-file",
            &key,
            "--recovery-key-out",
            &rec,
        ];
        let out = ok(&args);
        assert_eq!(out.contains("other users may use"), mode == 0o644, "{out}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[cfg(feature = "fuse")]
#[test]
fn mount_subvol_options_and_error_cases() {
    let dir = tmpdir("mount-subvol");
    let path = |n: &str| dir.join(n).to_str().unwrap().to_string();
    let (img, mnt, key) = (path("v.img"), path("mnt"), path("k"));
    std::fs::create_dir_all(&mnt).unwrap();

    ok(&["mkfs", &img, "8192"]);
    ok(&["write", &img, "/f", "data"]);
    ok(&["snapshot", &img, "s1", "--read-only"]);
    ok(&["snapshot", &img, "w1"]);

    let mut random = vec![0u8; 64];
    std::io::Read::read_exact(
        &mut std::fs::File::open("/dev/urandom").unwrap(),
        &mut random,
    )
    .unwrap();
    std::fs::write(&key, &random).unwrap();
    let rec = path("vault.rec");
    ok(&[
        "crypt",
        "create",
        &img,
        "vault",
        "--key-file",
        &key,
        "--recovery-key-out",
        &rec,
    ]);
    let vault_id = ok(&["subvols", &img])
        .lines()
        .find(|l| l.ends_with(" vault"))
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();

    for (opt, want) in [
        ("subvol=", "subvol="),
        ("subvolid=abc", "subvolid="),
        ("subvol=s1,subvol=w1", "more than once"),
        ("subvol=s1,subvolid=257", "more than once"),
    ] {
        let (good, out) = nxfs(&["mount", &img, &mnt, "-o", opt]);
        assert!(!good && out.contains(want), "{opt}: {out}");
    }

    for opt in ["subvol=nope", "subvolid=999"] {
        let (good, out) = nxfs(&["mount", &img, &mnt, "-o", opt]);
        assert!(!good && out.contains("not found"), "{opt}: {out}");
    }

    for opt in ["subvol=vault".to_string(), format!("subvolid={vault_id}")] {
        let (good, out) = nxfs(&["mount", &img, &mnt, "-o", &opt]);
        assert!(
            !good && out.contains("encrypted and locked") && out.contains("--unlock"),
            "{opt}: {out}"
        );
    }

    let (good, out) = nxfs(&[
        "mount",
        &img,
        &mnt,
        "-o",
        "subvol=s1",
        "--unlock",
        "vault",
        "--key-file",
        &key,
    ]);
    assert!(
        !good && out.contains("select different subvolumes"),
        "{out}"
    );

    ok(&["fsck", &img]);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[cfg(feature = "fuse")]
#[test]
fn mount_compress_refuses_volume_without_lz4_unchanged() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tmpdir("mount-compress");
    let path = |n: &str| dir.join(n).to_str().unwrap().to_string();
    let mnt = dir.join("mnt");
    std::fs::create_dir_all(&mnt).unwrap();
    let mnt_str = mnt.to_str().unwrap();

    // Single-device volume without --lz4 is refused RW and RO without writes.
    let img = path("plain.img");
    ok(&["mkfs", &img, "4096"]);
    let before = std::fs::read(&img).unwrap();
    for opts in ["compress", "ro,compress"] {
        let (good, out) = nxfs(&["mount", &img, mnt_str, "-o", opts]);
        assert!(
            !good && out.contains("lz4") && out.contains("mkfs --lz4"),
            "{opts}: {out}"
        );
        assert_eq!(std::fs::read(&img).unwrap(), before, "{opts}");
    }

    // Pool without --lz4 is refused without modifying any member.
    let (pa, pb) = (path("a.img"), path("b.img"));
    let spec = format!("{pa},{pb}");
    ok(&["mkfs", &spec, "8192", "--profile", "mirror2"]);
    let (ba, bb) = (std::fs::read(&pa).unwrap(), std::fs::read(&pb).unwrap());
    let (good, out) = nxfs(&["mount", &spec, mnt_str, "-o", "compress"]);
    assert!(
        !good && out.contains("lz4") && out.contains("mkfs --lz4"),
        "{out}"
    );
    assert_eq!(std::fs::read(&pa).unwrap(), ba);
    assert_eq!(std::fs::read(&pb).unwrap(), bb);

    // Volume with --lz4 and encrypted subvolume without --lz4 refuses -o compress.
    let limg = path("lz4.img");
    let key = path("k");
    let rec = path("rec");
    let mut random = vec![0u8; 64];
    std::io::Read::read_exact(
        &mut std::fs::File::open("/dev/urandom").unwrap(),
        &mut random,
    )
    .unwrap();
    std::fs::write(&key, &random).unwrap();
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    ok(&["mkfs", &limg, "8192", "--lz4"]);
    ok(&[
        "crypt",
        "create",
        &limg,
        "vault",
        "--key-file",
        &key,
        "--recovery-key-out",
        &rec,
    ]);
    let (good, out) = nxfs(&[
        "mount",
        &limg,
        mnt_str,
        "-o",
        "compress",
        "--unlock",
        "vault",
        "--key-file",
        &key,
    ]);
    assert!(!good && out.contains("crypt create --lz4"), "{out}");

    std::fs::remove_dir_all(&dir).unwrap();
}
