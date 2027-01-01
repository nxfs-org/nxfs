#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# Build the NXFS Rust core as one relocatable object for the Linux module.
# Usage: build-kernel-obj.sh OUT.o
#
# Mirrors the kernel's own x86 Rust flags (arch/x86/Makefile, Makefile:
# retpoline + return thunks, frame pointers, 16-byte call padding for
# CONFIG_CALL_PADDING / call-depth tracking, ENDBR landing pads for
# CONFIG_X86_KERNEL_IBT): RUSTC_BOOTSTRAP=1 for -Z options,
# core/alloc/compiler_builtins rebuilt with the same flags (-Zbuild-std;
# needs `rustup component add rust-src`), so every indirect branch goes
# through __x86_indirect_thunk_* and no GOT-relative relocation remains.
# Only the members the nxfs_k_* entry points need are linked.
#
# NXFS_KASAN=SHADOW_OFFSET builds an object for a kernel with KASAN (the Kbuild file
# sets it from the configuration): each access to memory is checked, with the flags of
# the kernel's scripts/Makefile.kasan. Its stack is larger, and so are the frames:
# the limits for the stack are not checked then.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
out=$(realpath -m "${1:?usage: build-kernel-obj.sh OUT.o}")
export CARGO_TARGET_DIR="$here/target/kernel"
kasan=()
if [ -n "${NXFS_KASAN:-}" ]; then
  CARGO_TARGET_DIR+=-kasan
  # (The variables on the stack and the static ones have no zones around them: the
  # former would need more stack than there is, the latter need constructors.)
  kasan=(-Zsanitizer=kernel-address -Zsanitizer-recover=kernel-address
    -Cllvm-args=-asan-mapping-offset="$NXFS_KASAN"
    -Cllvm-args=-asan-instrumentation-with-call-threshold=10000
    -Cllvm-args=-asan-stack=0 -Cllvm-args=-asan-globals=0
    -Cllvm-args=-asan-kernel-mem-intrinsic-prefix=1)
fi
# rustup and cargo look for their settings from the working directory, and the
# kernel's make starts this script in its own.
cd "$here"
want=$(sed -n 's/^channel *= *"\(.*\)"$/\1/p' ../../../rust-toolchain.toml)
have=$(rustc --version | cut -d' ' -f2)
if [ -z "$want" ] || [ "$have" != "$want" ]; then
  echo "kernel object: rustc $have found, $want needed (rust-toolchain.toml)" >&2
  exit 1
fi
# (RUSTFLAGS replaces the flags of .cargo/config.toml: hence *_force_soft here too.)
RUSTC_BOOTSTRAP=1 \
RUSTFLAGS="--cfg aes_force_soft --cfg polyval_force_soft \
  --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}/registry/src/= \
  --remap-path-prefix=$(rustc --print sysroot)/lib/rustlib/src/rust/=rust/ \
  --remap-path-prefix=$(cd "$here/../../.." && pwd)/= \
  -Ccode-model=kernel -Crelocation-model=static -Cpanic=abort -Zplt=y \
  -Zretpoline-external-thunk -Zretpoline -Zfunction-return=thunk-extern \
  -Zcf-protection=branch -Cjump-tables=no \
  -Cforce-frame-pointers=y -Cforce-unwind-tables=n -Zpatchable-function-entry=16,16 \
  -Csymbol-mangling-version=v0 ${kasan[*]}" \
cargo build --manifest-path "$here/Cargo.toml" --release --target x86_64-unknown-none \
  -Zbuild-std=core,alloc,compiler_builtins
syms=(mount mount_ex remount trim discard_some umount umount_clean root same_subvol snapshot delete_subvol subvols send_begin send_read send_end \
      check_begin check_read check_end statfs lookup getattr getattr_changing \
      readdir read map readlink getxattr listxattr write write_pieces \
      set_flags fallocate seek unmapped next_run write_is_reserved clone_range dedupe_range \
      create mkdir mknod symlink link unlink rmdir rename setattr \
      fsync open_pin release_pin commit_batch reclaim_step is_aborted shut_down is_dead avail_blocks \
      removexattr setxattr next_acls next_xattrs room take_fault public_uuid \
      cache_nodes shrink_cache)
