#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# Kernel FUSE mount checks for nxfs: multi-block writes,
# setattr (size, mode, mtime and atime), timestamps, symlinks, a FIFO,
# xattrs and their errno matrix, fallocate and SEEK_DATA/SEEK_HOLE,
# hard links, rename/unlink of open files, directory churn and an
# open/rename/unlink race through the frontend's serialisation (G7a), then an
# unmount, a read-only fsck and a read-only remount.
#
#   scripts/fuse-mount-checks.sh <nxfs binary built with --features fuse> <image> <mountpoint>
#
# The image must be a fresh `nxfs mkfs <image> 16384` (64 MiB); everything
# happens on that image only, and the mount is always unmounted on exit.
# Needs /dev/fuse, fusermount3 and python3.
set -euo pipefail
B=${1:?nxfs binary}
IMG=${2:?image}
M=${3:?mountpoint}
F=$(dirname "$IMG")

# Mkfs creates an empty root: seed the file the smoke steps read.
"$B" write "$IMG" /hello.txt "Hello, Nex OS (nxfs)!
"

timeout 600 "$B" mount "$IMG" "$M" > "$F/mount.log" 2>&1 &
pid=$!
cleanup() {
    if mountpoint -q "$M"; then fusermount3 -u "$M" 2>/dev/null || true; fi
    wait "$pid" 2>/dev/null || true
}
trap cleanup EXIT
for _ in $(seq 1 800); do mountpoint -q "$M" && break; sleep 0.1; done
mountpoint -q "$M"
echo "mounted: $(mount | grep " $M ")"

# --- the first steps ---
grep -Fx "Hello, Nex OS (nxfs)!" "$M/hello.txt"
printf 'written through FUSE\n' > "$M/native.txt"
grep -Fx "written through FUSE" "$M/native.txt"
mkdir "$M/native-dir"
printf 'nested file\n' > "$M/native-dir/nested.txt"
grep -Fx "nested file" "$M/native-dir/nested.txt"
echo "PASS original smoke steps"

# --- M17/M18 FUSE changes ---
python3 -I - "$M" <<'PY'
import errno, os, stat, sys, time
m = sys.argv[1]
def check(cond, what):
    if not cond:
        raise SystemExit(f"FAIL {what}")
    print(f"PASS {what}")

# multi-block writes (range CoW) and reads
p = os.path.join(m, "big.bin")
data = os.urandom(1 << 20)
with open(p, "wb") as f:
    for i in range(0, len(data), 128 * 1024):
        f.write(data[i:i + 128 * 1024])
    f.flush(); os.fsync(f.fileno())
with open(p, "r+b") as f:
    f.seek(100 * 4096 + 17); patch = os.urandom(64 * 4096); f.write(patch)
    f.flush(); os.fsync(f.fileno())
want = bytearray(data); want[100*4096+17:100*4096+17+len(patch)] = patch
check(open(p, "rb").read() == bytes(want), "1 MiB write in 128 KiB chunks + 256 KiB overwrite, fsync")

# setattr: truncate + chmod + utime
os.truncate(p, 12345)
os.chmod(p, 0o640)
os.utime(p, (1_600_000_000, 1_700_000_000))
st = os.stat(p)
check(st.st_size == 12345 and stat.S_IMODE(st.st_mode) == 0o640, "truncate + chmod")
check(int(st.st_mtime) == 1_700_000_000, "utime sets mtime")
os.utime(p, (1_600_000_000, 1_700_000_000))
check(int(os.stat(p).st_atime) == 1_600_000_000, "utime sets atime")
check(open(p, "rb").read() == bytes(want[:12345]), "truncated contents")

# timestamps are not the epoch
q = os.path.join(m, "new.txt"); open(q, "w").write("x")
st = os.stat(q)
now = time.time()
check(abs(st.st_mtime - now) < 3600, "mtime of a new file is current")
check(st.st_ctime > 0 and st.st_atime > 0, "ctime/atime are not the epoch")

