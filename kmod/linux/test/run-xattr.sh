#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# Read-only extended attribute parity test for nxfs.ko inside QEMU/KVM.
# Proves nxfs.ko exposes extended attributes read-only with the FUSE frontend's
# exact getfattr/listxattr results, plus ERANGE, ENODATA, and EROFS semantics.
# Never loads nxfs.ko on the host and never uses sudo.
#
# Usage:
#   KERNEL=/path/to/vmlinuz bash kmod/linux/test/run-xattr.sh [WORKDIR]
#
# Optional env vars:
#   NXFS_KO     Path to pre-built nxfs.ko (skips module build if set)
#   NXFS_BIN    Path to pre-built nxfs CLI binary with --features fuse
#   VM_TIMEOUT  Per-VM timeout in seconds (default: 90)
set -euo pipefail

: "${KERNEL:?set KERNEL to a bzImage of the running kernel}"
command -v setfattr >/dev/null 2>&1 || { echo "FAIL missing setfattr (install attr package)"; exit 1; }
command -v getfattr >/dev/null 2>&1 || { echo "FAIL missing getfattr (install attr package)"; exit 1; }

here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../../.." && pwd)
w=$(realpath -m "${1:-$repo/target/kmod-xattr-test}")
vm_timeout=${VM_TIMEOUT:-90}
start_ts=$(date +%s)

mkdir -p "$w/images" "$w/cases" "$w/mnt"
cd "$w"

fuse_pid=""

cleanup() {
  if mountpoint -q "$w/mnt"; then
    fusermount3 -u "$w/mnt" 2>/dev/null || fusermount3 -u -z "$w/mnt" 2>/dev/null || true
  fi
  if [ -n "${fuse_pid:-}" ]; then
    wait "$fuse_pid" 2>/dev/null || true
    fuse_pid=""
  fi
}
trap cleanup EXIT
cleanup

fuse_mount() {
  local img=$1 log=$2 mode=${3:-rw}
  local extra=()
  if [ "$mode" = "ro" ]; then
    extra=(--read-only)
  fi
  fuse_pid=""
  "$nxfs" mount "$img" "$w/mnt" "${extra[@]}" > "$log" 2>&1 < /dev/null &
  fuse_pid=$!
  for _ in $(seq 1 100); do
    if mountpoint -q "$w/mnt"; then
      return 0
    fi
    if ! kill -0 "$fuse_pid" 2>/dev/null; then
      wait "$fuse_pid" 2>/dev/null || true
      fuse_pid=""
      return 1
    fi
    sleep 0.05
  done
  kill -9 "$fuse_pid" 2>/dev/null || true
  wait "$fuse_pid" 2>/dev/null || true
  fuse_pid=""
  return 2
}

fuse_umount() {
  if mountpoint -q "$w/mnt"; then
    fusermount3 -u "$w/mnt" < /dev/null
  fi
  if [ -n "${fuse_pid:-}" ]; then
    wait "$fuse_pid" 2>/dev/null || true
    fuse_pid=""
  fi
}

# A list of names as an ordinary user sees it.
without_trusted() {
  sed -E 's/([|,])trusted\.[^,]*/\1/g; s/,+/,/g; s/\|,/|/; s/,$//; /\|$/d' "$1"
}

crashes() {
  tr -d '\r' < "$1" | grep -cE \
    'Kernel panic|BUG:|Oops|WARNING:|general protection|panicked|rcu[_a-z]* detected stalls|rcu.*stall|INFO: task .* blocked for more than|soft lockup|hard LOCKUP|Call Trace:|KASAN:|UBSAN:' \
    || true
}

# 1. Build nxfs.ko (unless supplied), nxfs CLI, xattr fixture generator, and VM helper.
if [ -n "${NXFS_KO:-}" ]; then
  ko=$(realpath "$NXFS_KO")
else
  make NXFS_FAULTS=1 -C /lib/modules/"$(uname -r)"/build M="$repo/kmod/linux/shim" modules > build-kmod.log 2>&1 \
    || { tail -30 build-kmod.log; exit 1; }
  if grep -q 'objtool' build-kmod.log; then
    grep objtool build-kmod.log | head
    echo "objtool warnings"
    exit 1
  fi
  ko="$repo/kmod/linux/shim/nxfs.ko"
