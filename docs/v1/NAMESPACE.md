# Files, folders, attributes

Status: implemented by the engine in this repository. Companion to `FORMAT.md` 7.7, which defines the layouts. This document defines the rules.

## 1. Inodes

- Numbers come from `next_ino` of the subvolume and are never used again in it. 256 is the root folder; 1 – 255 are reserved; 0 is used for items that belong to no file. `next_ino` is 257 … 2^64 − 2 (FORMAT 10; if not: `REPAIR.md` 3, step 4), and larger than every number in use.
- **`mode`:** bits 0 – 11 are the rights with set-uid, set-gid and sticky (octal 7777), bits 12 – 15 the type, bits 16 – 31 are 0. The type, also as the byte `type` in both directory items: 1 FIFO, 2 character device, 4 folder, 6 block device, 8 regular file, 10 symbolic link, 12 socket. Any other type is damage.
- **Fields that do not belong to a type are 0:** `size` for all but files and symbolic links, `device number` for all but the two kinds of devices, `next index` for all but folders.
- `generation when created` is between 1 and that of the commit. `change_seq` is never 2^64 − 1; it stops at the number before.
- What is made in a folder with the set-gid bit gets the group of the folder; a new folder there gets the bit as well.
- **Identity** of a file for the outside: `public_uuid`, `subvol_uuid`, number, generation when created. A handle with another generation is `Stale`.
- `generation of the last change`: the commit that wrote this inode item last, for whatever reason, also a new atime. Between `generation when created` and that of the commit. Nothing in this version depends on it.
- **Times:** seconds are signed; nanoseconds are 0 … 999,999,999 and always count forwards (−0.25 s is −1 and 750,000,000). ctime changes with every change of the inode, mtime and ctime with the data, atime only if the caller says so. The caller gives the time.
- `mapped blocks` counts 4096-byte blocks of the file that are mapped, before compression (the sum of `length in the file` over the items, divided by 4096), with preallocated ones and the block of a long symbolic link, without lost ranges, inline data and the values of attributes.
- **Flags:** bit 4: compress new data with LZ4 (without effect in a subvolume with flag 5, FORMAT 9, and on anything but a regular file; a folder does not hand it on). Bit 0: a file or folder that cannot be changed; bit 1: one that can only grow (data at the end, new names). Whoever offers the files to users refuses what these two forbid (`EPERM`). They do not change what is on the volume and need no feature: an older version keeps them and does not obey them. Unfinished work, repair, streams and snapshots are not held up by them. All others up to bit 31 have no effect in this version and stay as they are. Assigning a meaning to one requires a feature if an old version must obey it. **Bits 32 – 63: whoever does not know one cannot understand what is in the inode** (names in a folder, contents, target, attributes). Every call that needs it fails with `Unsupported`. The inode's own names, its number, type, size, owner, rights and times are what they always are, so it can be listed, and looked at. Version 1.0 has none of them; each needs an `incompat` feature (`COMPATIBILITY.md` 5).

**References.** Each name of an inode stands in the inode's own items too: `(inode, INODE_REF, folder)`, and, if that item is full, `(inode, INODE_EXTREF, hash of folder and name)`: the low 63 bits of SipHash-2-4 with `dir_hash_key` over the folder's number (8 bytes) and the name. That item has no flag byte and no chain: names with the same hash share it, and if it is full, the link fails with "too many links". An empty reference item is damage. Names in `INODE_EXTREF` stay there when `INODE_REF` has room again or is gone. So `check` and `repair` can compare both directions. The root folder has none.

`links` = number of names; for a folder 2 plus the number of folders in it; 0 for an inode that is deleted and still open or not freed yet. A folder has exactly one name.

## 2. Data

