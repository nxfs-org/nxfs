# Send and receive: the stream

Status: implemented by the engine in this repository. Companion to `FORMAT.md`.

`nxfs send` writes a read-only snapshot as a stream of bytes, complete or as the difference from an earlier snapshot. `nxfs receive` makes a new read-only subvolume from it. Streams are kept as backups, so for their format the same
promise holds as for volumes: **every later version can receive a stream that any version since `1.0.0-alpha` has written.** An older version that meets a newer stream receives it, or refuses *before it changes anything* and names what it lacks.

## 1. Idea

**Inode numbers are kept.** A complete stream makes each inode with the number that it has at the sender. A difference starts from a snapshot of the received parent, where the numbers are therefore the same. So each record names its object by number, and renaming, exchanging and moving folders are nothing but names that go and names that come. Paths never occur.

## 2. Records

The stream is a sequence of records. All integers are little-endian.

| Off | Size | Field |
|---|---|---|
| 0 | 2 | type |
| 2 | 2 | flags: bit 0 *optional*, bit 1 LZ4 (`WRITE` only), bit 2 final (`INODE` only) |
| 4 | 4 | `len`: length of the payload |
| 8 | 2 | `fixed_len`: length of the fixed part, with which the payload begins |
| 10 | 6 | reserved |
| 16 | `len` | payload: fixed part, then the variable part |
| 16 + `len` | 4 | CRC32C of all bytes before it in this record |

`fixed_len` ≤ `len` ≤ 1 MiB + 1024. The first record is `HEADER`, the second `SUBVOL`, the last `END`. After `END` nothing follows.

| No. | Record | Fixed part | Variable part |
|---|---|---|---|
| 1 | HEADER | section 3 | names of features |
| 2 | SUBVOL | `next_ino u64 \| created: seconds i64, nanoseconds u32 \| name_len u16 \| reserved 2` | name |
| 3 | INODE | section 4 | |
| 4 | LINK | `folder u64 \| inode u64 \| name_len u16 \| reserved 6` | name |
| 5 | UNLINK | `folder u64 \| name_len u16 \| reserved 6` | name |
| 6 | SYMLINK | `inode u64 \| target_len u16 \| reserved 6` | target |
| 7 | WRITE | `inode u64 \| offset u64` | data, 1 byte to 1 MiB; or an LZ4 frame (section 5) |
| 8 | HOLE | `inode u64 \| offset u64 \| length u64` | |
| 9 | TRUNCATE | `inode u64 \| size u64` | |
| 10 | XATTR_SET | `inode u64 \| name_len u16 \| reserved 2 \| value_len u32` | name, value |
| 11 | XATTR_DEL | `inode u64 \| name_len u16 \| reserved 6` | name |
| 12 | DELETE | `inode u64` | |
| 13 | END | `number of records before it u64 \| sum of their len u64 \| CRC32C of all their CRCs in this order u32 \| reserved 4` | |

`END` finds records that are missing, doubled or in another order.

**What a reader does with things it does not know:**

| Met | Result |
|---|---|
| A name of a feature in `HEADER` | refuse, with the name |
| A longer fixed part | use the known fields, ignore the rest. Only for things that the copy can lack without being wrong, now and in every difference that is received on top of it later; everything else is a feature |
| A shorter fixed part than in version 1 | damage |
| Record type with flag *optional* | check the CRC, count it, pass over it. The same limit as for a longer fixed part |
| Record type without it, an unknown flag of a record | `Unsupported`, and the new subvolume is taken away again |
| An unknown flag of an inode | bits 0 – 31: kept as it is, without effect, as on a volume (`NAMESPACE.md` 1). Bits 32 – 63: `Unsupported`, like a record type |
| `version` larger than 1 | `Unsupported`. It would change only if the shape of a record changed |

**Two promises for later versions.** A version that adds a record type that is not optional, a flag of a record, or a flag of an inode that a receiver must obey, also adds the name of a feature to `HEADER`: so an old receiver refuses before it changes anything. And the 16 bytes before each payload, the CRC, and the first 10 bytes of `HEADER` never change, so that every receiver can read `version`.

`receive` and `send-info` say how many records were passed over.

## 3. HEADER

| Off | Size | Field |
|---|---|---|
| 0 | 8 | `NXFSSEND` |
| 8 | 2 | version = 1 |
| 10 | 2 | number of features |
| 12 | 4 | reserved |
| 16 | 16 | `public_uuid` of the sender's volume, for information |
| 32 | 16 | `subvol_uuid` of the snapshot |
| 48 | 8 | its number of birth: the field at 64 in the subvolume item (FORMAT 7.1), which never changes |
| 56 | 16 | `subvol_uuid` of the parent; 0 in a complete stream |
| 72 | 8 | its number of birth; 0 in a complete stream |
| 80 | 24 | program version, text, filled with zeros |