fi

if [ -n "${NXFS_BIN:-}" ]; then
  nxfs=$(realpath "$NXFS_BIN")
else
  cargo build -q --release --features fuse --bin nxfs \
    --manifest-path "$repo/Cargo.toml" --target-dir "$w/target"
  nxfs="$w/target/release/nxfs"
fi

cargo build -q --release --example xattr_fixtures \
  --manifest-path "$repo/Cargo.toml" --target-dir "$w/target"
fixture_gen="$w/target/release/examples/xattr_fixtures"

"${CC:-gcc}" -O2 -Wall -Wextra -Werror -static "$here/vm-xattr-check.c" -o "$w/vm-xattr-check"

EXTRA="$w/vm-xattr-check" \
  "$here/mkinitrd.sh" "$w/xattr.cpio.gz" "$here/vm-xattr.sh" "$ko"

# 2. Build Case 1 image through the FUSE frontend using setfattr across
#    many files, directories, hard links, symlinks, and a FIFO.
rm -f "$w/images/fuse-setfattr.img"
"$nxfs" mkfs "$w/images/fuse-setfattr.img" 16384 --lz4 > /dev/null
fuse_mount "$w/images/fuse-setfattr.img" "$w/fuse-populate.log" rw \
  || { tail -20 "$w/fuse-populate.log"; echo "FAIL FUSE mount for populate"; exit 1; }

python3 - "$w/mnt" "$w/restore64k.txt" <<'PY'
import os
import subprocess
import sys

root = sys.argv[1]
restore_path = sys.argv[2]

def run(cmd):
    return subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)

def must_setfattr(path, name, hex_val=None):
    if hex_val is None:
        cmd = ["setfattr", "-h", "-n", name, "-v", "", path]
    else:
        cmd = ["setfattr", "-h", "-n", name, "-v", "0x" + hex_val, path]
    r = run(cmd)
    if r.returncode != 0:
        raise RuntimeError(f"setfattr failed on {path} {name}: {r.stderr.strip()}")

def probe_and_set(path, name, hex_val):
    r = run(["setfattr", "-h", "-n", name, "-v", "0x" + hex_val, path])
    if r.returncode != 0:
        return False
    g = run(["getfattr", "-h", "-d", "-m", "-", "--absolute-names", "-e", "hex", path])
    if g.returncode != 0 or f"{name}=0x{hex_val}" not in g.stdout:
        run(["setfattr", "-h", "-x", name, path])
        return False
    return True

def pattern_hex(length, mul, xor_v):
    return bytes(((i * mul + (i >> 8)) & 0xff) ^ xor_v for i in range(length)).hex()

# Directory hierarchy and files.
os.makedirs(os.path.join(root, "dir_a", "nested"), mode=0o755, exist_ok=True)
os.makedirs(os.path.join(root, "empty_dir"), mode=0o755, exist_ok=True)
os.makedirs(os.path.join(root, "files"), mode=0o755, exist_ok=True)
os.makedirs(os.path.join(root, "links"), mode=0o755, exist_ok=True)

sizes_path = os.path.join(root, "sizes")
with open(sizes_path, "wb") as f:
    f.write(b"xattr size boundary test file\n")

binary_path = os.path.join(root, "binary")
with open(binary_path, "wb") as f:
    f.write(b"xattr binary value test file\n")

many_path = os.path.join(root, "many_attrs")
with open(many_path, "wb") as f:
    f.write(b"many attributes file\n")

no_xattrs_path = os.path.join(root, "no_xattrs")
with open(no_xattrs_path, "wb") as f:
    f.write(b"file without extended attributes\n")

hard_a = os.path.join(root, "hard_a")
hard_b = os.path.join(root, "hard_b")
with open(hard_a, "wb") as f:
    f.write(b"hard-linked inode\n")
os.link(hard_a, hard_b)

