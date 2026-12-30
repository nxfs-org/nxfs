#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade

"""Classify pjdfstest output (`prove -v`, one .tap file per test directory)
from an unprivileged or root run on an nxfs FUSE mount.

    scripts/pjdfstest_classify.py <dir> [--uid N] [--prefix P]

Reads <dir>/<P><name>.tap (default prefix: none, and files whose name starts
with "before-fixes-" are skipped). Every assertion line is counted once:

  ok           passed
  todo         "not ok ... # TODO": pjdfstest marks the behaviour as allowed
               either way (not a failure, not a pass)
  privilege    (non-root only, --uid != 0) a step that needs root: switching
               uid/gid (-u/-g), chown/lchown to an owner other than --uid,
               or block/char mknod. Under --uid 0 nothing is excluded here.
  after        any later failure in the same .t file after a privilege exclusion
               (non-root) or an earlier primary failure: not evaluated directly
  other        primary real failure (first non-TODO non-privileged failure in
               each .t file)

Per .t file it also reports, as findings:
  dubious      prove saw a non-zero exit status ("Dubious, test returned",
               or "Result: FAIL" without classified privilege/other findings)
  stderr       a test's cleanup failed ("rm: cannot remove ...")
and counts trivial files: a plan of "1..1" with only "ok 1" (pjdfstest's
way of skipping a test that does not apply to the platform).

Exit status: 0 only if there are no "other", "dubious" or "stderr" findings.
"""
import argparse
import collections
import glob
import os
import re
import sys

HEADER = re.compile(r"^(\S+\.t) \.\.")
ASSERT = re.compile(r"^(not ok|ok) (\d+)")


def privileged(msg, uid):
    if uid == 0:
        return False
    if re.search(r"['\s]-[ug] ", msg) or "not root" in msg:
        return True
    m = re.search(r"tried '(l?chown) \S+ (-?\d+) (-?\d+)'", msg)
    if m and m.group(2) != str(uid):
        return True
    return bool(re.search(r"tried 'mknod \S+ [bc] ", msg))


def classify(tap_dir, uid=1000, prefix=""):
    tot = collections.Counter()
    findings = []
    trivial = collections.Counter()
    files = collections.Counter()
    names = []

    for path in sorted(glob.glob(os.path.join(tap_dir, prefix + "*.tap"))):
        name = os.path.basename(path)[len(prefix):-4]
        if not prefix and name.startswith("before-fixes-"):
            continue
        names.append(name)
        cur, plan, oks, notoks = None, None, 0, 0
        priv_seen, fail_seen = False, False
        file_priv, file_bad, saw_result_fail = 0, 0, False

        def close():
            if cur is None:
                return
            files[name] += 1
            if plan == 1 and oks == 1 and notoks == 0:
                trivial[name] += 1

        with open(path, errors="replace") as fh:
            for line in fh:
                h = HEADER.match(line)
                if h:
                    close()
                    cur = (
                        os.path.basename(os.path.dirname(h.group(1)))
                        + "/"
                        + os.path.basename(h.group(1))
                    )
                    plan, oks, notoks, priv_seen, fail_seen = None, 0, 0, False, False
                    continue
                if line.startswith("1..") and cur and plan is None:
                    try:
                        plan = int(line.strip()[3:])
                    except ValueError:
                        pass
                    continue
                if line.startswith("Dubious, test returned"):
                    tot[(name, "dubious")] += 1
                    file_bad += 1
                    findings.append((name, cur, "dubious: " + line.strip()))
                    continue
                if line.startswith("rm: cannot remove"):
                    tot[(name, "stderr")] += 1
                    file_bad += 1
                    findings.append((name, cur, "stderr: " + line.strip()))
                    continue
                if line.strip() == "Result: FAIL":
                    saw_result_fail = True
                    continue
                m = ASSERT.match(line)
                if m:
                    cur = cur or "<unknown>"
                    if m.group(1) == "ok":
                        oks += 1
                        tot[(name, "ok")] += 1
                        continue
                    kind = "not ok"
                elif line.startswith("not ok "):
                    cur = cur or "<unknown>"
                    kind = "not ok"
                else:
                    continue

                if kind == "not ok" and cur is not None:
                    notoks += 1
                    msg = line.strip()
                    if "# TODO" in msg:
                        tot[(name, "todo")] += 1
                    elif privileged(msg, uid):
                        priv_seen = True
                        file_priv += 1
                        tot[(name, "privilege")] += 1
                    elif priv_seen or fail_seen:
                        tot[(name, "after")] += 1
                    else:
                        fail_seen = True
                        file_bad += 1
                        tot[(name, "other")] += 1
                        findings.append((name, cur, "other: " + msg[:200]))
        close()

        if saw_result_fail and file_bad == 0 and (uid == 0 or file_priv == 0):
            tot[(name, "dubious")] += 1
            findings.append(
                (name, cur or name, "dubious: Result: FAIL without classified failure")
            )

    cols = ["ok", "todo", "privilege", "after", "other", "dubious", "stderr"]
    lines = []
    lines.append(f"{'dir':16} {'files':>5} {'trivial':>7} " + " ".join(f"{c:>9}" for c in cols))
    for n in sorted(names):
        lines.append(
            f"{n:16} {files[n]:>5} {trivial[n]:>7} "
            + " ".join(f"{tot[(n, c)]:>9}" for c in cols)
        )
    sums = {c: sum(tot[(n, c)] for n in names) for c in cols}
    lines.append(
        f"{'TOTAL':16} {sum(files.values()):>5} {sum(trivial.values()):>7} "
        + " ".join(f"{sums[c]:>9}" for c in cols)
    )
    asserted = sum(sums[c] for c in ["ok", "todo", "privilege", "after", "other"])
    if asserted:
        if uid == 0:
            lines.append(
                f"assertions {asserted}: passed {sums['ok']} ({100 * sums['ok'] / asserted:.1f}%), "
                f"privilege {sums['privilege']}, "
                f"after {sums['after']} ({100 * sums['after'] / asserted:.1f}%), "
                f"todo {sums['todo']}, failed {sums['other']}"
            )
        else:
            lines.append(
                f"assertions {asserted}: passed {sums['ok']} ({100 * sums['ok'] / asserted:.1f}%), "
                f"not evaluated (privilege + after) {sums['privilege'] + sums['after']} "
                f"({100 * (sums['privilege'] + sums['after']) / asserted:.1f}%), "
                f"todo {sums['todo']}, failed {sums['other']}"
            )
    lines.append("--- findings ---")
    for f in findings:
        lines.append(" ".join(str(x) for x in f))
    bad = sums["other"] + sums["dubious"] + sums["stderr"]
    return {
        "names": sorted(names),
        "files": files,
        "trivial": trivial,
        "tot": tot,
        "sums": sums,
        "findings": findings,
        "exit_code": 1 if bad else 0,
        "output": "\n".join(lines),
    }


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("dir")
    ap.add_argument("--uid", type=int, default=1000)
    ap.add_argument("--prefix", default="")
    a = ap.parse_args()

    res = classify(a.dir, uid=a.uid, prefix=a.prefix)
    print(res["output"])
    sys.exit(res["exit_code"])


if __name__ == "__main__":
    main()
