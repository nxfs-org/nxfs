# Pools

Status: implemented by the engine in this repository. The rules of 4, 5 and 8 were tried by four programs (5.1; `model/pool_model.py`, `pool_model2.py`, `pool_model3.py`, `pool_model4.rs`).

## 1. What a pool is

Up to 16 devices (**members**) with one volume. Blocks have logical addresses from 0 to 2^47; **chunks** map parts of that space to places on members. There is one kind of pool: chunks are made when they
are needed, members can be added, replaced and removed.

Members have the layout of FORMAT 1, each with labels and rings of its own. Labels of the members differ in `device_uuid`, `device_id`, `format_blocks`; the commit slots are the same bytes on all.

**Principle.** The last commit itself records for each member what that member has. Nothing is worked out from generation numbers, from the length of a ring or from a tree on the member.

## 2. The member record

Record 16 of the commit slot, class "refuse":

Header, 32 bytes: `next_device_id u16 | member count u16 | data profile u8 | metadata profile u8 | entry_len u16 (96) | reserved 24`.
Then 96 bytes for each member:

| Off | Size | Field |
|---|---|---|
| 0 | 16 | `device_uuid` |
| 16 | 2 | `device_id`: the number of a *seat*. Stripes name it. Only "replace" gives a seat to another device; the number of a removed member is never used again. 0 … 65,534; `next_device_id` is 1 … 65,535, larger than each of them, and at 65,535 no member can be added any more (`NoSpace`), only replaced |
| 18 | 1 | state: 1 **current**, 2 **behind** |
| 19 | 1 | flags: bit 0 being removed |
| 20 | 4 | reserved |
| 24 | 8 | `device_blocks` |
| 32 | 8 | `base_gen`: generation of the *base* |
| 40 | 8 | `base_id`: commit id of the base |
| 48 | 8 | `base_parent`: commit id of the commit before the base |
| 56 | 8 | `base_trees`: the `trees_id` of the base |
| 64 | 8 | `base_parent_trees`: the `trees_id` of the commit before the base |
| 72 | 8 | `cursor`: rebuild has reached this logical address; 0 = not started |
| 80 | 8 | `cursor_slot`: commit id of the slot `S` that was put on the device when its rebuild began (section 8); 0 = none |
| 88 | 8 | `given_up`: commit id of the newest slot of the device when it was decided that the pool goes on without what it has: by the user (`-o part`), by a fence, at the start of a rebuild, or by section 5, "What is known only for now" |

- **Current:** the member has every node, bitmap and data block of this commit and of all commits before it. Bytes [32, 96) are 0, but for `cursor_slot` in the slots with which it becomes current (section 4, step 3).
- **Behind:** it lacks something. Its **base** is the last commit whose slot it may have as a current member. A new device has no base (all 0).
- **`trees_id`** (FORMAT 3.1) names the newest commit that changed anything but slots. Two slots with the same `trees_id` have the same contents: a device whose newest slot has a `trees_id` of our own line has nothing of its own, whatever happened to its slots.
- **A member is known by its `device_uuid`.** Wherever this text compares members of two slots ("counts `d` as current", "each of these others"), it means the uuid, never the seat: after a replacement another device has the seat.
- **A member that becomes behind** gets a base, cursor 0, and keeps the `cursor_slot` of its record, if that is not 0. This is so if it fails while it becomes current: the device may still have `S` as its newest slot.

**Room in the slot:** 3576 bytes for all records. 16 members 1576, at most 8 system chunks 528, a volume name of 128 bytes 136: so about 1300 bytes stay for the features and for later records. FORMAT 3.2 says what happens when they do not fit.

## 3. Chunks

Device tree:

| Key | Value |
|---|---|
| `(logical start, CHUNK, length)` | `profile u8 \| width u8 \| parity u8 \| flags u8 \| reserved 4 \| width × (device_id u16, first block u64)` |
| `(logical start, MIGRATE, 0)` | `from u16 \| to u16 \| to_block u64 \| cursor u64`: one stripe is being moved. The cursor is a logical address, at first the start of the chunk. The place `to_block` is occupied like that of a stripe: nothing else is put there, and `check` compares it as one. At most 16 of these items at a time |
| `(hash of device_uuid, GONE, device_id)` | A member that was removed or replaced: `device_uuid 16 \| time i64 (seconds, like `commit_time`) \| base_id, base_parent, base_trees, base_parent_trees, cursor_slot, given_up` as in the record, u64 each. The hash is SipHash-2-4 with the key `nxfs-device-gone`. `device_id` is the seat that the device had; for one that the other half added, that of its label, so it can be the number of a living member or not smaller than `next_device_id`: that is no damage. The 64 with the newest time are kept, and always those that this commit writes, whatever the clock says. The base is never the commit that writes the item: its id depends on the device tree, and so on this item |

There are no device items: members are in the slot. There is no rebuild item: the cursor is in the slot.

**Flags of a chunk** say what it may hold: bit 0 the device tree (system), bit 1 metadata, bit 2 data. These three always fit the kind of its group (FORMAT 7.3): 1 = system (kind 4), 2 = metadata (kind 2), 4 = data (kind 3), 6 = mixed (kind 1). Every other value of them is damage; bits 3 – 7 are unknown flags like others (`COMPATIBILITY.md` 5). If the data profile and the metadata profile of the pool are the same, new chunks are mixed, otherwise they are not; a reader accepts both in any pool, but data and metadata never share a chunk of RAID-Z. `parity` is 0 for the profiles 1 to 3.

Profiles: 1 single, 2 mirror of two, 3 mirror of three, 4 RAID-Z1, 5 RAID-Z2. RAID-Z is for data only; metadata of a RAID-Z pool is mirrored (two or three copies).

