# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# Shared by the run-rw-*.sh suites (sourced), except run-rw-meta.sh.
# Never loads nxfs.ko on the host and never uses sudo.
#
# Needs $w (the work directory) set. Environment:
#   KERNEL      bzImage of the running kernel (required)
#   NXFS_KO     a built nxfs.ko (default: build it)
#   NXFS_BIN    an nxfs binary with --features fuse (default: build it)
#   FSX_SRC     fsx.c of xfstests (ltp/); without it there are no fsx cases
#   FSX_OPS     operations of one fsx case (default 500000)
#   VM_TIMEOUT  seconds for one VM (default 300, more for long cases)
: "${KERNEL:?set KERNEL to a bzImage of the running kernel}"
: "${w:?set w to the work directory}"
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
repo=$(cd "$here/../../.." && pwd)
mkdir -p "$w/mnt" "$w/cases"
cd "$w"

fuse_pid=""
qemu_pid=""
running=""
cleanup() {
  kill_qemu
  if mountpoint -q "$w/mnt"; then fusermount3 -u "$w/mnt" || true; fi
  if [ -n "$fuse_pid" ]; then wait "$fuse_pid" 2>/dev/null || true; fi
  # `set -e` in the middle of a case: never end without a word.
  if [ -n "$running" ]; then
    echo "FAIL $running: the script itself failed; the cases after it did not run"
    running=""
  fi
}
kill_qemu() {
  [ -n "$qemu_pid" ] || return 0
  kill -9 "$qemu_pid" 2>/dev/null || true
  wait "$qemu_pid" 2>/dev/null || true
  qemu_pid=""
}
trap cleanup EXIT
cleanup

# fuse_mount IMG [OPTION...]: mount it on $w/mnt with this run's nxfs.
fuse_mount() {
  "$nxfs" mount "$1" "$w/mnt" "${@:2}" > "$w/fuse.log" 2>&1 < /dev/null &
  fuse_pid=$!
  for _ in $(seq 1 1200); do
    mountpoint -q "$w/mnt" && return 0
    kill -0 "$fuse_pid" 2>/dev/null || break
    sleep 0.05
  done
  echo "FUSE mount of $1 failed"
  # It must not come up later, in the place of the next one.
  kill -9 "$fuse_pid" 2>/dev/null || true
  wait "$fuse_pid" 2>/dev/null || true
  fuse_pid=""
  if mountpoint -q "$w/mnt"; then fusermount3 -uz "$w/mnt" || true; fi
  return 1
}
fuse_umount() {
  fusermount3 -u "$w/mnt"
  wait "$fuse_pid" 2>/dev/null || true
  fuse_pid=""
}

# Kernel messages that no test may cause.
crash_pattern='Kernel panic|BUG:|Oops|WARNING:|general protection|nxfs: internal error|rcu.*stall|blocked for more than|soft lockup|hard LOCKUP|Call Trace:|KASAN:|UBSAN:|possible circular locking|possible recursive locking|bad unlock balance|Bad page'
crashes() { grep -cE "$crash_pattern" "$1" || true; }

if [ -n "${NXFS_KO:-}" ]; then
  ko=$(realpath "$NXFS_KO")
else
  make NXFS_FAULTS=1 -C "/lib/modules/$(uname -r)/build" M="$repo/kmod/linux/shim" modules \
    > build-kmod.log 2>&1 || { tail -30 build-kmod.log; exit 1; }
  ko="$repo/kmod/linux/shim/nxfs.ko"
fi
if [ -n "${NXFS_BIN:-}" ]; then
  nxfs=$(realpath "$NXFS_BIN")
else
  cargo build -q --release --features fuse --bin nxfs \
    --manifest-path "$repo/Cargo.toml" --target-dir "$w/target"
  nxfs="$w/target/release/nxfs"
fi
for prog in vm-rw-meta vm-rw-data vm-rw-mmap vm-rw-faults vm-rw-range vm-rw-model vm-rw-handles vm-rw-flags vm-rw-snap; do
  "${CC:-gcc}" -O2 -Wall -Wextra -Werror -Wno-error=format-truncation \
    -Wno-error=unused-result -static "$here/$prog.c" -o "$w/$prog"
done

