#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade

"""
NXFS additional black-box POSIX semantic tests.

Run against an ALREADY mounted NXFS FUSE mount:
    python3 nxfs_posix_semantics_extra.py /path/to/mount

This script does not inspect NXFS source or internal metadata. It uses only
observable filesystem behaviour through ordinary POSIX calls.

Some semantics depend on the features NXFS advertises. A failure should be
classified against the documented NXFS contract before being called a bug.
The script creates and removes a private test directory under the mount.
"""

import errno
import os
import shutil
import sys
import tempfile
import threading
import traceback
from pathlib import Path

PASS = 0
FAIL = 0
SKIP = 0
ROOT = None
WORK = None


def report(status, name, detail=""):
    global PASS, FAIL, SKIP
    if status == "PASS":
        PASS += 1
    elif status == "FAIL":
        FAIL += 1
    else:
        SKIP += 1
    suffix = f" — {detail}" if detail else ""
    print(f"[{status}] {name}{suffix}", flush=True)


def check(name, fn):
    try:
        fn()
        report("PASS", name)
    except NotImplementedError as e:
        report("SKIP", name, str(e))
    except Exception as e:
        report("FAIL", name, f"{type(e).__name__}: {e}")


def expect_errno(expected, fn):
    try:
        fn()
    except OSError as e:
        if e.errno != expected:
            raise AssertionError(
                f"expected errno {expected} ({os.strerror(expected)}), "
                f"got {e.errno} ({e})"
            )
        return
    raise AssertionError(f"operation unexpectedly succeeded; expected errno {expected}")


def test_open_fd_survives_rename():
    old = WORK / "fd-rename-old"
    new = WORK / "fd-rename-new"
    payload = b"handle-must-still-reference-the-same-object"
    old.write_bytes(payload)
    fd = os.open(old, os.O_RDONLY)
    try:
        os.rename(old, new)
        assert not old.exists()
        assert new.read_bytes() == payload
        assert os.read(fd, len(payload)) == payload
    finally:
        os.close(fd)


def test_open_fd_survives_unlink():
    path = WORK / "open-unlink"
    payload = b"unlinked-but-open"
    path.write_bytes(payload)
    fd = os.open(path, os.O_RDONLY)
    try:
        os.unlink(path)
        assert not path.exists()
        assert os.read(fd, len(payload)) == payload
    finally:
        os.close(fd)


def test_unlink_last_name_does_not_resurrect():
    path = WORK / "unlink-last-name"
    path.write_bytes(b"temporary")
    fd = os.open(path, os.O_RDONLY)
    os.unlink(path)
    os.close(fd)
    assert not path.exists()


def test_independent_open_file_offsets():
    path = WORK / "independent-offsets"
    path.write_bytes(b"0123456789")
    a = os.open(path, os.O_RDONLY)
    b = os.open(path, os.O_RDONLY)
    try:
        assert os.read(a, 2) == b"01"
        assert os.read(a, 2) == b"23"
        assert os.read(b, 3) == b"012"
        assert os.read(a, 2) == b"45"
        assert os.read(b, 2) == b"34"
    finally:
        os.close(a)
        os.close(b)


def test_pread_pwrite_do_not_change_offset():
    path = WORK / "pread-pwrite"
    path.write_bytes(b"abcdefgh")
    fd = os.open(path, os.O_RDWR)
    try:
        assert os.read(fd, 2) == b"ab"
        assert os.pread(fd, 2, 5) == b"fg"
        assert os.lseek(fd, 0, os.SEEK_CUR) == 2
        assert os.pwrite(fd, b"XY", 5) == 2
        assert os.lseek(fd, 0, os.SEEK_CUR) == 2
        assert os.read(fd, 2) == b"cd"
        assert path.read_bytes() == b"abcdeXYh"
    finally:
        os.close(fd)


def test_exclusive_create_never_overwrites():
    path = WORK / "exclusive-create"
    path.write_bytes(b"original")
    expect_errno(
        errno.EEXIST,
        lambda: os.open(path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600),
    )
    assert path.read_bytes() == b"original"