**RAID-Z.** `w` = `width`, `p` = `parity` (1 or 2), `d = w − p`, at least 2. The length of the chunk is a multiple of `d` (so it can be a little shorter than the group), and each stripe has `length / d` blocks.

- Logical block `x`, counted from the start of the chunk, is in row `r = ⌊x / d⌋`, column `c = x mod d`.
- Row `r` has `w` positions. Position `k` is block `r` of stripe number `(r + k) mod w`, counted as in the value of the chunk. Position 0 is P, with two parities position 1 is Q; position `p + c` is column `c`.
- P is the XOR of all columns. Q is the sum of `2^c · column c`, byte by byte, in GF(2^8) with the polynomial `x^8 + x^4 + x^3 + x^2 + 1` (`0x11D`).
- An allocation is whole rows. Blocks of the last row behind the data (**padding**) are written as zeros, belong to the extent and count for the parity. They have no checksum and no tag, and no mapping covers them. A row belongs to one allocation, so writing never has to read and change old parity. `VECTORS.md` has a row.


- A chunk is a group (`SPACE.md` 2). Its logical start is a multiple of `group_blocks`, at least `1 · group_blocks`; its length is at most `group_blocks`. Stripes of profiles 1 to 3 are as long as the chunk.
- Chunks do not overlap; stripes lie in the data region of their device and do not overlap; the stripes of a chunk are on different members.

**System chunks** hold the device tree and their own bitmaps, nothing else; there are at most 8. A writer makes none with fewer than 2048 blocks (`SPACE.md` 5 counts on that). Record 17 has them: `count u16 | reserved 6`, then for each `logical start u64 | length u64 | value_len u16 | reserved 6 | chunk value, filled to a multiple of 8`. The record changes in the same commit as the device tree. So there is no moment
at which one points to an old place of the other.
A new system chunk goes to the members that have the fewest of them. (That is a choice, not a rule of the format: right after a member was added, all system chunks can be on the others. No commit needs more: those of the device tree may use every group that can be read, section 7.)

## 4. Commit in a pool

1. Write data, nodes and bitmaps to all members that are current or being rebuilt. Flush them. *Which members are current is decided now,* after the flush: a member that failed is behind, with the commit before as its base.
2. Write the slot to the members that were current before. Flush them.
3. Write the slot to a member that *becomes* current. Flush it. This step is done also if step 2 has found a place that takes no slot, but not if a member has *failed* in step 2: then the joining member could be the only one with this slot.
   A member becomes current with the first slot that says so, and **has become** current when it has one such slot completely. Until then every further slot keeps its `cursor_slot` and is written to it in this step, last. (Otherwise a power cut leaves `S` on it as the newest slot, and no record explains `S` any more: a healthy member would be "damaged".)
   A member *has* a slot only if **both its rings** have it. If only one ring took it, the commit is not reported yet, and the member is not behind yet either: another slot (same trees) is written to all, as in FORMAT 8, step 9. If the member takes none completely 8 times in a row, or one in neither ring, it has failed. If no slot is on all members completely after 16, the member that took the fewest completely *among those that can be spared* (section 6) *and missed at least one* has failed (of several, the one with the highest `device_id`), and the count begins again. If there is no such member, the commit cannot be completed (below).
4. The commit is done. If a member failed in step 2 or 3, it is behind: write another slot (same trees, that member behind with **this** commit as base, because the slot may be on it) and only report success when that is done.

**If it cannot be completed.** As long as no slot of the commit was written anywhere, the transaction fails and the session goes on. Once a slot *may* be on a member and the commit cannot be completed, because the member that failed cannot be spared (section 6), it is unknown whether the commit will be the newest one after a power cut: the pool takes no more changes until it is mounted again, as in FORMAT 8. Otherwise its blocks would be written over although a member still offers it.

**Consequences**, used below:

- (C1) If a slot counts a member as current, this member has all blocks of that commit. It may lack the slot itself.
- (C2) A commit is reported as done only when its *last* slot (its own, or the last one that step 4 wrote for it) is on every member which that last slot counts as current. So if a device has a slot of this commit but not the last one, some *other* member that its slot counts as current has a later one.
- (C3) Any slot that exists anywhere is also on a member that the slot before counts as current, or none of its commit was reported.

**First step: the head on every current member.** A read-write session begins by writing the slot that it was opened with (the head) to both rings of every member here that is current, and flushes: once before them, which speaks of what the cache holds from before, and after each copy, which speaks of its place. (On a single device it is the same.) It can leave out writing to a member that has it in both rings, if the head has the flag "clean unmount", but never the flush: what was read may be in a cache only. **The worse copy first:** a power cut can make the sector unreadable that is being written, so the first write goes to the ring where this place cannot be read, or else to the one that has no good slot there, or an older one. Then, still before a fence, every other place of the rings that cannot be read in one ring only is written again from the other one: the fence can go there. If such a place on any member does not take it and is one of the 9 after the head, slots with the same trees follow until the newest one is past it (`FORMAT.md` 3.3, step 7). This comes before anything else is written. **It reports nothing as durable, also not an `fsync` without a change, before the head and, if one is needed, the fence are on all members in use.** (After the head alone, a power cut leaves a member that looks as if it had one more commit that was never reported.)
If a place takes no slot, so that another one is needed (step 3), **that one is the fence**: a slot with a new generation never says "current" of a member that is not here. (Otherwise the absent member, which has the head, would be "damaged" after two of them.)
Reason: a power cut can leave a commit on one member only. If the next session went on without this step, a member that lacks the slot would be taken for current later by the wrong parent, after its blocks have been written over.

