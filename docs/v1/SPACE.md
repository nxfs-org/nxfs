# Free space management and full volumes

Status: implemented by the engine in this repository.

## 1. Objective

If every tree node has an entry in the extent tree and in a free-space tree, including the nodes of these two trees, then writing one entry
copies a node, which requires another entry, and so on. In a volume of small scattered extents, a small deletion can copy most of both trees. The size of a commit is then not known before it is made and can only be estimated.

This design avoids the problem: **before a call changes anything, the engine knows a true upper limit for the blocks that it needs, including the commit.** Then a commit never fails for lack of space.

## 2. Bitmaps

The volume is divided into **groups** of `G` = `group_blocks` (normally 1 GiB). On a single device with `N` = `total_blocks`, group `i` is `[i·G, min((i+1)·G, N))`: it goes to the end of the *volume*, not of the data region, and the length in its key says so. A last piece
with fewer than 1024 blocks in the data region has no group and stays unused. In a pool, each chunk is a group.
Example: `N` = 4096 gives one group with the key `(0, GROUP, 4096)`; 4015 of its blocks lie in the data region, 64 … 4078.

Each group has a **bitmap**: bit `b` of the bitmap, counted from the start of the group, bit 0 of byte 0 first, is 1 if the block must not be handed out. A block has 1 if

- it is outside the data region (labels, rings), or
- it is behind the end of its group, because the volume ends there or, in a pool, because the chunk is shorter than `group_blocks`, or
- it is part of a bitmap, or
- an extent item covers it, or
- it is a node of a volume tree, or
- it is one of the 17 blocks at an old end of a volume that has grown (record 3 of the slot, FORMAT 3.3).

All others have 0. The one exception: a block that something uses without a good extent item, after damage, keeps the bit 1 (`REPAIR.md` 3). `check` computes this from the trees and compares every bit.

**Storage.** `n = group_blocks / 32768` bitmap blocks (1 to 8), without a header; the same `n` for every group, also for a short one at the end and for a chunk that is shorter. Each exists twice: copy A of block `i` at `bitmap_start + i`, copy B at `bitmap_start + n + i`. The group item says which copy counts and has its CRC.
A commit writes the *other* copy and changes the group item. So:

- writing a bitmap needs no space;
- the last commit always has its bitmaps, whatever a power cut does to the new ones;
- a wrong or old copy on one device of a pool is recognised by the CRC, like a node.

`bitmap_start` lies in the group itself. For RAID-Z data groups it lies in a metadata group, because blocks there cannot be rewritten one by one.
The 2n blocks of a group are allocated when the group is made and never move.

A bitmap block that was never written (`written` bit 0; its CRC field is 0 and means nothing) has only the bits for blocks outside the data region or behind the end of the group, as large as volume and chunk are now, for the group's own bitmaps, and for the old ends of record 3. So formatting a large disk writes no bitmaps, except in the first group.

**Losing a bitmap.** Only the copy that counts holds the bitmap. The other one is that of an older commit, or a half-written new one: it is never used in its place, and nothing is lost if it is bad. **A bitmap block is *lost* if its copy that counts is good nowhere:** on a single device, if this one block is bad; in a pool, if it is bad on every member that can be read. If *one* bitmap block is lost, the whole group takes no new blocks until `nxfs repair` has computed this block again (the group is **closed**). Everything else goes on: whatever is freed or copied away there loses its extent item, and `used` goes down, as always, and the other bitmap blocks of the group are written as always. Only the bits in the lost block cannot be changed, so that space comes back with the repair. Its two copies, its CRC, and its bits in `valid` and `written` stay as they are. (So `used` is at any time the number that the new bitmap must have: `REPAIR.md` 3, step 2.) Data and reading are not affected.
A group is closed too if all its bitmap blocks are good, but together do not have as many bits set as `used` says. That can be so if a lost one is found again, for example on a member that comes back: blocks that were freed meanwhile still have the bit 1 there. **Counted** are, here and in `REPAIR.md` 3, only the bits of blocks that lie in the data region and inside the group, like in `used` (FORMAT 7.3); a bitmap block that was never written counts with the bits that it stands for. **Before a group gives its first block, the engine has read all its bitmap blocks and has counted,** and again after a member came back.
If a block is freed whose bit is 0 already, in a bitmap block that is not lost, that is damage: the group is closed, and `used` does not go down for it. (Otherwise the numbers would fit again some time later, and the group would open.)

