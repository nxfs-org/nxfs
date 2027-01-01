# Check, repair, salvage

Status: implemented by the engine in this repository. This document specifies the rules for checking and repair, and the structures that they use on the disk.

## 1. Operations

| | Writes | For |
|---|---|---|
| `nxfs check` | never | a report: every rule of the format, every checksum |
| `nxfs repair` | ordinary commits | everything that can be put right **without losing anything** |
| `nxfs repair --salvage` | ordinary commits | a subvolume with damaged nodes: keeps what can be read, and **says what is lost** |

A mount never repairs by itself, but for copies: a *read-write* mount writes a label, a slot, a node or a block with a wrong CRC again from a good copy.

Rules for all three:

1. **A read error is not damage.** Only a block that was read from every copy and is wrong counts as damaged. If a device cannot read it, or a member that has a copy is missing, repair stops before it gives up anything, and names the block. (Copy the device to a good one first, then work on the copy.) A copy on a member that is *behind* is tried like any other: the CRC in the pointer proves it.
2. **`Unsupported` is not damage,** as long as a feature of the volume explains it (`COMPATIBILITY.md` 5, "Without a feature there is nothing unknown").
3. **An item that cannot be decoded is not missing.** It is reported and left alone, with everything that may depend on it (section 3.1).
4. **Nothing is lost in silence.** Each loss has a line in the report, and the exit code says so.
5. **Every step is a commit** that leaves a usable volume. An interrupted repair is started again.
6. **Nothing is allocated before repair knows which blocks are in use** (section 3, step 2), and nothing is freed before reference counts and owners are right (step 3).
7. No name of a file or attribute of an encrypted subvolume is ever in a message, only numbers.
8. A second repair right after the first finds nothing to do.

## 2. What `check` compares

It works in windows of whole groups, so memory depends on a window, not on the volume. All trees are read for each window. A window therefore has about the same number of extents (some 300,000; 75,000 in a check of a mounted volume) and not a fixed size: a large volume with few files is checked in one pass. If an inner node of the extent tree cannot be read, the windows are 4 GiB each.

- **Labels, rings:** copies, places, slots that differ, places that cannot be read. On a single device, after a clean unmount: the newest commit is in both rings (FORMAT 8, step 9). After a power cut one of them may lack it.
- **Slot:** ranges; `used_blocks`, numbers of nodes and of items against the trees; the heights and flag 2 (may say too much, never too little); `next_subvol_id`; features in use against what is found; record 3, and zeros in the blocks before each old end.
- **Nodes:** as in FORMAT 5, each proved by its pointer; `fill` in the pointer against the node; the joining rule in the extent and device tree (`SPACE.md` 5).
- **Extent tree:** items inside one group, no two overlap; reference count (below); level, owner, generation and CRC of nodes as in pointer and node; every mapping inside one item, whose owner kind fits (FORMAT 7.2); the generation of data not larger than that of any mapping of it.
- **Bitmaps:** each bit against extent tree, volume trees, bitmaps, and blocks outside the data region. Between two free runs is a block in use; if a bitmap has far more runs than that, this is one finding, and the space of the window is not compared.
- **Checksum tree:** the rule of FORMAT 7.4; every block that has a checksum is read and compared. A wrong block that no mapping covers is reported as harmless, unless its extent counts more references than there are and something unknown of a later version (a tree, or an item of the root tree or of a subvolume) can have them. A block that cannot be read is always told as that.
- **Unknown trees** (16 – 255): an extent item without any reference, or a count that is higher than what is found, is no finding then. It is listed as "may belong to tree N". Its checksums are compared like others.
- **Root tree:** a subvolume with flag 5 (FORMAT 9) has nothing in it that needs an `incompat` feature, and the volume has none that is not local; `DEFAULT_SUBVOL` names a plain subvolume that is not being deleted; `last_snapshot` of a subvolume is not smaller than the generation at which any living snapshot of it was taken, nor, if it is a snapshot itself (its `parent` is not 0), than its number of birth, and not larger than that of the commit.
- **Flags that need to be known** (`COMPATIBILITY.md` 5) and that this version does not know: with an unknown feature, a note, and what is in the inode or subvolume is not judged. Without one: damage.
- **Files:** as in `NAMESPACE.md`: names, hashes, for a name in the item of another hash all items before it with the flag, both directory items and the reference back, numbers of links, counters, sizes, no circles, everything can be reached from the root.
- **Unfinished work** is no finding, but it is listed as *pending*. A mark without its flag 4 is a finding. An item SALVAGE is *pending* too: of its new tree only nodes, extent items and counts are compared, not files, and a damaged node in it is listed as pending.
- **Pools:** `POOLS.md` 10.

**How references are counted.** A node: the pointers to it. Data: the mappings of it *in all leaves, each leaf counted once*, however many trees share the leaf. (A snapshot copies one node and raises the counts of its children only. So the data in a shared leaf has one mapping, not two.) The trees that are being deleted are read last, and a node of which only a part is left there does not count as read: if damage led a deletion into a node that a living tree has too, all of that node is still in use.

**The state of a subvolume,** here and in all that follows. It stands in two places, flags 1 and 2 and the field `state` (FORMAT 7.1), and for an encrypted one also in the root pointer. If they do not agree, that is damage, and this decides (after it is known whether the subvolume is encrypted, also by step 1 of section 3, "one sign alone"):

- *Plain* (it does not count as encrypted, `ENCRYPTION.md` 12): the field `state`, if it has one of its three values, because one wrong bit never makes one of them out of another; but if it says living, and flag 1 is set *and* the cursor or the root pointer shows that a deletion has begun (the cursor is not 0, the root pointer is), it is undecided. If it has none of these values: flags 1 and 2, if not both are set.
- *Counts as encrypted:* with the root pointer 0, and flag 1 or `DELE`, it is being deleted. With another root pointer, and not both flag 1 and `DELE`, it is living. Flag 2 and `RECV` say nothing here.
- *Everything else* is undecided: nothing is changed, it counts as a tree that cannot be read, and the report says so. If the key was given and the root node is proved by the tag in the subvolume item, it is living. The user can also delete it.

