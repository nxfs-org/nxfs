# Encryption

Status: implemented by the engine in this repository. Companion to `FORMAT.md`. Section 13 explains the main design decisions.

The design and its implementation have not been reviewed by an independent party. Until such a review has taken place, the NXFS documentation states this wherever encryption is described.

## 1. What it does

One subvolume can be encrypted as a whole: contents, names, folders, sizes, times, rights, attributes and inode numbers. Other subvolumes
on the volume are not touched. The default subvolume is never encrypted.

| Situation | Protected |
|---|---|
| The device is lost or stolen while locked | Yes, but for the list in section 11 |
| An attacker takes several images of the locked device over time | Yes, but for section 11 |
| An attacker modifies the locked device | Forged, moved, swapped or replayed nodes and data are found when they are read. **Not found:** putting the *whole* subvolume, or its key slots, into another state that this key has written: an older one, or one of a commit that a power cut stopped. Nothing on the device can prove which is the newest. Also not found: changes of the plain fields in section 11, above all the name |
| An attacker destroys data on the locked device | No. This is always possible |
| A prepared, hostile image | It is read like any other: every length and number is checked, and the work before the key is proven has a limit (section 4) |
| An attacker controls the computer while the subvolume is unlocked | No |

A pool works without any key: scrub, rebuild, adding and removing members handle ciphertext only.

## 2. Keys

Each encrypted subvolume has a **key owner**: the field `crypt_root` in its subvolume item (section 9). The key slots are stored under that number. In this version it is always the
subvolume's own number; anything else is `Corrupted` (but see section 9). The field is there so that snapshots, which need the same key, can be added later as a feature.

A key owner has one random **master key** of 256 bits. It never changes. From it come, with HKDF-SHA256 (empty salt):

| Key | `info` | Size | For |
|---|---|---|---|
| node key | `nxfs-node`, then the cipher number (1 byte) | 32 | nodes of the subvolume tree and the tag tree |
| data key | `nxfs-data`, then the cipher number (1 byte) | 32 | data blocks |
| name key | `nxfs-dirhash`, then the cipher number (1 byte) | 16 | the hashes of names (FORMAT 7.7) instead of `dir_hash_key` |

The cipher number is part of `info`, so a changed cipher number gives wrong keys and nothing can be read, instead of the right key with a weaker cipher. It is also part of what each slot proves (section 3).

There is no key for backup streams here. A stream needs a random key of its own: a fixed one from the master key would use the same nonces for each stream. It can be added with a name of its own.

**Cipher 1** is AES-256-GCM-SIV (RFC 8452) with a tag of 16 bytes. An unknown cipher number: `Unsupported` when unlocking.

Random numbers are needed only to create a subvolume or a slot: the master key, the recovery key, salts, and the nonce of a slot. The caller gives them; without them the call fails with `NoRandom`. Unlocking, reading and writing need none.

## 3. Key slots

Items `(crypt_root, CRYPT_ROOT, 0 … 8)` in the root tree.

**Offset 0, header**, 8 bytes:

| Off | Size | Field |
|---|---|---|
| 0 | 1 | version = 1. Another one: `Unsupported`, for reading too |
| 1 | 1 | cipher number |
| 2 | 6 | reserved |

It holds only what never changes for a key owner, because every slot proves it. What can change belongs in `CRYPT_META`.

**Offset 1 + index, one slot each,** index 0 … 7:

| Off | Size | Field |
|---|---|---|
| 0 | 1 | slot version = 1 |
| 1 | 1 | index, = offset of the key − 1 |
| 2 | 1 | type: 1 passphrase, 2 key file, 3 recovery key, 4 kept for TPM with PIN |
| 3 | 1 | reserved |
| 4 | 2 | `fixed_len` = 104 |
| 6 | 2 | `params_len`; `fixed_len + params_len` is the length of the item, at most 1967 |
| 8 | 12 | nonce, random |
| 20 | 4 | reserved |
| 24 | 32 | the master key, encrypted |
| 56 | 16 | tag |
| 72 | 32 | commitment = HMAC-SHA256(master key, `nxfs-commit`) |
| `fixed_len` | | parameters of the type |