## 3. Upper limit of a commit

Definitions. `h(T)` is the number of levels of tree `T`, `|T|` its number of nodes. A *change* is the insertion, removal or update of one item in a tree. **An update that makes an item longer counts as an insertion.** `R, X, C, V, G` are the root, extent, checksum, device and group tree, `S` a subvolume tree, `A` the tag tree of an encrypted subvolume.

**Lemma 1 (one tree).** `k` changes in tree `T`, `i` of them insertions, create at most

`L(T, k, i) = min(k·h(T), |T|) + i·(h(T) + 1)` new nodes.

*Reason:* each change copies the nodes on its path that this commit has not copied yet, at most `h(T)`, and none is copied twice. An insertion splits at most one node on each level into two (FORMAT 5: two items always fit into a node), and can add one level.
An empty node is removed from its parent, which is on the path. This copies nothing else, because the limits in a node only have to lie *inside* those of the parent. Joining two neighbours puts both into the one that is new already: it only reads the other. A tree that does not exist yet first gets an empty leaf (one node more), so `h(T) ≥ 1`. ∎

`|T|` of the volume trees is in the commit slot. For a subvolume or tag tree it is written nowhere, and counting would mean reading all of the tree. There `k·h(T)` takes the place of the minimum, which is never less; 0 if the tree does not exist yet, and `min(k, 1)` if its root is a leaf.

*Many insertions* can add more than one level. Two rules for every writer keep the limit right then too: **an inner node is split into parts with at least 8 children each, and neighbours are joined only if together they use at most 3000 bytes.** So a node made by a split or a join takes at least 8 more children before it is split again, and all nodes above the old root together are never more than the insertions.
A new root has two children and is split only when it would have 98 (in an encrypted tree 70). So `i` insertions add at most `e(i)` levels (`model/levels.py`; without the first rule it would be wrong):

| Levels `e(i)` | 1 | 2 | 3 | 4 |
|---|---|---|---|---|
| plain tree, up to … insertions | 96 | 768 | 6,144 | 49,152 |
| encrypted tree | 68 | 544 | 4,352 | 34,816 |

In general `e(0) = 0`, else the smallest `e ≥ 1` with `i ≤ 96 · 8^(e − 1)`, in an encrypted tree `68 · 8^(e − 1)`.

*A root with one child* (FORMAT 5) is not counted in `h(T)`: the first change goes through this child, which takes the place of the root, and the root is not copied. In a subvolume or tag tree this old root goes away beside the nodes on the path: one more removal in `X`. So `x` gets 1 more for each such tree that is changed and whose root has one child.

**The extent tree** has a joining rule (section 5) that must hold *everywhere*, so one join can cause others: when two inner nodes are joined, the last child of the left one and the first child of the right one become neighbours, and may have to be joined too, and so on down to the leaves. None of these needs to be new already.
A change touches one node on each level, and this node is joined with at most two neighbours. A join on level `l` (leaves are level 0) copies at most one more node on each of the `l` levels below, and the root has no neighbours. So in the extent tree one change copies at most

`J(h) = h + (h − 1)·(h − 2)` nodes (2, 5, 10, 17, 26 for heights 2 to 6; `model/join_limit.py`), and `L(X, k, i) = min(k·J(h(X)), |X|) + i·(h(X) + 1)`.

The **device tree** has the same rule and the same limit `J` (section 5). In the root, checksum and group tree such neighbours are not joined, and Lemma 1 holds as it stands.

**Joining in subvolume and tag trees.** Their nodes have extent items, so a neighbour that goes away is one more change in the extent tree. The engine joins there only with a neighbour that this commit has already copied, or counts the join in the contribution of the call: one removal in `X`, and if the neighbour is shared, one shared path more (section 4). Class 3 never does the second.

**Lemma 2 (no circle).** The changes in each tree are decided by changes in trees further left in this order: subvolume trees, extent, checksum, device, root, group. Tag trees are the only exception, and it ends after one round.
*Reason:* new and old nodes of subvolume trees, and data extents, cause changes in `X`. Freed data causes changes in `C` and in the tag tree. New and old nodes of a tag tree cause changes in `X`, but these are about nodes, not data, so they cause no more changes in `C` or a tag tree.
The pointer to a changed tag tree goes into the subvolume tree. **A call that can free or write encrypted data therefore copies the path to that item at once** (FORMAT 8), so no node is added later. New nodes of the volume trees cause no item anywhere, only bits. Root pointers cause changes in `R`; bits cause changes in `G`. ∎

