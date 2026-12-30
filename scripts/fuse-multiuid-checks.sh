#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# Targeted FUSE multi-UID and unprivileged-compatibility checks for NXFS.
#
#   scripts/fuse-multiuid-checks.sh [--unprivileged-only] <nxfs binary (--features fuse)> <scratch dir>
#
# When executed as root (uid 0):
#   1. Verifies `--no-allow-other` mounts owner-only (default_permissions, no allow_other)
#      and rejects UID 65534 with EACCES.
#   2. Verifies default root mount includes `default_permissions,allow_other`.
#   3. Verifies UID/GID 65534 succeeds on owned paths, inherits S_ISGID parent gid/mode,
#      and receives expected EPERM / EINVAL / EACCES denials.
#   4. Drops privileges cleanly to verify unprivileged mounting works without `/etc/fuse.conf`
#      enabling `user_allow_other`.
#
# When executed as non-root with `--unprivileged-only`: runs check (4) directly and verifies
# that `--allow-other` without `/etc/fuse.conf` `user_allow_other` is not silently enabled.
set -euo pipefail

UNPRIV_ONLY=0
if [ "${1:-}" = "--unprivileged-only" ]; then
    UNPRIV_ONLY=1
    shift
fi

B=$(realpath "${1:?nxfs binary (--features fuse)}")
D=$(realpath -m "${2:?scratch dir}")
mkdir -p "$D"

mount_and_wait() {
    local img=$1 mnt=$2 log=$3
    shift 3
    mkdir -p "$mnt"
    "$B" mount "$img" "$mnt" "$@" >"$log" 2>&1 &
    MOUNT_PID=$!
    for _ in $(seq 1 800); do
        if ! kill -0 "$MOUNT_PID" 2>/dev/null; then
            cat "$log" >&2
            return 1
        fi
        if mountpoint -q "$mnt"; then
            return 0
        fi
        sleep 0.1
    done
    cat "$log" >&2
    return 1
}

unmount_clean() {
    local mnt=$1 pid=$2
    if mountpoint -q "$mnt"; then
        if [ "$(id -u)" -eq 0 ]; then
            umount "$mnt" || fusermount3 -u "$mnt" || true
        else
            fusermount3 -u "$mnt" || true
        fi
    fi
    wait "$pid" || true
}

run_unpriv_checks() {
    local udir=$1
    local uimg="$udir/unpriv.img"
    local umnt="$udir/mnt"
    local ulog="$udir/mount.log"
    rm -rf "$udir"
    mkdir -p "$umnt"

    local mpid=""
    cleanup_u() {
        cd /
        if [ -n "$mpid" ]; then
            unmount_clean "$umnt" "$mpid"
        fi
    }
    trap cleanup_u RETURN

    "$B" mkfs "$uimg" 16384 >/dev/null
    mount_and_wait "$uimg" "$umnt" "$ulog"
    mpid=$MOUNT_PID

    local opts
    opts=$(awk -v m="$umnt" '$2 == m {print $4}' /proc/mounts)
    case ",$opts," in
        *,default_permissions,*) ;;
        *) echo "FAIL unprivileged mount missing default_permissions ($opts)" >&2; return 1 ;;
    esac
    case ",$opts," in
        *,allow_other,*) echo "FAIL unprivileged mount unexpectedly enabled allow_other ($opts)" >&2; return 1 ;;
    esac
    echo "PASS unprivileged mount options: $opts"

    printf 'unpriv ok\n' > "$umnt/check.txt"
    grep -Fx 'unpriv ok' "$umnt/check.txt"
    mkdir "$umnt/dir"
    chmod 0750 "$umnt/dir"
    echo "PASS unprivileged mount read/write/chmod"

    unmount_clean "$umnt" "$mpid"
    mpid=""
    "$B" fsck "$uimg" | grep -q "0 corruption finding(s), 0 leak(s), 0 pending"
    echo "PASS unprivileged unmount + fsck"

    if ! grep -qE '^[[:space:]]*user_allow_other\b' /etc/fuse.conf 2>/dev/null; then
        local bad_log="$udir/allow-other-denied.log"
        if "$B" mount "$uimg" "$umnt" --allow-other >"$bad_log" 2>&1; then
            echo "FAIL unprivileged --allow-other succeeded without user_allow_other" >&2
            return 1
        fi
        echo "PASS unprivileged --allow-other respects /etc/fuse.conf"
    fi
}

