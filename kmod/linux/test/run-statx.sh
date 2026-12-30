#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# POSIX ACL permission enforcement and statx() field parity test for nxfs.ko
# inside QEMU/KVM. Never loads nxfs.ko on the host and never uses sudo.
#
# Usage:
#   KERNEL=/path/to/vmlinuz bash kmod/linux/test/run-statx.sh [WORKDIR]
#
# Optional env vars:
#   NXFS_KO           Path to pre-built nxfs.ko (skips module build if set)
#   NXFS_BIN          Path to pre-built nxfs CLI binary with --features fuse
#   POPULATE_IMG      Path to an existing populate.sh image (e.g. ref.img)
#   XATTR_IMAGES_DIR  Directory containing xattr images from run-xattr.sh
#   VM_TIMEOUT        Per-VM timeout in seconds (default: 90)
set -euo pipefail

: "${KERNEL:?set KERNEL to a bzImage of the running kernel}"

here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../../.." && pwd)
w=$(realpath -m "${1:-$repo/target/kmod-statx-test}")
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

crashes() {
  tr -d '\r' < "$1" | grep -cE \
    'Kernel panic|BUG:|Oops|WARNING:|general protection|panicked|rcu[_a-z]* detected stalls|rcu.*stall|INFO: task .* blocked for more than|soft lockup|hard LOCKUP|Call Trace:|KASAN:|UBSAN:' \
    || true
}

# 1. Build nxfs.ko (unless supplied), nxfs CLI, fixture generators, and C helper.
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

cargo build -q --release --example acl_statx_fixtures \
  --manifest-path "$repo/Cargo.toml" --target-dir "$w/target"
acl_gen="$w/target/release/examples/acl_statx_fixtures"

"${CC:-gcc}" -O2 -Wall -Wextra -Werror -static \
  "$here/vm-statx-acl-check.c" -o "$w/vm-statx-acl-check"

# 2. Prepare images: populate.sh image, xattr images, and ACL + extended statx image.
if [ -n "${POPULATE_IMG:-}" ] && [ -f "$POPULATE_IMG" ]; then
  pop_img=$(realpath "$POPULATE_IMG")
else
  pop_img="$w/images/populate.img"
  rm -f "$pop_img"
  "$nxfs" mkfs "$pop_img" 131072 --lz4 > /dev/null
  fuse_mount "$pop_img" "$w/fuse-populate.log" rw \
    || { tail -20 "$w/fuse-populate.log"; echo "FAIL FUSE mount for populate.sh"; exit 1; }
  "$here/populate.sh" "$w/mnt" "$repo"
  sync
  fuse_umount
  "$nxfs" fsck "$pop_img" > "$w/fsck-populate.log" 2>&1 \
    || { tail -20 "$w/fsck-populate.log"; echo "FAIL fsck populate.img"; exit 1; }
fi

xattr_read_img=""
xattr_priv_img=""
xattr_fuse_img=""
if [ -n "${XATTR_IMAGES_DIR:-}" ]; then
  [ -f "$XATTR_IMAGES_DIR/engine-readable.img" ] && xattr_read_img=$(realpath "$XATTR_IMAGES_DIR/engine-readable.img")
  [ -f "$XATTR_IMAGES_DIR/engine-priv-acl.img" ] && xattr_priv_img=$(realpath "$XATTR_IMAGES_DIR/engine-priv-acl.img")
  [ -f "$XATTR_IMAGES_DIR/fuse-setfattr.img" ] && xattr_fuse_img=$(realpath "$XATTR_IMAGES_DIR/fuse-setfattr.img")
fi

if [ -z "$xattr_read_img" ] || [ -z "$xattr_priv_img" ]; then
  cargo build -q --release --example xattr_fixtures \
    --manifest-path "$repo/Cargo.toml" --target-dir "$w/target"
  "$w/target/release/examples/xattr_fixtures" --out-dir "$w/images"
  xattr_read_img="$w/images/engine-readable.img"
  xattr_priv_img="$w/images/engine-priv-acl.img"
  for img in "$xattr_read_img" "$xattr_priv_img"; do
    "$nxfs" fsck "$img" > "$w/fsck-$(basename "$img").log" 2>&1 \
      || { tail -20 "$w/fsck-$(basename "$img").log"; echo "FAIL fsck $img"; exit 1; }
  done
