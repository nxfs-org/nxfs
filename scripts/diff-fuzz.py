#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade

"""Random file calls on an NXFS mount and on a plain directory, compared call by call.

diff-fuzz.py BIN WORKDIR SEED STEPS [mkfs options and kinds] -- [mount options]

Exit status 0: equal, 1: a difference (with the last calls), 2 or 3: the setup
or this script failed. The same seed gives the same calls. WORKDIR (deleted
first!) should be on tmpfs; the mount point is made in $DIFF_FUZZ_MNT (default:
the current directory), as fusermount refuses some places. Kinds: enc (encrypted
subvolume), snap (snapshots, checked later), full (tiny volume, ENOSPC),
mirror2, raidz1, raidz2. DFUZZ_PAR=4 runs four clients at once.
scripts/diff-fuzz.sh runs many seeds over all kinds."""
import ctypes, errno, hashlib, mmap, os, random, shutil, stat, subprocess, sys, time
B, W, SEED, STEPS = sys.argv[1], sys.argv[2], int(sys.argv[3]), int(sys.argv[4]); SUB = None
rest = sys.argv[5:]; i = rest.index("--") if "--" in rest else len(rest)
MKFS, MOUNT = rest[:i], rest[i + 1:]
ENC = "enc" in MKFS; SNAP = "snap" in MKFS; FULL = "full" in MKFS
POOL = next((x for x in MKFS if x in ("mirror2", "raidz1", "raidz2")), None); MKFS = [x for x in MKFS if x not in ("enc", "snap", "full", "mirror2", "raidz1", "raidz2")]
R = random.Random(SEED); libc = ctypes.CDLL(None, use_errno=True)
mnt = os.path.join(os.path.abspath(os.environ.get("DIFF_FUZZ_MNT", ".")), "mnt-" + os.path.basename(W))
img, ref = W + "/v.img", W + "/ref"; log = []
if POOL: img = ",".join(W + f"/v{i}.img" for i in range({"mirror2": 2, "raidz1": 3, "raidz2": 4}[POOL])); MKFS += ["--profile", POOL]
BLOCKS = "4096" if FULL else {"mirror2": "98400", "raidz1": "196700", "raidz2": "262144"}.get(POOL, "65536")
K = 4096
def sh(*a, **k): return subprocess.run(a, capture_output=True, text=True, **k)
proc = None
def mount():
    global proc
    args = [B, "mount", img, mnt]
    if ENC: args += ["--unlock", "vault", "--key-file", W + "/key"]
    proc = subprocess.Popen(args + MOUNT, stdout=open(W + "/mount.log", "a"), stderr=subprocess.STDOUT)
    for _ in range(400):
        if os.path.ismount(mnt): return
        if proc.poll() is not None: break
        time.sleep(0.02)
    fail("mount failed: " + open(W + "/mount.log").read()[-300:], 2)
def umount(kill=False):
    if kill: proc.kill(); proc.wait(); sh("fusermount3", "-uz", mnt)
    else:
        for _ in range(50):
            if sh("fusermount3", "-u", mnt).returncode == 0: break
            time.sleep(0.05)
        if proc.wait(timeout=120) != 0: fail("mount ended with an error")
def fsck():
    a = [B, "fsck", img] + (["--unlock", "vault", "--key-file", W + "/key"] if ENC else [])
    o = sh(*a)
    if o.returncode or "0 corruption finding(s), 0 leak(s)" not in o.stdout + o.stderr: fail("fsck: " + (o.stdout + o.stderr)[-800:])
def fail(why, code=1):
    if SUB: print('sub', SUB)
    print(f"SEED {SEED} mkfs={MKFS} enc={ENC} mount={MOUNT} step {len(log)}: {why}")
    for l in log[-30:]: print("   ", l)
    sys.stdout.flush()
    if SUB: os._exit(code)
    try: sh("fusermount3", "-uz", mnt)
    finally: os._exit(code)
class H:  # one open file, on both sides
    def __init__(s, p, f, m, r): s.p, s.f, s.fd = p, f, (m, r)
