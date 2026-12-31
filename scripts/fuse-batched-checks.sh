#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# Live FUSE durability checks for batched commits.
#
#   scripts/fuse-batched-checks.sh <nxfs binary built with --features fuse> <scratch-dir>
#
# Each case uses a fresh 64 MiB image and mountpoint, runs independently, and
# prints PASS <case> or FAIL <case>: <why>. Exits nonzero if any case fails.
#
# NXFS_CHECK_FSYNC_MS (20): what the slowest of 200 appends with fsync may take on this
# drive (case big-io).
set -euo pipefail

B=${1:?nxfs binary}
S=${2:?scratch dir}
mkdir -p "$S"

# The control sockets go there. A login has it; a container or `su` does not.
if [ -z "${XDG_RUNTIME_DIR:-}" ] && [ "$(id -u)" -ne 0 ]; then
    XDG_RUNTIME_DIR=$(mktemp -d)
    export XDG_RUNTIME_DIR
    trap 'rm -rf -- "$XDG_RUNTIME_DIR"' EXIT
fi

FAILURES=0

run_case() {
    local name=$1
    local fn=$2
    local blocks=${3:-16384}
    # NXFS_CHECK_CASES=a,b runs only the named cases.
    if [ -n "${NXFS_CHECK_CASES:-}" ] && [[ ",$NXFS_CHECK_CASES," != *",$name,"* ]]; then
        return 0
    fi
    local cdir="$S/$name"
    rm -rf "$cdir"
    mkdir -p "$cdir/mnt" "$cdir/mnt2"

    local log="$cdir/case.log"
    local reason="$cdir/reason"
    local rc=0
    set +e
    (
        set -euo pipefail
        IMG="$cdir/disk.img"
        MNT="$cdir/mnt"
        MNT2="$cdir/mnt2"
        REASON_FILE="$reason"
        ACTIVE_PID=""
        ACTIVE_MNT=""
        SOCKDIR=""

        # NXFS_CHECK_ENCRYPTED=1 runs every case on an encrypted subvolume.
        UNLOCK=()
        if [ -n "${NXFS_CHECK_ENCRYPTED:-}" ]; then
            UNLOCK=(--unlock vault --key-file "$cdir/key")
        fi
        make_fs() {
            "$B" mkfs "$1" "$2" >/dev/null
            if [ "${#UNLOCK[@]}" -gt 0 ]; then
                head -c 64 /dev/urandom > "$cdir/key"
                rm -f "$cdir/recovery"
                "$B" crypt create "$1" vault --key-file "$cdir/key" \
                    --recovery-key-out "$cdir/recovery" >/dev/null
            fi
        }

        fail() {
            printf '%s\n' "$*" > "$REASON_FILE"
            exit 1
        }

        cleanup_case() {
            if [ -n "$ACTIVE_MNT" ] && mountpoint -q "$ACTIVE_MNT" 2>/dev/null; then
                fusermount3 -uz "$ACTIVE_MNT" 2>/dev/null || true
            fi
            if [ -n "$ACTIVE_PID" ] && kill -0 "$ACTIVE_PID" 2>/dev/null; then
                kill -9 "$ACTIVE_PID" 2>/dev/null || true
                wait "$ACTIVE_PID" 2>/dev/null || true
            fi
            if [ -n "$SOCKDIR" ]; then
                rm -rf -- "$SOCKDIR"
            fi
        }
        trap cleanup_case EXIT

        # A private folder with a short name: the path of a socket has at most
        # 107 bytes, and the work folder can be anywhere.
        make_sockdir() {
            SOCKDIR=$(mktemp -d /tmp/nxfs-sock.XXXXXX)
        }

        mount_fs() {
            local m=$1
            shift
            local mlog="$cdir/mount.log"
            # NXFS_CHECK_OPTS adds mount options to every case (e.g.
            # NXFS_CHECK_OPTS=writeback runs the suite in writeback mode).
            "$B" mount "$IMG" "$m" "$@" "${UNLOCK[@]}" ${NXFS_CHECK_OPTS:+-o "$NXFS_CHECK_OPTS"} > "$mlog" 2>&1 &
            ACTIVE_PID=$!
            ACTIVE_MNT=$m
            local mounted=0 how="not there after 40 s"
            # (Long: a busy disk can hold a commit up for many seconds.)
            for _ in $(seq 1 800); do
                if mountpoint -q "$m" 2>/dev/null; then
                    mounted=1
                    break
                fi
                if ! kill -0 "$ACTIVE_PID" 2>/dev/null; then
                    how="the program ended"
                    break
                fi
                sleep 0.05
            done
            if [ "$mounted" -ne 1 ]; then
                local msg
                msg=$(tr '\n' ' ' < "$mlog" | sed 's/  */ /g; s/ $//')
                fail "mount failed: $how (${msg:-no output})"
            fi
        }

        crash_fs() {
            local m=$ACTIVE_MNT
            local p=$ACTIVE_PID
            kill -9 "$p" 2>/dev/null || true
            wait "$p" 2>/dev/null || true
            fusermount3 -uz "$m" 2>/dev/null || true
            for _ in $(seq 1 800); do
                mountpoint -q "$m" 2>/dev/null || break
                sleep 0.05
            done
            ACTIVE_PID=""
            ACTIVE_MNT=""
        }

        umount_fs() {
            local m=$ACTIVE_MNT
            local p=$ACTIVE_PID
            fusermount3 -u "$m"
            wait "$p" || fail "nxfs process exited nonzero on unmount"
            ACTIVE_PID=""
            ACTIVE_MNT=""
        }

        check_fsck() {
            local require_zero_pending=${1:-0}
            local out
            if ! out=$("$B" fsck "$IMG" "${UNLOCK[@]}" 2>&1); then
                local line
                line=$(printf '%s\n' "$out" | tail -n 1)
                fail "fsck failed ($line)"
            fi
            local summary
            summary=$(printf '%s\n' "$out" | grep -E '^nxfs fsck: ' | tail -n 1 || true)
            case "$summary" in
                *"0 corruption finding(s), 0 leak(s)"*) ;;
                *) fail "unexpected fsck summary: ${summary:-missing}" ;;
            esac
            if [ "$require_zero_pending" -eq 1 ]; then
                case "$summary" in
                    *"0 pending"*) ;;
                    *) fail "expected 0 pending after clean unmount, got: $summary" ;;
                esac
            fi
        }

        # Damage every leaf of the image that has an item of this type and key
        # offset (and object, if given); there must be one.
        damage_leaves() {
            python3 -I - "$IMG" "$@" <<'PY'
import struct, sys
ty, offset = int(sys.argv[2]), int(sys.argv[3])
objects = [int(a) for a in sys.argv[4:]]
hit = 0
with open(sys.argv[1], "r+b") as f:
    at = 0
    while len(b := f.read(4096)) == 4096:
        if b[:4] == b"NXFN" and b[48] == 0:
            items = struct.unpack_from("<H", b, 52)[0]
            keys = [struct.unpack_from("<QBQ", b, 96 + 21 * i) for i in range(items)]
            if any(k[1:] == (ty, offset) and (not objects or k[0] in objects) for k in keys):
                f.seek(at + 100)
                f.write(b"\xff" * 8)
                hit += 1
        at += 4096
        f.seek(at)
assert hit, "no such item"
PY
        }

        make_fs "$IMG" "$blocks"
        "$fn"
    ) >"$log" 2>&1
    rc=$?
    set -e

    if [ "$rc" -eq 0 ]; then
        echo "PASS $name"
    else
        FAILURES=$((FAILURES + 1))
        local why=""
        if [ -s "$reason" ]; then
            why=$(cat "$reason")
        elif [ -s "$log" ]; then
            why=$(tail -n 1 "$log")
        else
            why="exit status $rc"
        fi
        echo "FAIL $name: $why"
    fi
}

case_fsync_survives() {
    mount_fs "$MNT" -o commit=300
    python3 -I - "$MNT" <<'PY'
import os, sys
p = os.path.join(sys.argv[1], "a")
fd = os.open(p, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)
os.write(fd, b"fsync-data\n")
os.fsync(fd)
os.close(fd)
PY
    crash_fs

    mount_fs "$MNT2"
    python3 -I - "$MNT2" <<'PY' || fail "a missing or wrong content after crash"
import os, sys
p = os.path.join(sys.argv[1], "a")
assert open(p, "rb").read() == b"fsync-data\n"
PY
    umount_fs
    check_fsck 0
}

case_timer_commits() {
    local attempt
    for attempt in 1 2 3; do
        rm -f "$IMG"
        make_fs "$IMG" "$blocks"
        mount_fs "$MNT" -o commit=1
        python3 -I - "$MNT" <<'PY'
import os, sys
p = os.path.join(sys.argv[1], "b")
fd = os.open(p, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)
os.write(fd, b"timer-data\n")
os.close(fd)
PY
        local t0 t1
        t0=$(date +%s.%N)
        sleep 3
        t1=$(date +%s.%N)
        crash_fs

        mount_fs "$MNT2"
        local observed=0
        python3 -I - "$MNT2" <<'PY' || observed=$?
import os, sys
p = os.path.join(sys.argv[1], "b")
assert open(p, "rb").read() == b"timer-data\n"
PY
        python3 -I - "$t0" "$t1" "$attempt" <<'PY'
import sys
print(f"timer-commits attempt={sys.argv[3]} slept={float(sys.argv[2])-float(sys.argv[1]):.2f}s")
PY
        umount_fs
        if [ "$observed" -eq 0 ]; then
            check_fsck 0
            return 0
        fi
        [ "$attempt" -lt 3 ] || fail "b missing after 3 timed-commit attempts"
    done
}

case_batch_is_batched() {
    mount_fs "$MNT" -o commit=300
    python3 -I - "$MNT" <<'PY'
import os, sys
p = os.path.join(sys.argv[1], "c")
fd = os.open(p, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)
os.write(fd, b"uncommitted\n")
os.close(fd)
PY
    crash_fs

    mount_fs "$MNT2"
    python3 -I - "$MNT2" <<'PY' || fail "c survived crash without fsync (batching not active)"
import os, sys
p = os.path.join(sys.argv[1], "c")
assert not os.path.exists(p)
PY
    umount_fs
    check_fsck 0
}

case_fsyncdir() {
    mount_fs "$MNT" -o commit=300
    python3 -I - "$MNT" <<'PY'
import os, sys
m = sys.argv[1]
d = os.path.join(m, "d")
e = os.path.join(m, "e")
fd = os.open(d, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)
os.write(fd, b"renamed-data\n")
os.fsync(fd)
os.close(fd)
os.rename(d, e)
dfd = os.open(m, os.O_RDONLY | os.O_DIRECTORY)
os.fsync(dfd)
os.close(dfd)
PY
    crash_fs

    mount_fs "$MNT2"
    python3 -I - "$MNT2" <<'PY' || fail "e missing/wrong or d still present after fsyncdir + crash"
import os, sys
m = sys.argv[1]
assert not os.path.exists(os.path.join(m, "d"))
assert open(os.path.join(m, "e"), "rb").read() == b"renamed-data\n"
PY
    umount_fs
    check_fsck 0
}

case_sync_option() {
    mount_fs "$MNT" -o sync
    python3 -I - "$MNT" <<'PY'
import os, sys
p = os.path.join(sys.argv[1], "f")
fd = os.open(p, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)
os.write(fd, b"sync-data\n")
os.close(fd)
PY
    crash_fs

    mount_fs "$MNT2"
    python3 -I - "$MNT2" <<'PY' || fail "f missing or wrong content under -o sync"
import os, sys
p = os.path.join(sys.argv[1], "f")
assert open(p, "rb").read() == b"sync-data\n"
PY
    umount_fs
    check_fsck 0
}

case_clean_after_umount() {
    mount_fs "$MNT"
    python3 -I - "$MNT" <<'PY'
import os, sys
m = sys.argv[1]
for i in range(100):
    fd = os.open(os.path.join(m, f"f{i:03}"), os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)
    os.write(fd, f"v{i:03}".encode())
    os.close(fd)
for i in range(10):
    p = os.path.join(m, f"orphan{i}")
    fd = os.open(p, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)
    os.write(fd, b"x" * 4096)
    os.close(fd)
    os.unlink(p)
PY
    umount_fs
    check_fsck 1

    mount_fs "$MNT2"
    python3 -I - "$MNT2" <<'PY' || fail "some files missing or wrong after clean unmount"
import os, sys
m = sys.argv[1]
for i in range(100):
    assert open(os.path.join(m, f"f{i:03}"), "rb").read() == f"v{i:03}".encode()
PY
    umount_fs
    check_fsck 1
}

case_big_io() {
    # Pass 1: measure FUSE write request size and getxattr count during a 64 MiB dd.
    NXFS_FUSE_STATS=1 mount_fs "$MNT"
    dd if=/dev/zero of="$MNT/f" bs=1M count=64 conv=fsync status=none
    umount_fs

    # With -o writeback the kernel's flusher picks the request sizes and splits
    # more when the daemon is busy. The limit still catches
    # a mount that lost its 1 MiB writes: at 128 KiB it takes 512 requests.
    local most=80
    case ",${NXFS_CHECK_OPTS:-}," in *,writeback,*) most=400 ;; esac
    python3 -I - "$cdir/mount.log" "$most" <<'PY'
import sys
rows = {}
most = int(sys.argv[2])
with open(sys.argv[1], "r", encoding="utf-8", errors="replace") as fh:
    for line in fh:
        parts = line.split()
        if len(parts) == 6 and parts[1].isdigit() and parts[5].isdigit():
            rows[parts[0]] = (int(parts[1]), int(parts[5]))
if "write" not in rows:
    print(f"missing write row in mount stats: {rows}", file=sys.stderr)
    sys.exit(1)
w_cnt, w_bytes = rows["write"]
gx_cnt, _ = rows.get("getxattr", (0, 0))
avg = w_bytes // w_cnt if w_cnt else 0
print(f"big-io stats: writes={w_cnt} bytes={w_bytes} avg={avg} getxattr={gx_cnt}")
if w_bytes != 67108864:
    print(f"unexpected write byte total {w_bytes} (expected 67108864)")
    sys.exit(1)
if w_cnt > most:
    print(f"write count {w_cnt} > {most} (avg {avg} B/req)")
    sys.exit(1)
if gx_cnt > 4:
    print(f"getxattr count={gx_cnt} > 4 during 64 MiB dd (per-write getxattr regression)")
    sys.exit(1)
PY

    # Pass 2: 64 MiB overwrite followed by 200 4 KiB appends + fsync, xattrs, killpriv.
    # A slow flush on the host drive can push one fsync past the limit with no
    # NXFS cause, so the append test gets up to 5 attempts (fresh mount and a new
    # 64 MiB overwrite each) and passes if one stays under the limit. An engine
    # spike that follows the overwrite shows up in every attempt. The limit is
    # 20 ms, or 5 times the usual fsync on a drive in a slow phase (11 ms
    # instead of 5 after much writing, single ones up to 40 ms).
    local attempt rc
    for attempt in 1 2 3 4 5; do
        mount_fs "$MNT2"
        dd if=/dev/zero of="$MNT2/f" bs=1M count=64 conv=fsync status=none
        rc=0
        python3 -I - "$MNT2" "$attempt" <<'PY' || rc=$?
