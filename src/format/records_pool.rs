// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

// What stands in record 16 and record 17 of the commit slot: the members of a
// pool (POOLS 2) and its system chunks (POOLS 3).

use super::fields::layout;
use super::items::Volume;
use super::items::device::{CHUNK_SYSTEM, ChunkRef};
use super::registry::*;
use super::{
    END_DEVICE, FormatError, Key, MAX_MEMBERS, MAX_TOTAL_BLOCKS, MIN_TOTAL_BLOCKS,
    POOL_TOTAL_BLOCKS, Result, must,
};
use alloc::vec::Vec;

/// The member is being removed.
pub const MEMBER_REMOVING: u8 = 1;
/// System chunks of a pool.
pub const MAX_SYSTEM_CHUNKS: usize = 8;
/// A writer makes no smaller system chunk (SPACE 5 counts on that).
pub const MIN_SYSTEM_CHUNK: u64 = 2048;

layout! {
    /// Record 16 begins with this; the members follow.
    MembersHeadRef, MembersHeadMut, MEMBERS_HEAD_FIELDS, len 32;
    0 next_device_id set_next_device_id: u16;
    2 count set_count: u16;
    4 data_profile set_data_profile: u8;
    5 metadata_profile set_metadata_profile: u8;
    6 entry_len set_entry_len: u16;
}

layout! {
    /// One member. A later version may have longer ones.
    MemberRef, MemberMut, MEMBER_FIELDS, len 96;
    0 device_uuid set_device_uuid: [u8; 16];
    16 device_id set_device_id: u16;
    18 state set_state: u8;
    19 flags set_flags: u8;
    24 device_blocks set_device_blocks: u64;
    32 base_gen set_base_gen: u64;
    40 base_id set_base_id: u64;
    48 base_parent set_base_parent: u64;
    56 base_trees set_base_trees: u64;
    64 base_parent_trees set_base_parent_trees: u64;
    72 cursor set_cursor: u64;
    80 cursor_slot set_cursor_slot: u64;
    88 given_up set_given_up: u64;
}

impl MemberRef<'_> {
    pub fn is_current(&self) -> bool {
        self.state() == MEMBER_CURRENT
    }

    /// Alone: `next` is `next_device_id`, `generation` that of the slot.
    fn check(&self, next: u16, generation: u64) -> Result<()> {
        must(self.device_uuid() != [0; 16], "member: device uuid")?;
        // (`next` is at most 65,535, so 65,535 is never a number.)
        must(self.device_id() < next, "member: number")?;
        must(
            (MIN_TOTAL_BLOCKS..=MAX_TOTAL_BLOCKS).contains(&self.device_blocks()),
            "member: size",
        )?;
        let (id, trees) = (self.base_id(), self.base_trees());
        let parents = [self.base_parent(), self.base_parent_trees()];
        let no_base = self.base_gen() == 0 && id == 0 && trees == 0 && parents == [0; 2];
        match self.state() {
            MEMBER_CURRENT => must(
                no_base && self.cursor() == 0 && self.given_up() == 0,
                "member: current, but with a base",
            ),
            MEMBER_BEHIND => {
                // The base is an older commit than the one that names it, and
                // the id of a commit is never 0.
                let base = (1..generation).contains(&self.base_gen()) && id != 0 && trees != 0;
                must(no_base || base, "member: base")?;
                must(self.cursor() <= POOL_TOTAL_BLOCKS, "member: cursor")?;
                must(
                    self.cursor() == 0 || self.cursor_slot() != 0,
                    "member: cursor without its slot",
                )
            }
            _ => Err(FormatError::Damaged("member: state")),
        }
    }
}

/// Record 16.
#[derive(Clone, Copy, Debug)]
pub struct Members<'a>(&'a [u8]);

impl<'a> Members<'a> {
    /// `generation` is that of the slot.
    pub fn parse(data: &'a [u8], generation: u64) -> Result<Self> {
        let m = Self::with_right_length(data)?;
        let head = m.head();
        must(
            (1..=MAX_MEMBERS).contains(&head.count().into()),
            "members: how many",
        )?;
        check_profiles(head.data_profile(), head.metadata_profile())?;
        for (i, one) in m.iter().enumerate() {
            one.check(head.next_device_id(), generation)?;
            must(
                m.iter().take(i).all(|o| {
                    o.device_id() != one.device_id() && o.device_uuid() != one.device_uuid()
                }),
                "members: one of them twice",
            )?;
        }
        must(m.iter().any(|o| o.is_current()), "members: none is current")?;
        Ok(m)
    }

