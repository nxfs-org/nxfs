# How the format may change

Status: implemented by the engine in this repository.

## 1. The promise

It starts with `1.0.0-alpha`, also for alpha and beta versions.

1. A newer NXFS mounts, reads, writes, checks and repairs every volume that an older one made.
2. An older NXFS that meets a newer volume does one of three things: it works, it mounts read-only, or it refuses **and names the
   feature it lacks**. It never damages the volume, and never calls it corrupt because it is new.
3. Installing a new NXFS changes no volume. A new feature is turned on by a command, or by using it for the first time if the user
   has allowed that (section 6).
4. A feature that a volume does not use any more can be taken off it, and older versions can mount it again.

Not possible: that an old version *uses* a feature that did not exist when it was written.

## 2. What must never change

- Place, size (4096 bytes), magic, CRC and all fields of the table of the label (FORMAT 2).
- All fields in the table of the commit slot (FORMAT 3.1), the shape of a record, and record 1 (features in use) with the first 16 bytes and the name of its entries.
- The first 52 bytes of every node header; behind them `item count` and `entry_len` in a plain node, the tag in an encrypted one.
- The key, and the order of keys.
- Each number in the registry.

Everything else can change behind a feature.

## 3. Features

A feature has a name, a class, a bit and a *use count*. The bits are for the quick check; the record "features in use" in the slot has the names.

| Class | An old version that does not know it |
|---|---|
| `incompat` | does not mount. Exception: *local*, below |
| `ro_compat` | mounts read-only |
| `compat` | reads and writes |

**How a class is chosen** (the author of a feature answers these in order, and the first "yes" decides):

1. Would an old version read something wrong, or fail? → `incompat`
2. Would an old version, by writing as it always does, leave something of the feature wrong? → `ro_compat`
3. Otherwise → `compat`

A new record of class 2 in the slot always comes with an `incompat` feature (FORMAT 3.2), so that readers that look only at the bits are safe.

**Local features.** An `incompat` feature is *local* if every structure that uses it says so itself, by a kind or type number, or by a flag that needs to be known (section 5). LZ4 is local: each file extent names its compression.
**The number of the bit says it: `incompat` bits 0 – 127 are not local, 128 – 255 are local.** So a reader decides with the bits alone, also for a feature that it does not know. A feature receives its bit once and keeps it permanently; it can never move to the other half.
A version that does not know a local feature may mount **read-only**, and only files that use it give the error "needs feature …". The tools ask for this explicitly (`-o ro`); a boot loader always does it: it stops at an unknown bit 0 – 127 and goes on with an unknown bit 128 – 255.

A new profile of a pool can never be local: a version that does not know it cannot determine which members are enough. `check` skips the stripes of an unknown profile as `Unsupported`.

**The order at mount** is: slot good → `incompat` → `ro_compat` → records of class 2 and 1 → everything else. An unknown `incompat` bit from 128 on does not stop a mount if the caller asked for "read-only, local features allowed". An unknown record of class 2 always refuses, also for a read-only mount. No structure that a feature could have changed is looked at before the feature bits.

**Turning on:** the first structure that needs a feature is never on the disk without its bit: if the bit is not set yet, both are in the same commit. So a power cut leaves the volume with both or with none. The bit alone, with the count 0, is allowed: after `nxfs upgrade`, or when the last structure has gone.

**Use count.** The number of structures that need the feature (for example compressed extents, encrypted subvolumes), or 2^64 − 1 for "not counted". `nxfs upgrade --drop-unused` **counts again**, and removes the bit in a commit if there are none. (For `encryption` it counts everything that `ENCRYPTION.md` 12 takes for a trace of an encrypted subvolume, also of one that is being deleted.) It does this only for features that this version knows.
It is not removed by itself, because the user may want to use it again. `check` compares the count.
A `compat` feature is never counted: an old version deletes and copies its items without knowing them (sections 4 and 5), so a count would become wrong.
Older slots in the ring can still have the bit. A version that does not know it passes them over when it looks for an older slot because the newest is damaged (FORMAT 3.3, step 5), and only then. The *newest* good slot always counts, whatever features it has.

**Before mounting:** `nxfs features DEVICE`, and the library call `required_features(device)`, read label and slot only. They give for each feature: class, bit, *local* or not, the name if the slot has it, the count, and whether this version knows it. So a version that refuses a device can state the reason without a list of its own. This works for unknown features too.