fi

if [ -z "$xattr_fuse_img" ] && command -v setfattr >/dev/null 2>&1; then
  xattr_fuse_img="$w/images/fuse-setfattr-standalone.img"
  rm -f "$xattr_fuse_img"
  "$nxfs" mkfs "$xattr_fuse_img" 8192 --lz4 > /dev/null
  fuse_mount "$xattr_fuse_img" "$w/fuse-xattr-pop.log" rw \
    || { tail -20 "$w/fuse-xattr-pop.log"; echo "FAIL FUSE mount for xattr standalone"; exit 1; }
  mkdir -p "$w/mnt/d"
  printf 'xattr-statx\n' > "$w/mnt/d/f"
  ln "$w/mnt/d/f" "$w/mnt/d/f_hard"
  ln -s f "$w/mnt/d/f_sym"
  mkfifo "$w/mnt/d/f_fifo"
  setfattr -n user.k -v v "$w/mnt/d/f"
  sync
  fuse_umount
  "$nxfs" fsck "$xattr_fuse_img" > "$w/fsck-xattr-standalone.log" 2>&1 \
    || { tail -20 "$w/fsck-xattr-standalone.log"; echo "FAIL fsck $xattr_fuse_img"; exit 1; }
fi

# Generate the engine ACL + extended statx fixture (tailored to host uid/gid too).
host_uid=$(id -u)
host_gid=$(id -g)
host_groups=$(id -G | tr ' ' ',')
"$acl_gen" generate --out-dir "$w/images" \
  --host-uid "$host_uid" --host-gid "$host_gid" --host-groups "$host_groups"
"$nxfs" fsck "$w/images/acl-statx.img" > "$w/fsck-acl-statx.log" 2>&1 \
  || { tail -20 "$w/fsck-acl-statx.log"; echo "FAIL fsck acl-statx.img"; exit 1; }

# 3. Probe whether FUSE allows setfacl on a writable mount (it is expected to
#    return EOPNOTSUPP while src/main.rs does not negotiate FUSE_POSIX_ACL).
fuse_setfacl_img=""
extra_initrd="$w/vm-statx-acl-check $w/images/acl-statx.targets.tsv $w/images/acl-statx.personas.tsv $w/images/acl-statx.expected-default-acl.tsv"

if command -v setfacl >/dev/null 2>&1 && command -v getfacl >/dev/null 2>&1; then
  probe_img="$w/images/fuse-setfacl.img"
  rm -f "$probe_img"
  "$nxfs" mkfs "$probe_img" 4096 --lz4 > /dev/null
  if fuse_mount "$probe_img" "$w/fuse-setfacl-probe.log" rw; then
    mkdir -p "$w/mnt/fuse_acl/d_acl"
    printf 'fuse setfacl test\n' > "$w/mnt/fuse_acl/f_acl"
    chmod 0600 "$w/mnt/fuse_acl/f_acl"
    chmod 0700 "$w/mnt/fuse_acl/d_acl"
    printf 'probe\n' > "$w/mnt/fuse_acl/d_acl/probe"
    set +e
    sf_err=$(setfacl -m u:20001:r-- "$w/mnt/fuse_acl/f_acl" 2>&1)
    sf_rc=$?
    set -e
    if [ "$sf_rc" -eq 0 ] && getfacl -n "$w/mnt/fuse_acl/f_acl" 2>/dev/null | grep -q '^user:20001:r--'; then
      setfacl -m u:20001:r-x "$w/mnt/fuse_acl/d_acl"
      sync
      # Linux consults an ACL only when the mode's group bits are non-zero
      # (they must mirror the ACL mask). The FUSE frontend does not negotiate
      # FUSE_POSIX_ACL, so setfacl stores the ACL without updating the mode;
      # the expectation follows whatever mode FUSE actually left.
      f_g=$(( ( $(stat -c '%#a' "$w/mnt/fuse_acl/f_acl") >> 3 ) & 7 ))
      d_g=$(( ( $(stat -c '%#a' "$w/mnt/fuse_acl/d_acl") >> 3 ) & 7 ))
      f_acl_u=DENY; [ "$f_g" -ne 0 ] && f_acl_u=ALLOW
      d_acl_u=DENY; [ "$d_g" -ne 0 ] && d_acl_u=ALLOW
      echo "FUSE-SETFACL mode_group_bits file=$f_g dir=$d_g (0 = FUSE did not sync mode with ACL mask)"
      fuse_umount
      "$nxfs" fsck "$probe_img" > "$w/fsck-fuse-setfacl.log" 2>&1 \
        || { tail -20 "$w/fsck-fuse-setfacl.log"; echo "FAIL fsck fuse-setfacl.img"; exit 1; }
      fuse_setfacl_img="$probe_img"
      cat > "$w/images/fuse-setfacl.targets.tsv" <<'EOF'
