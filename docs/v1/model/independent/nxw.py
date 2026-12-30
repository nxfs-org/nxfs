# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade

"""Writer: mkfs and commits, from FORMAT 1-8 and SPACE 1-3, 5. 'A#' marks an assumption: a point that the draft left open."""
import os, random, struct, bisect
from common import *

class Overlay:
    """A device: a base image file (or None) under a dictionary of blocks."""
    def __init__(s, path=None, nblocks=0, base=None):
        s.f = open(path, 'rb') if path else None; s.base = base; s.d = {}; s.bad = set(); s.reads = 0
        s.nblocks = nblocks or (os.path.getsize(path) // BS if path else base.nblocks)
    def read(s, b, n=1):
        if n > 1: return b''.join(s.read(b + i) for i in range(n))
        s.reads += 1
        if b in s.bad: raise IOError('unreadable block %d' % b)
        if not 0 <= b < s.nblocks: raise IOError('outside device')
        if b in s.d: return s.d[b]
        if s.base: return s.base.read(b)
        if s.f:
            r = os.pread(s.f.fileno(), BS, b * BS); return r + bytes(BS - len(r))
        return bytes(BS)
    def save(s, path):
        with open(path, 'wb') as f:
            f.truncate(s.nblocks * BS)
            for b in sorted(s.d): f.seek(b * BS); f.write(s.d[b])

class Node:
    __slots__ = ('level', 'items', 'low', 'high', 'block', 'gen', 'owner', 'new', 'ptr')
    def __init__(s, level, items, low, high, block, gen, owner, new):
        s.level, s.items, s.low, s.high, s.block, s.gen, s.owner, s.new, s.ptr = level, items, low, high, block, gen, owner, new, None
    @property
    def fill(s): return 41 * len(s.items) if s.level else sum(21 + len(v) for _, v in s.items)

def encode_node(n, uuid):
    b = bytearray(BS); p = 96; end = BS
    for k, v in n.items:
        if n.level: b[p:p + 41] = kpack(k) + (v if isinstance(v, Ptr) else v.ptr).pack(); p += 41
        else:
            end -= len(v); b[p:p + 21] = kpack(k) + struct.pack('<HH', end, len(v)); p += 21   # A1: offset counted from the start of the block
            b[end:end + len(v)] = v
    assert p <= end
    struct.pack_into('<16sQQQBBBBHH', b, 8, uuid, n.block, n.owner, n.gen, n.level, 0, 1, 0, len(n.items), 41 if n.level else 21)
    b[56:73] = kpack(n.low); b[73:90] = kpack(n.high); b[:4] = b'NXFN'
    crc = crc32c(bytes(b[8:])); struct.pack_into('<I', b, 4, crc)
    return bytes(b), crc

def decode_node(raw, ptr):
    crc, uuid, blk, owner, gen, lvl, fl, ver, _, cnt, el = struct.unpack_from('<I16sQQQBBBBHH', raw, 4)
    assert raw[:4] == b'NXFN' and crc == ptr.crc and crc32c(raw[8:]) == crc and blk == ptr.block and gen == ptr.gen and lvl == ptr.level
    it = []
    for i in range(cnt):
        o = 96 + i * el; k = kunpack(raw, o)
        if lvl: it.append([k, Ptr.unpack(raw, o + 17)])
        else:
            d, l = struct.unpack_from('<HH', raw, o + 17); it.append([k, raw[d:d + l]])
    return Node(lvl, it, kunpack(raw, 56), kunpack(raw, 73), blk, gen, owner, False)

class Tree:
    def __init__(s, w, owner, ptr=None, joins=False):
        s.w, s.owner, s.root, s.joins = w, owner, ptr, joins
        s.volume = owner < 16; s.reset()
    def reset(s):
        s.h0 = s.root.level + 1 if s.root else 1; s.k = s.ins = s.created = 0; s.maxchange = 0
    def load(s, holder, i=None):
        c = holder.root if i is None else holder.items[i][1]
        if isinstance(c, Ptr):
            n = decode_node(s.w.rd(c.block), c); n.ptr = c
            if i is None: holder.root = n
            else: holder.items[i][1] = n
            return n
        return c
    def height(s): return s.root.level + 1 if s.root else 0
    def newnode(s, level, items, low, high):
        s.created += 1
        n = Node(level, items, low, high, s.w.alloc_node(), s.w.gen, s.owner, True)
        if not s.volume: s.w.newnodes[n.block] = n
        return n
    def drop(s, n):
        if n.new:
            s.w.free(n.block); s.w.newnodes.pop(n.block, None)
        elif s.volume: s.w.free(n.block)
        else: s.w.node_deref(n)
    def cow(s, n):
        if n.new: return n
        s.created += 1; old = n.block
        if s.volume: s.w.free(old)
        else: s.w.node_deref(n, copied=True)
        n.block = s.w.alloc_node(); n.gen = s.w.gen; n.owner = s.owner; n.new = True
        if not s.volume: s.w.newnodes[n.block] = n
        return n
    def child(s, p, i, cow):
        c = s.load(p, i)
        if cow:
            s.cow(c); c.low = p.items[i][0]; c.high = p.items[i + 1][0] if i + 1 < len(p.items) else p.high
            if c.level and c.items: c.items[0][0] = c.low         # A2: key 0 of an inner node = its low key
        return c
    @staticmethod
    def pos(n, key): return max(0, bisect.bisect_right([e[0] for e in n.items], key) - 1)
    def get(s, key):
        if not s.root: return None
        n = s.load(s)
        while n.level: n = s.child(n, s.pos(n, key), False)
        i = bisect.bisect_left([e[0] for e in n.items], key)
        return n.items[i][1] if i < len(n.items) and n.items[i][0] == key else None
    def scan(s, lo=KMIN, hi=KMAX):
        def rec(n):
            if not n.level:
                for k, v in n.items:
                    if lo <= k < hi: yield k, v
                return
            for i in range(len(n.items)):
                if i + 1 < len(n.items) and n.items[i + 1][0] <= lo: continue
                if n.items[i][0] >= hi and i: break
                yield from rec(s.child(n, i, False))
        if s.root: yield from list(rec(s.load(s)))
    def le(s, key):
        """the last item with a key <= key"""
        def rec(n):
            for i in range(s.pos(n, key) if n.items else -1, -1, -1):
                if n.level:
                    r = rec(s.child(n, i, False))
                    if r: return r
                elif n.items[i][0] <= key: return tuple(n.items[i])
        return rec(s.load(s)) if s.root else None
    def delete(s, key): s.put(key, None)
    def put(s, key, val):
        assert val is None or len(val) <= MAXITEM
        if s.root is None: s.root = s.newnode(0, [], KMIN, KMAX)
        before = s.created
        n = s.cow(s.load(s)); path = []
        while n.level:
            i = s.pos(n, key); path.append((n, i)); n = s.child(n, i, True)
        i = bisect.bisect_left([e[0] for e in n.items], key); have = i < len(n.items) and n.items[i][0] == key
        s.k += 1
        if val is None:
            assert have, key
            del n.items[i]
        elif have:
            if len(val) > len(n.items[i][1]): s.ins += 1
            n.items[i][1] = val
        else: s.ins += 1; n.items.insert(i, [key, val])
        touched = {id(n)}
        while True:
            p, i = path.pop() if path else (None, 0)
            if n.fill > ROOM:
                tot = 0; half = n.fill // 2; c = 0
                sz = (lambda e: 41) if n.level else (lambda e: 21 + len(e[1]))
                while tot + sz(n.items[c]) <= half or c == 0: tot += sz(n.items[c]); c += 1
                if n.fill - tot > ROOM: c += 1
                r = s.newnode(n.level, n.items[c:], n.items[c][0], n.high); n.items = n.items[:c]; n.high = r.low
                assert n.fill <= ROOM and r.fill <= ROOM
                touched.add(id(r))
                if p is None:
                    p = s.root = s.newnode(n.level + 1, [[KMIN, n]], KMIN, KMAX); i = 0
                p.items.insert(i + 1, [r.low, r])
            elif not n.items and p is not None:
                s.drop(n); del p.items[i]
                if p.items: p.items[0][0] = p.low
            if p is None: break
            if s.joins: s.fix(p, touched)
            touched.add(id(p)); n = p
        r = s.root
        if r.level and not r.items: r.level = 0        # A3: a tree that lost everything is an empty leaf
        while r.level and len(r.items) == 1 and isinstance(r.items[0][1], Node) and r.items[0][1].new:
            c = r.items[0][1]; s.drop(r); c.low, c.high = KMIN, KMAX
            if c.level and c.items: c.items[0][0] = KMIN
            s.root = r = c
        s.maxchange = max(s.maxchange, s.created - before)
    def fix(s, p, touched):
        again = True
        while again:
            again = False
            for i in range(len(p.items) - 1):
                a, b = p.items[i][1], p.items[i + 1][1]
                if (id(a) in touched or id(b) in touched) and a.fill + b.fill <= JOIN:
                    s.join(p, i, touched); again = True; break
    def join(s, p, i, touched):
        a, b = s.load(p, i), s.load(p, i + 1)
        keep, gone = (a, b) if a.new or not b.new else (b, a)
        s.cow(keep); m = len(a.items); items = a.items + b.items; low, high = a.low, b.high
        s.drop(gone); keep.items, keep.low, keep.high = items, low, high
        p.items[i][1] = keep; del p.items[i + 1]; touched.add(id(keep))
        if keep.level and 0 < m < len(items):
            x, y = items[m - 1][1], items[m][1]
            if x.fill + y.fill <= JOIN:
                t = {id(x), id(y)}; s.join(keep, m - 1, t); touched |= t
    def close(s, out, cb=None):
        """compute the checksums from the leaves up; returns the pointer for the holder of the root (fill 0)"""
        def rec(n):
            if isinstance(n, Ptr): return
            if n.level:
                for e in n.items: rec(e[1])
            if n.new:
                raw, crc = encode_node(n, s.w.uuid); n.ptr = Ptr(n.block, n.gen, crc, n.level, 1, n.fill); out[n.block] = raw
                if cb: cb(n)
        rec(s.root)
        r = s.root if isinstance(s.root, Ptr) else s.root.ptr
        return Ptr(r.block, r.gen, r.crc, r.level, 1, 0)
    def settle(s):
        def rec(n):
            if isinstance(n, Ptr): return
            n.new = False
            if n.level:
                for e in n.items: rec(e[1])
        rec(s.root); s.reset()

class Group:
    def __init__(s, start, length, bstart, n, kind=1):
        s.start, s.length, s.bstart, s.n, s.kind = start, length, bstart, n, kind
        s.used = 2 * n; s.valid = s.written = 0; s.crc = [0] * 8; s.bits = None
    def pack(s): return struct.pack('<QQBBB5x8I8x', s.used, s.bstart, s.kind, s.valid, s.written, *s.crc)
    @staticmethod
    def unpack(k, v, n):
        g = Group(k[0], k[2], 0, n); g.used, g.bstart, g.kind, g.valid, g.written, *c = struct.unpack_from('<QQBBB5x8I', v); g.crc = list(c); return g

def fresh_bits(g, G, N):
    b = bytearray(G // 8)
    def setb(a, e):
        for x in range(max(a, g.start), min(e, g.start + G)): x -= g.start; b[x >> 3] |= 1 << (x & 7)
    setb(0, 64); setb(g.bstart, g.bstart + 2 * g.n)
    e = min(N - 17, g.start + G) - g.start                       # everything from N-17 on
    if e < G:
        if e % 8: b[e >> 3] |= (0xFF << (e & 7)) & 0xFF; e = (e | 7) + 1
        b[e >> 3:] = b'\xff' * (len(b) - (e >> 3))
    return b

class FS:
    # ---------------------------------------------------------------- setup
    def __init__(s, dev):
        s.dev = dev; s.now = 1766700000; s.log = []; s.stats = []
        s.begin()
    def begin(s):
        s.newnodes = {}; s.ta = set(); s.tf = set(); s.pend = {}; s.dirty_only_slot = False
    def rd(s, b): return s.pend.get(b) or s.dev.read(b)
    @classmethod
    def format(cls, dev, N, G=1 << 18, name=b'indep', seed=1):
        s = cls(dev); rnd = random.Random(seed); s.rnd = rnd
        s.uuid = rnd.randbytes(16); s.dev_uuid = rnd.randbytes(16); s.pub = s.uuid; s.N, s.G = N, G
        Z = bytes(BS); D = dev.nblocks
        s.wr([(b, Z) for b in [*range(16, 33), 48, *range(N - 17, N), *range(D - 17, D)]]); s.flush()     # step 1
        s.gen = 1; s.groups = []; n = G // 32768
        for st in range(0, N, G):
            ln = min(G, N - st); dl = min(st + ln, N - 17) - max(st, 64)
            if dl < 1024: break
            s.groups.append(Group(st, ln, max(st, 64), n))
        s.R = Tree(s, T_ROOT); s.X = Tree(s, T_EXTENT, joins=True); s.GT = Tree(s, T_GROUP); s.C = None
        s.held = []; s.data_next = 0; s.node_next = 0
        for g in s.groups: s.GT.put((g.start, GROUP, g.length), g.pack())
        s.nX = 0; s.next_subvol = 257; s.mounts = 0; s.prev_slot = None; s.name = name; s.maxh = 1
        s.trees_eff = 0; s.par_trees = 0
        s.session = siphash24(b'nxfs-session-id1', bytes(8) + s.pub + s.dev_uuid + struct.pack('<q', s.now) + rnd.randbytes(32)) or 1  # A4
        s.subvols = {}; s.subvol_new(256, b'root'); return s
    @classmethod
    def mount(cls, dev, vol, fill=b''):
        """from a volume that nxr.Vol opened read-write"""
        s = cls(dev); s.rnd = random.Random(vol.gen); L = vol.label; sl = vol.slot
        s.uuid, s.dev_uuid, s.pub, s.N, s.G = L['volume_uuid'], L['device_uuid'], sl['public_uuid'], sl['total_blocks'], L['group_blocks']
        s.gen = vol.gen + 1; s.prev_slot = vol.slot_raw
        s.R = Tree(s, T_ROOT, sl['root']); s.X = Tree(s, T_EXTENT, sl['extent'], joins=True); s.GT = Tree(s, T_GROUP, sl['group'])
        c = s.R.get((T_CSUM, ROOT, 0)); s.C = Tree(s, T_CSUM, Ptr.unpack(c)) if c else None
        s.groups = [Group.unpack(k, v, s.G // 32768) for k, v in s.GT.scan()]
        s.nX = sl['extent_items']; s.next_subvol = sl['next_subvol_id']; s.mounts = sl['mount_count'] + 1; s.name = vol.name; s.maxh = sl['max_h']
        s.trees_eff = sl['trees_id'] or vol.commit_id; s.par_trees = sl['parent_trees_id']
        s.now = sl['commit_time'] + 100
        s.session = siphash24(b'nxfs-session-id1', struct.pack('<Q', vol.commit_id) + s.pub + s.dev_uuid + struct.pack('<q', s.now) + fill) or 1
        s.held = [(g, set(b)) for g, b in vol.freed_by_recent()]; s.data_next = s.node_next = 0
        s.subvols = {}
        for k, v in s.R.scan():
            if k[1] == SUBVOL: s.subvols[k[0]] = dict(id=k[0], raw=bytearray(v), t=Tree(s, k[0], Ptr.unpack(v)))
        if not sl['flags'] & 1:                                                    # FORMAT 3.3 step 6
            s.wr([(17 + vol.gen % 16, vol.slot_raw), (s.N - 16 + vol.gen % 16, vol.slot_raw)]); s.flush()
        return s
    def wr(s, l):
        for b, d in l: assert len(d) == BS; s.log.append(('w', b, d)); s.dev.d[b] = bytes(d)
    def flush(s): s.log.append(('flush',))
    # ---------------------------------------------------------------- allocation
    def bits(s, g):
        if g.bits is None:
            b = fresh_bits(g, s.G, s.N)
            for i in range(g.n):
                if g.written >> i & 1:
                    raw = s.dev.read(g.bstart + i + (g.n if g.valid >> i & 1 else 0)); assert crc32c(raw) == g.crc[i]; b[i * BS:(i + 1) * BS] = raw
            g.bits = b; g.start0 = max(g.start, 64); g.end0 = min(g.start + g.length, s.N - 17)
        return g.bits
    def is_free(s, b):
        g = s.groups[b // s.G]; o = b - g.start; return not (s.bits(g)[o >> 3] >> (o & 7) & 1) and b not in s.ta and b not in s.heldset
    @property
    def heldset(s):
        if getattr(s, '_hg', None) != (s.gen, len(s.held)):
            s._hg = (s.gen, len(s.held)); s._h = set().union(*[f for g, f in s.held if not g + 3 < s.gen]) if s.held else set()
        return s._h
    def alloc(s, want, hint, exact=False):
        for g in s.groups:
            s.bits(g)
            if hint >= g.end0: continue
            b = max(hint, g.start0)
            while b < g.end0:
                if s.is_free(b):
                    n = 1
                    while n < want and b + n < g.end0 and s.is_free(b + n): n += 1
                    if n == want or not exact:
                        s.ta.update(range(b, b + n)); return b, n
                    b += n
                b += 1
        if hint: return s.alloc(want, 0, exact)
        raise RuntimeError('NoSpace')
    def alloc_node(s): b, _ = s.alloc(1, s.node_next); s.node_next = b + 1; return b
    def alloc_data(s, n):
        h = max(s.data_next, min(s.N // 4, 4096)); b, m = s.alloc(min(n, 4096), h); s.data_next = b + m; return b, m
    def free(s, b, n=1):
        for x in range(b, b + n):
            if x in s.ta: s.ta.discard(x); s.pend.pop(x, None)
            else: assert x not in s.tf; s.tf.add(x)
    # ---------------------------------------------------------------- extent tree
    def xput(s, k, v):
        if s.X.get(k) is None: s.nX += 1
        s.X.put(k, v)
    def xdel(s, k): s.X.delete(k); s.nX -= 1
    def xfind(s, b):
        k, v = s.X.le((b, 255, M64)); assert k[0] <= b < k[0] + k[2], (b, k); return k, v
    @staticmethod
    def xitem(cnt, gen, flags, crc, okind, lvl, ck, tree, ino, off):
        return struct.pack('<QQIIBBB5xQQQ', cnt, gen, flags, crc, okind, lvl, ck, tree, ino, off)
    def xref(s, b, d):
        k, v = s.xfind(b); c = struct.unpack_from('<Q', v)[0] + d; assert c >= 1; s.X.put(k, struct.pack('<Q', c) + v[8:])
    def refs(s, b): return struct.unpack_from('<Q', s.xfind(b)[1])[0]
    def node_deref(s, n, copied=False):
        if s.refs(n.block) > 1:
            s.xref(n.block, -1)
            if copied:
                for f in ([e[1].block for e in n.items] if n.level else [f for k, v in n.items for f in s.maps(k, v)]):
                    if n.level and f in s.newnodes: continue
                    s.xref(f, 1)
        else: s.xdel(s.xfind(n.block)[0]); s.free(n.block)
    @staticmethod
    def maps(k, v):
        if k[1] == EXTENT_DATA and v[0] in (0, 2): yield struct.unpack_from('<Q', v, 8)[0]
        if k[1] == XATTR:
            for nm, kd, vl, body in xattr_list(v):
                if kd == 1:
                    for i in range(body[8]): yield struct.unpack_from('<Q', body, 9 + 16 * i)[0]
    # ---------------------------------------------------------------- checksums
    def csum(s, blocks):
        """blocks: {block: crc or None}"""
        if s.C is None:
            if not any(c is not None for c in blocks.values()): return
            s.C = Tree(s, T_CSUM)
        win = {}
        for b, c in blocks.items(): win.setdefault(b & ~255, {})[b & 255] = c
        for w, ch in sorted(win.items()):
            k = (w, CSUM, 0); v = s.C.get(k); cur = {}
            if v: m = int.from_bytes(v[:32], 'little'); o = 32
            else: m = 0
            for i in range(256):
                if m >> i & 1: cur[i] = v[o:o + 4]; o += 4
            for i, c in ch.items():
                if c is None: cur.pop(i, None)
                else: cur[i] = struct.pack('<I', c)
            if cur: s.C.put(k, sum(1 << i for i in cur).to_bytes(32, 'little') + b''.join(cur[i] for i in sorted(cur)))
            elif v: s.C.delete(k)
    # ---------------------------------------------------------------- subvolumes
    def subvol_new(s, sid, name, flags=0, parent=0):
        id2 = struct.pack('<QQQ', s.session, s.gen, sid)                             # A5
        u = struct.pack('<QQ', siphash24(b'nxfs-subvol-id1a', id2), siphash24(b'nxfs-subvol-id1b', id2))
        raw = bytearray(176) + name
        struct.pack_into('<16sQQqIIQQHB', raw, 40, u, parent, 0, s.now, 0, flags, 257, 0, 176, len(name))
        raw[112:128] = s.rnd.randbytes(16)
        sv = s.subvols[sid] = dict(id=sid, raw=raw, t=Tree(s, sid))
        sv['t'].put((256, INODE, 0), s.new_inode(S_IFDIR << 12 | 0o755, links=2, nexti=2)); return sv
    def f64(s, sv, off, val=None):
        if val is None: return struct.unpack_from('<Q', sv['raw'], off)[0]
        struct.pack_into('<Q', sv['raw'], off, val)
    def flag(s, sv, bit, on):
        f = struct.unpack_from('<I', sv['raw'], 84)[0]; f = f | 1 << bit if on else f & ~(1 << bit); struct.pack_into('<I', sv['raw'], 84, f)
    def key(s, sv): return bytes(sv['raw'][112:128])
    def snapshot(s, sid, name):
        """after a commit: the new subvolume shares the root node (no root copy: its count becomes 2)  A6"""
        sv = s.subvols[sid]; assert not s.newnodes
        nid = s.next_subvol; s.next_subvol += 1; raw = bytearray(sv['raw'][:176]) + name
        id2 = struct.pack('<QQQ', s.session, s.gen, nid)
        raw[40:56] = struct.pack('<QQ', siphash24(b'nxfs-subvol-id1a', id2), siphash24(b'nxfs-subvol-id1b', id2))
        struct.pack_into('<QQqI', raw, 56, sid, s.gen, s.now, 0); raw[106] = len(name)
        s.f64(sv, 96, s.gen); struct.pack_into('<Q', raw, 96, s.gen)                  # A7: both get last_snapshot
        r = sv['t'].root; p = r if isinstance(r, Ptr) else r.ptr
        s.xref(p.block, 1); s.subvols[nid] = dict(id=nid, raw=raw, t=Tree(s, nid, p)); return nid
    # ---------------------------------------------------------------- inodes
    def ts(s): return struct.pack('<qI', s.now, 123456789)
    def new_inode(s, mode, links=1, size=0, nexti=0, dev=0):
        return struct.pack('<QQQQIIIIQQ', s.gen, 1, size, 0, mode, 1000, 1000, links, dev, 0) + s.ts() * 4 + struct.pack('<QQQI20x', s.gen, 0, nexti, 0)
    def ino(s, sv, i, data=False, **kw):
        """change fields of an inode in place"""
        F = dict(size=(16, 'Q'), mapped=(24, 'Q'), links=(44, 'I'), nx=(120, 'Q'), nexti=(128, 'Q'), mode=(32, 'I'))
        r = bytearray(sv['t'].get((i, INODE, 0)))
        if not kw and not data: return {k: struct.unpack_from('<' + f, r, o)[0] for k, (o, f) in F.items()}
        for k, v in kw.items(): o, f = F[k]; struct.pack_into('<' + f, r, o, v)
        struct.pack_into('<Q', r, 8, struct.unpack_from('<Q', r, 8)[0] + 1); r[88:100] = s.ts(); struct.pack_into('<Q', r, 112, s.gen)
        if data: r[76:88] = s.ts()
        sv['t'].put((i, INODE, 0), bytes(r))
    def chain_add(s, t, obj, typ, h, entry):
        while True:
            v = t.get((obj, typ, h))
            if v is None: t.put((obj, typ, h), b'\0' + entry); return
            if len(v) + len(entry) <= MAXITEM and not v[0] & 1: t.put((obj, typ, h), v + entry); return     # A8
            if not v[0] & 1: t.put((obj, typ, h), bytes([v[0] | 1]) + v[1:])
            h += 1
    def chain_find(s, t, obj, typ, h, parse, name):
        while True:
            v = t.get((obj, typ, h))
            if v is None: return None
            for a, b, e in parse(v):
                if e[0] == name: return h, v, a, b, e
            if not v[0] & 1: return None
            h += 1
    def chain_del(s, t, obj, typ, h, v, a, b):
        v = v[:a] + v[b:]
        if len(v) > 1 or v[0] & 1: t.put((obj, typ, h), v); return
        while True:
            t.delete((obj, typ, h)); h -= 1; p = t.get((obj, typ, h))
            if p is None or not p[0] & 1: return
            if len(p) > 1: t.put((obj, typ, h), bytes([p[0] & 254]) + p[1:]); return
    def name_add(s, sv, d, name, i, typ):
        t = sv['t']; idx = s.ino(sv, d)['nexti']; e = struct.pack('<QBQB', i, typ, idx, len(name)) + name
        s.chain_add(t, d, DIR_HASH, name_hash(s.key(sv), name), e)
        t.put((d, DIR_INDEX, idx), struct.pack('<QBB', i, typ, len(name)) + name)
        e = struct.pack('<QB', idx, len(name)) + name; k = (i, INODE_REF, d); v = t.get(k) or b''
        if len(v) + len(e) <= MAXITEM: t.put(k, v + e)
        else:
            k = (i, INODE_EXTREF, extref_hash(s.key(sv), d, name)); v = t.get(k) or b''; t.put(k, v + struct.pack('<Q', d) + e)
        a = s.ino(sv, d); s.ino(sv, d, data=True, nexti=idx + 1, links=a['links'] + (typ == S_IFDIR))
    def create(s, sv, d, name, mode, dev=0):
        i = s.f64(sv, 88); s.f64(sv, 88, i + 1); typ = mode >> 12
        sv['t'].put((i, INODE, 0), s.new_inode(mode, 2 if typ == S_IFDIR else 1, 0, 2 if typ == S_IFDIR else 0, dev)); s.name_add(sv, d, name, i, typ); return i
    def link(s, sv, i, d, name): s.name_add(sv, d, name, i, s.ino(sv, i)['mode'] >> 12); s.ino(sv, i, links=s.ino(sv, i)['links'] + 1)
    def lookup(s, sv, d, name):
        r = s.chain_find(sv['t'], d, DIR_HASH, name_hash(s.key(sv), name), hash_list, name); return r and r[4]
    def unlink(s, sv, d, name, use_field=False, defer=True):
        t = sv['t']; h, v, a, b, e = s.chain_find(t, d, DIR_HASH, name_hash(s.key(sv), name), hash_list, name); _, i, typ, idx = e
        s.chain_del(t, d, DIR_HASH, h, v, a, b); t.delete((d, DIR_INDEX, idx))
        k = (i, INODE_REF, d); v = t.get(k); hit = False
        for a, b, (nm, ix) in ref_list(v or b''):
            if ix == idx: v = v[:a] + v[b:]; hit = True; break
        if not hit:
            k = (i, INODE_EXTREF, extref_hash(s.key(sv), d, name)); v = t.get(k)
            for a, b, (nm, ix, pd) in extref_list(v):
                if ix == idx and pd == d: v = v[:a] + v[b:]; break
        t.put(k, v) if v else t.delete(k)
        a = s.ino(sv, d); s.ino(sv, d, data=True, links=a['links'] - (typ == S_IFDIR))
        n = s.ino(sv, i)['links'] - 1
        if typ == S_IFDIR: n = 0
        s.ino(sv, i, links=n)
        if n == 0:
            if use_field: assert s.f64(sv, 128) == 0; s.f64(sv, 128, i)
            else: t.put((0, PENDING, i), b'')
            s.flag(sv, 4, True)
            if not defer: s.work(sv)
        return i
    def work(s, sv, steps=1 << 60):
        """unfinished work: one mapping, run or item for each step"""
        t = sv['t']
        while steps > 0:
            i = s.f64(sv, 128) or next((k[2] for k, _ in t.scan((0, PENDING, 0), (0, PENDING, M64))), 0)
            if not i: s.flag(sv, 4, False); return True
            nd = s.ino(sv, i); end = 0 if not nd['links'] else (nd['size'] + BS - 1) // BS * BS; steps -= 1
            it = [(k, v) for k, v in t.scan((i, 0, 0), (i, 255, M64)) if k[1] != INODE]
            x = [(k, v) for k, v in it if k[1] == EXTENT_DATA and (not end or k[2] + fei(v)['len'] > end)]
            if x: k, v = x[-1]; s.unmap(sv, i, max(k[2], end), k[2] + max(BS, fei(v)['len'])); continue
            if not nd['links']:
                xa = [(k, v) for k, v in it if k[1] == XATTR]
                if xa:
                    k, v = xa[0]
                    for nm, kd, vl, body in xattr_list(v): s.xattr_drop(kd, body)
                    t.delete(k); s.ino(sv, i, nx=s.ino(sv, i)['nx'] - len(list(xattr_list(v)))); continue
                assert not it, it
                t.delete((i, INODE, 0))
            if s.f64(sv, 128) == i: s.f64(sv, 128, 0)
            if t.get((0, PENDING, i)) is not None: t.delete((0, PENDING, i))
        return False
    # ---------------------------------------------------------------- file data
    def fput(s, sv, i, off, kind, blk, n, inner=0, length=None, gen=None, comp=0, raw=b''):
        sv['t'].put((i, EXTENT_DATA, off), struct.pack('<BBH4xQQQQQ', kind, comp, 48, blk, n, inner, n * BS if length is None else length, gen or s.gen) + raw)
    def put_blocks(s, m):
        for b, d in m.items(): s.pend[b] = d
        s.csum({b: crc32c(d) for b, d in m.items()})
    def owner(s, sv, i, off, cnt=1, comp=0): return s.xitem(cnt, s.gen, 1 | (4 if comp else 0), 0, 2, 0, 0, sv['id'], i, off)
    def unmap(s, sv, i, a, e):
        """take away what is mapped in the bytes [a, e) (multiples of 4096)"""
        t = sv['t']; gone = 0
        for k, v in list(t.scan((i, EXTENT_DATA, 0), (i, EXTENT_DATA, e))):
            f = fei(v); o = k[2]
            if f['kind'] == 1: t.delete(k); continue
            fe = o + f['len']
            if fe <= a: continue
            x, y = max(o, a), min(fe, e); L, R = x - o, fe - y; gone += (y - x) // BS; t.delete(k)
            if f['kind'] == 3 or f['comp']: # the stored extent stays whole
                if L: s.fput(sv, i, o, f['kind'], f['blk'], f['n'], f['inner'], L, f['gen'], f['comp'])
                if R: s.fput(sv, i, y, f['kind'], f['blk'], f['n'], f['inner'] + y - o, R, f['gen'], f['comp'])
                if f['kind'] == 0:
                    d = bool(L) + bool(R) - 1
                    if d == 1: s.xref(f['blk'], 1)
                    elif d == -1: s.xunref(f['blk'])
                continue
            if L: s.fput(sv, i, o, f['kind'], f['blk'], L // BS, gen=f['gen'])
            if R: s.fput(sv, i, y, f['kind'], f['blk'] + (y - o) // BS, R // BS, gen=f['gen'])
            xk, xv = s.xfind(f['blk']); cnt = struct.unpack_from('<Q', xv)[0]
            if not L and not R: s.xunref(f['blk'])
            elif cnt > 1:
                if L and R: s.xref(f['blk'], 1)
            else:
                st, end = xk[0], xk[0] + xk[2]; ca = f['blk'] + L // BS; cb = f['blk'] + (y - o) // BS
                if not L: ca = st
                if not R: cb = end
                s.xdel(xk); s.free(ca, cb - ca); s.csum({b: None for b in range(ca, cb)})
                if L: s.xput((st, EXTENT, ca - st), xv)
                if R: s.xput((cb, EXTENT, end - cb), xv)                                 # A9: owner offset and generation are kept
        s.ino(sv, i, data=True, mapped=s.ino(sv, i)['mapped'] - gone)
    def xunref(s, b):
        k, v = s.xfind(b)
        if struct.unpack_from('<Q', v)[0] > 1: s.xref(b, -1)
        else: s.xdel(k); s.free(k[0], k[2]); s.csum({x: None for x in range(k[0], k[0] + k[2])})
    def read(s, sv, i, a, e):
        out = bytearray(e - a)
        for k, v in s.subvols[sv['id']]['t'].scan((i, EXTENT_DATA, 0), (i, EXTENT_DATA, e)):
            f = fei(v); o = k[2]
            if f['kind'] == 1: d = v[48:]
            elif f['kind'] == 0:
                if o + f['len'] <= a: continue
                d = b''.join(s.rd(f['blk'] + j) for j in range(f['n']))
                if f['comp']: d = lz4_block(d)[f['inner']:f['inner'] + f['len']]
            else: continue
            x, y = max(a, o), min(e, o + len(d))
            if x < y: out[x - a:y - a] = d[x - o:y - o]
        return bytes(out)
    def write(s, sv, i, off, data, piece=4096, gap=0, comp=None):
        t = sv['t']; size = s.ino(sv, i)['size']; new = max(size, off + len(data))
        cur = [(k, fei(v)) for k, v in t.scan((i, EXTENT_DATA, 0), (i, EXTENT_DATA, M64))]
        inl = not cur or cur[0][1]['kind'] == 1
        if inl and new <= 1919:
            b = bytearray(s.read(sv, i, 0, new)); b[off:off + len(data)] = data
            s.fput(sv, i, 0, 1, 0, 0, 0, len(b), raw=bytes(b)); s.ino(sv, i, data=True, size=new); return
        if inl and cur: old = s.read(sv, i, 0, BS); t.delete((i, EXTENT_DATA, 0)); s.write_blocks(sv, i, 0, old, piece, gap)
        a, e = off // BS * BS, (off + len(data) + BS - 1) // BS * BS
        b = bytearray(s.read(sv, i, a, e)); b[off - a:off - a + len(data)] = data
        s.write_blocks(sv, i, a, bytes(b), piece, gap, comp); s.ino(sv, i, data=True, size=new)
    def write_blocks(s, sv, i, a, b, piece, gap, comp=None):
        t = sv['t']; e = a + len(b); snap = s.f64(sv, 96)
        # preallocated blocks get their data in place (FORMAT 8)
        for k, v in list(t.scan((i, EXTENT_DATA, 0), (i, EXTENT_DATA, e))):
            f = fei(v); o = k[2]; fe = o + f['len']
            if f['kind'] != 2 or fe <= a or comp: continue
            if not struct.unpack_from('<Q', s.xfind(f['blk'])[1], 8)[0] > snap: continue     # A10: strictly newer
            x, y = max(o, a), min(fe, e); t.delete(k); parts = 0
            if x > o: s.fput(sv, i, o, 2, f['blk'], (x - o) // BS, gen=f['gen']); parts += 1
            fb = f['blk'] + (x - o) // BS; s.fput(sv, i, x, 0, fb, (y - x) // BS); parts += 1
            if y < fe: s.fput(sv, i, y, 2, f['blk'] + (y - o) // BS, (fe - y) // BS, gen=f['gen']); parts += 1
            if parts > 1: s.xref(f['blk'], parts - 1)
            s.put_blocks({fb + j: b[x - a + j * BS:x - a + (j + 1) * BS] for j in range((y - x) // BS)})
            if x > a: s.write_blocks(sv, i, a, b[:x - a], piece, gap)
            if y < e: s.write_blocks(sv, i, y, b[y - a:], piece, gap)
            return
        s.unmap(sv, i, a, e); p = a; tot = 0
        if comp:                                     # one compressed extent, given as (stored bytes)
            n = len(comp) // BS; fb, m = s.alloc(n, s.data_next, exact=True); s.put_blocks({fb + j: comp[j * BS:(j + 1) * BS] for j in range(n)})
            s.xput((fb, EXTENT, n), s.owner(sv, i, a, comp=1)); s.fput(sv, i, a, 0, fb, n, 0, len(b), comp=1); tot = len(b) // BS; p = e
        while p < e:
            fb, n = s.alloc_data(min(piece, (e - p) // BS)); s.data_next += gap
            s.put_blocks({fb + j: b[p - a + j * BS:p - a + (j + 1) * BS] for j in range(n)})
            s.xput((fb, EXTENT, n), s.owner(sv, i, p)); s.fput(sv, i, p, 0, fb, n); p += n * BS; tot += n
        s.ino(sv, i, data=True, mapped=s.ino(sv, i)['mapped'] + tot)
    def prealloc(s, sv, i, off, n, size=None):
        while n:
            fb, m = s.alloc_data(n); s.xput((fb, EXTENT, m), s.owner(sv, i, off)); s.fput(sv, i, off, 2, fb, m); off += m * BS; n -= m
            s.ino(sv, i, data=True, mapped=s.ino(sv, i)['mapped'] + m)
        if size is not None: s.ino(sv, i, data=True, size=size)
    def symlink(s, sv, d, name, target):
        i = s.create(sv, d, name, S_IFLNK << 12 | 0o777)
        if len(target) <= 1919: s.fput(sv, i, 0, 1, 0, 0, 0, len(target), raw=target); s.ino(sv, i, size=len(target))
        else: s.write_blocks(sv, i, 0, target + bytes(BS - len(target)), 1, 0); s.ino(sv, i, size=len(target))
        return i
    def setxattr(s, sv, i, name, val):
        t = sv['t']; h = xattr_hash(s.key(sv), name); f = s.chain_find(t, i, XATTR, h, xattr_spans, name); nx = s.ino(sv, i)['nx']
        if f: hh, v, a, b, e = f; s.xattr_drop(e[1], e[3]); s.chain_del(t, i, XATTR, hh, v, a, b); nx -= 1
        if val is not None:
            nx += 1
            if len(val) <= 1024: e = struct.pack('<BI', 0, len(val)) + val
            else:
                n = (len(val) + BS - 1) // BS; runs = []; p = 0; val0 = val + bytes(n * BS - len(val))
                while p < n:
                    fb, m = s.alloc_data(min(n - p, 3)); s.data_next += 2; runs.append((fb, m)); s.put_blocks({fb + j: val0[(p + j) * BS:(p + j + 1) * BS] for j in range(m)})
                    s.xput((fb, EXTENT, m), s.owner(sv, i, 1 << 63)); p += m
                e = struct.pack('<BIQB', 1, len(val), s.gen, len(runs)) + b''.join(struct.pack('<QQ', *r) for r in runs)
            s.chain_add(t, i, XATTR, h, bytes([len(name)]) + name + e)
        s.ino(sv, i, nx=nx)
    def xattr_drop(s, kd, body):
        if kd == 1:
            for j in range(body[8]): s.xunref(struct.unpack_from('<Q', body, 9 + 16 * j)[0])
    # ---------------------------------------------------------------- commit, FORMAT 8
    def commit(s, clean=False, slot_only=False):
        out = {}; s.now += 1; G4 = s.G // 32768
        if not slot_only:
            # 1 and 2: the subvolume trees are finished; new nodes get their extent items, old ones lost them in node_deref
            for b, n in sorted(s.newnodes.items()): s.xput((b, EXTENT, 1), s.xitem(1, s.gen, 2, 0, 1, n.level, 1, n.owner, 0, 0))
            def cb(n):                                                                        # 4 and 5
                k = (n.block, EXTENT, 1); v = s.X.get(k); s.X.put(k, v[:20] + struct.pack('<I', n.ptr.crc) + v[24:])
            for sid, sv in s.subvols.items():
                p = sv['t'].close(out, cb); sv['raw'][0:40] = p.pack() + bytes(16); s.maxh = max(s.maxh, sv['t'].height())
                if s.R.get((sid, SUBVOL, 0)) != bytes(sv['raw']): s.R.put((sid, SUBVOL, 0), bytes(sv['raw']))
            if s.C is not None:                                                                # 6
                v = s.C.close(out).pack() + bytes(24)
                if s.R.get((T_CSUM, ROOT, 0)) != v: s.R.put((T_CSUM, ROOT, 0), v)
            pr = s.R.close(out); px = s.X.close(out)
            seen = set()                                                                       # 7
            while True:
                ch = {(b // s.G, (b % s.G) >> 15) for b in s.ta | s.tf}; new = {g for g, _ in ch} - seen
                if not new: break
                for gi in sorted(new): g = s.groups[gi]; s.GT.put((g.start, GROUP, g.length), g.pack())
                seen |= new
            for b in s.ta: g = s.groups[b // s.G]; o = b - g.start; assert not s.bits(g)[o >> 3] >> (o & 7) & 1; g.bits[o >> 3] |= 1 << (o & 7); g.used += 1    # 8
            for b in s.tf: g = s.groups[b // s.G]; o = b - g.start; assert s.bits(g)[o >> 3] >> (o & 7) & 1; g.bits[o >> 3] &= ~(1 << (o & 7)); g.used -= 1
            bm = []
            for gi, i in sorted(ch):
                g = s.groups[gi]; raw = bytes(g.bits[i * BS:(i + 1) * BS])
                g.valid ^= 1 << i                                                              # A11: also for the first write (it goes to copy B)
                g.written |= 1 << i; g.crc[i] = crc32c(raw); bm.append((g.bstart + i + (g.n if g.valid >> i & 1 else 0), raw))
            for gi in seen: g = s.groups[gi]; s.GT.put((g.start, GROUP, g.length), g.pack())
            pg = s.GT.close(out)
            s.stats.append({n: (t.h0, t.k, t.ins, t.created, t.maxchange) for n, t in dict(R=s.R, X=s.X, G=s.GT, **({'C': s.C} if s.C else {}), **{'S%d' % k: v['t'] for k, v in s.subvols.items()}).items()})
        else: pr, px, pg = [Ptr.unpack(s.prev_slot, o) for o in (144, 168, 192)]; bm = []
        sl = s.encode_slot(pr, px, pg, clean, slot_only)
        wl = [(b, s.pend[b]) for b in sorted(s.pend)] + [(b, out[b]) for b in sorted(out) if b in s.ta] + bm
        s.log = []; s.wr(wl); s.flush(); r = s.gen % 16                                       # 9
        s.wr([(17 + r, sl), (s.N - 16 + r, sl)]); s.flush()
        if not slot_only:
            s.held = [(g, f) for g, f in s.held if g + 3 >= s.gen] + [(s.gen, s.tf)]
            for t in [s.R, s.X, s.GT] + ([s.C] if s.C else []) + [v['t'] for v in s.subvols.values()]: t.settle()
        s.prev_slot = sl; s.gen += 1; log = s.log; s.begin(); s.log = []; s.node_next = 0
        return log
    def count_nodes(s, t):
        def rec(n):
            if isinstance(n, Ptr):
                if n.level == 0: return 1
                n = decode_node(s.rd(n.block), n)
            return 1 + sum(rec(e[1]) for e in n.items) if n.level else 1
        return rec(t.root)
    def encode_slot(s, pr, px, pg, clean, slot_only):
        b = bytearray(BS); un = any(struct.unpack_from('<I', v['raw'], 84)[0] & 0x16 for v in s.subvols.values())
        prev = s.prev_slot; pid = commit_id(prev) if prev else 0; peff = (struct.unpack_from('<Q', prev, 320)[0] or pid) if prev else 0
        struct.pack_into('<8sHHI16sQQ', b, 0, b'NXFSCMT\0', 1, 512, (1 if clean else 0) | (4 if un else 0), s.uuid, s.gen, s.N)
        b[144:168] = pr.pack(); b[168:192] = px.pack(); b[192:216] = pg.pack()
        nx = [s.count_nodes(s.R), s.count_nodes(s.X), s.count_nodes(s.GT), s.count_nodes(s.C) if s.C else 0, 0, 0]
        struct.pack_into('<QQQqI4xQQQ16sQQ6QQBB', b, 240, sum(g.used for g in s.groups), min(s.N // 100, s.N // 8, 1 << 18), s.next_subvol, s.now, 5, s.mounts, pid, s.session, s.pub,
                         peff if slot_only else 0, peff, *nx, s.nX, s.maxh, 0)
        if s.name: b[512:512 + 8 + len(s.name)] = struct.pack('<HBBI', 2, 0, 1, len(s.name)) + s.name        # A12: version of a record = 1
        struct.pack_into('<I', b, 4092, crc32c(bytes(b[:4092]))); return bytes(b)
    def write_labels(s):
        for sb in (16, 48, s.N - 17):
            b = bytearray(BS)
            struct.pack_into('<8sHHHBB16s16sHBBB3xQQq16xI', b, 0, b'NXFSLBL\0', 1, 1, 128, 1, 0, s.uuid, s.dev_uuid, 0, 12, 12, 16, sb, s.N, s.now, s.G)
            struct.pack_into('<I', b, 4092, crc32c(bytes(b[:4092]))); s.wr([(sb, bytes(b))])
        s.flush()

def fei(v): return dict(zip(('kind', 'comp', 'fl', 'blk', 'n', 'inner', 'len', 'gen'), struct.unpack_from('<BBH4xQQQQQ', v)))
def hash_list(v):
    p = 1
    while p < len(v): i, t, x, n = struct.unpack_from('<QBQB', v, p); yield p, p + 18 + n, (v[p + 18:p + 18 + n], i, t, x); p += 18 + n
def ref_list(v):
    p = 0
    while p < len(v): x, n = struct.unpack_from('<QB', v, p); yield p, p + 9 + n, (v[p + 9:p + 9 + n], x); p += 9 + n
def extref_list(v):
    p = 0
    while p < len(v): d, x, n = struct.unpack_from('<QQB', v, p); yield p, p + 17 + n, (v[p + 17:p + 17 + n], x, d); p += 17 + n
def xattr_spans(v):
    p = 1
    while p < len(v):
        a = p; n = v[p]; nm = v[p + 1:p + 1 + n]; p += 1 + n; kd, vl = struct.unpack_from('<BI', v, p); p += 5
        l = vl if kd == 0 else 9 + 16 * v[p + 8]; body = v[p:p + l]; p += l; yield a, p, (nm, kd, vl, body)
def xattr_list(v): return (e for _, _, e in xattr_spans(v))
def lz4_literal(data):
    """the simplest legal LZ4 block that is smaller: one byte repeated, as literal + match + 5 literals"""
    n = len(data); assert data == data[:1] * n
    m = n - 1 - 5 - 4; o = bytes([0x1F]) + data[:1] + b'\1\0'; m -= 15
    while m >= 255: o += b'\xff'; m -= 255
    return o + bytes([m]) + bytes([0x50]) + data[:5]
def lz4_block(raw):
    ul, cl = struct.unpack_from('<II', raw); b = raw[8:8 + cl]; o = bytearray(); p = 0
    while p < len(b):
        t = b[p]; p += 1; l = t >> 4
        if l == 15:
            while True:
                x = b[p]; p += 1; l += x
                if x != 255: break
        o += b[p:p + l]; p += l
        if p >= len(b): break
        d = b[p] | b[p + 1] << 8; p += 2; l = t & 15
        if l == 15:
            while True:
                x = b[p]; p += 1; l += x
                if x != 255: break
        for _ in range(l + 4): o.append(o[-d])
    if len(o) != ul: raise Corrupted('LZ4 length')
    return bytes(o)