**Lemma 3 (group tree).** The group tree creates at most `|G|` new nodes, plus what making a new group needs.
*Reason:* bits change group items, which are updates of the same length: no splits. Copying a group tree node changes bits and can so change more group items. But each node is copied at most once in a commit. ∎

`|G|` is small: 47 items fit in a leaf. With leaves that are half full, a 1 TiB volume has about 45 nodes and a 20 TiB volume 900.

**Limit of a commit.** Let a transaction have these pending changes, the second number of each pair being insertions: `x, xi` in the extent tree; `c, ci` in the checksum tree; `v, vi` in the device tree; `r, ri` in the root tree; `a, ai` in the tag tree of each encrypted subvolume. With `N = sum of L(A, a, ai)` over these,

`W = N + L(X, x + 2N, xi + N) + L(C, c, ci) + L(R, r, ri) + |G|`

is the largest number of metadata blocks that the commit allocates on top of the subvolume nodes and data, which are allocated already. In a pool the device tree has blocks of its own: `Wv = L(V, v, vi)`.
All of these numbers are known in memory at any time: the engine counts pending changes, the heights are in the pointers, and `|T|` is needed only where the slot has it (Lemma 1).

`c` is counted in items of the checksum tree. An item covers one *window* of 256 blocks (FORMAT 7.4), so a piece of `n` blocks changes at most `⌈n/256⌉ + 1` items, 17 for the largest extent, however it was written. Tags: windows of 64, at most 65.

**Before a call,** its own largest contribution is added to these numbers (section 4). It also allocates blocks itself: `F` new nodes of subvolume trees (section 4) and `D` new data blocks, as far as they come from the same class of blocks (section 5). So what must be there is

`need = W + F + D`, with `W` including the changes that these `F` nodes and `D` blocks cause.

If this is not covered by the free blocks, a running batch is committed first; if it still is not, the call fails with `NoSpace` and nothing has changed. A call that fails here
does not touch the batch before it.

**Debug and test builds** compare the real number of blocks with `W` at every commit and stop if it is larger. This turns an error in this specification into a test failure.

## 4. Largest contribution of a call

Cutting an extent, at either end, changes its key, because the length is in it. The item can then belong into the neighbouring leaf, and that can be full. **So a cut counts as one removal and one insertion** in `x` and `xi`; a cut in the middle as one removal and two insertions. The same is true for a file extent item whose *beginning* moves.

A call that changes `p` items in a subvolume tree and inserts `i` creates at most `F = L(S, p, i)` new nodes there. In the extent tree this means `F` insertions (new nodes) and at most `p·h(S)` removals (old nodes), 1 more if the root has one child (section 3).
If nodes on the paths are shared with a snapshot, the old node stays, and copying it adds one reference to each of its children: up to 97 for an inner node and, for a leaf, one for each file extent item (57 at most) or run of an attribute value (16 bytes each, 250 at most). So one shared path adds at most

`Q = (h(S) − 1)·97 + 250` changes in the extent tree, all of them updates.

If the subvolume was never the origin or the result of a snapshot (`last_snapshot` = 0, FORMAT 7.1), nothing is shared, and `Q = 0`.