sym_short = os.path.join(root, "links", "sym_short")
sym_long = os.path.join(root, "links", "sym_long")
sym_dangling = os.path.join(root, "links", "sym_dangling")
os.symlink("../sizes", sym_short)
os.symlink("/" + "p/" * 300 + "end", sym_long)
os.symlink("dangling-nowhere", sym_dangling)

fifo_path = os.path.join(root, "links", "fifo")
os.mkfifo(fifo_path, 0o644)

# Root and directory xattrs.
must_setfattr(root, "user.root", b"root-dir-xattr".hex())
must_setfattr(os.path.join(root, "dir_a"), "user.dir", b"dir-a".hex())
must_setfattr(os.path.join(root, "dir_a", "nested"), "user.nested", pattern_hex(4096, 13, 0x22))
must_setfattr(os.path.join(root, "empty_dir"), "user.empty_val", None)

# Size boundaries: 0 B, 1 B, 1 B NUL, 255 B, 1024 B (inline max), 1025 B (extent), 4 KiB, 4 KiB + 1.
must_setfattr(sizes_path, "user.v0", None)
must_setfattr(sizes_path, "user.v1", "42")
must_setfattr(sizes_path, "user.v1_nul", "00")
must_setfattr(sizes_path, "user.v255", pattern_hex(255, 17, 0x11))
must_setfattr(sizes_path, "user.v1024", pattern_hex(1024, 29, 0x55))
must_setfattr(sizes_path, "user.v1025", pattern_hex(1025, 31, 0xaa))
must_setfattr(sizes_path, "user.v4096", pattern_hex(4096, 53, 0x33))
must_setfattr(sizes_path, "user.v4097", pattern_hex(4097, 59, 0x77))

# 64 KiB via setfattr --restore (avoids execve MAX_ARG_STRLEN=128 KiB on hex arg).
hex64k = pattern_hex(65536, 131, 0x4e)
with open(restore_path, "w", encoding="ascii") as rf:
    rf.write(f"# file: {sizes_path}\n")
    rf.write(f"user.v65536=0x{hex64k}\n\n")
r64 = run(["setfattr", "-h", "--restore=" + restore_path])
got64 = False
if r64.returncode == 0:
    g64 = run(["getfattr", "-h", "-n", "user.v65536", "--absolute-names", "-e", "hex", sizes_path])
    if g64.returncode == 0 and f"user.v65536=0x{hex64k}" in g64.stdout:
        got64 = True
    else:
        run(["setfattr", "-h", "-x", "user.v65536", sizes_path])
print(f"FUSE-POPULATE 64k_supported={'yes' if got64 else 'no'}")

# Binary values: all 256 bytes 0x00..0xff, control chars, invalid UTF-8.
must_setfattr(binary_path, "user.all256", bytes(range(256)).hex())
must_setfattr(binary_path, "user.ctrl", b"\x00\x01\x0a\x0d\x1b\"=\\\x7f\x80\xfe\xff\x00".hex())
must_setfattr(binary_path, "user.nuls", (b"\x00" * 128).hex())

# Many attributes + max-length 255-byte attribute name.
for i in range(64):
    must_setfattr(many_path, f"user.k{i:03d}", f"val-{i:03d}".encode().hex())
max_name = "user." + ("n" * 250)
assert len(max_name) == 255
must_setfattr(many_path, max_name, b"max-name-value".hex())

# 20 regular files in files/ with varied attributes.
for i in range(1, 21):
    fp = os.path.join(root, "files", f"f{i:02d}")
    with open(fp, "wb") as f:
        f.write(f"file {i}\n".encode())
    must_setfattr(fp, "user.idx", f"{i}".encode().hex())
    if i % 3 == 0:
        must_setfattr(fp, "user.empty", None)
    if i % 5 == 0:
        must_setfattr(fp, "user.ext4k", pattern_hex(4096, 7 + i, i & 0xff))

# Hard link attributes (set via hard_a, visible on both hard_a and hard_b).
must_setfattr(hard_a, "user.shared", b"shared-inode-attr".hex())
must_setfattr(hard_a, "user.shared_bin", bytes(range(0, 256, 4)).hex())