It **is being deleted** if this says so, or if it is plain and receiving: that is a receive that was cut off (FORMAT 7.5). A plain one is then read from its cursor on; what lies before may be something else already. Only nodes, extent items and counts are compared, not files, and a damaged node is no finding of its own. An encrypted one is not read at all.

Severity: *damage*, *leak* (a block is marked as in use but not needed: harmless), *pending* (normal after a power cut).

If a node is damaged, only what hangs on it is left out. The report names the node, the tree, the range of keys and, as far as other items tell, the files. A finding that does not keep the trees from being read (a copy of a label or of a commit slot, a field of a subvolume item that is outside of its range and hides nothing) never ends the check: names, files and data are checked all the same. If the check has to end before them, it says so.

## 3. What `repair` does, in this order

**On a full volume.** Most steps insert nothing and are class 3 (`SPACE.md` 5): they always have room, among them those that open a closed group and that give leaks back. In a pool a repair makes chunks first, as far as there is room for them. A step that needs more room than there is, is left out: what it was for stays as it is, the report names it, and repair goes on. **Nothing that would follow from it is done either:** an inode that found no room in `/lost+found` keeps its number of links and gets no mark, and no name, item or block is given up because something could not be made. (Else the next step would count no links, and the file would be deleted.) A reference back whose name found no room stays and counts as a link; so does every one that leads to a root folder without an inode, until that folder is made again. At the end, after step 7, the steps that were left out are tried once more, in their order; if some are still left, the report says so. **Some things cannot be left out,** because later steps rely on them: extent items (step 2), owners and counts (step 3), numbers (step 4), superfluous checksums. If one of them finds no room, and the view is complete, the extents without any reference are given back at once, as in step 7 (but not data that names an encrypted subvolume: its tags would go too, and the trees for that may not be right yet), and repair begins again with step 1; the report says each thing once; if there were none, or the room is still too small, it ends with a report. (If all of repair had to keep the room that normal work must leave, a full volume with one lost bitmap block could never be opened again.)

**The view is *incomplete*** as long as one of these is on the volume: something may then be in use although nothing that can be read says so.

- a tree that cannot be read: an unreadable encrypted subvolume (step 1), also one whose subvolume item was lost; a plain subvolume with a damaged node; an unknown tree (16 – 255); a tree whose item SUBVOL or ROOT cannot be decoded; a subvolume whose state is undecided (section 2);
- **an item of a type 1 – 191 in any subvolume tree or in the root tree that is not right in itself:** it cannot be decoded; or its type is unknown or does not belong into this tree; or its key does not fit its type, or is outside the numbers of FORMAT 10, or the item does not fit the inode or subvolume that it belongs to, *if that one is there*. (Items of an inode that is missing name their blocks, and hide nothing: step 6.) For example: DIR_INDEX of an inode that is no folder, EXTENT_DATA of one that is, ROOT with another number than 4 and 16 – 255, DEFAULT_SUBVOL with another key than `(0, DEFAULT_SUBVOL, 0)`, RECEIVED or SALVAGE with a number that no subvolume item has. One wrong bit in the type makes such an item out of one that names blocks: a subvolume item and RECEIVED differ in one bit, EXTENT_DATA and DIR_INDEX too.

A subvolume that is being deleted (section 2) does not count: its blocks are no longer needed. These do not count either, because they cannot hide anything: an item EXTENT whose key cannot be right (the trees say all that it could); and an item SALVAGE or RECEIVED that cannot be decoded, if there is a subvolume item with this number that can; and `(0, DEFAULT_SUBVOL, 0)`; and an item `(subvol, CRYPT_ROOT, 0 … 8)` of an encrypted subvolume whose item can be decoded, whatever is in it. (A key slot of an unknown version or type is nothing wrong at all: `ENCRYPTION.md` 3. No other item of the root tree has such a key.) The question is asked anew after step 4.

**1. Reading, and stop conditions.** Everything is read once. Repair stops, and has written nothing, if

- a place of the ring cannot be *read* in both rings, or two good slots of the newest generation differ, or the volume trees of the newest slot are damaged. A commit on top of an older slot would destroy the newest one;
- the pool cannot be opened by the rules of `POOLS.md` 5;
- there is an unknown `incompat` or `ro_compat` feature, or an unknown record of class 1 or 2 (with an unknown `compat` feature it works: `COMPATIBILITY.md` 6);
- a node of a volume tree is damaged, the root item of the checksum tree cannot be decoded, extent items overlap, a group item is wrong (place, length, overlap, chunk), or the extent, group or device tree has an item of a type that does not belong there, also one of 192 – 254: it can have been an extent item. In the checksum tree such an item counts as one that cannot be decoded;
- a node of a plain subvolume is damaged, and `--salvage` was not given. Without the lost items, every name and count that depends on them would look wrong and would be "corrected". One that is being deleted does not stop it.

An encrypted subvolume that is locked, or unlocked with a damaged node, is **unreadable**. It does not stop repair, but the rules of `ENCRYPTION.md` 12 hold for all steps. The same for one whose subvolume item was lost.
**Flags that are wrong are seen through here already,** so that all steps see the right tree, and are corrected in step 5:

- **a root pointer that leads to nothing** although the root node is there: the extent item of a node has its block, generation, CRC and level too. If the pointer agrees with one of these items in all of them but one, and that node is right and a root of this subvolume (for an encrypted one: with the tag of the pointer), this is the root. Plain repair does this too, and nothing is lost;
- the kind of a root pointer, if its block is not 0: the node says what it is. If everything else that FORMAT 5 asks of a root node is right (also: owner, no limits, not of a tag tree), the kind is 1 for `NXFN`, and 2 for `NXFE` if the tag in the pointer is the one in the node too. (So this item is not one that "cannot be decoded" because of an unknown kind.) This comes first;
- the state, as in section 2;
- an encrypted subvolume with the root pointer of kind 2, not 0, and a wrong flag 1, 2, 3, `state` or `crypt_root`: if the key was given, the header and the slots with its number are used, and if the tag in the subvolume item proves the root node, it is unlocked and read like any other;
- one sign alone on a plain subvolume: the root pointer has kind 1 and its node is a good plain one, and *only one* of these three speaks for encryption: flag 3, `crypt_root`, items CRYPT_ROOT with its number. It is plain. (An encrypted one would have to have lost three things at once.) Such items CRYPT_ROOT are then not right in themselves: one wrong bit makes one out of an item SALVAGE.
- **the type of an inode** (bits 12 – 15 of `mode`), if it is none of the seven, or does not fit the items or fields of the inode, or is not what its names say: if there is at least one name of it in a folder, all its names there, in both directory items, say the same other type (each of them has the byte `type`), and *with this type* the inode, its fields and all its items are right, then this one counts. The root folder is always a folder. Step 6 writes it, with a line; if the inode is right with its own type and the names do not agree, a wrong name gets the type of the inode there. (One wrong bit makes a socket out of a file. Without this rule the file would lose all its data in a salvage, although every part of it is there.)

If ring A has no good slot but can be read, repair goes on from ring B, says that newer commits may have been lost, and its first commit writes both rings.

**Labels.** If none of this stopped it, repair first writes each of the three copies of the label that is bad, or differs from the one that counts, from the good one (FORMAT 2), and flushes. A read-write mount does the same, but there is none if ring A is lost too.

**2. Which blocks are in use.** *First one commit*, before which nothing is allocated, with the bitmaps, the counters of groups and slot, and the heights. It changes the group tree and the slot, nothing else, so it needs no more room than the nodes of the group tree. After it every block in use has the bit 1 on the disk, also one without an extent item, or lies in a group that stays closed; so all that follows can be done in small steps, each a commit if room is short (`SPACE.md` 5):

- In use are: blocks outside the data region, bitmaps, the blocks of record 3; what an extent item covers, also one that cannot be decoded (its key says where); all nodes of all trees; all blocks that files and attributes map; for unreadable encrypted subvolumes what `ENCRYPTION.md` 12 lists; and while the view is incomplete, every block whose bit is set in a bitmap block that can be read.
- The bitmaps are computed from this, and written to the copies that do not count; the blocks for this commit come from them.
- *Then in steps:* `fill` and the joining rule in the volume trees; the missing extent items (next point); `fill` in the subvolume and tag trees, last, because copying a node needs its extent item.
- **A node or mapping without an extent item** gets one if it is certain: inside the data region and one group, no overlap with an item, a node or another such mapping that is not equal, in RAID-Z whole rows. Count: as in section 2. Owner: from the tree that uses it. Generation, level and CRC of a node: from the pointer to it. **Generation of data: the smallest one of all its mappings.** (A smaller number only forbids writing in place. The generation of the repair would allow it, and two snapshots could write into the same preallocated block.)
- **A data item that is shorter than what is mapped there** (and the only one there, in a complete view) gets the length that its mappings and itself have together, under the conditions of the line above. All else stays as in the third part of this step. Without this the file could be read, but its space would never come back after its deletion.
- **An item EXTENT whose key cannot be right** (outside the data region, or not inside one group) says nothing of what is in use. It is removed before the missing items are made: who looks for the extent of a block takes the last item that begins at or before it, so a wrong one beside a right one would be found instead of it. While the view is incomplete, only one that begins in an extent that is known is removed; any other stays, and its first block keeps the bit 1, so that nothing gets an item beside it.
- **What is in use but gets no item keeps its bit 1 on the disk,** now and in every later step, and is reported. The items are class 2, those of nodes first; the ones of nodes may also use everything but `max(Wf, Wd)`, because without them it might be impossible to delete anything. If there is no room for some, the same is true for those that got none, and repair ends (after the leaks were given back, see above): copying a node without an item, or giving up a block of one, cannot be right. What has its items can still be deleted then, and gives the room for the next repair. So nothing is ever written over it, also after a power cut.
- **A lost bitmap block** (`SPACE.md` 2), **while the view is incomplete,** is written only if both of these are true, with the bits counted as there:
  1. in every *other* bitmap block of the group the bits are exactly those for which a reason was found, none missing and none too many;
  2. `used` of the group, less these bits, is the number of bits that were computed for the lost one (several lost ones: together).

  Else an extent item may be missing, and the group stays closed: the lost block, its CRC and its bits in `valid` and `written` stay as they are, and the report says why. (A bit too many or too few in a good bitmap block could make up for a missing extent item. Too many are normal when a lost block has come back with a member: blocks that were freed meanwhile have the bit 1 there.) The other bitmap blocks are put right as always: a missing bit is set, one without a reason stays (step 7). **`used` changes only by as many bits as change in them,** compared with what an unwritten one stands for, and by what is freed; but it is never written larger than the group has blocks in the data region, also if it was before. (At this limit condition 2 can only be true if every block of the lost part is in use, so nothing can go wrong by it.) So the next repair asks the same question. `used_blocks` in the slot is always the sum of the `used` of all groups.
- **A group in which no bitmap block is lost:** if its bits fitted its `used` before (`SPACE.md` 2), `used` follows the bits. If not, and the view is incomplete, `used` stays as it is, at most the number of blocks that the group has in the data region (so `used_blocks` in the slot is always in its range), and the group is open again only if the corrected bits fit it: a block that lost its bit *and* its extent item shows only in this number.

**3. Extent items.**

- *Owners:* if a readable tree uses an extent whose item does not fit, the tree is right.
  - A node of a plain tree: kind 1, and the owner that the **header of the node** names, which can be another plain subvolume, also one that was deleted long ago (snapshots share nodes). Level, generation and CRC as in the pointer. Flags: only bit 1 of the three known ones.
  - Data of a plain tree: kind 2. If the item had another kind, or names a subvolume that counts as encrypted, or a subvolume, inode or offset that cannot be (a number that none can have, an offset that is not a whole block or is above 2^63), the owner becomes the subvolume, inode and offset that were found; the number of another plain one stays: it was the first creator. If its generation is larger than the smallest one of all its mappings, it becomes that one (it is never raised). Flags: bit 0 set, bit 1 not, bit 2 if its mappings are LZ4.
  - An encrypted tree: the same, but kind 1 for nodes and 3 for data always with its own number.

  If the item names a tree that cannot be read (a subvolume, or one of 16 – 255) and no readable tree uses the extent, it is left alone and reported. If a block is mapped as data *and* is a node, nothing is changed, and nothing of it is freed. An extent item that covers only nodes of volume trees or bitmaps is removed, and the bits stay 1: these have no items (FORMAT 7).