**The fence.** Then the session writes a slot *before it writes anything else* if the members it will write to are not exactly the ones that the head counts as current or is rebuilding (`cursor` > 0). This slot records the others as behind, with the
head as base. A member that is here, but not current by the rules of section 5 although the head says so (**damaged** or **behind** there), gets no base, because nothing is known about what it has, and `given_up` = its `X(d)`; so the next mount does not take it for a stranger. Members that were already behind keep their base and `cursor_slot`. The cursor of a member becomes 0 if it is not here or its newest slot is not its `cursor_slot`.
**Every slot that takes a member out of the current ones** (this fence, a failure, replace, remove) **sets the cursor of every member that is being rebuilt to 0**, and that rebuild begins again at step 1 of section 8, with a new `S`, before another block is written to the device.
Reason: a member that is being rebuilt gets no slots, so nothing on it shows who has written to it. From this slot on there can be two parts of the pool that both know the old `S`; if one went on writing to the device, the other would believe its old cursor, and the member would count as current without its blocks.
Reason: an absent member may have one more commit, whose blocks are free for this session. From the fence on, that commit is recognisable as given up, before its blocks can be written over.
A fence changes slots only. `GONE` items that `-o part` needs (section 5) are written by the commits after it, **one new item in a commit** (and the oldest goes if there are more than 64: `SPACE.md` 5). A power cut before the last one only means that the question is asked once more, for the devices that are left.

The fence is needed too if a member that is here is explained *only for now* (section 5); it records `given_up` for it.

A session that uses all members as recorded, with none explained only for now, writes no fence. Mounting a pool with a missing member twice writes one fence, not two: the second time the record already says so.

## 5. Opening a pool

**Step 1: each device alone.** A device takes part if it has a good label (its own three copies; copies of different devices are never mixed), has at least `format_blocks` blocks, and its ring places can all be read. (A device that is too small now is **absent**, and the message says why. The same if `format_blocks` is not the `device_blocks` of its record.) Ring B is at the end of `format_blocks`. If a place of the ring cannot be *read* in
both rings, the device counts as **absent**, and the user is told: it could have a newer commit that is not visible. (A wrong CRC is readable, and normal after a power cut.) If its two rings have two *good* slots of this device's highest generation with different bytes, it counts as absent too, with a report of the damage: it is unknown which one is right. `X(d)` is the newest good slot of device `d`, always: also if it has features that this version does not know.

**Unknown features.** If `X(d)` has an unknown `incompat` feature or an unknown record of class 2, nothing but the fixed fields of the slot is used, and it is no candidate. **No line below that compares a `trees_id` explains such a device if its generation is not smaller than that of the head:** a later version may have changed something there that this one does not see, and calling the device "behind" would destroy it. If the lines that are left do not explain `d` under the head, the mount fails with `Unsupported` and names the feature: it is not a split pool, and nothing is passed over silently.
Exception: if all unknown features are *local* and the caller asked for "read-only, local features allowed" (`COMPATIBILITY.md` 3), the slot is a candidate like any other. The fields of slot and device tree mean what they always do, because a local feature shows only in the structures that use it.

**Step 2: how a head explains a device.** Let `H` be a slot, `P` the commit before it (known by `parent_id` and `parent_trees_id`), `r` the record of device `d` in `H`, `X = X(d)`. The first line that fits counts.

`H` says **current**:

| If | then `d` is |
|---|---|
| `d` has no good slot | **damaged** |
| `X` is `H`, `P` or `r.cursor_slot` | **current** (C1) |
| `X` is a slot in our line (below), has the `trees_id` of `H`, and counts `d` as current | **current**: nothing but slots has changed since |
| `X` is older than `P`, and another device that is **current** by the second line has `X` in its ring | **damaged**: it lost writes that it had confirmed, and is rebuilt from the start |
| `X` has the `trees_id` of `H`, of `P`, or of a slot in our line (below) | **behind** |
| `X` itself says `d` is behind | **newer elsewhere** |
| otherwise | **separate** |

`H` says **behind**:

| If | then `d` is |
|---|---|
| `d` has no good slot | **behind** |
| `X` is `base_id`, `base_parent` or `given_up` | **behind** |
| there is a base, and the `trees_id` of `X` is that of `H`, `base_trees` or `base_parent_trees` | **behind** |
| `X` has the `trees_id` of a slot in our line (below) | **behind** |
| the parent of `X` is `base_id` or `base_parent`, `X` counts `d` as current and at least one other member, and *each* of these others is here and either is itself explained under `H` as current, or as behind by the base, the `trees_id` or the `cursor_slot` of its own record (not by this line, not by `given_up`), or has `X` itself as its newest slot; at least one is of the first kind | **behind**: one commit more that was never reported (5.1) |
| the same, but one of these others is absent or not explained in this way | **newer elsewhere** |
| `X` says `d` is behind, and `X` is `H`, `P` or `r.cursor_slot` | **behind**: it was being rebuilt |
| `X` says `d` is behind, but is none of these | **newer elsewhere** |
| there is no base (a new device), and `X` does not name `d` | **behind** |
| otherwise | **separate** |

**A slot in our line** is any good slot in the ring of a device that is here and *current* under `H` by the second line of the first table. All slots in the ring of such a device are `H` or commits before it: when a device leaves its line, a rebuild clears its ring before it counts as current again (section 8). So a device whose newest slot has the `trees_id` of one of them has the contents of a commit before `H` and nothing of its own. Without this line the mount would be refused for devices that only have slots of their own. It holds for `GONE` items too. The `base_trees` and `base_parent_trees` of every record and every `GONE` item of `H` count as slots in our line as well, for the comparison of `trees_id`.