- No item: a hole, reads as zeros. An empty file has no item.
- **Inline:** the whole content of a file of at most `1967 − fixed_len` (now 1919) bytes, or the target of a symbolic link, in the item. It is then the only item, at offset 0, and `mapped blocks` is 0. If the file becomes larger or is preallocated, the content first moves to a block. A file that shrinks keeps its block.
- **Preallocated:** reads as zeros, has no checksum. May lie behind the end of the file.
  **A written mapping never becomes a preallocated one.** `ZERO_RANGE` on whole blocks punches what is written there and preallocates *new* blocks; what is preallocated already stays. At the two ends it writes zeros into a part of a block, like a write, if the block is written; in a hole that block is preallocated as a whole. "Whole" is meant as in `REPAIR.md` 5: up to the end of the file. The content of an inline file first moves to a block, unless all of it is replaced. (Turning the same blocks back would leave their checksums and tags. A later write in place, stopped by a power cut, would then look like damage; and a clone could use the same blocks.)
- **Compressed:** at most 16 blocks (64 KiB) of the file in one extent, stored only if it saves at least one block: `length u32 | compressed length u32 | one LZ4 block`, zeros up to a full block. The compressed length is that of the LZ4 block, without these 8 bytes. The block keeps the rules of the LZ4 block format for the end, or other decoders refuse it: the last match starts at least 12 bytes before the end of the data, and the last 5 bytes are literals. The checksums are those of the stored blocks. If a part is overwritten, the item is made shorter (`offset inside the extent`, `length in the file`); the stored data stays as it is until its last mapping goes.
- **Lost:** a part whose data a repair could not find. Reading it is an I/O error, never zeros. `REPAIR.md` 5.
- Items of a file never overlap. None but preallocated ones lie behind the end or reach over it (the end rounded up to a block), except in a file with a mark for unfinished work (FORMAT 7.5).
- When a file gets shorter and the new end is inside a block, the rest of that block becomes zeros, and a write fills the rest of the last block with zeros too: bytes of a written block behind the end of the file are always 0 (but for a lost block, which stays lost: `REPAIR.md` 5). Before a file gets longer or is preallocated behind its end, the unfinished work behind the old end is done.

**The fields of a file extent item.** Everything else is damage:

| | inline | written | written, LZ4 | preallocated | lost |
|---|---|---|---|---|---|
| offset in the file (key) | 0 | multiple of 4096 | multiple of 4096 | multiple of 4096 | multiple of 4096 |
| first disk block, disk blocks | 0, 0 | 1 – 4096 blocks | 1 – 15 blocks, fewer than the length *after decompression* needs (not the length in the file: only a part may be mapped) | 1 – 4096 blocks | 0, 0 |
| offset inside the extent | 0 | 0 | multiple of 4096 | 0 | 0 |
| length in the file | size of the file, 1 – `1967 − fixed_len`; all bytes behind `fixed_len` | disk blocks · 4096 | multiple of 4096, > 0; with the offset at most the length after decompression | disk blocks · 4096 | multiple of 4096, > 0 |
| generation | 1 – that of the commit | the same | the same | the same | the same |
| compression | 0 | 0 | 1 | 0 | 0 |

The length after decompression, in the first 4 bytes of the extent, is a multiple of 4096, from 8192 to 65,536, and the LZ4 block gives exactly that many bytes. The `compressed length` is at least 1, and `disk blocks` is exactly ⌈(8 + compressed length) / 4096⌉. (The item in the extent tree can be longer: in RAID-Z it has whole rows, `POOLS.md` 3.)

## 3. Folders

- A name has 1 – 255 bytes, any except `/` and NUL. Not `.` or `..`; these are never stored. Bytes are compared as they are. The hash is the low 63 bits of SipHash-2-4 with `dir_hash_key` over the name.
- **Two items for each name:** `DIR_HASH` to find it, `DIR_INDEX` to list it. The index comes from `next index` of the folder, begins at 2 and is never used again (`next index` is larger than every index in the folder), so a listing goes on correctly while the folder changes. 2^64 − 1 is not used.
- **Collisions** share the item. If the next name does not go in, the flag bit 0 of the item is set, and more names go to the item at hash + 1, which can have names of its own as well. When an item takes no more names is the choice of the version that writes, up to 1967 bytes.
  **A search** goes on as long as the flag is set, over at most 65,536 items. It ends at the first item without the flag *or at a place without an item*. So the flag may stay although nothing follows any more. **An empty item with the flag stays;** it may be removed only if there is no item at hash + 1, because otherwise a search would end in the gap and not find a name behind it. An empty item without the flag is removed.
  So a folder without names, and a file without attributes, can still have empty items with the flag. **A folder is empty if no item of it, DIR_INDEX or DIR_HASH, has an entry.** The empty items go with the inode: by the work after the deletion (FORMAT 7.5), one in a step, if there are more than the call can take away.
  Removing a name therefore changes one item of the chain, never the ones before it.