- *An item EXTENT that cannot be decoded,* if the view is complete, is made again with the same key, as in step 2, if what the trees have there lies inside it and is of one kind. If it has no reference, it is removed in step 7.
- *Counts that are too low* are raised only with `--raise-refcounts` or `--salvage`, because this can hide a block that was given out twice. **Without it repair ends here,** with a report: copying a node or finishing a deletion would free something that is still used. It says that a read-write mount would do the same, and which option to use.

**4. What was asked for, and numbers.** First what `--drop-tree` names (3.1), and in the same commit `next_subvol_id` is raised above every number in use. Then, before anything new is made, the same for `next_ino` of each subvolume that can be read (or in `CRYPT_META`), and `next index` of each folder; no number goes over the end of its range (FORMAT 10); a number outside of it is damage and not in use. If one reaches its end, the report says that nothing new can be made there. If one of these three stands outside of its range (one wrong bit), its item is *not* one that cannot be decoded: everything there can be read, only nothing new is made until repair has set it to one above the largest number in use. A number of a subvolume is in use if any item of the root tree has it, or any extent item or node as its owner (also of one that was deleted long ago). `last_snapshot` is raised as in section 2, with the same reason: it says which preallocated blocks may be written in place. In the same way, a field of a subvolume item that is outside of its range and hides nothing gets a value that is possible: `subvolume-NUMBER` for a name that is none; for the number of birth the nearest possible one; 0 for the part of the creation time below a second, for the parent and for `pending_ino`; for `last_snapshot` the generation of the commit; flags 16 – 31 are cleared, as no feature explains them.
Then **salvage,** if it was asked for: section 4. Then it is asked anew whether the view is incomplete.

**5. Marks and unfinished work** (FORMAT 7.5).

- *A mark of an inode that is not there* is removed.
- *An inode is deleted* only if it has no links, no name leads to it (in either directory item, readable folder or not), it is not the root folder, and it is not a folder with entries. Otherwise it is alive: the mark then only means the data behind the end, and the number of links is put right in step 6. If a directory item in this subvolume cannot be decoded, marks of inodes without links stay, and this repair deletes none of them.
- If a file that is alive has nothing *written* behind its end, its mark is only removed: space that was preallocated there stays.
- *The flags of each subvolume* are made to agree with what was found in section 2 and step 1, each with a line: flags 1 and 2, `state`, for a living one the cursor (0), flag 3, `crypt_root`, the kind of the root pointer; a root pointer with block 0 becomes 40 bytes 0. The kind in a root item (`(4, ROOT, 0)` and others) is put right in the same way. Flag 3 and `crypt_root` are put right also without the key: *both are set* if the root pointer has kind 2 and there is an item CRYPT_ROOT with its number, or if it is being deleted, the block of the root pointer is 0, and it counts as encrypted (`ENCRYPTION.md` 12). (If it was a plain one in truth, whose tree is gone already, nothing goes wrong: no extent item names it as an encrypted one.) *Both are taken away* if step 1 found that it is plain. In the item of an encrypted one, `next_ino`, `pending_ino` and `dir_hash_key` become 0.
- *A subvolume* is deleted only if it is being deleted (section 2). One that was receiving gets flag 1 and `DELE` instead.
- *An item SALVAGE* of a subvolume that has no damaged node and no item that is not right in itself is taken away (section 4).
- What is left of an encrypted subvolume that is being deleted (`ENCRYPTION.md` 10: items that had to stay) is removed here if the view is complete and no tree refers to it, whatever the header of the block says.
- A plain subvolume that is being deleted and has a damaged node: everything else in it is given back, as at a mount (FORMAT 7.5). What only the damaged node named is then a leak, for step 7.
- Then the work is done. What is damaged is passed over, keeps its space and its mark, and is tried again at the next mount.

**6. Files,** for each subvolume that can be read and is not being deleted. Read-only snapshots too.

- Items with object 0 are never "items of a missing inode".
- The type of an inode is corrected, if step 1 found it wrong.
- **An inode that is missing, but has items** (other than a mark), is damage that no power cut can leave: the inode item always goes last. *Without `--salvage`* its items, its data and the names that lead to it stay as they are; the report names it, with the names, the amount of data, and this option. *With `--salvage`* they are removed, also those of unknown types 192 – 254 and also in an unlocked encrypted subvolume; the data goes in step 7. If a missing folder has a name of an inode without links, that one is not a deleted one: it gets its links back before the name goes, and is moved to `/lost+found`. But if one of its items is not right in itself, that can be the inode item with a wrong type: then all of it stays also with this option. (In a plain subvolume salvage has left such an item out before.)
- An inode whose own item cannot be decoded is there: it, its items, the names that lead to it and what is in it stay as they are.
- A name whose inode is missing and has no items at all is removed, with a line in the report.
- *One of the two directory items is missing:* made again from the other one, if the reference back confirms it, the index is free, and, for a folder, this makes no circle and no second name. (It has to look at all folders above, on every way up, if damage gave one of them two names.) Otherwise the half name stays, works, and **counts as a link**.
- *The reference back is missing,* and both directory items agree: it is made again. One that no folder knows is removed. The same name twice in one folder: the entry that a search finds stays.
- With `--salvage` one of the three places alone is enough to make the name again, also the reference back, if its folder is there, the name and the index are free in it, and a folder gets no circle and no second name by it; a half name whose place another one has taken is removed.
- With `--salvage`, *two of the three places agree and the third says something else* about the same name or the same number of this folder: the third is wrong. It goes, with a line, and is made again from the two. Two that agree never give way to a single one. A name that has to go and has no other in its place is a loss, and the report names it.
- *Two items contradict each other* and nothing decides: both stay, and it is reported.
- *An inode without a name:* with links, or a folder with entries: it goes to `/lost+found`, with its number as name and mode as before. Without links: it was deleted; it gets a mark.
- *A circle of folders* that nothing leads to: the one with the lowest number loses its name in the circle and goes to `/lost+found`. The report has the old name.
- `/lost+found` is made with mode 0700 if it is not there. If something else has this name: `lost+found.1` and so on. If the root folder cannot be read or cannot take an entry, nothing is moved, and it is reported.
- A missing root folder is made again, also without `--salvage`, and its entries are in it as before: owner root, mode 0700, with a line that says so.
- An attribute in the item of another hash that a search does not find, because an item before it lost its flag or is gone (`NAMESPACE.md` 3), is put into its chain again like a new one. If a search finds another one with this name, that one counts, as for every reader; the hidden one goes, with a line.
- An item DIR_HASH or XATTR without entries and without the flag is removed.
- The size of a link, or of a file whose content is in the tree, is set to the length of the content if it is another one, with a line.
- Flags 32 – 63 of an inode are cleared, with a line: no feature explains them.
- Then the numbers: links, attributes, mapped blocks. A number that depends on an item that cannot be decoded stays. The number of links is never lowered while there is an item that may hold a name and cannot be read. If there are fewer attributes than the inode says, or fewer blocks, that is a loss and has a line.
- A symbolic link without a target is removed, with a line.
- Written data behind the end of a file gets a mark.