/fuse_acl/f_acl	file
/fuse_acl/d_acl	dir
EOF
      cat > "$w/images/fuse-setfacl.personas.tsv" <<EOF
owner	$host_uid	$host_gid	-
acl_u	20001	20099	-
other_u	20006	20099	-
EOF
      cat > "$w/images/fuse-setfacl.expected-acl.tsv" <<EOF
/fuse_acl/f_acl	owner	open_ro	ALLOW	ALLOW
/fuse_acl/f_acl	owner	access_r	ALLOW	ALLOW
/fuse_acl/f_acl	owner	access_x	DENY	DENY
/fuse_acl/d_acl	owner	opendir	ALLOW	ALLOW
/fuse_acl/d_acl	owner	search	ALLOW	ALLOW
/fuse_acl/d_acl	owner	access_r	ALLOW	ALLOW
/fuse_acl/d_acl	owner	access_x	ALLOW	ALLOW
/fuse_acl/f_acl	acl_u	open_ro	$f_acl_u	DENY
/fuse_acl/f_acl	acl_u	access_r	$f_acl_u	DENY
/fuse_acl/f_acl	acl_u	access_x	DENY	DENY
/fuse_acl/d_acl	acl_u	opendir	$d_acl_u	DENY
/fuse_acl/d_acl	acl_u	search	$d_acl_u	DENY
/fuse_acl/d_acl	acl_u	access_r	$d_acl_u	DENY
/fuse_acl/d_acl	acl_u	access_x	$d_acl_u	DENY
/fuse_acl/f_acl	other_u	open_ro	DENY	DENY
/fuse_acl/f_acl	other_u	access_r	DENY	DENY
/fuse_acl/f_acl	other_u	access_x	DENY	DENY
/fuse_acl/d_acl	other_u	opendir	DENY	DENY
/fuse_acl/d_acl	other_u	search	DENY	DENY
/fuse_acl/d_acl	other_u	access_r	DENY	DENY
/fuse_acl/d_acl	other_u	access_x	DENY	DENY
EOF
      extra_initrd="$extra_initrd $w/images/fuse-setfacl.targets.tsv $w/images/fuse-setfacl.personas.tsv"
      echo "FUSE-SETFACL supported=yes"
    else
      fuse_umount
      rm -f "$probe_img"
      echo "FUSE-SETFACL supported=no reason=$(echo "$sf_err" | tr '\n' ' ' | sed 's/  */ /g')"
    fi
  else
    rm -f "$probe_img"
    echo "FUSE-SETFACL supported=no reason=fuse-mount-failed"
  fi
else
  echo "FUSE-SETFACL supported=no reason=setfacl-not-installed"
fi

# 4. Build VM initrd once.
EXTRA="$extra_initrd" \
  "$here/mkinitrd.sh" "$w/statx.cpio.gz" "$here/vm-statx.sh" "$ko"

# 5. Build plan.tsv (always read via fd 3 so QEMU can never consume it).
: > "$w/plan.tsv"
printf '01-populate\t%s\t.\tno\t-\t-\tpopulate.sh image (statx parity + engine btime/flags)\n' \
  "$pop_img" >> "$w/plan.tsv"
if [ -n "$xattr_fuse_img" ]; then
  printf '02-xattr-fuse\t%s\t.\tno\t-\t-\tFUSE setfattr image (statx parity + engine btime/flags)\n' \
    "$xattr_fuse_img" >> "$w/plan.tsv"