**What is known only for now.** A ring wraps, and a member is replaced; then a slot that explained a device is gone. So a device that is explained *as behind*, or that `H` does not name, only by "a slot in our line", by the `trees_id` of `H`, or by "one commit more", gets `given_up` = `X(d)` (one that is *current* gets the head, and with it needs nothing else): a member of `H` in the fence, which is written for this reason alone if there is no other; a device that is not in `H` in a `GONE` item, by a commit for each one right after the head and the fence and before anything is reported. If it has no `GONE` item yet, it gets one: no base, and the `device_id` of its label. Otherwise the same devices could be refused later, although nothing has happened to them.

A device of which `H` says "current" and that is "damaged" or "behind" by the first table is treated the same in both cases: it gets no base, `given_up` = `X(d)`, and is rebuilt from the start.

**Separate** means that `d` has something of its own. **Newer elsewhere** means that `d` knows a commit that `H` does not know, and that the members which have it are not here.

**Step 3: choose.** Candidates are the different `X(d)`. A candidate that cannot read all its chunks with its *current* members here is dropped. (If a device tree cannot be read although the members of a system chunk are here, the candidate is *not* dropped: step 4 decides.) Of the rest:

- If one explains every device here as current, behind or damaged, it is the head. If several do, the one with the highest generation, then the one that more devices have.
- If one leaves no device separate, but one or more "newer elsewhere": the mount is refused, and the message names the newer commit (number, time) and the members that are missing for it.
- If a candidate that was *dropped* leaves no device here separate, the pool was not used in two parts: members are missing. The mount is refused, and the message names the commit of this candidate and the members that it needs.
- Otherwise the pool **was used in two parts**. The mount is refused with a list: which devices belong together, and time and number of the last commit of each part. Nothing is chosen for the user, because the other part would go stale and could be written over later.

`-o part=<device>` goes on in the last three cases with the part of that device. (In the first two of them the message says that commits which were reported can be lost by it.) The head is then the best candidate (highest generation, then on more devices) that explains *this device as current*; its own newest slot can be one commit older than that. If there is none, because the device is itself being rebuilt or damaged, the mount is refused and another device must be named. The first slot is a fence that records each device that this head explains as **separate** or **newer elsewhere** as behind, with `given_up` = its `X(d)` and without a base. So the question is asked once, not at every mount.

If no candidate is left, the error says which devices are missing. The same if the device tree of a candidate is only on members that are not here: it cannot be the head then, but the message is about it, and not about damage.

**Devices that the head does not name.** If the device tree of a candidate `H` cannot be read, its `GONE` items cannot either. Then the rules below that need no `GONE` item come first, with `H` and its line: a device that has no good slot, or whose newest slot does not name it or has the `trees_id` of a slot in the line of `H`, is ignored. (A disk that was added *and* replaced after the older slot is known only in this way.) Every other one is judged under the older slot that step 4 would use, with the member record or the `GONE` item of *that* slot for the device itself, **but with our line and the state of all other members as they are under `H`**; if there is none, `H` is dropped, and every message about a refused mount then begins with this: the newest commit (number, time, members) is there, but its device tree cannot be read, and these devices may have been removed from the pool long ago; taking them out and mounting again shows it. (Under the older slot the others would have a newest slot that it does not know, and "one commit more" could never be explained. The older slot is in our line and `H` comes after it, so every member that is current under `H` has nothing of the other line.) (Otherwise one damaged node would turn every removed disk that is still plugged in into "used in two parts".) If a device is still separate or newer elsewhere then, the message also says that the device tree is damaged: a note that this device was given up can have been in it. The mount can only be read-only here (step 4), also with `-o part`. After the device tree is read, for each device with this `volume_uuid` that is in no record of `H`:

- it has no good slot, or its newest slot does not name it either: it was never finished adding. It is ignored;
- a `GONE` item with its `device_uuid` explains it by the rules "behind": it was removed or replaced. It is ignored, with a note;
- its newest slot has the `trees_id` of a slot in our line: it has nothing of its own. It is not used, with a note, and a read-write session writes a `GONE` item for it ("What is known only for now"). Example: a disk that the other half has just added;
- otherwise it is separate or newer elsewhere, and step 3 applies. Example: one half of a mirror got a new disk, and files, while the other half was used alone. `-o part` writes the `GONE` item with `given_up`, in a commit after the fence.

**Step 4: a damaged head.** If the volume trees of `H` cannot be read from any copy, the next older *slot in our line* (above) is used, read-only, with **its own** member record, system chunks and device tree. Passed over are slots with features that this version does not know, and slots that cannot read all their chunks with the members that *they* count as current and that are here. A slot that is only on a device that is behind is never used: it can be of a part that was given up. If there are two different slots of the same generation, the one that the slot after it names with `parent_id` is meant; if none names one of them, both are passed over. The message names the damaged head and what was used. (Blocks that this older commit needs may have been used again; the CRCs show that. Nothing is written, so nothing gets worse.)

### 5.1 Why nothing that was reported is lost

*Claim: if `H` is chosen and `d` is "behind", then `d` has no commit that was reported to a user and that `H` lacks* (unless the user gave it up).

