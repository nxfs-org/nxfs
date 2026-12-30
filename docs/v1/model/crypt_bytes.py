#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade

"""The bytes of one key slot, one encrypted leaf, one data block with tag, from ENCRYPTION.md alone; every guess marked GUESS."""
import hmac, hashlib, struct, sys
from cryptography.hazmat.primitives.ciphers.aead import AESGCMSIV
from cryptography.hazmat.primitives.kdf.hkdf import HKDF
from cryptography.hazmat.primitives import hashes
def hk(ikm, info, n): return HKDF(hashes.SHA256(), n, None, info).derive(ikm)     # "empty salt" = 32 zero bytes = None: the same
T = [0] * 256
for i in range(256):
    c = i
    for _ in range(8): c = c >> 1 ^ (0x82F63B78 if c & 1 else 0)
    T[i] = c
def crc(b):
    c = 0xffffffff
    for x in b: c = T[(c ^ x) & 255] ^ c >> 8
    return c ^ 0xffffffff
assert crc(b'123456789') == 0xe3069283
vol = bytes(range(0x10, 0x20)); sub = 257; mk = bytes(range(0x40, 0x60)); rec = bytes(range(0x60, 0x80)); C = b'\x01'
nk, dk, nm = hk(mk, b'nxfs-node' + C, 32), hk(mk, b'nxfs-data' + C, 32), hk(mk, b'nxfs-dirhash' + C, 16)
print('node key', nk.hex()); print('data key', dk.hex()); print('name key', nm.hex())
# --- slot, type 3 (recovery), index 0
hdr = bytes([1, 1]) + bytes(6); sk = hk(rec, b'nxfs-slot-recovery', 32); nonce = bytes(range(0xa0, 0xac))
commit = hmac.new(mk, b'nxfs-commit', hashlib.sha256).digest()
def slot(incl):
    s = bytearray(104); s[0:4] = bytes([1, 0, 3, 0]); s[4:8] = struct.pack('<HH', 104, 0); s[8:20] = nonce; s[72:104] = commit
    def r(a, b): return bytes(s[a:b + (1 if incl else 0)])
    aad = b'NXFS-SLOT1' + vol + struct.pack('<QH', sub, len(hdr)) + hdr + r(0, 8) + r(20, 24) + r(72, 104) + r(104, 104)
    ct = AESGCMSIV(sk).encrypt(nonce, mk, aad); s[24:56], s[56:72] = ct[:32], ct[32:]
    return bytes(s), aad
half, a1 = slot(False); incl, a2 = slot(True)
print('slot, ranges read as [a, b):   aad', len(a1), 'bytes, tag', half[56:72].hex())
print('slot, ranges read as FORMAT 0: aad', len(a2), 'bytes, tag', incl[56:72].hex())
try: AESGCMSIV(sk).decrypt(nonce, half[24:72], a2); print('both read the same')
except Exception as e: print('a slot written by one reading cannot be opened by the other:', type(e).__name__, '= BadKey')
# --- leaf with one item (0, CRYPT_META, 0)
adr, gen = 1000, 7
def nonce_(a, g): return a.to_bytes(8, 'little')[:6] + g.to_bytes(8, 'little')[:6]      # GUESS: "low 6 bytes" little-endian, lowest first (only from FORMAT 0)
meta = bytes([1, 0, 0, 0]) + bytes(4) + struct.pack('<Q', 257) + bytes(40) + bytes(8); assert len(meta) == 64
pt = bytearray(4028); pt[0:4] = struct.pack('<HH', 1, 21); pt[4:21] = bytes(17); pt[21:38] = b'\xff' * 17
ent = struct.pack('<QBQ', 0, 8, 0) + struct.pack('<HH', 4096 - 64, 64); pt[52:52 + 21] = ent; pt[-64:] = meta
h = bytearray(52); h[0:4] = b'NXFE'; h[8:24] = vol; h[24:32] = struct.pack('<Q', adr); h[32:40] = struct.pack('<Q', sub); h[40:48] = struct.pack('<Q', gen); h[50] = 1
aad = b'NXFS-NODE1' + bytes(h[8:52]); ct = AESGCMSIV(nk).encrypt(nonce_(adr, gen), bytes(pt), aad)
blk = h + ct[-16:] + ct[:-16]; assert len(blk) == 4096; blk[4:8] = struct.pack('<I', crc(blk[8:]))
print('leaf: aad', len(aad), 'tag', ct[-16:].hex(), 'crc %08x' % crc(blk[8:]), 'fill', 21 + 64)
# --- data block
aad = b'NXFS-DATA1' + vol + struct.pack('<QQQ', sub, 2000, gen); assert len(aad) == 50
ct = AESGCMSIV(dk).encrypt(nonce_(2000, gen), b'hello\n' + bytes(4090), aad)
print('data: tag', ct[-16:].hex(), 'crc of the ciphertext %08x' % crc(ct[:-16]))
