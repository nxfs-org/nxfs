#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade

"""Run the NXFS checks as many small jobs over all CPUs.

    GATES_DIR=<evidence dir> scripts/test-run.py quick
    GATES_DIR=<evidence dir> scripts/test-run.py full <scratch dir> <pjdfstest dir>

quick   target: 10 minutes on an idle 4-core/8-thread machine. It is meant to
        find what `full` would find, before `full` is started: every library,
        command line and frontend test, the live checks in all modes, and a
        part of every random campaign of `full`. The part moves on with every
        run, so ten green quick runs have seen a third or more of the campaigns.
full    everything `gates.sh tier3` runs, with the same tests, seeds and
        iteration counts, plus the long matrices, all live modes and the
        differential fuzzer. docs/TESTING.md 1.

Order: what fails fast and often comes first (seeds in tests/seeds.txt, jobs
that failed in the last run, compile checks, live checks), then the tests,
then the campaigns, whose jobs are mixed so that each of them starts early.
The first failure stops the run; --keep-going collects all of them.

Options:
  --plan        build, print all jobs, run none
  --resume      skip jobs that passed before in this GATES_DIR with the same
                binary, arguments and environment
  --keep-going  do not stop at the first failure
  --only REGEX  only jobs whose name matches (all builds are made)
  --skip REGEX  no jobs, and no builds, whose name matches
  --jobs N      CPUs to use (default: all)   --mem MB   memory to use
  --round N     which part of the campaigns `quick` takes (default: the next)

Every test runs in its own process, with a memory cap (CAP_KB) and a time
limit (TMO seconds), and must say that exactly one test passed. GATES_DIR gets
results.jsonl (one line per job: elapsed and CPU seconds, peak memory),
run.log and the output of every job, with paths redacted. target/test-run
keeps job times, the last failures and the round of `quick`.
"""

import argparse
import hashlib
import json
import os
import re
import resource
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TARGET = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target"))
TARGET = TARGET if TARGET.is_absolute() else ROOT / TARGET
STATE = TARGET / "test-run"
CAP = int(os.environ.get("CAP_KB", 8_000_000)) * 1024
TMO = int(os.environ.get("TMO", 3600))
TI = ["--features", "test-internals"]
# Tests copy devices of tens of megabytes. By default glibc maps and unmaps each
# copy, and the page faults were a third of the time of the pool tests.
MALLOC = {"MALLOC_MMAP_THRESHOLD_": "1073741824", "MALLOC_TRIM_THRESHOLD_": "4294967296",
          "MALLOC_TOP_PAD_": "67108864"}
ONE_PASSED = r"test result: ok\. 1 passed; 0 failed; 0 ignored"
NOSTD = ["x86_64-unknown-none", "aarch64-unknown-none", "riscv64gc-unknown-none-elf", "x86_64-unknown-uefi"]

# --- the campaigns of tier 3 (gates.sh tier3) and of the long matrices ---
# name: (binary, test filter, variables of each job)
def seeds(first, last):
    return range(first, last + 1, 2)


def env(**kw):
    return {k: str(v) for k, v in kw.items()}