The master key is encrypted with AES-256-GCM-SIV under the **slot key**:

| Type | Slot key | Parameters |
|---|---|---|
| 1 | Argon2id of the passphrase, 32 bytes | `memory KiB u32 \| passes u32 \| lanes u32 \| salt 32` |
| 2 | HKDF-SHA256 of the file's bytes, empty salt, `info` = `nxfs-slot-keyfile`, 32 bytes | none |
| 3 | HKDF-SHA256 of the 32 random bytes, empty salt, `info` = `nxfs-slot-recovery`, 32 bytes | none |

Additional data: `NXFS-SLOT1 | volume_uuid 16 | crypt_root u64 | length of the header u16 | header`, then the slot itself without the parts that the cipher makes: bytes `[0, 8)`, `[20, 24)`, `[72, 104)`, `[104, fixed_len)`, then the parameters. (88 bytes for a slot of type 2 or 3 in this version; `VECTORS.md` has one.)
So a slot cannot be moved to another place, subvolume or volume, its parameters cannot be weakened, and nothing in header or slot can be changed or cut off, also not a field that a later version adds.

- Between 2 and 8 slots. Exactly one is a recovery key and at least one is not. The recovery key is made with the subvolume, shown once, and the tool asks for a part of it to be typed back.
- **The recovery key on paper** is a part of the format: every later version reads it. The 32 bytes and the first 2 bytes of their SHA-256, 272 bits, highest bit first, in pieces of 5 bits (the last one filled with zeros), written with `0123456789ABCDEFGHJKMNPQRSTVWXYZ`: 55 characters in 11 groups of 5, with `-` between them. When reading, small letters count as large ones, `O` as 0, `I` and `L` as 1; `-` and white space are passed over; wrong check bytes, or last bits that are not 0, are an error that says so.
- **A passphrase** is the bytes as they were typed, normally UTF-8, without the end of the line. Nothing is changed or normalised.
- A key file has at least 32 bytes. The tool warns if it does not look random.
- New passphrase slots: at least 64 MiB of memory, normally 256 MiB, 3 passes, 1 lane.
- A slot of an unknown version or type is passed over and kept. The others work. It counts as a slot that is not a recovery key. Any user who has unlocked the subvolume may remove it.
- Adding a slot needs the master key. Taking one away needs it as well. Each changes only its own item.

**Taking a slot away does not make a stolen passphrase harmless** if an attacker has an older image or can read freed blocks. In that case, create a new subvolume and copy the files.

## 4. Unlocking

1. The subvolume item has flag 3 (encrypted), neither flag 1 nor 2, and `state` 0, its root pointer has kind 2, `crypt_root` is its own number, and the header and at least one slot exist. Otherwise the call fails. (Fewer slots than section 3 asks for are a finding of `check`, not a reason to deny access.) A tool that was asked to unlock never goes on with a subvolume that is not encrypted. (Only `repair` unlocks one of which flags 1 to 3, `state` or `crypt_root` are wrong, to correct them, if the tag proves its root node: `REPAIR.md` 3, step 1.)
2. Parameters of Argon2id (version 0x13) are refused unless 1 ≤ passes ≤ 16, 1 ≤ lanes ≤ 16 and 8 · lanes KiB ≤ memory ≤ 4 GiB. Above four times the normal cost the tool asks first.
3. Make the slot key, decrypt the master key. Then compute the commitment and compare it, in constant time. (The cipher alone does not guarantee that a text decrypts under one key only.) Any failure is `BadKey`, without saying more.
4. Derive the keys. Read the root node with the tag in the subvolume item, then `CRYPT_META`.
5. If the mount is read-write: look for marks of unfinished work (`pending_ino` and items `PENDING`, FORMAT 7.5) **whatever flag 4 of the subvolume item and flag 2 of the slot say,** because these flags are not protected.

