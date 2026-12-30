# NXFS disk format, version 1

Status: implemented by the engine in this repository. Companion documents: `COMPATIBILITY.md`
(how the format may change later), `SPACE.md` (free space and its limits),
`POOLS.md` (several devices), `ENCRYPTION.md`, `NAMESPACE.md` (rules for files, folders, attributes), `STREAM.md` (send and receive), `REPAIR.md`.

## 0. Conventions

- All integers are little-endian. A block is 4096 bytes.
- A **block address** is a *logical* address in blocks (u64). On a single device
  it is the physical block number. In a pool it is translated by chunks
  (`POOLS.md` 3). Address 0 never names anything: a pointer with block 0 means "none".
- **CRC** is CRC32C (Castagnoli), start value `0xFFFF_FFFF`, final XOR.
- **Generation** is the number of a commit, from 1 to 2^48 − 1.
- **Ranges:** "a … b" and "a – b" include both ends. `[a, b)` is without `b`; all ranges of bytes are written in this way.
- **Bits:** bit `b` of a set of several bytes (features, bitmaps, masks) is bit `b mod 8` of byte `⌊b/8⌋`, bit 0 the lowest. In lists of flags the number is that of the bit: "flag 3" has the value 8.
- **Input of a hash:** each number as the field that it comes from, little-endian; if nothing else is said, 8 bytes; in the order in which the text names them, nothing in between. `VECTORS.md` has values to test with.
- *Reserved* bytes are written as zero. A reader does not look at them, and keeps them
  when it changes the structure (`COMPATIBILITY.md` 4).
- All arithmetic on values from the disk is checked. A value outside its range is
  damage (`Corrupted`), never a panic. A value of a *kind* this version does not know
  is `Unsupported`, never damage (`COMPATIBILITY.md` 5).

## 1. Layout of a device

`N` is the number of blocks of the volume on this device. The device may be larger; blocks
from `N` on are never read or written, but for two exceptions: formatting clears the last 17 blocks of
the device, and the search for a lost label looks there (section 2).

| Blocks | Content |
|---|---|
| 0 – 15 | Never read or written by the engine, also not when formatting (boot code, partition tools) |
| 16 | Label, copy 0 |
| 17 – 32 | Commit ring A, slots 0 – 15 |
| 33 – 47 | Reserved |
| 48 | Label, copy 1 |
| 49 – 63 | Reserved |
| 64 … N − 18 | Data region |
| N − 17 | Label, copy 2 |
| N − 16 … N − 1 | Commit ring B, slots 0 – 15 |

Smallest volume: 4096 blocks (16 MiB). Largest: 2^48 blocks.

Label and ring A are 17 blocks in a row, so one read of 68 KiB finds the newest commit. With less memory: section 9.

A label is always 4096 bytes at byte 65,536 and byte 196,608, also if a later version has another block size. So an
old version can always read it and say `Unsupported`.

## 2. Label

**Only formatting a device, or adding it to a pool, writes a label.** It holds what never
changes. Everything that can change is in the commit slot, so it changes together
with a commit or not at all. No operation has to keep several labels in step.

| Off | Size | Field |
|---|---|---|
| 0 | 8 | magic `NXFSLBL\0` |
| 8 | 2 | `format_epoch` = 1. Another value: `Unsupported`. Not planned to change, ever |
| 10 | 2 | `label_version` = 1 |
| 12 | 2 | `fixed_len` = 128: length of the fields that `label_version` knows |
| 14 | 1 | 1: all CRC fields of nodes, slots, bitmaps and pointers are CRC32C. Another value: `Unsupported`. (The CRC of the label itself is always CRC32C.) These fields always remain 4 bytes; a stronger check would be a new field behind a feature |
| 15 | 1 | reserved |
| 16 | 16 | `volume_uuid`, the same on all devices of a pool, not zero. Internal: it is in every node and never changes. What users and other programs see is `public_uuid` in the slot |
| 32 | 16 | `device_uuid`, not zero, new each time a device is formatted or added |
| 48 | 2 | `device_id` (0 on a single device) |
| 50 | 1 | `block_log2` = 12 |
| 51 | 1 | `node_log2` = 12 |
| 52 | 1 | `ring_slots` = 16 |
| 53 | 3 | reserved |
| 56 | 8 | `self_block`: 16, 48 or N − 17, where this copy lies, always counted in 4096 bytes |
| 64 | 8 | `format_blocks`: N when the label was written |
| 72 | 8 | `format_time`, seconds, signed |
| 80 | 16 | reserved |
| 96 | 4 | `group_blocks`: a power of two, 2^15 … 2^18; default 2^18 (1 GiB) |
| 100 | 28 | reserved |
| 128 | … | reserved, up to 4092 |
| 4092 | 4 | CRC of bytes [0, 4092) |

A block size, node size or ring size other than the ones above is `Unsupported`.

**Order when formatting:** (1) write zeros to blocks 16 – 63, with the reserved ones, to ring B and the last label, and to the last 17 blocks of the device, flush; (2) build the
trees and bitmaps, flush; (3) write the commit slot to both rings, flush; (4) write the
three labels, flush. Before (4) nothing can be mounted.

Blocks 0 – 15 stay as they are, so boot code can be written before or after formatting. But the beginning of an older file system may lie there too, and other programs would then take the device for that one. So the *tool* `nxfs mkfs` looks at the first and the last 128 blocks: if it finds the mark of another file system, a partition table, a RAID or an NXFS volume that it knows, or anything but zeros anywhere in a file, it names it and stops. (Bytes on a device that it does not know do not stop it.) It looks again when it has the device for itself. With `--force` it goes on and clears these blocks first (boot code is written afterwards then). `nxfs add` and `nxfs replace` do the same with a new device. The library call only formats.

**Checking a copy, in this order:** (1) magic and CRC; if one is wrong, the copy is bad. (2) `format_epoch`, kind of checksum, block, node and ring size: if one is not as above, everything stops with `Unsupported`, which names the field. Such a label is *not* bad, and no other copy is tried. (3) `self_block`, `fixed_len` ≥ 128, the two uuids not zero, `group_blocks`, `format_blocks` 4096 … 2^48, `device_id` ≤ 65,534: if one is wrong, the copy is bad.
So an old version never says "no label" to a volume that is only too new.

**Finding the label.** Try block 16, then 48. If both are bad, try `device size − 17`: this
helps when the volume fills the device. Otherwise the end
of the volume is where a block has the magic, a right CRC and `self_block` equal to its own
place. Nothing searches for it by itself; a tool may (version 1.0 has none). A device
that ends there, as `losetup --sizelimit` makes one, is mounted as above.

- Copies that are good but differ in anything but `self_block`: the one at 16 counts, then
  48. The tool reports it.
- A label found only at the end of the device is used only if no slot in ring A
  (17 – 32) is good and belongs to another `volume_uuid`: it would be the rest of an older volume. If ring A has
  a good slot, and the newest one names this end of the device, nothing is unknown: the volume is mounted as always, and a read-write mount writes the two other copies again. If ring A has none,
  ring B lies right behind this label, and the volume is mounted **read-only**: it is unknown whether a newer commit was lost. `nxfs repair` writes labels and ring again (`REPAIR.md` 3, step 1).
- A read-write mount repairs a bad copy from a good one: same bytes, other `self_block`. It never writes a
  copy whose place is not proved by the chosen commit slot.

## 3. Commit slot

A commit with generation `g` writes slot `g mod 16` of ring A and of ring B: the same 4096
bytes, on every device of a pool.

### 3.1 Fixed part

The positions of this table never change in any later version. A later version can only use reserved bytes, add
records (3.2), or raise `fixed_len`.