fi
printf '03-xattr-readable\t%s\t.\tno\t-\t-\tengine-readable xattr image (statx parity + engine btime/flags)\n' \
  "$xattr_read_img" >> "$w/plan.tsv"
printf '04-xattr-priv-acl\t%s\t.\tno\t-\t-\tengine-priv-acl xattr image (statx parity + engine btime/flags)\n' \
  "$xattr_priv_img" >> "$w/plan.tsv"
printf '05-acl-statx\t%s\tstatx\tyes\t%s\t%s\tengine ACL + extended statx image (rdev/compressed/pre1970/btime + multi-uid ACLs)\n' \
  "$w/images/acl-statx.img" "$w/images/acl-statx.expected-acl.tsv" "$w/images/acl-statx.expected-default-acl.tsv" >> "$w/plan.tsv"
if [ -n "$fuse_setfacl_img" ]; then
  printf '06-fuse-setfacl\t%s\t.\tyes\t%s\t-\tFUSE setfacl image (statx + ACL parity)\n' \
    "$fuse_setfacl_img" "$w/images/fuse-setfacl.expected-acl.tsv" >> "$w/plan.tsv"
fi

total=$(wc -l < "$w/plan.tsv")
if [ "$total" -eq 0 ]; then
  echo "FAIL planned 0 cases"
  exit 1
fi

echo "=== Running $total statx/ACL parity cases (timeout=${vm_timeout}s/vm) ==="

pass=0
fail=0