| Call | Items changed `p` | Insertions `i` | More |
|---|---|---|---|
| create, mkdir | 6: inode, reference, two directory items, one more in a chain of equal hashes, parent inode | 5 | |
| symlink | 7: also the target | 6 | a long target: one data block, one insertion each in `X`, `C` and the tag tree |
| link | 6 | 4 | |
| unlink, rmdir | 6: inode, reference, two directory items, parent inode, the item for unfinished work | 1 for that item | see classes 2 and 3. An inode that still has empty items of a chain is not removed by the call but by the work after it |
| rename | 15: both parents, up to three names with their items, one more in a chain, references, the item for unfinished work | 5 | the replaced file as in unlink |
| exchange of two names | 18 | 6 | |
| write, one step | 2 + old pieces + new pieces | 2 + new pieces | data blocks; old pieces freed; checksum and tag items; the cuts in `X` |
| set-uid bits and `security.capability` go with a change of data (`NAMESPACE.md` 4) | 1 more | 0 | a value in extents: as in the line "attribute" |
| freeing a file; truncate to a multiple of 4096 with `pending_ino`: one step | 3 | 0 | extents freed: at least one, or a part of one, with its cut in `X` |
| truncate, all others: the first step | 4: inode, the mapping that is cut, a new one for the last block, the item for unfinished work | 2: the last two | *everything* that the cut mapping loses, up to 4095 blocks, because the work after it does not find what no mapping covers: one cut in `X`, 17 windows of checksums, 65 of tags; and one data block with its insertion in `X`, `C` and the tag tree. All of it in one commit: a shorter file whose last block still has old bytes behind the end would break `NAMESPACE.md` 2. If this is too much, the part behind the last block stays as a mapping of its own for the work after it: 5 items, 3 insertions, and the cut in `X` is one in the middle |
| punch, one step, whole blocks | 3; at the beginning or into the middle of a mapping 4 | 0; the same: 1 | extents freed, as above. An end that is not on a block boundary is a step of its own, one of *write* |
| preallocate, one step | 1 + new pieces | new pieces | one insertion in `X` for each; no checksums |
| `ZERO_RANGE` | | | one step is a step of punch or one of preallocate; an end inside a written block is a step of *write* |
| content of an inline file moves to a block (preallocate, `ZERO_RANGE`, clone, a write, a longer file) | | | a step of its own, one of *write*, or added to the call. It counts for every file that has such data, whether or not this session makes any |
| clone of a range, one step | 2 + old pieces + new pieces | 1 + new pieces | one update in `X` for each new piece; old pieces freed as in a write |
| mode, owner, times | 1 | 0 | |
| attribute set or removed | 4 | 2 | at most 32 old and 32 new runs: 64 changes in `X`, 128 windows of checksums, 134 of tags (32 runs with 256 blocks touch at most 67 windows of 64) |
| snapshot | 1 (the root node) + 2 in the root tree | 1 in the root tree | 97 or 250 more references. Nothing else: marks for unfinished work are in the tree itself |
| **every** call that changes a subvolume | | | one update in the root tree: the subvolume item |
| **every** call that changes checksums | | | one update in the root tree: `(4, ROOT, 0)`; an insertion if there is no checksum tree yet |
| encrypted subvolume: any call | 1 more | | the item with `next_ino` and the tag tree |
| new subvolume | one new node, the root | | its insertion in `X`; in the root tree 1 insertion, 2 – 10 for an encrypted one |
| add a key slot; set `DEFAULT_SUBVOL`; rename a subvolume | | | in the root tree one insertion (a longer name makes the item longer) |
| make a subvolume writable | | | in the root tree 2 changes: the item, and RECEIVED goes |
| receive | as the calls; `LINK` to a new inode 7, because its mark goes | 4 | at the end in the root tree 2 changes, one of them an insertion: RECEIVED |

A call that is made of several, like creating a file with its access lists in one transaction, adds them up.

These are the largest values. Before a call the engine uses the true heights and whether the subvolume can be shared at all.

**Long operations work in steps.** A write, truncate, punch, clone or preallocation over a long range looks first how many old pieces it meets and takes only as many blocks as fit into one commit, at least one piece. A partly done write returns the number of bytes done. No call has an unlimited contribution.

## 5. Floors

Free blocks are counted per class: **metadata** (mixed and metadata groups), **data** (mixed and data groups) and, in a pool, **system** (device tree only). In a pool only groups count that can be written now (`POOLS.md` 7): for class 3 also those on a member that is being removed. A group whose bitmap is lost counts with nothing.
All trees and bitmaps except the device tree are metadata. The floors below are about metadata blocks; data blocks have no floor in groups for data only.

`free` = blocks with bit 0 after the last commit, minus those allocated since. Blocks that are held back for older commits (FORMAT 8) count as free: they are given up when space is short.

**The joining rule.** The extent tree is the only tree that deletions can make larger: the items of copied nodes move to other places and can split full leaves there. A rule of the format limits that:

> After every change in the extent tree, a node and a neighbour **under the same parent** that together use at most 3000 bytes are joined. The same in the device tree of a pool.

So two neighbours always have more than 38 items together (or 73 children). How high a tree can get then follows from its number of items `I`:

| Height | 2 | 3 | 4 | 5 | 6 | 7 | 8 | 9 |
|---|---|---|---|---|---|---|---|---|
| needs at least … items | 39 | 1,406 | 50,618 | 1,822,250 | 65,601,002 | 2,361,636,074 | 85,018,898,666 | 3,060,680,351,978 |