**A volume can forbid what a small reader does not know:** as long as it has a subvolume with flag 5 (FORMAT 9), no `incompat` feature that is not local is turned on, and none at all is used inside this subvolume. A later version obeys this for its new features too. The author of a feature says in its text what it does in such a subvolume.

## 4. Longer structures

1. Items with a fixed layout can get longer in a later version. (Lists and items that end in a name without a `fixed_len` cannot: DIR_HASH, DIR_INDEX, INODE_REF, INODE_EXTREF, XATTR, CSUM, CRYPT_TAG. Their length must fit exactly. A new kind of list is a new item type. Nor can EXTENT, CHUNK, GONE and MIGRATE: the limits in `SPACE.md` 5 depend on their length. And `fixed_len` of a subvolume item stays below 1713, because its name needs up to 255 bytes of the 1967.) A reader accepts an item that is **longer** than it knows and ignores the rest. **Shorter** than the first version: damage. Shorter than the newest: the missing fields have
   the value that the feature defines for "absent", normally 0.
2. Items with a variable end (subvolume with its name, file extent with inline data) have a `fixed_len`; the variable part starts there. Entries of records have their length in the record.
3. **An item is changed in place:** the writer copies the old bytes and changes the fields it knows. Reserved bytes and the unknown rest stay as they are. No code may decode an item and write it again from its own fields.
   This holds also for slots, records and node headers.
4. When an old version copies or splits an item (snapshot, clone, part of an extent overwritten), the unknown rest goes into each copy.
5. A feature for which rule 3 or 4 gives a wrong result is `ro_compat` or `incompat`; question 2 in section 3 covers this.
6. Reserved bytes that are not zero: a normal reader does not care. `check` reports them as "unknown data" if the volume has no unknown feature, and says nothing if it has one.

## 5. Unknown numbers

| Met | Result |
|---|---|
| Item type 1 – 127, unknown | The operation that needs it fails with `Unsupported`. `check`: "belongs to an unknown feature" |
| Item type 128 – 191, unknown | Can only be on a volume that is mounted read-only. Passed over |
| Item type 192 – 254, unknown | Passed over and kept |
| Unknown kind (compression, pointer, extent, group, attribute, checksum, profile) | `Unsupported` |
| Unknown tree 16 – 255 in the root tree | Kept. Its blocks are in the extent tree, so the space is right, and the checksums of its data stay (`REPAIR.md` 3, step 8) |
| Unknown bit 32 – 63 in `flags` of an inode, 16 – 31 in `flags` of a subvolume: *a flag that needs to be known* | What is **in** this inode or subvolume: `Unsupported`. Its name, its attributes (`getattr`), and its place in the list go on. `send` refuses the snapshot, a receiver the stream |
| Any other unknown bit in `flags` of an item | Kept, without effect. A bit that an old version must obey when it writes needs an `ro_compat` feature |
| `node_version`, `slot_version`, `label_version` larger than known | Node: `Unsupported`. Slot and label: go by the feature bits and use the fields that are known. A slot that this version writes keeps the larger `slot_version` and `fixed_len`, the bytes it does not know, and unknown flags |
| `version` of a known record larger than known | As if the tag were unknown: its `class` decides. Records 1 and 2 never get one (FORMAT 3.2) |
| Version of `CRYPT_META`, `fixed_len` of an item *smaller* than the first version had | `Unsupported`; damage |
| Kind of checksum in the label, block or node size, ring size | `Unsupported` |

**0 is never a kind** of a pointer, an owner of an extent, a group, a profile, a key slot or the checksum of a node, and never a version (of a node, a record, a key slot, the header of the keys, `CRYPT_META`). Their numbers always begin at 1; so a 0 there is damage, not something later. (Kinds of a file extent, of a compression and of the value of an attribute begin at 0.)

`Unsupported` always says what was met and, if a record names it, which feature it belongs to. **`Unsupported` is never turned into `Corrupted`**, and salvage never throws away something that belongs to a feature.

**Without a feature there is nothing unknown.** Every unknown number needs an `incompat` or `ro_compat` feature that is unknown too, but for these: features of class `compat` themselves, trees 16 – 255, item types 192 – 254 *in subvolume trees and in the root tree*, bits in the `flags` of an item or a slot (not of a node, and not the flags that need to be known), key slots (`ENCRYPTION.md` 3), longer structures, a larger `slot_version` or `label_version`, records of class 0. An item in a tree where its type does not belong is not "unknown" either, it is damage: 192 – 254 in the extent tree, or GROUP there. So if the volume has no unknown feature of these two classes, any other unknown number is a fault on the disk, for example one wrong bit in the kind of a file extent. A reader still says `Unsupported`, and does no harm by it. But `check` reports it as damage, "no feature of this volume explains it", and `repair`, which works only on volumes without such a feature, treats the item like one that cannot be decoded and the node like a damaged one (`REPAIR.md` 3; the kind of a root pointer can be found again: step 1 there). Otherwise it would find no use of the blocks behind it, and free them. A flag that needs to be known, and that no feature explains, is one wrong bit too: `repair` takes it away, with a line, and everything can be read again.