# symlink with owner and mtime
os.symlink("hello.txt", os.path.join(m, "link"))
lst = os.lstat(os.path.join(m, "link"))
check(os.readlink(os.path.join(m, "link")) == "hello.txt", "symlink target")
check(stat.S_ISLNK(lst.st_mode) and abs(lst.st_mtime - now) < 3600, "symlink mtime current")
check(open(os.path.join(m, "link")).read() == "Hello, Nex OS (nxfs)!\n", "read through symlink")

# xattrs
os.setxattr(q, "user.k", b"v1")
check(os.getxattr(q, "user.k") == b"v1", "setxattr/getxattr")
check("user.k" in os.listxattr(q), "listxattr")
try:
    os.setxattr(q, "user.k", b"v2", os.XATTR_CREATE); check(False, "XATTR_CREATE on existing")
except OSError as e:
    check(e.errno == errno.EEXIST, "XATTR_CREATE on existing -> EEXIST")
try:
    os.setxattr(q, "user.none", b"v", os.XATTR_REPLACE); check(False, "XATTR_REPLACE on missing")
except OSError as e:
    check(e.errno == errno.ENODATA, "XATTR_REPLACE on missing -> ENODATA")
try:
    os.getxattr(q, "user.none"); check(False, "getxattr missing")
except OSError as e:
    check(e.errno == errno.ENODATA, "getxattr missing -> ENODATA")
os.removexattr(q, "user.k")
check("user.k" not in os.listxattr(q), "removexattr")

# FIFO, hard links, fallocate, SEEK_DATA / SEEK_HOLE
fifo = os.path.join(m, "fifo"); os.mkfifo(fifo, 0o600)
check(stat.S_ISFIFO(os.stat(fifo).st_mode), "mkfifo")
h1 = os.path.join(m, "h1"); h2 = os.path.join(m, "h2")
open(h1, "wb").write(b"hard")
os.link(h1, h2)
check(os.stat(h1).st_nlink == 2 and open(h2, "rb").read() == b"hard", "hard link")
os.unlink(h1)
check(os.stat(h2).st_nlink == 1, "nlink after unlink")
fa = os.path.join(m, "falloc")
fd = os.open(fa, os.O_CREAT | os.O_RDWR, 0o644)
os.posix_fallocate(fd, 0, 1 << 20)
check(os.fstat(fd).st_size == 1 << 20, "posix_fallocate extends the size")
check(os.pread(fd, 4096, 4096) == bytes(4096), "preallocated space reads zeros")
os.pwrite(fd, b"z" * 4096, 512 * 1024)
os.ftruncate(fd, 0); os.pwrite(fd, b"a" * 4096, 0); os.pwrite(fd, b"b" * 4096, 64 * 4096)
check(os.lseek(fd, 0, os.SEEK_DATA) == 0, "SEEK_DATA at data")
check(os.lseek(fd, 0, os.SEEK_HOLE) == 4096, "SEEK_HOLE after the first block")
check(os.lseek(fd, 8192, os.SEEK_DATA) == 64 * 4096, "SEEK_DATA skips the hole")
os.close(fd)

# rename over an open file keeps it readable until close
a = os.path.join(m, "a"); b = os.path.join(m, "b")
open(a, "wb").write(b"A" * 20000)
bdata = os.urandom(50000); open(b, "wb").write(bdata)
fd = os.open(b, os.O_RDONLY)
os.rename(a, b)
for i in range(5):
    open(os.path.join(m, f"filler{i}"), "wb").write(os.urandom(30000))
got = os.pread(fd, 50000, 0)
os.close(fd)
check(got == bdata, "rename over open file: descriptor still reads the old bytes")
check(open(b, "rb").read() == b"A" * 20000, "rename result")

# unlink of an open file
fd = os.open(q, os.O_RDONLY); os.unlink(q)
check(os.pread(fd, 10, 0) == b"x", "unlinked open file still readable"); os.close(fd)