`Hx(I)` is the largest height that `I` items allow; a root with one child is not counted here either. (The engine computes the table: a node with children that hold 1 and 73 entries in turn, `model/hmax.py`.) A well-filled tree can be two levels lower and grow by both *without a single item more*, so the present height is never used for a limit. The number of nodes is at most

`Xmax(I) = ⌊I/18⌋ + 2`.

*Reason:* `c` nodes under one parent hold at least `39·(c − 1)/2` items, so there are at most `2·I/39` leaves plus one for each parent; the parents are at most 1/37 of that, and so on. That the sum stays under the limit was computed exactly, not estimated, for the worst tree of each height up to 11 (`model/join_rule.py`): the number of nodes is never above `I/18 + 1.78`, and only height 2 comes close. (A root with one child, which has at least 73 children or 38 items then, is far below it.)
Splitting needs a full node (51) and joining at most 38, so a change cannot make the two alternate. The `fill` in the pointer (FORMAT 4) says whether a neighbour fits, so it is read only if it does. A neighbour that cannot be read is not joined; `|X|` can then be above `Xmax(I)` (`B` is 0 then, and `check` accepts it).

Every transaction belongs to one class. `need` is its limit, with its own new nodes and data (section 3).

| Class | Who | May start if |
|---|---|---|
| 1 | Everything that is not below | `free − need ≥ R1` |
| 2 | Work that gives space back, but may first use more than it gives: deletions (unlink, rmdir, truncate to smaller, punch, removing attributes) and freeing deleted files, *if a node on a path is shared* or *an insertion is needed*; removing an attribute with a long value; rename; deleting a file that is open; punching a hole at the beginning or into the middle of a mapping; making a file shorter to a size inside a block; a deletion that also removes `security.capability` with its value in extents; writing into preallocated space; storing what a frontend has accepted earlier (cached pages, file times); steps of `repair` that are not class 3; salvage | `free − need ≥ R2` |
| 3 | The same deletions and freeing of deleted files, *if no node on the paths is shared, nothing is inserted into the subvolume tree and no data is written* (cutting a mapping at its end is allowed); marking a subvolume as deleted; freeing deleted subvolumes; taking away the unfinished copy of a salvage; every step of `repair` that inserts nothing into any tree (but the items of the nodes it copies), copies no shared node and writes no data: bitmaps and counters, `fill`, joining, removing items and lowering counts; replacing the value of one or two items of a subvolume by values that are not longer (mode, owner and times of an inode; the value of an attribute in its item), *if no node on the paths is shared*; in a pool, commits that change only the device tree: replace, `GONE`, `MIGRATE` and its cursor, a chunk whose stripe was moved | `free ≥ need` |

- `R2 = max(Wf, Wd) + B`, `R1 = max(reserve_blocks, R2 + R2/4)`.
- `B = max(0, Xmax(I) − |X|)`: what the extent tree can still grow without more items. `I` (items of the extent tree) and `|X|` are in the commit slot.
- `Wf`: the largest limit of one step of freeing a subvolume (one extent item, one item of the root tree):
  `Wf = J(Hx(I)) + 17·h(C) + 2·h(R) + |G|`, with `J` from section 3. No node of a subvolume tree is copied, so `F` = 0.
- `Wd`: the largest limit of one step of class 3 on files: removing one name (6 items, with `CRYPT_META`), or freeing at most 256 blocks of one extent. With `Hs` and `Ha`, the largest heights of any subvolume tree and any tag tree (0 if there is none; both are in the slot, and may be too large but never too small; *here a root with one child counts*, FORMAT 3.1, and that covers the additional removal of section 3):
  `F = 6·Hs`, `N = 5·Ha`, `x = 2F + 2N + 2`, `xi = F + N + 1` (the last ones are the cut),
  `Wd = F + N + min(x·J(Hx(I)), Xmax(I)) + xi·(Hx(I) + 1) + 2·h(C) + 2·h(R) + |G|`.
  (`2·h(R)`: a step can change two items of the root tree, that of the subvolume and the root item of the checksum tree.)