Then step 5 is done again for the marks made here.

**7. Leaks.** What they held is told first, with the inode that wrote it, unless that one was deleted: after the first commit this can no longer be determined. Then extent items without any reference are removed, those that need the least room first, also those whose key cannot be right; so is an item SALVAGE that cannot be decoded; and counts that are too high are lowered to the number that was found. Bits without a reason are cleared. (In RAID-Z an item that is not made of whole rows is only reported.) A lost bitmap block that step 2 had to leave is computed and written, with `used`, and its group is open again. **None of this while the view is incomplete.** (If step 4 has made the view complete, all of it is done in this same repair.)

**8. Checksums and tags.**

- One of a block that lies in no data extent item and that no mapping covers is removed; while the view is incomplete, only if the bit of the block is 0. So is one of a block that is mapped as preallocated only, and one of a block that no mapping covers and of which there is no good copy. The last two only if the view is complete: an unknown tree has extent items for its data (`COMPATIBILITY.md` 5), and its checksums stay.
- **Tags,** in each encrypted subvolume that is unlocked and is not being deleted, in the same way: one of a block that lies in no data extent item of this subvolume, and that no mapping of it covers, is removed (while the view is incomplete, only if the bit of the block is 0); so is one of a block that is mapped as preallocated only.
- An item that cannot be decoded has no checksums or tags (FORMAT 7.4). It is removed if the view is complete.
- A written block without checksum, plain: only with `--trust-data`, and only if every copy is there, can be read, and all are the same; in RAID-Z also the parity must fit. The report lists these blocks with their files, because it is unknown whether they are right.
- In an unlocked encrypted subvolume the tag decides: a checksum is computed from a copy that the tag proves, also if the other copies differ. Without a tag there is no checksum: that would hide the loss.

**9. The rest of the slot:** use counts of features, flag 2, flag 5 of a subvolume with something in it that the flag forbids, or on a volume with an `incompat` feature that is not local (it is taken away, with a line; the files stay as they are; together with flag 3 only flag 5 goes), and `DEFAULT_SUBVOL`: if it names no plain living subvolume, it becomes 256, or if that one does not exist, the lowest living plain one, with a line.

**10. `check` runs again;** the exit code is that of this check, or "lost" if anything was lost.

**A read-only subvolume, snapshot or received, in which something changes that can be seen** (names, contents, data accepted with `--trust-data`) gets a new `subvol_uuid` and loses its RECEIVED item *in the same commit* as the first such change. So no incremental send starts from it. A repair that changes nothing in it leaves both: else the next send would have to be a full one.

**What the new format makes unnecessary:** changing labels when the volume changes; free space listed twice; checksum items that overlap.

### 3.1 Items that are not right in themselves

The table says it for those that cannot be decoded; one that can, but is in the wrong place (section 3), is treated like "any other type". Each of them makes the view incomplete, with the exceptions in section 3. **Where the line is.** An item is not right in itself if it cannot be understood, or if following it would lead to wrong blocks or a wrong place. A field outside of its range that hides nothing does not make it so: nanoseconds, counters, next numbers, the device number, the generations in an inode, the name of a subvolume. Such a field has a line in the report, and the item is used and is copied by a salvage. (Otherwise one wrong bit in a time would cost the file.) Plain repair corrects those of an inode, also of the root folder: a generation or `last_txn` that cannot be becomes the other one or that of the newest commit, a device number loses what is above 32 bits. **The same for the generation in the mapping of a file,** if all else in the item is right: the data can be read, so nothing is given up for it. It becomes that of the newest commit; then a send never takes the data for older than it is. (What may be written in place depends on the extent item, FORMAT 7.1, and that one stays.)

Without `--salvage`:

| Item | Stays as it is |
|---|---|
| INODE | the inode, its items, data, names, entries |
| DIR_HASH, DIR_INDEX, INODE_REF, INODE_EXTREF | the item. No inode of this subvolume without a name is deleted, or moved to `/lost+found` |
| EXTENT_DATA, XATTR | the item; reading, writing or cutting there fails, deleting the file works as far as the item allows. The view is incomplete |
| EXTENT | as long as the view is incomplete: the item, and its blocks, which the key names, stay in use. Else it is made again (step 3) or removed (step 7) |
| SALVAGE | the item, until step 7 may remove it |
| any other type 1 – 191 in a subvolume | the item, and the inode with its data. The view is incomplete |
| any other type 1 – 191 in the root tree | the item: it can have been the item of a subvolume. The view is incomplete |
| SUBVOL, ROOT of a tree 16 – 255 | the item, and everything that only its tree could name: the view is incomplete. The number of the subvolume counts as in use |
| CRYPT_ROOT | the item, a slot that opens nothing. `--drop-tree` does not remove it either as long as the encrypted subvolume is there: it can be a slot of a later version. The user can take the slot away |
| RECEIVED | the item. The subvolume counts as not received, so no difference is applied on top of it |
| DEFAULT_SUBVOL | it is written again: step 9 |
| CHUNK, GROUP | repair stops (step 1) |
| CRYPT_META | the subvolume counts as unreadable |
| CSUM, CRYPT_TAG | FORMAT 7.4 |