Locking, unmounting or closing the volume first ends the running transaction, then forgets keys and all decrypted nodes.

**In memory:** keys are only in heap buffers that are overwritten when they are dropped. On Linux their pages are locked in memory (not the large memory of Argon2id, which is overwritten as well, but can reach the swap area while it is in use) and the process cannot be dumped or traced by its user. Passphrases are turned into slot keys in the tool; the engine gets 32 bytes only. Short copies on the stack, such as the state of a hash while a key is derived, are not all overwritten.
Decrypted nodes and the page cache of the kernel are ordinary memory: they can reach swap or a hibernation image. The documentation recommends encrypted swap.

## 5. Nonces

12 bytes, never stored:

`block address, low 6 bytes | generation, low 6 bytes`, each little-endian

Both are below 2^48 on every volume (FORMAT 10). For a node they come from the pointer, for data from the file extent item or the attribute; both are inside the encrypted tree, except those of the root node.

A nonce is used once, with these exceptions:

- after a power cut, or after a transaction that failed, the next commit has the same generation and may use the same block;
- a block that was used, given back and used again within one transaction, also because one call of a batch was taken back, and also a preallocated block that is written in place;
- an attacker with access to the device lowers the generation in the slot, which only a CRC protects;
- the whole volume was put back to an older state, one image was copied and both copies are used, or two parts of a pool were used separately.

With this cipher the result is limited: who sees both ciphertexts learns whether the two plaintexts were *equal*. No key and no plaintext gets out. And because each parent holds the tag of its child (section 6), the wrong one of the two is not accepted.
This is the reason for this cipher.

## 6. Nodes

`FORMAT.md` 5 gives the layout. For each node of the subvolume tree and the tag tree:

- **Additional data:** `NXFS-NODE1` and bytes [8, 52) of the node as they are on the disk: `volume_uuid`, own address, owner, generation, level, flags, `node_version` and the reserved byte.
- **Plaintext:** bytes [68, 4096): item count, `entry_len`, limits, reserved bytes, entries. The free space in the middle is zero.
- **Order when closing a node:** all children are closed; encrypt; write the tag to byte 52; compute the CRC of bytes [8, 4096), so tag and ciphertext are in it; put CRC, `fill` and tag into the pointer in the parent.

**Reading a node.** All of these, in this order:

1. The CRC is that of the pointer. If not, try the other copies (pools). Without the key only this step and the header are possible.
2. Magic is `NXFE`. `node_version` is known, else `Unsupported`. Uuid, address, generation, level and flags are as expected; bit 1 of the flags is set exactly in the tag tree; **the owner is this subvolume** (none is shared in this version).
3. The tag in the node is the tag in the pointer.
4. Decryption succeeds. Then everything that is checked in a plain node, also that **a root has no limits** (FORMAT 5).

Any other failure of 2, 3 or 4 is `Corrupted`. If there is another copy, it is tried first.

**Nothing plain is accepted in an encrypted tree:** a node with the magic `NXFN`, or a pointer of kind 1, below an encrypted subvolume item is damage. So a prepared plain tree cannot be attached there.

Because each pointer has the tag of exactly one version of the child, an older node of the same address *and* generation is refused too. The tag of the root node is in the subvolume item, which is plain, and in the node itself. So here another root that this key has written for this subvolume can be put in: a whole older state, or that of a commit that a power cut stopped. No other node can: not one from further down (it has limits), not one of another subvolume (other owner, and in this version another key).

## 7. Data

Each data block is encrypted alone, so blocks can be read and written one by one.

- **Plaintext:** the 4096 bytes that a plain subvolume would write: file data, compressed extents (compressed first, then encrypted), targets of long symbolic links, long attribute values.
- **Additional data,** 50 bytes: `NXFS-DATA1 | volume_uuid 16 | crypt_root u64 | block address u64 | generation u64`.
- **Generation:** that of the transaction that writes the block. It stands in the mapping.

> **Invariant.** All written blocks of a mapping were written in the generation that the mapping names.