- **None of these uses the present size or height of the extent tree,** because class 3 can change both. Everything else in the formulas cannot grow in class 3. For the same reason they have `k·h` without "at most `|T|`" for the other trees.
- For `R1` and `R2` the state *after* the transaction counts: `I` with the insertions added; for each kind of tree (`C`, `R`, `Hs`, `Ha`) in which the transaction makes `i > 0` insertions, `max(1, height) + e(i)` in place of the height (section 3; *a tree that does not exist yet first becomes a leaf, and that is a level too*); `|G|` with the nodes for a new group. Only `|X|` in `B` is the *present* number, before the commit. (If the commit makes the extent tree smaller by some nodes, `B` afterwards is larger by as many, but as many blocks are free as well.)
- `reserve_blocks` in the slot is a choice, not a safety limit: 1 % of the metadata space, at most 1 GiB.
- **Device tree:** a transaction that changes it needs `free(system) ≥ Wv`. Its floor: **after a commit that makes a chunk (class 1), `free(system) ≥ 3·|V| + 128`,** with the `|V|` of after it. If that would not be so, new *system* chunks are made first, each in a commit of its own, until it is; if that is not possible, no chunk is made: the pool is full. (Only 8 system chunks are allowed. So each new one should be larger than all before together, up to `group_blocks`.)
  A commit that makes a system chunk need not reach the floor itself, it only needs `free(system) ≥ Wv` before. A system chunk has at least 2048 blocks, much more than its own item and its bitmaps can ever cost, so after it there is more room than before.
  The other changes are class 3 and need only `Wv`: replace, remove, `GONE`, `MIGRATE`. One such commit either changes up to 18 items and inserts at most one, or it only changes and removes `MIGRATE` items; **it never writes more than one new `GONE` item** (`POOLS.md` 5). They do not change the number of chunks or the length of their items, there are never more than 64 `GONE` and 16 `MIGRATE` items (`POOLS.md` 3), and the joining rule of the extent tree holds in the device tree too. So the tree has at most `bytes of all items / 1400 + 2` nodes, whatever happened before, and `free(system) + |V|` does not change: the floor is enough for all of them, however many follow (`model/devtree.py`).
  In metadata it needs `|G|` for the bitmaps of the system chunks, and inserts nothing into `R`, `X`, `C`, `G` and the subvolumes. So it is class 3, and a full pool can always replace a member.
- Whether a node on a path is shared is known before the change: `last_snapshot = 0`, or the reference counts of the nodes on the path are 1. This only reads. (Shared *data* does not matter: taking one reference away is an update.)
- One step is the smallest piece. When there is room, the engine takes many steps in one commit.
- **An extent is freed in pieces** if there is no room for it as a whole: with a reference count of 1, first blocks that no mapping covers are cut from the item, also in pieces of at most 256 blocks, then mapping and item are made shorter together, from the end, up to a multiple of 256 blocks; in RAID-Z at most `⌊256/d⌋` whole rows each time (255 blocks for `d` = 15: still at most 2 windows of checksums and 5 of tags). The key of the item changes (its length is in it; section 4), the number of items does not. A compressed extent has at most 15 blocks with data, in RAID-Z at most 28 with the padding of its last row, and goes as a whole.
- **Attribute values of a deleted file** are freed run by run: the run is taken out of the list in the item. In an inode without links the runs may therefore be shorter than the value.

How large is `B`? Never more than about twice the extent tree. With ten million extents about 1.4 GiB on a volume of many terabytes; in the worst case, each block of a volume an extent of its own, 4 % of it.

The table has no memory: whether a call may start depends on the volume as it is, not on calls before.

**Deleting a file in class 3.** Unfinished work is normally marked by an item, which is an insertion. Class 3 uses the field `pending_ino` instead (FORMAT 7.1, 7.5, 7.7), which every subvolume has. There is one per subvolume; if it is in use, that work is finished first. If the nodes for it have become shared by a snapshot since, this is class 2, and so is the new deletion then (5.1, point 4).
A file that is open cannot be freed yet, so deleting it is class 2.

### 5.1 A full volume can always be emptied

**Claim.** From every state that the engine can reach, the user can delete everything (after closing open files), without adding space.

*Invariant:* after every commit of class 1 or 2, `free ≥ R2`. While only class 3 follows, `free ≥ max(Wf, Wd)`.