| Off | Size | Field |
|---|---|---|
| 0 | 8 | magic `NXFSCMT\0` |
| 8 | 2 | `slot_version` = 1 |
| 10 | 2 | `fixed_len` = 512: where the records start |
| 12 | 4 | `flags`: bit 0 clean unmount, bit 1 written without all members, bit 2 there is unfinished work (a subvolume with flag 1, 2 or 4, that is bit 1, 2 or 4, of 7.1). It may be set without need, never the other way round |
| 16 | 16 | `volume_uuid` |
| 32 | 8 | `generation` |
| 40 | 8 | `total_blocks`: N on a single device, 2^47 in a pool |
| 48 | 32 | `incompat` feature set, 256 bits |
| 80 | 32 | `ro_compat` feature set |
| 112 | 32 | `compat` feature set |
| 144 | 24 | pointer to the root tree |
| 168 | 24 | pointer to the extent tree |
| 192 | 24 | pointer to the group tree |
| 216 | 24 | pointer to the device tree (pool only, else zero) |
| 240 | 8 | `used_blocks`: sum over all groups |
| 248 | 8 | `reserve_blocks` (`SPACE.md` 5) |
| 256 | 8 | `next_subvol_id`, 257 … 2^47 |
| 264 | 8 | `commit_time`, seconds, signed |
| 272 | 4 | `commit_time` nanoseconds, < 10^9 |
| 276 | 4 | reserved |
| 280 | 8 | `mount_count` |
| 288 | 8 | `parent_id`: commit id of the commit before |
| 296 | 8 | `session_id`: not zero, one per read-write mount, see below |
| 304 | 16 | `public_uuid`: the UUID that is shown and used for mounting; equal to `volume_uuid` after formatting (section 3.4) |
| 320 | 8 | `trees_id`: commit id of the newest commit that changed trees, bitmaps, data, a feature bit, or a record other than 16 (`POOLS.md` 2); 0 = this one (a slot cannot contain its own id) |
| 328 | 8 | `parent_trees_id`: the *effective* `trees_id` of the commit before |
| 336 | 48 | number of nodes of the volume trees 1, 2, 3, 4, 5 (0) and 6, u64 each |
| 384 | 8 | number of items in the extent tree |
| 392 | 1 | largest height of any subvolume tree, also of one in an item SALVAGE: the level in the root pointer + 1, also if the root has only one child. This and the next may be too large, never too small (`SPACE.md` 5) |
| 393 | 1 | largest height of any tag tree, in the same way; 0 if there is none |
| 394 | 118 | reserved |
| 512 | … | records |
| 4092 | 4 | CRC of bytes [0, 4092) |

**Commit id** = SipHash-2-4 of bytes [0, 4092) with the key `nxfs-commit-id-1`; 0 is replaced by 1.
It is not stored.

The **effective `trees_id`** of a slot is its field `trees_id` or, if that is 0, its own commit id. Every field that repeats the `trees_id` of another slot (here and in `POOLS.md`) holds the effective value, and only effective values are compared. 0 in such a field means "there is none" and is equal to nothing.