- `X(d)` is `base_id` or `base_parent`: these are commits before `H` in the same line. The same `trees_id`: the same contents as a commit of this line, also if that commit is only known from the ring of a current member.
- `X(d) = Y` is one commit more than the base, or than the commit before it. (Then it has the generation of the base: a commit that was cut off, in a place that could not be read when the base was written.) `d` has no later slot, so if `Y` was reported, at least one *other* member that `Y` counts as current has `Y` or a later slot of its line (C2). *Every* one of them is here. At least one has a newest slot that belongs to the line of `H`, so it has neither `Y` nor a later slot of the line of `Y`, and the others have nothing later than `Y`: so `Y` was not reported. A member with `Y` could have come into that line only through a head that explained `Y`: then `d` was here and the same question was answered, or the user gave `Y` up. If one of them is not here, this cannot be known, and the mount asks.
- `X(d)` says that `d` is being rebuilt: its line is ours only if that slot is known in ours. ∎

*Claim: a member that counts as current has all blocks.* It has the slot of `H`, or of the commit before, or `S` of its finished rebuild (C1). A session writes `H` to it before anything else, so no later commit of another line can have the same parent on it, and a rebuild clears all its slots before it writes a block. Two parts of the pool cannot both go on with one rebuild: the slot by which they part sets the cursor to 0 in at least the part that writes on without the other (section 4, "The fence"), and that part gives the device a new `S`, which the other does not know. ∎

*Claim: two parts used separately are never taken for one.* Each wrote something of its own, with its own `trees_id`, or only slots. If only slots, nothing is lost by taking either. Otherwise the newest slot of B is neither in the line of A nor has a `trees_id` of it, and the other way round. ∎

*Claim: a crash in the fence is harmless.* The fence `F` changes no trees, so it has the `trees_id` of its parent. Members with and without it have the same contents. No other block was written before `F` was on all members in use. ∎

**What was tried by the program.** Two programs, written separately, go through all histories up to a length: a power cut at each slot, failing members, `-o part`. They compare each opening with what was really reported and written. "Complete" means that every state was visited.

| Members | Sessions | With | Result |
|---|---|---|---|
| 2 | 6 | `-o part` | complete |
| 2 | 3 | rebuild, `-o part` | complete |
| 3 | 4 | `-o part`, no failing member | complete |
| 2 and a spare | 3 | replace, rebuild, `-o part` | complete |
| 2 and a spare | 3 | add, remove, `-o part` | complete |
| 3 | 3 | rebuild, `-o part` | about 180,000 states, not complete |
| 3 and a spare | 3 | replace, no failing member | 70,696 states, not complete |

In all of these no reported commit was lost without a message, no wrong member counted as current, and no question came twice. Without `given_up` the same program finds the repeated question, and without the other rules lost commits, so it does see such faults.
One harmless thing remains: a head can be chosen although a newer commit, which was never reported, is left out.
A third program (`model/pool_model3.py`) takes random histories instead of all short ones: chunks that lie on some of the members only, `MIGRATE` together with a rebuild, places that take no slot, several members that fail in one commit, rings that wrap. In about 230,000 histories of 2, 3 and 4 members no reported commit was lost without a message and no member counted as current without its blocks. It found the healthy member that was called damaged (section 4, step 3, and the head).
A fourth program (`model/pool_model4.rs`) was written from this text alone and has all of it together: real blocks and RAID-Z rows, bitmaps, system chunks and record 17, `GONE` items, `MIGRATE`, add, replace, remove, scrub, bad places, failures and cuts. It found that the rules before it could make a member current without its blocks (now "The fence") and lock a good pool out (now section 9, Remove), and nine smaller faults. With the rules as they are now:

| Members | With | Histories | Result |
|---|---|---|---|
| 2 – 4, seven shapes | everything | 100,000 random for each | no loss, no false "current" or "damaged", no good pool refused; at most 23 needless questions |
| 3 and 4, RAID-Z | everything, and blocks that go bad | 60,000 random for each | the same; at most 1 needless question |
| 3, mirror of three | 8 sessions | 1,200,000 random | the same; 23 – 27 needless questions in 400,000, and one question that came twice, after the part that was given up had been mounted alone again |
| 2 and a spare | 3 sessions, 1 fault | 507,365, complete | no fault |
| 2 and a spare | 2 sessions, 2 faults | 245,716, complete | no fault |
| 3, mirror of three | 5 sessions, write and rebuild, no fault | 717,949, complete | 48 needless questions |

24 rules were taken away one at a time (6 shapes with 60,000 histories each). For 23 of them the program then finds faults: lost commits, missing blocks, wrong refusals, or at least more needless questions. The one that makes no difference in these runs, nor in 500,000 histories more, is that step 3 of the commit is done also if step 2 has found a place that takes no slot; it stays, because it costs nothing. "Needless question" means: the mount asks although nothing would be lost. That is the safe side. Up to 2 % of the longest histories also rebuild a member from the start that had all blocks; this costs time only. If places of slots go bad after they were written, still nothing is lost, but a healthy member can be rebuilt as "damaged" (7 in 60,000 histories) or the pool can be called "used in two parts" (2).
**Not in the programs:** two rebuilds that become current in one commit, a cut while the labels of a device are written or cleared, a removed device that is used again as a new one, section 5 step 4, a complete search with RAID-Z or with 3 members and replace. These are for the tests (12).

**Devices that lie.** All of the above is true for devices that keep what they have confirmed with a flush. If a device loses such writes, no rule can find every case. The program shows both kinds of damage (3 members, 4 sessions):
a pool that was used in two parts, and the part whose device lost its newest commits looks as if it had nothing of its own: these commits are missing without a message; and a member that counts as current but lacks blocks. The second is found by the CRC when the block is read, and is made good from another copy.

### 5.2 Mounting with missing members