CAMPAIGNS = {
    "boot-fuzz": ("release", "boot_reader_on_mutated",
                  [env(NXFS_BOOT_FUZZ_ITERS=5000, NXFS_BOOT_FUZZ_SEED=s) for s in seeds(11, 29)]),
    "windows": ("release", "crash_tests::fsck_windows",
                [env(NXFS_WINDOW_ITERS=5000, NXFS_FUZZ_SEED=s) for s in seeds(7001, 7019)]),
    "fuzz": ("release", "crash_tests::fuzz",
             [env(NXFS_FUZZ_ITERS=5000, NXFS_FUZZ_SEED=s) for s in seeds(1001, 1079)]),
    "fuzz-checked": ("checked", "crash_tests::fuzz",
                     [env(NXFS_FUZZ_ITERS=2000, NXFS_FUZZ_SEED=s) for s in seeds(5001, 5059)]),
    "pool-fuzz": ("release", "pool_tests::fuzz_mutated_pool",
                  [env(NXFS_POOL_FUZZ_ITERS=5000, NXFS_FUZZ_SEED=s) for s in seeds(9001, 9019)]),
    "raidz-fuzz": ("release", "pool_raidz_tests::fuzz_mutated_raidz",
                   [env(NXFS_POOL_FUZZ_ITERS=5000, NXFS_FUZZ_SEED=s) for s in seeds(9001, 9019)]),
    "pool-fuzz-checked": ("checked", "pool_tests::fuzz_mutated_pool",
                          [env(NXFS_POOL_FUZZ_ITERS=2000, NXFS_FUZZ_SEED=s) for s in seeds(9501, 9509)]),
    "raidz-fuzz-checked": ("checked", "pool_raidz_tests::fuzz_mutated_raidz",
                           [env(NXFS_POOL_FUZZ_ITERS=2000, NXFS_FUZZ_SEED=s) for s in seeds(9501, 9509)]),
    # The last piece is open-ended: ranges are clamped, and the number of
    # events grows when tree shapes change.
    "heavy-sweep": ("release", "crash_sweep_multilevel",
                    [env(NXFS_SWEEP_RANGE=f"{lo}:{lo + 6}") for lo in range(0, 384, 6)]
                    + [env(NXFS_SWEEP_RANGE="384:1000000")]),
    # Two tests: with and without members that come and go.
    "histories": ("release", "pool_history_tests::nothing_",
                  [env(NXFS_FIRST=f, NXFS_HISTORIES=50) for f in range(190000, 194000, 50)]),
    "sessions": ("release", "hunt7::random_sessions_long",
                 [env(NXFS_FIRST=f, NXFS_COUNT=100) for f in range(10000, 14000, 100)]),
    "moving": ("release", "hunt7::members_come_and_go_long",
               [env(NXFS_FIRST=f, NXFS_COUNT=100) for f in range(10000, 14000, 100)]),
    "failed-call": ("release", "calls_after_a_failed_call_long",
                    [env(NXFS_SHARD=f"{i}/100") for i in range(100)]),
    "space": ("release", "every_commit_of_random_histories",
              [env(NXFS_FIRST=f, NXFS_HISTORIES=50) for f in range(1000, 3000, 50)]),
    "repair": ("release", "seeded_repair_fuzz_long",
               [env(NXFS_REPAIR_SEED=f, NXFS_REPAIR_SEEDS=20) for f in range(1000, 1800, 20)]),
    "repair-io": ("release", "repair_survives_random_read_errors_long",
                  [env(NXFS_REPAIR_SEED=f, NXFS_REPAIR_SEEDS=200) for f in range(1000, 9000, 200)]),
    "late-cut": ("release", "a_power_cut_after_a_member_failed_long",
                 [env(NXFS_SHARD=f"{i}/30") for i in range(30)]),
    "pool-faults": ("release", "pool_fault_model_long", [env(NXFS_SHARD=f"{i}/40") for i in range(40)]),
    "full-volume": ("release", "full_volume_never_fails_a_commit_long",
                    [env(NXFS_SHARD=f"{i}/33") for i in range(33)]),
}
# How much of a campaign one quick run takes: one job in so many.
QUICK = {"boot-fuzz": 1, "windows": 5, "fuzz": 5, "fuzz-checked": 5, "pool-fuzz": 2, "raidz-fuzz": 5,
         "pool-fuzz-checked": 2, "raidz-fuzz-checked": 5, "heavy-sweep": 16, "histories": 10,
         "sessions": 10, "moving": 10, "failed-call": 50, "space": 10, "repair": 10, "repair-io": 10,
         "late-cut": 10, "pool-faults": 10, "full-volume": 11}
# Long tests of the suite that take their cases from a variable: one job each.
SPLIT = {"alloc_skip2_tests::skipping_full_stretches_changes_no_allocation_on_more_volumes":
         [env(NXFS_ALLOC_SKIP_SEEDS=f"{s},1") for s in range(1, 9)]}  # default: 1,8 (KINDS)
LIVE_MODES = [(enc, opt) for enc in ("", "1") for opt in ("", "writeback", "threads=1")]
TIMED = {"big-io"}  # live checks with a limit on latency
FUZZ_SEEDS = range(9501, 9661)  # differential fuzzer, 1,500 steps each
CORPUS = {"boot-fuzz", "fuzz", "histories", "sessions", "moving", "space", "repair", "repair-io", "windows", "pool-fuzz",
          "raidz-fuzz"}


