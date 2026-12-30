# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade

"""Primitives written from FORMAT.md only (an earlier draft). No code is shared with any NXFS engine."""
import struct
BS = 4096
class Corrupted(Exception): pass
class Unsupported(Exception): pass

_T = []
for _i in range(256):
    _c = _i
    for _ in range(8): _c = (_c >> 1) ^ (0x82F63B78 if _c & 1 else 0)
    _T.append(_c)
_T2 = [(_T[a & 255] ^ (a >> 8)) for a in range(65536)]
_T2 = [_T[x & 255] ^ (x >> 8) for x in _T2]          # two bytes at once
def crc32c(b):
    c = 0xFFFFFFFF; T2 = _T2
    n = len(b) & ~1
    for w in struct.unpack('<%dH' % (n // 2), b[:n]):
        c = T2[(c ^ w) & 0xFFFF] ^ (c >> 16)
    if len(b) & 1: c = _T[(c ^ b[-1]) & 255] ^ (c >> 8)
    return c ^ 0xFFFFFFFF

M64 = (1 << 64) - 1
def siphash24(key, m):
    k0, k1 = struct.unpack('<QQ', key)
    v0, v1, v2, v3 = k0 ^ 0x736f6d6570736575, k1 ^ 0x646f72616e646f6d, k0 ^ 0x6c7967656e657261, k1 ^ 0x7465646279746573
    def rnd(v0, v1, v2, v3):
        v0 = (v0 + v1) & M64; v1 = ((v1 << 13) | (v1 >> 51)) & M64; v1 ^= v0; v0 = ((v0 << 32) | (v0 >> 32)) & M64
        v2 = (v2 + v3) & M64; v3 = ((v3 << 16) | (v3 >> 48)) & M64; v3 ^= v2
        v0 = (v0 + v3) & M64; v3 = ((v3 << 21) | (v3 >> 43)) & M64; v3 ^= v0
        v2 = (v2 + v1) & M64; v1 = ((v1 << 17) | (v1 >> 47)) & M64; v1 ^= v2; v2 = ((v2 << 32) | (v2 >> 32)) & M64
        return v0, v1, v2, v3
    n = len(m); t = m + bytes(7 - n % 8) + bytes([n & 255])
    for w in struct.unpack('<%dQ' % (len(t) // 8), t):
        v3 ^= w
        v0, v1, v2, v3 = rnd(*rnd(v0, v1, v2, v3))
        v0 ^= w
    v2 ^= 255
    for _ in range(4): v0, v1, v2, v3 = rnd(v0, v1, v2, v3)
    return v0 ^ v1 ^ v2 ^ v3
assert crc32c(b'123456789') == 0xE3069283
assert siphash24(bytes(range(16)), bytes(range(15))) == 0xa129ca6149be45e5

L63 = (1 << 63) - 1
name_hash = lambda key, name: siphash24(key, name) & L63
xattr_hash = lambda key, name: siphash24(key, b'x:' + name) & L63
extref_hash = lambda key, folder, name: siphash24(key, struct.pack('<Q', folder) + name) & L63
commit_id = lambda slot: siphash24(b'nxfs-commit-id-1', slot[:4092]) or 1

# registry
INODE, INODE_REF, DIR_HASH, DIR_INDEX, EXTENT_DATA, XATTR, INODE_EXTREF, CRYPT_META, PENDING = 1, 2, 3, 4, 5, 6, 7, 8, 10
ROOT, SUBVOL, DEFAULT_SUBVOL, RECEIVED, CRYPT_ROOT, SALVAGE, EXTENT, GROUP, CSUM = 20, 21, 22, 23, 24, 25, 30, 31, 50
T_ROOT, T_EXTENT, T_GROUP, T_CSUM, T_DEV = 1, 2, 3, 4, 6
KMIN, KMAX = (0, 0, 0), (M64, 255, M64)
kpack = lambda k: struct.pack('<QBQ', *k)
kunpack = lambda b, o=0: struct.unpack_from('<QBQ', b, o)
MAXITEM = 1967; ROOM = 4000; JOIN = 3000
S_IFDIR, S_IFREG, S_IFLNK = 4, 8, 10

class Ptr:
    __slots__ = ('block', 'gen', 'crc', 'level', 'kind', 'fill')
    def __init__(s, block, gen, crc, level, kind=1, fill=0):
        s.block, s.gen, s.crc, s.level, s.kind, s.fill = block, gen, crc, level, kind, fill
    def pack(s): return struct.pack('<QQIBBH', s.block, s.gen, s.crc, s.level, s.kind, s.fill)
    @staticmethod
    def unpack(b, o=0): return Ptr(*struct.unpack_from('<QQIBBH', b, o))
    def same(s, o): return s.pack()[:22] == o.pack()[:22]