- A new write gets new blocks, so the invariant holds by itself.
- Writing into preallocated blocks is the only write in place. The written part becomes a mapping of its own with the present generation. Parts that stay preallocated have no ciphertext; they keep their generation.
- Cutting or splitting a mapping keeps the generation. Two mappings may be joined only if their generations are equal. If blocks get a second mapping (clones, later), it takes over the generation.
- Rebuilding and moving in a pool keep the logical address, so the ciphertext stays valid.

**Checksum:** the CRC in the checksum tree is that of the *ciphertext*. Scrub and rebuild need no key.

**Tags** are in the tag tree, not in the checksum tree: there they are encrypted and proven themselves, so a block cannot be exchanged together with its checksum and tag.

**Reading:** CRC, if wrong the other copies; then decrypt with the tag from the tag tree; if this fails, the other copies too; then `Corrupted`. A copy that decrypts may be written over one that does not.

Compression is refused unless it is turned on for the subvolume (`CRYPT_META`, flag 0); then the flag of each file decides as in a plain subvolume (`NAMESPACE.md` 1), and the feature `lz4` is set as there. The length of compressed data reveals something about its content, and more to an attacker who can write a part of a file and observe the device.

## 8. Tag tree and `CRYPT_META`

The **tag tree** belongs to one subvolume. Its nodes are encrypted nodes with the flag "tag tree", their owner is the subvolume, and they have extent items like those of the subvolume tree. Items: FORMAT 7.4, windows of 64 blocks, at most 1032 bytes. Which blocks have a tag: as for checksums (FORMAT 7.4). There is none for preallocated blocks that were never written, and none for the padding of a RAID-Z row, which is zeros here too, not ciphertext.

It is found only from the item `(0, CRYPT_META, 0)` in the subvolume tree, 64 bytes. A longer one, and unknown flags, are used as far as known and kept as they are; a larger `version` is `Unsupported`:

| Off | Size | Field |
|---|---|---|
| 0 | 1 | version = 1 |
| 1 | 3 | reserved |
| 4 | 4 | flags: bit 0 compress new data with LZ4 |
| 8 | 8 | `next_ino` |
| 16 | 40 | pointer to the tag tree; block 0: there is no written data |
| 56 | 8 | `pending_ino` (FORMAT 7.5) |

So the tag of the subvolume's root node proves the subvolume tree, the tag tree and through it all data: one state, not a mixture of two.

**Order in a commit:** FORMAT 8, steps 1 – 5. A tag tree is closed before the subvolume tree that points to it. The path to `CRYPT_META` is copied by the call that writes or frees data, so closing never adds a node.
When data is freed, its tags are taken from the tag tree of the subvolume **that makes the change**. The number in the extent item is not used for this: it is plain.

## 9. Subvolume item and extent items

In the subvolume item of an encrypted subvolume (FORMAT 7.1):

- flag 3 is set and the root pointer has kind 2: always both. The one exception: it is being deleted (flag 1 and `DELE`), and the root pointer is 0: also always both. Everything else is damage, and nothing is deleted because of it. (A root pointer of a kind above 2 is not: it is an unknown kind, `Unsupported`);
- `crypt_root` is the subvolume's own number;
- `next_ino`, `pending_ino` and `dir_hash_key` are 0, because the true ones are inside.

An extent item of its data has owner kind 3 with the number of the **key owner** (`crypt_root`, in this version the subvolume), and **0 instead of inode and offset**. Kind 2 with the number of an encrypted subvolume, and kind 3 with that of a plain one, are damage.

**With an unknown `incompat` feature** (`check`, or a read-only mount that allows local ones), another `crypt_root`, a node with another owner and an unknown kind of pointer are `Unsupported`, not `Corrupted`: a later version can have made them. A pointer longer than 40 bytes has its rest in a new field behind the known ones.

## 10. While it is locked

