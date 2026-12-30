# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade

"""Reader: opening a volume (FORMAT 2, 3.3), boot reader (FORMAT 9), files. Shares only common.py with the writer."""
import struct
from common import *

def need(c, msg):
    if not c: raise Corrupted(msg)

def parse_label(raw, at):
    if raw[:8] != b'NXFSLBL\0' or crc32c(raw[:4092]) != struct.unpack_from('<I', raw, 4092)[0]: return None
    f = dict(zip('format_epoch label_version fixed_len ck'.split(), struct.unpack_from('<HHHB', raw, 8)))
    f['volume_uuid'], f['device_uuid'], f['device_id'], bl, nl, rs = struct.unpack_from('<16s16sHBBB', raw, 16)
    f['self_block'], f['format_blocks'], f['format_time'] = struct.unpack_from('<QQq', raw, 56); f['group_blocks'] = struct.unpack_from('<I', raw, 96)[0]
    if f['format_epoch'] != 1 or f['ck'] != 1 or (bl, nl, rs) != (12, 12, 16): raise Unsupported('label')
    if f['self_block'] != at: return None
    G = f['group_blocks']; need(f['volume_uuid'] != bytes(16) and f['device_uuid'] != bytes(16) and G & (G - 1) == 0 and 1 << 15 <= G <= 1 << 18, 'label fields')
    return f

def slot_good(raw, uuid, place):
    if raw[:8] != b'NXFSCMT\0' or crc32c(raw[:4092]) != struct.unpack_from('<I', raw, 4092)[0]: return None
    g = struct.unpack_from('<Q', raw, 32)[0]
    return g if raw[16:32] == uuid and 1 <= g < 1 << 48 and g % 16 == place else None

def parse_slot(raw):
    n = 'slot_version fixed_len flags volume_uuid generation total_blocks incompat ro_compat compat'.split()
    s = dict(zip(n, struct.unpack_from('<HHI16sQQ32s32s32s', raw, 8)))
    s.update(root=Ptr.unpack(raw, 144), extent=Ptr.unpack(raw, 168), group=Ptr.unpack(raw, 192), device=Ptr.unpack(raw, 216))
    n = 'used_blocks reserve_blocks next_subvol_id commit_time commit_nsec'.split(); s.update(zip(n, struct.unpack_from('<QQQqI', raw, 240)))
    s.update(zip('mount_count parent_id session_id public_uuid trees_id parent_trees_id'.split(), struct.unpack_from('<QQQ16sQQ', raw, 280)))
    s['nodes'] = struct.unpack_from('<6Q', raw, 336); s['extent_items'], s['max_h'], s['max_ht'] = struct.unpack_from('<QBB', raw, 384)
    return s

def records(raw):
    p = struct.unpack_from('<H', raw, 10)[0]; out = []
    need(p >= 512, 'fixed_len of the slot')
    while p + 8 <= 4092:
        t, c, v, l = struct.unpack_from('<HBBI', raw, p)
        if t == 0: break
        need(p + 8 + l <= 4092, 'record leaves the slot'); out.append((t, c, v, raw[p + 8:p + 8 + l])); p += (8 + l + 7) & ~7
    return out

def parse_node(raw, p, uuid, tree, lo, hi, root=False):
    """acceptance rules of FORMAT 5. tree: number, or None = any subvolume"""
    need(raw[:4] == b'NXFN', 'node magic'); need(p.kind == 1, 'pointer kind')
    crc = crc32c(raw[8:]); need(crc == p.crc and struct.unpack_from('<I', raw, 4)[0] == crc, 'node crc')
    u, blk, own, gen, lvl, fl, ver, res, cnt, el = struct.unpack_from('<16sQQQBBBBHH', raw, 8)
    if ver > 1: raise Unsupported('node_version')
    need(ver == 1 and u == uuid and blk == p.block and gen == p.gen and lvl == p.level <= 15, 'node header')
    need(fl & 2 == 0, 'tag tree flag'); need(own == tree if tree is not None else own >= 256, 'owner')
    need(el == (41 if lvl else 21), 'entry_len'); low, high = kunpack(raw, 56), kunpack(raw, 73)
    need(low < high, 'limits'); need((low, high) == (KMIN, KMAX) if root else lo <= low and high <= hi, 'limits not inside the parent')
    top = 96 + cnt * el; need(top <= BS, 'count'); need(cnt or root and not lvl, 'empty node'); items = []; spans = []; prev = None
    for i in range(cnt):
        o = 96 + i * el; k = kunpack(raw, o); need(low <= k < high and (prev is None or prev < k), 'key order'); prev = k
        if lvl:
            q = Ptr.unpack(raw, o + 17); need(q.level == lvl - 1 and q.gen <= gen and q.kind == 1, 'child pointer'); items.append((k, q))
        else:
            d, l = struct.unpack_from('<HH', raw, o + 17); need(top <= d <= d + l <= BS and l <= MAXITEM, 'item place'); items.append((k, raw[d:d + l])); spans.append((d, d + l))
    spans = sorted(x for x in spans if x[0] < x[1]); need(all(a[1] <= b[0] for a, b in zip(spans, spans[1:])), 'data overlaps')
    fill = cnt * el + (0 if lvl else sum(b - a for a, b in spans)); need(root and p.fill == 0 or not root and p.fill == fill, 'fill in the pointer')
    return dict(level=lvl, items=items, low=low, high=high, fill=fill, gen=gen, owner=own, block=blk)