import os, sys, time

m = sys.argv[1]
payload = b"a" * 4096
lats = []
# A new file per attempt: truncating the last one would add its cleanup to the first fsync.
fd = os.open(os.path.join(m, "a" + sys.argv[2]), os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o644)
for _ in range(200):
    t0 = time.perf_counter()
    os.write(fd, payload)
    os.fsync(fd)
    lats.append((time.perf_counter() - t0) * 1000.0)
os.close(fd)
max_ms = max(lats)
limit = max(float(os.environ.get("NXFS_CHECK_FSYNC_MS", "20")), 5 * sorted(lats)[100])
print(f"big-io appends: attempt={sys.argv[2]} p50={sorted(lats)[100]:.2f} ms max={max_ms:.2f} ms limit={limit:.0f} ms")
sys.exit(3 if max_ms >= limit else 0)
PY
        [ "$rc" -eq 3 ] || break
        [ "$attempt" -eq 5 ] || umount_fs
    done
    if [ "$rc" -eq 3 ]; then
        echo "append-fsync max over the limit after 64 MiB write in all 5 attempts"
        return 1
    fi
    [ "$rc" -eq 0 ] || return "$rc"

    python3 -I - "$MNT2" <<'PY'
import os, stat, sys

m = sys.argv[1]
x = os.path.join(m, "x")
with open(x, "wb") as f:
    f.write(b"x")
os.setxattr(x, "user.k", b"v1")
assert os.getxattr(x, "user.k") == b"v1", "user.k getxattr mismatch"
os.removexattr(x, "user.k")

if os.geteuid() == 0:
    print("big-io: root keeps the set-user-id bit when it writes; that part needs a normal user")
    sys.exit(0)

suid = os.path.join(m, "suid")
with open(suid, "wb") as f:
    f.write(b"0000")
os.chmod(suid, 0o6755)
with open(suid, "r+b") as f:
    f.write(b"1234")
st = os.stat(suid)
if (st.st_mode & (stat.S_ISUID | stat.S_ISGID)) != 0 or stat.S_IMODE(st.st_mode) != 0o755:
    print(f"suid/sgid not cleared on write: mode={oct(st.st_mode)}")
    sys.exit(1)

sgid_nox = os.path.join(m, "sgid_nox")
with open(sgid_nox, "wb") as f:
    f.write(b"0000")
os.chmod(sgid_nox, 0o2644)
with open(sgid_nox, "r+b") as f:
    f.write(b"1234")
st = os.stat(sgid_nox)
if (st.st_mode & stat.S_ISGID) != stat.S_ISGID:
    print(f"sgid without XGRP unexpectedly cleared on write: mode={oct(st.st_mode)}")
    sys.exit(1)

trunc_suid = os.path.join(m, "trunc_suid")
with open(trunc_suid, "wb") as f:
    f.write(b"0123456789abcdef")
os.chmod(trunc_suid, 0o4755)
os.truncate(trunc_suid, 4)
st = os.stat(trunc_suid)
if (st.st_mode & stat.S_ISUID) != 0:
    print(f"suid not cleared on truncate: mode={oct(st.st_mode)}")
    sys.exit(1)
PY
    umount_fs
    check_fsck 1
}

case_readdirplus_lookups() {
    mount_fs "$MNT"
    python3 -I - "$MNT" <<'PY'
import os, sys
m = sys.argv[1]
for i in range(1000):
    open(os.path.join(m, f"f{i:04}"), "wb").close()
PY
    umount_fs

    # Entries from READDIRPLUS live for the 1 s entry TTL. If one `ls -l`
    # takes longer (a loaded machine), entries listed early expire before
    # ls stats them and the kernel looks them up again: that is the TTL
    # working, not readdirplus failing. Retry such slow runs (up to 3).
    local attempt
    for attempt in 1 2 3; do
        NXFS_FUSE_STATS=1 mount_fs "$MNT2"
        local t0 t1
        t0=$(date +%s.%N)
        ls -l "$MNT2" >/dev/null
        t1=$(date +%s.%N)
        umount_fs
        if python3 -I - "$cdir/mount.log" "$t0" "$t1" "$attempt" <<'PY'
import sys
rows = {}
with open(sys.argv[1], "r", encoding="utf-8", errors="replace") as fh:
    for line in fh:
        parts = line.split()
        if len(parts) == 6 and parts[1].isdigit():
            rows[parts[0]] = int(parts[1])
secs = float(sys.argv[3]) - float(sys.argv[2])
print(f"readdirplus-lookups attempt={sys.argv[4]} ls={secs:.2f}s stats: {rows}")
if "readdirplus" not in rows:
    raise SystemExit(f"missing readdirplus stats row: {rows}")
if rows.get("lookup", 0) > 10:
    if secs > 0.9 and sys.argv[4] != "3":
        sys.exit(3)  # slower than the entry TTL: retry
    raise SystemExit(f"lookup count {rows['lookup']} > 10 (ls {secs:.2f}s): {rows}")
PY
        then
            break
        else
            local rc=$?
            [ "$rc" -eq 3 ] || return 1
        fi
    done
    check_fsck 1
}

case_readdirplus_open_orphan() {
    mount_fs "$MNT"
    python3 -I - "$MNT" <<'PY'
import os, subprocess, sys
m = sys.argv[1]
p = os.path.join(m, "orphan")
with open(p, "wb") as f:
    f.write(b"readdirplus-orphan-data\n")
subprocess.run(["ls", "-l", m], check=True, stdout=subprocess.DEVNULL)
fd = os.open(p, os.O_RDONLY)
os.unlink(p)
assert os.read(fd, 4096) == b"readdirplus-orphan-data\n"
dfd = os.open(m, os.O_RDONLY | os.O_DIRECTORY)
os.fsync(dfd)
os.close(dfd)
os.close(fd)
PY
    umount_fs
    check_fsck 1
}

case_readdir_cache_invalidation() {
    mount_fs "$MNT"
    python3 -I - "$MNT" <<'PY' || fail "directory cache survived a mutation"
import os, sys
m = sys.argv[1]
d = os.path.join(m, "cached")
os.mkdir(d)
def names():
    return sorted(os.listdir(d))
assert names() == []
open(os.path.join(d, "created"), "wb").close()
assert names() == ["created"], names()
os.rename(os.path.join(d, "created"), os.path.join(d, "renamed"))
assert names() == ["renamed"], names()
os.unlink(os.path.join(d, "renamed"))
assert names() == [], names()
other = os.path.join(m, "other")
os.mkdir(other)
assert sorted(os.listdir(other)) == []
os.mkdir(os.path.join(d, "sub"))
assert names() == ["sub"], names()
os.rmdir(os.path.join(d, "sub"))
assert names() == [], names()
open(os.path.join(other, "moved"), "wb").close()
assert sorted(os.listdir(other)) == ["moved"]
os.rename(os.path.join(other, "moved"), os.path.join(d, "moved"))
assert names() == ["moved"], names()
assert sorted(os.listdir(other)) == [], os.listdir(other)
os.link(os.path.join(d, "moved"), os.path.join(d, "hard"))
assert names() == ["hard", "moved"], names()
os.symlink("moved", os.path.join(d, "sym"))
assert names() == ["hard", "moved", "sym"], names()
open(os.path.join(other, "victim"), "wb").close()
os.listdir(other)
os.rename(os.path.join(d, "hard"), os.path.join(other, "victim"))
assert names() == ["moved", "sym"], names()
assert sorted(os.listdir(other)) == ["victim"], os.listdir(other)
fd = os.open(os.path.join(d, "excl"), os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o644)
os.close(fd)
assert names() == ["excl", "moved", "sym"], names()
os.mkfifo(os.path.join(d, "fifo"))
assert names() == ["excl", "fifo", "moved", "sym"], names()
PY
    umount_fs
    check_fsck 1
}

case_dir_cache_retention() {
    NXFS_FUSE_STATS=1 mount_fs "$MNT"
    python3 -I - "$MNT" <<'PY'
import os, sys
d = os.path.join(sys.argv[1], "big")
os.mkdir(d)
for i in range(300):
    open(os.path.join(d, f"n{i:04d}"), "wb").close()
want = sorted(f"n{i:04d}" for i in range(300))
for _ in range(10):
    assert sorted(os.listdir(d)) == want
PY
    umount_fs
    python3 -I - "$cdir/mount.log" <<'PY'
import sys
n = {}
for line in open(sys.argv[1], encoding="utf-8", errors="replace"):
    parts = line.split()
    if len(parts) == 6 and parts[0] in ("readdir", "readdirplus"):
        n[parts[0]] = int(parts[1])
total = sum(n.values())
print(f"dir-cache retention: readdir requests={n}")
# One uncached listing of 300 names takes a few requests; ten listings
# without the kernel directory cache take ten times that.
if total > 12:
    raise SystemExit(f"repeat listings were not served from cache: {n}")
PY
    check_fsck 1
}

# A daemon that is still saving after `fusermount3 -u` must not unmount a
# new filesystem mounted at the same path in the meantime (fuser 0.14's
# unmount-on-drop treats a dead connection as still mounted).
case_remount_same_path() {
    local img2="$cdir/disk2.img"
    "$B" mkfs "$img2" 16384 >/dev/null
    for round in 1 2 3; do
        mount_fs "$MNT"
        python3 -I - "$MNT" <<'PY'
import os, sys
d = os.path.join(sys.argv[1], "many")
os.makedirs(d, exist_ok=True)
names = [os.path.join(d, f"f{i}") for i in range(5000)]
for n in names:
    os.close(os.open(n, os.O_CREAT | os.O_WRONLY, 0o644))
for n in names:
    os.unlink(n)
PY
        local old=$ACTIVE_PID
        fusermount3 -u "$MNT"
        "$B" mount "$img2" "$MNT" > "$cdir/mount2.log" 2>&1 &
        local new=$!
        ACTIVE_PID=$new
        for _ in $(seq 1 800); do
            mountpoint -q "$MNT" && break
            sleep 0.05
        done
        mountpoint -q "$MNT" || fail "second mount did not appear"
        wait "$old" || fail "first daemon exited nonzero"
        sleep 0.3
        if ! mountpoint -q "$MNT" || ! kill -0 "$new" 2>/dev/null; then
            fail "round $round: the exiting daemon unmounted the new mount"
        fi
        fusermount3 -u "$MNT"
        wait "$new" || fail "second daemon exited nonzero"
        ACTIVE_PID=""
        ACTIVE_MNT=""
    done
    check_fsck 1
}

case_attr_cache_retention() {
    # In writeback mode the kernel refreshes each file's attributes once
    # after close (block count), so this default-mode count does not apply.
    if [[ ",${NXFS_CHECK_OPTS:-}," == *,writeback,* ]]; then
        echo "attr-cache retention: not applicable with -o writeback"
        return 0
    fi
    NXFS_FUSE_STATS=1 mount_fs "$MNT"
    python3 -I - "$MNT" <<'PY'
import os, sys, time
d = os.path.join(sys.argv[1], "st")
os.mkdir(d)
names = [os.path.join(d, f"n{i:04d}") for i in range(300)]
for n in names:
    open(n, "wb").close()
time.sleep(1.5)  # past the old one-second attribute TTL
for _ in range(2):
    for n in names:
        os.stat(n)
PY
    umount_fs
    python3 -I - "$cdir/mount.log" <<'PY'
import sys
n = {}
for line in open(sys.argv[1], encoding="utf-8", errors="replace"):
    parts = line.split()
    if len(parts) == 6 and parts[0] in ("getattr", "lookup"):
        n[parts[0]] = int(parts[1])
print(f"attr-cache retention: {n}")
# The 300 creates cost about 600 requests (a negative lookup and a parent
# getattr each). Re-stat after 1.5 s must then be served by the kernel; a
# 1 s TTL costs about 300 more lookups and stats (904 measured).
if n.get("getattr", 0) + n.get("lookup", 0) > 650:
    raise SystemExit(f"stat after 1.5 s was not served from cache: {n}")
PY
    check_fsck 1
}

case_attr_cache_coherency() {
    mount_fs "$MNT"
    python3 -I - "$MNT" <<'PY'
import os, stat, sys, time
m = sys.argv[1]
p = os.path.join(m, "f")
with open(p, "wb") as f:
    f.write(b"x" * 100)
os.stat(p)
# write through another descriptor: size and mtime
st0 = os.stat(p)
time.sleep(0.01)
fd = os.open(p, os.O_WRONLY | os.O_APPEND)
os.write(fd, b"y" * 50)
os.close(fd)
st = os.stat(p)
assert st.st_size == 150, st.st_size
assert st.st_mtime_ns > st0.st_mtime_ns, (st0.st_mtime_ns, st.st_mtime_ns)
# truncate by path while cached
os.truncate(p, 10)
assert os.stat(p).st_size == 10
# fallocate extends size
fd = os.open(p, os.O_RDWR)
os.posix_fallocate(fd, 0, 8192)
os.close(fd)
assert os.stat(p).st_size == 8192, os.stat(p).st_size
# setuid cleared by an unprivileged write
os.chmod(p, 0o4755)
assert os.stat(p).st_mode & stat.S_ISUID
if os.geteuid() != 0:
    fd = os.open(p, os.O_WRONLY)
    os.write(fd, b"z")
    os.close(fd)
    mode = os.stat(p).st_mode
    assert not mode & stat.S_ISUID, oct(mode)
# hard links
q = os.path.join(m, "g")
os.link(p, q)
assert os.stat(p).st_nlink == 2
os.unlink(q)
assert os.stat(p).st_nlink == 1
# utime and xattr ctime
os.utime(p, (1_000_000, 2_000_000))
assert os.stat(p).st_mtime == 2_000_000
c0 = os.stat(p).st_ctime_ns
time.sleep(0.01)
os.setxattr(p, "user.k", b"v")
assert os.stat(p).st_ctime_ns > c0
# copy_file_range into a cached destination
src = os.path.join(m, "src")
with open(src, "wb") as f:
    f.write(b"s" * 20000)
dst = os.path.join(m, "dst")
open(dst, "wb").close()
os.stat(dst)
a = os.open(src, os.O_RDONLY)
b = os.open(dst, os.O_WRONLY)
n = os.copy_file_range(a, b, 20000)
os.close(a); os.close(b)
assert os.stat(dst).st_size == n == 20000, (n, os.stat(dst).st_size)
# directory link count after mkdir/rmdir
d = os.path.join(m, "dd")
os.mkdir(d)
before = os.stat(d).st_nlink
os.mkdir(os.path.join(d, "s"))
assert os.stat(d).st_nlink == before + 1
os.rmdir(os.path.join(d, "s"))
assert os.stat(d).st_nlink == before
# rename keeps the inode's attributes visible under the new name
os.rename(p, os.path.join(m, "f2"))
assert os.stat(os.path.join(m, "f2")).st_size == 8192
p = os.path.join(m, "f2")
# ctime moves on link and on rename
c0 = os.stat(p).st_ctime_ns
time.sleep(0.01)
os.link(p, os.path.join(m, "h"))
c1 = os.stat(p).st_ctime_ns
assert c1 > c0, (c0, c1)
time.sleep(0.01)
os.rename(p, os.path.join(m, "f3"))
c2 = os.stat(os.path.join(m, "f3")).st_ctime_ns
assert c2 > c1, (c1, c2)
# rename over a name whose inode has another link: that inode loses one
v = os.path.join(m, "victim")
open(v, "wb").close()
os.link(v, os.path.join(m, "victim2"))
assert os.stat(os.path.join(m, "victim2")).st_nlink == 2
os.rename(os.path.join(m, "f3"), v)
assert os.stat(os.path.join(m, "victim2")).st_nlink == 1
# chmod and chown results are visible at once
os.chmod(v, 0o600)
assert stat.S_IMODE(os.stat(v).st_mode) == 0o600
PY
    umount_fs
    check_fsck 1
}