- One name occurs once in a folder. Folders form a tree: no circle, everything reached from the root. How deep they are nested has no limit: code that walks up to the root must itself detect a circle in damaged data (for example by comparing with a folder that is taken anew after 1, 2, 4, 8… steps).
- Creating, removing and renaming change all items of a name in one transaction.

## 4. Attributes

- `(inode, XATTR, hash)`, the low 63 bits of SipHash-2-4 over `x:` and the name, with chains as in folders. In each entry `kind`: 0 the value (at most 1024 bytes) is in the item, and `stored_len` is `value_len`; 1 the value is in extents: `generation u64 | number of runs u8 | (first block u64, blocks u64) for each run`, 1 to 32 runs.
- `kind` 0 has 0 – 1024 bytes. `kind` 1 has 1025 bytes to 1 MiB; no run is empty, and together they have exactly the blocks that the value needs (in an inode without links, and in the new tree of an item SALVAGE, they may have fewer: `SPACE.md` 5, `REPAIR.md` 4); the generation is that in which all of it was written.
- The extent items of such a value have the inode as owner and 2^63 as file offset (in an encrypted subvolume 0 and 0, as always).
- A value that needs more than 32 runs, because the free space is in small pieces, fails with `NoSpace`.
- An entry of an unknown `kind`: reading it is `Unsupported`, listing the names works. It stays as it is when others in the item change. It cannot be replaced or removed, and its file is not freed: such a kind can have blocks (so it needs an `incompat` or `ro_compat` feature, and this is met only read-only).
- A value has at most 1 MiB. The rest of its last block is zero. Its blocks belong to this one entry and are never shared inside a subvolume; a snapshot shares them.
- Changing a value writes a new one.
- The engine stores any name of 1 – 255 bytes without NUL. The frontend decides who may set which. `nex.` is kept for NexOS.
- **Set-uid, set-gid and `security.capability` when data changes.** The frontend decides whether they have to go. On Linux they go with every write, change of size, `fallocate` of any kind and clone into the file by a user, by the rules of the kernel for the mode bits. The engine does it in the commit of the *first* step of that change: at no moment does the file have new data and old privileges.
- `number of extended attributes` in the inode is exact.

## 5. Symbolic links and special files

- Target: 1 – 4095 bytes without NUL. Inline if it fits (section 2), else in one written block at offset 0, not compressed, zeros behind it; the length in the file is then 4096. A reader accepts both forms for any length: how much fits depends on the `fixed_len` of the version that wrote it. `size` is the length of the target.
- Devices have their number in the inode, in the form of FORMAT 7.7. A number that does not fit is refused. They, FIFOs and sockets have no data.

## 6. Tests

1. Every sequence of up to four calls of write, `fallocate`, `ZERO_RANGE`, punch, clone, truncate and `fsync` on a file of three blocks, on whole blocks and on parts of them, with a power cut at each write: after it, each block has the content that it had at the last `fsync` or after a call since then, never anything else, and no checksum fails.
2. Names and attributes with equal hashes (the hash cut to 3 bits in a test build), also with the hash 2^63 − 1: added, renamed and removed in every order for up to five names. After each step every name that is there is found, no other one is, and `rmdir` works exactly if the folder has no names.
3. A folder and an attribute list with 65,536 items in one chain, then removed: no step takes more than `SPACE.md` 4 allows.
4. Files without a name that are open, in a plain subvolume and in one that is being received, with a mount in between: in the first they go, in the second they stay until the receiver gives them a name.
