#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
"""stack-depth.py OBJECT [NUMBER] [FUNCTION]: the most stack that a call of the core takes.

Reads the frame of each function and the calls between them from the object of the
Rust core and adds the frames up along the deepest path from each nxfs_k_* function.
The result is an upper bound: such a path need not be possible. The calls of the shim
count with what is in SHIM.

Prints the NUMBER deepest calls and the path of FUNCTION, by default of the deepest.
Exit status 1: a path is deeper than the limits below, a function calls itself, also
through others, and is not in ROUNDS, or a call goes to an address that is not known here.
"""
import re
import subprocess
import sys
from collections import defaultdict

# The stack has 16 KiB. The shim asks for NXFS_CALL_STACK before a changing call and for
# NXFS_READ_STACK before a reading one, 512 bytes more than this at least: its functions
# between that and the core take up to 500.
CHANGING, READING = 14336, 8192
# With little stack left (NXFS_IO_STACK), I/O and allocations go to a worker. That takes
# up to 1.9 KiB, most of it for the scheduler (NXFS_STACK_USE).
HAND_OVER = 2048
SHIM = {"nxfs_c_free": 900, "nxfs_c_crc32c": 400, "nxfs_c_read_early": 100,
        "nxfs_c_enter_ctx": 100, "nxfs_c_leave_ctx": 100}
# The shrinker is called deep inside of memory reclaim, and has to do with less.
OTHERS = {"nxfs_k_shrink_cache": 3072}
READERS = """statfs lookup getattr getattr_changing readdir read map readlink getxattr
listxattr seek unmapped next_run write_is_reserved avail_blocks room root""".split()

# Functions that call themselves: a part of the name, and how often they are on the stack.
ROUNDS = {
    "::cow_path": 2,           # a tag tree, then the tree of its subvolume
    "::copy_way_to_tags": 1,   # called by it for the first of them, and calls it for the other
    "::prealloc_blocks_in": 2,       # once more, up to the end of the file
    "::reclaim_all": 2,              # once more, without a limit
    "::clone_subtree": 12,           # a map of 6^12 entries
    "::pinned_root_ptr": 3,          # a tag tree, its subvolume, the root tree
    "::pinned_tag_tree_root": 1,     # called by it for the first of them
    # A message of the check, a value in it with a message of its own (WhyReadOnly), and
    # one round to spare. All functions of the formatter count in each round.
    "core::fmt::": 3,
}

# Functions with a call that nothing in the object explains, and what it may take: they wipe
# a block, ask for random bytes, or give a name to nxfs_collect_dir.
KEPT = ("drop_glue::<nxfs::engine::fs::Volume<", "::readdir_visit_shared<", "::finish_mount", "::remount$")
KEPT_BYTES = 512