case_parallel_same_file() {
    mount_fs "$MNT" -o threads=4
    python3 -I - "$MNT" <<'PY'
import multiprocessing as mp
import os, sys

m = sys.argv[1]
same = os.path.join(m, "same")
racing = os.path.join(m, "racing")
open(same, "wb").truncate(4 * 1024 * 1024)
open(racing, "wb").close()
context = mp.get_context("fork")
start = context.Event()

def write_region(i):
    start.wait()
    data = bytes([65 + i]) * (1024 * 1024)
    fd = os.open(same, os.O_WRONLY)
    try:
        assert os.pwrite(fd, data, i * len(data)) == len(data)
        os.fsync(fd)
    finally:
        os.close(fd)

def truncate_rewrite():
    start.wait()
    fd = os.open(racing, os.O_WRONLY)
    try:
        for i in range(20):
            os.ftruncate(fd, 0)
            os.pwrite(fd, f"rewrite-{i:02d}\n".encode(), 0)
    finally:
        os.close(fd)

workers = [context.Process(target=write_region, args=(i,)) for i in range(4)]
workers.append(context.Process(target=truncate_rewrite))
for p in workers:
    p.start()
start.set()
for p in workers:
    p.join()
    assert p.exitcode == 0, p.exitcode

with open(same, "rb") as f:
    got = f.read()
assert len(got) == 4 * 1024 * 1024
for i in range(4):
    want = bytes([65 + i]) * (1024 * 1024)
    assert got[i * len(want):(i + 1) * len(want)] == want
with open(racing, "rb") as f:
    assert f.read() == b"rewrite-19\n"
PY
    umount_fs
    check_fsck 1
}

# Shared-reads: four readers (file contents, directory listings with stat)
# run beside one writer that appends and renames. Every read must match the
# seeded data, the writer's final state must be intact, fsck must be clean.
case_parallel_readers_writer() {
    mount_fs "$MNT" -o threads=4
    python3 -I - "$MNT" <<'PY'
import hashlib, multiprocessing as mp, os, sys, time

m = sys.argv[1]
N = 4
SIZE = 3 * 1024 * 1024 + 123
want = {}
for i in range(N):
    data = hashlib.sha256(f"seed-{i}".encode()).digest() * (SIZE // 32 + 1)
    data = data[:SIZE]
    with open(os.path.join(m, f"r{i}.bin"), "wb") as f:
        f.write(data)
    want[i] = hashlib.sha256(data).hexdigest()
    d = os.path.join(m, f"d{i}")
    os.mkdir(d)
    for k in range(300):
        with open(os.path.join(d, f"e{k:04d}"), "wb") as f:
            f.write(bytes([k % 251]) * (k % 97))
os.mkdir(os.path.join(m, "w"))
ctx = mp.get_context("fork")
start = ctx.Event()
DEADLINE = 4.0

def reader(i):
    start.wait()
    path = os.path.join(m, f"r{i}.bin")
    d = os.path.join(m, f"d{i}")
    end = time.time() + DEADLINE
    rounds = 0
    while time.time() < end or rounds < 3:
        fd = os.open(path, os.O_RDONLY)
        try:
            os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
            h = hashlib.sha256()
            while True:
                b = os.read(fd, 131072)
                if not b:
                    break
                h.update(b)
        finally:
            os.close(fd)
        assert h.hexdigest() == want[i], f"reader {i} round {rounds}: checksum"
        names = sorted(os.listdir(d))
        assert names == [f"e{k:04d}" for k in range(300)], f"reader {i}: listing"
        for k in (0, 7, 150, 299):
            assert os.stat(os.path.join(d, names[k])).st_size == k % 97
        rounds += 1

def writer():
    start.wait()
    log = os.path.join(m, "w", "log")
    end = time.time() + DEADLINE
    n = 0
    with open(log, "ab") as f:
        while time.time() < end:
            f.write(f"line-{n:06d}\n".encode())
            f.flush()
            a = os.path.join(m, "w", f"a{n}")
            open(a, "wb").write(b"x" * (n % 200))
            os.rename(a, os.path.join(m, "w", f"b{n}"))
            n += 1
    with open(os.path.join(m, "w", "count"), "w") as f:
        f.write(str(n))

procs = [ctx.Process(target=reader, args=(i,)) for i in range(N)]
procs.append(ctx.Process(target=writer))
for p in procs:
    p.start()
start.set()
for p in procs:
    p.join()
    assert p.exitcode == 0, p.exitcode
n = int(open(os.path.join(m, "w", "count")).read())
assert n > 0
lines = open(os.path.join(m, "w", "log"), "rb").read().splitlines()
assert lines == [f"line-{k:06d}".encode() for k in range(n)], "writer log"
names = set(os.listdir(os.path.join(m, "w")))
assert names == {"log", "count"} | {f"b{k}" for k in range(n)}, "writer names"
PY
    umount_fs
    check_fsck 1
}

# Shared-reads: under relatime, a stale atime advances exactly once when
# several readers read the file at the same time, and a later read inside
# the relatime window leaves it alone. Remounts keep the kernel's attribute
# and page caches out of the way.
case_relatime_upgrade() {
    mount_fs "$MNT"
    python3 -I - "$MNT" <<'PY'
import os, sys
m = sys.argv[1]
p = os.path.join(m, "f")
with open(p, "wb") as f:
    f.write(b"q" * 200000)
st = os.stat(p)
os.utime(p, ns=(st.st_mtime_ns - 10 * 86400 * 10**9, st.st_mtime_ns))
PY
    umount_fs
    local t0
    t0=$(date +%s)
    mount_fs "$MNT" -o threads=4
    python3 -I - "$MNT" <<'PY'
import multiprocessing as mp, os, sys
m = sys.argv[1]
p = os.path.join(m, "f")
ctx = mp.get_context("fork")
start = ctx.Event()
def rd():
    start.wait()
    with open(p, "rb") as f:
        assert f.read() == b"q" * 200000
ps = [ctx.Process(target=rd) for _ in range(4)]
for x in ps:
    x.start()
start.set()
for x in ps:
    x.join()
    assert x.exitcode == 0
PY
    umount_fs
    mount_fs "$MNT"
    local a1
    a1=$(stat -c %X "$MNT/f")
    [ "$a1" -ge "$t0" ] || fail "atime not advanced: $a1 < $t0"
    sleep 1.1
    cat "$MNT/f" >/dev/null
    umount_fs
    mount_fs "$MNT"
    local a2
    a2=$(stat -c %X "$MNT/f")
    [ "$a2" -eq "$a1" ] || fail "atime moved inside relatime window: $a1 -> $a2"
    umount_fs
    check_fsck 1
}

# Reads and listings served from the kernel's caches must still update the
# atime when policy says so (xfstests generic/003; also -o writeback, where
# written pages are already cached before the first read).
case_atime_cached_reads() {
    local mode
    for mode in relatime strictatime noatime; do
        mount_fs "$MNT" -o "$mode"
        python3 -I - "$MNT" "$mode" <<'PY'
import os, sys, time
m, mode = sys.argv[1:3]
d = os.path.join(m, "d-" + mode)
os.mkdir(d)
p = os.path.join(d, "f")
first = mode != "noatime"
again = mode == "strictatime"

def write(fill):
    fd = os.open(p, os.O_WRONLY | os.O_CREAT, 0o644)
    os.write(fd, fill * 65536)
    os.close(fd)
    time.sleep(0.05)

def step(what, path, act, want):
    a = os.stat(path).st_atime_ns
    act()
    b = os.stat(path).st_atime_ns
    if (a != b) != want:
        sys.exit(f"{mode}: {what}: atime {'not ' if want else ''}updated")
    time.sleep(0.05)

def read(fill):
    def go():
        with open(p, "rb") as f:
            assert f.read() == fill * 65536, "wrong data"
    return go

write(b"a")
step("first read", p, read(b"a"), first)
step("cached re-read", p, read(b"a"), again)
write(b"b")
step("read after overwrite", p, read(b"b"), first)
step("cached re-read after overwrite", p, read(b"b"), again)
step("first listing", d, lambda: os.listdir(d), first)
step("cached re-listing", d, lambda: os.listdir(d), again)
# A dirty page of another open file survives the cache drop.
w = os.open(p, os.O_RDWR)
os.pwrite(w, b"c" * 4096, 8192)
with open(p, "rb") as f:
    got = f.read()
assert got == b"b" * 8192 + b"c" * 4096 + b"b" * (65536 - 12288), "dirty page lost"
os.close(w)
PY
        umount_fs
    done
    check_fsck 1
}

# A file copied while another process still has it open for writing: data
# in the kernel's cache (shared memory map; plain writes with -o writeback)
# must not be reported as a hole (SEEK_DATA/SEEK_HOLE, st_blocks).
case_copy_while_writing() {
    mount_fs "$MNT"
    local n=0 how tool f c="$cdir/copy" w
    for how in write write-half-synced mmap; do
        for tool in cp "cp --sparse=always" "tar -S" seek; do
            n=$((n + 1)); f="$MNT/f$n"
            rm -rf "$c" "$cdir/ready" "$cdir/go"
            python3 -I - "$f" "$how" "$cdir" <<'PY' &
import mmap, os, sys, time
f, how, d = sys.argv[1:4]
M = 1 << 20
a, b = os.urandom(M), os.urandom(M)
fd = os.open(f, os.O_RDWR | os.O_CREAT, 0o644)
if how == "mmap":
    os.ftruncate(fd, 4 * M)
    os.stat(f)
    m = mmap.mmap(fd, 4 * M)
    m[0:M] = a
    m[3 * M:4 * M] = b
else:
    os.pwrite(fd, a, 0)
    if how == "write-half-synced":
        os.fsync(fd)
    os.pwrite(fd, b, 3 * M)
with open(d + "/want", "wb") as w:
    w.write(a + bytes(2 * M) + b)
open(d + "/ready", "w").close()
for _ in range(3000):
    if os.path.exists(d + "/go"):
        break
    time.sleep(0.01)
PY
            w=$!
            for _ in $(seq 500); do [ -e "$cdir/ready" ] && break; sleep 0.02; done
            [ -e "$cdir/ready" ] || fail "$how: writer did not start"
            case $tool in
            "tar -S")
                mkdir "$cdir/x"
                # Exit 1 is the warning "file changed as we read it" (the
                # write-back moves the mtime); the contents must be right.
                { tar -S -cf - -C "$MNT" "f$n" || [ $? -eq 1 ]; } | tar -xf - -C "$cdir/x"
                mv "$cdir/x/f$n" "$c"; rmdir "$cdir/x" ;;
            seek)
                timeout 20 python3 -I - "$f" "$c" <<'PY'
import os, sys
s = os.open(sys.argv[1], os.O_RDONLY)
n, o = os.fstat(s).st_size, 0
with open(sys.argv[2], "wb") as d:
    while o < n:
        try:
            o = os.lseek(s, o, os.SEEK_DATA)
        except OSError:
            break
        h = os.lseek(s, o, os.SEEK_HOLE)
        d.seek(o)
        d.write(os.pread(s, h - o, o))
        o = h
    d.truncate(n)
PY
                ;;
            *) timeout 20 $tool "$f" "$c" ;;
            esac
            cmp -s "$cdir/want" "$c" || fail "$how: copy with '$tool' differs from the file"
            touch "$cdir/go"
            wait "$w"
        done
    done
    umount_fs
    check_fsck 1
}

# cp over an existing file of many extents: the truncate leaves a tail for
# later, and the clone that cp asks for must not mix the two.
case_cp_over_fragmented() {
    mount_fs "$MNT"
    local t
    for t in 1 2 3 4 5 6; do
        python3 -I - "$MNT" "$cdir" "$t" <<'PY'
import os, sys
m, d, t = sys.argv[1], sys.argv[2], int(sys.argv[3])
body = os.urandom(4096 * (t * 23) + (t % 3) * 100)
for p in (f"{m}/src{t}", f"{d}/want{t}"):
    with open(p, "wb") as f:
        f.write(body)
a = os.open(f"{m}/dst{t}", os.O_RDWR | os.O_CREAT)
b = os.open(f"{m}/other{t}", os.O_RDWR | os.O_CREAT)
for i in range(300):
    os.pwrite(a, b"A" * 4096, i * 4096)
    os.pwrite(b, b"B" * 4096, i * 4096)
    if i % 50 == 0:
        os.fsync(a)
os.fsync(a)
os.fsync(b)
PY
        cp "$MNT/src$t" "$MNT/dst$t"
        cmp "$cdir/want$t" "$MNT/dst$t" || fail "copy $t is wrong"
    done
    umount_fs
    check_fsck 1
    mount_fs "$MNT"
    for t in 1 2 3 4 5 6; do
        cmp "$cdir/want$t" "$MNT/dst$t" || fail "copy $t is wrong after a remount"
    done
    umount_fs
}

# With -o writeback the kernel keeps mtime and ctime; both must be the
# same after a remount (xfstests generic/003).
case_times_survive_remount() {
    mount_fs "$MNT"
    echo aaa > "$MNT/a"
    head -c 100000 /dev/zero > "$MNT/b"
    sleep 0.05
    echo x >> "$MNT/a"
    touch -d '2020-01-01' "$MNT/c"
    echo z > "$MNT/d"
    chmod 600 "$MNT/d"
    # Written in the clock tick of their creation, some of them: the kernel
    # then sends no time of its own.
    python3 -I - "$MNT" <<'PY'
import os, sys
for i in range(40):
    f = os.open(f"{sys.argv[1]}/n{i}", os.O_CREAT | os.O_WRONLY, 0o644)
    os.write(f, b"n" * (100 + 5000 * (i % 9)))
    os.close(f)
PY
    local before after
    before=$(cd "$MNT" && stat -c '%n %y %z' a b c d n*)
    sleep 0.05
    umount_fs
    mount_fs "$MNT"
    after=$(cd "$MNT" && stat -c '%n %y %z' a b c d n*)
    [ "$before" = "$after" ] || fail "times changed over a remount: $before -> $after"
    umount_fs
    check_fsck 1
}