if [ "$UNPRIV_ONLY" -eq 1 ]; then
    if [ "$(id -u)" -eq 0 ]; then
        echo "--unprivileged-only must be run as a non-root user" >&2
        exit 2
    fi
    run_unpriv_checks "$D/unpriv"
    exit 0
fi

if [ "$(id -u)" -ne 0 ]; then
    echo "Root privileges (uid 0) required for multi-UID FUSE checks; pass --unprivileged-only for non-root validation." >&2
    exit 1
fi

run_root_checks() {
    local rdir="$D/root"
    local rimg="$rdir/root.img"
    local rmnt="$rdir/mnt"
    local rlog="$rdir/mount.log"
    rm -rf "$rdir"
    mkdir -p "$rmnt"

    local mpid=""
    cleanup_r() {
        cd /
        if [ -n "$mpid" ]; then
            unmount_clean "$rmnt" "$mpid"
        fi
    }
    trap cleanup_r RETURN

    "$B" mkfs "$rimg" 16384 >/dev/null

    # 1. Verify explicit --no-allow-other keeps owner-only isolation.
    mount_and_wait "$rimg" "$rmnt" "$rlog" --no-allow-other
    mpid=$MOUNT_PID
    local opts
    opts=$(awk -v m="$rmnt" '$2 == m {print $4}' /proc/mounts)
    case ",$opts," in
        *,default_permissions,*) ;;
        *) echo "FAIL --no-allow-other missing default_permissions ($opts)" >&2; return 1 ;;
    esac
    case ",$opts," in
        *,allow_other,*) echo "FAIL --no-allow-other unexpectedly set allow_other ($opts)" >&2; return 1 ;;
    esac
    python3 -I - "$rmnt" <<'PY'
import errno, os, sys
mnt = sys.argv[1]
pid = os.fork()
if pid == 0:
    os.setgid(65534)
    os.setuid(65534)
    try:
        os.stat(mnt)
        os._exit(2)
    except OSError as e:
        os._exit(0 if e.errno == errno.EACCES else 3)
_, status = os.waitpid(pid, 0)
assert os.WIFEXITED(status) and os.WEXITSTATUS(status) == 0, f"owner-only check failed: {status}"
print("PASS --no-allow-other keeps uid 65534 denied with EACCES")
PY
    unmount_clean "$rmnt" "$mpid"
    mpid=""

    # 2. Verify default root mount enables default_permissions + allow_other and DAC semantics.
    mount_and_wait "$rimg" "$rmnt" "$rlog"
    mpid=$MOUNT_PID
    opts=$(awk -v m="$rmnt" '$2 == m {print $4}' /proc/mounts)
    case ",$opts," in
        *,default_permissions,*allow_other,*|*,allow_other,*default_permissions,*) ;;
        *) echo "FAIL default root mount options: $opts" >&2; return 1 ;;
    esac
    echo "PASS root mount options: $opts"

    python3 -I - "$rmnt" <<'PY'
import errno, os, stat, sys
mnt = sys.argv[1]

d_owned = os.path.join(mnt, "owned_65534")
os.mkdir(d_owned, 0o755)
os.chown(d_owned, 65534, 65533)

root_file = os.path.join(mnt, "root_file")
with open(root_file, "wb") as f:
    f.write(b"abc")
os.chmod(root_file, 0o644)

ro_file = os.path.join(mnt, "ro_file")
with open(ro_file, "wb") as f:
    f.write(b"ro")
os.chown(ro_file, 65534, 65534)
os.chmod(ro_file, 0o444)

priv_dir = os.path.join(mnt, "priv_dir")
os.mkdir(priv_dir, 0o755)

sgid_dir = os.path.join(mnt, "sgid_dir")
os.mkdir(sgid_dir, 0o777)
os.chown(sgid_dir, 0, 65533)
os.chmod(sgid_dir, 0o2777)

# Nobody but the owner takes the set-id bits with a chown that changes nothing.
suid_foreign = os.path.join(mnt, "suid_foreign")
suid_owned = os.path.join(mnt, "suid_owned")
for path, uid in [(suid_foreign, 65533), (suid_owned, 65534)]:
    with open(path, "wb") as f:
        f.write(b"x")
    os.chown(path, uid, 65534)
    os.chmod(path, 0o4755)

sticky_dir = os.path.join(mnt, "sticky_dir")
os.mkdir(sticky_dir, 0o777)
os.chmod(sticky_dir, 0o1777)
sticky_other = os.path.join(sticky_dir, "other")
with open(sticky_other, "wb") as f:
    f.write(b"x")