**With `--salvage`** a plain subvolume that has *any* item of a type 1 – 191 that is not right in itself is salvaged like one with a damaged node (section 4), also if all its nodes are good. The item is not copied and counts as lost, and the report says what went with it. Otherwise such an item could never be removed, and the view would remain incomplete permanently. An item of an unknown type 192 – 254 is copied as it is (`COMPATIBILITY.md` 5).

**What only the user can decide.** (After a salvage repair asks again which traces of a lost encrypted subvolume there are: now all trees can be read, and an extent item with a wrong owner has a user.) An item in the root tree that is not right in itself (section 3), and the traces of a lost encrypted subvolume (`ENCRYPTION.md` 12), can stand for a whole tree. No option that is meant for something else gives it up. Repair names each one with its number, and says what waits for it: leaks, and groups that are closed. `nxfs repair --drop-tree=NUMBER` gives it up, in step 4: all items of the root tree with this number that are not right in themselves are removed. **If an item SUBVOL or ROOT with this number is left then, its tree lives on:** this option never touches a tree that can be found. Only one whose state is undecided (section 2) becomes one that is being deleted, with the same commit as if the user had deleted it (FORMAT 7.1); so this is possible also if the volume cannot be mounted for writing. If none is left, and the number is 256 … 2^47 − 1, a subvolume that is being deleted takes the place: flag 1, `DELE`, root pointer 0, flag 3 and `crypt_root` = the number if there are traces of encryption (else both 0), the name `dropped-NUMBER` (with something behind it if the name is taken). The rest is as for every subvolume that is being deleted, also after a power cut; what only this tree could name is a leak then. (Kind 1 items of its number that belong to nodes which a snapshot shares are safe: `ENCRYPTION.md` 10.)

## 4. Salvage

Steps 1 – 3 come first, for the whole volume: so the bitmaps are right, and no count is too low. (In a subvolume with lost nodes a count can only be found too *high* now, and nothing is lowered while one is damaged.)

For each plain subvolume *that is not being deleted* (section 2) and has a damaged node, or an item of a type 1 – 191 that is not right in itself (section 3.1):

0. If its root cannot be read, not even through its children (4.1), but there is a readable node that nothing names, without limits, of this subvolume or one that it comes from, then this may be the root. The subvolume counts as one that cannot be read: it is left alone, no leak that may be its is freed, and the report names the node. (Else it would become empty, and all that hangs on this node would be freed.)
1. `next_ino` is raised above every number in use. The commit that makes the item SALVAGE (2) also raises `last_snapshot` of the subvolume to its own generation. (From then on both trees map the same preallocated blocks. Without this, use of the volume after a power cut would write into them in place, with checksums, and the new tree would still call them preallocated.) Then all items of the leaves that can be read, and that are right in themselves, or of an unknown type 192 – 254, are copied into a new tree of the same subvolume, in the order of keys, in many commits. Each commit also adds the references to the data. So after every commit no count is too low for both trees together.
2. While this goes on, the root tree has the item `(subvol, SALVAGE, 0)`, 88 bytes: `pointer to the new tree 40 | pointer to the old tree 40 | number of items copied u64` (the number is for the user only). The old tree is the one that the subvolume item has. The nodes of the new tree have the subvolume as owner and extent items like all others. The largest height in the slot counts it too.
3. **What was in the lost ranges** of a *regular file* whose inode was found becomes a **lost extent** (section 5): for a damaged node from the beginning of its range, for an item *of any type* of this file that is not right in itself from the offset in its key, if that lies before the end of the file, rounded down to a block, to the next EXTENT_DATA of the same inode or the end of the file (rounded up to a block), but for what other extents cover. Not needed if it is known that nothing is missing: all `mapped blocks` were found, and the file cannot have been inline (empty, or larger than an inline file can be, or with a block).
4. **The new tree is put in order before anybody can see it.** First `next index` of each folder in it is raised above every number in use; then step 6 of section 3 is done in it, also for a missing root folder, but not the step 5 at its end: its marks stay. A new inode, like `/lost+found`, takes its number from `next_ino` in the subvolume item, which goes up in the same commit. What is taken out of the new tree gives its references back at once, in pieces, as below; nothing is freed by that, because the old tree has its own. Directory items and references back are made anew from each other. A name that none of the others proves is lost, with a line; an inode without a name then goes to `/lost+found`.
5. The report is made by comparing the old tree with the new one, and given out.
6. **One commit** puts the new tree into the subvolume item, sets `pending_ino` to 0 if the new tree does not have this inode, sets flag 4 if there are marks or `pending_ino` is not 0, gives a read-only subvolume its new identity (end of section 3), sets flag 2 of the slot, *removes the item SALVAGE*, **and makes a new subvolume that is being deleted** (flag 1, `DELE`, cursor 0, a number of its own, no parent, the name `salvaged-NUMBER` with the old number, and something behind it if the name is taken), **with the old tree as its root pointer.**
   So the old tree is given back like every deleted subvolume (FORMAT 7.5), also after a power cut and also while the view is incomplete, and only what its damaged nodes named is a leak. (If all of it were a leak, every block that both trees have would keep a count that is too high as long as a neighbour is locked, and deleting the salvaged files would free nothing.) Steps 5 – 10 of section 3 follow for the whole volume.

So the subvolume is the old one or the finished new one, never something in between, and no loss goes unnoticed: if the power fails before 6, the next salvage goes on and makes the whole report again; after it, the report has been given out.

**When salvage finds an item SALVAGE:**