while IFS=$'\t' read -r -u 3 cid cimg csub chas_acl cexp_acl cexp_def cdesc; do
  cdir="$w/cases/$cid"
  mkdir -p "$cdir"
  reasons=()

  sha_before=$(sha256sum "$cimg" < /dev/null | awk '{print $1}')

  # A. Engine statx oracle across the whole image.
  if ! "$acl_gen" dump-engine-statx "$cimg" /mnt/n > "$cdir/engine-statx.tsv" 2> "$cdir/engine-statx.err" < /dev/null; then
    reasons+=("engine-statx-failed")
  fi

  # B. Host FUSE read-only mount + statx capture (+ host ACL probe where applicable).
  if ! fuse_mount "$cimg" "$cdir/fuse.log" ro; then
    reasons+=("fuse-mount-failed")
  else
    if [ "$csub" = "." ]; then
      fuse_root="$w/mnt"
      fuse_prefix="/mnt/n"
    else
      fuse_root="$w/mnt/$csub"
      fuse_prefix="/mnt/n/$csub"
    fi
    if ! "$w/vm-statx-acl-check" statx "$fuse_root" "$fuse_prefix" \
        > "$cdir/fuse-statx.tsv" 2> "$cdir/fuse-statx.err" < /dev/null; then
      reasons+=("fuse-statx-failed")
    fi
    if [ "$chas_acl" = "yes" ] && [ "$cid" = "05-acl-statx" ] && [ "$host_uid" -ne 0 ]; then
      if ! "$w/vm-statx-acl-check" acl-matrix-current "$w/mnt" \
          "$w/images/acl-statx.targets.tsv" host \
          > "$cdir/fuse-acl.tsv" 2> "$cdir/fuse-acl.err" < /dev/null; then
        reasons+=("fuse-acl-failed")
      fi
    fi
    fuse_umount
  fi

  sha_after_host=$(sha256sum "$cimg" < /dev/null | awk '{print $1}')
  if [ "$sha_before" != "$sha_after_host" ]; then
    reasons+=("host-ro-modified-image")
  fi

  # C. QEMU VM mount with nxfs.ko read-only + statx + mask-check + ACL checks.
  set +e
  RO=on VM_TIMEOUT="$vm_timeout" "$here/runvm.sh" "$w/statx.cpio.gz" "$cimg" \
    > "$cdir/vm.log" 2>&1 < /dev/null
  vm_rc=$?
  set -e
  tr -d '\r' < "$cdir/vm.log" > "$cdir/vm.clean.log"

  [ "$vm_rc" -eq 124 ] && reasons+=("vm-timeout(${vm_timeout}s)")
  ncrash=$(crashes "$cdir/vm.clean.log")
  [ "$ncrash" != 0 ] && reasons+=("kernel-crash(${ncrash})")
  grep -q 'INSMOD-FAIL' "$cdir/vm.clean.log" && reasons+=("insmod-fail")
  grep -q '^MOUNT-OK$' "$cdir/vm.clean.log" || reasons+=("no-mount-ok")
  grep -q '^STATX-EXIT 0$' "$cdir/vm.clean.log" || reasons+=("vm-statx-nonzero")
  grep -q '^STATX-MASK-EXIT 0$' "$cdir/vm.clean.log" || reasons+=("vm-statx-mask-nonzero")
  grep -q '^UMOUNT-OK$' "$cdir/vm.clean.log" || reasons+=("no-umount-ok")
  grep -q '^RMMOD-OK$' "$cdir/vm.clean.log" || reasons+=("no-rmmod-ok")

  mask_line=$(grep '^STATX-MASK-SUMMARY ' "$cdir/vm.clean.log" | tail -n 1 || true)
  if ! echo "$mask_line" | grep -q 'failures=0$'; then
    reasons+=("mask-summary-failed")
  fi

  sed -n '/^=== STATX DUMP BEGIN$/,/^=== STATX DUMP END$/p' "$cdir/vm.clean.log" \
    | sed '1d;$d' > "$cdir/vm-statx.tsv"
  if [ ! -s "$cdir/vm-statx.tsv" ]; then
    reasons+=("empty-vm-statx")
  fi

  if [ "$chas_acl" = "yes" ]; then
    grep -q '^ACL-EXIT 0$' "$cdir/vm.clean.log" || reasons+=("vm-acl-nonzero")
    sed -n '/^=== ACL MATRIX BEGIN$/,/^=== ACL MATRIX END$/p' "$cdir/vm.clean.log" \
      | sed '1d;$d' | grep '^/' > "$cdir/vm-acl.tsv"
    if [ ! -s "$cdir/vm-acl.tsv" ]; then
      reasons+=("empty-vm-acl")
    fi
    if [ "$cexp_def" != "-" ]; then
      grep -q '^DEFACL-EXIT 0$' "$cdir/vm.clean.log" || reasons+=("vm-defacl-nonzero")
      def_line=$(grep '^DEFAULT-ACL-SUMMARY ' "$cdir/vm.clean.log" | tail -n 1 || true)
      if ! echo "$def_line" | grep -q 'failures=0$'; then
        reasons+=("defacl-summary-failed")
      fi
    fi
  fi

  # D. Compare statx (VM vs engine oracle AND FUSE vs VM) and ACL matrices.
  compare_summary=""
  if [ "${#reasons[@]}" -eq 0 ]; then
    set +e
    compare_out=$(python3 - "$cid" "$cdir/engine-statx.tsv" "$cdir/fuse-statx.tsv" \
      "$cdir/vm-statx.tsv" "$chas_acl" "$cexp_acl" "$cdir/vm-acl.tsv" "$cdir/fuse-acl.tsv" \
      "$cdir/compare-detail.log" <<'PY'
import os
import sys

cid, eng_p, fuse_p, vm_p, has_acl, exp_acl_p, vm_acl_p, fuse_acl_p, detail_p = sys.argv[1:]

def load_statx(path, expect_cols):
    rows = {}
    with open(path, "r", encoding="utf-8") as f:
        for lineno, line in enumerate(f, 1):
            line = line.rstrip("\n")
            if not line:
                continue
            cols = line.split("\t")
            if len(cols) != expect_cols:
                raise ValueError(f"{path}:{lineno}: expected {expect_cols} cols, got {len(cols)}")
            rows[cols[0]] = cols
    return rows

errors = []
notes = []

eng = load_statx(eng_p, 15)
vm = load_statx(vm_p, 16)
fuse = load_statx(fuse_p, 16)

if not eng or not vm or not fuse:
    errors.append(f"empty-statx(eng={len(eng)},vm={len(vm)},fuse={len(fuse)})")

# 1. VM vs engine oracle on ALL 15 columns + btime/comp_mask/basic_mask flags.
if set(eng.keys()) != set(vm.keys()):
    only_eng = sorted(set(eng.keys()) - set(vm.keys()))[:5]
    only_vm = sorted(set(vm.keys()) - set(eng.keys()))[:5]
    errors.append(f"vm-vs-engine-paths(eng={len(eng)},vm={len(vm)},-={only_eng},+={only_vm})")
else:
    eng_mismatches = 0
    for p, ec in sorted(eng.items()):
        vc = vm[p]
        if vc[:15] != ec:
            eng_mismatches += 1
            if eng_mismatches <= 10:
                notes.append(f"ENGINE-VS-VM {p}: eng={ec[1:]} vm={vc[1:15]}")
        if vc[15] != "btime=1,comp_mask=1,basic_mask=1":
            eng_mismatches += 1
            if eng_mismatches <= 10:
                notes.append(f"VM-FLAGS {p}: got={vc[15]}")
    if eng_mismatches:
        errors.append(f"vm-vs-engine-mismatches({eng_mismatches})")

# 2. FUSE vs VM on every path covered by FUSE walk.
# Fields compared: mode(2), nlink(3), uid(4), gid(5), size(6), blocks(7),
# blksize(8), atime(9), mtime(10), ctime(11), rdev(13), plus ino(1) (1 vs 256 at root).
compare_idx = [2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 13]
field_names = {
    1: "ino", 2: "mode", 3: "nlink", 4: "uid", 5: "gid", 6: "size",
    7: "blocks", 8: "blksize", 9: "atime", 10: "mtime", 11: "ctime", 13: "rdev",
}
fuse_mismatches = 0
fuse_btime_cnt = 0
fuse_comp_mask_cnt = 0
for p, fc in sorted(fuse.items()):
    if p not in vm:
        fuse_mismatches += 1
        if fuse_mismatches <= 10:
            notes.append(f"FUSE-ONLY-PATH {p}")
        continue
    vc = vm[p]
    # Root inode: FUSE always reports 1; nxfs.ko reports ROOT_INO (256).
    if p == "/mnt/n":
        if fc[1] != "1" or vc[1] != "256":
            fuse_mismatches += 1
            notes.append(f"ROOT-INO fuse={fc[1]} vm={vc[1]}")
    else:
        if fc[1] != vc[1]:
            fuse_mismatches += 1
            if fuse_mismatches <= 10:
                notes.append(f"FUSE-VS-VM {p} ino: fuse={fc[1]} vm={vc[1]}")
    # For a block device file the kernel replaces the block size with that of the
    # device that has this number, if there is one: the host may have one, the VM not.
    blockdev = (int(fc[2], 8) & 0o170000) == 0o060000
    for idx in compare_idx:
        if idx == 8 and blockdev:
            continue
        if fc[idx] != vc[idx]:
            fuse_mismatches += 1
            if fuse_mismatches <= 10:
                notes.append(f"FUSE-VS-VM {p} {field_names[idx]}: fuse={fc[idx]} vm={vc[idx]}")
    meta = dict(kv.split("=", 1) for kv in fc[15].split(","))
    if meta.get("basic_mask") != "1":
        fuse_mismatches += 1
        if fuse_mismatches <= 10:
            notes.append(f"FUSE-BASIC-MASK {p}: {fc[15]}")
    if meta.get("btime") == "1":
        fuse_btime_cnt += 1
    if meta.get("comp_mask") == "1":
        fuse_comp_mask_cnt += 1

# Also check VM did not miss any paths in FUSE's subtree.
if fuse:
    fuse_root_prefix = min(fuse.keys(), key=len)
    vm_sub = {p for p in vm if p == fuse_root_prefix or p.startswith(fuse_root_prefix + "/")}
    if vm_sub != set(fuse.keys()):
        fuse_mismatches += 1
        notes.append(f"FUSE-SUBTREE-COUNT fuse={len(fuse)} vm={len(vm_sub)}")

if fuse_mismatches:
    errors.append(f"fuse-vs-vm-statx({fuse_mismatches})")

acl_summary = ""
if has_acl == "yes":
    exp = {}
    with open(exp_acl_p, "r", encoding="utf-8") as f:
        for line in f:
            line = line.rstrip("\n")
            if not line:
                continue
            rp, per, op, posix_w, mode_w = line.split("\t")
            exp[(rp, per, op)] = (posix_w, mode_w)

    vm_acl = {}
    with open(vm_acl_p, "r", encoding="utf-8") as f:
        for line in f:
            line = line.rstrip("\n")
            if not line:
                continue
            rp, per, op, got = line.split("\t")
            vm_acl[(rp, per, op)] = got

    if set(exp.keys()) != set(vm_acl.keys()):
        errors.append(f"vm-acl-keys(exp={len(exp)},vm={len(vm_acl)})")
    else:
        vm_acl_bad = 0
        for key, (posix_w, _mode_w) in sorted(exp.items()):
            got = vm_acl[key]
            if got != posix_w:
                vm_acl_bad += 1
                if vm_acl_bad <= 20:
                    notes.append(f"VM-ACL-MISMATCH {key}: got={got} want={posix_w}")
        if vm_acl_bad:
            errors.append(f"vm-acl-mismatches({vm_acl_bad})")

    host_checked = 0
    host_agree = 0
    host_mode_diffs = 0
    host_unexpected = 0
    if os.path.isfile(fuse_acl_p) and os.path.getsize(fuse_acl_p) > 0:
        with open(fuse_acl_p, "r", encoding="utf-8") as f:
            for line in f:
                line = line.rstrip("\n")
                if not line:
                    continue
                rp, per, op, got = line.split("\t")
                key = (rp, per, op)
                if key not in exp:
                    host_unexpected += 1
                    notes.append(f"HOST-ACL-EXTRA-KEY {key} got={got}")
                    continue
                posix_w, mode_w = exp[key]
                host_checked += 1
                if got == posix_w:
                    host_agree += 1
                elif posix_w != mode_w and got == mode_w:
                    host_mode_diffs += 1
                    notes.append(
                        f"FUSE-VS-KMOD-ACL-DIFF {rp} {per} {op}: "
                        f"fuse={got}(mode-only) kmod={posix_w}(posix-acl)"
                    )
                else:
                    host_unexpected += 1
                    notes.append(
                        f"HOST-ACL-UNEXPECTED {key}: fuse={got} posix={posix_w} mode={mode_w}"
                    )
        if host_unexpected:
            errors.append(f"host-acl-unexpected({host_unexpected})")

    acl_summary = (
        f" acl_vm={len(vm_acl)}/{len(exp)}"
        f" host_acl={host_checked} agree={host_agree} fuse_mode_diffs={host_mode_diffs}"
    )

with open(detail_p, "w", encoding="utf-8") as df:
    for n in notes:
        df.write(n + "\n")

if errors:
    print("FAIL " + " ".join(errors))
    sys.exit(1)

print(
    f"OK paths_vm={len(vm)} paths_fuse={len(fuse)} "
    f"fuse_btime={fuse_btime_cnt}/{len(fuse)} "
    f"fuse_comp_mask={fuse_comp_mask_cnt}/{len(fuse)}{acl_summary}"
)
PY
    )
    cmp_rc=$?
    set -e
    if [ "$cmp_rc" -ne 0 ] || [ -z "$compare_out" ]; then
      reasons+=("compare-failed(${compare_out:-empty})")
    else
      compare_summary="$compare_out"
    fi
  fi

  sha_after_vm=$(sha256sum "$cimg" < /dev/null | awk '{print $1}')
  if [ "$sha_before" != "$sha_after_vm" ]; then
    reasons+=("vm-modified-image")
  fi

  if [ "${#reasons[@]}" -ne 0 ]; then
    fail=$((fail + 1))
    echo "FAIL ${cid}: ${reasons[*]} | ${cdesc}"
    if [ -s "$cdir/compare-detail.log" ]; then
      head -n 10 "$cdir/compare-detail.log"
    fi
  else
    pass=$((pass + 1))
    echo "PASS ${cid}: ${compare_summary}"
    if [ -s "$cdir/compare-detail.log" ]; then
      grep '^FUSE-VS-KMOD-ACL-DIFF ' "$cdir/compare-detail.log" || true
    fi
  fi
done 3< "$w/plan.tsv"

elapsed=$(( $(date +%s) - start_ts ))
ran=$((pass + fail))
echo "=== ACL and statx parity: ${pass}/${total} passed, ${fail} failed (${elapsed}s) ==="
if [ "$total" -eq 0 ] || [ "$ran" -ne "$total" ]; then
  echo "FAIL ran ${ran} of ${total} planned cases"
  exit 1
fi
[ "$fail" -eq 0 ]