def test_hardlink_identity_and_link_count():
    src = WORK / "hardlink-source"
    dst = WORK / "hardlink-alias"
    src.write_bytes(b"shared-object")
    os.link(src, dst)
    a = os.stat(src)
    b = os.stat(dst)
    assert a.st_ino == b.st_ino, f"inode differs: {a.st_ino} vs {b.st_ino}"
    assert a.st_dev == b.st_dev
    assert a.st_nlink >= 2, f"link count unexpectedly {a.st_nlink}"
    dst.write_bytes(b"changed-through-alias")
    assert src.read_bytes() == b"changed-through-alias"


def test_hardlink_survives_unlink_of_original():
    src = WORK / "hardlink-original"
    alias = WORK / "hardlink-survivor"
    src.write_bytes(b"still-here")
    os.link(src, alias)
    os.unlink(src)
    assert not src.exists()
    assert alias.read_bytes() == b"still-here"


def test_symlink_lstat_readlink_and_follow():
    target = WORK / "symlink-target"
    link = WORK / "symlink-link"
    target.write_bytes(b"target-data")
    os.symlink(target.name, link)
    assert os.path.islink(link)
    assert os.readlink(link) == target.name
    assert os.stat(link).st_size == len(b"target-data")
    assert os.lstat(link).st_size == len(target.name)
    assert link.read_bytes() == b"target-data"


def test_dangling_symlink_is_distinguishable():
    link = WORK / "dangling-link"
    os.symlink("target-that-does-not-exist", link)
    assert os.path.lexists(link)
    assert os.path.islink(link)
    expect_errno(errno.ENOENT, lambda: os.stat(link))
    assert os.readlink(link) == "target-that-does-not-exist"


def test_rename_symlink_moves_link_not_target():
    target = WORK / "rename-link-target"
    link = WORK / "rename-link-old"
    moved = WORK / "rename-link-new"
    target.write_bytes(b"do-not-move-me")
    os.symlink(target.name, link)
    os.rename(link, moved)
    assert target.exists()
    assert not link.exists()
    assert os.path.islink(moved)
    assert os.readlink(moved) == target.name
    assert moved.read_bytes() == b"do-not-move-me"


def test_directory_rename_preserves_descendant_open_handle():
    olddir = WORK / "tree-before"
    newdir = WORK / "tree-after"
    olddir.mkdir()
    child = olddir / "child.bin"
    child.write_bytes(b"directory-move")
    fd = os.open(child, os.O_RDONLY)
    try:
        os.rename(olddir, newdir)
        assert (newdir / "child.bin").read_bytes() == b"directory-move"
        assert os.read(fd, len(b"directory-move")) == b"directory-move"
    finally:
        os.close(fd)


def test_directory_cannot_move_inside_itself():
    parent = WORK / "cycle-parent"
    child = parent / "child"
    parent.mkdir()
    child.mkdir()
    expect_errno(errno.EINVAL, lambda: os.rename(parent, child / "moved-parent"))
    assert parent.is_dir()
    assert child.is_dir()


def test_rmdir_nonempty_directory_fails():
    directory = WORK / "nonempty-dir"
    directory.mkdir()
    (directory / "inside").write_bytes(b"x")
    expect_errno(errno.ENOTEMPTY, lambda: os.rmdir(directory))
    assert (directory / "inside").read_bytes() == b"x"


def test_rename_replacement_is_complete():
    source = WORK / "replace-source"
    destination = WORK / "replace-destination"
    source.write_bytes(b"NEW-CONTENT-" * 1024)
    destination.write_bytes(b"OLD-CONTENT-" * 1024)
    os.replace(source, destination)
    assert not source.exists()
    assert destination.read_bytes() == b"NEW-CONTENT-" * 1024


def test_rename_does_not_follow_destination_symlink():
    real = WORK / "rename-dest-real"
    src = WORK / "rename-dest-src"
    link = WORK / "rename-dest-link"
    real.write_bytes(b"real-target")
    src.write_bytes(b"replacement")
    os.symlink(real.name, link)
    os.rename(src, link)
    assert link.read_bytes() == b"replacement"
    assert real.read_bytes() == b"real-target"
    assert not os.path.islink(link)