handles = []; full = 0; touched = set()
def take_over():
    """after ENOSPC: at most the files of this call may differ; copy their state to the reference"""
    a, b = tree(0), tree(1); bad = [p for p in set(a) | set(b) if a.get(p) != b.get(p)]
    ino = {os.lstat(P(s, p)).st_ino for p in bad for s in (0,) if p in a}
    if len(ino) > 2: fail(f"ENOSPC changed {len(ino)} files: {bad[:5]}")
    for p in bad:
        if p not in b: os.path.isdir(P(0, p)) and not os.path.islink(P(0, p)) and dirs.append(p); fail(f"ENOSPC left a new entry {p}") if not stat.S_ISREG(a[p][0][0]) else None
        if p in a and p in b and stat.S_ISREG(a[p][0][0]):
            if a[p][0][3] != b[p][0][3] or a[p][1] != b[p][1]:
                d = open(P(0, p), "rb").read(); fd = os.open(P(1, p), os.O_WRONLY); os.ftruncate(fd, 0); os.pwrite(fd, d, 0); os.ftruncate(fd, len(d)); os.close(fd)
            if a[p][0][1] != b[p][0][1]: os.chmod(P(1, p), a[p][0][1])
        elif p in a and p not in b: open(P(1, p), "wb").write(open(P(0, p), "rb").read()); os.chmod(P(1, p), a[p][0][1])
        elif p in b and p not in a: os.unlink(P(1, p)) if not os.path.isdir(P(1, p)) else fail(f"ENOSPC lost {p}")
    for h in handles:
        if os.fstat(h.fd[0]).st_nlink == 0:
            d = os.pread(h.fd[0], 1 << 26, 0)
            if d != os.pread(h.fd[1], 1 << 26, 0): os.ftruncate(h.fd[1], 0); fd = os.open(f"/proc/self/fd/{h.fd[1]}", os.O_RDWR); os.pwrite(fd, d, 0); os.ftruncate(fd, len(d)); os.close(fd)
    a, b = tree(0), tree(1)
    if a != b: fail("ENOSPC: cannot take over: " + str([(p, a.get(p), b.get(p)) for p in set(a) | set(b) if a.get(p) != b.get(p)][:2]))
def tree(s):
    out = {}
    for d, ds, fs in os.walk(root[s]):
        for n in ds + fs:
            p = os.path.relpath(os.path.join(d, n), root[s]); x = st(s, p)
            e = [x]
            if stat.S_ISREG(x[0]): e.append(digest(s, p))
            if stat.S_ISLNK(x[0]): e.append(os.readlink(P(s, p)))
            else: e.append({k: hashlib.md5(os.getxattr(P(s, p), k)).hexdigest() for k in os.listxattr(P(s, p)) if k.startswith("user.")})
            out[p] = e
    return out
def both(name, f, cmp=True):
    global full
    out = []
    if FULL and name.split()[0] in ("rename", "link", "symlink", "mkdir", "open", "chmod", "utime", "xattr", "unlink", "rmdir", "ftruncate"):
        try: r0 = ("ok", f(0))
        except OSError as e: r0 = ("err", errno.errorcode.get(e.errno, e.errno))
        if r0 == ("err", "ENOSPC"):
            log.append(f"{name} -> ENOSPC")
            w = name.split()
            if w[0] in ("unlink", "rmdir") or (w[0] == "ftruncate" and int(w[-1]) <= CURSIZE and int(w[-1]) % K == 0): fail(f"{name}: a deletion failed for lack of space")
            full += 1; d = [p for p in (lambda a, b: [p for p in set(a) | set(b) if a.get(p) != b.get(p)])(tree(0), tree(1))]
            if d: fail(f"{name} failed with ENOSPC but changed {d[:3]}")
            return [r0, r0]
        try: r1 = ("ok", f(1))
        except OSError as e: r1 = ("err", errno.errorcode.get(e.errno, e.errno))
        log.append(f"{name} -> {str(r0)[:80]}"); out = [r0, r1]
        if cmp and r0 != r1: fail(f"{name}: nxfs {str(r0)[:300]} reference {str(r1)[:300]}")
        return out
    for side in (0, 1):
        try: out.append(("ok", f(side)))
        except OSError as e: out.append(("err", errno.errorcode.get(e.errno, e.errno)))
    log.append(f"{name} -> {str(out[0])[:80]}")
    if FULL and out[0] == ("err", "ENOSPC"): full += 1; take_over(); return [out[0], out[0]]
    if FULL and name.split()[0] in ("pwrite", "many", "copy_file_range") and out[0][0] == out[1][0] == "ok" and out[0][1] < out[1][1]: full += 1; take_over(); return [out[0], out[0]]
    if FULL and name.startswith("cp ") and out[0] != out[1]: full += 1; take_over(); return [out[0], out[0]]
    if cmp and out[0] != out[1]: fail(f"{name}: nxfs {str(out[0])[:300]} reference {str(out[1])[:300]}")
    return out