args=(); for s in "${syms[@]}"; do args+=(-u "nxfs_k_$s"); done
# compiler_builtins brings its own memcpy and friends, several times slower than
# the kernel's, and the C part of the module would be linked to them, too.
# Rename the definitions, so that all references go to the kernel's.
lib=$(mktemp --suffix=.a)
trap 'rm -f "$lib"' EXIT
cp "$CARGO_TARGET_DIR/x86_64-unknown-none/release/libnxfs_kmod_core.a" "$lib"
tmp=$(mktemp -d)
(cd "$tmp" && for m in $(ar t "$lib" | grep compiler_builtins); do
  ar x "$lib" "$m"
  objcopy $(for f in memcpy memmove memset memcmp bcmp; do echo "--redefine-sym $f=nxfs_unused_$f"; done) "$m"
  ar r "$lib" "$m"
done) 2>/dev/null
rm -rf "$tmp"
ld.lld -r --gc-sections "${args[@]}" "$lib" -o "$out"
if nm "$out" | grep -qE ' [TtWw] (nxfs_unused_)?(memcpy|memmove|memset|memcmp|bcmp)$'; then
  echo "kernel object check failed: own memcpy or friends linked in" >&2
  exit 1
fi
# compiler_builtins is outside LTO and carries embedded bitcode sections that
# modpost rejects as non-allocatable.
objcopy --remove-section=.llvmbc --remove-section=.llvmcmd "$out"
# Refuse an object the kernel module loader or objtool would reject.
got=$(readelf -rW "$out" | grep -c GOTPCREL || true)
ind=$(objdump -d --no-show-raw-insn "$out" | grep -E '(call|jmp)' | grep -c '\*' || true)
simd=$(objdump -d "$out" | grep -cE '%[xyz]mm' || true)
abs32=$(readelf -rW "$out" | awk '/^Relocation section/{s=$3} /R_X86_64_32 /{if(s!~/debug/)c++} END{print c+0}')
# Every function whose address is taken needs a landing pad, or the first indirect
# call is a BUG() on a CPU with IBT. (Without the flag there is none at all.)
if [ "$(objdump -d --no-show-raw-insn "$out" | grep -c endbr64 || true)" = 0 ]; then
  echo "kernel object check failed: no ENDBR landing pads (-Zcf-protection=branch)" >&2
  exit 1
fi
# Every return must be a jump to the return thunk (CONFIG_MITIGATION_RETHUNK).
ret=$(objdump -d --no-show-raw-insn "$out" | grep -cE '\sret[ql]?(\s|$)' || true)
if [ "$got$ind$simd$abs32$ret" != "00000" ]; then
  echo "kernel object check failed: GOTPCREL=$got plain-indirect=$ind simd=$simd abs32=$abs32 ret=$ret" >&2
  exit 1
fi
if [ -n "${NXFS_KASAN:-}" ]; then
  if ! nm -u "$out" | grep -q __asan_report_load8_noabort; then
    echo "kernel object check failed: no checks of KASAN" >&2
    exit 1
  fi
  echo "ok, with KASAN: $out ($(stat -c %s "$out") bytes)"
  exit 0
fi
# No function may take more of the stack than this (the kernel's own limit is a
# warning at 2048; the stack has 16 KiB). Larger frames are probed page by page, so
# the steps of one function are added up.
frames=$(objdump -d --no-show-raw-insn "$out" | awk -v max=3072 '
  function hex(s,  i, v) {
    for (i = 1; i <= length(s); i++) v = v * 16 + index("0123456789abcdef", substr(s, i, 1)) - 1
    return v }
  function done() { if (sum > max) print sum, name }
  /^[0-9a-f]+ <.*>:$/ { done(); name = $2; sum = 0; next }
  /push +%r/ { sum += 8 }
  match($0, /(sub +\$0x|add +\$0xf*)[0-9a-f]+,%rsp/) {
    at = substr($0, RSTART, RLENGTH); sub(/^.*0x/, "", at); sub(/,.*/, "", at)
    if ($2 == "sub") sum += hex(at); else if (length(at) == 16) sum += 2^64 - hex(at) }
  /sub +%r[a-z0-9]+,%rsp/ { sum += max + 1 }
  END { done() }')
if [ -n "$frames" ]; then
  echo "kernel object check failed: stack frames above 3072 bytes:" >&2
  echo "$frames" >&2
  exit 1
fi
# The sorts of the standard library recurse: with many items they use the stack up
# (src/engine/sort.rs is there instead).
sorts=$(nm "$out" | grep -E '4core5slice4sort.*(quicksort|driftsort|ipnsort)' || true)
if [ -n "$sorts" ]; then
  echo "kernel object check failed: sorts that recurse:" >&2
  echo "$sorts" >&2
  exit 1
fi
# And the deepest path of calls has to fit.
if command -v python3 > /dev/null; then
  if ! depth=$(python3 -I "$here/stack-depth.py" "$out"); then
    echo "kernel object check failed: deep paths of calls:" >&2
    echo "$depth" >&2
    exit 1
  fi
fi
echo "ok: $out ($(stat -c %s "$out") bytes); undefined: $(nm -u "$out" | awk '{print $2}' | tr '\n' ' ')"
