# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade

"""Checker: every rule that the text states for a plain single-device volume. Built on the reader, not on the writer."""
import struct
from collections import Counter, defaultdict
from common import *
from nxr import *

ALLOWED = {T_ROOT: {ROOT, SUBVOL, DEFAULT_SUBVOL, RECEIVED, CRYPT_ROOT, SALVAGE}, T_EXTENT: {EXTENT}, T_GROUP: {GROUP}, T_CSUM: {CSUM},
           None: {INODE, INODE_REF, DIR_HASH, DIR_INDEX, EXTENT_DATA, XATTR, INODE_EXTREF, PENDING}}
def J(h): return h + (h - 1) * (h - 2) if h > 1 else 1
HMAX = [0, 39, 1406, 50618, 1822250, 65601002, 2361636074, 85018898666, 3060680351978]
def Hx(I): return max(i + 1 for i, n in enumerate(HMAX) if I >= n)

def check(vol, data=True):
    """returns (errors, notes, facts)"""
    err, note = [], []; E = err.append; s = vol.slot; N = vol.N; G = vol.label['group_blocks']; g0 = vol.gen
    bits = {}                                       # block -> why, for everything in use
    def use(b, n, why):
        for x in range(b, b + n):
            if x in bits: E('block %d used twice: %s and %s' % (x, bits[x], why))
            bits[x] = why
    # ---- labels
    for b in (16, 48, N - 17):
        try: l = parse_label(vol.dev.read(b), b)
        except Exception as e: l = None
        if l is None: note.append('label at %d is bad' % b); continue
        a, c = bytearray(vol.dev.read(b)), bytearray(vol.dev.read(16))
        a[56:64] = c[56:64] = bytes(8); a[4092:] = c[4092:] = b''
        if a != c: note.append('label at %d differs' % b)
        if any(vol.dev.read(b)[128:4092]): note.append('reserved label bytes')
    # ---- volume trees
    info = {}
    def tree(t, q):
        if q is None: info[t] = (0, 0, []); return
        cnt = [0]
        def visit(p, n):
            cnt[0] += 1; use(p.block, 1, 'node of tree %d' % t)
            if t == T_EXTENT and n['level']:
                it = n['items']
                for (ka, a), (kb, b) in zip(it, it[1:]):
                    if a.fill + b.fill <= 3000: E('joining rule: nodes %d and %d (%d + %d)' % (a.block, b.block, a.fill, b.fill))
            if n['level'] and n['items'][0][0] != n['low']: note.append('key 0 is not the low key in node %d' % p.block)
        L = []
        for k, v in vol.walk(t, q, visit=visit):
            if k[1] not in ALLOWED[t]: E('item type %d in tree %d' % (k[1], t))
            L.append((k, v))
        info[t] = (cnt[0], q.level + 1, L)
    tree(T_ROOT, s['root']); tree(T_EXTENT, s['extent']); tree(T_GROUP, s['group']); tree(T_CSUM, vol.csum)
    for i, t in enumerate((1, 2, 3, 4)):
        if info[t][0] != s['nodes'][i]: E('nodes of tree %d: %d, slot says %d' % (t, info[t][0], s['nodes'][i]))
    # ---- extent tree
    X = {}; pe = 0; ext_of = []
    for k, v in info[T_EXTENT][2]:
        st, _, ln = k; r = struct.unpack('<QQIIBBB5xQQQ', v); X[st] = (ln, r); ext_of.append(st)
        if not (1 <= ln <= 4096 and 64 <= st and st + ln - 1 <= N - 18): E('extent %d+%d outside' % (st, ln))
        if st < pe: E('extents overlap at %d' % st)
        pe = st + ln
        if st // G != (st + ln - 1) // G: E('extent %d+%d in two groups' % (st, ln))
        cnt, gen, fl, crc, ok, lv, ck, tr, ino, off = r
        if cnt < 1 or not 1 <= gen <= g0: E('extent %d count/generation' % st)
        if ok == 1:
            if ln != 1 or fl != 2 or ck != 1 or ino or off: E('node extent %d fields' % st)
        elif ok == 2:
            if fl & ~5 or not fl & 1 or crc or lv or ck: E('data extent %d fields' % st)
        else: E('extent %d owner kind %d' % (st, ok))
        use(st, ln, 'extent %d' % st)
    if len(X) != s['extent_items']: E('extent items %d, slot says %d' % (len(X), s['extent_items']))
    import bisect
    def xfind(b):
        i = bisect.bisect_right(ext_of, b) - 1
        return ext_of[i] if i >= 0 and b < ext_of[i] + X[ext_of[i]][0] else None
    # ---- checksum tree
    crcs = {}
    for k, v in info[T_CSUM][2]:
        m = int.from_bytes(v[:32], 'little')
        if k[0] % 256 or k[2] or not m or len(v) != 32 + 4 * m.bit_count(): E('checksum item %s' % (k,)); continue
        o = 32
        for i in range(256):
            if m >> i & 1:
                crcs[k[0] + i] = struct.unpack_from('<I', v, o)[0]; o += 4; x = xfind(k[0] + i)
                if x is None or X[x][1][4] == 1: E('checksum of block %d that is no data' % (k[0] + i))
    # ---- root tree
    subs = {}; roots = {}
    for k, v in info[T_ROOT][2]:
        if k[1] == SUBVOL:
            if k[2] or k[0] < 256 or k[0] >= s['next_subvol_id']: E('subvolume number %d' % k[0])
            subs[k[0]] = v
        elif k[1] == ROOT:
            roots[k[0]] = v
            if k[0] != T_CSUM: note.append('unknown tree %d' % k[0])
    # ---- subvolume trees: every node once, in all subvolumes together
    refs = Counter(); seen = {}; mapped = {}; maxh = 0; unfinished = False
    def mapping(b, n, comp, kind, ino, off, whole=False):
        x = xfind(b)
        if x is None or b + n > x + X[x][0]: E('mapping %d+%d is not in one extent item' % (b, n)); return
        r = X[x][1]; refs[x] += 1
        if r[4] != 2: E('mapping into an extent of kind %d' % r[4])
        if bool(r[2] & 4) != bool(comp) or comp and (x != b or X[x][0] != n): E('compressed extent %d' % x)
        if whole and (x != b or X[x][0] != n): E('attribute run %d' % b)
        for y in range(b, b + n):
            if mapped.setdefault(y, kind) != kind: E('block %d is written and preallocated' % y)
            if kind == 0 and y not in crcs: E('written block %d has no checksum' % y)
            if kind == 2 and y in crcs: E('preallocated block %d has a checksum' % y)
    def count_leaf(items):
        for k, v in items:
            if k[1] == EXTENT_DATA and v[0] in (0, 2): r = struct.unpack_from('<BBH4xQQ', v); mapping(r[3], r[4], r[1], r[0], *k[::2])
            elif k[1] == XATTR:
                try: L = xlist(v)
                except Exception: E('attribute item %s' % (k,)); continue
                for nm, kd, vl, runs, xg in L:
                    for a, n in runs: mapping(a, n, 0, 0, k[0], 1 << 63, True)
    def visit(p, n):
        x = xfind(p.block); refs[p.block] += 1 if p.block not in seen else 0
        if p.block in seen: return
        seen[p.block] = 1
        if x != p.block: E('node %d without extent item' % p.block); return
        ln, r = X[x]
        if r[4] != 1 or r[1] != p.gen or r[3] != p.crc or r[5] != p.level or r[7] != n['owner']: E('extent item of node %d does not fit' % p.block)
        if n['level']:
            for _, c in n['items']: refs_child[c.block] += 1
            if n['items'][0][0] != n['low']: note.append('key 0 is not the low key in node %d' % p.block)
        else: count_leaf(n['items'])
    refs_child = Counter()
    for sid, v in sorted(subs.items()):
        q = Ptr.unpack(v); fx, nl = struct.unpack_from('<HB', v, 104); fl = struct.unpack_from('<I', v, 84)[0]
        if fx < 176 or len(v) != fx + nl: E('subvolume item %d length' % sid)
        nexti, last, pend = struct.unpack_from('<QQ', v, 88) + struct.unpack_from('<Q', v, 128)
        if fl & 0x16: unfinished = True
        if fl & 8: raise Unsupported('encrypted')
        if fl & 2: note.append('subvolume %d is being deleted: not walked' % sid); continue
        if last > g0: E('last_snapshot')
        refs_child[q.block] += 1; maxh = max(maxh, q.level + 1); items = list(vol.walk(None, q, visit=visit))
        subvolume(vol, sid, v, items, E, note, crcs, nexti, pend, fl, data, g0)
    for b in seen: refs[b] = refs_child[b]
    for st, (ln, r) in X.items():
        if refs[st] != r[0]: E('extent %d+%d kind %d: count %d, found %d' % (st, ln, r[4], r[0], refs[st]))
    if maxh > s['max_h']: E('height %d in the slot is too small (%d)' % (s['max_h'], maxh))
    if unfinished and not s['flags'] & 4: E('slot flag 2 is missing')
    # ---- groups
    want = []; st = 0
    while st < N:
        ln = min(G, N - st)
        if min(st + ln, N - 17) - max(st, 64) >= 1024: want.append((st, GROUP, ln))
        st += G
    have = [k for k, _ in info[T_GROUP][2]]
    if have != want: E('groups %s, expected %s' % (have, want))
    n = G // 32768; total = 0; free = 0; gs = []
    for k, v in info[T_GROUP][2]:
        used, bs, kind, valid, written, *crc = struct.unpack_from('<QQBBB5x8I', v); gs.append((k[0], k[2], used, bs, valid, written, crc)); use(bs, 2 * n, 'bitmaps of group %d' % k[0]); total += used
        if kind != 1: E('group kind')
        if not (k[0] <= bs and bs + 2 * n <= k[0] + k[2]) or bs < 64 or bs + 2 * n > N - 17: E('bitmaps outside their group')
    if total != s['used_blocks']: E('used_blocks %d, groups %d' % (s['used_blocks'], total))
    for st, ln, used, bs, valid, written, crc in gs:
        exp = bytearray(G // 8); own = bytearray(G // 8); cnt = 0
        def mark(m, o): m[o >> 3] |= 1 << (o & 7)
        lo = 64 - st if st == 0 else 0; hi = min(N - 17, st + ln) - st
        for o in range(0, lo): mark(exp, o); mark(own, o)
        for o in range(hi, G): mark(exp, o); mark(own, o)
        for b in range(st + lo, st + hi):
            if b in bits:
                cnt += 1; mark(exp, b - st)
                if bs <= b < bs + 2 * n: mark(own, b - st)
        if cnt != used: E('group %d: used %d, found %d' % (st, used, cnt))
        free += hi - lo - cnt
        for i in range(n):
            if written >> i & 1:
                raw = vol.dev.read(bs + i + (n if valid >> i & 1 else 0))
                if crc32c(raw) != crc[i]: E('bitmap %d of group %d: crc' % (i, st)); continue
            else:
                raw = bytes(own[i * BS:(i + 1) * BS])
                if crc[i]: E('crc of a bitmap that was never written')
            if raw != bytes(exp[i * BS:(i + 1) * BS]):
                d = [st + i * 32768 + j * 8 for j in range(BS) if raw[j] != exp[i * BS + j]]; E('bitmap %d of group %d differs near %s' % (i, st, d[:5]))
        if written >> n or valid >> n: E('bits of bitmaps that do not exist')
    for b in bits:
        if not any(st <= b < st + ln for st, ln, *_ in gs): E('block %d (%s) is in no group' % (b, bits[b])); break
    # ---- data
    if data:
        for b, c in crcs.items():
            if b in mapped and crc32c(vol.dev.read(b)) != c: E('data block %d: crc' % b)
    # ---- SPACE 5
    I = len(X); hC, hR = info[4][1], info[1][1]; Xmax = I // 18 + 2; nG = info[3][0]; B = max(0, Xmax - info[2][0]); H = Hx(I)
    if info[2][1] > H: E('height of the extent tree %d, table allows %d' % (info[2][1], H))
    if info[2][0] > Xmax: E('nodes of the extent tree %d > Xmax %d' % (info[2][0], Xmax))
    Wf = J(H) + 17 * hC + hR + nG; F = 6 * s['max_h']; x = 2 * F + 2; xi = F + 1
    Wd = F + min(x * J(H), Xmax) + xi * (H + 1) + 2 * hC + hR + nG; R2 = max(Wf, Wd) + B
    if free < R2: E('invariant of SPACE 5.1: free %d < R2 %d' % (free, R2))
    if N < 1 << 20 and s['reserve_blocks'] > N // 8: E('reserve too large')
    facts = dict(gen=g0, heights=[info[t][1] for t in (1, 2, 3, 4)], nodes=s['nodes'][:4], extents=I, free=free, R2=R2, R1=max(s['reserve_blocks'], R2 + R2 // 4), subvols=len(subs), h=maxh)
    # ---- the slots of the ring
    for (r, i), raw in vol.all.items() if hasattr(vol, 'all') else ():
        o = vol.all.get(('B' if r == 'A' else 'A', i))
        if o is not None and o != raw: note.append('ring place %d: A and B differ' % i)
        elif o is None: note.append('ring place %d only in ring %s' % (i, r))
    if hasattr(vol, 'all'):
        bg = vol.by_gen()
        for g, raw in bg.items():
            if g - 1 in bg:
                a, b = parse_slot(bg[g - 1]), parse_slot(raw); pid = commit_id(bg[g - 1]); eff = a['trees_id'] or pid
                if b['parent_id'] != pid: E('parent_id of commit %d' % g)
                if b['parent_trees_id'] != eff: E('parent_trees_id of commit %d' % g)
                if b['trees_id'] not in (0, eff): E('trees_id of commit %d' % g)
    return err, sorted(set(note)), facts

def xlist(v):
    p = 1; out = []
    while p < len(v):
        n = v[p]; nm = v[p + 1:p + 1 + n]; need(n and len(nm) == n and b'\0' not in nm, 'attribute name'); p += 1 + n; kd, vl = struct.unpack_from('<BI', v, p); p += 5; runs = []; g = 0
        if kd == 0: need(vl <= 1024 and p + vl <= len(v), 'attribute value'); p += vl
        elif kd == 1:
            g, c = struct.unpack_from('<QB', v, p); runs = [struct.unpack_from('<QQ', v, p + 9 + 16 * j) for j in range(c)]; p += 9 + 16 * c; need(1 <= c <= 32 and 1025 <= vl <= 1 << 20 and all(r[1] for r in runs), 'attribute runs')
        else: raise Unsupported('attribute kind')
        out.append((nm, kd, vl, runs, g))
    need(p == len(v), 'attribute list'); return out

def subvolume(vol, sid, item, items, E0, note, crcs, nexti, pend, fl, data, g0):
    E = lambda m: E0('subvolume %d: %s' % (sid, m)); key = item[112:128]; by = defaultdict(lambda: defaultdict(list)); marks = set()
    for k, v in items:
        if k[1] not in ALLOWED[None]:
            if k[1] >= 192: note.append('item of unknown compat feature'); continue
            E('item type %d' % k[1]); continue
        if k[0] == 0:
            if k[1] != PENDING or v: E('item %s' % (k,))
            marks.add(k[2]); continue
        if k[0] < 256: E('inode number %d is reserved' % k[0])
        by[k[0]][k[1]].append((k[2], v))
    if pend: marks.add(pend)
    if marks and not fl & 16: E('marks but flag 4 is not set')
    if not nexti >= 257 or any(i >= nexti for i in by): E('next_ino')
    for m in marks:
        if m not in by: E('mark for an inode %d that does not exist' % m)
    ino = {}
    for i, d in by.items():
        r = d.get(INODE)
        if not r or r[0][0] or len(r[0][1]) < 160: E('inode %d has no inode item' % i); continue
        ino[i] = vol.inode((sid, Ptr.unpack(item), item), i)
    names = {}; hashes = {}; subdirs = Counter(); parent = {}
    for i, d in by.items():
        if i not in ino: continue
        a = ino[i]; typ = a['mode'] >> 12
        if a['mode'] >> 16 or typ not in (1, 2, 4, 6, 8, 10, 12): E('inode %d mode' % i); continue
        if typ not in (8, 10) and a['size'] or typ not in (2, 6) and a['rdev'] or typ != 4 and a['nexti'] or typ == 4 and a['nexti'] < 2: E('inode %d: field that does not belong to the type' % i)
        if not 1 <= a['created'] <= a['changed'] <= g0 or a['seq'] == M64 or a['proj']: E('inode %d generation/seq' % i)
        if any(n >= 10**9 for _, n in a['times']): E('inode %d nanoseconds' % i)
        if typ != 4 and (d.get(DIR_HASH) or d.get(DIR_INDEX)): E('names in inode %d that is no folder' % i)
        for x, v in d.get(DIR_INDEX, []):
            j, t, n = struct.unpack_from('<QBB', v); nm = v[10:]
            if n != len(nm) or not nm or nm in (b'.', b'..') or b'/' in nm or b'\0' in nm: E('name %r' % nm)
            if not 2 <= x < a['nexti'] : E('index %d of folder %d' % (x, i))
            names[i, x] = (nm, j, t)
            if t == 4: subdirs[i] += 1; parent[j] = i
            if j not in ino: E('name %r leads nowhere' % nm)
            elif ino[j]['mode'] >> 12 != t: E('type of name %r' % nm)
        H = dict(d.get(DIR_HASH, []))
        chain('folder %d' % i, H, E)
        for h, v in H.items():
            p = 1
            while p < len(v):
                j, t, x, n = struct.unpack_from('<QBQB', v, p); nm = v[p + 18:p + 18 + n]; p += 18 + n
                if (i, x) in hashes: E('index %d twice in the hashes of %d' % (x, i))
                hashes[i, x] = (nm, j, t); w = name_hash(key, nm)
                while w != h:
                    if not H.get(w, b'\0')[0] & 1: E('name %r cannot be found' % nm); break
                    w += 1
            if p != len(v): E('hash item %d' % h)
    if names != hashes: E('hash and index items differ: %s' % list(set(names.items()) ^ set(hashes.items()))[:3])
    if len({(i, n[0]) for (i, x), n in names.items()}) != len(names): E('a name twice in a folder')
    # references
    back = {}
    for i, d in by.items():
        for off, v in d.get(INODE_REF, []):
            p = 0
            if not v: E('empty reference item of %d' % i)
            while p < len(v): x, n = struct.unpack_from('<QB', v, p); back[off, x] = (v[p + 9:p + 9 + n], i); p += 9 + n
            if p != len(v): E('reference item of %d' % i)
        for off, v in d.get(INODE_EXTREF, []):
            p = 0
            if not v: E('empty reference item of %d' % i)
            while p < len(v):
                q, x, n = struct.unpack_from('<QQB', v, p); nm = v[p + 17:p + 17 + n]; back[q, x] = (nm, i); p += 17 + n
                if extref_hash(key, q, nm) != off: E('hash of a long reference')
    if back != {k: v[:2] for k, v in names.items()}: E('references and names differ')
    nl = Counter(v[1] for v in names.values())
    for i, a in ino.items():
        d = by[i]; typ = a['mode'] >> 12; size = a['size']
        if typ == 4:
            w = 2 + subdirs[i]
            if a['links'] != w and not (a['links'] == 0 and nl[i] == 0): E('folder %d: links %d, found %d' % (i, a['links'], w))
            if a['links'] and nl[i] != (0 if i == 256 else 1): E('folder %d has %d names' % (i, nl[i]))
        elif a['links'] != nl[i]: E('inode %d: links %d, names %d' % (i, a['links'], nl[i]))
        if a['links'] == 0 and i not in marks: E('inode %d has no link and no mark' % i)
        x = i; n = 0
        while a['links'] and typ == 4 and x != 256:
            x = parent.get(x); n += 1
            if x is None or n > len(parent): E('folder %d is not under the root' % i); break
        # attributes
        XA = dict(d.get(XATTR, [])); c = 0; chain('attributes of %d' % i, XA, E); seen = set()
        for h, v in XA.items():
            for nm, kd, vl, runs, xg in xlist(v):
                c += 1; w = xattr_hash(key, nm)
                if nm in seen: E('attribute twice')
                seen.add(nm)
                while w != h:
                    if not XA.get(w, b'\0')[0] & 1: E('attribute %r cannot be found' % nm); break
                    w += 1
                if kd == 1 and (sum(r[1] for r in runs) != (vl + BS - 1) // BS and a['links'] or not 1 <= xg <= g0): E('blocks of attribute %r' % nm)
        if c != a['nx']: E('inode %d: %d attributes, says %d' % (i, c, a['nx']))
        # file extent items
        end = 0; blocks = 0; ex = d.get(EXTENT_DATA, []); lim = (size + BS - 1) // BS * BS
        if ex and typ not in (8, 10): E('data in inode %d' % i)
        for off, v in ex:
            kd, cp, fx, b, n, inn, ln, g = struct.unpack_from('<BBH4xQQQQQ', v); m = 'extent item (%d, %d): ' % (i, off)
            if off < end: E(m + 'overlap')
            end = off + ln
            if fx < 48 or not 1 <= g <= g0: E(m + 'fixed_len or generation')
            if kd == 1:
                if off or b or n or inn or cp or ln != size or not 1 <= ln <= MAXITEM - fx or len(v) != fx + ln or len(ex) > 1: E(m + 'inline')
                continue
            if off % BS or ln % BS or not ln: E(m + 'alignment')
            if len(v) != fx: E(m + 'length')
            if kd in (0, 2) and not cp and (inn or ln != n * BS or not 1 <= n <= 4096): E(m + 'fields')
            if cp and (kd != 0 or cp != 1 or not 1 <= n <= 15 or inn % BS or inn + ln > 65536): E(m + 'compressed')
            if kd == 3 and (b or n or inn): E(m + 'lost')
            if kd != 2 and end > lim and i not in marks: E(m + 'behind the end of the file')
            if kd != 3: blocks += ln // BS
            if data and kd == 0:
                raw = b''.join(vol.dev.read(b + j) for j in range(n))
                if cp:
                    from nxw import lz4_block
                    ul, cl = struct.unpack_from('<II', raw)
                    if ul % BS or ul > 65536 or inn + ln > ul or (8 + cl + BS - 1) // BS != n or len(lz4_block(raw)) != ul or n >= ul // BS: E(m + 'LZ4 header')
                elif end > size and off <= size and any(raw[size - off:]) and i not in marks: E(m + 'the rest behind the end is not zero')
        if blocks != a['mapped']: E('inode %d: mapped blocks %d, found %d' % (i, a['mapped'], blocks))
        if typ == 10 and a['links']:
            if not 1 <= size <= 4095 or len(ex) != 1: E('symbolic link %d' % i)

def chain(what, H, E):
    for h, v in H.items():
        if len(v) == 1 and not v[0] & 1: E('%s: empty item %d without flag' % (what, h))
        if v[0] & 1 and h + 1 not in H: E('%s: chain ends without an item at %d' % (what, h + 1))