root = (mnt, ref); P = lambda s, p: root[s] + "/" + p
def paths():
    d = [""] + [x for x in dirs]; return R.choice(d)
dirs = []; NAMES = [f"n{i}" for i in range(14)] + ["long" + "x" * 200]
def anypath():
    d = R.choice([""] + dirs); return (d + "/" if d else "") + R.choice(NAMES)
def rnd_off(): return R.choice([0, R.randrange(0, 60) * K, R.randrange(0, 300) * K, R.randrange(0, 300 * K)])
def rnd_len(): return R.choice([1, R.randrange(1, 200), R.randrange(1, 3 * K), K, R.randrange(1, 40) * K, R.randrange(1, 150 * K)])
def data(n): return (bytes([R.randrange(256)]) * n) if R.random() < .5 else R.randbytes(n)
def st(s, p):
    x = os.lstat(P(s, p)); return (stat.S_IFMT(x.st_mode), x.st_mode & 0o7777, x.st_nlink if not stat.S_ISDIR(x.st_mode) else 0, x.st_size if not stat.S_ISDIR(x.st_mode) else 0)
def digest(s, p):
    h = hashlib.sha256(); fd = os.open(P(s, p), os.O_RDONLY)
    try:
        while b := os.read(fd, 1 << 20): h.update(b)
    finally: os.close(fd)
    return h.hexdigest()[:16]
def cfr(a, b, n, x, y):
    done = 0
    while done < n:
        try: k = os.copy_file_range(a, b, n - done, x + done, y + done)
        except OSError as e:
            if e.errno in (errno.EXDEV, errno.EOPNOTSUPP, errno.EINVAL) and done == 0: k = None
            else: raise
        if k is None:
            buf = os.pread(a, n, x); os.pwrite(b, buf, y); return len(buf)
        if k == 0: break
        done += k
    return done
def sizes(h): return os.fstat(h.fd[0]).st_size
def segs(fd):  # data as the holes report it: must equal the contents outside holes
    n = os.fstat(fd).st_size; o = 0; tot = 0; whole = os.pread(fd, n, 0) if n < 8 << 20 else b""
    while o < n:
        try: d = os.lseek(fd, o, os.SEEK_DATA)
        except OSError as e:
            if e.errno == errno.ENXIO: d = n
            else: raise
        if whole and whole[o:d].strip(b"\0"): raise RuntimeError(f"data inside a hole {o}..{d}")
        if d >= n: break
        o = os.lseek(fd, d, os.SEEK_HOLE)
        if o <= d: raise RuntimeError(f"hole at {o} not after data at {d}")
def step():
    op = R.choices(OPS, WEIGHTS)[0]; op()
def o_open():
    if len(handles) >= 12: return o_close()
    p = anypath(); f = R.choice([os.O_RDWR | os.O_CREAT, os.O_RDWR | os.O_CREAT, os.O_RDWR | os.O_CREAT | os.O_TRUNC, os.O_RDWR | os.O_CREAT | os.O_EXCL, os.O_RDWR | os.O_CREAT | os.O_APPEND])
    out = both(f"open {p[:20]} {f:#x}", lambda s: os.open(P(s, p), f, 0o644), False)
    if out[0][0] != out[1][0] or (out[0][0] == "err" and out[0] != out[1]): fail(f"open {p}: {out}")
    if out[0][0] == "ok": handles.append(H(p, f, out[0][1], out[1][1]))
def pick(): return R.choice(handles) if handles else None
def o_close():
    if h := pick(): handles.remove(h); both(f"close {h.p[:20]}", lambda s: os.close(h.fd[s]))
def o_write():
    if h := pick():
        o, b = rnd_off(), data(rnd_len()); both(f"pwrite {h.p[:20]} {o}+{len(b)}", lambda s: os.pwrite(h.fd[s], b, o))
def o_frag():
    if h := pick():
        a, n, k = R.randrange(0, 100), R.randrange(20, 150), R.choice([1, 2, 3]); b = data(K)
        order = list(range(n)); R.random() < .5 and R.shuffle(order)
        both(f"many {h.p[:20]} {n} blocks from {a} step {k}", lambda s: sum(os.pwrite(h.fd[s], b, (a + i * k) * K) for i in order))