# Probe every namespace FUSE allows on files, dirs, symlinks, and FIFO.
allowed_file_ns = ["user"]
for ns in ["system", "trusted", "security", "os2"]:
    if probe_and_set(sizes_path, f"{ns}.nxfs_probe", b"probe-ok".hex()):
        allowed_file_ns.append(ns)
        probe_and_set(sizes_path, f"{ns}.nxfs_bin", b"\x00\x7f\x80\xff".hex())
        probe_and_set(sizes_path, f"{ns}.nxfs_4k", pattern_hex(4096, 61, 0x91))
        probe_and_set(os.path.join(root, "dir_a"), f"{ns}.nxfs_dir", b"dir-ok".hex())

allowed_sym_ns = []
for ns in ["user", "system", "trusted", "security", "os2"]:
    if probe_and_set(sym_short, f"{ns}.nxfs_sym", b"sym-ok".hex()):
        allowed_sym_ns.append(ns)
        probe_and_set(sym_dangling, f"{ns}.nxfs_dangling", b"dangling-ok".hex())
        probe_and_set(sym_long, f"{ns}.nxfs_long", b"\x00sym\xff".hex())
        probe_and_set(fifo_path, f"{ns}.nxfs_fifo", b"fifo-ok".hex())

# Confirm FUSE enforces reserved nex.* write refusal (EPERM).
r_nex = run(["setfattr", "-h", "-n", "nex.sys.forbid", "-v", "0x31", sizes_path])
if r_nex.returncode == 0:
    raise RuntimeError("FUSE unexpectedly allowed setfattr on reserved nex.sys.forbid")

print(
    f"FUSE-POPULATE file_ns={','.join(allowed_file_ns)} "
    f"sym_ns={','.join(allowed_sym_ns) or 'none'} nex_write_refused=yes"
)
PY

sync
fuse_umount
"$nxfs" fsck "$w/images/fuse-setfattr.img" > "$w/fsck-fuse.log" 2>&1 \
  || { tail -20 "$w/fsck-fuse.log"; echo "FAIL fsck on fuse-setfattr.img"; exit 1; }

# 3. Generate Cases 2 and 3 via engine fixture generator and fsck them.
"$fixture_gen" --out-dir "$w/images"
for img in "$w/images/engine-readable.img" "$w/images/engine-priv-acl.img"; do
  "$nxfs" fsck "$img" > "$w/fsck-$(basename "$img").log" 2>&1 \
    || { tail -20 "$w/fsck-$(basename "$img").log"; echo "FAIL fsck on $img"; exit 1; }
done

# 4. Build plan.tsv (always read via fd 3 so QEMU can never consume it).
cat > "$w/plan.tsv" <<EOF
01-fuse-setfattr	$w/images/fuse-setfattr.img	fuse_parity	-	-	FUSE setfattr image (allowed namespaces, 0B..64KiB, binary, files/dirs/symlinks)
02-engine-readable-ns	$w/images/engine-readable.img	fuse_parity	$w/images/engine-readable.expected.txt	$w/images/engine-readable.expected-list.txt	engine image with user.*, security.*, system.*, nex.* across files/dirs/symlinks/FIFO
03-engine-priv-acl	$w/images/engine-priv-acl.img	vm_priv_parity	$w/images/engine-priv-acl.expected.txt	$w/images/engine-priv-acl.expected-list.txt	engine image with trusted.* and raw system.posix_acl_* pass-through in VM
EOF

total=$(wc -l < "$w/plan.tsv")
if [ "$total" -eq 0 ]; then
  echo "FAIL planned 0 cases"
  exit 1
fi

echo "=== Running $total xattr parity cases (timeout=${vm_timeout}s/vm) ==="

pass=0
fail=0