# many entries and lookups
d = os.path.join(m, "many"); os.mkdir(d)
for i in range(300):
    open(os.path.join(d, f"f{i:04}"), "w").write(str(i))
for i in range(0, 300, 2):
    os.unlink(os.path.join(d, f"f{i:04}"))
names = sorted(os.listdir(d))
check(names == [f"f{i:04}" for i in range(1, 300, 2)], "300 creates, 150 unlinks, listing")

# chattr +c and lsattr: one attribute, for regular files
import fcntl, struct
GETFLAGS, SETFLAGS, COMPR, NODUMP = 0x80086601, 0x40086602, 0x4, 0x40
def flags_of(fd):
    return struct.unpack("I", fcntl.ioctl(fd, GETFLAGS, bytes(4)))[0]
def set_flags(fd, flags):
    try:
        fcntl.ioctl(fd, SETFLAGS, struct.pack("I", flags))
        return 0
    except OSError as err:
        return err.errno
c = os.path.join(m, "chattr")
fd = os.open(c, os.O_CREAT | os.O_RDWR)
check(flags_of(fd) == 0 and set_flags(fd, COMPR) == 0 and flags_of(fd) == COMPR, "chattr +c")
check(set_flags(fd, NODUMP) == errno.EOPNOTSUPP and flags_of(fd) == COMPR, "chattr +d is refused")
free = os.statvfs(m).f_bfree
os.write(fd, b"compressible" * 200000); os.fsync(fd)
check(free - os.statvfs(m).f_bfree < 200, "the data of a file with +c is compressed")
check(set_flags(fd, 0) == 0 and flags_of(fd) == 0, "chattr -c")
check(open(c, "rb").read() == b"compressible" * 200000, "data after chattr -c"); os.close(fd)
d = os.open(m, os.O_RDONLY | os.O_DIRECTORY)
check(flags_of(d) == 0 and set_flags(d, COMPR) == errno.EOPNOTSUPP, "a directory has no such attribute")
os.close(d)
# open vs rename/unlink race: readers open and read a name
# while a writer keeps replacing and unlinking it; every successful open
# must read one complete version, never garbage, and nothing may leak.
import threading
r = os.path.join(m, "race")
versions = {bytes([v]) * 8192 for v in range(1, 40)}
stop = threading.Event(); bad = []
def reader():
    while not stop.is_set():
        try:
            fd = os.open(r, os.O_RDONLY)
        except FileNotFoundError:
            continue
        try:
            d = os.pread(fd, 8192, 0)
            if d and d not in versions:
                bad.append(d[:8])
        finally:
            os.close(fd)
ts = [threading.Thread(target=reader) for _ in range(4)]
for t in ts: t.start()
for v in range(1, 40):
    tmp = os.path.join(m, f"race.tmp{v}")
    open(tmp, "wb").write(bytes([v]) * 8192)
    os.rename(tmp, r)
    if v % 5 == 0:
        os.unlink(r)
stop.set()
for t in ts: t.join()
check(not bad, f"open/rename/unlink race: {len(bad)} torn reads")

# readdir d_type: scandir types without stat, then
# recursive tools that trust d_type.
import shutil, subprocess
t = os.path.join(m, "types"); os.mkdir(t)
os.mkdir(os.path.join(t, "dir")); open(os.path.join(t, "file"), "w").write("f")
os.symlink("file", os.path.join(t, "sym")); os.mkfifo(os.path.join(t, "fifo"))
ents = {e.name: e for e in os.scandir(t)}
check(ents["dir"].is_dir(follow_symlinks=False), "d_type: directory")
check(ents["file"].is_file(follow_symlinks=False), "d_type: regular file")
check(ents["sym"].is_symlink(), "d_type: symlink")
check(not ents["fifo"].is_file(follow_symlinks=False)
      and not ents["fifo"].is_dir(follow_symlinks=False), "d_type: fifo is neither file nor dir")