Then for each feature `length u8 | name`. A complete stream has parent uuid and generation 0; a difference has neither. A feature is named if a receiver that does not know it would make a wrong copy. The first version has none, and writes 0.

## 4. INODE

| Off | Size | Field |
|---|---|---|
| 0 | 8 | inode, ≥ 256 |
| 8 | 4 | mode |
| 12 | 4 | uid |
| 16 | 4 | gid |
| 20 | 4 | links |
| 24 | 8 | device number |
| 32 | 8 | flags |
| 40 | 8 | size |
| 48 | 48 | atime, mtime, ctime, creation time: seconds i64, nanoseconds u32 each |
| 96 | 4 | project number |
| 100 | 4 | reserved |

Without the flag *final* it makes a new inode. With it, it sets the attributes of one that exists; the receiver compares links and size at once.
The project number is copied as it is. The inode flags are copied as they are, also unknown ones (section 2), but for the flags 32 – 63: a receiver refuses one that it does not know, because it would not understand what the stream says about this inode. Flag 5 of the subvolume (FORMAT 9) is not in the stream: the caller of the receiver can ask for it with a complete stream; the copy made from a difference has the flag of its parent. If the volume has several copies of the parent, the first one is taken, or the first basic one if the caller asked for the flag.

Not in the stream: preallocated blocks (they arrive as holes), blocks shared between files, how data was compressed or stored inline, the change counter, and the generation of the inode. So file handles of the sender are not valid for the copy.

## 5. LZ4 frame

`length u32`, then for each piece of at most 65,536 bytes: `length u32 | compressed length u32 | bytes`. Compressed length 0: the bytes are not compressed. The first length is 1 byte to 1 MiB, that of a piece 1 to 65,536. The pieces add up to exactly the first length and end where the record ends, and a compressed piece gives exactly its length. It is one LZ4 block with the same rules for the end as in a file (`NAMESPACE.md` 2). Everything else is `Corrupted`. A reader needs memory only for one record and what it unpacks to, at most 1 MiB.

## 6. Order

1. all `UNLINK`; 2. `DELETE` for inodes that are gone; 3. `INODE` for all new ones; 4. all `LINK`; 5. data and attributes; 6. `INODE` with *final* for each new or changed one.

A sender keeps to this order. A receiver does not check the order as such, only what section 7 lists.

In step 5, for each inode first the data, then the attributes. `WRITE` makes a file longer if it ends behind the end; `TRUNCATE` sets the size, also to a larger one; `HOLE` does not change it. So whenever the size is not right after that, the sender adds a `TRUNCATE`: for a file that ends with a hole, or has only holes, for example. The size in the `INODE` with *final* is compared, not set. A record changes nothing but what it names: a `WRITE` in the receiver does not remove `security.capability` or set-uid bits as a write by a user does. In an `INODE` without *final*, links and size are 0, and the receiver does not look at them.

If an inode number stands for another file than in the parent (other generation or type), the old one is deleted and a new one made. Two snapshots of one origin can both get a new inode with the same number in the same commit; then generation and type can be equal, and the files are not the same. So what a file has is always compared, not only what looks changed: contents and attributes; for a symbolic link the target, for a device its number. If they differ, they are sent for the inode that is there: a `SYMLINK` replaces the target, an `INODE` with *final* sets the device number.

Two subtrees with equal pointers (address, generation, CRC) are equal and are not read. So sending a difference reads about what has changed.

**`send` refuses** a volume with an unknown `ro_compat` feature, and a snapshot that uses an unknown local one (also by a flag that needs to be known, `COMPATIBILITY.md` 5): what it does not know would be missing in the stream without a word. By the same rule it refuses a snapshot with an item of an unknown type that is not *compat* (`COMPATIBILITY.md` 4). Items of an unknown *compat* type and other unknown flags of the subvolume may be missing by their own rules, and are not sent.

`send` also refuses a snapshot in which an attribute is missing, or an inode has a number that was never given. It does not compare the names with the numbers of links: a stream of a snapshot that `check` finds damaged can be one that no receiver takes. So a backup is proved by receiving it, not by sending it.

A subvolume without a name (the first one of a volume, FORMAT 7.1) is sent as `subvolume-` and its number.

**If something cannot be read** (a damaged block, a lost extent, `REPAIR.md` 5), `send` stops with an error that names the file, and there is no END record. So an incomplete transfer can never be mistaken for a whole snapshot.

## 7. Receiving

