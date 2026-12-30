# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade

"""does the checker see it? each case changes one thing, with all checksums on the way made right again"""
from run import *
import nxc
def rebuild(dev, fs):
    pass
def case(name, f, expect=True):
    dev, fs, sv, want, I = build(small=True); f(fs, sv, I);
    try: fs.commit(); v = nxr.Vol(dev); e, n, _ = nxc.check(v)
    except Exception as x: e = [repr(x)]; n = []
    print('%-4s %-44s %s' % ('ok' if bool(e) == expect else 'MISS', name, (e + n)[:2]))
P = struct.pack_into
def xmod(fs, off, fmt, val, kind=2):
    k, v = next((k, v) for k, v in fs.X.scan() if v[24] == kind); v = bytearray(v); P(fmt, v, off, val); fs.X.put(k, bytes(v))
def item(sv, k, f): v = bytearray(sv['t'].get(k)); sv['t'].put(k, bytes(f(v) or v))
case('nothing changed', lambda fs, sv, I: None, False)
case('reference count too high', lambda fs, sv, I: xmod(fs, 0, '<Q', 7))
case('node count too high', lambda fs, sv, I: fs.snapshot(256, b's') if False else [fs.xref(k[0], 1) for k, v in list(fs.X.scan()) if v[24] == 1][:1])
case('leaked extent', lambda fs, sv, I: fs.xput((9000, EXTENT, 3), fs.owner(sv, 300, 0)))
case('block in use not in the bitmap', lambda fs, sv, I: fs.bits(fs.groups[0]).__setitem__(1500, fs.bits(fs.groups[0])[1500] ^ 1) or fs.csum({12000: 1, 12000: None}) or sv['t'].put((256, INODE, 0), sv['t'].get((256, INODE, 0))))
case('used wrong', lambda fs, sv, I: setattr(fs.groups[0], 'used', fs.groups[0].used + 1))
case('extent item count', lambda fs, sv, I: setattr(fs, 'nX', fs.nX + 1))
case('name only in the index', lambda fs, sv, I: sv['t'].delete((256, DIR_HASH, name_hash(fs.key(sv), b'hello.txt'))))
case('link count', lambda fs, sv, I: fs.ino(sv, I['hello'], links=3))
case('mapped blocks', lambda fs, sv, I: fs.ino(sv, I['one'], mapped=3))
case('attribute count', lambda fs, sv, I: fs.ino(sv, I['hello'], nx=1))
case('checksum missing', lambda fs, sv, I: fs.csum({next(b for k, v in fs.C.scan() for b in [k[0] + next(i for i in range(256) if v[i >> 3] >> (i & 7) & 1)]): None}))
case('checksum of a free block', lambda fs, sv, I: fs.csum({12345: 7}))

def low_height(fs, sv, I):
    o = fs.encode_slot
    def enc(*a): fs.maxh = 0; return o(*a)
    fs.encode_slot = enc
case('height in the slot too small', low_height)
def big(name, f, word):
    dev, fs, sv, want, I = build(); f(fs); fs.commit()
    try: e = nxc.check(nxr.Vol(dev))[0]
    except Corrupted as x: e = [str(x)]
    hit = [x for x in e if word in x]; print('%-4s %-44s %s' % ('ok' if hit else 'MISS', name, hit[:2]))
def unj(fs): fs.X.joins = False; [fs.xdel(k) for k in [k for k, _ in fs.X.scan()][20:75]]
big('joining rule broken', unj, 'joining')
def fillbad(fs):
    o = nxw.encode_node
    def enc(n, u):
        if n.level and n.owner == 2:
            for e in n.items:
                if not isinstance(e[1], Ptr) and e[1].new: e[1].ptr.fill += 1; break
        return o(n, u)
    nxw.encode_node = enc; fs.create(fs.subvols[256], 256, b'q', S_IFREG << 12 | 0o644)
big('fill in a pointer wrong', fillbad, 'fill')