while IFS=$'\t' read -r -u 3 cid cimg cmode cexp_dump cexp_list cdesc; do
  cdir="$w/cases/$cid"
  mkdir -p "$cdir"
  reasons=()

  sha_before=$(sha256sum "$cimg" < /dev/null | awk '{print $1}')

  # A. Host FUSE read-only mount + getfattr dump + list capture.
  if ! fuse_mount "$cimg" "$cdir/fuse.log" ro; then
    reasons+=("fuse-mount-failed")
  else
    if ! "$w/vm-xattr-check" list "$w/mnt" /mnt/n > "$cdir/fuse-list.txt" 2> "$cdir/fuse-list.err" < /dev/null; then
      reasons+=("fuse-list-failed")
    fi

    if [ "$cmode" = "fuse_parity" ]; then
      set +e
      find "$w/mnt" -print0 < /dev/null | LC_ALL=C sort -z \
        | xargs -0 getfattr -h -d -m - --absolute-names -e hex 2> "$cdir/fuse-getfattr.err" \
        | python3 -c '
import sys
old = "# file: " + sys.argv[1]
new = "# file: /mnt/n"
for line in sys.stdin:
    if line.startswith(old) and (len(line) == len(old) + 1 or line[len(old)] == "/"):
        line = new + line[len(old):]
    sys.stdout.write(line)