**Deleting.** An unknown item 192 – 254 of an inode is deleted with the inode, by the work that goes on after the deletion (FORMAT 7.5), one item in a step. Such items exist only in subvolume trees and the root tree. They must not refer to blocks or to other
items. A compat feature that needs blocks uses a tree of its own (16 – 255).

## 6. Versions and tools

- The format has a number of its own, 1. The program version says nothing about the volume; the features do.
- `nxfs mkfs` turns on only features of the version that is installed. A version that has newer ones will get an option that leaves them out (`--compatible-with 1.0.0`).
- `nxfs upgrade DEVICE FEATURE` turns one on, as soon as there is one that can be turned on later. Without a feature it lists what is possible, and which older versions could not mount the volume then. Version 1.0 has none; there the command can only turn off what nothing uses (`--drop-unused`).
- "Turned on by first use" is allowed only for features that existed when the volume was made, or that `nxfs upgrade` has allowed since. Version 1.0 needs no list of them: all four of its features are allowed. The first version with a new one adds a record of class 0 for the features that are allowed; if the record is missing, these are the four of version 1.0.
- `check` works on every volume. It reports what belongs to unknown features and checks the rest. What is in an inode or a subvolume with an unknown flag that needs to be known is not judged; only the blocks are counted that it has.
- `repair` refuses if there is an unknown `incompat` or `ro_compat` feature. With an unknown `compat` feature it works and keeps unknown items. A reference count that is higher
  than what it finds is left alone if there are unknown trees: they may hold the reference. With unknown trees it never builds the extent tree again: only they know all their blocks. Bitmaps it can build again from a good extent tree, because unknown trees have their blocks there (FORMAT 7); one that was lost only if the number of used blocks fits (`REPAIR.md` 3, step 2).

## 7. How the promise is kept

1. **Reference volumes.** Each release adds small volumes that use every feature, with a list of their contents. Every later build mounts, reads, writes, checks and repairs all of them. No release without this.
2. **A version from the future.** A test build has an invented feature of each class, an invented item type in each range, longer items, an unknown record, an unknown tree and set reserved bytes. The normal build must treat its volumes as specified here, and **after writing**, the version from the future must find all of its data unchanged.
3. **The locked registry** (FORMAT 11).
4. **Search for rule 3 of section 4:** items can be written only through a type that carries the original bytes; the encoder for "new item" is a separate function. The compiler, not a reviewer, finds a violation.

## 8. Examples (to test the rules on)

| Later feature | Class | Why |
|---|---|---|
| zstd | incompat, local | a new kind number; other files are readable. It gets a flag of its own in the extent item, next to that of LZ4, so both can be counted |
| Quotas | ro_compat | an old version would not keep the sums right |
| Stronger data checksums | incompat | reads need them. Not local, because an old version finds no CRC and would call it damage |
| Birth mark of a file for indexers (item 192+) | compat | an old version need not know |
| 16 KiB nodes | incompat | `node_log2` in the label; only for new volumes. 32 KiB is the limit: offsets in a leaf have 16 bits |
| A log that makes `fsync` cheaper | ro_compat | an old version sees the last commit, complete but without what is only in the log, and by writing would lose that for good. The place of the log goes into a record of class 1. A boot reader may read such a volume, so flag 5 does not stop it. In a pool, `trees_id` means "the same contents": opening a log must give a new one, or a part of a split pool that has only log entries would look empty |
| Making a volume smaller | none, or incompat | every version already leaves entries of record 3 behind the end alone (FORMAT 3.3). Blocks of a locked encrypted subvolume cannot be moved on a single device: the address is in the nonce |
| Cheaper clones of files | incompat | a new kind of reference |
| Change log for backup | ro_compat | an old version would write without logging |
| Case-insensitive folders | incompat, local | other hash; an old version would not find names. Each such folder has a flag 32 – 63, so the rest of the volume can be read |
| Snapshots that share the keys of their origin | incompat, local | a flag 16 – 31 in the subvolume, or the number in `crypt_root` |