- Every chunk must be readable: one current copy of a mirror, all but `p` columns of a RAID-Z row.
- Without option: new blocks only in chunks of which every member is current or being rebuilt (section 7); if there is no such chunk for metadata, the mount is read-only. Freeing works everywhere: the bitmap of a chunk that lacks a member is written to the members that are here, and the rebuild copies it.
- A member that is here and behind does not need `-o degraded`: a read-write mount starts its rebuild first. Steps 1 – 3 of section 8 change slots only, so they need no free block. From then on the member gets every new block. The rest is copied in small steps while the volume is in use; if it is closed before the end, the next mount goes on.
- `-o degraded`: writing wherever reading is possible.

## 6. When a member fails while mounted

- A failed *write* or *flush* makes the member behind, for the rest of the session, if all chunks stay readable without it. Otherwise the transaction fails, or the pool takes no more changes (section 4). "No space" on an image file is not a failure of the member.
- **A member of which a flush failed, and that stays all the same** (it cannot be spared, or the reason was a lack of memory), *is doubtful*: what it shows can come from its cache and be gone later, although every CRC is right. As long as it is, a scrub writes each good copy to it again and does not only compare; and what is read from it is no reason to leave a write out. A scrub that went over all of it, with a flush that succeeded after it, ends the doubt. (Only for the session: a mount reads what the device has.)
- **A rebuild and a move write every block to their goal**, in every session, also where a read shows the right one there already: the cache of the system can be older than the mount, and still show what a failed flush has lost.
- A failed *read* is not. Another copy is read; scrub, rebuild and repair write the bad one again.
- A member that is being rebuilt and fails: it stays behind, its cursor goes back to 0.

## 7. Where new blocks may go

New blocks go to a group if all its members are current or being rebuilt (step 3 of section 8 is done), or with `degraded` if it can be read; and if none of its members has the flag "being removed". Two exceptions, each only when the groups above have no room:

- **Class 3** (`SPACE.md` 5) may use a group on a member that is being removed, if the rule above holds for it but for that flag. Everything there is current then, and new blocks in a stripe that is being moved go to both places (section 9). Otherwise deleting in a full pool would carry nodes out of these groups and get nothing back for them.
- **A commit that changes only the device tree** (replace, remove, `GONE`, `MIGRATE`, a new system chunk) may use every group that can be read, without the option, and also on a member that is being removed. Otherwise a mirror of two that lost a member could never take a new one. And a pool of which the lost member had a part of all system chunks could make no other chunk, however much room the others have. What the missing member lacks then, its rebuild copies.

Only the groups that this section allows count in the free space of `SPACE.md` 5. `df` shows both numbers.

## 8. Rebuild

A device can be rebuilt if it is *behind*, *damaged* or new. One that is *separate* only after `-o part`, or as a new device (`nxfs replace`), which destroys what it has, after a question.

0. If the head has a cursor > 0 for the device, and its newest slot is the `cursor_slot` of the record, steps 1 – 3 are done already: go on at 4 with this cursor. With cursor 0 a rebuild always begins at step 1, with a new `S`.
1. Commit with the member "behind", cursor 0, no `cursor_slot`, and `given_up` = `X(d)`. Call this slot `S`.
2. Commit with `cursor_slot = id(S)`, and still `given_up` = `X(d)`. So the pool knows `S` before the device has it, and knows the device until `S` is on it.
3. Write zeros to all ring places of the device **except the copies that hold its newest slot**. Flush. (After a power cut only one of the two copies may hold it. The other one then has the slot of 16 generations before, and goes with the rest.) Write zeros to those as well. Flush. Then write `S` to its place in both rings of the device. Flush. In each of these three, a copy that cannot be read goes first, with a flush of its own: else the next power cut could leave both copies of a slot unreadable, and with them the device cannot be opened. If one of the two cannot be written, begin again at step 1: the next `S` has another place. If 8 in a row fail, the device has failed. (In this order, a power cut never makes an older slot the newest one.) The device now says about itself that it is behind, so it can never again be opened alone as a normal volume, and no older slot on it can be taken for something it still has.
4. From now on, all new blocks are written to it too, but no slots. Copy everything in the order of logical addresses. The cursor goes forward in small commits, in which only the slot changes. Before such a commit *every* member is flushed, not only the one that is rebuilt: a source that is gone can answer reads with zeros, and only the flush shows it.
5. Then walk the volume trees and copy their nodes, proved by the CRC of the parent. This is short (some thousandths of the data) and starts again if it is interrupted. (Step 4 has to know these nodes already, by the same walk, each time it goes on: if it took one for a block without a proof, it would copy it from a current member as it is, and a bad copy would go over the only good one, which the device itself still has.)
6. Commit with the member current, no base; `cursor_slot` stays until the member has such a slot completely (section 4, step 3). If none gets to the member, the newest slot there is `S`: rule "current" of 5.

**What is copied** in step 4: every block whose bit is set in the bitmaps of the chunk. Nodes and data are proved by the CRC in the extent or checksum item, bitmaps by the group item: that is the copy that counts of each bitmap block that was ever written. The other copy, and both of one that was never written, have nothing to prove; they need not be copied and are no fault.

- **If a bitmap block is lost** (`SPACE.md` 2), it does not show what is in use: then every block of the chunk that it stands for is copied, as if its bit were 1. The bad bitmap block itself (in this chunk, for a RAID-Z data group in a metadata chunk) is copied as it is, so the group stays closed until `repair`. The same when a stripe is moved (section 9).