- the pointer to the old tree is 0: the new tree was being taken away. That is finished first, and then it begins again;
- it is that of the subvolume: if all nodes of the new tree can be read, go on behind its last key, else it is taken away, and it begins again. (If step 4 had begun, everything had been copied. What it removed at the end is copied and removed again.)
- it is another one (the subvolume was used in between): the old pointer is only compared, never followed. The new tree is taken away, and it begins again;
- the item cannot be decoded: it is removed, and it begins again.

**Taking a new tree away.** The first commit sets the pointer to the *old* tree in the item SALVAGE to 0; the subvolume item still has it. (Otherwise a salvage after a power cut would go on behind the last key of a tree whose last item has lost a part already, for example some runs of a long attribute.) Then it goes from its end, one item in a step, of a long attribute value one run: each reference is given back as when a file is deleted, in pieces of 256 blocks (`SPACE.md` 5, class 3). Because no count is too low, nothing is freed that is still used elsewhere; a count that was too high before leaves a leak, no more. If a node of the new tree is damaged, only the item is removed; what it held is a leak.

**The item outside of a salvage:**

- A read-write mount leaves it alone. Plain `repair` counts its new tree like a living one, and takes it away if the subvolume has no damaged node and no item that is not right in itself any more. A damaged node in the new tree does not stop repair.
- Deleting the subvolume: before the cursor moves, the new tree is taken away and the item removed.
- Every program that writes to a v1 volume must know this item: it is part of the first version. (Its number is in the range that otherwise needs a feature.)

**What the report says** (a line for each, exit code "lost"):

- files whose inode is lost, with name and folder, as far as directory items or references back tell; else with number and amount of data;
- files with lost extents: path, range, how many blocks had data, if that is known;
- symbolic links without target, numbers of lost attributes, a lost root folder;
- where a lost range can have held files *together with* everything that names them: "may have held inodes A to B".

Further:

- Snapshots that share a damaged node each get a tree of their own.
- If there is not enough space, the new tree is taken away again, and the volume is as before.
- A subvolume whose top node is lost becomes an empty one with a new root folder, with a line that says so.
- Damaged **volume trees** are not salvaged in this version. The bitmaps are the exception (section 3). The extent, group and checksum tree could be built again from what refers to them, if all subvolume trees can be read. The format has everything that is needed for it: that is a change of the tool, not of the format.
- An **encrypted** subvolume cannot be salvaged in this version, also if it is unlocked (`ENCRYPTION.md` 12).

### 4.1 A damaged inner node is built again

An inner node of a plain subvolume holds nothing that is not written elsewhere too. Its children have their limits in their own headers, and their extent items have owner, level, generation and CRC: that is everything in a pointer but `fill`, which follows from the child. The pointer to the damaged node has its CRC and, if it is not a root, `fill`, and so the number of its children. This is done before anything is given up as lost, from the highest level down, and again from the beginning after each node that was built:

1. All trees are walked. **Unnamed** is a node of a plain subvolume whose extent item counts more references than there are pointers in all nodes that can be read (unnamed ones, from the top, too).
2. The children of damaged node `D` (level `L`) are the unnamed nodes of level `L - 1` with a generation not above that of `D`, and limits inside those that its parents give `D`. Of two with keys in common only the newer one is taken in step 3.
3. **Proof.** From them, and the owner, generation and limits of `D`, the bytes of `D` are put together. Tried are, where limits in a header are narrower than what a parent gives (a neighbour was removed), both keys that are possible; and if one child is missing, the unnamed nodes of level `L - 1` that cannot be read, in each gap, with every `fill`. (No more than 64 tries, each a node, a gap and a pair of limits: else 32 bits prove too little.) If the CRC is the one in the pointer to `D`, these are the bytes that stood there. **They are written where they stood**, if the extent item of `D` agrees with the pointer: that changes nothing on the volume but the damaged block, like a good copy from a mirror. A power cut there does no harm. Plain `repair` does this too: nothing is lost and nothing is guessed. A node is written only once in a repair: if it is still damaged after it, its place is bad. If the block cannot be flushed, the volume must be mounted anew before anything else is written.
4. **Without proof** (as a rule: several children next to each other are damaged too, and the key between them is unknown) `D` is not written. With `--salvage` a stand-in is read in its place until repair ends, from memory only, and the subvolume gets a new tree as above. Where a child is missing, the keys in *all* gaps are lost ones; in a root each gap is one. This is done only if there is no doubt whose children they are:
   - every tree is known, no damaged node hides behind one that is being deleted, every item in the extent tree can be decoded, no unnamed node of level `L` is unreadable, and no other damaged node of level `L` has keys in common with `D`;
   - no two children have keys in common, each has exactly one reference too many, and one with another owner than `D` belongs to a subvolume that the owner of `D` comes from (its parent, the parent of that one, and so on), with a generation not above the one in which the snapshot was taken, the smallest one on this way; if one of them was deleted long ago, any other owner can be one, up to the smallest generation that is known;
   - children are missing exactly as many as unnamed nodes of level `L - 1` cannot be read, for all damaged nodes of level `L` together; and there is a gap if one is missing;
   - `D` is a root, or the number of its children is known; for a root it is unknown. Then there is a gap if an unnamed node of level `L - 1` cannot be read; and if there is a gap, every unnamed node of level `L - 1` that can be read is a child.

   A line says that nothing proves that what was found is all of the newest state and nothing else: for every root, if a proof would have been possible (at most one child is missing) and there was none, and if the owner of a child is not known. (An older node from an earlier accident can stand there.)

   Else the keys of `D` are lost, as for a leaf.

Encrypted subvolumes have no part in this: neither limits nor pointers can be seen there without the key, and the tag in the pointer cannot be made again. Nor have volume trees, whose nodes have no extent items.

## 5. Lost extents

A file extent item of kind 3 (FORMAT 7.7) records that this range contained data, or possibly a hole, that can no longer be determined. It has no disk blocks. It begins at a block, its length is a positive multiple of 4096, and it never reaches behind the end of the file (rounded up to a block), unless the file has a mark: then it goes with the rest behind the end (FORMAT 7.5). `mapped blocks` does not count it, neither when it is made nor when it goes.