tree = os.path.join(m, "tree")
for p in ["a/b/c", "a/d", "e/f/g/h"]:
    os.makedirs(os.path.join(tree, p))
    open(os.path.join(tree, p, "x"), "w").write("x")
found = subprocess.run(["find", tree, "-type", "d"], capture_output=True, text=True)
check(found.returncode == 0 and len(found.stdout.split()) == 9, "find -type d sees every directory")
rr = subprocess.run(["rm", "-rf", tree], capture_output=True, text=True)
check(rr.returncode == 0 and not os.path.exists(tree), f"rm -rf of a nested tree {rr.stderr.strip()}")

# An open directory survives rmdir; a no-op utimensat
# leaves ctime alone; nex.* attributes cannot be written; ftruncate works.
od = os.path.join(m, "opendir"); os.mkdir(od)
dfd = os.open(od, os.O_RDONLY | os.O_DIRECTORY)
os.rmdir(od)
try:
    os.fstat(dfd); ok_open = True
except OSError:
    ok_open = False
os.close(dfd)
check(ok_open, "fstat of a directory removed while open")
u = os.path.join(m, "utime"); open(u, "w").write("u")
c0 = os.stat(u).st_ctime_ns
time.sleep(1.1)
import ctypes
UTIME_OMIT = (1 << 30) - 2
class TS(ctypes.Structure): _fields_ = [("s", ctypes.c_long), ("ns", ctypes.c_long)]
libc = ctypes.CDLL(None, use_errno=True)
rc = libc.utimensat(-100, u.encode(), (TS * 2)(TS(0, UTIME_OMIT), TS(0, UTIME_OMIT)), 0)
check(rc == 0 and os.stat(u).st_ctime_ns == c0, "utimensat(UTIME_OMIT, UTIME_OMIT) leaves ctime")
try:
    os.setxattr(u, "nex.sys.test", b"1"); nex = "allowed"
except OSError as e:
    nex = errno.errorcode.get(e.errno, str(e.errno))
check(nex == "EPERM", f"setxattr nex.* refused with EPERM ({nex})")
fd = os.open(u, os.O_RDWR); os.ftruncate(fd, 3); os.ftruncate(fd, 0); os.close(fd)
check(os.stat(u).st_size == 0, "ftruncate shrink to 3 then 0")

# Unaligned punch and zero range over preallocated space,
# through the kernel (the unmount fsck below must stay clean).
import fcntl
FALLOC_FL_KEEP_SIZE, FALLOC_FL_PUNCH_HOLE, FALLOC_FL_ZERO_RANGE = 0x01, 0x02, 0x10
pa = os.path.join(m, "prealloc")
fd = os.open(pa, os.O_CREAT | os.O_RDWR, 0o644)
os.posix_fallocate(fd, 0, 64 * 4096)
fl = libc.fallocate
fl.argtypes = [ctypes.c_int, ctypes.c_int, ctypes.c_long, ctypes.c_long]
r1 = fl(fd, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, 3 * 4096, 4 * 4096 + 512)
r2 = fl(fd, FALLOC_FL_ZERO_RANGE | FALLOC_FL_KEEP_SIZE, 12 * 4096 + 512, 5 * 4096)
os.pwrite(fd, b"p" * 4096, 20 * 4096)
r3 = fl(fd, FALLOC_FL_ZERO_RANGE | FALLOC_FL_KEEP_SIZE, 0, 3 * 4096)
data = os.pread(fd, 64 * 4096, 0)
os.close(fd)
want = bytearray(64 * 4096); want[20 * 4096:21 * 4096] = b"p" * 4096
check(r1 == 0 and r2 == 0 and r3 == 0 and data == bytes(want),
      "unaligned punch / zero range over preallocation")