os.chown(sticky_other, 65533, 65533)

pid = os.fork()
if pid == 0:
    try:
        os.setgroups([65534])
        os.setgid(65534)
        os.setuid(65534)

        # Allowed create + chmod inside uid 65534 owned directory (chmod/05.t pattern).
        f_ok = os.path.join(d_owned, "f")
        fd = os.open(f_ok, os.O_CREAT | os.O_WRONLY, 0o644)
        os.close(fd)
        os.chmod(f_ok, 0o642)
        st = os.stat(f_ok)
        assert (st.st_uid, st.st_gid, stat.S_IMODE(st.st_mode)) == (65534, 65534, 0o642), st

        # S_ISGID inheritance through FUSE.
        sgid_f = os.path.join(sgid_dir, "child_file")
        fd = os.open(sgid_f, os.O_CREAT | os.O_WRONLY, 0o644)
        os.close(fd)
        st_f = os.stat(sgid_f)
        assert (st_f.st_uid, st_f.st_gid, stat.S_IMODE(st_f.st_mode)) == (65534, 65533, 0o644), st_f

        sgid_sub = os.path.join(sgid_dir, "child_dir")
        os.mkdir(sgid_sub, 0o755)
        st_d = os.stat(sgid_sub)
        assert (st_d.st_uid, st_d.st_gid, stat.S_IMODE(st_d.st_mode)) == (65534, 65533, 0o2755), st_d

        for path, want in [(suid_foreign, 0o4755), (suid_owned, 0o755)]:
            try:
                os.chown(path, -1, -1)
            except PermissionError:
                pass
            mode = stat.S_IMODE(os.stat(path).st_mode)
            assert mode == want, f"{path}: {oct(mode)} after chown(-1, -1)"

        # Expected EPERM / EINVAL / EACCES errnos under kernel default_permissions.
        for label, fn, want in [
            ("chmod non-owner -> EPERM", lambda: os.chmod(root_file, 0o111), (errno.EPERM,)),
            ("chown non-owner -> EPERM", lambda: os.chown(root_file, 65534, 65534), (errno.EPERM,)),
            ("utime non-owner -> EPERM", lambda: os.utime(root_file, (1_700_000_000, 1_700_000_000)), (errno.EPERM,)),
            ("ftruncate O_RDONLY -> EINVAL", lambda: (lambda fd: (os.ftruncate(fd, 1), os.close(fd)))(os.open(root_file, os.O_RDONLY)), (errno.EINVAL,)),
            ("create in root-only 0755 dir -> EACCES", lambda: os.close(os.open(os.path.join(priv_dir, "x"), os.O_CREAT | os.O_WRONLY, 0o644)), (errno.EACCES,)),
            ("open 0444 O_WRONLY -> EACCES", lambda: os.close(os.open(ro_file, os.O_WRONLY)), (errno.EACCES,)),
            ("unlink in sticky dir -> EPERM/EACCES", lambda: os.unlink(sticky_other), (errno.EPERM, errno.EACCES)),
        ]:
            try:
                fn()
                raise AssertionError(f"{label} unexpectedly succeeded")
            except OSError as e:
                assert e.errno in want, f"{label}: expected {want}, got {e.errno}"
    except Exception as exc:
        print(f"CHILD ERROR: {exc}", file=sys.stderr)
        os._exit(1)
    os._exit(0)

_, status = os.waitpid(pid, 0)
assert os.WIFEXITED(status) and os.WEXITSTATUS(status) == 0, f"multi-UID child failed: {status}"
print("PASS multi-UID create, S_ISGID inheritance, and EPERM/EINVAL/EACCES enforcement")
PY

    unmount_clean "$rmnt" "$mpid"
    mpid=""
    "$B" fsck "$rimg" | grep -q "0 corruption finding(s), 0 leak(s), 0 pending"
    echo "PASS root unmount + fsck"
}

run_root_checks

drop_uid="${SUDO_UID:-65534}"
drop_gid="${SUDO_GID:-65534}"
if [ "$drop_uid" -eq 0 ]; then
    drop_uid=65534
    drop_gid=65534
fi
mkdir -p "$D/unpriv"
chown "$drop_uid:$drop_gid" "$D/unpriv"
setpriv --reuid="$drop_uid" --regid="$drop_gid" --clear-groups \
    "$0" --unprivileged-only "$B" "$D"
