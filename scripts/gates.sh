#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# NXFS verification gates, by tier (docs/TESTING.md). Run from the
# repository root with the evidence directory in GATES_DIR:
#
#   GATES_DIR=<directory for the logs> scripts/gates.sh <stage> [args]
#
# Tiers (composite stages):
#   select <base-commit>      print the tier-2 add-ons the changed files need
#   tier1                     every code change (5-15 min): env, fmt + clippy
#                             (4 configs), release library suite with every
#                             crash sweep, CLI tests, 8 no_std/UEFI builds
#   t2-core <scratch>         transaction/allocation/refcount core: debug
#                             suite, 4 image-fuzz and 2 window batches, 2
#                             heavy-sweep chunks, fsx/fsstress, jepsen
#   t2-fsck                   fsck/repair: 4 image-fuzz and 2 window batches
#   t2-pool                   pools: 2+1 pool-fuzz batches
#   t2-boot                   boot reader: 2 boot-fuzz batches
#   t2-fuse <scratch>         FUSE frontend: live mount checks, fsx/fsstress
#   t2-posix <pjdfstest-dir> <scratch>   namespace/attribute semantics: pjdfstest
#   t2-pkg <scratch>          packaging: plain cargo test, packaged crate
#   tier3 <scratch> <pjdfstest-dir>      full qualification (~5 h): every stage
#
# The same checks as many small jobs over all CPUs (scripts/test-run.py;
# options: --keep-going, --resume, --only REGEX, --plan):
#   quick                     10 min (target): most of what tier 3 finds, before it
#   full <scratch> <pjdfstest-dir>       tier 3 and the long matrices
#
# Single stages (as before):
#   env | fmt | debug | debug-lib | debug-one <test> | release | nexos-sim | nostd | fuse <scratch-dir>
#   heavy <lo> <hi>            one chunk of the multilevel crash sweep
#   fuzz <rel|dbg> <iters> <seed>...   one fuzz batch per seed
#   windows <iters> <seed>...          one window-equivalence batch per seed
#   poolfuzz <rel|dbg> <iters> <seed>... one pool fuzz batch per seed
#   bootfuzz <iters> <seed>...         one boot-reader fuzz batch per seed
#   fsx <scratch-dir> | jepsen <scratch-dir> <rounds> | perf <scratch-dir>
#   plaintest | package <scratch-dir> | pjdfstest <pjdfstest-dir> <scratch-dir>
#   targeted <filter>...       release library tests matching the filters
#
# Every command runs under a per-process virtual-memory cap (CAP_KB,
# default 8 GB), a timeout (TMO seconds, default 1800), at most JOBS
# parallel compile jobs and THREADS test threads, so no stage can exhaust
# the host. Output is appended to the stage's log with the
# repository path replaced by <repo> and SCRATCH by <scratchpad>.
set -u
E=${GATES_DIR:?set GATES_DIR to the evidence directory, a directory for the logs}
mkdir -p "$E"
GATES="$0"
CAP_KB=${CAP_KB:-8000000}
TMO=${TMO:-1800}
export CARGO_BUILD_JOBS=${JOBS:-4}
export RUST_TEST_THREADS=${THREADS:-4}
TARGET_DIR=${CARGO_TARGET_DIR:-"$PWD/target"}
case "$TARGET_DIR" in
    /*) ;;
    *) TARGET_DIR="$PWD/$TARGET_DIR" ;;
esac
DEBUG_BIN="$TARGET_DIR/debug/nxfs"
RELEASE_BIN="$TARGET_DIR/release/nxfs"
F=--features
TI=test-internals

run() {
    local log=$1
    shift
    # Paths are redacted: the repository, the scratch directory, the home
    # directory and, last, the user name (in other temporary paths).
    echo "## $(date -Iseconds) $*" | sed -e "s|$PWD|<repo>|g" -e "s|${SCRATCH:-/nonexistent-scratch}|<scratchpad>|g" -e "s|$HOME|~|g" -e "s|${USER:-/nonexistent-user}|<user>|g" >>"$E/$log"
    (
        ulimit -v "$CAP_KB"
        timeout "$TMO" "$@"
    ) 2>&1 | sed -e "s|$PWD|<repo>|g" -e "s|${SCRATCH:-/nonexistent-scratch}|<scratchpad>|g" -e "s|$HOME|~|g" -e "s|${USER:-/nonexistent-user}|<user>|g" >>"$E/$log"
    local st=${PIPESTATUS[0]}
    echo "exit $st" >>"$E/$log"
    # A stage of several commands fails if any of them fails (before, only
    # the last command's status was returned, so an early failure could be
    # hidden by a later pass).
    [ "$st" -eq 0 ] || FAILED=1
    return "$st"
}
FAILED=0

# Environment variables for one command (kept in the log line).
envrun() {
    local log=$1
    shift
    run "$log" env "$@"
}

stage=${1:?stage}
shift
case $stage in
env)
    L=00_environment.log
    {
        echo "## $(date -Iseconds) environment"
        rustc -vV
        cargo -V
        rustup show active-toolchain
        echo "base HEAD: $(git rev-parse HEAD) (branch $(git branch --show-current)); uncommitted tree:"
        git status --short
        echo "cpus: $(nproc)"
        free -m | sed -n 1,2p
        echo "caps: CAP_KB=$CAP_KB TMO=$TMO JOBS=$CARGO_BUILD_JOBS THREADS=$RUST_TEST_THREADS"
    } 2>&1 | sed -e "s|$PWD|<repo>|g" >>"$E/$L"
    ;;
fmt)
    L=01_fmt_clippy.log
    run $L cargo fmt --check
    run $L cargo clippy --all-targets $F $TI -- -D warnings
    run $L cargo clippy --all-targets -- -D warnings
    run $L cargo clippy --all-targets $F fuse -- -D warnings
    run $L cargo clippy --all-targets --no-default-features -- -D warnings
    ;;
debug-lib)
    # Rerun the library batches of the debug suite.
    run 02_debug_suite.log cargo test $F $TI --lib --no-fail-fast -- --skip crash_tests
    RUST_TEST_THREADS=2 run 02_debug_suite.log cargo test $F $TI --lib --no-fail-fast crash_tests
    ;;
debug-one)
    # Rerun one integration test file (after fixing this script).
    n=${1:?test name}
    run 02_debug_suite.log cargo test $F $TI --no-fail-fast --test "$n"
    ;;
debug)
    # The whole debug suite, in batches: library (crash sweeps apart), each
    # integration test file, and the binary's unit tests.
    L=02_debug_suite.log
    run $L cargo test $F $TI --lib --no-fail-fast -- --skip crash_tests
    RUST_TEST_THREADS=2 run $L cargo test $F $TI --lib --no-fail-fast crash_tests
    for t in tests/*.rs; do
        n=$(basename "$t" .rs)
        run $L cargo test $F $TI --no-fail-fast --test "$n"
    done
    run $L cargo test $F $TI --no-fail-fast --bins
    ;;
release)
    L=06_release.log
    run $L cargo test --release $F $TI --lib engine -- --nocapture --skip crash_tests
    RUST_TEST_THREADS=2 run $L cargo test --release $F $TI --lib engine::crash_tests -- --nocapture
    ;;
nostd)
    L=07_nostd_uefi_builds.log
    for tgt in x86_64-unknown-none aarch64-unknown-none riscv64gc-unknown-none-elf x86_64-unknown-uefi; do
        run $L cargo build --lib --no-default-features --target $tgt
        run $L cargo build --release --lib --no-default-features --target $tgt
    done
    ;;
heavy)
    envrun 08_heavy_multilevel_sweep.log NXFS_SWEEP_RANGE="${1:?lo}:${2:?hi}" \
        cargo test --release $F $TI --lib crash_sweep_multilevel -- --ignored --nocapture
    ;;
fuzz)
    mode=${1:?rel|dbg}
    iters=${2:?iters}
    shift 2
    R=""
    [ "$mode" = rel ] && R=--release
    for seed in "$@"; do
        # The fuzzer seeds its generator with (seed | 1): use odd seeds.
        envrun 09_fuzz_hunts.log NXFS_FUZZ_ITERS="$iters" NXFS_FUZZ_SEED="$seed" \
            cargo test $R $F $TI --lib crash_tests::fuzz -- --nocapture || exit 1
    done
    ;;
windows)
    # fsck window equivalence on mutated images, one batch per seed.
    iters=${1:?iters}
    shift
    for seed in "$@"; do
        envrun 10_window_equivalence.log NXFS_WINDOW_ITERS="$iters" NXFS_FUZZ_SEED="$seed" \
            cargo test --release $F $TI --lib crash_tests::fsck_windows -- --nocapture || exit 1
    done
    ;;
poolfuzz)
    # Pool member mutation fuzzing, one batch per seed.
    mode=${1:?rel|dbg}
    iters=${2:?iters}
    shift 2
    R=""
    [ "$mode" = rel ] && R=--release
    for seed in "$@"; do
        envrun 11_pool_fuzz.log NXFS_POOL_FUZZ_ITERS="$iters" NXFS_FUZZ_SEED="$seed" \
            cargo test $R $F $TI --lib pool_tests::fuzz_mutated_pool -- --nocapture || exit 1
        envrun 11_pool_fuzz.log NXFS_POOL_FUZZ_ITERS="$iters" NXFS_FUZZ_SEED="$seed" \
            cargo test $R $F $TI --lib pool_raidz_tests::fuzz_mutated_raidz -- --nocapture || exit 1
    done
    ;;
fuse)
    # Live FUSE mount checks on a fresh scratch image (needs /dev/fuse).
    L=12_fuse_mount_checks.log
    D=${1:?scratch dir}
    run $L cargo build --features fuse
    rm -f "$D/check.img"
    mkdir -p "$D/mnt"
    run $L "$DEBUG_BIN" mkfs "$D/check.img" 16384
    run $L scripts/fuse-mount-checks.sh "$DEBUG_BIN" "$D/check.img" "$D/mnt"
    rm -rf "$D/batched"
    mkdir -p "$D/batched"
    run $L scripts/fuse-batched-checks.sh "$DEBUG_BIN" "$D/batched"
    run $L scripts/pool-member-checks.sh "$DEBUG_BIN" "$D/members"
    rm -rf "$D/members"
    ;;
bootfuzz)
    # Boot reader on mutated images, one batch per seed
    # (NXFS_BOOT_FUZZ_SEED; use odd seeds).
    iters=${1:?iters}
    shift
    for seed in "$@"; do
        envrun 13_boot_reader_fuzz.log NXFS_BOOT_FUZZ_ITERS="$iters" NXFS_BOOT_FUZZ_SEED="$seed" \
            cargo test --release $F $TI --lib boot_reader_on_mutated -- --nocapture || exit 1
    done
    ;;
fsx)
    # fsx (5,000 verified ops) and an 8-process fsstress on a FUSE mount.
    TMPDIR=${1:?scratch dir} run 14_fsx_fsstress.log scripts/run_fsx_fsstress.sh
    ;;
jepsen)
    # SIGKILL the FUSE process mid-workload, fsck after every round.
    TMPDIR=${1:?scratch dir} run 15_jepsen_kill9.log scripts/jepsen_metadata_fuzz.sh "${2:?rounds}"
    ;;
perf)
    # Bounded throughput, metadata and fsync latency (fio is not available).
    TMPDIR=${1:?scratch dir} run 16_performance.log scripts/perf.sh
    ;;
plaintest)
    # Default features only, as a downstream user or packager runs it.
    run 17_plain_cargo_test.log cargo test --no-fail-fast
    ;;
package)
    # The published crate must pass its own tests.
    D=${1:?scratch dir}
    L=18_package.log
    run $L cargo package --allow-dirty --no-verify --offline
    rm -rf "${D:?}/pkg"
    mkdir -p "$D/pkg"
    VER=$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)
    run $L tar -xzf "$TARGET_DIR/package/nxfs-$VER.crate" -C "$D/pkg"
    run $L bash -c "cd '$D/pkg/nxfs-$VER' && CARGO_TARGET_DIR='$D/pkg-target' cargo test --offline --no-fail-fast"
    ;;
pjdfstest)
    P=${1:?pjdfstest checkout}
    D=${2:?scratch dir}
    run 19_pjdfstest.log cargo build --release --features fuse
    run 19_pjdfstest.log scripts/run_pjdfstest.sh "$RELEASE_BIN" "$P" "$D" "$E/pjdfstest"
    # The raw TAP files carry paths: sanitize them like every log.
    for f in "$E"/pjdfstest/*.tap; do
        sed -i -e "s|$PWD|<repo>|g" -e "s|${SCRATCH:-/nonexistent-scratch}|<scratchpad>|g" -e "s|$HOME|<home>|g" "$f"
    done
    python3 -I scripts/pjdfstest_classify.py "$E/pjdfstest" --uid "$(id -u)" > "$E/pjdfstest/SUMMARY.txt"
    ;;
select)
    # Map changed files to tier-2 add-ons (docs/TESTING.md 1).
    base=${1:?base commit}
    files=$(git diff --name-only "$base" -- . ; git ls-files --others --exclude-standard)
    need() { printf '%s\n' "$files" | grep -qE "$1"; }
    echo "changed files:"; printf '  %s\n' $files
    code=0
    need '^(src|tests)/|^Cargo' && code=1
    echo "tier1: $([ $code = 1 ] && echo required || echo 'not required (no code change)')"
    need '^src/engine/(store|fs|btree|node|format)\.rs|^src/engine/fs/(prealloc|xattr|subvol)\.rs|^src/storage\.rs' && echo "t2-core: required (transaction, allocation, refcount or format code)"
    need '^src/engine/(fsck)\.rs|^src/engine/fs/repair\.rs' && echo "t2-fsck: required"
    need '^src/engine/(pool|gf256)\.rs|^src/engine/fs/pool_ops\.rs|^src/gf256\.rs' && echo "t2-pool: required"
    need '^src/engine/boot\.rs|^src/lz4\.rs' && echo "t2-boot: required"
    need '^src/main\.rs|^scripts/fuse-mount-checks\.sh' && echo "t2-fuse: required"
    need '^src/main\.rs' && echo "t2-posix: required if namespace, permission or attribute behaviour changed"
    need '^Cargo\.toml|^rust-toolchain|^tests/' && echo "t2-pkg: required"
    need '^src/engine/format\.rs' && echo "tier3: required (on-disk format code changed)"
    true
    ;;
targeted)
    run 20_targeted.log cargo test --release $F $TI --lib -- --nocapture "$@"
    ;;
nexos-sim)
    L=21_nexos_sim_stack.log
    # One compiler process for all of the tests needs more than the others.
    [ "$CAP_KB" -ge 13000000 ] || CAP_KB=13000000
    envrun $L NXFS_STACK_PROFILE=nexos-sim cargo test --profile nexos-sim --no-default-features --lib engine::stack_budget_tests -- --nocapture --test-threads=1
    ;;
tier1)
    "$GATES" env && "$GATES" fmt && "$GATES" release \
        && run 06_release.log cargo test --release $F $TI --test cli \
        && "$GATES" nostd
    ;;
t2-core)
    D=${1:?scratch dir}
    "$GATES" debug && "$GATES" fuzz rel 5000 1001 1003 1005 1007 \
        && "$GATES" windows 5000 7001 7003 \
        && "$GATES" heavy 92 138 && "$GATES" heavy 230 276 \
        && TMO=900 "$GATES" fsx "$D" && TMO=900 "$GATES" jepsen "$D" 10
    ;;
t2-fsck)
    "$GATES" fuzz rel 5000 1001 1003 1005 1007 && "$GATES" windows 5000 7001 7003
    ;;
t2-pool)
    "$GATES" poolfuzz rel 5000 9001 9003 && "$GATES" poolfuzz dbg 2000 9501
    ;;
t2-boot)
    "$GATES" bootfuzz 5000 11 13
    ;;
t2-fuse)
    D=${1:?scratch dir}
    "$GATES" fuse "$D" && TMO=900 "$GATES" fsx "$D"
    ;;
t2-posix)
    TMO=5400 "$GATES" pjdfstest "${1:?pjdfstest dir}" "${2:?scratch dir}"
    ;;
t2-pkg)
    "$GATES" plaintest && "$GATES" package "${1:?scratch dir}"
    ;;
quick | full)
    exec python3 "$(dirname "$GATES")/test-run.py" "$stage" "$@"
    ;;
tier3)
    D=${1:?scratch dir}
    P=${2:?pjdfstest dir}
    "$GATES" tier1 && "$GATES" debug && "$GATES" plaintest && "$GATES" package "$D" || exit 1
    # The last chunk is open-ended (ranges are clamped): the sweep's event
    # count grows when tree shapes change (384 since the balanced splits), and every crash point must be swept.
    for r in 0:46 46:92 92:138 138:184 184:230 230:276 276:322 322:369 369:1000000; do
        "$GATES" heavy "${r%:*}" "${r#*:}" || exit 1
    done
    "$GATES" fuzz rel 5000 $(seq 1001 2 1079) && "$GATES" fuzz dbg 2000 $(seq 5001 2 5059) \
        && "$GATES" windows 5000 $(seq 7001 2 7019) \
        && "$GATES" poolfuzz rel 5000 $(seq 9001 2 9019) && "$GATES" poolfuzz dbg 2000 $(seq 9501 2 9509) \
        && "$GATES" bootfuzz 5000 $(seq 11 2 29) \
        && "$GATES" fuse "$D" && TMO=900 "$GATES" fsx "$D" && TMO=900 "$GATES" jepsen "$D" 10 \
        && TMO=900 "$GATES" perf "$D" && TMO=5400 "$GATES" pjdfstest "$P" "$D"
    ;;
*)
    echo "unknown stage $stage" >&2
    exit 2
    ;;
esac
st=$?
# A composite stage fails with its failed sub-stage; any other stage fails
# if any of its commands failed.
[ "$st" -eq 0 ] || exit "$st"
exit "$FAILED"