- **RAID-Z: whole rows.** A row with any bit set is made completely new. A column with a checksum is proved by it. A column without one (freed meanwhile, or preallocated and never written) is computed from the other columns and the parity, *never taken as zeros*: the parity still counts it.
  If it cannot be computed, because another column is missing too and nothing is lost by it, it becomes zeros (flush), then the parity of the row is written again on all members (flush), and only then the cursor goes past the row. If a column *with* a checksum of this row is lost as things are, the parity on the other members stays as it is: a device that is away may have the block that is missing in the calculation, and together with the old parity it gives everything back. Nor is anything written then to a member that is not being rebuilt: what cannot be read there now may be read later. After a power cut in between, the row is made again. This does write over a block that an older commit may still know, but that commit could not read it either.
  **A row without any checksum** (preallocated and never written, for an allocation is written as a whole or not at all) holds nothing: preallocating writes nothing to it, so its parity does not fit. Scrub and `check` do not compare it. A rebuild treats it like any other row, because the checksums can also have been lost by damage (`--trust-data`, `REPAIR.md` 3). With two parities, one missing block and no checksum there are two ways to compute it, and in such a row they give different results. P is used if it is there. Nothing on the other members is changed, and it is no fault; only if a mapping covers the row as *written*, it is listed.
  **What goes into the calculation of a row:** only a block that its checksum proves, or one on a member that is current, or that is being rebuilt with its cursor past this row. Every other block, parity too, counts as missing. A block without a checksum on a member that is behind can be an old one, and nothing shows it; the parity made from it would not fit the other parity, and the next failure would lose data (`model/raidz_row.py`). At most `p` blocks are missing by this rule, so a row that can be read can still be computed.
  The rule is for results that no checksum proves: parity, and columns without a checksum. A column *with* a checksum may be computed from any combination of blocks, because its checksum proves the result; it is written back and flushed before anything else in the row is changed. Then a missing column that belongs to no file may be tried as zeros, which is what was written there if the row was written as a whole; only what a checksum proves is taken from that. A parity on a current member that does not fit the proven columns is made again. All this holds for reading, scrub, moving a stripe and repair too.
- **The cursor counts only** for a device whose newest slot is `cursor_slot`, and only as long as no member has left the current ones since `S` (section 4, "The fence").
- **Any copy with the right CRC is a good copy,** also one on a member that is behind. So the only question for a block is whether a copy with the right CRC exists anywhere.
- **A block with no good copy** does not stop the rebuild. It is copied as it is found, or as zeros if it cannot be read at all, and listed. (The list is not kept over a mount: after a rebuild that was interrupted a scrub gives all of it.) It keeps failing its check. (If zeros pass it, they are what was there.)
- Blocks of a mirror without a checksum (preallocated) are copied as they are from a current member. They are never listed as lost.
- **This holds for every reader that can prove what it gets,** at opening (the device tree), at a mount and later: first the copies on current members, then those on members that are behind.

Later, without a change of the format: in a *mirror*, a member with a base needs only the blocks that are newer than `base_gen`, and those written in place. (Not in RAID-Z: a parity that was written again after a column became zeros is recorded nowhere.)

## 9. Adding, replacing, removing

**Add.** Write zeros to all places where the device has or will have a label (blocks 16 and 48, and the last one both for its size and for the `format_blocks` of an old label). Flush. *Then* zeros to the places of both rings. Flush. Write its labels. Flush. (In another order, a power cut could leave a device that was once removed with its old label and an older slot, which no `GONE` item explains.) Then commit with a new record, state current: the device holds no stripes, so it lacks nothing. It gets its first slot in step 3 of that commit. A crash before leaves a device with a label and without a slot, which no record names; it is ignored and can be added again.
If the slot of that commit is not on it, it has no good slot although `H` calls it current: "damaged", and rebuilt, which is short because it holds nothing.

**Replace.** Allowed for a member that is here only if all chunks stay readable without it. The same, but the commit puts the new `device_uuid` into the record of the old number, state behind, no base, and writes a `GONE` item for the old one: with base, `cursor_slot` and `given_up` of its record or, if it was current, with the commit *before this one* as base (the old device does not get this one). A removal of this number that was begun ends here: the flag and the `MIGRATE` items for moves away from it go in the same commit, because replacing a member means keeping the seat. Then rebuild. **An old device that is here is still read in the same session, until the new one is current:** the others have not been checked for damage, and it can have the only good copy of a block. It counts for nothing without a proof, like a member that is behind, and it is never written. (After a crash it is no source any more: then the rebuild goes on with the others alone.) If the old device comes back, step 3 of section 5 knows it. If it was used alone in between, the pool says so instead of passing over it. (After more than 64 removed or replaced devices, the item of the oldest is gone. If that device comes back it is refused as separate; the message says that it can be such a device. Nothing is lost.)

**Remove.**
1. Check that the other members have room and are enough (`SPACE.md` 5.2), not only for the chunks that exist: so many must be left as a new chunk of the data and of the metadata profile needs at least; commit with the flag "being removed". No new chunks on it. (Stripes of system and metadata chunks may have to be moved before, as in 2, without the flag.)
2. For each chunk on it: a `MIGRATE` item, copy the stripe, new blocks go to both places, then flush every member (as in section 8, step 4), and only then one commit with the changed chunk and without the `MIGRATE` item. For a system chunk the record 17 changes in this commit as well.
   *Copied is what section 8 copies:* every block with its bit set. That includes blocks without an extent item: nodes of volume trees, proved by walking these trees as in step 5 there; and bitmaps (of the chunk itself, and of RAID-Z data groups in a metadata chunk), of which the copy that counts is proved by the group item. The other copy has nothing to prove and need not be copied.
   **If `to` was away or failed in the meantime,** it lacks what was written to the chunk since, also below the cursor, and the rebuild does not know the place (no chunk names it yet). So the move goes on only while `to` is current or being rebuilt, and **the commit that changes the chunk is made only when `to` is current**: otherwise the only good copy could be on a member that no candidate counts as current, and the pool could not be opened any more; and whenever a rebuild of `to` starts with cursor 0 in its record (section 8), or `to` gets another device, a commit puts the cursor of the `MIGRATE` item back to the start of the chunk. That commit comes after step 3 of section 8 and before the cursor of the rebuild or of the move goes forward. (Not earlier: until step 3 is done there may be no group that can be written.)
   **If any other member failed while a part was copied** (the flush shows it), that part is not counted: what came from this member may have been nothing but errors. The cursor stays, the chunk is not changed, and the part is copied again from what is left.