class Vol:
    """Opens as FORMAT 3.3 says (mount) or as FORMAT 9 says (boot=True)."""
    KNOWN = 0b1111
    def __init__(s, dev, boot=False, raw_slot=None, label=None, look=True):
        s.dev = dev; s.ro = False; s.notes = []; s.cache = {}
        if raw_slot: s.label = label; s.use(raw_slot); return
        s.label = None
        for b in (16, 48):
            try: s.label = parse_label(dev.read(b), b)
            except IOError: pass
            if s.label: break
        if s.label is None:
            b = dev.nblocks - 17; l = parse_label(dev.read(b), b); need(l, 'no label found'); s.label = l; s.ro = True; s.notes.append('label from the end')
        U = s.label['volume_uuid']
        def rd(b):
            try: return dev.read(b)
            except IOError: return None
        A = [rd(17 + i) for i in range(16)]; good = {}
        for i, r in enumerate(A):
            if r and slot_good(r, U, i): good[('A', i)] = r
        if boot:
            if not good:
                e = s.label['format_blocks']
                for i in range(16):
                    r = rd(e - 16 + i)
                    if r and slot_good(r, U, i) and parse_slot(r)['total_blocks'] == e: good[('B', i)] = r
            need(good, 'no slot'); g = max(slot_good(r, U, k[1]) for k, r in good.items()); best = next(r for k, r in good.items() if slot_good(r, U, k[1]) == g)
            nx = (g + 1) % 16
            if A[nx] is None or not slot_good(A[nx], U, nx):               # B1: "wrong CRC" read as "not a good slot"
                r = rd(parse_slot(best)['total_blocks'] - 16 + nx)
                if r and (slot_good(r, U, nx) or 0) > g: best = r
            s.use(best); s.all = good; return
        ends = {parse_slot(r)['total_blocks'] for r in good.values()}; s.lostA = not good
        if not good: ends = {s.label['format_blocks'], dev.nblocks}; s.ro = True; s.notes.append('ring A has no good slot')
        Bs = {}
        for e in ends:
            for i in range(16):
                r = rd(e - 16 + i); Bs.setdefault(i, []).append(r)
                if r and slot_good(r, U, i) and parse_slot(r)['total_blocks'] == e: good[('B', i)] = r       # B2: total_blocks must name this end
        need(good, 'no good slot'); s.all = good
        for i in range(16):
            if A[i] is None and all(x is None for x in Bs.get(i, [None])): s.ro = True; s.notes.append('place %d unreadable in both rings' % i)
        gens = sorted({slot_good(r, U, k[1]) for k, r in good.items()}, reverse=True)
        for n, g in enumerate(gens):
            c = {r for k, r in good.items() if slot_good(r, U, k[1]) == g}
            if len(c) > 1: s.ro = True; s.notes.append('two different slots of generation %d' % g)
            try: s.use(sorted(c)[0]); s.roots(); break
            except Corrupted as e:
                s.notes.append('commit %d damaged: %s' % (g, e)); s.ro = True
                if n + 1 == len(gens): raise
    def use(s, raw):
        s.slot_raw = raw; s.slot = x = parse_slot(raw); s.gen = x['generation']; s.commit_id = commit_id(raw)
        if int.from_bytes(x['incompat'], 'little') & ~s.KNOWN: raise Unsupported('incompat')
        if int.from_bytes(x['ro_compat'], 'little'): s.ro = True
        s.name = b''; s.recs = records(raw)
        for t, c, v, d in s.recs:
            if t == 2: s.name = d
            elif t == 3: need(len(d) >= 8, 'record 3')
            elif t != 1:
                if c == 2: raise Unsupported('record %d' % t)
                if c == 1: s.ro = True
        N = s.N = x['total_blocks']; need(4096 <= N <= 1 << 48, 'total_blocks')
        for q in (x['root'], x['extent'], x['group']): s.ptr_ok(q)
        need(x['device'].block == 0, 'device tree on a single device')
        need(x['used_blocks'] <= N - 81 and x['reserve_blocks'] <= N - 81 and x['next_subvol_id'] > 256 and x['commit_nsec'] < 10**9 and x['session_id'], 'slot fields')
        need(all(1 <= n <= x['used_blocks'] for n in x['nodes'][:3]) and x['nodes'][3] <= x['used_blocks'] and x['nodes'][4:] == (0, 0), 'node counts'); s.cache = {}
        v = s.get(T_ROOT, x['root'], (T_CSUM, ROOT, 0)); s.csum = Ptr.unpack(v) if v else None
    def ptr_ok(s, q): need(64 <= q.block <= s.N - 18 and 1 <= q.gen <= s.gen and q.level <= 15 and q.kind == 1, 'pointer')
    def roots(s):
        for t, q in ((T_ROOT, s.slot['root']), (T_EXTENT, s.slot['extent']), (T_GROUP, s.slot['group']), (T_CSUM, s.csum)):
            if q: s.node(q, t, KMIN, KMAX, True)
    def node(s, q, tree, lo, hi, root=False):
        s.ptr_ok(q); c = s.cache.get(q.block)
        if c and c[0] == q.pack() and c[1] == (tree, lo, hi, root): return c[2]
        try: raw = s.dev.read(q.block)
        except IOError as e: raise Corrupted(str(e))
        n = parse_node(raw, q, s.label['volume_uuid'], tree, lo, hi, root); s.cache[q.block] = (q.pack(), (tree, lo, hi, root), n); return n
    def walk(s, tree, q, lo=KMIN, hi=KMAX, visit=None):
        """all items with lo <= key < hi"""
        def rec(q, a, b, root):
            n = s.node(q, tree, a, b, root)
            if visit: visit(q, n)
            if not n['level']: yield from ((k, v) for k, v in n['items'] if lo <= k < hi); return
            it = n['items']
            for i, (k, c) in enumerate(it):
                e = it[i + 1][0] if i + 1 < len(it) else n['high']
                if e > lo and k < hi: yield from rec(c, k, e, False)
        yield from rec(q, KMIN, KMAX, True)
    def get(s, tree, q, key):
        a, b, root = KMIN, KMAX, True
        while True:
            n = s.node(q, tree, a, b, root); it = n['items']
            if not n['level']: return next((v for k, v in it if k == key), None)
            i = max([j for j, (k, _) in enumerate(it) if k <= key], default=None)
            if i is None: return None                                                           # B3: a key left of key 0
            a = it[i][0]; b = it[i + 1][0] if i + 1 < len(it) else n['high']; q = it[i][1]; root = False
    # ------------------------------------------------------------ files
    def subvol(s, sid=None):
        if sid is None:
            v = s.get(T_ROOT, s.slot['root'], (0, DEFAULT_SUBVOL, 0)); sid = struct.unpack('<Q', v)[0] if v else 256
        v = s.get(T_ROOT, s.slot['root'], (sid, SUBVOL, 0)); need(v, 'subvolume missing'); return sid, Ptr.unpack(v), v
    def find(s, sv, path):
        i = 256; key = sv[2][112:128]; hops = 0
        parts = [p for p in path.split(b'/') if p]
        while parts:
            nm = parts.pop(0); h = name_hash(key, nm); hit = None
            for _ in range(65536):
                v = s.get(None, sv[1], (i, DIR_HASH, h))
                if v is None: break
                p = 1
                while p < len(v):
                    j, t, x, n = struct.unpack_from('<QBQB', v, p)
                    if v[p + 18:p + 18 + n] == nm: hit = (j, t)
                    p += 18 + n
                if hit or not v[0] & 1: break
                h += 1
            if not hit: raise FileNotFoundError(path)
            d, (i, t) = i, hit
        return i
    def inode(s, sv, i):
        v = s.get(None, sv[1], (i, INODE, 0)); need(v and len(v) >= 160, 'inode %d' % i)
        f = 'created seq size mapped mode uid gid links rdev flags'.split(); r = dict(zip(f, struct.unpack_from('<QQQQIIIIQQ', v)))
        r['times'] = [struct.unpack_from('<qI', v, 64 + 12 * j) for j in range(4)]; r['changed'], r['nx'], r['nexti'], r['proj'] = struct.unpack_from('<QQQI', v, 112); return r
    def crc_of(s, b):
        v = s.csum and s.get(T_CSUM, s.csum, (b & ~255, CSUM, 0)); need(v, 'no checksum for block %d' % b); m = int.from_bytes(v[:32], 'little'); need(len(v) == 32 + 4 * m.bit_count(), 'checksum item')
        need(m >> (b & 255) & 1, 'no checksum for block %d' % b); return struct.unpack_from('<I', v, 32 + 4 * (m & ((1 << (b & 255)) - 1)).bit_count())[0]
    def data(s, b, n):
        o = []
        for x in range(b, b + n):
            r = s.dev.read(x); need(crc32c(r) == s.crc_of(x), 'data crc, block %d' % x); o.append(r)
        return b''.join(o)
    def content(s, sv, i):
        from nxw import lz4_block
        size = s.inode(sv, i)['size']; out = bytearray(size)
        for k, v in s.walk(None, sv[1], (i, EXTENT_DATA, 0), (i, EXTENT_DATA + 1, 0)):
            kd, cp, fl, b, n, inn, ln, g = struct.unpack_from('<BBH4xQQQQQ', v)
            if k[2] >= size: continue
            if kd == 1: d = v[fl:]
            elif kd == 0:
                d = s.data(b, n)
                if cp == 1: d = lz4_block(d)[inn:inn + ln]
                elif cp: raise Unsupported('compression')
            elif kd == 2: continue
            elif kd == 3: raise IOError('lost')
            else: raise Unsupported('extent kind')
            out[k[2]:k[2] + len(d)] = d; del out[size:]
        return bytes(out)
    def list(s, sv, d):
        for k, v in s.walk(None, sv[1], (d, DIR_INDEX, 0), (d, DIR_INDEX + 1, 0)): i, t, n = struct.unpack_from('<QBB', v); yield v[10:10 + n], i, t
    def tree_of_files(s, sid=None):
        """path -> (type, content or target or rdev, xattrs)"""
        sv = s.subvol(sid); out = {}
        def rec(d, p):
            for nm, i, t in s.list(sv, d):
                a = s.inode(sv, i); q = p + b'/' + nm; need(s.find(sv, q) == i, 'name index'); xs = s.xattrs(sv, i)
                out[q] = (t, a['size'], s.content(sv, i) if t in (8, 10) else a['rdev'], xs, a['links'])
                if t == 4: rec(i, q)
        rec(256, b''); return out
    def xattrs(s, sv, i):
        out = {}
        for k, v in s.walk(None, sv[1], (i, XATTR, 0), (i, XATTR + 1, 0)):
            p = 1
            while p < len(v):
                n = v[p]; nm = v[p + 1:p + 1 + n]; p += 1 + n; kd, vl = struct.unpack_from('<BI', v, p); p += 5
                if kd == 0: out[nm] = v[p:p + vl]; p += vl
                elif kd == 1:
                    g, r = struct.unpack_from('<QB', v, p); out[nm] = b''.join(s.data(*struct.unpack_from('<QQ', v, p + 9 + 16 * j)) for j in range(r))[:vl]; p += 9 + 16 * r
                else: raise Unsupported('attribute kind')
        return out
    # ------------------------------------------------------------ blocks held back after a mount (FORMAT 8 "Reuse")
    def used_set(s):
        u = set(); v = lambda q, n: u.add(q.block)
        for t, q in ((T_ROOT, s.slot['root']), (T_EXTENT, s.slot['extent']), (T_GROUP, s.slot['group']), (T_CSUM, s.csum)):
            if q:
                for k, _ in s.walk(t, q, visit=v):
                    if t == T_EXTENT: u.update(range(k[0], k[0] + k[2]))
        return u
    def by_gen(s):
        U = s.label['volume_uuid']; return {slot_good(r, U, k[1]): r for k, r in s.all.items()}
    def freed_by_recent(s):
        """[(g, blocks that commit g made free)] for the last 3 commits"""
        have = s.by_gen(); now = s.used_set(); out = []; prev = now
        for g in range(s.gen, max(s.gen - 3, 1), -1):
            if g - 1 not in have: break
            try: u = Vol(s.dev, raw_slot=have[g - 1], label=s.label).used_set()
            except Corrupted: break
            out.append((g, u - prev - now)); prev = u
        return out