| | |
|---|---|
| Listed with name and "encrypted" | yes |
| Mounted, read, written, renamed | no |
| Made default | never, also not when unlocked |
| Scrub, rebuild, moving chunks | yes; nodes are proven by the CRC in their extent item |
| `check` | everything outside; of the inside: header and CRC of the nodes that extent items name. It says what it did not check |
| Unfinished work inside | waits for unlocking. Its blocks count as used, never as "can be freed", so no caller waits for them |
| Deleted as a whole | **yes** |

**Deleting without the key.** If the subvolume is unlocked, the running transaction is ended and it is locked first. The first commit sets flag 1 and `DELE` *and makes the root pointer 0*; wrong flags, `state` or `crypt_root` that were there before do not stop it, and are put right by it (FORMAT 7.1). From then on it cannot be unlocked, and its root node is a node like the others. (So one wrong bit never deletes a subvolume.) Then, in steps, the extent tree is walked in the order of addresses. Every item whose owner is this subvolume (kind 1 and kind 3) is removed, with its checksums, and its blocks become free.

- **Nodes (kind 1): the header of the block is read first.** The item is removed only if the block is an encrypted node (`NXFE`) of this volume (`volume_uuid`) and this subvolume, with its own address and the CRC that the item has. Otherwise (another owner, a plain node, damaged, or it cannot be read) the item stays and is reported: the item may be wrong, not the node.
- **A good plain node** (`NXFN`, `volume_uuid`, own address, owner this number, CRC as in the item) is none of these: it belongs to a plain subvolume that once had this number and was deleted, and a snapshot still uses it. (Only `--drop-tree` can lead to that.) It is passed over, without a report, and does not count as an item that had to stay.
- **Extent items of kind 2 that name the subvolume are passed over** (data of an encrypted subvolume has kind 3). They are not reported and do not count as items that had to stay. When repair finishes a deletion, it keeps every item whose block a readable tree uses.
- `objectid` of the cursor is the first address that was not looked at yet: after an item `(start, EXTENT, length)` it is `start + length`. `offset` is the start of the first item that had to stay, 0 if there is none. It is written in the same commit in which the cursor passes that item.
- One step removes at most 64 items and looks at no more than 4096.
- An item in a group whose bitmap cannot be read is removed like the others (`SPACE.md` 2). If the deletion waited for `repair`, and `repair` for the deletion, neither would ever end.
- **If an item had to stay,** the subvolume item stays too: with flag 1, the root pointer 0, and `offset` in the cursor. The next mount tries again: continuing a deletion after a mount begins at `offset`, if it is not 0, instead of `objectid`, and the first commit then sets `objectid` to where it got and `offset` to the first item that had to stay now. So no power cut makes it forget one. `repair` finishes it: when it has corrected the owners (`REPAIR.md` 3, step 3), it removes what is left, whatever the header of the block says, if its view is complete (`REPAIR.md` 3, step 5). If the view is incomplete, the block can belong to what cannot be seen, for example a node of an unknown tree, and the item stays. (Without its subvolume item, an extent item would look like one of a *lost* encrypted subvolume, section 12, and no repair could free anything any more.)
- When no extent item names the subvolume any more, but for such plain nodes, its other items in the root tree (header, slots) are removed, one after the other, the subvolume item last. While it is being deleted (`REPAIR.md` 2), missing ones are no damage.

The same way is used if it was unlocked; there is no second one. Nothing reads the tree of a subvolume that is being deleted.

This works because nothing in this version shares blocks of an encrypted subvolume with another one. Snapshots of encrypted subvolumes would break that. They need a feature of class `incompat` with: a list of the subvolumes of a key owner; slots and extent items that stay when the first of them is deleted; an answer to deleting one of them while locked; tags that go when *this* subvolume has no mapping any more, although the data has others; the owner in the nodes; and the subvolume's number inside `CRYPT_META`, so that the roots of two of them cannot be exchanged. Until then these calls fail with `Unsupported`: snapshot, clone of a file, send, and receive into it. Rename and links between subvolumes never work.

## 11. What can be seen without the key