1. *What a class 3 commit does.* (One that changes only the device tree copies nodes of the group tree and nothing else here; `Wf ≥ |G|`.) It inserts no item into the subvolume, tag, root, checksum and group trees, so these trees get no new nodes: each copy replaces a node that becomes free. In the extent tree the item of a new node replaces the item of the old one, and a cut replaces an item by another one, so `I` does not grow. (Leaves can split. That is what `B` is for.) So `free + |X|` never becomes smaller. (In a pool this needs that a node is never copied from a group that does not count into one that does. So class 3 counts, and may use, the groups on a member that is being removed. `free` is then larger than the number that classes 1 and 2 have compared, never smaller.)
   With `|X| ≤ Xmax(I)` always, `free` never falls below `free₀ + |X₀| − Xmax(I₀) = free₀ − B₀ ≥ max(Wf, Wd)`, where `₀` is the last commit of class 1 or 2. `Wf` and `Wd` are the same numbers as at `₀` or smaller: `I`, `Hs`, `Ha`, `h(C)`, `h(R)` and `|G|` do not grow. Every next step can start. ∎
   (The blocks that a commit frees can be used by the next one: they are held back only for older commits, which are given up when space is short.)
2. *Marking a subvolume as deleted* sets a flag in its item: an update. *Freeing it* takes one step after the other: one reference taken from one extent item, or one item of the root tree removed, and the cursor moved, which is an update in the subvolume item. No node of a subvolume tree is copied. All this is class 3. ∎
3. *Deletions without sharing* go on until everything is gone (1). The number of steps is finite. ∎
4. *Deletions with sharing* can use more than they give, because the snapshot keeps the old nodes. They stop at `R2` with `NoSpace`, and the message says that snapshots hold the space. Then the user deletes snapshots: always possible (2). When the last one is gone and freed, no node is shared, and 3 applies. ∎
5. *Everything else that is class 2* can use metadata for good. It stops at `R2` as well, where 3 still applies. ∎

**What the claim does not cover:**

- a pool with a missing member, without `-o degraded`: nodes that are copied out of groups that cannot be written give no space back. Deleting can then end with `NoSpace`, or the pool is read-only, until the member is back or replaced or the option is given. *Replacing always works:* its commits may use every group that can be read, and these together keep what the claim needs, in metadata and in the system chunks (section 5, "Device tree");
- a group whose bitmap is lost, until it is repaired, which is always possible (`REPAIR.md` 3). (The loss is found only when the group is first used, section 2. `free` decreases at that moment, possibly below a floor.);
- a volume whose extent tree has damaged nodes.

**Freeing a deleted file that is shared** is class 2. If its floor is reached, the work stays pending, `df` still shows the space as used, and it goes on as soon as there is room. It never makes `sync` fail. So it cannot use up the space that deleting the snapshot needs.

**RAID-Z and other pools with separate metadata:** all of this is about metadata blocks and stays true when the freed data gives no metadata space back, because no step counts on it.

### 5.2 Moved chunks and new groups

Making a group inserts items in the device tree and group tree. It is done in a commit of its own before free space falls under `R1 + W(new group)`, not when an allocation has already failed. Its cost in metadata blocks is

`W(new group) = |G| + h(G) + 1` (`|G| + k·(h(G) + 1)` for `k` groups in one commit), and up to 16 more for the bitmaps of a RAID-Z data group (all others have them in themselves),

and `L(V, 1, 1)` system blocks. With RAID-Z the check looks at metadata and data separately, and counts whole rows for each new run of data. A call that gives space back may ask for a new group for data as well; if its cost would take metadata below `R2`, a group for metadata is made first, and none for data if there is no place for both. A new system chunk is not made either if its items would do that.

**Removing a member** takes its groups out of the free space at once. So before the flag "being removed" is set, the groups on the *other* members must have `R1 + W(new group)` metadata blocks, and `3·|V| + 128` system blocks, or new chunks are made there first. If no new chunk can be made there (8 system chunks exist already, or the others have no place that belongs to no chunk), stripes are moved instead, like in `POOLS.md` 9 but before the flag is set: first those of system chunks, then those of metadata and mixed chunks, one after the other. **This ends when the others have enough, or when the member has no stripe of such a chunk any more:** then the flag takes nothing away that the floors count, however little there is. (A full mirror of two that gets a third, empty disk has no free place on the disk that stays; and in an old pool the device tree can have grown so that all system chunks together do not reach `3·|V| + 128`.) Moving is class 3. If a stripe finds no place, the call fails, and the pool works as before.

## 6. Allocation