def main():
    obj = sys.argv[1]
    dis = subprocess.run(["objdump", "-dr", "--no-show-raw-insn", obj],
                         check=True, capture_output=True, text=True).stdout
    frame, calls, indirect = {}, defaultdict(set), set()
    cur, unknown = None, False
    for line in dis.splitlines():
        if m := re.match(r"^[0-9a-f]+ <(.*)>:$", line):
            cur = m[1]
            frame[cur] = 8
            continue
        if cur is None:
            continue
        if re.search(r"\bpush +%r", line):
            frame[cur] += 8
        elif m := re.search(r"\bsub +\$0x([0-9a-f]+),%rsp", line):
            frame[cur] += int(m[1], 16)
        elif m := re.search(r"\badd +\$0x(f[0-9a-f]{15}),%rsp", line):
            frame[cur] += 2**64 - int(m[1], 16)
        if re.search(r"\b(call|jmp)q? +\*", line):
            print("a call without a thunk:", cur, line.strip())
            unknown = True
        # Within a section there is no relocation. (One that is still open looks like a
        # place in the function itself.)
        if (m := re.search(r"\b(call|j[a-z]+?)q? +[0-9a-f]+ <([^>+]+)(\+0x[0-9a-f]+)?>", line)) and (m[2] != cur or m[1] == "call" and not m[3]):
            calls[cur].add(m[2])
        if m := re.search(r"R_X86_64_\w+\s+(\S+?)([-+]0x[0-9a-f]+)?$", line):
            to = m[1]
            if "x86_indirect_thunk" in to:
                indirect.add(cur)
            else:
                calls[cur].add(to[6:] if to.startswith(".text.") else to)

    # Tables of functions (trait objects) are data: which functions are in which table.
    tables = defaultdict(set)
    rel = subprocess.run(["readelf", "-rW", obj], check=True, capture_output=True, text=True).stdout
    sec = None
    for line in rel.splitlines():
        if m := re.match(r"Relocation section '\.rela?(\S+)'", line):
            sec = m[1]
        elif sec and not sec.startswith((".text", ".debug", ".eh_frame")):
            f = line.split()
            if len(f) >= 5 and f[4] == ".text":
                print("a table names a place in .text, not a function:", sec)
                unknown = True
            if len(f) >= 5:
                tables[sec].add(f[4].removeprefix(".text."))
    symsec = {}
    secname = {}
    for line in subprocess.run(["readelf", "-SW", obj], check=True, capture_output=True, text=True).stdout.splitlines():
        if m := re.match(r"\s*\[\s*(\d+)\]\s+(\S+)", line):
            secname[m[1]] = m[2]
    for line in subprocess.run(["readelf", "-sW", obj], check=True, capture_output=True, text=True).stdout.splitlines():
        f = line.split()
        if len(f) == 8 and f[6] in secname:
            symsec[f[7]] = secname[f[6]]
    # Whoever makes a trait object, and all that it calls, can call its functions.
    made = {f: set().union(*(tables[t] | tables[symsec.get(t, "")] for t in to)) & frame.keys() for f, to in calls.items() if to}
    for t in set().union(*calls.values()):
        if t.startswith("nxfs_c_"):
            frame[t] = SHIM.get(t, HAND_OVER)
    graph = {f: {t for t in calls[f] if t in frame} for f in frame}

    def below(f):
        seen, todo = {f}, [f]
        while todo:
            for t in graph[todo.pop()]:
                if t not in seen:
                    seen.add(t)
                    todo.append(t)
        return seen

    extra = defaultdict(set)
    for f, to in made.items():
        if to:
            for g in below(f) & indirect:
                extra[g] |= to
    for g, to in extra.items():
        graph[g] |= to
    names = subprocess.run(["c++filt"], input="\n".join(frame), capture_output=True, text=True).stdout.splitlines()
    name = {f: re.sub(r"\[[0-9a-f]{12,16}\]", "", n) for f, n in zip(frame, names)}
    # The formatter gets the functions for its values in a list: it can call each of them.
    formats = {f for f in frame if "core::fmt::" in name[f]}
    for f in indirect & formats:
        graph[f] |= formats
    # Nobody here says what these call: a function that is kept in the volume, or one of
    # the shim. Each of them was looked at; it takes less than what KEPT allows.
    for f in indirect & frame.keys() - extra.keys() - formats:
        if not any(k in name[f] + "$" for k in KEPT):
            print("calls something unknown:", name[f][:200])
            unknown = True
        frame[f] += KEPT_BYTES

    # Strongly connected parts (Tarjan), callees first.
    sys.setrecursionlimit(1 << 20)
    index, low, stack, on, parts, part = {}, {}, [], set(), [], {}

    def visit(v):
        index[v] = low[v] = len(index)
        stack.append(v)
        on.add(v)
        for w in graph[v]:
            if w not in index:
                visit(w)
                low[v] = min(low[v], low[w])
            elif w in on:
                low[v] = min(low[v], index[w])
        if low[v] == index[v]:
            c = []
            while not c or c[-1] != v:
                c.append(stack.pop())
                on.discard(c[-1])
                part[c[-1]] = len(parts)
            parts.append(c)

    for v in frame:
        if v not in index:
            visit(v)

    bad = unknown
    depth = {}          # function -> (bytes, next function)
    for i, c in enumerate(parts):
        own = {}
        for v in c:
            rounds = 1
            if v in graph[v] or len(c) > 1:
                rounds = next((n for k, n in ROUNDS.items() if k in name[v]), 0)
                if not rounds:
                    print("calls itself:", name[v][:200])
                    bad, rounds = True, 1
            own[v] = frame[v] * rounds
        # Each way through the part, with all of its rounds, and then out of it.
        most, to = max(((depth[t][0], t) for v in c for t in graph[v] if part[t] != i), default=(0, None))
        for v in c:
            depth[v] = sum(own.values()) + most, to

    roots = sorted((f for f in frame if f.startswith("nxfs_k_")), key=lambda f: -depth[f][0])
    for f in roots[:int(sys.argv[2]) if len(sys.argv) > 2 else 3]:
        print(depth[f][0], f)
    v, shown = (sys.argv[3] if len(sys.argv) > 3 else roots[0]), set()
    print("deepest path of", v)
    while v and v not in shown:
        shown.add(v)
        print(f"  {frame[v]:5} {name[v][:150]}")
        v = depth[v][1]
    for f in roots:
        limit = OTHERS.get(f, READING if f[7:] in READERS else CHANGING)
        if depth[f][0] > limit:
            print(f"{f}: {depth[f][0]} bytes, more than {limit}")
            bad = True
    missing = [f for f in READERS if "nxfs_k_" + f not in frame]
    if missing or not roots:
        print("not in the object:", missing)
        bad = True
    sys.exit(bad)


main()