def test_append_concurrent_records_do_not_overlap():
    path = WORK / "append-concurrency"
    workers = 6
    records_per_worker = 120
    record_size = 64
    errors = []
    start = threading.Barrier(workers)

    def writer(worker_id):
        try:
            fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
            try:
                start.wait()
                for seq in range(records_per_worker):
                    record = (
                        f"{worker_id:02d}:{seq:04d}:".encode()
                        + bytes([65 + worker_id]) * (record_size - 8)
                    )
                    n = os.write(fd, record)
                    if n != record_size:
                        raise AssertionError(f"short append: {n}/{record_size}")
            finally:
                os.close(fd)
        except Exception as e:
            errors.append(e)

    threads = [threading.Thread(target=writer, args=(i,)) for i in range(workers)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    if errors:
        raise errors[0]

    data = path.read_bytes()
    expected_count = workers * records_per_worker
    assert len(data) == expected_count * record_size, (
        f"wrong final size: {len(data)}; expected {expected_count * record_size}"
    )
    chunks = [data[i:i + record_size] for i in range(0, len(data), record_size)]
    assert len(chunks) == expected_count
    assert all(len(chunk) == record_size for chunk in chunks)
    observed = set(chunks)
    expected = set()
    for worker_id in range(workers):
        for seq in range(records_per_worker):
            expected.add(
                f"{worker_id:02d}:{seq:04d}:".encode()
                + bytes([65 + worker_id]) * (record_size - 8)
            )
    assert observed == expected, "append records were lost, duplicated, or interleaved"


def test_fdatasync_and_fsync_return_success():
    path = WORK / "sync-calls"
    fd = os.open(path, os.O_RDWR | os.O_CREAT | os.O_TRUNC, 0o600)
    try:
        payload = os.urandom(128 * 1024)
        assert os.write(fd, payload) == len(payload)
        os.fdatasync(fd)
        os.fsync(fd)
        os.lseek(fd, 0, os.SEEK_SET)
        assert os.read(fd, len(payload)) == payload
    finally:
        os.close(fd)


def test_directory_fsync_after_create_rename_unlink():
    directory = WORK / "directory-sync"
    directory.mkdir()
    fd = os.open(directory, os.O_RDONLY)
    try:
        a = directory / "a"
        b = directory / "b"
        a.write_bytes(b"directory-entry")
        os.fsync(fd)
        os.rename(a, b)
        os.fsync(fd)
        os.unlink(b)
        os.fsync(fd)
        assert list(directory.iterdir()) == []
    finally:
        os.close(fd)


def test_unicode_and_non_ascii_names_round_trip():
    names = ["café.txt", "東京.txt", "नमस्ते.txt", "emoji-🚀.txt"]
    for index, name in enumerate(names):
        path = WORK / name
        payload = f"payload-{index}".encode()
        path.write_bytes(payload)
        assert path.read_bytes() == payload
        renamed = WORK / (name + ".renamed")
        os.rename(path, renamed)
        assert renamed.read_bytes() == payload
        os.unlink(renamed)


def test_case_distinct_names_follow_filesystem_contract():
    lower = WORK / "caseprobe"
    upper = WORK / "CASEPROBE"
    lower.write_bytes(b"lower")
    try:
        upper.write_bytes(b"upper")
    except OSError as e:
        raise NotImplementedError(
            f"filesystem may be case-insensitive; observed {e}"
        )
    if lower.read_bytes() != b"lower" or upper.read_bytes() != b"upper":
        raise AssertionError("case-distinct names alias unexpectedly")


def test_chmod_mode_round_trip():
    path = WORK / "chmod-mode"
    path.write_bytes(b"mode")
    os.chmod(path, 0o640)
    mode = os.stat(path).st_mode & 0o777
    if mode != 0o640:
        raise AssertionError(f"expected mode 0640, got {mode:04o}")


def test_read_only_file_descriptor_rejects_write():
    path = WORK / "readonly-fd"
    path.write_bytes(b"unchanged")
    fd = os.open(path, os.O_RDONLY)
    try:
        try:
            os.write(fd, b"X")
        except OSError as e:
            if e.errno not in (errno.EBADF, errno.EACCES, errno.EROFS):
                raise
        else:
            raise AssertionError("write through O_RDONLY descriptor succeeded")
    finally:
        os.close(fd)
    assert path.read_bytes() == b"unchanged"


def test_directory_listing_has_no_duplicate_names():
    directory = WORK / "listing-duplicates"
    directory.mkdir()
    expected = {f"entry-{i:04d}" for i in range(300)}
    for name in expected:
        (directory / name).touch()
    observed_list = os.listdir(directory)
    observed = set(observed_list)
    assert len(observed_list) == len(observed), "readdir returned duplicate names"
    assert observed == expected, (
        f"missing={len(expected - observed)}, unexpected={len(observed - expected)}"
    )


def main():
    global ROOT, WORK
    if len(sys.argv) != 2:
        print(f"Usage: {sys.argv[0]} /path/to/already-mounted/nxfs", file=sys.stderr)
        return 2

    ROOT = Path(sys.argv[1]).resolve()
    if not ROOT.is_dir():
        print(f"Not a directory: {ROOT}", file=sys.stderr)
        return 2

    WORK = Path(tempfile.mkdtemp(prefix=".nxfs-posix-extra-", dir=ROOT))
    print(f"NXFS POSIX semantic tests")
    print(f"Mount: {ROOT}")
    print(f"Scratch directory: {WORK}")
    print("Tests use only externally observable POSIX operations.\n")

    tests = [
        ("open descriptor survives rename", test_open_fd_survives_rename),
        ("open descriptor survives unlink", test_open_fd_survives_unlink),
        ("unlink final name does not resurrect", test_unlink_last_name_does_not_resurrect),
        ("independent open-file offsets", test_independent_open_file_offsets),
        ("pread/pwrite preserve descriptor offset", test_pread_pwrite_do_not_change_offset),
        ("O_CREAT|O_EXCL never overwrites", test_exclusive_create_never_overwrites),
        ("hard-link identity and link count", test_hardlink_identity_and_link_count),
        ("hard link survives original unlink", test_hardlink_survives_unlink_of_original),
        ("symlink lstat/readlink/follow semantics", test_symlink_lstat_readlink_and_follow),
        ("dangling symlink semantics", test_dangling_symlink_is_distinguishable),
        ("rename moves symlink, not target", test_rename_symlink_moves_link_not_target),
        ("directory rename preserves descendant handle", test_directory_rename_preserves_descendant_open_handle),
        ("directory cannot move inside itself", test_directory_cannot_move_inside_itself),
        ("rmdir rejects nonempty directory", test_rmdir_nonempty_directory_fails),
        ("rename replacement has complete contents", test_rename_replacement_is_complete),
        ("rename over symlink does not follow destination", test_rename_does_not_follow_destination_symlink),
        ("concurrent O_APPEND records do not overlap", test_append_concurrent_records_do_not_overlap),
        ("fdatasync and fsync calls", test_fdatasync_and_fsync_return_success),
        ("directory fsync after namespace changes", test_directory_fsync_after_create_rename_unlink),
        ("Unicode filename round-trip", test_unicode_and_non_ascii_names_round_trip),
        ("case-distinct filenames", test_case_distinct_names_follow_filesystem_contract),
        ("chmod mode round-trip", test_chmod_mode_round_trip),
        ("read-only descriptor rejects write", test_read_only_file_descriptor_rejects_write),
        ("directory listing has no duplicates", test_directory_listing_has_no_duplicate_names),
    ]

    try:
        for name, fn in tests:
            check(name, fn)
    finally:
        try:
            shutil.rmtree(WORK)
        except Exception as e:
            report("FAIL", "scratch cleanup", str(e))

    print("\n" + "=" * 68)
    print(f"RESULT: {PASS} passed | {FAIL} failed | {SKIP} skipped")
    print("=" * 68)
    return 1 if FAIL else 0


if __name__ == "__main__":
    sys.exit(main())