case_unmount_drains_pool() {
    mount_fs "$MNT" -o threads=4
    local ready="$cdir/fsync-ready"
    python3 -I - "$MNT" "$ready" <<'PY' &
import multiprocessing as mp
import os, sys

m, ready = sys.argv[1:]
def write_one(i):
    p = os.path.join(m, f"drain-{i}")
    fd = os.open(p, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)
    try:
        payload = bytes([97 + i]) * (1024 * 1024)
        assert os.write(fd, payload) == len(payload)
        os.fsync(fd)
    finally:
        os.close(fd)

context = mp.get_context("fork")
ps = [context.Process(target=write_one, args=(i,)) for i in range(4)]
for p in ps: p.start()
for p in ps: p.join()
assert all(p.exitcode == 0 for p in ps)
open(ready, "w").close()
PY
    local writer_pid=$!
    for _ in $(seq 1 2000); do
        [ -f "$ready" ] && break
        sleep 0.02
    done
    [ -f "$ready" ] || fail "writers did not all return from fsync"
    umount_fs
    wait "$writer_pid"

    mount_fs "$MNT2" -o threads=4
    python3 -I - "$MNT2" <<'PY'
import os, sys
m = sys.argv[1]
for i in range(4):
    p = os.path.join(m, f"drain-{i}")
    assert os.path.getsize(p) == 1024 * 1024
    assert open(p, "rb").read() == bytes([97 + i]) * (1024 * 1024)
PY
    umount_fs
    check_fsck 1
}

case_page_cache_retention() {
    local threads=$1
    NXFS_FUSE_STATS=1 mount_fs "$MNT" -o "threads=$threads"
    python3 -I - "$MNT" <<'PY'
import os, sys, time
p = os.path.join(sys.argv[1], "cached")
data = bytes(range(256)) * 512
with open(p, "wb") as f:
    f.write(data)
# Writeback mode stamps times from the kernel's tick clock. A read in the
# same tick as the write leaves atime equal to mtime, so relatime rightly
# sends the next read to NXFS as well.
time.sleep(0.02)
for _ in range(2):
    with open(p, "rb") as f:
        assert f.read() == data
PY
    umount_fs
    python3 -I - "$cdir/mount.log" <<'PY'
import sys
reads = None
for line in open(sys.argv[1], encoding="utf-8", errors="replace"):
    parts = line.split()
    if len(parts) == 6 and parts[0] == "read":
        reads = int(parts[1])
reads = reads or 0
print(f"page-cache retention: FUSE read requests={reads}")
# Without retention the second open reads again (2). Write-through mode
# reads once; writeback mode may serve both opens from written pages (0).
if reads > 1:
    raise SystemExit(f"second open was not served from cache: read requests={reads}")
PY
    check_fsck 1
}

case_page_cache_retention_1() { case_page_cache_retention 1; }
case_page_cache_retention_4() { case_page_cache_retention 4; }

case_page_cache_coherency() {
    local threads=$1
    mount_fs "$MNT" -o "threads=$threads"
    python3 -I - "$MNT" <<'PY'
import ctypes
import mmap
import os, sys

m = sys.argv[1]
p = os.path.join(m, "a")
old = b"old-data\n"
new = b"new-data\n"
with open(p, "wb") as f:
    f.write(old)
assert open(p, "rb").read() == old
fd = os.open(p, os.O_WRONLY)
os.pwrite(fd, new, 0)
os.close(fd)
assert open(p, "rb").read() == new, "write through another fd left stale data"

with open(p, "r+b") as f:
    mm = mmap.mmap(f.fileno(), len(new), access=mmap.ACCESS_READ)
    assert mm[:] == new
    os.pwrite(f.fileno(), old, 0)
    assert mm[:] == old, "mmap retained stale data after write"
    mm.close()

block = 4096
with open(p, "wb") as f:
    f.write(b"T" * (2 * block))
assert open(p, "rb").read() == b"T" * (2 * block)
os.truncate(p, block)
os.truncate(p, 2 * block)
assert open(p, "rb").read()[block:] == bytes(block), "truncate grow exposed stale bytes"

src = os.path.join(m, "src")
dst = os.path.join(m, "dst")
with open(src, "wb") as f:
    f.write(b"S" * (2 * block))
with open(dst, "wb") as f:
    f.write(b"D" * (2 * block))
assert open(dst, "rb").read() == b"D" * (2 * block)
sfd = os.open(src, os.O_RDONLY)
dfd = os.open(dst, os.O_WRONLY)
assert os.copy_file_range(sfd, dfd, 2 * block, offset_src=0, offset_dst=0) == 2 * block
os.close(sfd)
os.close(dfd)
assert open(dst, "rb").read() == b"S" * (2 * block), "copy_file_range left cached destination"

hole = os.path.join(m, "hole")
with open(hole, "wb") as f:
    f.write(b"H" * (3 * block))
assert open(hole, "rb").read() == b"H" * (3 * block)
fd = os.open(hole, os.O_WRONLY)
libc = ctypes.CDLL(None, use_errno=True)
mode = 0x01 | 0x02  # FALLOC_FL_KEEP_SIZE | FALLOC_FL_PUNCH_HOLE
if libc.fallocate(fd, mode, block, block) != 0:
    raise OSError(ctypes.get_errno(), "fallocate punch hole")
os.close(fd)
assert open(hole, "rb").read()[block:2 * block] == bytes(block), "punch hole left cached data"

recreate = os.path.join(m, "recreate")
with open(recreate, "wb") as f:
    f.write(b"before")
assert open(recreate, "rb").read() == b"before"
os.unlink(recreate)
with open(recreate, "wb") as f:
    f.write(b"after!")
assert open(recreate, "rb").read() == b"after!", "unlink/recreate reused stale contents"

h1 = os.path.join(m, "h1")
h2 = os.path.join(m, "h2")
with open(h1, "wb") as f:
    f.write(old)
os.link(h1, h2)
assert open(h2, "rb").read() == old
fd = os.open(h1, os.O_WRONLY)
os.pwrite(fd, new, 0)
os.close(fd)
assert open(h2, "rb").read() == new, "hard-link alias retained stale data"
PY
    umount_fs
    check_fsck 1
}

case_page_cache_coherency_1() { case_page_cache_coherency 1; }
case_page_cache_coherency_4() { case_page_cache_coherency 4; }

# An encrypted subvolume beside the plain one: only the right key mounts it,
# each mount shows its own files, and the image never holds plaintext.
case_encrypted_subvolume() {
    local marker=SECRET-c1f0e7d2
    if [ "${#UNLOCK[@]}" -eq 0 ]; then
        head -c 64 /dev/urandom > "$cdir/key"
        "$B" crypt create "$IMG" vault --key-file "$cdir/key" \
            --recovery-key-out "$cdir/recovery" >/dev/null
    fi
    UNLOCK=()
    mount_fs "$MNT"
    echo plain > "$MNT/plain"
    umount_fs

    head -c 64 /dev/urandom > "$cdir/wrong"
    if "$B" mount "$IMG" "$MNT" --unlock vault --key-file "$cdir/wrong" > "$cdir/wrong.log" 2>&1; then
        fail "mounted with a wrong key"
    fi
    grep -qi "wrong key" "$cdir/wrong.log" || fail "wrong key not reported: $(cat "$cdir/wrong.log")"
    mountpoint -q "$MNT" && fail "a mount is left after a wrong key"

    UNLOCK=(--unlock vault --key-file "$cdir/key")
    mount_fs "$MNT"
    [ ! -e "$MNT/plain" ] || fail "the encrypted mount shows the plain subvolume"
    python3 -I - "$MNT" "$marker" <<'PY'
import os, sys
mnt, marker = sys.argv[1:]
for i in range(40):
    p = os.path.join(mnt, f"{marker}-{i}")
    with open(p, "wb") as f:
        f.write((marker * 700).encode() * (i + 1))
        f.flush()
        os.fsync(f.fileno())
    os.setxattr(p, "user.note", (marker * 200).encode())
    os.symlink(marker, p + ".lnk")
for i in range(0, 40, 2):
    os.unlink(os.path.join(mnt, f"{marker}-{i}"))
PY
    "$B" subvols --mount "$MNT" > "$cdir/subvols" || fail "subvols on the encrypted mount"
    grep -q "encrypted" "$cdir/subvols" || fail "subvols does not mark it"
    if "$B" snapshot --mount "$MNT" snap > "$cdir/snap.log" 2>&1; then
        fail "a snapshot of an encrypted subvolume was not refused"
    fi
    crash_fs
    check_fsck 0
    if grep -qa "$marker" "$IMG"; then
        fail "plaintext in the image"
    fi

    mount_fs "$MNT"
    python3 -I - "$MNT" "$marker" <<'PY' || fail "contents differ after a crash"
import os, sys
mnt, marker = sys.argv[1:]
for i in range(1, 40, 2):
    p = os.path.join(mnt, f"{marker}-{i}")
    assert open(p, "rb").read() == (marker * 700).encode() * (i + 1)
PY
    umount_fs
    check_fsck 1

    UNLOCK=()
    mount_fs "$MNT"
    [ "$(ls "$MNT")" = plain ] || fail "the plain subvolume changed: $(ls "$MNT")"
    umount_fs
    check_fsck 1
}

case_writeback_cachestat() {
    mount_fs "$MNT" -o writeback
    python3 -I - "$MNT" <<'PY'
import ctypes, os, sys

class Range(ctypes.Structure):
    _fields_ = [("first", ctypes.c_longlong), ("last", ctypes.c_longlong)]

class Stats(ctypes.Structure):
    _fields_ = [(name, ctypes.c_ulonglong) for name in
                ("cache", "dirty", "writeback", "evicted", "recently_evicted")]

p = os.path.join(sys.argv[1], "cachestat")
fd = os.open(p, os.O_RDWR | os.O_CREAT | os.O_TRUNC, 0o644)
libc = ctypes.CDLL(None, use_errno=True)
def stats():
    r = Range(0, 4 * 4096)
    s = Stats()
    if libc.syscall(451, fd, ctypes.byref(r), ctypes.byref(s), 0) != 0:
        raise OSError(ctypes.get_errno(), "cachestat")
    return s.cache, s.dirty, s.writeback

os.pwrite(fd, b"W" * (4 * 4096), 0)
before = stats()
print(f"writeback cachestat before fsync: cached={before[0]} dirty={before[1]} writeback={before[2]}")
assert before == (4, 4, 0), before
os.fsync(fd)
after = stats()
print(f"writeback cachestat after fsync: cached={after[0]} dirty={after[1]} writeback={after[2]}")
assert after == (4, 0, 0), after
os.close(fd)
PY
    umount_fs
    check_fsck 1
}

# There is room for only a part of what is written through a memory map: the program is
# told (the kernel takes a short write for a whole one).
# A mapping can go on writing after the file was closed. No program hears that such
# a write is lost, so the end of the mount has to say it. The volume lies on another,
# which is full.
case_mapping_after_close() {
    mount_fs "$MNT"
    local outer=$ACTIVE_PID inner rc=0
    "$B" mkfs "$MNT/v.img" 65536 > /dev/null
    "$B" mount "$MNT/v.img" "$MNT2" > "$cdir/inner.log" 2>&1 &
    inner=$!
    for _ in $(seq 1 800); do
        mountpoint -q "$MNT2" && break
        sleep 0.05
    done
    python3 -I - "$MNT" "$MNT2" <<'PY' || rc=$?
import ctypes, os, sys
outer, m = (d + "/" for d in sys.argv[1:])
n = 8 << 20
c = ctypes.CDLL(None, use_errno=True)
c.mmap.restype = ctypes.c_void_p
c.mmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t] + [ctypes.c_int] * 3 + [ctypes.c_long]
c.munmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
fd = os.open(m + "f", os.O_RDWR | os.O_CREAT, 0o644)
os.ftruncate(fd, n)
os.fsync(fd)
p = c.mmap(None, n, 3, 1, fd, 0)  # (Python's own mmap keeps a copy of fd.)
assert p != ctypes.c_void_p(-1).value
fill = os.O_WRONLY | os.O_CREAT | os.O_DSYNC
with open(os.open(outer + "filler", fill), "wb", buffering=0) as f:
    for size in (1 << 20, 4096):
        try:
            while True: f.write(b"x" * size)
        except OSError: pass
os.close(fd)
ctypes.memset(p, 7, n)
assert c.munmap(p, n) == 0
PY
    fusermount3 -u "$MNT2" || true
    wait "$inner" && fail "the inner mount did not report the loss"
    [ "$rc" -eq 0 ] || fail "see case.log"
    ACTIVE_PID=$outer
    umount_fs
    check_fsck
}

# An fsync of a small file does not wait until a large deleted one is freed, and the
# freeing ends soon although nobody asks for it.
case_fsync_after_rm() {
    mount_fs "$MNT"
    python3 -I - "$MNT" <<'PY'
import os, random, sys, time
m, r, b = sys.argv[1] + "/", random.Random(1), os.urandom(1 << 20)
size = 96
fd = os.open(m + "big", os.O_RDWR | os.O_CREAT, 0o644)
for _ in range(size): os.write(fd, b)
os.fsync(fd)
for _ in range(20000): os.pwrite(fd, b[:4096], r.randrange(size << 8) << 12)
os.fsync(fd)
os.close(fd)
def free():
    s = os.statvfs(m)
    return s.f_bfree
before = free()
os.unlink(m + "big")
t = time.monotonic()
fd = os.open(m + "small", os.O_WRONLY | os.O_CREAT, 0o644)
os.write(fd, b"1")
os.fsync(fd)
os.close(fd)
took = time.monotonic() - t
now = free()
print(f"fsync: {took * 1000:.0f} ms, freed by then: {now - before} blocks")
assert now - before < (size << 8) * 3 // 4, "the fsync waited for the freeing"
end = time.monotonic() + 60
while free() - before < (size << 8) * 9 // 10:
    assert time.monotonic() < end, "the space did not come back"
    time.sleep(0.05)
print(f"all freed after {time.monotonic() - t:.1f} s")
PY
    umount_fs
    check_fsck
}

# Nor do other programs wait while a snapshot is made after that.
case_snapshot_after_rm() {
    [ "${#UNLOCK[@]}" -eq 0 ] || return 0 # no snapshots of encrypted ones
    mount_fs "$MNT"
    python3 -I - "$MNT" "$B" <<'PY'
import os, random, subprocess, sys, threading, time
m, r, b = sys.argv[1] + "/", random.Random(1), os.urandom(1 << 20)
size = 160
fd = os.open(m + "big", os.O_RDWR | os.O_CREAT, 0o644)
for _ in range(size): os.write(fd, b)
os.fsync(fd)
for _ in range(60000): os.pwrite(fd, b[:4096], r.randrange(size << 8) << 12)
os.fsync(fd)
os.close(fd)
waits, stop = [], False
def other():
    while not stop:
        t = time.monotonic()
        with open(m + "other", "wb", 0) as f: f.write(b"x" * 5000)
        waits.append(time.monotonic() - t)
        time.sleep(0.002)
t = threading.Thread(target=other)
os.unlink(m + "big")
t.start()
begin = time.monotonic()
s = subprocess.run([sys.argv[2], "snapshot", "--mount", m, "s1"])
took = time.monotonic() - begin
stop = True
t.join()
print(f"snapshot: {took:.2f} s, longest wait of another program: {max(waits):.2f} s")
assert s.returncode == 0, "no snapshot"
# (Shares of the time, as the machine can be busy.)
assert max(waits) < max(took / 2, 0.2), "the others waited for the freeing"
PY
    umount_fs
    check_fsck 1
}