1. Read `HEADER` and `SUBVOL`. Unknown features, or a parent that is not there, end the call before anything is changed. The parent is a plain read-only subvolume that is neither being deleted nor received (flag 0, none of flags 1 and 2, `state` 0, and nothing that makes it count as encrypted, `ENCRYPTION.md` 12), whose `RECEIVED` item, or whose own `subvol_uuid` with its number of birth, is what the header names. (Not the generation of its root node: unfinished work in a read-only snapshot changes that.)
2. Make the new subvolume, empty or as a snapshot of the parent, with flag 2 and `state` `RECV` (receiving). A new empty one gets a random `dir_hash_key` (FORMAT 7.1). A snapshot of the parent keeps what a later version has put into the item of the parent, unknown flags too, like every snapshot (`COMPATIBILITY.md` 4.4). It can have marks for unfinished work of its own: this work is done first.
3. Apply the records, with commits in between. **Every inode without a name has a mark** (FORMAT 7.5): a new one until its first `LINK`, a symbolic link until it has its target as well, and one that lost its last name by `UNLINK` until `LINK` gives it another one or `DELETE` takes it away. These marks are only for the receiver: the work of FORMAT 7.5 never runs in a subvolume with flag 2. (Otherwise it would free a file that is only being renamed: `UNLINK` comes first, `LINK` later.) What `TRUNCATE` and `DELETE` cut off, the receiver frees itself, in steps, before `END`.
4. At `END`: nothing is marked any more (so flag 4 goes too), every folder is reached from the root. (It is enough that no `LINK` puts a folder under itself, and that no folder is left without a parent. There is no limit for the depth.) Then, in one commit: flag 2 off, `state` 0, read-only on, a new `subvol_uuid` (FORMAT 7.1), `RECEIVED` item written, `next_ino` set.

If it stops before that, for whatever reason, the subvolume with flag 2 is not listed and is deleted at the next chance (FORMAT 7.5). No other subvolume is ever changed.

**The stream is not trusted.** Before a record is applied, all of this is checked:

- CRC, `fixed_len`, the variable part ends exactly where the record ends; `HEADER` and `SUBVOL` once and at their place; nothing behind `END`. The flag *optional* says something only about a type that the receiver does not know: a known record is never passed over.
- `HEADER`: `subvol_uuid` is not 0, its number of birth is 1 … 2^48 − 1; uuid and number of the parent are both 0, or both valid in the same way.
- `SUBVOL`: `next_ino` is at least 257 and below 2^64 − 1, nanoseconds below 10^9, the name is one of FORMAT 7.1, not empty.
- *Numbers of inodes.* The root folder 256 occurs only in `INODE` with *final*, as the folder in `LINK` and `UNLINK`, and in `XATTR_SET` and `XATTR_DEL`. All others are ≥ 257 and below the larger one of `next_ino` in `SUBVOL` and that of the parent. At `END` no inode has a number ≥ `next_ino` of `SUBVOL`.
- `INODE` without *final*: the number is not in use. With it: it is, and the type stays. Type, mode, times and device number as in `NAMESPACE.md` 1, with *final* also the size.
- `LINK`: the folder is a folder, the name is valid and not there yet, the target exists; a folder as target has no name yet, and no circle comes about. `UNLINK`: the folder is a folder, and the name is there.
- Every other record that names an inode: it exists. `XATTR_DEL`: the name is there.
- `WRITE`, `HOLE`, `TRUNCATE`: a regular file; offset plus length, or the size, at most 2^63 − 1; the data of a `WRITE` is 1 byte to 1 MiB, with LZ4 after unpacking (the record itself can be a little longer then: section 2); a hole has a length > 0 and does not change the size. `SYMLINK`: a symbolic link; the target has 1 – 4095 bytes without NUL. `XATTR_SET`: the name has 1 – 255 bytes without NUL, the value at most 1 MiB.
- `DELETE`: no name any more; a folder is empty (`NAMESPACE.md` 3).

A bad stream can make the call fail, and nothing more. In particular, what it leaves behind when it succeeds has no finding in `check`: that is a test (section 9).

Who can *write* the stream decides what the copy contains. The CRCs protect against accidents only. A stream of an encrypted subvolume is not possible in this version (`ENCRYPTION.md` 10); an encrypted stream will be a feature.

A snapshot that `repair` has changed has a new `subvol_uuid` and no `RECEIVED` item. So no difference is ever applied to something that is not exactly the parent; the next stream must be a complete one.

## 8. Design rationale

| Property | Purpose |
|---|---|
| Records contain `fixed_len`, and longer records are accepted | fields can be added later |
| Required features are listed by name | the receiver can report what it lacks before it starts |
| One limit for the length of a record | simplicity |
| Marks of new inodes are stored in the subvolume | FORMAT 7.5 |
| The inode record contains the project number | completeness of the inode |

## 9. Tests

Those of the present engine (random histories compared in every field; each record cut, changed, left out, doubled, moved; a power cut at each write), and:

1. Reference streams of each release, complete and as a difference, received by every later build.
2. A stream "from the future": longer fixed parts, an optional record, an unknown flag of an inode, a record that is not optional, an unknown flag of a record, an unknown feature. The unknown feature is refused, and the volume is unchanged byte for byte. The two before it are refused, and nothing of the stream can be seen. The others are received.
3. Prepared streams: random records with correct CRCs, among them each violation of the list in section 7. Either the call fails, or `check` finds nothing.