**`session_id` must be unique, not secret.** Its only purpose: two sessions that start from the same commit without seeing each other (two halves of a
mirror, each mounted alone) must not write commits with equal ids. It protects against accidents, not against an attacker. It is
SipHash-2-4, key `nxfs-session-id1`, of: id of the commit that was mounted (0 when formatting), `public_uuid`, `device_uuid` of each device in use in the order of
`device_id`, mount time (seconds, then nanoseconds as 8 bytes), and up to 32 bytes that the caller can add (random numbers, a timer; may be empty). 0 is replaced by 1.
Two such sessions never use the same set of devices, so the values differ also with a stopped clock and without
random numbers. A read-write mount therefore never has to wait for random numbers. (An exact copy of *all* devices, used
separately from the original, is told apart only by time and the caller's bytes. If both are equal too, the sessions have the same `session_id`. This does no harm as long as devices of the two copies are never put together into one pool, which single devices never are (for `subvol_uuid` see 7.1); and after `new-id` on one of them (3.4) it cannot happen any more.)

Real random numbers are needed only for formatting (`volume_uuid`, `device_uuid`), for the `dir_hash_key` of a subvolume (7.1), for a new `public_uuid` and for encryption keys. The caller supplies them.
If it says that it has none, these calls fail with an error of their own, `NoRandom`. A weaker value is never used silently.

**Values after formatting.** The first commit has generation 1, so it is in slot 1 of both rings. `parent_id`, `trees_id`, `parent_trees_id` and `mount_count` are 0, `next_subvol_id` is 257, the clean flag is set, and `incompat` has only what was asked for. All groups of a single device have kind 1 (mixed).
There is one subvolume, 256, with an empty name, `parent` 0, number of birth 1 and `last_snapshot` 0. Its root folder is inode 256, with generation 1, 2 links, `next index` 2 and `change_seq` 0; `next_ino` is 257. The checksum tree need not exist.

### 3.2 Records

From `fixed_len` on, one after the other, each on a multiple of 8:

`tag u16 | class u8 | version u8 | len u32 | len bytes | zeros up to a multiple of 8`

`fixed_len` is a multiple of 8, from 512 to 4088. A header of 8 zero bytes ends the list, if there is room for one; a reader looks only at its tag (0). What is behind it, up to 4092, is written as 0 and not looked at. `class`: 0 ignore if unknown, 1 mount read-only if unknown, 2 refuse if
unknown. **Any other class is taken as 2,** and a known tag with another class than in the table below is damage. **A record ends, with its zeros, at byte 4088 of the slot or before.** One that does not is damage. An unknown record is copied unchanged into
every later slot. If the records of a commit do not fit, the operation that caused
it fails with `Invalid` before it changes anything. In a pool with 16 members about 1300 bytes stay for names of features and
later records, enough for 40 features with names of up to 16 bytes. If only the *names* do not fit, they are left out (`name_len` 0) from the highest bit down; the bits are what counts.

All records of this version have `version` 1. No tag occurs twice. **Records 1 and 2 never get another version:** every version must be able to change them, and could not do that with one it does not know. Something new gets a new tag.

**A record of class 2 belongs to a feature of class `incompat`** whose bit is set as long as the record is there. So a reader that has checked `incompat` need not look at records (section 9). A *local* feature (`COMPATIBILITY.md` 3) never has a record of class 2.

| Tag | Class | Record |
|---|---|---|
| 1 | 0 | Features in use, may be missing if there are none: per feature `class u8 (0 incompat, 1 ro, 2 compat) \| bit u8 \| reserved u8 \| name_len u8 \| reserved 4 \| count u64 \| name (at most 24 bytes) \| zeros up to a multiple of 8`. `COMPATIBILITY.md` 3 |
| 2 | 0 | Volume name, UTF-8, at most 128 bytes |
| 3 | 1 | The volume has grown: each `total_blocks` from before, u64, ascending, at most 32 (section 3.3) |
| 16 | 2 | Pool members (`POOLS.md` 2) |
| 17 | 2 | System chunks (`POOLS.md` 3) |

### 3.3 Which slot counts

A slot is **good** if magic and CRC are right, `volume_uuid` is the label's, `generation` is in
range and `generation mod 16` is its place in the ring. Then, in this order:

1. Read ring A and, for each `total_blocks` that a good slot of ring A names, ring B at that end. Only if ring A has no
   good slot: ring B at `format_blocks` *and* at the end of the device (section 2); a volume found in this way is always
   mounted **read-only**, because a newer commit may be lost. `nxfs repair` writes ring A again. Take the good slot with the highest generation. (Pools: `POOLS.md` 5.)
2. Look at the features before anything else in it, in the order of `COMPATIBILITY.md` 3: `incompat`, `ro_compat`, unknown records.
3. Two good slots with this generation and different bytes: mount read-only, report damage.
4. Look at the places where the next commits would stand, beginning with the generation after the highest one.
   If a place *cannot be read* in both rings (an I/O error, not a wrong CRC): mount read-only, because a finished commit may be there.
   A place that has an older good slot in one of the rings, or that was never used (its next generation is at most 16), ends the search:
   a commit is finished only when its slot is in both rings, so none was finished there, and none after it. Unreadable places further on hide nothing.
5. Check pointers and roots of all volume trees. If that fails, take the next older slot, mount
   **read-only** and report it: a power cut cannot cause this. An older slot with features that this version does not know is passed over.
6. **A read-write mount first writes the slot it has chosen to its place in both rings again, and flushes,** if either ring lacks it or the last session was not
   closed cleanly. If one of the two places cannot be written, section 8, step 9 applies. Only then it reports anything as durable: what was read may be in a cache of the device only.
   For the same reason a slot that is read a second time in one mount counts only if generation and `commit_id` are still the same: after a flush that failed, a cache can forget the block, and the place then shows the commit from 16 generations before.
7. **Then it writes each copy of a slot again that cannot be read, from the other ring.** If one of the 9 places after the newest commit does not take it, the slot of a commit that was cut off can stand there. That commit was never reported, but the place may become readable again later, when blocks of that commit have been written over.
   So before anything else is written, slots with the same trees are written, until the newest one has a greater generation than any slot that can stand there. (9: the slot of a commit and the 8 of section 8, step 9.)

Fields that must be in range: on a single device `total_blocks` from 4096 up to the size of the device and 2^48; all pointers of kind 1, inside the data region, their generations
≤ `generation`; `used_blocks` and `reserve_blocks` ≤ data region; `next_subvol_id` 257 … 2^47; the numbers of nodes ≥ 1 for trees that exist and ≤ `used_blocks`;
the number of items in the extent tree at most 190 for each of its nodes (more entries of 21 bytes do not fit into a node, whatever a later version puts there); the two largest heights ≤ 16. (Wrong nanoseconds in the time of the commit have a line in the report of `check`; no commit is given up for them.)
In a pool, "inside the data region" means for a logical address: inside a chunk, and for its size: the sum of the chunks. The pointer to the device tree is checked against record 17, everything else as soon as the device tree is read.

**Growing a volume** (a single device; a pool gets members). The volume must have no damage in its groups. Every version uses a volume that
has grown like any other. If record 3 is damaged, the old ends are unknown, and the volume is read-only.

1. Write zeros to ring B and the label at the new end. Flush.
2. Write the label at the new end, with the *old* `format_blocks`: the copies differ in `self_block` only. Flush.
3. One commit has the new `total_blocks`, writes ring B at the new end and adds the old size to record 3. A group that was short until now gets a new length in its key, and the commit writes every written bitmap block of it whose bits change: those behind the old end. (The 17 blocks at the old end had the bit 1 already, and keep it.) (One that was never written stays so: what it stands for includes the old ends, `SPACE.md` 2.) `used` of a group goes up by the blocks of the old end that lie in it, and the bitmaps of a group that is made here or later never lie in an old end. (They lie at the first place of the group in the data region where no old end is. If a short new group has no such place, the volume cannot have this size.) **Then a second slot with the same trees.** The growth is done, and reported, only when *two* slots with the new size are each in ring A and in ring B at the new end.
   (A slot counts here only if this session has written it, or if the old ends hold zeros already: ring A can show one that is in a cache only.)
   *Reason:* ring B at the new end is found only through a slot in ring A that names it. If there were only one and its place went bad, the older commit would be mounted without a message.
4. Only when ring A has these two slots: write zeros to ring B and the label at the old end. Flush.

**The last 17 blocks before an old end are never used for anything again** (68 KiB for each growth). Their bits are permanently 1 (`SPACE.md` 2). Older slots in ring A name the old end for some time, and the label names it always, so these places are read as a ring again and again. If files could lie there, a file that looks like a slot could become the newest commit.
A read-write mount looks at the old ends of record 3 and writes zeros where there are none yet; so a power cut before step 4 does no harm. Before that it writes the second slot of step 3 itself, if the volume has grown and ring A does not have two good ones with the present size. Record 3 has at most 32 sizes; after that the volume cannot grow any more. A volume never gets smaller in this version.
**A volume grows by at least 17 blocks,** so an old end never touches ring B and label at the new one. Only entries of at most `total_blocks` − 17 name an old end. A larger one can come from a later version that made the volume smaller: it is no damage, it is kept, and nothing is read or written there.
Which old ends count is said by the record alone. So a later version may take entries out, and free their blocks in the same commit, as soon as the end holds zeros and no slot of ring A names that size any more; but never the entry for `format_blocks`, which the label names permanently.

### 3.4 Copies of a volume

One image may be written to many devices. This is allowed. All copies then have the same `volume_uuid`, `device_uuid` and `public_uuid`.

- **`nxfs new-id`** (and a library call) gives a copy a new `public_uuid`. It is one ordinary commit, takes no time, and can be done at any time, for example at the first start, when random numbers are there.
- A single-device volume never looks for other devices. So copies in the same computer cannot be mixed up by the engine; the tools and the system see different `public_uuid`s.
- Whatever identifies a volume to the outside uses `public_uuid`: mounting by UUID, `f_fsid`, NFS handles, `nxfs features`. After `new-id`, old NFS handles are stale. That is intended.
- `subvol_uuid`s of subvolumes in the image stay the same in all copies, which is right: they have the same content. New ones are different, because `session_id` is part of their hash.
- An image for many devices should have no encrypted subvolume, because all copies would have the same key. It is created on the copy.
- Names: section 7.1, `dir_hash_key`.
- **Pools:** if two devices with the same `device_uuid` are present, the pool is not opened, and the message names both. A copy of a pool can be opened only without the original.

## 4. Tree pointer

24 bytes, or 40 with kind 2:

| Off | Size | Field |
|---|---|---|
| 0 | 8 | block address |
| 8 | 8 | generation in which the node was written |
| 16 | 4 | CRC of the node: the value of its header field `crc` |
| 20 | 1 | level, 0 = leaf, at most 15 |
| 21 | 1 | kind: 1 plain node, 2 encrypted node |
| 22 | 2 | `fill`: bytes that the node uses for entries and data: items · 21 + the lengths of all data in a leaf, children · `entry_len` in an internal node. Neither header nor gaps count. So a writer knows whether two neighbours fit into one node without reading them (`SPACE.md` 5). 0 in a pointer that does not stand in a node of the same tree (slot, root item, subvolume item, `CRYPT_META`): a root has no neighbour, and for an encrypted subvolume the number would show how much is in it |
| 24 | 16 | kind 2 only: AES-256-GCM-SIV tag of the node |

**The pointer proves the node.** A copy with another CRC than the pointer is a wrong copy,
although it may be a perfectly formed older node with the same address and generation. A reader
tries the other copies and reports the wrong one.

## 5. Node

One block.

| Off | Size | Field |
|---|---|---|
| 0 | 4 | magic: `NXFN` plain, `NXFE` encrypted |
| 4 | 4 | `crc`: CRC of bytes [8, 4096) |
| 8 | 16 | `volume_uuid` |
| 24 | 8 | own block address |
| 32 | 8 | owner: tree id that wrote it |
| 40 | 8 | generation |
| 48 | 1 | level |
| 49 | 1 | flags: bit 1 node of a tag tree (encrypted only); others 0 |
| 50 | 1 | `node_version` = 1 |
| 51 | 1 | reserved |
| 52 | 2 | item count |
| 54 | 2 | `entry_len`: 21 in a leaf, 41 (kind 1) or 57 (kind 2) in an internal node |
| 56 | 17 | low key, included |
| 73 | 17 | high key, not included; all ones = no limit |
| 90 | 6 | reserved |
| 96 | … | entries |

- **Leaf:** entries `key 17 | data offset u16 | data length u16` grow upwards; the data grows down from the end. The offset counts from byte 0 of the block, also in an encrypted node. The data lies between the end of the entries and 4096, in any order; gaps are allowed, and bytes that belong to nothing are written as zero. For every item: `end of the entries ≤ offset`, and `offset + length ≤ 4096`. For an item without data the offset has no meaning, but must lie there too (so 4096 is allowed), and such an item overlaps nothing.
- **Internal node:** entries `key 17 | tree pointer`. `key 0` is the low key of the node. Child `i` is responsible for the keys from `key i` up to, not including, `key i+1`; the last one up to the high key of the node. At most 97 children (kind 1).
- **The limits of a child can be narrower than what its parent makes it responsible for** (when a neighbour was removed). A key that is outside the limits of the child does not exist. An insertion that belongs there first gives the child, which is copied anyway, the full limits from its parent, and an internal node also its new `key 0`; then it goes on downwards in the same way.
- **Empty nodes:** only a leaf that is the root may be empty. If an internal root loses its last child, it becomes an empty leaf. For a volume tree, "no tree" and "one empty leaf" mean the same; both are allowed, but root, extent and group tree always have a node. "No tree" is a pointer with block 0; for the checksum tree the root item may also be missing.
- A node is accepted only if: magic, CRC, uuid, own address, generation and level are as the pointer says; bit 1 of `flags` is as the tree demands; the owner is the tree that is read
  (for subvolume trees: any subvolume, because snapshots share nodes); the limits lie inside those that the parent gives (they may be narrower: when a neighbour was removed or the node is shared); keys strictly increase and lie inside the limits; all data lies inside the node and does not overlap.
- **A root node has no limits:** its low key is 0 and its high key is all ones. A reader refuses anything else as a root. (Otherwise the leftmost node below the root of an encrypted subvolume could be put in its place, and everything to the right of it would seem not to exist.)
  If a root has one child left, that child takes its place only if this commit has written the child anyway, with its limits made full. Else the root stays, with one child: the next change goes through this child and does it then. So this never costs a node more.
- `node_version` larger than known: `Unsupported`, before anything else in the node is judged. An unknown bit in `flags` too (`COMPATIBILITY.md` 5). `entry_len` larger than known in a leaf or internal node of a known version: damage.
- An item has at most 1967 bytes (more is damage), so that two always fit, also into an encrypted node (2 · (21 + 1967) = 3976). So a node that is too full can always be split into two.
- When a node is split or joined, its reserved header bytes come from the left one.
- In the extent tree and the device tree, neighbours that fit together into 3000 bytes must be joined (`SPACE.md` 5). In other trees this is the choice of the version that writes, within the limits of `SPACE.md` 3.

**Encrypted node** (`NXFE`): bytes [0, 52) as above (with `node_version` at 50), then the 16-byte tag at 52, then ciphertext from 68 to 4096.
Plaintext of [68, 4096): `count u16 | entry_len u16 | low 17 | high 17 | reserved 14`, entries from 120. At most 69 children.
Nonce, additional data and keys: `ENCRYPTION.md`. The additional data uses `volume_uuid`, never `public_uuid`.

## 6. Keys

17 bytes: `objectid u64 | type u8 | offset u64`, ordered by objectid, type, offset. All ones is reserved for "no limit" and is never a key.

## 7. Trees

| Id | Tree | Found from | Its nodes have extent items |
|---|---|---|---|
| 1 | Root tree | slot | no |
| 2 | Extent tree | slot | no |
| 3 | Group tree | slot | no |
| 4 | Checksum tree | root tree | no |
| 5 | not used | | |
| 6 | Device tree (pool) | slot | no |
| 7 – 15 | reserved | | no |
| 16 – 255 | trees of later features | root tree | **yes** |
| ≥ 256 | Subvolumes | root tree | **yes** |
| the same number | Tag tree of an encrypted subvolume | `CRYPT_META` in the subvolume tree | **yes** |

Trees 1 – 4 and 6 are the **volume trees**. Their nodes are never shared, and each is found by walking from the slot. So their nodes need no entry
anywhere but the bitmap. This is what breaks the circle in which changing the space trees changes the space trees (`SPACE.md` 3).

Later features must give extent items to their nodes and data. An old version then still knows every block in use, also without knowing the feature.

### 7.1 Root tree (1)

| Key | Value |
|---|---|
| `(tree id, ROOT, 0)` | Root item: `tree pointer 40 (kind 1 uses 24, rest reserved) \| flags u32 \| reserved 4`. That of the checksum tree has kind 1 |
| `(subvol, SUBVOL, 0)` | Subvolume item |
| `(0, DEFAULT_SUBVOL, 0)` | u64: subvolume mounted by default (absent: 256) |
| `(subvol, RECEIVED, 0)` | `sender uuid 16 \| sender's number of birth 8`, from the header of the stream. A received copy only; see below |
| `(subvol, CRYPT_ROOT, 0…8)` | Key slots (`ENCRYPTION.md`) |
| `(subvol, SALVAGE, 0)` | `pointer to a new tree 40 \| pointer to the old one 40 \| number of items u64`: a salvage that is not finished. The first pointer is never 0. The second one is 0 while the new tree is being taken away (`REPAIR.md` 4). The nodes of the new tree have extent items. Every program that writes must know this item |

**Subvolume item**, fixed part 176 bytes, then the name:

| Off | Size | Field |
|---|---|---|
| 0 | 40 | root pointer (kind 2 if encrypted; kind 1 uses 24 bytes, rest reserved) |
| 40 | 16 | `subvol_uuid` |
| 56 | 8 | parent subvolume |
| 64 | 8 | number of birth: generation of the commit that made this subvolume. It never changes |
| 72 | 8 | creation time, seconds, signed |
| 80 | 4 | creation time, nanoseconds, < 10^9 |
| 84 | 4 | flags: 0 read-only, 1 being deleted, 2 receiving, 3 encrypted, 4 there is unfinished work in it (7.5), 5 basic: a small reader can always read it (9). Bits 16 – 31: *a version that does not know one cannot interpret the contents of the subvolume* (`COMPATIBILITY.md` 5); version 1.0 has none |
| 88 | 8 | `next_ino` (0 if encrypted) |
| 96 | 8 | `last_snapshot`: generation of the last commit in which it was the origin **or the result** of a snapshot; 0: never. See below |
| 104 | 2 | `fixed_len` = 176 |
| 106 | 1 | `name_len` |
| 107 | 1 | reserved |
| 108 | 4 | `state`: 0, or the four letters `DELE` with flag 1, `RECV` with flag 2. See below |
| 112 | 16 | `dir_hash_key`: key for the hashes of names in this subvolume. 0 if encrypted: then it comes from the key of the subvolume |
| 128 | 8 | `pending_ino`: an inode with unfinished work (7.5), or 0. 0 if encrypted |
| 136 | 24 | being deleted: how far (7.5) |
| 160 | 8 | `crypt_root`: the subvolume whose key slots count (`ENCRYPTION.md`); 0 if not encrypted |
| 168 | 8 | reserved |
| `fixed_len` | | name, at most 255 bytes. `fixed_len` (176 … 1712) + `name_len` is the length of the item |

**The state of a subvolume stands in two places,** flags 1 and 2 and the field `state`: living (neither flag, 0), being deleted (flag 1, `DELE`) or receiving (flag 2, `RECV`). Never both flags. An encrypted one that is being deleted has the root pointer 0 as well (`ENCRYPTION.md` 10). (A root pointer *is 0* if its block is 0, whatever the rest says; written are 40 bytes 0.) A change to one of them changes all of them in the same commit. The cursor (7.5) of a living one is 0.
If the places do not agree, the subvolume is damaged: no work of 7.5 is done in it or on it, and it is no origin of a snapshot and no parent of a stream. If `state` and the cursor are 0, and the root pointer is not 0 and has kind 1, it can still be mounted read-only, whatever its other fields say: its root is a plain node that the pointer proves. Otherwise opening it is `Corrupted`. The volume is mounted all the same. `repair` puts it right (`REPAIR.md` 2), and the user can delete it.
**The commit that begins a deletion** always leaves fields that agree, whatever they were before: flag 1 set, flags 2 and 5 not, `DELE`. If the root pointer is not 0 and its kind is neither 1 nor 2, the root node says first what it is (`REPAIR.md` 3, step 1); if it is bad in all copies, the root pointer becomes 0; if it cannot be read, the call fails. Then:
- *plain*, if the subvolume has no sign of encryption (`ENCRYPTION.md` 12), or a root pointer of kind 1 that is not 0 and only one sign beside it: flag 3 not set, `crypt_root` 0, the root pointer with the right kind, the cursor as it is;
- *encrypted* otherwise: flag 3 set, `crypt_root` its own number, 40 bytes 0 as root pointer, the cursor 0.

**The signs of encryption** in the subvolume item must agree too:

| | flag 3 | `crypt_root` | root pointer |
|---|---|---|---|
| plain | not set | 0 | kind 1; when being deleted also 0 |
| encrypted | set | its own number | kind 2; when being deleted always 0 |

If neither line fits, the same holds as above: damaged, and nothing is deleted. One wrong bit never leads from one line to the other. (If one takes flag 3 away in the middle of a deletion, `crypt_root` still shows it. The rest would be deleted as a plain one otherwise, whose tree seems to be gone already, and its extent items would remain permanently.) Items CRYPT_ROOT are not asked here: an encrypted one that is being deleted may have lost them, and one with the number of a plain subvolume is a wrong item (`REPAIR.md` 3), which goes with the subvolume.

`dir_hash_key` keeps anybody from choosing names that all have the same hash, which would make a folder slow. A snapshot or clone has the key of its origin (the stored hashes depend on it). A new, empty subvolume
gets a new random key, or, only if the caller asks for that, the one of an existing subvolume. So a system image that is copied many times can have a system part with a known key, where only
the system makes files, and create the subvolume for the user's files on the copy, with a key of its own.

**`last_snapshot`** says what may be shared. A snapshot taken in commit `g` sets it to `g` in the origin *and in the new subvolume*: everything that either has at that moment is shared. Blocks may be written in place (section 8) only if the `generation` in their **extent item** is **greater** than `last_snapshot` of the subvolume that writes. (Equal is not enough: they can have been allocated in the same commit before the snapshot.) If it were 0 in the new subvolume, two snapshots would write into the same blocks, with correct checksums.

**Names of subvolumes** have 1 – 255 bytes, any but `/` and NUL, not `.` or `..`; only one subvolume has an empty name, the one made when formatting, unless it has been renamed. No two have the same name, also not one that is being deleted. `DEFAULT_SUBVOL` that names nothing, or something that cannot be mounted, makes a mount without a given subvolume fail; it is not replaced silently.

**An encrypted subvolume has no snapshots, and its extents are not shared with another subvolume.** Freeing it while it is locked relies on that (7.5). A version that allows it needs a feature of class `incompat`.

`subvol_uuid` = two SipHash-2-4 values of `session_id`, `parent_id` of the commit in which it gets this uuid, the generation of that commit and the subvolume number, with the keys `nxfs-subvol-id1a` and `nxfs-subvol-id1b`.
If the running transaction has other changes, it is committed first. So `parent_id` stands for everything that the volume contained, and two copies of an image that have the same `session_id` (3.1) give the same uuid only to equal contents.

**A uuid belongs to contents that do not change.** A stream names the parent of a difference by it, and the receiver relies on that. So: a snapshot or clone never gets the RECEIVED item of its origin; and removing flag 0 (read-only) gives the subvolume a new `subvol_uuid` and removes its RECEIVED item in the same commit. Setting flag 0 on an existing subvolume also gives it a new `subvol_uuid` in that commit: the old one is from before its last changes. In this version only the end of a receive does that (`STREAM.md` 7).

### 7.2 Extent tree (2)

`(start, EXTENT, length)`, 56 bytes: one item for each allocated piece of data, and for each node of the trees marked "yes" above.

| Off | Size | Field |
|---|---|---|
| 0 | 8 | reference count, ≥ 1 |
| 8 | 8 | generation |
| 16 | 4 | flags: bit 0 data, bit 1 node, bit 2 LZ4. (A later compression gets a bit of its own, so that each can be counted without reading the files) |
| 20 | 4 | node: the CRC of the node; data: 0 |
| 24 | 1 | owner kind: 1 node, 2 data, 3 data of an encrypted subvolume |
| 25 | 1 | node: level |
| 26 | 1 | 1 = the field at 20 is CRC32C (0 for data) |
| 27 | 5 | reserved |
| 32 | 8 | tree id or subvolume |
| 40 | 8 | kind 2: inode; else 0 |
| 48 | 8 | kind 2: file offset; else 0. An encrypted subvolume shows neither its inodes nor its offsets |

- The CRC lets scrub and rebuild prove nodes of a *locked* encrypted subvolume, whose parents cannot be read.
- The owner of data is its first creator, for reports; counts are proved by walking the trees.
- **An extent lies inside one group.** Neighbouring groups touch each other, but no extent item, mapping, run or bitmap goes over the border, and nothing is allocated in a last piece without a group (`SPACE.md` 2).
- Length at most 4096 blocks (16 MiB). So one step of freeing changes at most 17 items of the checksum tree.
- **Every mapping (a file extent item, or a run of an attribute value) lies in exactly one extent item,** and the reference count is the number of mappings in all leaves, *each leaf counted once*, however many subvolumes share it. (A snapshot raises only the counts of what hangs on the node that it copies.) The count of a node is the number of pointers to it. A mapping can cover only a part of the item.
- **A mapping and its item must fit together:** a file of a plain subvolume maps only items with owner kind 2, one of an encrypted subvolume only items of kind 3 with its key owner; and the generation of the item is never larger than that of the mapping (of an attribute: of its value). Where they do not fit, nothing is freed and no count is changed by that mapping: the call fails with `Corrupted`, and unfinished work passes the file over. So a damaged mapping never frees a node or data that belongs to something else.
- If a part of a mapping goes away and the count is 1, those blocks are freed and the item is cut. All parts that stay keep their generation, owner and flags as they were, also the file offset (it says where the *first* creator had the beginning). If the count is higher, the whole extent stays until its last mapping goes. A compressed extent is never cut.
- **Preallocated blocks are never shared by cloning:** a clone of a preallocated range gets no reference to it (the copy has a hole or zeros there). So only a snapshot can share them. Writing into the middle of a preallocated mapping makes up to three mappings of one item, and the count goes up with them; that is no sharing.
- In RAID-Z data groups an allocation is whole rows. Only whole rows at the ends that no mapping covers are cut from the item; a row that is partly free stays in it, and its bits stay 1 (`SPACE.md` 6).
- There is no way from a block to *all* files that use it: the owner is only the first creator. Finding them requires a walk through the subvolumes. This is intentional: a list of all users would cost a write for each of them.
- This item never gets longer: the number of items in a node is part of the limits in `SPACE.md` 5.

### 7.3 Group tree (3)

`(start, GROUP, length)`: 64 bytes. See `SPACE.md` 2, also for the exact length of the last one.

| Off | Size | Field |
|---|---|---|
| 0 | 8 | `used`: blocks whose bit is set, without those outside the data region or behind the end of the group |
| 8 | 8 | `bitmap_start` |
| 16 | 1 | kind: 1 mixed, 2 metadata, 3 data, 4 system |
| 17 | 1 | `valid`: bit i = which copy of bitmap block i counts (0 = A, 1 = B). As long as `written` is 0 none does, and the first write may go to either |
| 18 | 1 | `written`: bit i = bitmap block i exists on the disk; 0 = never written, it stands for what `SPACE.md` 2 says |
| 19 | 5 | reserved |
| 24 | 32 | CRC of the valid copy of bitmap block 0 … 7 |
| 56 | 8 | reserved |

### 7.4 Checksum tree (4)

`(first block of a window, CSUM, 0)`. A **window** is 256 blocks that begin at a multiple of 256. There is at most one item for each window:

`mask 32 bytes | CRC of each block whose bit is set, 4 bytes each, in the order of the blocks`

Bit `b` of the mask (bit 0 of byte 0 first) belongs to block `b` of the window. Every *written* data block has a CRC, also in encrypted
subvolumes (of the ciphertext). Preallocated blocks that were never written have none, and the padding of a RAID-Z row (`POOLS.md` 3) has neither CRC nor tag. An item without any bit is removed. The length is exactly 32 + 4 for each bit that is set; the key is a multiple of 256, its offset 0.

**Which blocks have one, exactly:** every block that a mapping covers as *written* has one. A block that is mapped as preallocated only has none. A block inside a data extent item that no mapping covers any more (7.2: the count was above 1 when its mapping went) *may* have one; it goes with the block. No other block has one. So a checksum always lies inside a data extent item. For tags the same holds.

An item whose length does not fit its mask holds nothing: its blocks cannot be read. But it stops neither a write to its window nor the freeing of blocks there. Both replace it by an item with the new checksums only, or remove it. The other blocks of the window then have no checksum, which is the same error for a reader as before. (The same for an item of a tag tree that cannot be decoded, when its blocks are freed.)

So the number of items depends only on which blocks are written, not on the order and size of the writes, and removing never needs a new item.

The tag tree of an encrypted subvolume has the same form: `(first block of a window, CRYPT_TAG, 0)`, windows of 64 blocks, a mask of 8 bytes and 16 bytes for each block, with the same rules for key and length.

### 7.5 Unfinished work

Work that goes on after a power cut. There is no tree for it: each subvolume has its own marks. The items are in the tree, so a snapshot has them without any work; `pending_ino` and flag 4 are in the subvolume item, and a snapshot copies both. (So it does with everything in this item that a version does not know: `COMPATIBILITY.md` 4, rule 4.)

- **Files:** item `(0, PENDING, inode)` in the subvolume tree, empty: this inode has extents to free: all of them if it has no link, otherwise those behind its end. Or the same inode number in the field `pending_ino`,
  which needs no new item (`SPACE.md` 5). For encrypted subvolumes both are in the encrypted tree. Flag 4 of the subvolume item says that there may be such marks; it is set with the first and taken away when none is found.
  This work is done in read-only snapshots too: it changes nothing that anybody can see there. It waits while `send` reads the snapshot. **It is never done in a subvolume with flag 2:** while it is received, a mark there means "not complete yet", and only the receiver touches it (`STREAM.md` 7).
- **An inode without links that is the root folder, or a folder with entries,** is damage (but not in a subvolume with flag 2). The work passes it over; so does every work on something damaged, which keeps its mark and its space.
- **What a deleted file still has** is taken away in small steps (`SPACE.md` 5): extents in pieces, runs of attribute values one by one, empty items of a chain (`NAMESPACE.md` 3) one by one, items of unknown types (`COMPATIBILITY.md` 5) one by one, the inode item last.
- **An item SALVAGE of a subvolume being deleted** goes first (`REPAIR.md` 4).
- **Subvolumes being deleted** (flag 1 and `DELE`, 7.1): `cursor` in the subvolume item, 24 bytes: `objectid u64 | offset u64 | type u8 | level u8 | index u16 | reserved 4`. The tree is given back in the order: children before their node, from left to right.
  The cursor names the next thing. `level` 0: the first item whose key is this one *or a later one*; in an item with runs of attribute values, the run number `index`, counted over the whole item. (So the key need not exist: the limit between two nodes is enough, and all 0 means: from the beginning. That limit is the key of the next child *in the parent*, never the high key of the node that has gone, which can be smaller.)
  `level` ≥ 1: the node at `level` − 1 on the path to this key, *when everything that it holds has been given back* and only the node itself is left.
  A node that was not entered, because it is shared, is never named in the second way. If its other owner goes away before the work continues, its count is 1, and it must be entered like any other node: otherwise everything below it would be lost.
  **Everything before the cursor may be used for something else already:** every reader of such a tree (freeing, `check`, `repair`, rebuild) begins at the cursor. A node whose reference count is above 1 is not entered; its count goes down by one.
  **A damaged node** below such a subvolume, that is one which could be *read* from every copy and is wrong in all, is passed over, and so is an item that cannot be decoded: the cursor goes on behind it. Its extent item and what only it names stay, as a leak that `repair` frees. (If its count is above 1 it goes down by one like that of any shared node; for this it need not be read.) **The same if it is the extent item that is wrong.** Is that of a node missing, not to be decoded, not one of a node (kind 1, length 1), or are its generation, level and CRC not those of the pointer: then one of the two is wrong, possibly the address in the pointer, and it is unknown whether the item belongs to this node or whether the node is shared, so it is neither entered nor changed, and the cursor goes on behind it (behind the root: the root pointer becomes 0). Is that of a mapping or a run missing, not to be decoded, does it not cover the mapping, or does it not fit (7.2): it is not changed, and the cursor goes on behind this mapping or run. So the cursor always goes on, nothing is given back twice, and what may belong to something else is left unchanged.
  Only if a copy cannot be read, or a member that has one is missing, the work waits. So damage in a subvolume never makes it impossible to delete it.
  The tree of an encrypted subvolume is not walked, because it may be locked: nothing of it is shared, and every extent item whose owner is this subvolume is removed, in the order of addresses. Its tags are not touched: their tree goes in the same way. Its root pointer becomes 0 in the same commit that sets flag 1 and `DELE`. `objectid` is the first address that was not looked at yet, `offset` the first item that had to stay, or 0 (`ENCRYPTION.md` 10).
  When a plain tree is gone, its root pointer becomes 0. Then the other items of the subvolume in the root tree are removed one after the other, the subvolume item last.
- **Receives that were cut off** (flag 2 and `RECV`): flag 1 and `DELE` take their place in one commit, and the subvolume is deleted. (Flag 2 or `RECV` on one that counts as encrypted, `ENCRYPTION.md` 12, is damage: receiving into it is impossible. Nothing is deleted because of it: `REPAIR.md` 2.)

### 7.6 Device tree (6)

Pool only; `POOLS.md` 3.

### 7.7 Subvolume trees (≥ 256)

| Key | Value |
|---|---|
| `(inode, INODE, 0)` | Inode item |
| `(inode, INODE_REF, parent inode)` | List of `index u64 \| name_len u8 \| name` |
| `(inode, INODE_EXTREF, hash)` | List of `parent u64 \| index u64 \| name_len u8 \| name`, if the item above is full |
| `(dir, DIR_HASH, hash of the name)` | `flags u8 \| list of (inode u64 \| type u8 \| index u64 \| name_len u8 \| name)` |
| `(dir, DIR_INDEX, index)` | `inode u64 \| type u8 \| name_len u8 \| name` |
| `(inode, XATTR, hash)` | `flags u8 \| list of (name_len u8 \| name \| kind u8 \| value_len u32 \| stored_len u16 \| stored bytes)` |
| `(inode, EXTENT_DATA, file offset)` | File extent item |
| `(0, PENDING, inode)` | Unfinished work (7.5); 0 bytes in this version, may get longer (`COMPATIBILITY.md` 4) |
| `(0, CRYPT_META, 0)` | Encrypted only: `version u8 (1) \| reserved 3 \| flags u32 \| next_ino 8 \| tag tree pointer 40 \| pending_ino 8` (`ENCRYPTION.md` 8) |

Hash = the low 63 bits of SipHash-2-4 with the `dir_hash_key` of the subvolume; `"x:"` before the names of attributes. `flags` bit 0: goes on in the item at hash + 1. (An ordinary addition in 64 bits: behind 2^63 − 1 comes 2^63, never 0. So an offset is at most 2^63 + 65,534.)
Attribute: `stored_len` is the number of bytes that follow in the item, whatever `kind` is, so an entry of an unknown kind can be passed over and kept. `kind`: 0 they are the value; 1 the value is in extents, and they are `generation u64 | number of runs u8 | (first block u64, blocks u64) for each run`, at most 32 runs.
The rules for names, collisions, attributes, symbolic links and preallocation are those of the engine as tested today
and are described in `NAMESPACE.md`. Items with objectid 0 do not belong to a file: inode 0 does not exist.

**Inode item**, 160 bytes:

| Off | Size | Field |
|---|---|---|
| 0 | 8 | generation when created |
| 8 | 8 | `change_seq`: goes up with every change of data, attributes or names (NFS change counter) |
| 16 | 8 | size |
| 24 | 8 | mapped blocks |
| 32 | 4 | mode |
| 36 | 4 | uid |
| 40 | 4 | gid |
| 44 | 4 | links |
| 48 | 8 | device number: `(minor & 0xff) \| major << 8 \| (minor & 0xfff00) << 12` with major < 2^12, minor < 2^20 (the 32-bit form of Linux); the upper 32 bits are 0 |
| 56 | 8 | flags |
| 64 | 12 | atime: seconds i64, nanoseconds u32 |
| 76 | 12 | mtime |
| 88 | 12 | ctime |
| 100 | 12 | creation time |
| 112 | 8 | generation of the last change |
| 120 | 8 | number of extended attributes |
| 128 | 8 | directories: next index, ≥ 2 |
| 136 | 4 | project number, for quotas; 0 until that feature exists |
| 140 | 20 | reserved |

**File extent item**, fixed part 48 bytes; inline data begins at `fixed_len`:

| Off | Size | Field |
|---|---|---|
| 0 | 1 | kind: 0 written, 1 inline, 2 preallocated, 3 lost: reading it is an I/O error; no disk blocks, any length (`REPAIR.md` 5) |
| 1 | 1 | compression: 0 none, 1 LZ4 (2 is kept for zstd) |
| 2 | 2 | `fixed_len` = 48 |
| 4 | 4 | reserved |
| 8 | 8 | first disk block |
| 16 | 8 | disk blocks |
| 24 | 8 | offset inside the extent, bytes |
| 32 | 8 | length in the file, bytes |
| 40 | 8 | generation in which the blocks were written |

If the kind is not inline, bytes behind `fixed_len` are left alone and mean nothing. Small files may be inline on every volume: at most `1967 − fixed_len` bytes, now 1919.

## 8. Commit

1. Finish the subvolume trees: from here on no node of them is added. (A call that wrote or can free data of an encrypted subvolume has copied the path to `CRYPT_META` already.)
2. Apply all changes of reference counts to the extent tree. For data that is freed (its count is now 0, or it is cut from an item with the count 1, also if its RAID-Z row stays in the item): remove the checksums and, unless the subvolume is being deleted, the tags. The new and old nodes of the tag trees go into the extent tree as well; this changes no data, so it ends here.
3. Close the tag trees from the leaves up: compute CRC and tag, put them into the parent. Put the pointer to each into its `CRYPT_META` item: same length, node already new.
4. Close the subvolume trees in the same way.
5. Put the CRC of each new node into its extent item. The leaf with that item is already a new one of this commit, and the length does not change.
6. Close checksum and device tree. Put the pointers of subvolumes and checksum tree into the root tree (device tree: slot). Close root and extent tree. All old nodes of these trees become free.
7. For each group with a changed bitmap or a changed `used`, copy the path from the root of the group tree to its item. This allocates and frees blocks, which may change more bitmaps; repeat until nothing is added. It ends, because the group tree has a fixed number of nodes (`SPACE.md` 3).
8. Write each changed bitmap block to the copy that does *not* count; put CRC, `valid` and `used` into its group item. (One that is *lost* is not written; `used` changes all the same: `SPACE.md` 2.) Close the group tree. No block is allocated here.
9. Write all nodes. **Flush.** Write the slot to both rings. **Flush.** Now the commit is done. (Pools: `POOLS.md` 4.)
   **It is done only if both rings have a slot.** If one of the two places cannot be written, the commit is not reported yet: the engine writes one more slot, with the next generation and the same trees (like every commit that changes only slots), until one is in both rings. The bad place is reported to the user, and work goes on. If 8 in a row fail, or a slot gets into neither ring, or a flush fails, it is unknown whether the commit is on the device: the volume takes no more changes until it is mounted again.
   **The flush after the slot** is the only word that most systems give about a bad place, because a write goes into a cache first. If it fails, each of the two copies is written once more, with a flush of its own; nothing else is waiting to be written then. If exactly one of them fails, that place is bad, and the slot is in the other ring: go on as above. In every other case it is as after any flush that fails.
   *Reason:* the rules of 3.3 rely on it. If a finished commit were in one ring only, and that place became unreadable, the other ring would show an older slot there and nothing wrong; the older commit would be mounted and its successor would write over the lost one, without a message.

Nothing that the last commit can reach is written over: nodes and data go to free blocks, bitmaps to the other copy, the slot to a place whose
commit is 16 generations old. **One exception,** as before: preallocated blocks get their data in place if the generation of their extent item is greater than `last_snapshot` (7.1) and they are not in a RAID-Z group or one that lacks a member. (The reference count does not matter: 7.2.) The last
commit says "reads as zeros" for them.

**Reuse.** Blocks that commit `g` made free are used again only when `g + 3` is done, so the newest 4 commits stay complete. If space is short, they are
used as soon as `g` itself is done. After a mount the engine finds these blocks from the older slots, by comparing their trees with the newest.
Bitmaps have two copies only, so an older commit than the one before the newest may lack its bitmaps. It can be read completely, but not written; `nxfs repair` computes them again.

## 9. Reading without writing (boot loader)

A reader needs: label, ring A, root tree, one subvolume tree, and the checksum tree for file data. It never needs the extent or group tree or a bitmap, and nothing has to be replayed.

**1. The slot.** With one buffer of 4096 bytes:

- Read block 16 and check the label in the order of section 2: magic and CRC; then `format_epoch`, checksum kind, block, node and ring size, which stop the reader if they are not known; then the rest. Only if it is bad, block 48. A reader need not look for the third label.
- It need not compare `total_blocks` with the size of the device either: often it cannot know that size. A block that is not there is a read error then. (The engine does compare when it mounts.)
- Read the slots of ring A (17 – 32) one after the other into the buffer. A slot counts if its magic and CRC are right, its `volume_uuid` is that of the label, and its `generation` is 1 … 2^48 − 1 and `generation mod 16` its place. Remember only the highest generation.
- Read the place *after* the best one in ring B too, at the end that `total_blocks` of the best slot names. If there is a newer commit of this volume, it is now the best, and the reader does this again. (The place in ring A may have gone bad, or a power cut came when only ring B had the slot; then ring A shows the good slot of 16 commits ago there, and nothing wrong. A reader that leaves this step out gets an older commit; it is complete, but on a volume that was full, some of its blocks may have been used again, and then checksums stop the reader.)
- Read the best slot again and check it again. Then its `incompat` bits: an unknown bit 0 – 127 stops the reader, an unknown bit 128 – 255 does not (it is *local*, `COMPATIBILITY.md` 3). Then the ranges of the fields that are used. The records need not be looked at (3.2).
- If ring A has no good slot, the reader may use ring B at `format_blocks − 16`, if the slots there name `total_blocks` = `format_blocks`.

Label and ring A in one read of 68 KiB is a shortcut with the same result, for readers that have the memory.

**2. The subvolume.** Root tree → subvolume item → subvolume tree. Each step reads one node for each level, at most 16. A node is checked as in section 5; its CRC is the one in the pointer. `DEFAULT_SUBVOL` never names an encrypted subvolume. If `state` is not 0, it is being deleted or received and cannot be read (7.1); flags 1 and 2 need not be looked at. If one of the flags 16 – 31 is set, or later one of the flags 32 – 63 of an inode on the path or of the file, the reader stops with "needs a later version". For any that `DEFAULT_SUBVOL` does not name, flag 3 in its item (and kind 2 of its root pointer) says at once that it is encrypted; a reader without keys stops there, before it reads any of its nodes.

**3. The path.** For a path with `k` parts and a subvolume tree of height `h`: at most `h · 2k` nodes, plus one for each name collision. A reader without SipHash can read the `DIR_INDEX` items of the folder instead and compare the names: this gives the same result, but takes longer in large folders.

**4. The data.** One path in the checksum tree (height `c`) for each 256 blocks.

The number of blocks before the first byte of a file is therefore at most `19 + 3H + 2k·h + h + c + 1` without the exceptions in step 1, with `H` the height of the root tree (default subvolume, subvolume item, checksum tree). On a boot volume with 100,000 files `H` = 1 and `h` = 3 or 4.

**If a node of the newest slot is bad,** a reader may take the next older good slot whose `incompat` bits it knows, as in section 3.3, step 5; it writes nothing, so it does no harm. It should say that what it reads is older. It then **begins again at step 2** with this slot: nothing that was read through one slot, neither a pointer nor a node, is used with another. Blocks that the older commit needs may have been used again since. For nodes the CRC in the pointer shows that; for file data only the checksum does.

**What a reader must be able to compute:**

| | For | Can it be left out? |
|---|---|---|
| CRC32C (section 0) | label, slots, nodes | no |
| the same | file data (7.4) | only if something else proves the *whole* file before it is used, such as a signature. Otherwise no: see the paragraph above |
| SipHash-2-4 | names (7.7) | yes, with `DIR_INDEX` |
| one LZ4 block of at most 64 KiB | files compressed with LZ4 | yes; such a file is then an error |
| AES-256-GCM-SIV and the key functions of `ENCRYPTION.md` | encrypted subvolumes | yes |

Commit id, `trees_id`, `session_id` and the use counts are not needed for reading a single device.
Single volumes have no pool records and need no address translation. Pools are read by the rules of `POOLS.md` or not at all: the feature `pool` is not local.

A file extent of a kind or compression that the reader does not know, and one of kind 3 (lost), is an error for the reader of this file, never zeros.
An unknown *local* feature shows only there: in the file or subvolume that uses it.

**Files that a small reader must always be able to read** belong in a subvolume with **flag 5, basic**. Every version that writes obeys it:

- Nothing is written into this subvolume that needs an `incompat` feature. In this version: file data is written, inline or preallocated, never compressed. The inode flag "compress" can be set there but has no effect.
- As long as there is such a subvolume, a call that would turn on an `incompat` feature that is not *local* fails with an error of its own, `BasicSubvolume`, that names the subvolume. So no update can make a machine unable to start unless the flag has been removed first. On a volume that has such a feature already, for example a pool, a subvolume with this flag cannot be made: the same error.
- The flag is given when the subvolume is made (for 256: when the volume is formatted), and only then. So nothing from before can be in it. A snapshot has the flag of its origin. It can be taken away at any time, never given back.
- Extents of a subvolume without the flag are not cloned into it: the call fails as between two volumes, and the caller copies.
- It is never encrypted: flags 3 and 5 together are damage.
- It says nothing about damage: a repair may have to put a lost range (kind 3) into a file.

The kernel, and all that is read before the kernel runs, belong there. The rest of a system can be in another subvolume with all features.

## 10. Limits

| | |
|---|---|
| Volume | 2^48 blocks (1 EiB) |
| File | 2^63 − 1 bytes |
| Name of a file | 1 – 255 bytes, no `/`, no NUL, not `.` or `..` |
| Name of an attribute | 1 – 255 bytes, no NUL |
| Attribute value | 1 MiB |
| Symbolic link | 4095 bytes |
| Links to a file | 2^32 − 1 |
| Number of a subvolume | 256 … 2^47 − 1; `next_subvol_id` is 257 … 2^47, and at 2^47 no more can be made |
| Number of an inode | 256 … 2^64 − 3; `next_ino` is 257 … 2^64 − 2 |
| Index in a folder | 2 … 2^64 − 2; `next index` is 2 … 2^64 − 1. At the end of these ranges the call fails with `NoSpace` |
| Height of a tree | 16 |
| Number of a pool member | 0 … 65,534 (`POOLS.md` 2) |
| Pool members | 16. More would not fit into the slot, and need another record with a feature of its own |
| Chunks of a pool | what a device tree in 8 system chunks can hold, at worst about 480,000 with `group_blocks` = 2^15 (60 TiB) and 3,900,000 with 2^18 (3.7 PiB). So the tool formats pools with 2^18 if each member has room for 8 such groups |
| Size of a member | fixed when it is added; a larger one takes its place with `replace` |
| Growing a single device | 32 times |
| Commits | 2^48 − 1 (at 1000 per second: 8900 years) |

## 11. Registry

All numbers are in `src/format/registry.rs`, with a locked copy that a test compares; the values of `state` (7.1) too. A number is never used for something else, also if its feature is given up.

**Item types.** The range gives the rule for a version that does not know the type (`COMPATIBILITY.md` 5):
1 – 127 needs a feature that is `incompat`; 128 – 191 `ro_compat`; 192 – 254 `compat`; 0 and 255 never used.

| No. | Type | No. | Type |
|---|---|---|---|
| 1 | INODE | 20 | ROOT |
| 2 | INODE_REF | 21 | SUBVOL |
| 3 | DIR_HASH | 22 | DEFAULT_SUBVOL |
| 4 | DIR_INDEX | 23 | RECEIVED |
| 5 | EXTENT_DATA | 24 | CRYPT_ROOT |
| 6 | XATTR | 25 | SALVAGE |
| 7 | INODE_EXTREF | 30 | EXTENT |
| 8 | CRYPT_META | 31 | GROUP |
| 10 | PENDING | 50 | CSUM |
| |  | 51 | CRYPT_TAG |
| |  | 61 | CHUNK |
| |  | 62 | GONE |
| |  | 63 | MIGRATE |

**Features of the first version.** What every volume has is not a feature.

| Class | Bit | Name | Local (bit ≥ 128) | Set when | `count` in record 1 |
|---|---|---|---|---|---|
| incompat | 128 | `lz4` | yes | first compressed file | extent items with flag bit 2 |
| incompat | 0 | `pool` | no | format of a pool | 2^64 − 1 (not counted) |
| incompat | 1 | `raidz` | no | first RAID-Z chunk | CHUNK items with profile 4 or 5 |
| incompat | 129 | `encryption` | yes | first encrypted subvolume | SUBVOL items with flag 3, also with flag 1. `--drop-unused` looks for more than these: `COMPATIBILITY.md` 3 |

## 12. Design rationale

| Property | Purpose |
|---|---|
| Fixed label at 64 KiB; all variable state in the commit slot | the label is never rewritten during normal operation and cannot be left half-updated |
| 16 commit slots with commit IDs | the relationship between the states of pool members can be determined reliably |
| CRC in the tree pointer | an outdated copy is never mistaken for the current one |
| Paired bitmaps instead of a free-space tree | space accounting does not depend on itself |
| No extent items for nodes of volume trees | as above |
| Marks for unfinished work inside the subvolume | no copying for each snapshot, and no separate list beside an encrypted tree |
| Checksums in windows of 256 blocks | a single extent never requires thousands of items |
| Extents of at most 16 MiB | every step has a small upper limit |
| A single pool layout | no fixed logical size and no special cases |
| Reserved bytes are ignored and preserved | a newer volume is never reported as corrupt |