| Visible | Why |
|---|---|
| That it exists, its name, number, uuid, parent, creation time, whether it is read-only or being deleted | plain subvolume item |
| Which of its nodes belong to the tag tree | flag in the node header |
| Which blocks belong to it, which of them are nodes and at which level, lengths of extents, in which generation each was written | extent items |
| So also roughly: how much data, how many large files, when and where something changed | the same |
| That files wait to be freed (flag 4), not how many | plain subvolume item |
| Which extents are compressed, and how well | flag in the extent item, length |
| How many slots there are, of which type, and the cost of a passphrase | key slots |
| Slots that were taken away, until their blocks are used again | freed blocks |

**These plain fields can also be changed** by an attacker with write access to the locked device. Two consequences to know: the names of two encrypted subvolumes can be exchanged, so if both have the same passphrase, unlocking "finance" can show "scratch" (each one complete and unchanged): use different passphrases. And a read-only encrypted subvolume can be made writable.

Hiding this needs encryption of the whole volume, for which this version has no format. It can be added as a feature for new volumes.

An attacker who can write to the locked device can also exploit that extent items, bitmaps and checksums are plain: blocks in use can be marked free, and scrub can be made to copy a bad block over a good one. The result is lost data that is **recognised as damage** when unlocked, never wrong data that is accepted.

## 12. Check and repair

`check` with the key, in addition to section 10: everything as in a plain subvolume; tags as in FORMAT 7.4, so each block that is mapped as written has one; the CRC of each block that has one, and the tag of each block that is mapped as written, are right (only with `--data`; the tag of a block that no mapping covers any more, FORMAT 7.4, cannot be checked: the generation it was made with stood in the mapping); all slots have the same commitment as the master key.

**Repair without the key,** or with a tree that cannot be read completely. Which blocks the subvolume uses is then known only from the plain extent items, and these may be damaged. So as long as there is such a subvolume on the volume (one that is being deleted, `REPAIR.md` 2, does not count: its blocks are no longer needed):

- no extent is freed because it appears to be unused, whatever its owner says, and **no reference count is lowered because it seems too high** (`REPAIR.md` 3, step 7). Work that takes a known mapping away, like finishing a deletion in a plain subvolume, lowers its count as always;
- a block without an extent item whose bit is set stays in use, and so does its checksum;
- a block without an extent item is in use too if it has a checksum. That it holds a good `NXFE` node with its own address says nothing: freed blocks are not wiped, so every such volume has many old nodes in free space;
- the root node named in the subvolume item is always in use;
- **a lost bitmap block** is computed again only if the other bitmap blocks of its group are exactly right, and the result has as many bits as `used` leaves for it (`REPAIR.md` 3, step 2). Otherwise an extent item may be missing. Then the group stays closed: nothing is allocated in it, and freeing goes on as in `SPACE.md` 2. That number is never "corrected": otherwise the next repair would open the group over blocks that are needed;
- the report names the subvolume and the number of blocks concerned, and says: unlock it, or delete it, and repair again.
- The same holds for a subvolume item that was **lost**: key slots, extent items of kind 3, or of kind 1 whose block holds an `NXFE` node (or cannot be read), with a number from 256 to 2^47 − 1 that no subvolume item has. (Another number is never a subvolume: then the item is wrong. If a plain subvolume has it, the extent item is wrong, not a subvolume lost.) If the subvolume item cannot be got back, only the user can give it up (`REPAIR.md` 3.1, `--drop-tree`). But if nothing but extent items has this number, and there is another encrypted subvolume that is locked, damaged or lost, these can be its blocks, and one wrong bit made the number: then the report says so, and `--drop-tree` refuses, until that one is unlocked or given up.
- A subvolume counts as encrypted if it has *one* of these: flag 3, a `crypt_root` that is not 0, a root pointer of kind 2 whose block is not 0, an item CRYPT_ROOT (header or slot) with its number. If they do not agree (FORMAT 7.1), it is left alone, but for what `REPAIR.md` 3, step 1 says about flags that are wrong.