# The same with a deleted file that a program still has open: the snapshot gets a copy of
# it, which has to go in short parts too, also with -o sync.
case_snapshot_open_deleted() {
    [ "${#UNLOCK[@]}" -eq 0 ] || return 0 # no snapshots of encrypted ones
    local over
    for over in 60000 300; do
        if [ "$over" = 300 ]; then mount_fs "$MNT" -o sync; else mount_fs "$MNT"; fi
        python3 -I - "$MNT" "$B" "$over" <<'PY'
import os, random, subprocess, sys, threading, time
m, over, r, b = sys.argv[1] + "/", int(sys.argv[3]), random.Random(1), os.urandom(1 << 20)
size = 160
def free():
    s = os.statvfs(m)
    return s.f_bfree * s.f_frsize
before = free()
fd = os.open(m + "held", os.O_RDWR | os.O_CREAT, 0o644)
for _ in range(size): os.write(fd, b)
os.unlink(m + "held")
for _ in range(over): os.pwrite(fd, b[:4096], r.randrange(size << 8) << 12)
os.fsync(fd)
waits, stop = [], False
def other():
    while not stop:
        t = time.monotonic()
        with open(m + "other", "wb", 0) as f: f.write(b"x" * 5000)
        waits.append(time.monotonic() - t)
        time.sleep(0.002)
t = threading.Thread(target=other)
t.start()
s = subprocess.run([sys.argv[2], "snapshot", "--mount", m, f"s{over}"])
time.sleep(0.05)
stop = True
t.join()
print(f"{over} overwrites: longest wait of another program: {max(waits):.2f} s")
assert s.returncode == 0, "no snapshot"
assert max(waits) < 0.5, "the others waited for the freeing"
# The file goes from the snapshot by itself, so all its space comes back.
os.close(fd)
end = time.monotonic() + 60
while free() < before - (16 << 20):
    assert time.monotonic() < end, f"{(before - free()) >> 20} MiB are still used"
    time.sleep(0.1)
PY
        umount_fs
    done
    check_fsck 1
}

case_full_volume_reports_loss() {
    mount_fs "$MNT"
    python3 -I - "$MNT" <<'PY'
import errno, mmap, os, sys
B = 4096
fd = os.open(sys.argv[1] + "/f", os.O_RDWR | os.O_CREAT)
os.ftruncate(fd, 256 * B)
os.fsync(fd)
big, off = os.open(sys.argv[1] + "/big", os.O_RDWR | os.O_CREAT), 0
for size in (256, 16, 1):
    try:
        while True:
            n = os.pwrite(big, b"b" * (B * size), off)
            os.fsync(big)
            off += n
    except OSError as e:
        assert e.errno == errno.ENOSPC, e
        os.ftruncate(big, off)
os.ftruncate(big, off - 40 * B)
os.fsync(big)
m, told = mmap.mmap(fd, 256 * B), []
m[:] = os.urandom(256 * B)
for step in (m.flush, lambda: os.fsync(fd), lambda: os.close(fd)):
    try:
        step()
    except OSError as e:
        told.append(e.errno)
print("told:", told)
assert errno.ENOSPC in told or errno.EIO in told
PY
    umount_fs
    check_fsck 1
}