3. Commit without the member, with a `GONE` item as for "replace". Then overwrite its labels, but not if there are blocks without a good copy on any member: the device may become readable later. If the power fails before that, the `GONE` item explains it.

If `to` itself is removed, its `MIGRATE` items go in the same commit as the flag, and another place is chosen.
If the member dies during the removal, its chunks are rebuilt in other places instead of copied, if they can be read.

**A larger device** in place of a smaller one: `device_blocks` is the size of the new one, and the additional space is used for new chunks. `device_blocks` equals `format_blocks` of its label.

## 10. Scrub and check

Scrub reads every copy of every block in use, proves it by the CRC of extent item, checksum item, group item or parent, and writes good over bad. Two copies that both have a right CRC are equal, so there is no question which one is the newer.
A row of RAID-Z: columns first, then the parity, by the rule for calculations in section 8. A column without a checksum that *cannot be read* is computed and written too, if the row has any checksum: it is not needed itself, but the other columns could not be computed without it.
Copies without a proof that differ stay as they are, and are counted. One that cannot be read gets what the others have, if these are the same.

A member that fails during a scrub is left out like in any other write (section 6), and the scrub ends with an error: what was checked there does not count any more. **If a tree with proofs cannot be read** (extents, checksums, or a volume tree), scrub, rebuild and remove end with an error, because a bad copy could go over the only good one: `repair` comes first.

`check` also compares: chunks and groups (one for one), stripes and device sizes, record 17 and the system chunks of the device tree, and that no chunk is on a member that is not in the record.

## 11. Design rationale

| Requirement | Solution |
|---|---|
| Diverged members are detected reliably | sections 2 and 5: base, `trees_id`, fence, and the head written first |
| An outdated copy is never accepted as current | CRC in pointers and extent items |
| No ordering problems when labels are renewed | labels never change |
| Unreadable slots are not ignored | section 5, step 1: the device counts as absent |
| A member of the wrong size is recognised | section 5, step 1 (against its label), and again against its record |
| Labels of two members are never mixed | section 5, step 1 |
| An older slot is never combined with a newer chunk map | section 5, step 4 |
| Every rebuild terminates | section 8, steps 1 – 3 |

## 12. Cases for the tests

Each of these with a power cut at every write, for mirror of 2 and 3 and RAID-Z1 and 2, and by the exhaustive search for all short histories:

1. A member fails during data, flush, first slot, second slot, fence.
2. A member is away, the others go on, it comes back: right after the fence, after 1, 3, 20 commits.
3. A member has one more commit that was never reported; the others went on, or only wrote the fence, or were cut in the fence.
4. Both halves are used alone, one or many times, the same number of times, and come back together; also with a third member that sides with one of them.
5. Rebuild: cut at each step, continued with the same device, with another one, with one from the other half; all others die in the middle.
6. Add, replace, remove cut at each step; the old device comes back, unused or used alone in between; the new device meets the half that does not know it.
7. One member loses writes that it confirmed: only slots, only nodes, everything since a moment (also more than 16 commits ago).
8. RAID-Z: rebuild with rows that are partly freed or partly preallocated; afterwards each other column is read through the parity.
9. `-o part`: the question comes once.
10. Unreadable slot, unreadable label, smaller device.
11. A member that finished its rebuild fails in step 3 of that very commit, after others wrote data during the rebuild; the same with a fence instead.
12. A rebuild that is stopped, restarted and cut in steps 1 – 3, also in the middle of clearing the ring.
13. Three members, each of which was used without the ones before; all come back.
14. A pool and an exact copy of it, used separately, then mixed.
15. A newest slot with an unknown feature on one member, on all, and on one half of a split pool.
16. The same seat given to three devices one after the other, all of which come back.
17. (RAID-Z2) Two members were away while rows with padding were written, and are rebuilt one after the other; then each pair of members is lost.
18. A stripe is being moved; the member that it goes to fails, files are written, it comes back, the move goes on, and then the member that it came from is lost. Also: the rebuild of `to` is stopped in between.
19. A place in one ring of one member cannot be written, at each step: also while another member becomes current, before the fence, and with two members that fail in turn.
20. A mirror of three: a rebuild is stopped, one half goes on writing to the device, then the other half goes on with the rebuild. The same with cursor 0.
21. A stripe is moved to a member that is itself being rebuilt, and the source leaves.
22. A power cut between the head and the fence, after an `fsync`.
23. A pool between `R2` and `R1` (`SPACE.md` 5) loses a member: replace works.
24. A member was removed and is still plugged in; then each node of the device tree is damaged in the newest slot, in turn: the pool opens, or says what is damaged, but never "used in two parts". The same with a member that was replaced, with one that got one commit more that was never reported before it was removed (more than 16 commits ago), and with one that was really used alone after it was removed: this one *is* named. A disk that was added and replaced again after the slot that step 4 uses.
25. A bitmap block that is lost in a chunk that is rebuilt, and in one whose stripe is moved: afterwards the other members are lost in turn, and every file is complete. The group stays closed until `repair`.
26. Two members leave at the same time as a third is missing; a group that has only the leaving ones left.

The model compares after each step: everything that was reported as done is there, or the mount is refused with a reason. Never old data without a message.