    /// Only so much that no access can go wrong.
    fn with_right_length(data: &'a [u8]) -> Result<Self> {
        let head = MembersHeadRef::over(data)?;
        let len = usize::from(head.entry_len());
        must(len >= MemberRef::LEN, "members: length of an entry")?;
        // (Two numbers of 16 bits: no overflow.)
        must(
            data.len() - MembersHeadRef::LEN == len * usize::from(head.count()),
            "members: length of the record",
        )?;
        Ok(Members(data))
    }

    pub fn head(&self) -> MembersHeadRef<'a> {
        MembersHeadRef(self.0)
    }

    pub fn iter(&self) -> impl Iterator<Item = MemberRef<'a>> + Clone + use<'a> {
        self.0[MembersHeadRef::LEN..]
            .chunks_exact(self.head().entry_len().into())
            .map(MemberRef)
    }

    /// The member on seat `device_id`: what a stripe names.
    pub fn seat(&self, device_id: u16) -> Option<MemberRef<'a>> {
        self.iter().find(|m| m.device_id() == device_id)
    }

    /// The member that is this device. Two slots are compared with this, never
    /// with the seat.
    pub fn device(&self, device_uuid: &[u8; 16]) -> Option<MemberRef<'a>> {
        self.iter().find(|m| m.device_uuid() == *device_uuid)
    }
}

/// RAID-Z is for data only, and the metadata beside it is mirrored.
fn check_profiles(data: u8, metadata: u8) -> Result<()> {
    for p in [data, metadata] {
        match p {
            PROFILE_SINGLE..=PROFILE_RAIDZ2 => {}
            0 => return Err(FormatError::Damaged("members: profile")),
            p => {
                return Err(FormatError::Unsupported {
                    what: "profile of a pool",
                    number: p.into(),
                });
            }
        }
    }
    must(
        matches!(
            (data, metadata),
            (_, PROFILE_MIRROR2 | PROFILE_MIRROR3)
                | (PROFILE_SINGLE..=PROFILE_MIRROR3, PROFILE_SINGLE)
        ),
        "members: profile of the metadata",
    )
}

/// Record 16 of a pool that has no member yet.
pub fn new_members(data_profile: u8, metadata_profile: u8) -> Vec<u8> {
    let mut v = MembersHeadRef::blank();
    MembersHeadMut(&mut v)
        .set_data_profile(data_profile)
        .set_metadata_profile(metadata_profile)
        .set_entry_len(MemberRef::LEN as u16);
    v
}

/// Record 16 with one member more, which is current and gets the next number.
/// `None`: there are 16, or no number is left. All other bytes stay.
pub fn add_member(
    data: &[u8],
    device_uuid: [u8; 16],
    device_blocks: u64,
) -> Result<Option<Vec<u8>>> {
    let head = Members::with_right_length(data)?.head();
    let (id, count) = (head.next_device_id(), head.count());
    if usize::from(count) >= MAX_MEMBERS || id == END_DEVICE {
        return Ok(None);
    }
    let mut v = data.to_vec();
    v.resize(data.len() + usize::from(head.entry_len()), 0);
    MembersHeadMut(&mut v)
        .set_count(count + 1)
        .set_next_device_id(id + 1);
    MemberMut(&mut v[data.len()..])
        .set_device_uuid(device_uuid)
        .set_device_id(id)
        .set_state(MEMBER_CURRENT)
        .set_device_blocks(device_blocks);
    Ok(Some(v))
}

/// Record 16 without the member on this seat. All other bytes stay, and the
/// number is not used again.
pub fn remove_member(data: &[u8], device_id: u16) -> Result<Vec<u8>> {
    let m = Members::with_right_length(data)?;
    let mut v = data[..MembersHeadRef::LEN].to_vec();
    let mut count = 0;
    for one in m.iter().filter(|o| o.device_id() != device_id) {
        v.extend_from_slice(one.bytes());
        count += 1;
    }
    MembersHeadMut(&mut v).set_count(count);
    Ok(v)
}

/// The member on this seat, to change single fields of it.
pub fn member_mut(data: &mut [u8], device_id: u16) -> Result<Option<MemberMut<'_>>> {
    let len = Members::with_right_length(data)?.head().entry_len();
    Ok(data[MembersHeadRef::LEN..]
        .chunks_exact_mut(len.into())
        .map(MemberMut)
        .find(|m| m.as_ref().device_id() == device_id))
}

layout! {
    /// Record 17 begins with this.
    SystemHeadRef, SystemHeadMut, SYSTEM_HEAD_FIELDS, len 8;
    0 count set_count: u16;
}