' "$w/mnt" > "$cdir/fuse-getfattr.txt"
      gf_rc=$?
      set -e
      if [ "$gf_rc" -ne 0 ] || [ ! -s "$cdir/fuse-getfattr.txt" ]; then
        reasons+=("fuse-getfattr-failed(rc=${gf_rc})")
      fi

      if ! "$w/vm-xattr-check" dump "$w/mnt" /mnt/n > "$cdir/fuse-c-dump.txt" 2> "$cdir/fuse-c-dump.err" < /dev/null; then
        reasons+=("fuse-c-dump-failed")
      elif [ -s "$cdir/fuse-getfattr.txt" ] && ! diff -u "$cdir/fuse-getfattr.txt" "$cdir/fuse-c-dump.txt" > "$cdir/fuse-tool.diff"; then
        reasons+=("fuse-getfattr-vs-cdump-diff($(wc -l < "$cdir/fuse-tool.diff")L)")
      fi

      if [ "$cexp_dump" != "-" ] && ! diff -u "$cexp_dump" "$cdir/fuse-getfattr.txt" > "$cdir/fuse-exp.diff"; then
        reasons+=("fuse-vs-expected-dump-diff($(wc -l < "$cdir/fuse-exp.diff")L)")
      fi
    fi

    # This is an ordinary user, who does not see trusted.* names.
    if [ "$cexp_list" != "-" ] && ! without_trusted "$cexp_list" \
      | diff -u - "$cdir/fuse-list.txt" > "$cdir/fuse-list.diff"; then
      reasons+=("fuse-vs-expected-list-diff($(wc -l < "$cdir/fuse-list.diff")L)")
    fi

    fuse_umount
  fi

  sha_after_host=$(sha256sum "$cimg" < /dev/null | awk '{print $1}')
  if [ "$sha_before" != "$sha_after_host" ]; then
    reasons+=("host-ro-modified-image")
  fi

  # B. QEMU VM mount with nxfs.ko read-only + dump + list + verify + umount + rmmod.
  set +e
  # stdin from /dev/null: QEMU must never consume plan.tsv.
  RO=on VM_TIMEOUT="$vm_timeout" "$here/runvm.sh" "$w/xattr.cpio.gz" "$cimg" \
    > "$cdir/vm.log" 2>&1 < /dev/null
  vm_rc=$?
  set -e
  tr -d '\r' < "$cdir/vm.log" > "$cdir/vm.clean.log"

  [ "$vm_rc" -eq 124 ] && reasons+=("vm-timeout(${vm_timeout}s)")
  ncrash=$(crashes "$cdir/vm.clean.log")
  [ "$ncrash" != 0 ] && reasons+=("kernel-crash(${ncrash})")
  grep -q 'INSMOD-FAIL' "$cdir/vm.clean.log" && reasons+=("insmod-fail")
  grep -q '^MOUNT-OK$' "$cdir/vm.clean.log" || reasons+=("no-mount-ok")
  grep -q '^DUMP-EXIT 0$' "$cdir/vm.clean.log" || reasons+=("vm-dump-nonzero")
  grep -q '^LIST-EXIT 0$' "$cdir/vm.clean.log" || reasons+=("vm-list-nonzero")
  grep -q '^USER-LIST-EXIT 0$' "$cdir/vm.clean.log" || reasons+=("vm-user-list-nonzero")
  grep -q '^VERIFY-EXIT 0$' "$cdir/vm.clean.log" || reasons+=("vm-verify-nonzero")
  grep -q '^UMOUNT-OK$' "$cdir/vm.clean.log" || reasons+=("no-umount-ok")
  grep -q '^RMMOD-OK$' "$cdir/vm.clean.log" || reasons+=("no-rmmod-ok")

  verify_line=$(grep '^VERIFY-SUMMARY ' "$cdir/vm.clean.log" | tail -n 1 || true)
  if ! echo "$verify_line" | grep -q 'failures=0$'; then
    reasons+=("verify-summary-failed")
  fi

  sed -n '/^=== XATTR DUMP BEGIN$/,/^=== XATTR DUMP END$/p' "$cdir/vm.clean.log" \
    | sed '1d;$d' > "$cdir/vm-dump.txt"
  sed -n '/^=== XATTR LIST BEGIN$/,/^=== XATTR LIST END$/p' "$cdir/vm.clean.log" \
    | sed '1d;$d' > "$cdir/vm-list.txt"
  sed -n '/^=== XATTR USER LIST BEGIN$/,/^=== XATTR USER LIST END$/p' "$cdir/vm.clean.log" \
    | sed '1d;$d' > "$cdir/vm-user-list.txt"

  if [ ! -s "$cdir/vm-dump.txt" ]; then
    reasons+=("empty-vm-dump")
  fi

  # C. Parity assertions: listxattr as an ordinary user across all cases, for the
  #    administrator all expected names, full getfattr dump parity.
  if [ -f "$cdir/fuse-list.txt" ] && ! diff -u "$cdir/fuse-list.txt" "$cdir/vm-user-list.txt" > "$cdir/list.diff"; then
    reasons+=("list-diff($(wc -l < "$cdir/list.diff")L)")
  fi
  all="$cdir/fuse-list.txt"
  [ "$cexp_list" = "-" ] || all="$cexp_list"
  if [ -f "$all" ] && ! diff -u "$all" "$cdir/vm-list.txt" > "$cdir/admin-list.diff"; then
    reasons+=("admin-list-diff($(wc -l < "$cdir/admin-list.diff")L)")
  fi

  if [ "$cmode" = "fuse_parity" ]; then
    if [ -f "$cdir/fuse-getfattr.txt" ] && ! diff -u "$cdir/fuse-getfattr.txt" "$cdir/vm-dump.txt" > "$cdir/dump.diff"; then
      reasons+=("dump-diff($(wc -l < "$cdir/dump.diff")L)")
    fi
  elif [ "$cmode" = "vm_priv_parity" ]; then
    if ! diff -u "$cexp_dump" "$cdir/vm-dump.txt" > "$cdir/dump.diff"; then
      reasons+=("priv-dump-diff($(wc -l < "$cdir/dump.diff")L)")
    fi
  else
    reasons+=("unknown-mode(${cmode})")
  fi

  sha_after_vm=$(sha256sum "$cimg" < /dev/null | awk '{print $1}')
  if [ "$sha_before" != "$sha_after_vm" ]; then
    reasons+=("vm-modified-image")
  fi

  if [ "${#reasons[@]}" -ne 0 ]; then
    fail=$((fail + 1))
    echo "FAIL ${cid}: ${reasons[*]} | ${cdesc}"
  else
    pass=$((pass + 1))
    nfiles=$(grep -c '^# file: ' "$cdir/vm-dump.txt" || true)
    echo "PASS ${cid}: files=${nfiles} ${verify_line}"
  fi
done 3< "$w/plan.tsv"

elapsed=$(( $(date +%s) - start_ts ))
ran=$((pass + fail))
echo "=== Read-only xattr parity: ${pass}/${total} passed, ${fail} failed (${elapsed}s) ==="
if [ "$total" -eq 0 ] || [ "$ran" -ne "$total" ]; then
  echo "FAIL ran ${ran} of ${total} planned cases"
  exit 1
fi
[ "$fail" -eq 0 ]