# The frontend's clock advances (timestamps are not
# frozen at mount time).
t1 = os.path.join(m, "t1"); open(t1, "w").write("1")
time.sleep(1.1)
t2 = os.path.join(m, "t2"); open(t2, "w").write("2")
check(os.stat(t2).st_mtime_ns > os.stat(t1).st_mtime_ns, "mtime advances between requests")
os.sync()
print("PASS all FUSE checks")
PY

# Tests that know nothing but the mount.
for t in posix process; do
    python3 "$(dirname "$0")/nxfs_${t}_semantics_extra.py" "$M"
done

sync
fusermount3 -u "$M"
wait "$pid" || true
trap - EXIT
echo "unmounted: $(mountpoint -q "$M" && echo STILL-MOUNTED || echo ok)"
"$B" fsck "$IMG"

# Read-only remount: contents visible, writes refused with EROFS.
timeout 120 "$B" mount "$IMG" "$M" --read-only > "$F/mount-ro.log" 2>&1 &
pid=$!
trap cleanup EXIT
for _ in $(seq 1 800); do mountpoint -q "$M" && break; sleep 0.1; done
python3 -I - "$M" <<'PY'
import errno, os, sys
m = sys.argv[1]
assert open(os.path.join(m, "b"), "rb").read() == b"A" * 20000, "contents after remount"
try:
    open(os.path.join(m, "new"), "w")
    raise SystemExit("FAIL write on a read-only mount")
except OSError as e:
    assert e.errno == errno.EROFS, e
print("PASS read-only remount")
PY
fusermount3 -u "$M"
wait "$pid" || true
trap - EXIT

# A volume the engine mounts read-only (here: its default
# subvolume is a read-only snapshot) is mounted read-only for the kernel,
# without --read-only on the command line.
"$B" snapshot "$IMG" frozen --read-only
sv=$("$B" subvols "$IMG" | awk '/read-only/ {print $1; exit}')
"$B" set-default "$IMG" "$sv"
timeout 120 "$B" mount "$IMG" "$M" > "$F/mount-rosv.log" 2>&1 &
pid=$!
trap cleanup EXIT
for _ in $(seq 1 800); do mountpoint -q "$M" && break; sleep 0.1; done
opts=$(awk -v m="$M" '$2 == m {print $4}' /proc/mounts)
case ",$opts," in
*,ro,*) echo "PASS read-only default subvolume mounts ro ($opts)" ;;
*) echo "FAIL read-only default subvolume mounted as $opts"; exit 1 ;;
esac
python3 -I - "$M" <<'PY'
import errno, os, sys
m = sys.argv[1]
assert open(os.path.join(m, "b"), "rb").read() == b"A" * 20000, "snapshot contents"
try:
    open(os.path.join(m, "new"), "w")
    raise SystemExit("FAIL write on a read-only subvolume mount")
except OSError as e:
    assert e.errno == errno.EROFS, e
print("PASS read-only subvolume refuses writes with EROFS")
PY
fusermount3 -u "$M"
wait "$pid" || true
trap - EXIT
"$B" set-default "$IMG" 256

# Mount the read-only snapshot directly by name (-o subvol=frozen) without
# changing the default subvolume: verify ro option, inode numbers, and EROFS
# across modifying syscalls.
timeout 120 "$B" mount "$IMG" "$M" -o subvol=frozen > "$F/mount-subvol-ro.log" 2>&1 &
pid=$!
trap cleanup EXIT
for _ in $(seq 1 800); do mountpoint -q "$M" && break; sleep 0.1; done
opts=$(awk -v m="$M" '$2 == m {print $4}' /proc/mounts)
case ",$opts," in
*,ro,*) echo "PASS -o subvol=frozen mounts ro ($opts)" ;;
*) echo "FAIL -o subvol=frozen mounted as $opts"; exit 1 ;;
esac
python3 -I - "$M" <<'PY'
import errno, os, sys
m = sys.argv[1]
assert os.stat(m).st_ino == 1, "snapshot root inode"
p = os.path.join(m, "b")
assert open(p, "rb").read() == b"A" * 20000, "snapshot contents"
def must_erofs(name, fn):
    try:
        fn()
        raise SystemExit(f"FAIL {name} succeeded on read-only snapshot")
    except OSError as e:
        assert e.errno == errno.EROFS, f"{name}: expected EROFS, got {e}"
