# Values to test with

Numbers in hexadecimal, as values (on the disk they are little-endian). Computed by a program that shares no code with the engine; the tests of the engine must give the same.

| Function | Input | Result |
|---|---|---|
| CRC32C | ASCII `123456789` | `e3069283` |
| CRC32C | 4096 bytes 00 | `98f94189` |
| CRC32C | 32 bytes ff | `62a8ab43` |
| SipHash-2-4, key 00 01 … 0f | bytes 00 01 … 0e | `a129ca6149be45e5` |
| name, key 00 … 0f | `a` | `2ba3e8e9a71148ca` |
| name | `hello.txt` | `57f8179182282da5` |
| attribute | `user.x` (input `x:user.x`) | `72107b3227fca58b` |
| INODE_EXTREF | folder 256, name `a` | `42b606c440d8fbb5` |
| commit id | 4092 bytes 00 | `dc06f78b43479103` |
| session_id | commit id 0, public_uuid 10 … 1f, one device_uuid 20 … 2f, 1000 s, 5 ns, caller `abc` | `e15701bef15ff07d` |
| subvol_uuid, first 8 bytes | session_id 1, parent_id 9, generation 2, subvolume 257 | `d0a75276825df655` |
| subvol_uuid, last 8 bytes | the same | `aea3738d310a29fd` |

Hashes of names have their highest bit 0. The key of commit, session and subvolume ids is the ASCII text in `FORMAT.md` 3.1 and 7.1.

**RAID-Z2,** 5 members (`d` = 3), row 1 (blocks 3, 4, 5 of the chunk), bytes in hexadecimal:

| Column 0, 1, 2 | P | Q |
|---|---|---|
| `01`, `02`, `04` | `07` | `15` |
| `80`, `80`, `80` | `80` | `a7` |

P is on stripe 1, Q on stripe 2, the columns on stripes 3, 4 and 0, each at block 1 of the stripe.

**Encryption.** `volume_uuid` 10 … 1f, subvolume 257, master key 40 … 5f, cipher 1. Bytes in the order in which they are on the disk.

| What | Result |
|---|---|
| key for nodes | `c54356a61b4f50faf1655e3fc5469c524d0e68e716409e671ef0dc5ecd87075d` |
| key for data | `5d9db3b27f899329d25f01fc5da25c964ef6a26856e73aab734071e640aa2efe` |
| key for names | `ef689948f606a487c64e3384ec13b701` |
| slot of type 3, index 0, recovery key 60 … 7f, nonce a0 … ab: tag | `e4a6597d87820b84a807f600304fbb1c` |
| data block 2000, generation 7, content `hello`, a line feed, zeros: tag | `5e81342f903fd9cc720b0de4fdd136e1` |
| the same: CRC of the ciphertext, as a value | `e0d7c1d8` |
| node: tag | `616b77e4ad7a063bb20ccb5a2561b0ec` |
| the same node: CRC in its header, as a value | `1952617a` |

*The node* is a leaf of subvolume 257 and its root: block 3000, generation 7, level 0, flags 0. Two items: `(0, CRYPT_META, 0)`, 64 bytes at offset 4032, with version 1 and `next_ino` 257 and all else 0; and `(0, PENDING, 300)`, without data, offset 4096. (`model/node_vector.py` computes it from the texts alone.)