# initrd OUT GUEST-SCRIPT [FILE...]: /test.sh, the helpers and the files.
# The script starts with these functions.
guest_head='set -u
# The console shows no error messages of the kernel: say here what it logged.
fail() {
  dmesg | grep -E "nxfs|I/O error|allocation failure|Killed process" | tail -n 40 | sed "s/^/KERNEL-LOG: /"
  echo "GUEST-FAIL: $*"; exit 1
}
insmod /nxfs.ko || fail insmod
mkdir -p /mnt/n
N=/mnt/n
rw() { /vm-rw-meta mount-rw /dev/vda $N "${1:-commit=5}" > /dev/null || fail "mount rw"; }
um() { umount $N || fail umount; }
drop() { sync; echo 3 > /proc/sys/vm/drop_caches; }
data() { /vm-rw-data "$@" || fail "vm-rw-data $*"; }
mapped() { /vm-rw-mmap "$@" || fail "vm-rw-mmap $*"; }
range() { /vm-rw-range "$@" || fail "vm-rw-range $*"; }
handles() { /vm-rw-handles "$@" || fail "vm-rw-handles $*"; }
flags() { /vm-rw-flags "$@" || fail "vm-rw-flags $*"; }
snap() { /vm-rw-snap "$@" || fail "vm-rw-snap $*"; }
# With GUEST_FILES="$(program_files)": the program /nxfs and its libraries.
use_program() {
  mkdir -p /lib64 /lib/x86_64-linux-gnu
  mv /ld-linux* /lib64; mv /lib*.so.* /lib/x86_64-linux-gnu
}
model() { /vm-rw-model "$@" || fail "vm-rw-model $*"; }
list() { drop; echo "=== LISTING BEGIN"; /listing.sh $N || fail listing; echo "=== LISTING END"; }
end() {
  rmmod nxfs || fail rmmod
  # On a kernel with lockdep: it stops for good at its first report.
  if [ -e /proc/lockdep_stats ]; then
    grep -q "debug_locks: *1" /proc/lockdep_stats || fail "lockdep is off"
    echo "LOCKDEP-ON $(sed -n "s/^ *lock-classes: *//p" /proc/lockdep_stats)"
  fi
  echo GUEST-OK; exit 0
}
'
initrd() {
  local out=$1 script=$2
  shift 2
  printf '%s\n%s\nend\n' "$guest_head" "$script" > "$out.sh"
  EXTRA="$w/vm-rw-meta $w/vm-rw-data $w/vm-rw-mmap $w/vm-rw-faults $w/vm-rw-range $w/vm-rw-model $w/vm-rw-handles $w/vm-rw-flags $w/vm-rw-snap $here/listing.sh $*" \
    "$here/mkinitrd.sh" "$out" "$out.sh" "$ko" < /dev/null
}

program_files() { echo "$nxfs" "$(ldd "$nxfs" | grep -o '/[^ ]*' | tr '\n' ' ')"; }

# run_guest CASEDIR SCRIPT IMG [IMG2]: boot, run, and check for a clean end.
# Adds what went wrong to $reasons; the console is in CASEDIR/vm.log.
run_guest() {
  local cdir=$1 script=$2 rc=0 said
  shift 2
  # shellcheck disable=SC2086
  initrd "$cdir/initrd.gz" "$script" ${GUEST_FILES:-}
  RO=off "$here/runvm.sh" "$cdir/initrd.gz" "$@" > "$cdir/vm.raw" 2>&1 \
    < /dev/null || rc=$?
  tr -d '\r' < "$cdir/vm.raw" > "$cdir/vm.log"
  [ "$rc" != 124 ] || reasons+=("vm-timeout")
  [ "$(crashes "$cdir/vm.log")" = 0 ] || reasons+=("kernel-messages")
  # A kernel message can stand before our text on the same line.
  if ! grep -q 'GUEST-OK' "$cdir/vm.log"; then
    said=$(grep -hoE '(GUEST-)?FAIL: .*' "$cdir/vm.log" | head -2 | tr '\n' ';' || true)
    reasons+=("guest: ${said:-did not finish; last: $(grep . "$cdir/vm.log" | tail -1 | cut -c1-100)}")
    ! grep -q 'I/O error, dev vd.*(WRITE)' "$cdir/vm.log" \
      || reasons+=("the virtual disk had errors: is the disk of the host full ($(df -h --output=avail "$cdir" | tail -1 | tr -d ' ') free now)?")
  fi
}

found() { # found FILE REGEX: the first match, or nothing; never fails
  grep -ohE "$2" "$1" | head -1 || true
}
want() { # want CASEDIR TEXT: the console has it
  grep -qF "$2" "$1/vm.log" || reasons+=("missing '$2'")
}

fsck_clean() { # fsck_clean CASEDIR IMG [text after the leaks]
  if ! "$nxfs" fsck "$2" > "$1/fsck.log" 2>&1 < /dev/null \
     || ! grep -q "0 corruption finding(s), 0 leak(s)${3-, 0 pending}" "$1/fsck.log"; then
    reasons+=("fsck: $(tail -1 "$1/fsck.log")")
  fi
}