def o_read():
    if h := pick(): o, n = rnd_off(), rnd_len(); both(f"pread {h.p[:20]} {o}+{n}", lambda s: hashlib.md5(os.pread(h.fd[s], n, o)).hexdigest())
def o_trunc():
    global CURSIZE
    if h := pick(): n = R.choice([0, 0, rnd_off(), max(0, sizes(h) - R.randrange(0, 3 * K))]); CURSIZE = sizes(h); r = both(f"ftruncate {h.p[:20]} {n}", lambda s: os.ftruncate(h.fd[s], n))
    # A size inside a block writes that block again, which a full volume may refuse (SPACE.md 5, class 2). The block boundary below it never may.
    if h and FULL and n % K and n <= CURSIZE and r[0] == ("err", "ENOSPC"): both(f"ftruncate {h.p[:20]} {n // K * K}", lambda s: os.ftruncate(h.fd[s], n // K * K))
def o_falloc():
    if h := pick():
        mode = R.choice([0, 1, 3, 3, 0x10, 0x11]); o, n = rnd_off(), rnd_len()
        def f(s):
            if libc.fallocate(h.fd[s], mode, ctypes.c_long(o), ctypes.c_long(n)): raise OSError(ctypes.get_errno(), "")
        if mode in (0x10, 0x11):  # tmpfs has no ZERO_RANGE: do it by hand there
            def g(s):
                if s == 0: return f(0)
                z = os.fstat(h.fd[1]).st_size; e = o + n if mode == 0x10 else min(o + n, z)
                if h.f & os.O_APPEND:
                    fd = os.open(f"/proc/self/fd/{h.fd[1]}", os.O_RDWR)
                else: fd = h.fd[1]
                if e > o: os.pwrite(fd, b"\0" * (e - o), o)
                if fd != h.fd[1]: os.close(fd)
            return both(f"fallocate {mode:#x} {h.p[:20]} {o}+{n}", g)
        both(f"fallocate {mode:#x} {h.p[:20]} {o}+{n}", f)
def o_cfr():
    a, b = pick(), pick()
    if a and b and not b.f & os.O_APPEND and a is not b and os.fstat(a.fd[1]).st_ino != os.fstat(b.fd[1]).st_ino:
        x, y, n = R.choice([0, 0, rnd_off()]), R.choice([0, 0, rnd_off()]), R.choice([rnd_len(), 1 << 30])
        n = min(n, max(0, os.fstat(a.fd[1]).st_size - x))
        if R.random() < .5: globals().__setitem__('CURSIZE', sizes(b)); both(f"ftruncate {b.p[:20]} 0", lambda s: os.ftruncate(b.fd[s], 0))
        both(f"copy_file_range {a.p[:20]}@{x} -> {b.p[:20]}@{y} {n}", lambda s: cfr(a.fd[s], b.fd[s], n, x, y))
def o_cp():
    a, b = anypath(), anypath()
    if a != b:
        def f(s):
            if not os.path.isfile(P(s, a)) or os.path.isdir(P(s, b)) or os.path.islink(P(s, b)): return "skip"
            r = sh("cp", P(s, a), P(s, b)); return r.returncode
        both(f"cp {a[:20]} {b[:20]}", f)
def o_mmap():
    if FULL: return
    if h := pick():
        n = os.fstat(h.fd[1]).st_size
        if n:
            o = R.randrange(n); b = data(min(n - o, rnd_len()))
            def f(s):
                m = mmap.mmap(h.fd[s], n); m[o:o + len(b)] = b; R2.random() < .3 and m.flush(); m.close()
            both(f"mmap write {h.p[:20]} {o}+{len(b)}", f)
R2 = random.Random(SEED + 1)
def o_mkdir():
    if len(dirs) < 6:
        p = anypath(); o = both(f"mkdir {p[:20]}", lambda s: os.mkdir(P(s, p)))
        if o[0][0] == "ok": dirs.append(p)
def o_rmdir():
    p = R.choice(dirs) if dirs and R.random() < .7 else anypath(); o = both(f"rmdir {p[:20]}", lambda s: os.rmdir(P(s, p)))
    if o[0][0] == "ok" and p in dirs: dirs.remove(p)
def o_unlink(): p = anypath(); both(f"unlink {p[:20]}", lambda s: os.unlink(P(s, p)))
def o_link(): a, b = anypath(), anypath(); both(f"link {a[:20]} {b[:20]}", lambda s: os.link(P(s, a), P(s, b)))
def o_symlink(): a, b = R.choice(NAMES), anypath(); both(f"symlink {a[:20]} {b[:20]}", lambda s: os.symlink(a, P(s, b)))
def o_rename():
    a, b = anypath(), anypath(); fl = R.choice([0, 0, 0, 1, 2])
    if any(b.startswith(d + "/") for d in dirs if d == a): return
    def f(s):
        if libc.renameat2(-100, P(s, a).encode(), -100, P(s, b).encode(), fl): raise OSError(ctypes.get_errno(), "")
    o = both(f"rename {a[:20]} {b[:20]} flags {fl}", f)
    if o[0][0] == "ok" and a != b:
        def mv(d, x, y): return y + d[len(x):] if d == x or d.startswith(x + "/") else d
        if fl == 2:
            new = []
            for d in dirs: new.append(mv(d, a, b) if (d == a or d.startswith(a + "/")) else mv(d, b, a))
            dirs[:] = new
        else: dirs[:] = [mv(d, a, b) for d in dirs if d != b]
def o_chmod(): p, m = anypath(), R.choice([0o600, 0o644, 0o755, 0o700, 0o640]); both(f"chmod {p[:20]} {m:o}", lambda s: None if os.path.islink(P(s, p)) else os.chmod(P(s, p), m if not os.path.isdir(P(s, p)) else 0o755))
def o_xattr():
    p, k, v = anypath(), "user." + R.choice("abc"), data(R.choice([0, 5, 300, 3000]))
    def f(s):
        if os.path.islink(P(s, p)): return
        c = R3
        if c == 0: os.setxattr(P(s, p), k, v)
        elif c == 1: os.removexattr(P(s, p), k)
        else: return sorted(os.listxattr(P(s, p))), hashlib.md5(os.getxattr(P(s, p), k)).hexdigest()
    global R3; R3 = R.randrange(3); both(f"xattr {R3} {p[:20]} {k} {len(v)}", f)
def o_utime():
    p, t = anypath(), R.randrange(-10**9, 2 * 10**9) * 10**9 + R.randrange(10**9)
    both(f"utime {p[:20]} {t}", lambda s: (os.utime(P(s, p), ns=(t, t), follow_symlinks=False), os.lstat(P(s, p)).st_mtime_ns)[1])
def o_fsync():
    if h := pick(): both(f"fsync {h.p[:20]}", lambda s: os.fsync(h.fd[s]))
def o_seek():
    if h := pick():
        try: segs(h.fd[0]); log.append("seek check")
        except RuntimeError as e: fail(f"lseek {h.p}: {e}")
def o_sleep(): log.append("sleep"); time.sleep(R.choice([0.01, 1.2]))
def compare(when):
    a, b = tree(0), tree(1)
    if a != b:
        d = [f"{p}: nxfs {a.get(p)} reference {b.get(p)}" for p in sorted(set(a) | set(b)) if a.get(p) != b.get(p)]
        fail(f"{when}: {len(d)} entries differ: " + " | ".join(d[:4]))
    for h in handles:
        x = [hashlib.md5(os.pread(h.fd[s], 1 << 24, 0)).hexdigest() for s in (0, 1)]
        if x[0] != x[1]: fail(f"{when}: open file {h.p} differs")
def o_remount():
    if SUB: return
    for h in list(handles): both("close all", lambda s: os.close(h.fd[s]))
    handles.clear(); compare("before remount"); umount(); fsck(); check_snaps(); mount(); log.append("remounted"); compare("after remount")
snaps = {}; snapn = 0
def o_snap():
    global snapn
    if not SNAP or len(snaps) >= 4: return
    os.sync(); snapn += 1; n = f"s{snapn}"
    for h in handles: os.fsync(h.fd[0])
    want = tree(1); o = sh(B, "snapshot", "--mount", mnt, n, "--read-only")
    if o.returncode: fail("snapshot: " + o.stderr)
    snaps[n] = want; log.append(f"snapshot {n}")
def o_unsnap():
    if snaps and R.random() < .6:
        n = R.choice(sorted(snaps)); o = sh(B, "delete-subvol", "--mount", mnt, n)
        if o.returncode: fail("delete-subvol: " + o.stderr)
        del snaps[n]; log.append(f"deleted snapshot {n}")
def check_snaps():  # volume is unmounted
    if not snaps: return
    ids = {}
    out = sh(B, "subvols", img).stdout
    for l in out.splitlines():
        for n in snaps:
            if n in l.split(): ids[n] = next(w for w in l.replace(":", " ").split() if w.isdigit())
    main = next((next(w for w in l.replace(":", " ").split() if w.isdigit()) for l in out.splitlines() if "default" in l), None)
    if len(ids) != len(snaps) or main is None: fail(f"subvols: {out}")
    for n in snaps:
        if sh(B, "set-default", img, ids[n]).returncode: fail("set-default")
        mount(); got = tree(0); umount(); log.append(f"checked {n}")
        if got != snaps[n]:
            fail(f"snapshot {n} changed: " + str([(p, got.get(p), snaps[n].get(p)) for p in set(got) | set(snaps[n]) if got.get(p) != snaps[n].get(p)][:3]))
    if sh(B, "set-default", img, main).returncode: fail("set-default back")
def o_kill():  # everything synced must survive a kill
    if SUB: return
    for h in list(handles): both("close all", lambda s: (os.fsync(h.fd[s]), os.close(h.fd[s]))[0])
    handles.clear()
    for d, ds, fs in os.walk(mnt):
        for n in fs:
            q = os.path.join(d, n)
            if os.path.isfile(q) and not os.path.islink(q): fd = os.open(q, os.O_RDONLY); os.fsync(fd); os.close(fd)
        fd = os.open(d, os.O_RDONLY); os.fsync(fd); os.close(fd)
    umount(kill=True); log.append("killed after fsync"); mount(); compare("after kill")
OPS, WEIGHTS = zip(*[(o_open, 10), (o_close, 5), (o_write, 14), (o_frag, 5), (o_read, 6), (o_trunc, 8), (o_falloc, 8), (o_cfr, 7), (o_cp, 6), (o_mmap, 5), (o_mkdir, 2), (o_rmdir, 1), (o_unlink, 4), (o_link, 2), (o_symlink, 1), (o_rename, 5), (o_chmod, 2), (o_xattr, 4), (o_utime, 2), (o_fsync, 3), (o_seek, 3), (o_sleep, .6), (o_remount, .7), (o_kill, .3), (o_snap, 1.2 if SNAP else 0), (o_unsnap, .8 if SNAP else 0)])
SUB = os.environ.get('DFUZZ_SUB')
if SUB:
    root = (mnt + '/' + SUB, ref + '/' + SUB); os.makedirs(root[0]); os.makedirs(root[1])
    for n in range(STEPS):
        try: step()
        except Exception as e:
            import traceback; fail('exception ' + traceback.format_exc()[-900:], 3)
        if n % 40 == 39: compare(f'step {n}')
    for h in handles: both('close', lambda s: os.close(h.fd[s]))
    handles.clear()
    compare('end'); print(f'ok sub {SUB}'); sys.exit(0)
shutil.rmtree(W, ignore_errors=True); os.makedirs(mnt, exist_ok=True); os.makedirs(ref)
o = sh(B, "mkfs", img, BLOCKS, *MKFS)
if o.returncode: fail("mkfs: " + o.stderr, 2)
if ENC:
    open(W + "/key", "wb").write(b"k" * 64); os.chmod(W + "/key", 0o600)
    o = sh(B, "crypt", "create", img, "vault", "--key-file", W + "/key", "--recovery-key-out", W + "/rec")
    if o.returncode: fail("crypt: " + o.stderr + o.stdout, 2)
mount()
if FULL:  # the smallest volume has 16 MiB: leave half of it
    for d in (mnt, ref): open(d + "/taken", "wb").write(random.Random(1).randbytes(8 << 20))
PAR = int(os.environ.get('DFUZZ_PAR', '0'))
if PAR:
    SUB = None; ch = [subprocess.Popen([sys.executable, sys.argv[0], B, W, str(SEED * 100 + i), str(STEPS)] + rest, env=dict(os.environ, DFUZZ_SUB=f'p{i}', DFUZZ_PAR='0')) for i in range(PAR)]
    if any([c.wait() for c in ch]): fail('a parallel client failed')
    os.sync(); a, b = tree(0), tree(1)
    if a != b: fail('trees differ after the parallel run')
    umount(); fsck(); mount(); STEPS = 0
    if tree(0) != b: fail('trees differ after a remount')
try:
    for n in range(STEPS):
        step()
        if n % 40 == 39: compare(f"step {n}")
    o_remount(); umount(); fsck()
except Exception as e:
    import traceback; fail("exception " + traceback.format_exc()[-900:], 3)
print(f"ok seed {SEED} {STEPS} steps, {full} times full, {snapn} snapshots")