**The rule: lost data is never shown as zeros or as good data.** A block of it goes only as a whole.

| Call | On lost blocks |
|---|---|
| read, also in a boot loader | I/O error for the whole call. A frontend may read what comes before in smaller pieces, but never returns fewer bytes without an error: a page cache would take the rest for zeros |
| write of a whole block | replaces it. "Whole" means all bytes of the block that lie before the end of the file: so writing all of a small file anew works, and the result may be inline |
| write of a part of a block; appending inside a lost last block | I/O error, nothing changed |
| truncate | whole blocks behind the new end go. If the new end is inside a lost block, that block stays lost; it is not filled with zeros |
| making a file longer | the lost last block stays lost |
| punch a hole, write zeros (`ZERO_RANGE`) | whole blocks are replaced. If the range has a part of a lost block ("whole" as for a write): I/O error, nothing changed |
| preallocate | passes over it, as over data |
| `SEEK_DATA`, `SEEK_HOLE` | counts as data |
| clone from it, `copy_file_range` | what comes before is done, and the call returns how much that was; if nothing comes before: I/O error, nothing changed |
| send | I/O error: no stream is preferable to one with an unreported gap |
| clone onto it | like a write |
| snapshot | an item like any other. There is no extent item and no count for it |
| cut in the middle | two items: an insertion (`SPACE.md` 5, class 2) |

`check` lists each one with its file as "lost data", which is damage, until the file is written again or deleted. `repair` leaves it alone.

If there is no room for these items, the salvage ends and changes nothing: a new tree in which a lost range is a hole never takes the place of the old one.

A separate kind is used, rather than blocks with a deliberately wrong checksum, because it needs no space, has no limit, and is not reported as a new error by every scrub.

## 6. Tests

1. For each rule in section 2: a volume that breaks it, made by changing items and correcting every CRC above. `check` must name it. For each sentence in section 3: a volume that needs it, and one where it must *not* act.
2. Random changes of items, pointers and counters: `repair` never panics, never frees or writes over a block that something uses, and a second repair finds nothing to do.
3. Each node of a volume damaged in turn, salvage, then: every file that had nothing in this node is complete, and every other one is named.
4. Power cut at each write of repair and salvage, then again; the same with a volume used in between. The report of the last run has every loss.
5. Salvage on a full volume, with 0 and more snapshots; no count is too low after any commit (section 4, 1).
6. Read errors that come and go: nothing is given up.
7. Lost extents: each call of the table, on the first, a middle and the last block, aligned and not.
8. All of it with a locked encrypted subvolume on the volume, among them a salvage, after which all salvaged files are deleted and their space is free; and with one that is being deleted and has data in a group whose bitmap was lost.
9. For each thing that makes the view incomplete (section 3), alone and in pairs, among them a flag 1 that damage has set on a locked subvolume and an unknown kind in each item: repair, use the volume, repair again. No block of the thing that could not be read is freed or written over. The same with a lost bitmap block, of which the group item says a different `used`: after any number of repairs the group is still closed; also if a bit is missing in one of its good bitmap blocks, or there is one too many, or a member has come back with an old one.
10. An item of each type that cannot be decoded, or is in the wrong place, although its node is good, plain repair and `--salvage`: after the salvage the view is complete, and the report names what was lost.
11. Power cut at each write of a salvage, also while it puts the new tree in order and while it takes it away; then a read-write mount with some work, and salvage again: the subvolume is the old one or the finished one at every moment.
12. A deletion without the key in which an item has to stay (first, middle, last, several), power cut at each write, mounted again and repaired in between: no item is forgotten, and none of its blocks is freed.
13. Labels: each pair of copies damaged, repair, read-write mount. Everything that only the user can give up (section 3.1), given up with `--drop-tree`: afterwards the view is complete, and a second repair finds nothing; also for the number of a plain subvolume that was deleted while a snapshot of it lives on.
14. A receive that was cut off at each write, then repair without a mount before: nothing is left of it.
15. A volume with files without a name and no room for a `/lost+found`: after repair, after a mount and after a second repair all of them are still there. A volume with `free` = `R2` and with `free` = `Wd`: one bitmap block lost; 100,000 leaked blocks; 5000 missing extent items; each alone and all together. Repair ends, the group is open, the leaks are free, and afterwards everything can be deleted. (The missing items of data alone do not fit without leaks: then repair says so, and after the deletion of a whole file it comes to its end.) Power cut at each write.
16. A power cut in a salvage, then writing into the preallocated files of the old tree, deleting them, and salvage again: `check` finds nothing.
17. The type of each item changed into each other number: 1 – 191 in the root tree and in subvolume trees, 1 – 254 in the extent, group, device and checksum tree. Nothing that it named is freed, and `--salvage` or `--drop-tree` makes the view complete again.
18. Each single wrong bit in the type of an inode (`mode`) and in the type byte of an INODE item: plain repair corrects the first and loses nothing with the second. Each single wrong bit in the flags, `state`, `crypt_root` and the kind of the root pointer of a plain and of an encrypted subvolume, living and being deleted: nothing is freed that is used, repair makes it right again, and a deletion that the user begins comes to its end.
19. Each inner node damaged in turn, and all of one level: plain repair writes the same bytes again, and nothing is lost. An inner node with one of its children, with several next to each other, a root; on volumes with snapshots, deletions and files that were written again, damage in random runs of blocks: every file has its newest content or is named, and nothing that was deleted comes back. An old leaf with the keys of a damaged one, left behind as a leak: it is never taken without a word.
20. Each single bit of flags, `state`, root pointer kind and `crypt_root` in the item of a living, a read-only, a deleted, a receiving and an encrypted subvolume, wrong with a right CRC, then a mount, then repair with and without the key: no living subvolume is lost, no deletion is taken back, and with the key everything is as before.
21. Each single wrong bit in each of the three places of the name of a file and of a folder, with a right CRC, then `--salvage`: the name is there as before, and `check` finds nothing.
22. Each single wrong bit in the root pointer of a subvolume, plain repair and `--salvage`: every file is there, and nothing that is used is freed.