# Listings without block and inode numbers: how the data came to the engine
# decides whether a small file is inline.
plain_listing() {
  awk -F'|' '/^\.\// { split($2, m, " ");
    print $1 "|" m[1], m[2], m[3], m[4], m[5], m[6] "|" $3 }' | LC_ALL=C sort
}
vm_listing() {
  sed -n '/=== LISTING BEGIN/,/=== LISTING END/p' "$1/vm.log" | plain_listing
}
# The same image through FUSE.
fuse_listing() { # IMG [OPTION...]
  fuse_mount "$@" && "$here/listing.sh" "$w/mnt" < /dev/null | plain_listing
  fuse_umount
}
same_through_fuse() { # same_through_fuse CASEDIR IMG [OPTION...]
  vm_listing "$1" > "$1/vm.txt"
  fuse_listing "${@:2}" > "$1/fuse.txt"
  if [ ! -s "$1/vm.txt" ] \
     || ! diff "$1/fuse.txt" "$1/vm.txt" > "$1/listing.diff"; then
    reasons+=("listing differs from FUSE ($(wc -l < "$1/vm.txt") files)")
  fi
}

fsx_ops=${FSX_OPS:-500000}
have_fsx() {
  [ -n "${FSX_SRC:-}" ] && "$here/build-fsx.sh" "$FSX_SRC" "$w/fsx"
}
fsx() { # SEED ARGS [busy] CASEDIR; FSX_BLOCKS: size of the volume
  local seed=$1 args=$2 busy="" cdir=${!#}
  # busy: the flusher writes every 10 ms and clean pages go at once, so that
  # writeback and reads from the core meet every kind of change.
  [ $# = 3 ] || busy='echo 1 > /proc/sys/vm/dirty_writeback_centisecs
echo 1 > /proc/sys/vm/dirty_expire_centisecs
while :; do echo 1 > /proc/sys/vm/drop_caches; usleep 1000; done &'
  "$nxfs" mkfs "$cdir/a.img" "${FSX_BLOCKS:-32768}" --force --lz4 > /dev/null
  # (Without the kinds of fallocate that the module refuses.)
  VM_TIMEOUT=${VM_TIMEOUT:-900} GUEST_FILES="$w/fsx" run_guest "$cdir" "rw commit=1; cd /tmp
$busy
/fsx -q -Y -C -I -B -0 -u -a -T -S $seed -N $fsx_ops $args \$N/x > /tmp/fsx.log 2>&1 \
  || { tail -c 3000 /tmp/fsx.log; fail fsx; }
${busy:+kill \$!}
echo FSX-OK \$(grep -E '^nr_written ' /proc/vmstat); cd /; list; um" "$cdir/a.img"
  want "$cdir" FSX-OK
  fsck_clean "$cdir" "$cdir/a.img"
  same_through_fuse "$cdir" "$cdir/a.img"
  detail="seed $seed, $fsx_ops operations, '$args'${busy:+, busy writeback}, $(sed -n 's/.*FSX-OK nr_written //p' "$cdir/vm.log") pages written"
}

pass=0
failed=0
planned=0
start_ts=$(date +%s)
# run_case NAME FUNCTION [ARG...]: calls it with the case directory as last
# argument and an empty $reasons; $detail is printed with the result.
# ONLY='pattern' runs matching cases.
run_case() {
  local name=${1:?} cdir="$w/cases/${1:?}" t0
  shift
  # shellcheck disable=SC2254
  case "$name" in ${ONLY:-*}) ;; *) return 0 ;; esac
  planned=$((planned + 1))
  mkdir -p "$cdir"
  running=$name
  reasons=()
  detail=""
  t0=$(date +%s)
  "$@" "$cdir"
  running=""
  if [ ${#reasons[@]} = 0 ]; then
    pass=$((pass + 1)); echo "PASS $name: $detail ($(($(date +%s) - t0)) s)"
    # Images are large; keep them only for a failed case.
    find "${cdir:?}" -maxdepth 1 -type f \
      \( -name '*.img' -o -name '*.gz' -o -name '*.writes' \) -delete
  else
    failed=$((failed + 1)); echo "FAIL $name: ${reasons[*]} (see $cdir)"
  fi
}
finish() { # finish TITLE
  echo "=== $1: $pass/$planned passed, $failed failed ($(($(date +%s) - start_ts)) s) ==="
  [ "$failed" = 0 ] && [ "$pass" -gt 0 ]
}