layout! {
    /// One system chunk in record 17. The value of its CHUNK item follows.
    SystemEntryRef, SystemEntryMut, SYSTEM_ENTRY_FIELDS, len 24;
    0 start set_start: u64;
    8 length set_length: u64;
    16 value_len set_value_len: u16;
}

/// A system chunk that was checked.
#[derive(Clone, Copy, Debug)]
pub struct SystemChunk<'a> {
    pub start: u64,
    pub length: u64,
    pub chunk: ChunkRef<'a>,
}

impl SystemChunk<'_> {
    pub fn contains(&self, block: u64) -> bool {
        block >= self.start && block - self.start < self.length
    }

    /// It can be used all the same.
    pub fn odd_field(&self) -> Option<&'static str> {
        (self.length < MIN_SYSTEM_CHUNK).then_some("system chunk: smaller than any version makes")
    }
}

/// The entries of record 17 as bytes, with the zeros behind each.
fn system_entries(data: &[u8]) -> Result<Vec<SystemEntryRef<'_>>> {
    let count = usize::from(SystemHeadRef::over(data)?.count());
    must(
        (1..=MAX_SYSTEM_CHUNKS).contains(&count),
        "system chunks: how many",
    )?;
    let mut rest = &data[SystemHeadRef::LEN..];
    let mut list = Vec::with_capacity(count);
    for _ in 0..count {
        let n = usize::from(SystemEntryRef::over(rest)?.value_len());
        let (one, next) = rest
            .split_at_checked(SystemEntryRef::LEN + n.next_multiple_of(8))
            .ok_or(FormatError::Damaged("system chunks: an entry is cut off"))?;
        list.push(SystemEntryRef(one));
        rest = next;
    }
    must(rest.is_empty(), "system chunks: length of the record")?;
    Ok(list)
}

/// Record 17. Whether the stripes fit the members: `slot_pool::check_pool_slot`.
pub fn system_chunks<'a>(vol: &Volume, data: &'a [u8]) -> Result<Vec<SystemChunk<'a>>> {
    let mut list: Vec<SystemChunk<'a>> = Vec::new();
    for e in system_entries(data)? {
        let (start, length) = (e.start(), e.length());
        let value = &e.bytes()[SystemEntryRef::LEN..][..e.value_len().into()];
        let chunk = ChunkRef::parse(vol, Key::new(start, CHUNK, length), value)?;
        must(
            chunk.holds() == CHUNK_SYSTEM,
            "system chunks: another chunk",
        )?;
        // Each begins with a group and is at most as long as one.
        must(
            list.iter().all(|c| c.start != start),
            "system chunks: one of them twice",
        )?;
        list.push(SystemChunk {
            start,
            length,
            chunk,
        });
    }
    Ok(list)
}

/// Record 17 with another value for the chunk that begins at `start`: its
/// length and its item. A chunk that is not there is added; `None` takes it
/// out. All other bytes stay. `data` is empty if there is no record yet. The
/// result is `None` if there would be more than 8 chunks, or none.
pub fn set_system_chunk(
    data: &[u8],
    start: u64,
    new: Option<(u64, &ChunkRef<'_>)>,
) -> Result<Option<Vec<u8>>> {
    let (mut v, old) = if data.is_empty() {
        (SystemHeadRef::blank(), Vec::new())
    } else {
        // (This asks first whether there are so many bytes.)
        let old = system_entries(data)?;
        (data[..SystemHeadRef::LEN].to_vec(), old)
    };
    let mut new = new;
    let mut count = 0;
    for e in old {
        if e.start() != start {
            v.extend_from_slice(e.bytes());
        } else if let Some((length, chunk)) = new.take() {
            append_system_chunk(&mut v, e.bytes(), start, length, chunk);
        } else {
            continue;
        }
        count += 1;
    }
    if let Some((length, chunk)) = new {
        append_system_chunk(&mut v, &SystemEntryRef::blank(), start, length, chunk);
        count += 1;
    }
    SystemHeadMut(&mut v).set_count(count);
    Ok((1..=MAX_SYSTEM_CHUNKS).contains(&count.into()).then_some(v))
}

/// `old` has the reserved bytes of the entry from before.
fn append_system_chunk(v: &mut Vec<u8>, old: &[u8], start: u64, length: u64, chunk: &ChunkRef<'_>) {
    let (at, value) = (v.len(), chunk.bytes());
    v.extend_from_slice(&old[..SystemEntryRef::LEN]);
    // (The value of a chunk has at most 168 bytes.)
    SystemEntryMut(&mut v[at..])
        .set_start(start)
        .set_length(length)
        .set_value_len(value.len() as u16);
    v.extend_from_slice(value);
    v.resize(v.len().next_multiple_of(8), 0);
}