class Job:
    """cmd runs with env; `expect` must be in the output (once per `count`)."""

    def __init__(self, name, cmd, env=None, expect=None, cpus=1.0, mem=None, lane=None, prio=50,
                 key=None, then=None, after=None, cwd=None, tmo=None):
        self.name, self.cmd, self.env = name, [str(c) for c in cmd], env or {}
        self.expect, self.cpus, self.mem, self.lane = expect, cpus, mem, lane
        self.prio, self.key, self.cwd, self.tmo = prio, key, cwd or ROOT, tmo or TMO
        self.then = then  # a build: called with the output, returns more jobs
        self.after = after  # called when the job has passed

    def ident(self):
        return hashlib.sha256(json.dumps([self.key, self.cmd, self.env]).encode()).hexdigest()[:16]


DIGESTS = {}


def digest(path):
    st = Path(path).stat()
    at = (str(path), st.st_mtime_ns, st.st_size)
    if at not in DIGESTS:
        DIGESTS[at] = hashlib.sha256(Path(path).read_bytes()).hexdigest()[:16]
    return DIGESTS[at]


def load(path, default):
    try:
        return json.loads(path.read_text())
    except (OSError, ValueError):
        return default


def save(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.with_suffix(".new").write_text(json.dumps(value))
    path.with_suffix(".new").replace(path)


def read_results(path):
    """The lines of results.jsonl. A crash of the machine can leave a damaged one: that job runs again."""
    out = []
    for line in path.read_text(errors="replace").splitlines() if path.exists() else []:
        try:
            out.append(json.loads(line))
        except ValueError:
            pass
    return out


def tree_id():
    """The sources: HEAD and what differs from it."""
    git = lambda *a: subprocess.run(["git", *a], cwd=ROOT, capture_output=True).stdout
    h = hashlib.sha256(git("rev-parse", "HEAD") + git("diff", "HEAD"))
    for f in sorted(git("ls-files", "-o", "--exclude-standard").splitlines()):
        h.update(f + b"\0" + (ROOT / f.decode()).read_bytes())
    return h.hexdigest()[:16]


class Runner:
    def __init__(self, args, out):
        self.args, self.out = args, out
        self.jobs, self.running, self.done, self.failed = [], [], [], []
        self.names = set()
        self.times = load(STATE / "times.json", {})
        self.last_failed = load(STATE / "failed.json", [])
        self.cpus = args.jobs or os.cpu_count()
        free = int(re.search(r"MemAvailable:\s+(\d+)", Path("/proc/meminfo").read_text())[1]) // 1024
        self.mem = args.mem or free * 8 // 10
        self.logs = out / "jobs"
        self.logs.mkdir(parents=True, exist_ok=True)
        self.results = out / "results.jsonl"
        self.passed, self.fresh = set(), args.resume and self.results.exists()
        if args.resume and self.results.exists():
            for r in read_results(self.results):
                (self.passed.add if r["ok"] else self.passed.discard)(r["id"])
        self.skipped, self.start, self.stop = 0, time.time(), None
        home, user = str(Path.home()), os.environ.get("USER", "")
        self.redact = [(str(ROOT), "<repo>"), (str(args.scratch or "/nonexistent"), "<scratchpad>"), (home, "~")]
        if user:
            self.redact.append((user, "<user>"))

    def clean(self, text):
        for a, b in self.redact:
            text = text.replace(a, b)
        return text

    def say(self, text):
        line = f"{time.strftime('%H:%M:%S')} {self.clean(text)}"
        print(line, flush=True)
        with open(self.out / "run.log", "a") as f:
            f.write(line + "\n")

    def add(self, *jobs):
        for j in jobs:
            assert j.name not in self.names, f"two jobs named {j.name}"
            self.names.add(j.name)
            if self.args.skip and re.search(self.args.skip, j.name):
                continue
            if self.args.only and not j.then and not re.search(self.args.only, j.name):
                continue
            if self.args.plan and not j.then:
                e = " ".join(f"{k}={v}" for k, v in sorted(j.env.items()))
                print(self.clean(f"{j.name}\t{e}\t{' '.join(j.cmd)}"))
                continue
            if not j.then and j.key and j.ident() in self.passed:
                self.skipped += 1
                continue
            if j.name in self.last_failed:
                j.prio = min(j.prio, 1)
            self.jobs.append(j)

    def cost(self, j):
        t = self.times.get(j.name, {})
        return t.get("s", 0), (j.mem or t.get("mb", 400)) + 50

    def pick(self):
        """The next job that fits: by priority, then the longest one first."""
        used = sum(r.cpus for r in self.running)
        mem = sum(r.need for r in self.running)
        lanes = {r.lane for r in self.running if r.lane}
        for j in sorted(self.jobs, key=lambda j: (j.prio, -self.cost(j)[0])):
            j.need = self.cost(j)[1]
            if j.lane and j.lane in lanes:
                continue
            if self.running and (used + j.cpus > self.cpus or mem + j.need > self.mem):
                # Do not let small jobs keep a large one waiting for ever.
                return None
            return j
        return None

    def launch(self, j):
        self.jobs.remove(j)
        j.log = self.logs / (re.sub(r"[^\w.=,:+-]+", "_", j.name)[:180] + ".log")
        j.raw = tempfile.TemporaryFile()
        e = {**os.environ, **(MALLOC if j.expect == ONE_PASSED else {}), **j.env}

        def limits():
            resource.setrlimit(resource.RLIMIT_AS, (CAP, CAP))

        j.t0 = time.time()
        j.proc = subprocess.Popen(j.cmd, cwd=j.cwd, env=e, stdin=subprocess.DEVNULL, stdout=j.raw,
                                  stderr=subprocess.STDOUT, start_new_session=True, preexec_fn=limits)
        j.why = None
        self.running.append(j)

    def reap(self):
        """Wait until a job ends, or at most a minute."""
        until = time.time() + 60
        while time.time() < until:
            for j in self.running:
                pid, st, ru = os.wait4(j.proc.pid, os.WNOHANG)
                if pid:
                    j.proc.returncode = os.waitstatus_to_exitcode(st)
                    self.running.remove(j)
                    return self.finish(j, ru)
                if time.time() - j.t0 > j.tmo and not j.why:
                    j.why = f"no end after {j.tmo} s"
                    os.killpg(j.proc.pid, signal.SIGKILL)
            time.sleep(0.02)

    def finish(self, j, ru):
        secs = time.time() - j.t0
        j.raw.seek(0)
        text = j.raw.read().decode(errors="replace")
        j.raw.close()
        rc = j.proc.returncode
        why = j.why or (f"exit {rc}" if rc else None)
        if not why and j.expect and not re.search(j.expect, text):
            why = f"output has no /{j.expect}/"
        cpu = ru.ru_utime + ru.ru_stime
        e = "".join(f"{k}={v} " for k, v in j.env.items())
        j.log.write_text(self.clean(f"## {e}{' '.join(j.cmd)}\n{text}\nexit {rc}\n"))
        killed = self.stop and j.why == "stopped"
        if not killed:
            with open(self.results, "a") as f:
                f.write("\n" if self.fresh else "")  # a run before this one may have ended inside a line
                self.fresh = False
                f.write(json.dumps(dict(name=j.name, id=j.ident(), ok=not why, s=round(secs, 2), cpu=round(cpu, 2),
                                        mb=ru.ru_maxrss // 1024, at=round(j.t0 - self.start, 1), env=j.env)) + "\n")
        if why:
            if not killed:
                self.failed.append(j)
                self.say(f"FAIL {j.name} after {secs:.0f} s ({why}), {time.time() - self.start:.0f} s into the run: "
                         f"{self.clean(str(j.log))}")
                tail = [x for x in text.splitlines() if re.search(r"panicked|^FAIL|^error|failed seeds|left:|right:", x)]
                for x in (tail or text.splitlines()[-5:])[:8]:
                    self.say(f"     {x[:300]}")
            return
        self.done.append(j)
        self.times[j.name] = dict(s=round(secs, 2), mb=ru.ru_maxrss // 1024)
        if j.after:
            j.after()
        if j.then:
            self.say(f"finished {j.name} in {secs:.0f} s")
            self.add(*(j.then(text) or []))

    def run(self):
        last = 0
        while self.jobs or self.running:
            if self.failed and not self.args.keep_going and not self.stop:
                self.stop = time.time()
                for j in self.running:
                    j.why = "stopped"
                    os.killpg(j.proc.pid, signal.SIGTERM)
                self.say(f"stopped: {len(self.jobs) + len(self.running)} jobs were left")
            if self.stop:
                if not self.running:
                    break
            else:
                while j := self.pick():
                    self.launch(j)
            if self.running:
                self.reap()
            if time.time() - last > 60:
                last = time.time()
                self.say(f"{len(self.done)} done, {len(self.running)} running, {len(self.jobs)} waiting; "
                         f"load {os.getloadavg()[0]:.1f}")
        save(STATE / "times.json", self.times)
        ran = {j.name for j in self.done}
        save(STATE / "failed.json",
             [j.name for j in self.failed] + [n for n in self.last_failed if n not in ran and n in self.names
                                              and n not in {j.name for j in self.failed}])
        return not self.failed


# --- what to run ---


class Plan:
    def __init__(self, r, args):
        self.r, self.a, self.quick, self.tree = r, args, args.what == "quick", tree_id()
        self.tmp = STATE / "tmp"
        shutil.rmtree(self.tmp, ignore_errors=True)
        self.tmp.mkdir(parents=True)
        rounds = load(STATE / "round.json", 0)
        self.round = args.round if args.round is not None else rounds
        if self.quick and args.round is None and not args.plan:
            save(STATE / "round.json", rounds + 1)
        if self.quick:
            r.say(f"quick, round {self.round}")

    def cargo(self, name, *args, then=None, prio=10, lane="dev", tdir=None, cpus=1.0, **kw):
        """A cargo command. Those that use one build directory wait for each other."""
        extra = {"CARGO_TARGET_DIR": str(tdir)} if tdir else {}
        return Job(name, ["cargo", *args], env=extra, prio=prio, lane=lane, cpus=cpus, mem=2500, key=self.tree, then=then,
                   **kw)

    @staticmethod
    def binaries(text):
        """Test binaries (by target name) and programs of `cargo --message-format=json`."""
        out = {}
        for line in text.splitlines():
            m = json.loads(line) if line.startswith("{") else {}
            if m.get("reason") == "compiler-artifact" and m.get("executable"):
                kind = m["target"]["kind"][0]
                out[("test " if m["profile"]["test"] else "") + kind + " " + m["target"]["name"]] = m["executable"]
        return out

    def keep(self, path, name):
        """A copy that a later build does not replace."""
        to = STATE / "bin" / name
        to.parent.mkdir(parents=True, exist_ok=True)
        to.unlink(missing_ok=True)
        shutil.copy2(path, to)
        return to

    @staticmethod
    def tests(binary, *flt, ignored=False):
        out = subprocess.run([str(binary), "--list", *flt, *(["--ignored"] if ignored else [])], cwd=ROOT,
                             capture_output=True, text=True, check=True).stdout
        return [x[:-6] for x in out.splitlines() if x.endswith(": test")]

    def each_test(self, stage, binary, prio, *flt, cwd=None):
        """One job per test that is not ignored."""
        off = set(self.tests(binary, *flt, ignored=True))
        for t in self.tests(binary, *flt):
            if t in off:
                continue
            for e in SPLIT.get(t.removeprefix("engine::"), [{}]):
                tag = "".join(f" {v}" for v in e.values())
                yield Job(f"{stage} {t}{tag}", [binary, "--exact", t, "--test-threads=1", "--nocapture"],
                          env=e, expect=ONE_PASSED, prio=prio, key=digest(binary), cwd=cwd)

    def campaign(self, name, binary, every=1):
        _, flt, envs = CAMPAIGNS[name]
        names = self.tests(binary, flt)
        assert names, f"{name}: no test matches {flt}"
        key = digest(binary)
        for i, e in enumerate(envs):
            if (i + self.round) % every:
                continue
            for t in names:
                tag = ",".join(e.values())
                short = "" if len(names) == 1 else " " + t.split("::")[-1]
                # Mixed: job i of each campaign comes before job i+1 of any.
                yield Job(f"{name} {tag}{short}", [binary, "--exact", t, "--include-ignored", "--test-threads=1", "--nocapture"],
                          env=e, expect=ONE_PASSED, prio=60 + i / len(envs), key=key)

    def corpus(self, binary):
        """Seeds that once failed (tests/seeds.txt): <campaign> VAR=value... # what it was"""
        for line in (ROOT / "tests/seeds.txt").read_text().splitlines():
            words = line.split("#")[0].split()
            if words:
                assert words[0] in CORPUS, line
                flt = CAMPAIGNS[words[0]][1]
                e = dict(w.split("=", 1) for w in words[1:])
                for t in self.tests(binary, flt):
                    yield Job(f"seed {' '.join(words)} {t.split('::')[-1]}",
                              [binary, "--exact", t, "--include-ignored", "--test-threads=1", "--nocapture"], env=e,
                              expect=ONE_PASSED, prio=5, key=digest(binary))

    def script(self, name, script, *args, prio=20, cpus=2.0, expect=None, **kw):
        cmd = [ROOT / "scripts" / script, *args]
        if script.endswith(".sh"):
            cmd = ["bash", *cmd]
        return Job(name, cmd, prio=prio, cpus=cpus, expect=expect, key=digest(ROOT / "scripts" / script) + self.tree, **kw)

    def live(self, binary, scratch, modes=LIVE_MODES, tag="live"):
        """One job per live check: most of their time is waiting. Checks that
        measure latency run last, and alone."""
        cases = re.findall(r'^run_case "([^"]+)"', (ROOT / "scripts/fuse-batched-checks.sh").read_text(), re.M)
        assert cases and TIMED <= set(cases)
        for enc, opt in modes:
            for case in cases:
                e = {"NXFS_CHECK_CASES": case}
                if enc:
                    e["NXFS_CHECK_ENCRYPTED"] = enc
                if opt:
                    e["NXFS_CHECK_OPTS"] = opt
                d = scratch / f"{tag}-{enc or 0}-{opt or 'default'}"
                alone = dict(prio=99, cpus=self.r.cpus) if case in TIMED else dict(prio=15, cpus=0.7)
                yield self.script(f"{tag} {'encrypted ' if enc else ''}{opt or 'default'} {case}", "fuse-batched-checks.sh",
                                  binary, d, env=e, expect=rf"(?m)^PASS {re.escape(case)}$", **alone)

    def diff_fuzz(self, binary, scratch, seeds, prio):
        for s in seeds:
            yield self.script(f"diff-fuzz {s}", "diff-fuzz.sh", binary, s, s, 1500, scratch / f"df-{s}", 1,
                              expect=r"ok: 1, failed: 0", prio=prio, cpus=1.0)

    # -- parts used by both --

    def static(self):
        a = ["--all-targets"]
        w = ["--", "-D", "warnings"]
        yield Job("fmt", ["cargo", "fmt", "--check"], prio=8, key=self.tree)
        for n, f in (("test-internals", TI), ("default", []), ("fuse", ["--features", "fuse"]),
                     ("no-default-features", ["--no-default-features"])):
            yield self.cargo(f"clippy {n}", "clippy", *a, *f, *w, prio=8)

    def build(self, name, profile, then, *args, lane=None, prio=2, **kw):
        flag = [] if profile == "dev" else ["--profile", profile]
        return self.cargo(f"build {name}", "test" if "--no-run" in args else "build", *flag, *args,
                          "--message-format=json", then=lambda text: then(self.binaries(text)), lane=lane or profile,
                          prio=prio, cpus=2.0, **kw)

    # -- quick --

    def quick_jobs(self):
        scratch = self.tmp

        def lib(b):
            lib = self.keep(b["test lib nxfs"], "lib-checked")
            yield from self.corpus(lib)
            yield from self.each_test("lib", lib, 30)
            cli = b["test test cli"]
            yield from self.each_test("cli", cli, 25)
            for n in CAMPAIGNS:
                yield from self.campaign(n, lib, QUICK[n])

        def fuse(b):
            nxfs = self.keep(b["bin nxfs"], "nxfs-fuse")
            yield from self.live(nxfs, scratch)
            yield self.script("live members", "pool-member-checks.sh", nxfs, scratch / "members", prio=15)
            part = 16
            yield from self.diff_fuzz(nxfs, scratch, [s for s in FUZZ_SEEDS if (s - FUZZ_SEEDS[0]) % 10 == self.round % 10][:part], 58)

        def bins(b):
            yield from self.each_test("bins", self.keep(b["test bin nxfs"], "bins-fuse"), 25)

        yield from self.static()
        for t in NOSTD:
            yield self.cargo(f"no_std check {t}", "check", "--lib", "--no-default-features", "--target", t, prio=9)
        yield self.build("checked tests", "checked", lib, *TI, "--no-run", "--lib", "--test", "cli", prio=1)
        f = TARGET / "fuse"
        yield self.build("nxfs with fuse", "release", fuse, "--features", "fuse", "--bin", "nxfs", lane="fuse", tdir=f)
        yield self.build("frontend tests", "release", bins, "--features", "fuse", "--no-run", "--bins", lane="fuse", tdir=f,
                         prio=3)

    # -- full --

    def full_jobs(self):
        d = Path(self.a.scratch).resolve()
        pjd = Path(self.a.pjdfstest).resolve()
        d.mkdir(parents=True, exist_ok=True)
        evidence = self.r.out
        fused = TARGET / "fuse"

        def release(b):
            lib = self.keep(b["test lib nxfs"], "lib-release")
            yield from self.corpus(lib)
            yield from self.each_test("release", lib, 30)
            yield from self.each_test("release cli", b["test test cli"], 25)
            for n, (profile, _, _) in CAMPAIGNS.items():
                if profile == "release":
                    yield from self.campaign(n, lib)

        def checked(b):
            lib = self.keep(b["test lib nxfs"], "lib-checked")
            for n, (profile, _, _) in CAMPAIGNS.items():
                if profile == "checked":
                    yield from self.campaign(n, lib)

        def shared(b):
            yield from self.each_test("shared-reads", self.keep(b["test lib nxfs"], "lib-shared"), 35)

        def suite(stage, prio, cwd=None):
            def then(b):
                for name, path in sorted(b.items()):
                    if name.startswith("test "):
                        yield from self.each_test(f"{stage} {name[5:].split()[0]}", path, prio, cwd=cwd)
            return then

        def live_debug(b):
            nxfs = self.keep(b["bin nxfs"], "nxfs-fuse-debug")
            s = d / "mount"
            shutil.rmtree(s, ignore_errors=True)
            (s / "mnt").mkdir(parents=True)
            subprocess.run([nxfs, "mkfs", s / "check.img", "16384"], check=True, stdout=subprocess.DEVNULL)
            yield self.script("debug mount checks", "fuse-mount-checks.sh", nxfs, s / "check.img", s / "mnt", prio=16)
            yield from self.live(nxfs, d, [("", "")], "debug live")
            yield self.script("debug live members", "pool-member-checks.sh", nxfs, d / "members-debug", prio=16)

        def live_release(b):
            nxfs = self.keep(b["bin nxfs"], "nxfs-fuse")
            yield from self.live(nxfs, d)
            yield self.script("live members", "pool-member-checks.sh", nxfs, d / "members", prio=16)
            yield from self.diff_fuzz(nxfs, d, FUZZ_SEEDS, 58)
            # Their own `cargo build` finds this one done.
            for n, args in (("run_fsx_fsstress.sh", []), ("jepsen_metadata_fuzz.sh", ["10"]), ("perf.sh", [])):
                tmp = d / n.split(".")[0]
                tmp.mkdir(exist_ok=True)
                how = dict(prio=98, cpus=self.r.cpus) if "perf" in n else dict(prio=17)
                yield self.script(n.split(".")[0], n, *args, env={"TMPDIR": str(tmp), "CARGO_TARGET_DIR": str(fused)},
                                  lane="fuse", **how)
            (d / "pjd").mkdir(exist_ok=True)
            yield self.script("pjdfstest", "run_pjdfstest.sh", nxfs, pjd, d / "pjd", evidence / "pjdfstest", prio=18,
                              expect=r"assertions \d+:.*failed 0", tmo=5400, after=classify)

        def classify():
            """As in gates.sh: the raw TAP files carry paths; and the summary by class."""
            taps = evidence / "pjdfstest"
            for f in taps.glob("*.tap"):
                f.write_text(self.r.clean(f.read_text(errors="replace")))
            with open(taps / "SUMMARY.txt", "w") as f:
                subprocess.run([sys.executable, "-I", ROOT / "scripts/pjdfstest_classify.py", taps, "--uid",
                                str(os.getuid())], stdout=f, check=True)

        def bins(b):
            yield from self.each_test("bins", self.keep(b["test bin nxfs"], "bins-fuse"), 25)

        def package(_):
            version = re.search(r'^version = "(.*)"', (ROOT / "Cargo.toml").read_text(), re.M)[1]
            at = d / "pkg"
            shutil.rmtree(at, ignore_errors=True)
            at.mkdir(parents=True)
            subprocess.run(["tar", "-xzf", TARGET / f"package/nxfs-{version}.crate", "-C", at], check=True)
            src, to = at / f"nxfs-{version}", d / "pkg-target"
            # Files in a package have a fixed date: cargo would take what an earlier run built for up to date.
            shutil.rmtree(to, ignore_errors=True)
            yield self.build("package tests", "dev", suite("package", 45, src), "--offline", "--no-run", lane="pkg", tdir=to,
                             cwd=src, prio=12)
            yield self.cargo("package doc tests", "test", "--offline", "--doc", tdir=to, cwd=src, lane="pkg", prio=13)

        yield from self.static()
        yield self.build("release tests", "release", release, *TI, "--no-run", "--lib", "--test", "cli", prio=1)
        yield self.build("nxfs with fuse", "release", live_release, "--features", "fuse", "--bin", "nxfs", lane="fuse",
                         tdir=fused, prio=2)
        yield self.build("frontend tests", "release", bins, "--features", "fuse", "--no-run", "--bins", lane="fuse",
                         tdir=fused, prio=3)
        yield self.build("checked tests", "checked", checked, *TI, "--no-run", "--lib", prio=4)
        yield self.build("shared-reads tests", "release", shared, "--features", "shared-reads", "--no-run", "--lib", prio=5)
        yield self.build("debug tests", "dev", suite("debug", 40), *TI, "--no-run", "--lib", "--bins", "--test", "*",
                         prio=9)
        yield self.build("nxfs debug with fuse", "dev", live_debug, "--features", "fuse", "--bin", "nxfs", lane="fuse",
                         tdir=fused, prio=9)
        yield self.build("plain tests", "dev", suite("plain", 45), "--no-run", prio=11)
        yield self.cargo("plain doc tests", "test", "--doc", prio=12)
        yield self.cargo("package", "package", "--allow-dirty", "--no-verify", "--offline", then=package, prio=11)
        for t in NOSTD:
            for rel in ([], ["--release"]):
                yield self.cargo(f"no_std build {t}{' release' if rel else ''}", "build", *rel, "--lib",
                                 "--no-default-features", "--target", t, prio=10, lane="release" if rel else "dev")
        sim = self.cargo("nexos-sim stack", "test", "--profile", "nexos-sim", "--no-default-features", "--lib",
                         "engine::stack_budget_tests", "--", "--nocapture", "--test-threads=1", lane="nexos", prio=14, cpus=2.0,
                         expect=r"test result: ok\. [1-9]\d* passed")
        sim.env["NXFS_STACK_PROFILE"] = "nexos-sim"
        yield sim


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("what", choices=["quick", "full"])
    p.add_argument("scratch", nargs="?")
    p.add_argument("pjdfstest", nargs="?")
    for o in ("--plan", "--resume", "--keep-going"):
        p.add_argument(o, action="store_true")
    p.add_argument("--only")
    p.add_argument("--skip")
    for o in ("--jobs", "--mem", "--round"):
        p.add_argument(o, type=int)
    a = p.parse_args()
    if a.what == "full" and not a.pjdfstest:
        p.error("full needs a scratch directory and a pjdfstest checkout")
    out = os.environ.get("GATES_DIR")
    if not out:
        p.error("set GATES_DIR to the evidence directory")
    out = Path(out).resolve()
    out.mkdir(parents=True, exist_ok=True)
    os.environ.setdefault("CARGO_BUILD_JOBS", "4")
    r = Runner(a, out)
    if not a.resume and r.results.exists():
        r.results.unlink()
    plan = Plan(r, a)
    subprocess.run(["bash", ROOT / "scripts/gates.sh", "env"], cwd=ROOT, check=True)
    r.add(*(plan.quick_jobs() if a.what == "quick" else plan.full_jobs()))
    ok = r.run()
    if a.plan:
        return 0 if ok else 1
    cpu = sum(x["cpu"] for x in read_results(r.results))
    r.say(f"{a.what}: {len(r.done)} jobs passed, {len(r.failed)} failed, {r.skipped} passed before, "
          f"{len(r.jobs)} not run; {(time.time() - r.start) / 60:.1f} min, {cpu / 60:.1f} CPU min")
    part = [f"--{o} {v}" for o, v in (("only", a.only), ("skip", a.skip)) if v]
    r.say(("PASS" if ok and not r.jobs else "FAIL") + (f" (a part: {' '.join(part)})" if part else ""))
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