must_erofs("open write", lambda: open(p, "r+b"))
must_erofs("open creat", lambda: open(os.path.join(m, "new"), "w"))
must_erofs("open trunc", lambda: open(p, "wb"))
must_erofs("mkdir", lambda: os.mkdir(os.path.join(m, "d_ro")))
must_erofs("unlink", lambda: os.unlink(p))
must_erofs("rename", lambda: os.rename(p, os.path.join(m, "b2")))
must_erofs("link", lambda: os.link(p, os.path.join(m, "b_link")))
must_erofs("symlink", lambda: os.symlink("b", os.path.join(m, "b_sym")))
must_erofs("chmod", lambda: os.chmod(p, 0o600))
must_erofs("truncate", lambda: os.truncate(p, 0))
must_erofs("setxattr", lambda: os.setxattr(p, "user.ro", b"1"))
must_erofs("removexattr", lambda: os.removexattr(p, "user.ro"))
print("PASS -o subvol=frozen EROFS matrix and inode check")
PY
fusermount3 -u "$M"
wait "$pid" || true
trap - EXIT

# Mount the same read-only snapshot by numeric id (-o subvolid=...).
timeout 120 "$B" mount "$IMG" "$M" -o "subvolid=$sv" > "$F/mount-subvolid-ro.log" 2>&1 &
pid=$!
trap cleanup EXIT
for _ in $(seq 1 800); do mountpoint -q "$M" && break; sleep 0.1; done
opts=$(awk -v m="$M" '$2 == m {print $4}' /proc/mounts)
case ",$opts," in
*,ro,*) echo "PASS -o subvolid=$sv mounts ro ($opts)" ;;
*) echo "FAIL -o subvolid=$sv mounted as $opts"; exit 1 ;;
esac
python3 -I - "$M" <<'PY'
import os, sys
m = sys.argv[1]
assert open(os.path.join(m, "b"), "rb").read() == b"A" * 20000
print("PASS -o subvolid read contents")
PY
fusermount3 -u "$M"
wait "$pid" || true
trap - EXIT

# Mount a writable clone by name while default remains 256; verify control
# commands operate on the mounted clone and refuse deleting it.
"$B" snapshot "$IMG" work
work_id=$("$B" subvols "$IMG" | awk '$NF == "work" {print $1; exit}')
timeout 120 "$B" mount "$IMG" "$M" -o subvol=work > "$F/mount-subvol-work.log" 2>&1 &
pid=$!
trap cleanup EXIT
for _ in $(seq 1 800); do mountpoint -q "$M" && break; sleep 0.1; done
echo "work-only" > "$M/only-in-work"
"$B" snapshot --mount "$M" from-work --read-only
if "$B" delete-subvol --mount "$M" work; then
    echo "FAIL delete-subvol removed mounted subvolume work"
    exit 1
fi
"$B" delete-subvol --mount "$M" frozen
fusermount3 -u "$M"
wait "$pid" || true
trap - EXIT
if "$B" cat "$IMG" /only-in-work > /dev/null 2>&1; then
    echo "FAIL /only-in-work leaked into default subvolume 256"
    exit 1
fi
fw_parent=$("$B" subvols "$IMG" | awk '$NF == "from-work" {for (i=1;i<NF;i++) if ($i=="parent") print $(i+1)}')
test "$fw_parent" = "$work_id" || { echo "FAIL from-work parent=$fw_parent expected $work_id"; exit 1; }
echo "PASS -o subvol=work isolation and control commands"
"$B" fsck "$IMG"