- *Policy, not format.* Each later version may do this differently.
- Volume tree nodes and other nodes are taken from groups whose bitmap this commit has already changed, if possible. This keeps the number of written bitmaps small.
- Data: next to the last extent of the file; then the group with the most free space; long runs first.
- RAID-Z data groups hand out and take back whole rows. A row that is partly freed keeps its bits until all of it is free, and the freed blocks in it keep what they hold, because the parity still counts them (`POOLS.md` 8).
- Where a new node goes does not matter for section 5.
- Bitmaps are read when a group is first used, all of the group at once (section 2), and stay in memory (32 KiB for each GiB in use), and can be dropped when memory is short.

## 7. Cost

| | Before | Now |
|---|---|---|
| Items changed by one new node of a subvolume | extent + free-space tree, and their own nodes | one item in the extent tree |
| Items changed by one new node of a volume tree | the same | none |
| Written by a commit that frees 1000 scattered extents in 10 GiB | up to 2 trees, repeated | extent and checksum leaves, 10 – 80 bitmap blocks, 1 group node |
| Extra writes of the smallest commit | – | 1 bitmap block, 1 – 2 group nodes |

The last line is the price: the smallest commit (one `fsync` of one block) writes a bitmap block and a group leaf instead of a leaf of the free-space tree and the entries for its nodes.

## 8. Design rationale

- No mark is kept for a single deletion: the check does not depend on earlier calls.
- Freeing shared files is class 2, so that it cannot use up the space reserved for deleting a snapshot (section 5).
- The numbers of nodes are exact, not estimated (section 3).
- Metadata, data and system blocks are separate classes, so that data is never counted against a metadata limit (section 5).
- The check precedes the first change, so that a failing call does not lose the batch (section 3).
- Long ranges are processed in steps, and checksums are stored in windows, so that thousands of small preallocated pieces remain within the limit (section 4).

## 9. Tests

1. `W` is compared with the real number at every commit of every test.
2. A small model of the volume (a set of blocks) runs beside random operations; every bitmap is compared with it and with the trees.
3. `NoSpace` is forced at each possible place; nothing may have changed. The joining rule is checked by `check`, so in every test.
4. A batch that writes into preallocated space in 300 and in 1000 windows, and then `free` = `R2`. A pool with no room for another chunk and `free(system)` at its floor: a member is replaced 200 times. A pool that is full while a member is being removed, with all nodes on that member.
   Volumes filled to the last block, scattered, with 0, 1 and 20 snapshots: delete everything in every order of files and snapshots. The same after writes into preallocated space and punched holes have brought `free` exactly to `R2`, also with all files in RAID-Z, with thousands of deleted files that are still open, with each free block alone in the range of a full extent leaf (the attack of the first review), and with 32768 preallocated blocks written one at a time.
5. Power cut at each write; the bitmaps of the commit that is mounted must be right.
   A call of each line of section 4 on trees that do not exist yet: the first data of an encrypted subvolume, 4 and 139 windows of tags, and the first checksums of a volume; each at `free` = `R2` + `need`, then everything is deleted.
6. The copy of a bitmap block that counts damaged, the other one, and both; then files in this group deleted, then repaired: every block is free again, also with a locked encrypted subvolume.
7. RAID-Z with full metadata and empty data, and the other way round.
8. Trees that shrink to a root with one child and to an empty leaf, in the same commit as calls with the largest contribution: `W` is never too small (this is where the count of nodes given back was one too low).
9. Every group of a healthy volume is open, among them the first and the last one, a short one, and chunks of RAID-Z whose length is no multiple of 32768. One of the eight bitmap blocks of a group lost: files in all eight parts are deleted, copied and written; the other seven bitmaps and `used` stay right, and nothing is allocated in the group. In a pool, the lost one comes back with a member: the group is closed, not opened with a wrong count.
10. A pool whose device tree has grown by replacing until one more system chunk does not reach the floor: two are made. A pool of two members with 8 system chunks gets a third one, and the first is removed. 64 `GONE` items, 16 strange devices, `-o part`. A mirror of two of which every place belongs to a chunk gets a third disk, and the first is removed.
11. Truncate to each kind of size (0, a block, inside a block; in a hole, in preallocated, written and compressed data; with one mapping behind it and with many), with and without a snapshot, at `R1` and at `R2`: test 1 holds, and a cut at each write leaves the old file or the new one.