# SIGTERM, Ctrl-C and a closed terminal save everything and unmount.
case_signals_save() {
    local sig p rc
    for sig in TERM INT HUP; do
        # A background job of a script ignores SIGINT: start it with the
        # default action, as a terminal does.
        python3 -I - "$cdir/mount.log" "$B" mount "$IMG" "$MNT" "${UNLOCK[@]}" \
            ${NXFS_CHECK_OPTS:+-o "$NXFS_CHECK_OPTS"} <<'PY' &
import os, signal, sys
for s in (signal.SIGINT, signal.SIGHUP, signal.SIGTERM):
    signal.signal(s, signal.SIG_DFL)
log = os.open(sys.argv[1], os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
os.dup2(log, 1)
os.dup2(log, 2)
os.execv(sys.argv[2], sys.argv[2:])
PY
        ACTIVE_PID=$!
        ACTIVE_MNT=$MNT
        for _ in $(seq 1 800); do
            mountpoint -q "$MNT" && break
            sleep 0.05
        done
        mountpoint -q "$MNT" || fail "$sig: mount failed"
        echo "$sig" > "$MNT/f-$sig"
        kill -"$sig" "$ACTIVE_PID"
        rc=0
        wait "$ACTIVE_PID" || rc=$?
        [ "$rc" -eq 0 ] || fail "$sig: exit status $rc"
        mountpoint -q "$MNT" && fail "$sig: still mounted"
        ACTIVE_PID=""
        ACTIVE_MNT=""
    done
    check_fsck 1
    mount_fs "$MNT"
    for sig in TERM INT HUP; do
        [ "$(cat "$MNT/f-$sig")" = "$sig" ] || fail "$sig: the file is not there"
    done
    umount_fs
}

# A mount that is in use is detached, saved and closed a little later.
case_signal_while_busy() {
    make_sockdir
    mount_fs "$MNT" -o "control=$SOCKDIR/socket"
    [ -S "$SOCKDIR/socket" ] || fail "no control socket"
    exec 9> "$MNT/open"
    echo busy >&9
    local rc=0
    kill -TERM "$ACTIVE_PID"
    wait "$ACTIVE_PID" || rc=$?
    exec 9>&-
    [ "$rc" -eq 0 ] || fail "exit status $rc"
    mountpoint -q "$MNT" && fail "still mounted"
    [ ! -e "$SOCKDIR/socket" ] || fail "the control socket was left"
    ACTIVE_PID=""
    ACTIVE_MNT=""
    check_fsck
    mount_fs "$MNT"
    [ "$(cat "$MNT/open")" = busy ] || fail "the open file was not saved"
    umount_fs
}

# A daemon killed while its notifier thread waits for the kernel to write
# pages back must not leave programs hanging.
case_killed_daemon_frees_clients() {
    local i client
    for i in 1 2 3 4; do
        mount_fs "$MNT"
        python3 -I - "$MNT" "$i" 2>/dev/null <<'PY' &
import mmap, os, sys
fd = os.open(sys.argv[1] + "/big", os.O_RDWR | os.O_CREAT)
n = 32 << 20
os.ftruncate(fd, n)
m = mmap.mmap(fd, n) if int(sys.argv[2]) % 2 else None
b = b"x" * (1 << 20)
while True:
    for at in range(0, n, 1 << 20):
        if m:
            m[at:at + (1 << 20)] = b
        else:
            os.pwrite(fd, b, at)
    os.lseek(fd, 0, os.SEEK_DATA)
PY
        client=$!
        sleep 1.2
        kill -9 "$ACTIVE_PID"
        for _ in $(seq 1 800); do
            kill -0 "$client" 2>/dev/null || break
            sleep 0.1
        done
        if kill -0 "$client" 2>/dev/null; then
            fail "round $i: a program still hangs 10 s after the daemon was killed"
        fi
        wait "$client" 2>/dev/null || true
        crash_fs
        check_fsck
    done
}

# As in a container without fusectl: nobody can end the connection. A forced stop
# waits until none of the daemon's threads waits for the kernel any more.
case_stop_without_fusectl() {
    local i j clients n gone
    for i in 1 2 3 4; do
        NXFS_TEST_NO_FUSECTL=1 mount_fs "$MNT"
        for _ in $(seq 1 800); do
            grep -q "WARNING.*can hang" "$cdir/mount.log" && break
            sleep 0.05
        done
        grep -q "WARNING.*can hang" "$cdir/mount.log" || fail "no warning"
        n=$(awk -v m="$MNT" '$5 == m { split($3, a, ":"); print a[2] }' /proc/self/mountinfo)
        clients=()
        for j in 1 2 3 4; do
            python3 -I - "$MNT/big$j" "$j" 2>/dev/null <<'PY' &
import mmap, os, sys
fd = os.open(sys.argv[1], os.O_RDWR | os.O_CREAT)
n = 8 << 20
os.ftruncate(fd, n)
m = mmap.mmap(fd, n) if int(sys.argv[2]) % 2 else None
b = b"x" * (1 << 18)
while True:
    for at in range(0, n, 1 << 18):
        if m:
            m[at:at + (1 << 18)] = b
        else:
            os.pwrite(fd, b, at)
        os.lseek(fd, 0, os.SEEK_DATA)
PY
            clients+=($!)
        done
        sleep 1.5
        kill -TERM "$ACTIVE_PID"
        for _ in $(seq 1 700); do
            gone=1
            for j in "$ACTIVE_PID" "${clients[@]}"; do
                kill -0 "$j" 2>/dev/null && gone=0
            done
            [ "$gone" -eq 0 ] || break
            sleep 0.1
        done
        if [ "$gone" -eq 0 ]; then
            for j in /proc/"$ACTIVE_PID"/task/*; do
                echo "$(cat "$j/comm") $(cat "$j/wchan")"
            done
            echo 1 > "/sys/fs/fuse/connections/$n/abort"
            wait "${clients[@]}" || true
            fail "round $i: something still hangs 70 s after SIGTERM"
        fi
        wait "${clients[@]}" "$ACTIVE_PID" || true
        mountpoint -q "$MNT" && fail "still mounted"
        ACTIVE_PID=""
        ACTIVE_MNT=""
        check_fsck
    done
}

# Snapshots of a mount in use while files are saved by rename.
case_snapshot_during_saves() {
    [ "${#UNLOCK[@]}" -eq 0 ] || return 0 # no snapshots of encrypted ones
    mount_fs "$MNT"
    python3 -I - "$MNT" "$cdir/stop" <<'PY' &
import os, sys
p = sys.argv[1] + "/f"
while not os.path.exists(sys.argv[2]):
    with open(p + ".t", "wb") as f:
        f.write(b"x" * 5000)
    os.rename(p + ".t", p)
PY
    local saver=$! i out bad=""
    sleep 0.3
    for i in $(seq 1 25); do
        out=$("$B" snapshot --mount "$MNT" "s$i" --read-only 2>&1) || bad="s$i: $out"
    done
    touch "$cdir/stop"
    wait "$saver" || fail "the saves failed"
    [ -z "$bad" ] || fail "$bad"
    umount_fs
    check_fsck 1
}

# A snapshot of a mounted volume holds what programs wrote before, also what
# only the page cache has; if that cannot be, there is none.
snapshot_of_page_cache() { # what --mount names, mount options
    local at=$1 client out
    shift
    [ "${#UNLOCK[@]}" -eq 0 ] || return 0 # no snapshots of encrypted ones
    mount_fs "$MNT" "$@"
    python3 -I - "$MNT" "$cdir" <<'PY' &
import mmap, os, sys, time
m, c = sys.argv[1] + "/", sys.argv[2]
def mapped(name, size):
    fd = os.open(m + name, os.O_RDWR | os.O_CREAT)
    os.ftruncate(fd, size)
    return mmap.mmap(fd, size)
def wait(name):
    for _ in range(3600):
        if os.path.exists(c + "/" + name): return
        time.sleep(0.05)
    sys.exit("no " + name)
log = os.open(m + "log", os.O_CREAT | os.O_WRONLY)
os.write(log, b"x" * 15000)
early = mapped("map", 32 << 20)
early[:] = b"y" * (32 << 20)
open(c + "/written", "w").close()
wait("taken")
late = mapped("late", 1 << 20)
with open(os.open(m + "filler", os.O_WRONLY | os.O_CREAT | os.O_DSYNC), "wb", buffering=0) as f:
    for size in (1 << 20, 4096):
        try:
            while True: f.write(b"x" * size)
        except OSError: pass
for at in range(0, 1 << 20, 4096): late[at:at + 8] = b"in cache"
open(c + "/full", "w").close()
wait("end")
PY
    client=$!
    wait_for() {
        # (The volume is filled with O_DSYNC: slow beside other jobs.)
        for _ in $(seq 1 3600); do
            [ -e "$cdir/$1" ] && return
            sleep 0.05
        done
        fail "the program did not get to: $1"
    }
    wait_for written
    "$B" snapshot --mount "$at" good || fail "no snapshot"
    touch "$cdir/taken"
    wait_for full
    out=$("$B" snapshot --mount "$at" bad 2>&1) &&
        fail "a snapshot without the changes that were lost"
    [[ "$out" == *"page cache"* ]] || fail "$out"
    "$B" subvols --mount "$at" | grep -q "bad" && fail "the snapshot is there"
    touch "$cdir/end"
    wait "$client" || true
    fusermount3 -u "$MNT"
    wait "$ACTIVE_PID" || true
    ACTIVE_PID=""
    ACTIVE_MNT=""
    "$B" set-default "$IMG" "$("$B" subvols "$IMG" | awk '$NF == "good" { print $1 }')" > /dev/null
    [ "$("$B" cat "$IMG" /log | tr -dc 'x' | wc -c)" -eq 15000 ] ||
        fail "the log is not in the snapshot"
    [ "$("$B" cat "$IMG" /map | tr -dc 'y' | wc -c)" -eq $((32 << 20)) ] ||
        fail "the mapped pages are not in the snapshot"
    check_fsck
}
case_snapshot_of_page_cache() { snapshot_of_page_cache "$MNT"; }
case_snapshot_through_socket() {
    make_sockdir
    snapshot_of_page_cache "$SOCKDIR/socket" -o "control=$SOCKDIR/socket"
}

# After a failed commit nothing is accepted that cannot be saved. The volume
# lies as a sparse image on a smaller volume, which runs full.
case_failed_commit_refuses_changes() {
    mount_fs "$MNT"
    local outer=$ACTIVE_PID inner rc=0
    "$B" mkfs "$MNT/v.img" 65536 > /dev/null
    "$B" mount "$MNT/v.img" "$MNT2" > "$cdir/inner.log" 2>&1 &
    inner=$!
    for _ in $(seq 1 800); do
        mountpoint -q "$MNT2" && break
        sleep 0.05
    done
    python3 -I - "$MNT2" "$MNT" <<'PY' || rc=$?
import errno, os, sys, time
m, outer = sys.argv[1:]
open(m + "/keep", "w").write("keep")
os.fsync(os.open(m, os.O_RDONLY))
# (A full volume makes no new files.)
fill = os.O_WRONLY | os.O_CREAT | os.O_DSYNC  # (writeback: errors at once)
filler = os.open(outer + "/filler", fill)
failed = False
try:
    with open(m + "/fill", "wb", buffering=0) as f:
        for _ in range(200):
            f.write(b"x" * (1 << 20))
        os.fsync(f.fileno())
except OSError:
    failed = True
if not failed:
    sys.exit("the outer volume did not run full")
# What is left there can be enough for a last commit: take that as well.
with open(filler, "wb", buffering=0) as f:
    try:
        while True: f.write(b"x" * 4096)
    except OSError: pass
for _ in range(200):
    try: os.utime(m + "/keep")
    except OSError: break
    time.sleep(0.1)
else:
    sys.exit("the commit did not fail")
for name, call in {
    "mkdir": lambda: os.mkdir(m + "/new"),
    "unlink": lambda: os.unlink(m + "/keep"),
    "rename": lambda: os.rename(m + "/keep", m + "/kept"),
    "create": lambda: os.close(os.open(m + "/c", os.O_CREAT | os.O_WRONLY)),
}.items():
    try:
        call()
    except OSError as e:
        assert e.errno in (errno.EIO, errno.EROFS), (name, e)
    else:
        sys.exit(name + " succeeded, but cannot be saved")
assert open(m + "/keep").read() == "keep"
PY
    fusermount3 -u "$MNT2" || true
    wait "$inner" && fail "the inner mount did not report the loss"
    [ "$rc" -eq 0 ] || fail "see case.log"
    ACTIVE_PID=$outer
    umount_fs
    check_fsck
}

# A script that replaces a snapshot by a new one of the same name: the old one
# is gone when the command returns, and other programs go on meanwhile.
case_snapshot_rotation() {
    [ "${#UNLOCK[@]}" -eq 0 ] || return 0 # no snapshots of encrypted ones
    mount_fs "$MNT"
    python3 -I - "$MNT" "$B" <<'PY'
import os, subprocess, sys, threading, time
m, nxfs = sys.argv[1], sys.argv[2]
def run(*a):
    r = subprocess.run([nxfs, *a[:1], "--mount", m, *a[1:]], capture_output=True, text=True)
    assert r.returncode == 0, (a, r.stdout, r.stderr)
for i in range(4000):
    with open(f"{m}/f{i}", "w") as f: f.write("x" * 5000)
run("snapshot", "daily")
for i in range(4000): os.unlink(f"{m}/f{i}")
worst, stop = [0.0], threading.Event()
def look():
    while not stop.is_set():
        t = time.monotonic(); os.statvfs(m); open(m + "/probe", "w").close()
        worst[0] = max(worst[0], time.monotonic() - t)
t = threading.Thread(target=look); t.start()
begin = time.monotonic()
run("delete-subvol", "daily")
took = time.monotonic() - begin
run("snapshot", "daily")
stop.set(); t.join()
print(f"snapshot-rotation: delete {took:.3f} s, longest wait of another program {worst[0]:.3f} s")
PY
    umount_fs
    check_fsck
}

# What the kernel keeps must follow what a change does on the side: set-id bits
# go when an ordinary user writes, and ".." names the parent, also after a move.
case_modes_and_parents() {
    mount_fs "$MNT"
    python3 -I - "$MNT" <<'PY'
import ctypes, errno, os, struct, sys
m = sys.argv[1] + "/"
libc = ctypes.CDLL(None, use_errno=True)
class Dirent(ctypes.Structure):
    _fields_ = [("ino", ctypes.c_uint64), ("off", ctypes.c_int64), ("len", ctypes.c_uint16),
                ("type", ctypes.c_uint8), ("name", ctypes.c_char * 256)]
libc.opendir.restype = ctypes.c_void_p
libc.readdir.argtypes = libc.closedir.argtypes = [ctypes.c_void_p]
libc.readdir.restype = ctypes.POINTER(Dirent)
def cached_mode(path):  # asks for the mode alone, which the kernel may have
    buf = ctypes.create_string_buffer(256)
    assert libc.statx(-100, path.encode(), 0, 2, buf) == 0
    return struct.unpack_from("H", buf, 28)[0] & 0o7777
def inodes(path):
    d, found = libc.opendir(path.encode()), {}
    while e := libc.readdir(d):
        found[e.contents.name.decode()] = e.contents.ino
    libc.closedir(d)
    return found
if os.geteuid() != 0:  # root keeps set-id bits
    open(m + "src", "wb").write(b"y" * 8192)
    for how in ("write", "copy", "fallocate"):
        p = m + how
        open(p, "wb").write(b"x" * 8192)
        os.chmod(p, 0o6777)
        assert cached_mode(p) == 0o6777, how
        fd = os.open(p, os.O_WRONLY)
        if how == "write": os.write(fd, b"new")
        if how == "copy": os.copy_file_range(os.open(m + "src", os.O_RDONLY), fd, 4096)
        if how == "fallocate": os.posix_fallocate(fd, 0, 16384)
        assert cached_mode(p) == 0o777, (how, oct(cached_mode(p)))
        os.close(fd)
    for call in (lambda: os.setxattr(m + "src", "system.any", b"v"),
                 lambda: os.getxattr(m + "src", "system.any"),
                 lambda: os.removexattr(m + "src", "system.any")):
        try: call()
        except OSError as e: assert e.errno == errno.EOPNOTSUPP, e
        else: sys.exit("a system attribute that is no ACL was accepted")
os.utime(m, ns=(-750_000_000, -750_000_000))
assert os.stat(m).st_mtime_ns == -750_000_000
os.makedirs(m + "a/sub")
os.mkdir(m + "b")
assert inodes(m)[".."] == os.stat(m).st_ino
for parent in ("a", "b"):
    if parent == "b":
        os.rename(m + "a/sub", m + "b/sub")
    got = inodes(m + parent + "/sub")
    assert got["."] == os.stat(m + parent + "/sub").st_ino, got
    assert got[".."] == os.stat(m + parent).st_ino, (parent, got)
PY
    umount_fs
    # Without access times nothing else makes the kernel drop a listing it has.
    mount_fs "$MNT" -o noatime
    python3 -I - "$MNT" <<'PY'
import ctypes, os, sys
m = sys.argv[1] + "/"
def parent_in_listing(path):
    libc = ctypes.CDLL(None)
    libc.opendir.restype = libc.readdir.restype = ctypes.c_void_p
    libc.readdir.argtypes = libc.closedir.argtypes = [ctypes.c_void_p]
    d, up = libc.opendir(path.encode()), None
    while e := libc.readdir(d):  # struct dirent: the name is at byte 19
        if ctypes.string_at(e + 19) == b"..": up = ctypes.c_uint64.from_address(e).value
    libc.closedir(d)
    return up
for d in ("c/one", "d/two"): os.makedirs(m + d)
for d in ("c/one", "d/two"): assert parent_in_listing(m + d) == os.stat(m + d + "/..").st_ino
os.rename(m + "c/one", m + "d/one")
assert parent_in_listing(m + "d/one") == os.stat(m + "d").st_ino, "moved"
exchange = 2
os.mkdir(m + "c/three")
assert parent_in_listing(m + "c/three") == os.stat(m + "c").st_ino
assert ctypes.CDLL(None).renameat2(-100, (m + "c/three").encode(), -100, (m + "d/two").encode(), exchange) == 0
assert parent_in_listing(m + "c/three") == os.stat(m + "c").st_ino, "exchanged"
assert parent_in_listing(m + "d/two") == os.stat(m + "d").st_ino, "exchanged"
PY
    umount_fs
    check_fsck
}

# `-o dirsync`: a directory change is on disk when the call returns, while
# written data still waits for the next commit.
case_dirsync_option() {
    local what
    for what in "mkdir" "create" "symlink" "link" "rename" "unlink" "rmdir" "mknod"; do
        rm -f "$IMG"
        make_fs "$IMG" "$blocks"
        mount_fs "$MNT" -o dirsync,commit=300
        python3 -I - "$MNT" "$what" <<'PY'
import os, sys
m, what = sys.argv[1] + "/", sys.argv[2]
open(m + "old", "w").close()
os.mkdir(m + "olddir")
os.fsync(os.open(m, os.O_RDONLY))
{
    "mkdir": lambda: os.mkdir(m + "new"),
    "create": lambda: open(m + "new", "w").write("later"),
    "symlink": lambda: os.symlink("x", m + "new"),
    "link": lambda: os.link(m + "old", m + "new"),
    "rename": lambda: os.rename(m + "old", m + "new"),
    "unlink": lambda: os.unlink(m + "old"),
    "rmdir": lambda: os.rmdir(m + "olddir"),
    "mknod": lambda: os.mkfifo(m + "new"),
}[what]()
PY
        crash_fs
        mount_fs "$MNT2"
        case "$what" in
            unlink) [ ! -e "$MNT2/old" ] || fail "unlink was lost" ;;
            rmdir) [ ! -e "$MNT2/olddir" ] || fail "rmdir was lost" ;;
            *) [ -e "$MNT2/new" ] || [ -L "$MNT2/new" ] || fail "$what was lost" ;;
        esac
        umount_fs
        check_fsck
    done
}

# What a program does through an O_SYNC handle is on disk when it returns, not
# only what it writes.
case_sync_handles() {
    mount_fs "$MNT" -o commit=300
    python3 -I - "$MNT" <<'PY'
import os, sys
m = sys.argv[1] + "/"
open(m + "src", "wb").write(b"y" * 100_000)
for name in ("copy", "room"): open(m + name, "w").close()
os.fsync(os.open(m, os.O_RDONLY))
PY
    local call
    for call in copy room; do
        python3 -I - "$MNT" "$call" <<'PY'
import os, sys
m, call = sys.argv[1] + "/", sys.argv[2]
fd = os.open(m + call, os.O_WRONLY | (os.O_SYNC if call == "copy" else os.O_DSYNC))
if call == "copy":
    assert os.copy_file_range(os.open(m + "src", os.O_RDONLY), fd, 100_000) == 100_000
else:
    os.posix_fallocate(fd, 0, 300_000)
PY
        crash_fs
        mount_fs "$MNT" -o commit=300
    done
    cmp "$MNT/src" "$MNT/copy" || fail "copy_file_range was lost"
    [ "$(stat -c %s "$MNT/room")" -eq 300000 ] || fail "fallocate was lost"
    umount_fs
    check_fsck
}

# A program that closes a file after its writes were lost hears of it, though
# it never called fsync; so does one that asks for the holes of a file whose
# mapped pages cannot be written. The volume lies on another, which is full.
case_close_reports_loss() {
    mount_fs "$MNT"
    local outer=$ACTIVE_PID inner rc=0
    "$B" mkfs "$MNT/v.img" 65536 > /dev/null
    "$B" mount "$MNT/v.img" "$MNT2" > "$cdir/inner.log" 2>&1 &
    inner=$!
    for _ in $(seq 1 800); do
        mountpoint -q "$MNT2" && break
        sleep 0.05
    done
    python3 -I - "$MNT" "$MNT2" <<'PY' || rc=$?
import errno, mmap, os, sys, time
outer, m = (d + "/" for d in sys.argv[1:])
def errno_of(call):
    try: call()
    except OSError as e: return e.errno
    return 0
open(m + "keep", "w").write("keep")
sparse = os.open(m + "sparse", os.O_RDWR | os.O_CREAT)
os.ftruncate(sparse, 1 << 20)
reader = os.open(m + "keep", os.O_RDONLY)
os.fsync(sparse)
fd = os.open(m + "late", os.O_WRONLY | os.O_CREAT, 0o644)
os.write(fd, b"x" * 100_000)
fill = os.O_WRONLY | os.O_CREAT | os.O_DSYNC  # (writeback: errors at once)
with open(os.open(outer + "filler", fill), "wb", buffering=0) as f:
    for size in (1 << 20, 4096):
        try:
            while True: f.write(b"x" * size)
        except OSError: pass
# The next commit fails; from then on a change is refused.
for _ in range(200):
    if errno_of(lambda: os.utime(m + "keep")): break
    time.sleep(0.1)
else:
    sys.exit("the commit did not fail")
closed = errno_of(lambda: os.close(fd))
assert errno_of(lambda: os.close(reader)) == 0, "close of a file only read"
mapped = mmap.mmap(sparse, 1 << 20)
mapped[8192:8200] = b"in cache"
sought = errno_of(lambda: os.lseek(sparse, 0, os.SEEK_DATA))
assert (closed, sought) == (errno.EIO, errno.EIO), ("close, lseek", closed, sought)
PY
    fusermount3 -u "$MNT2" || true
    wait "$inner" && fail "the inner mount did not report the loss"
    [ "$rc" -eq 0 ] || fail "see case.log"
    ACTIVE_PID=$outer
    umount_fs
    check_fsck
}

# Calls that behave as on ext4.
case_as_on_ext4() {
    mount_fs "$MNT"
    python3 -I - "$MNT" <<'PY' || fail "$(tail -n 1 "$cdir/case.log")"
import errno, fcntl, os, sys
m = sys.argv[1] + "/"
def call(f, *a):
    try: f(*a)
    except OSError as e: return e.errno
    return 0
def want(name, got, right):
    if got != right: sys.exit(f"{name}: {got}, not {right}")
# O_APPEND counts as it is at the time of the call.
with open(m + "from", "wb") as f: f.write(b"a" * 8192)
src = os.open(m + "from", os.O_RDONLY)
dst = os.open(m + "to", os.O_RDWR | os.O_CREAT | os.O_APPEND)
want("copy to O_APPEND", call(os.copy_file_range, src, dst, 4096, 0, 0), errno.EBADF)
fcntl.fcntl(dst, fcntl.F_SETFL, 0)
want("copy, O_APPEND cleared", call(os.copy_file_range, src, dst, 4096, 0, 0), 0)
want("the copy", open(m + "to", "rb").read(), b"a" * 4096)
fcntl.fcntl(dst, fcntl.F_SETFL, os.O_APPEND)
want("copy, O_APPEND set again", call(os.copy_file_range, src, dst, 4096, 0, 0), errno.EBADF)
want("a new user.a", call(os.setxattr, m + "to", "user.a", b"1"), 0)
want("a new x.a", call(os.setxattr, m + "to", "x.a", b"1"), errno.EOPNOTSUPP)
want("remove no user.b", call(os.removexattr, m + "to", "user.b"), errno.ENODATA)
want("remove no ACL", call(os.removexattr, m + "to", "system.posix_acl_access"), 0)
# Every chown takes the set-id bits, also one that changes nothing else.
def mode(): return os.stat(m + "to").st_mode & 0o7777
me = os.getuid()
if me != 0:
    for ids in ((-1, -1), (me, -1), (me, os.getgid())):
        os.chmod(m + "to", 0o6755)
        want("chmod", mode(), 0o6755)
        os.chown(m + "to", *ids)
        want(f"mode after chown{ids}", mode(), 0o755)
os.chmod(m + "to", 0o4755)
os.utime(m + "to")
os.setxattr(m + "to", "user.b", b"1")
want("mode after utime and setxattr", mode(), 0o4755)
PY
    umount_fs
    check_fsck
}

# Files and directories that went with a failed commit while they were open:
# every call on them is an I/O error, none says that somebody deleted them.
case_lost_files_are_io_errors() {
    mount_fs "$MNT"
    local outer=$ACTIVE_PID inner rc=0
    "$B" mkfs "$MNT/v.img" 65536 > /dev/null
    "$B" mount "$MNT/v.img" "$MNT2" -o attr_ttl=0 > "$cdir/inner.log" 2>&1 &
    inner=$!
    for _ in $(seq 1 800); do
        mountpoint -q "$MNT2" && break
        sleep 0.05
    done
    python3 -I - "$MNT2" "$MNT" <<'PY' || rc=$?
import errno, os, sys
m, outer = sys.argv[1:]
def new(i):
    os.mkdir(f"{m}/d{i}")
    # (O_RDONLY too: its close tells that the file is lost.)
    return (os.open(f"{m}/f{i}", os.O_RDWR | os.O_CREAT),
            os.open(f"{m}/r{i}", os.O_RDONLY | os.O_CREAT),
            os.open(f"{m}/d{i}", os.O_RDONLY))
def call(f, *a):
    try: f(*a)
    except OSError as e: return e.errno
    return 0
root = os.open(m, os.O_RDONLY)
old = os.open(m + "/old", os.O_RDWR | os.O_CREAT)
os.write(old, b"o" * 8192)
os.fsync(root)
reader = os.open(m + "/old", os.O_RDONLY)
made = []
fill = os.O_WRONLY | os.O_CREAT | os.O_DSYNC  # (writeback: errors at once)
with open(os.open(outer + "/filler", fill), "wb", buffering=0) as f:
    for size in (1 << 20, 4096):
        try:
            while True: f.write(b"x" * size)
        except OSError: pass
with open(m + "/fill", "wb", buffering=0) as f:
    for i in range(400):
        made.append(new(i))
        # The commit that finds no more room loses what was made since the last.
        call(f.write, b"x" * 65536)
        if i % 8 == 7 and call(os.fsync, root):
            break
    else:
        sys.exit("the outer volume did not run full")
    f.close = lambda: None
file, ro, d = made[-1]
got = {
    "fstat": call(os.fstat, file),
    "fsync": call(os.fsync, file),
    "fdatasync": call(os.fdatasync, file),
    "fsyncdir": call(os.fsync, d),
    "pwrite": call(os.pwrite, file, b"x" * 4096, 0),
    "pread": call(os.pread, reader, 4096, 0),
    "fallocate": call(os.posix_fallocate, file, 0, 4096),
    "copy_file_range": call(os.copy_file_range, old, file, 4096, 0, 0),
    "getxattr": call(os.getxattr, file, "user.a"),
    "setxattr": call(os.setxattr, file, "user.a", b"1"),
    "removexattr": call(os.removexattr, file, "user.a"),
    "listxattr": call(os.listxattr, file),
    "fchmod": call(os.fchmod, file, 0o600),
    "mkdirat": call(lambda: os.mkdir("x", dir_fd=d)),
    "close": call(os.close, file),
    "close-made-readonly": call(os.close, ro),
    "close-reader": call(os.close, reader),
}
print(got)
for name, code in got.items():
    want = 0 if name in ("pread", "close-reader") else errno.EIO
    # (posix_fallocate falls back to other calls, which fail alike.)
    if code != want:
        sys.exit(f"{name}: {code}")
PY
    fusermount3 -uz "$MNT2" || true
    wait "$inner" && fail "the inner mount did not report the loss"
    [ "$rc" -eq 0 ] || fail "$(tail -n 1 "$cdir/case.log")"
    ACTIVE_PID=$outer
    umount_fs
    check_fsck
}

# Changed pages that the volume has no room for are lost when the mount ends:
# a signal must not end in "all saved" and status 0 then.
signal_with_a_full_volume() { # what the program does last, exit status 0 or 1
    mount_fs "$MNT"
    python3 -I - "$MNT" "$cdir/ready" "$1" <<'PY' &
import mmap, os, sys, time
m = sys.argv[1] + "/"
fd = os.open(m + "sparse", os.O_RDWR | os.O_CREAT)
os.ftruncate(fd, 1 << 20)
fill = os.O_WRONLY | os.O_CREAT | os.O_DSYNC  # (writeback: errors at once)
with open(os.open(m + "filler", fill), "wb", buffering=0) as f:
    for size in (1 << 20, 4096):
        try:
            while True: f.write(b"x" * size)
        except OSError: pass
try: os.sync()
except OSError: pass
mapped = mmap.mmap(fd, 1 << 20)
for at in range(0, 1 << 20, 4096): mapped[at:at + 8] = b"in cache"
if sys.argv[3] == "is-told":
    try:
        mapped.flush()
        sys.exit("no error")
    except OSError:
        pass
    # (This one reaches the volume: the kernel has nothing more to tell.)
    try: mapped.flush()
    except OSError: pass
if sys.argv[3] == "earlier":
    os.sync()  # the kernel writes all back, and tells nobody that it failed
    time.sleep(2)
open(sys.argv[2], "w").close()
if sys.argv[3] in ("stays", "earlier"):
    time.sleep(60)
for _ in range(600):
    if not os.path.ismount(sys.argv[1]): break
    time.sleep(0.02)
PY
    local client=$! rc=0
    for _ in $(seq 1 1200); do
        [ -e "$cdir/ready" ] && break
        sleep 0.1
    done
    [ -e "$cdir/ready" ] || fail "the volume did not fill up"
    kill -TERM "$ACTIVE_PID"
    wait "$ACTIVE_PID" || rc=$?
    kill "$client" 2>/dev/null || true
    wait "$client" 2>/dev/null || true
    mountpoint -q "$MNT" && fail "still mounted"
    ACTIVE_PID=""
    ACTIVE_MNT=""
    grep -q "still in use" "$cdir/mount.log" && [[ "$1" != stays && "$1" != earlier ]] && fail "the mount stayed in use"
    [ "$rc" -eq "$2" ] || fail "exit status $rc, not $2"
    check_fsck
}
case_signal_reports_loss() { signal_with_a_full_volume stays 1; }
# The kernel tried to write the pages back shortly before the signal.
case_signal_reports_earlier_loss() { signal_with_a_full_volume earlier 1; }
# The same without a forced end: the program leaves when the mount goes.
case_signal_reports_loss_unused() { signal_with_a_full_volume leaves 1; }
# The program heard of it long before; since the signal nothing was lost.
case_signal_reports_no_old_loss() { signal_with_a_full_volume is-told 0; }

# An open directory that moves names its new parent, also after rewinddir.
case_moved_open_dir() {
    mount_fs "$MNT" -o noatime
    python3 -I - "$MNT" <<'PY'
import ctypes, os, sys
m = sys.argv[1] + "/"
libc = ctypes.CDLL(None)
libc.opendir.restype = libc.readdir.restype = ctypes.c_void_p
libc.readdir.argtypes = libc.closedir.argtypes = libc.rewinddir.argtypes = [ctypes.c_void_p]
def parent(d):
    up = None
    while e := libc.readdir(d):  # struct dirent: the name is at byte 19
        if ctypes.string_at(e + 19) == b"..": up = ctypes.c_uint64.from_address(e).value
    return up
os.makedirs(m + "a/sub")
os.mkdir(m + "b")
d = libc.opendir((m + "a/sub").encode())
assert parent(d) == os.stat(m + "a").st_ino
for to in ("b", "a", "b"):
    os.rename(m + ("a" if to == "b" else "b") + "/sub", m + to + "/sub")
    libc.rewinddir(d)
    assert parent(d) == os.stat(m + to).st_ino, "moved to " + to
libc.closedir(d)
PY
    umount_fs
    check_fsck
}

# One inode that cannot be read does not hide the other names of its directory.
case_listing_despite_damage() {
    [ "${#UNLOCK[@]}" -eq 0 ] || return 0 # looks for plain tree nodes
    mount_fs "$MNT"
    local ino
    ino=$(python3 -I - "$MNT" <<'PY'
import os, sys
d = sys.argv[1] + "/d"
os.mkdir(d)
for i in range(1000):
    with open(f"{d}/f{i}", "w") as f: f.write(str(i))
print(os.stat(d + "/f500").st_ino)
PY
    )
    umount_fs
    damage_leaves 1 0 "$ino"
    mount_fs "$MNT"
    python3 -I - "$MNT" <<'PY'
import errno, os, sys
d = sys.argv[1] + "/d"
want = {f"f{i}" for i in range(1000)}
for again in range(2):
    entries = {e.name: e for e in os.scandir(d)}
    assert set(entries) == want, len(entries)
    assert all(e.is_file(follow_symlinks=False) for e in entries.values())
bad = []
for i in range(1000):
    try:
        assert open(f"{d}/f{i}").read() == str(i)
    except OSError as e:
        assert e.errno in (errno.EIO, errno.EILSEQ), e
        bad.append(i)
print("unreadable:", bad)
assert 500 in bad and len(bad) < 100, bad
assert set(os.listdir(d)) == want
PY
    umount_fs
    grep -q "WARNING: block [0-9]*, a node of tree 256, is damaged" "$cdir/mount.log"
}

case_immutable_append() {
    mount_fs "$MNT"
    python3 -I - "$MNT" "${NXFS_CHECK_ENCRYPTED:-}" "${NXFS_CHECK_OPTS:-}" <<'PY'
import ctypes, errno, fcntl, os, shutil, stat, struct, subprocess, sys

m, enc, opts = sys.argv[1], bool(sys.argv[2]), sys.argv[3]
writeback = "writeback" in opts.split(",")

GETFLAGS, SETFLAGS = 0x80086601, 0x40086602
FSGETXATTR, FSSETXATTR = 0x801c581f, 0x401c5820
FSXATTR_LEN = 28
COMPR, IMMUTABLE, APPEND = 0x4, 0x10, 0x20
X_IMMUTABLE, X_APPEND = 0x8, 0x10
FALLOC_KEEP_SIZE, FALLOC_PUNCH_HOLE, FALLOC_ZERO_RANGE = 0x01, 0x02, 0x10
RENAME_EXCHANGE = 2

libc = ctypes.CDLL(None, use_errno=True)
falloc = libc.fallocate
falloc.argtypes = [ctypes.c_int, ctypes.c_int, ctypes.c_long, ctypes.c_long]
renameat2 = libc.renameat2
renameat2.argtypes = [ctypes.c_int, ctypes.c_char_p, ctypes.c_int, ctypes.c_char_p, ctypes.c_uint]

def p(name):
    return os.path.join(m, name)

def flags_of(fd):
    return struct.unpack("I", fcntl.ioctl(fd, GETFLAGS, bytes(4)))[0]

def xflags_of(fd):
    return struct.unpack("I", fcntl.ioctl(fd, FSGETXATTR, bytes(FSXATTR_LEN))[:4])[0]

def set_flags(fd, val):
    try:
        fcntl.ioctl(fd, SETFLAGS, struct.pack("I", val))
        return 0
    except OSError as e:
        return e.errno

def set_xflags(fd, val, extra=0):
    buf = struct.pack("II", val, extra) + bytes(FSXATTR_LEN - 8)
    try:
        fcntl.ioctl(fd, FSSETXATTR, buf)
        return 0
    except OSError as e:
        return e.errno

def call_errno(fn, *args):
    try:
        fn(*args)
        return 0
    except OSError as e:
        return e.errno

def falloc_errno(fd, mode, off, length):
    return ctypes.get_errno() if falloc(fd, mode, off, length) != 0 else 0

def exchange_errno(a, b):
    return ctypes.get_errno() if renameat2(-100, a.encode(), -100, b.encode(), RENAME_EXCHANGE) != 0 else 0

# Unprivileged checks: flags ioctls, +c preservation, EOPNOTSUPP on directories.
reg = p("reg")
with open(reg, "wb") as f:
    f.write(b"data")
fd = os.open(reg, os.O_RDONLY)
assert flags_of(fd) == 0 and xflags_of(fd) == 0
assert set_flags(fd, COMPR) == 0 and flags_of(fd) == COMPR
assert set_xflags(fd, 0) == 0 and flags_of(fd) == COMPR
assert set_flags(fd, 0x40) == errno.EOPNOTSUPP
assert set_xflags(fd, 0x1) == errno.EOPNOTSUPP
assert set_xflags(fd, 0, extra=1) == errno.EOPNOTSUPP
os.close(fd)

fifo = p("fifo")
os.mkfifo(fifo, 0o600)
ffd = os.open(fifo, os.O_RDONLY | os.O_NONBLOCK)
# Linux does not ask the file system about anything but files and directories.
assert call_errno(flags_of, ffd) == errno.ENOTTY and call_errno(xflags_of, ffd) == errno.ENOTTY
for fl in (0, COMPR, IMMUTABLE, APPEND):
    assert set_flags(ffd, fl) == errno.ENOTTY
os.close(ffd)

dfd = os.open(m, os.O_RDONLY | os.O_DIRECTORY)
assert set_flags(dfd, COMPR) == errno.EOPNOTSUPP
os.close(dfd)

if os.geteuid() != 0:
    fd = os.open(reg, os.O_RDONLY)
    assert set_flags(fd, IMMUTABLE) == errno.EPERM
    assert set_flags(fd, APPEND) == errno.EPERM
    assert set_xflags(fd, X_IMMUTABLE) == errno.EPERM
    os.close(fd)
    print("immutable-append: needs root (CAP_LINUX_IMMUTABLE) for +i/+a; skipping protected checks")
    sys.exit(0)

# Root checks: ioctls on files.
fd = os.open(reg, os.O_RDONLY)
assert set_flags(fd, COMPR | IMMUTABLE | APPEND) == 0
assert flags_of(fd) == (COMPR | IMMUTABLE | APPEND)
assert xflags_of(fd) == (X_IMMUTABLE | X_APPEND)
assert set_xflags(fd, X_IMMUTABLE) == 0
assert flags_of(fd) == (COMPR | IMMUTABLE) and xflags_of(fd) == X_IMMUTABLE
assert set_xflags(fd, 0) == 0 and flags_of(fd) == COMPR and xflags_of(fd) == 0
assert set_flags(fd, 0) == 0
os.close(fd)

if shutil.which("chattr") and shutil.which("lsattr"):
    subprocess.run(["chattr", "+i", reg], check=True)
    out = subprocess.check_output(["lsattr", reg], text=True)
    assert "i" in out.split()[0], out
    subprocess.run(["chattr", "-i", reg], check=True)

# Set up protected files and directories.
imm = p("imm_file")
with open(imm, "wb") as f:
    f.write(b"immutable")
os.setxattr(imm, "user.keep", b"1")

imm_late = p("imm_late")
rw_late = os.open(imm_late, os.O_RDWR | os.O_CREAT, 0o644)
os.pwrite(rw_late, b"before", 0)

src = p("src")
with open(src, "wb") as f:
    f.write(b"S" * 8192)
src_fd = os.open(src, os.O_RDONLY)

other = p("other")
with open(other, "wb") as f:
    f.write(b"other")

imm_dir = p("imm_dir")
os.mkdir(imm_dir)
imm_inside = os.path.join(imm_dir, "inside")
with open(imm_inside, "wb") as f:
    f.write(b"in")
os.mkdir(os.path.join(imm_dir, "sub"))

app = p("app_file")
with open(app, "wb") as f:
    f.write(b"head")
os.setxattr(app, "user.keep", b"1")
app_rw_before = os.open(app, os.O_RDWR)

app_dir = p("app_dir")
os.mkdir(app_dir)
app_inside = os.path.join(app_dir, "inside")
with open(app_inside, "wb") as f:
    f.write(b"in")
os.mkdir(os.path.join(app_dir, "sub"))
move_in = p("move_in")
with open(move_in, "wb") as f:
    f.write(b"movein")

for path, fl in ((imm, IMMUTABLE), (imm_late, IMMUTABLE), (imm_dir, IMMUTABLE),
                 (app, APPEND), (app_dir, APPEND)):
    fd = os.open(path, os.O_RDONLY)
    assert set_flags(fd, fl) == 0, path
    os.close(fd)

# Immutable file: refused operations and errnos.
assert open(imm, "rb").read() == b"immutable"
assert os.getxattr(imm, "user.keep") == b"1"
for fl in (os.O_WRONLY, os.O_RDWR, os.O_WRONLY | os.O_APPEND, os.O_RDWR | os.O_APPEND,
           os.O_RDONLY | os.O_TRUNC, os.O_WRONLY | os.O_TRUNC):
    assert call_errno(os.open, imm, fl) == errno.EPERM, hex(fl)
assert call_errno(os.truncate, imm, 0) == errno.EPERM
assert call_errno(os.chmod, imm, 0o600) == errno.EPERM
assert call_errno(os.chown, imm, 0, 0) == errno.EPERM
assert call_errno(os.chown, imm, -1, -1) == errno.EPERM
assert call_errno(os.utime, imm, (1000, 2000)) == errno.EPERM
assert call_errno(os.utime, imm, None) == errno.EPERM
assert call_errno(os.setxattr, imm, "user.new", b"v") == errno.EPERM
assert call_errno(os.removexattr, imm, "user.keep") == errno.EPERM
assert call_errno(os.removexattr, imm, "user.missing") == errno.EPERM
for fmode in (0, FALLOC_KEEP_SIZE, FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE, FALLOC_ZERO_RANGE):
    assert falloc_errno(rw_late, fmode, 0, 4096) == errno.EPERM, hex(fmode)
assert call_errno(os.copy_file_range, src_fd, rw_late, 4096, 0, 0) == errno.EPERM
assert call_errno(os.link, imm, p("imm_link")) == errno.EPERM
assert call_errno(os.unlink, imm) == errno.EPERM
assert call_errno(os.rename, imm, p("imm_moved")) == errno.EPERM
assert call_errno(os.rename, other, imm) == errno.EPERM
assert exchange_errno(other, imm) == errno.EPERM

# Late writes on fd opened before +i, fsync and close still succeed.
assert os.pwrite(rw_late, b"late", 6) == 4
os.fsync(rw_late)
os.close(rw_late)

# Immutable directory: create/remove/rename blocked, ENOENT before EPERM, inside file writable.
with open(imm_inside, "r+b") as f:
    f.write(b"IN")
assert call_errno(os.open, os.path.join(imm_dir, "new"), os.O_CREAT | os.O_WRONLY, 0o644) == errno.EPERM
assert call_errno(os.mkfifo, os.path.join(imm_dir, "fifo"), 0o600) == errno.EPERM
assert call_errno(os.mkdir, os.path.join(imm_dir, "newsub")) == errno.EPERM
assert call_errno(os.symlink, "x", os.path.join(imm_dir, "sym")) == errno.EPERM
assert call_errno(os.link, other, os.path.join(imm_dir, "hard")) == errno.EPERM
assert call_errno(os.unlink, os.path.join(imm_dir, "missing")) == errno.ENOENT
assert call_errno(os.rmdir, os.path.join(imm_dir, "missing")) == errno.ENOENT
assert call_errno(os.rename, os.path.join(imm_dir, "missing"), p("x")) == errno.ENOENT
assert call_errno(os.unlink, imm_inside) == errno.EPERM
assert call_errno(os.rmdir, os.path.join(imm_dir, "sub")) == errno.EPERM
assert call_errno(os.rename, imm_inside, p("x")) == errno.EPERM
assert call_errno(os.rename, other, os.path.join(imm_dir, "new")) == errno.EPERM
assert call_errno(os.rename, other, imm_inside) == errno.EPERM
assert exchange_errno(imm_inside, other) == errno.EPERM
assert call_errno(os.rmdir, imm_dir) == errno.EPERM
assert call_errno(os.rename, imm_dir, p("imm_dir_moved")) == errno.EPERM
assert call_errno(os.chmod, imm_dir, 0o700) == errno.EPERM
assert call_errno(os.setxattr, imm_dir, "user.d", b"1") == errno.EPERM

# Append-only file: O_APPEND write and fallocate(0/KEEP_SIZE) allowed, destructive ops refused.
afd = os.open(app, os.O_WRONLY | os.O_APPEND)
assert os.write(afd, b"tail") == 4
os.fsync(afd)
os.close(afd)
assert open(app, "rb").read() == b"headtail"
afd2 = os.open(app, os.O_RDWR | os.O_APPEND)
assert falloc_errno(afd2, 0, 0, 16) == 0
assert falloc_errno(afd2, FALLOC_KEEP_SIZE, 16, 4096) == 0
os.close(afd2)
os.chown(app, -1, -1)
if not writeback:
    os.utime(app, None)

for fl in (os.O_WRONLY, os.O_RDWR, os.O_RDONLY | os.O_TRUNC, os.O_WRONLY | os.O_APPEND | os.O_TRUNC):
    assert call_errno(os.open, app, fl) == errno.EPERM, hex(fl)
assert call_errno(os.truncate, app, 0) == errno.EPERM
assert call_errno(os.chmod, app, 0o600) == errno.EPERM
assert call_errno(os.chown, app, 0, 0) == errno.EPERM
assert call_errno(os.utime, app, (1000, 2000)) == errno.EPERM
assert call_errno(os.setxattr, app, "user.new", b"v") == errno.EPERM
assert call_errno(os.removexattr, app, "user.keep") == errno.EPERM
assert call_errno(os.removexattr, app, "user.missing") == errno.EPERM
for fmode in (FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE, FALLOC_ZERO_RANGE, FALLOC_ZERO_RANGE | FALLOC_KEEP_SIZE):
    assert falloc_errno(app_rw_before, fmode, 0, 4096) == errno.EPERM, hex(fmode)
assert call_errno(os.copy_file_range, src_fd, app_rw_before, 4096, 0, 0) == errno.EPERM
os.close(app_rw_before)
assert call_errno(os.link, app, p("app_link")) == errno.EPERM
assert call_errno(os.unlink, app) == errno.EPERM
assert call_errno(os.rename, app, p("app_moved")) == errno.EPERM
assert call_errno(os.rename, other, app) == errno.EPERM
assert exchange_errno(other, app) == errno.EPERM

# Append-only directory: creation allowed, removal/replacement refused.
os.close(os.open(os.path.join(app_dir, "created"), os.O_CREAT | os.O_WRONLY, 0o644))
os.mkfifo(os.path.join(app_dir, "fifo"), 0o600)
os.mkdir(os.path.join(app_dir, "newsub"))
os.symlink("inside", os.path.join(app_dir, "sym"))
os.link(other, os.path.join(app_dir, "hard"))
os.rename(move_in, os.path.join(app_dir, "moved_in"))

assert call_errno(os.unlink, os.path.join(app_dir, "missing")) == errno.ENOENT
assert call_errno(os.rmdir, os.path.join(app_dir, "missing")) == errno.ENOENT
assert call_errno(os.unlink, app_inside) == errno.EPERM
assert call_errno(os.rmdir, os.path.join(app_dir, "sub")) == errno.EPERM
assert call_errno(os.rename, app_inside, p("x")) == errno.EPERM
assert call_errno(os.rename, other, app_inside) == errno.EPERM
assert exchange_errno(other, app_inside) == errno.EPERM
assert call_errno(os.rmdir, app_dir) == errno.EPERM
assert call_errno(os.rename, app_dir, p("app_dir_moved")) == errno.EPERM
assert call_errno(os.chmod, app_dir, 0o700) == errno.EPERM
assert call_errno(os.utime, app_dir, (1000, 2000)) == errno.EPERM
assert call_errno(os.setxattr, app_dir, "user.d", b"1") == errno.EPERM

os.close(src_fd)
PY
    umount_fs

    if [ "$(id -u)" -eq 0 ]; then
        mount_fs "$MNT2"
        python3 -I - "$MNT2" "${NXFS_CHECK_ENCRYPTED:-}" <<'PY'
import ctypes, errno, fcntl, os, struct, sys

m, enc = sys.argv[1], bool(sys.argv[2])
GETFLAGS, SETFLAGS = 0x80086601, 0x40086602
FSGETXATTR = 0x801c581f
FSXATTR_LEN = 28
IMMUTABLE, APPEND = 0x10, 0x20
X_IMMUTABLE, X_APPEND = 0x8, 0x10
FALLOC_KEEP_SIZE, FALLOC_PUNCH_HOLE = 0x01, 0x02

libc = ctypes.CDLL(None, use_errno=True)
falloc = libc.fallocate
falloc.argtypes = [ctypes.c_int, ctypes.c_int, ctypes.c_long, ctypes.c_long]

def p(name):
    return os.path.join(m, name)

def flags_of(fd):
    return struct.unpack("I", fcntl.ioctl(fd, GETFLAGS, bytes(4)))[0]

def xflags_of(fd):
    return struct.unpack("I", fcntl.ioctl(fd, FSGETXATTR, bytes(FSXATTR_LEN))[:4])[0]

def call_errno(fn, *args):
    try:
        fn(*args)
        return 0
    except OSError as e:
        return e.errno

imm = p("imm_file")
app = p("app_file")
imm_dir = p("imm_dir")
app_dir = p("app_dir")
other = p("other")

# Flags and enforcement survive a new mount.
for path, fl, xfl in ((imm, IMMUTABLE, X_IMMUTABLE), (imm_dir, IMMUTABLE, X_IMMUTABLE),
                      (app, APPEND, X_APPEND), (app_dir, APPEND, X_APPEND)):
    fd = os.open(path, os.O_RDONLY)
    assert flags_of(fd) == fl and xflags_of(fd) == xfl, path
    os.close(fd)

assert call_errno(os.open, imm, os.O_WRONLY) == errno.EPERM
assert call_errno(os.unlink, imm) == errno.EPERM
assert call_errno(os.truncate, imm, 0) == errno.EPERM
assert call_errno(os.setxattr, imm, "user.after", b"1") == errno.EPERM
assert call_errno(os.open, os.path.join(imm_dir, "new2"), os.O_CREAT | os.O_WRONLY, 0o644) == errno.EPERM
assert call_errno(os.open, app, os.O_WRONLY) == errno.EPERM
assert call_errno(os.unlink, app) == errno.EPERM
assert call_errno(os.unlink, os.path.join(app_dir, "inside")) == errno.EPERM

# Clear -i and -a: everything works again.
for path in (imm, p("imm_late"), imm_dir, app, app_dir):
    fd = os.open(path, os.O_RDONLY)
    fcntl.ioctl(fd, SETFLAGS, struct.pack("I", 0))
    assert flags_of(fd) == 0 and xflags_of(fd) == 0
    os.close(fd)

for path in (imm, app):
    fd = os.open(path, os.O_RDWR | os.O_TRUNC)
    os.write(fd, b"cleared" * 1024)
    assert falloc(fd, FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE, 0, 4096) == 0
    if not enc:
        sfd = os.open(p("src"), os.O_RDONLY)
        assert os.copy_file_range(sfd, fd, 4096, 0, 0) == 4096
        os.close(sfd)
    os.close(fd)
    os.chmod(path, 0o600)
    os.chown(path, 0, 0)
    os.utime(path, (1000, 2000))
    os.setxattr(path, "user.after", b"ok")
    os.removexattr(path, "user.after")
    lnk = path + "_lnk"
    os.link(path, lnk)
    os.unlink(lnk)
    ren = path + "_ren"
    os.rename(path, ren)
    os.unlink(ren)

os.close(os.open(os.path.join(imm_dir, "new_after"), os.O_CREAT | os.O_WRONLY, 0o644))
os.unlink(os.path.join(imm_dir, "new_after"))
os.unlink(os.path.join(imm_dir, "inside"))
os.rmdir(os.path.join(imm_dir, "sub"))
os.rmdir(imm_dir)

os.unlink(os.path.join(app_dir, "inside"))
os.rmdir(os.path.join(app_dir, "sub"))
for name in ("created", "fifo", "sym", "hard", "moved_in"):
    os.unlink(os.path.join(app_dir, name))
os.rmdir(os.path.join(app_dir, "newsub"))
os.rmdir(app_dir)
PY
        umount_fs
    fi
    check_fsck 1
}

run_case "fsync-survives" case_fsync_survives
run_case "timer-commits" case_timer_commits
run_case "batch-is-batched" case_batch_is_batched
run_case "fsyncdir" case_fsyncdir
run_case "sync-option" case_sync_option
run_case "clean-after-umount" case_clean_after_umount
run_case "big-io" case_big_io 65536
[ -f "$S/big-io/case.log" ] && grep '^big-io appends' "$S/big-io/case.log" || true
run_case "dir-cache-retention" case_dir_cache_retention
run_case "remount-same-path" case_remount_same_path
run_case "attr-cache-retention" case_attr_cache_retention
run_case "attr-cache-coherency" case_attr_cache_coherency
run_case "readdirplus-lookups" case_readdirplus_lookups 65536
run_case "readdirplus-open-orphan" case_readdirplus_open_orphan
run_case "readdir-cache-invalidation" case_readdir_cache_invalidation
run_case "parallel-same-file" case_parallel_same_file 65536
run_case "unmount-drains-pool" case_unmount_drains_pool 65536
run_case "parallel-readers-writer" case_parallel_readers_writer 65536
run_case "relatime-upgrade" case_relatime_upgrade
run_case "atime-cached-reads" case_atime_cached_reads
run_case "copy-while-writing" case_copy_while_writing 65536
run_case "times-survive-remount" case_times_survive_remount
run_case "page-cache-retention-1" case_page_cache_retention_1
run_case "page-cache-retention-4" case_page_cache_retention_4 65536
run_case "page-cache-coherency-1" case_page_cache_coherency_1
run_case "page-cache-coherency-4" case_page_cache_coherency_4 65536
run_case "encrypted-subvolume" case_encrypted_subvolume
run_case "cp-over-fragmented" case_cp_over_fragmented
run_case "writeback-cachestat" case_writeback_cachestat
run_case "full-volume-reports-loss" case_full_volume_reports_loss 8192
run_case "signals-save" case_signals_save
run_case "signal-while-busy" case_signal_while_busy
run_case "killed-daemon-frees-clients" case_killed_daemon_frees_clients
if grep -q NXFS_TEST_NO_FUSECTL "$B"; then
    run_case "stop-without-fusectl" case_stop_without_fusectl
else
    echo "SKIP stop-without-fusectl: needs a build with the feature test-internals"
fi
run_case "snapshot-during-saves" case_snapshot_during_saves
run_case "snapshot-of-page-cache" case_snapshot_of_page_cache
run_case "snapshot-through-socket" case_snapshot_through_socket
run_case "failed-commit-refuses-changes" case_failed_commit_refuses_changes
run_case "as-on-ext4" case_as_on_ext4
run_case "lost-files-are-io-errors" case_lost_files_are_io_errors
run_case "dirsync-option" case_dirsync_option
run_case "sync-handles" case_sync_handles
run_case "close-reports-loss" case_close_reports_loss
run_case "mapping-after-close" case_mapping_after_close
run_case "fsync-after-rm" case_fsync_after_rm 65536
run_case "snapshot-after-rm" case_snapshot_after_rm 131072
run_case "snapshot-open-deleted" case_snapshot_open_deleted 131072
run_case "signal-reports-loss" case_signal_reports_loss
run_case "signal-reports-earlier-loss" case_signal_reports_earlier_loss
run_case "signal-reports-loss-unused" case_signal_reports_loss_unused
run_case "signal-reports-no-old-loss" case_signal_reports_no_old_loss
run_case "moved-open-dir" case_moved_open_dir
run_case "listing-despite-damage" case_listing_despite_damage
run_case "modes-and-parents" case_modes_and_parents
run_case "snapshot-rotation" case_snapshot_rotation 65536
run_case "immutable-append" case_immutable_append

exit "$FAILURES"