**What cannot be known without the key:** a block that lost its extent item (or whose item has a key that cannot be right: `REPAIR.md` 3, step 2) *and* its bit in a readable bitmap, and has no checksum, looks like free space, if `used` of its group is wrong in the same way (otherwise the group stays closed: `REPAIR.md` 3, step 2). That is so for every node, because nodes have no checksum. And data whose extent item names, by damage, another encrypted subvolume that is being deleted goes with that one. So with damage in the extent tree: unlock first, then repair. The report of the repair names every subvolume that stayed locked.

**Before the first block is allocated** by any step of repair: overlapping extent items stop it; the bits of all blocks that an extent item covers, and of the blocks named above, are 1 (`REPAIR.md` 3).

**Before anything is freed,** wrong owners are corrected: if a readable tree uses an extent whose item names another owner or kind, the tree is right. Deletion without a key goes by the owner. If the item names a subvolume that cannot be read, it is left alone and reported.

**Repair with the key:** as for plain subvolumes. A missing extent item is made again with kind 3; that of a node gets generation and CRC from the pointer in its parent, never from the node (one copy can be an old one). A missing checksum is computed from a copy that the tag proves, and only then. A block without a tag cannot be saved: the tag is needed for decrypting. It is reported, and gets no checksum, because that would hide the loss.

**Salvage** (building a tree again from single nodes) does not work on encrypted subvolumes in this version. It says so. A later one must write into an encrypted tree, never into a plain one.

## 13. Design rationale

| Property | Purpose |
|---|---|
| Marks for unfinished work inside the encrypted tree | they cannot be damaged, replayed or removed individually; no hashes and no collisions |
| The hash field for inode and offset in extent items is 0 | such a hash would reveal which extents had belonged together |
| Tags in windows of 64 with a mask | as for checksums |
| LZ4 flag in `CRYPT_META` | it is protected by the tree itself, and changing it does not require the secrets of all slots |
| Cipher number in the authenticated header *and* in the key derivation | a wrong number is detected immediately and never yields the right key |
| Deletion is marked by flag 1 and a root pointer of 0 | no second record that would have to agree with the flag |
| Node limits may be narrower than in the parent; a root has none | FORMAT 5 |
| Key slots begin with a fixed part, with `fixed_len` | COMPATIBILITY 4 |
| Long attributes always contain the generation | one form for plain and encrypted subvolumes |
| One root pointer of kind 2 | FORMAT 4 |
| The encryption feature can be removed when unused | COMPATIBILITY 3 |
| Field `crypt_root` | snapshots can be added later without a new layout |

## 14. Tests

1. Fixed examples (key, nonce, additional data, plaintext, ciphertext, tag) for a slot, a node and a data block, computed by a second program that shares no code with the engine.
2. For each field in the additional data, and each bit in tag, pointer and slot: change it, correct every CRC, and reading must fail.
3. Exchange, on the disk with correct CRCs: two data blocks with their checksums; two nodes of the same level; a node of the tag tree and one of the subvolume tree; a node and a data block of the same address and generation from a commit that a power cut stopped.
4. A plain tree under an encrypted subvolume item; the flag taken away; flag 4 taken away while there are marks; flag 3 taken away, and set on a plain subvolume; each node of a subvolume put in the place of its root; the root of another subvolume with the same passphrase; flag 1 set alone.
5. After every random history: no name, no content and no inode number of the encrypted subvolume is found anywhere in the raw image; the same histories with a power cut at each write.
6. Deleting while locked, stopped after each step; `check` in each state; afterwards every block is free.
7. Repair while locked with random damage in extent items, bitmaps, checksums and subvolume items, among them a subvolume that has only nodes and lost its item, a damaged plain mapping to its blocks, a lost bitmap block, and a flag 1 set by damage: afterwards, unlocked, every file is complete that was not itself damaged, but for the case named in section 12.
8. A volume full to the last block with a locked subvolume: it can be deleted.
9. A slot, a header and `CRYPT_META` from the future (longer, unknown type, unknown flags): used as far as known, and kept.
