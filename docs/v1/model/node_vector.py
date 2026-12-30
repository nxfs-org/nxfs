# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# The encrypted node of VECTORS.md, computed from FORMAT.md 5 and ENCRYPTION.md 2, 5, 6 alone.
import struct,hmac,hashlib
from cryptography.hazmat.primitives.ciphers.aead import AESGCMSIV
def crc32c(b):
    c=0xffffffff
    for x in b:
        c^=x
        for _ in range(8): c=(c>>1)^(0x82f63b78 if c&1 else 0)
    return c^0xffffffff
assert crc32c(b'123456789')==0xe3069283
def hkdf(ikm,info,n):
    prk=hmac.new(bytes(32),ikm,hashlib.sha256).digest(); t=b'';o=b'';i=1
    while len(o)<n: t=hmac.new(prk,t+info+bytes([i]),hashlib.sha256).digest(); o+=t; i+=1
    return o[:n]
vol=bytes(range(0x10,0x20)); mk=bytes(range(0x40,0x60)); sub,addr,gen=257,3000,7
key=hkdf(mk,b'nxfs-node\x01',32); assert key.hex().startswith('c54356a6')
def k(o,t,f): return struct.pack('<QBQ',o,t,f)
meta=struct.pack('<B3xIQ40xQ',1,0,257,0); assert len(meta)==64
head=vol+struct.pack('<QQQBBBB',addr,sub,gen,0,0,1,0); assert len(head)==44      # bytes 8..52
plain=bytearray(4096-68)
def put(at,b): plain[at-68:at-68+len(b)]=b
put(68,struct.pack('<HH',2,21)); put(72,k(0,0,0)); put(89,b'\xff'*17)
put(120,k(0,8,0)+struct.pack('<HH',4032,64)); put(141,k(0,10,300)+struct.pack('<HH',4096,0)); put(4032,meta)
nonce=struct.pack('<Q',addr)[:6]+struct.pack('<Q',gen)[:6]
ct=AESGCMSIV(key).encrypt(nonce,bytes(plain),b'NXFS-NODE1'+head); body,tag=ct[:-16],ct[-16:]
rest=head+tag+body; assert len(rest)==4088
print(tag.hex(), '%08x'%crc32c(rest))
