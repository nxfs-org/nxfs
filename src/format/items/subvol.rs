// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

// The subvolume item, and what its fields must say together (FORMAT 7.1).

use super::names::is_name;
use super::{Volume, is_inode, is_subvol};
use crate::format::fields::{Field, layout};
use crate::format::ptr::{PTR_LEN, Ptr40, TreePtr};
use crate::format::registry::*;
use crate::format::{FormatError, Key, MAX_ITEM, MAX_NAME, Result, get_u16, must, put_u16};
use alloc::vec::Vec;

pub const SUBVOL_READ_ONLY: u32 = 1;
pub const SUBVOL_DELETED: u32 = 1 << 1;
pub const SUBVOL_RECEIVING: u32 = 1 << 2;
pub const SUBVOL_ENCRYPTED: u32 = 1 << 3;
/// There may be unfinished work in it.
pub const SUBVOL_WORK: u32 = 1 << 4;
/// A small reader can always read it.
pub const SUBVOL_BASIC: u32 = 1 << 5;
/// Whoever does not know one of these flags cannot understand what is in the subvolume
/// (FORMAT 7.1): `Unsupported`. There is none yet.
pub const SUBVOL_NEEDS: u32 = !0 << 16;
/// Flags of later versions.
pub const SUBVOL_UNKNOWN: u32 = !((1 << 6) - 1);

/// How far a deletion has come (FORMAT 7.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cursor {
    pub key: Key,
    /// 0: an item. Else the node at this level less one, of which everything
    /// has been given back.
    pub level: u8,
    /// Run of an attribute value.
    pub index: u16,
}

impl Cursor {
    pub const BEGIN: Cursor = Cursor {
        key: Key::FIRST,
        level: 0,
        index: 0,
    };
}

impl Field for Cursor {
    const SIZE: usize = 24;
    fn get(b: &[u8], off: usize) -> Self {
        Cursor {
            key: Key::new(u64::get(b, off), b[off + 16], u64::get(b, off + 8)),
            level: b[off + 17],
            index: get_u16(b, off + 18),
        }
    }
    /// (The last 4 bytes are reserved and stay.)
    fn put(self, b: &mut [u8], off: usize) {
        self.key.objectid.put(b, off);
        self.key.offset.put(b, off + 8);
        b[off + 16] = self.key.ty;
        b[off + 17] = self.level;
        put_u16(b, off + 18, self.index);
    }
}

layout! {
    /// `(subvol, SUBVOL, 0)`.
    SubvolRef, SubvolMut, SUBVOL_FIELDS, len 176;
    0 tree set_tree: Ptr40;
    40 uuid set_uuid: [u8; 16];
    56 parent set_parent: u64;
    64 birth set_birth: u64;
    72 created_seconds set_created_seconds: i64;
    80 created_nanos set_created_nanos: u32;
    84 flags set_flags: u32;
    88 next_ino set_next_ino: u64;
    96 last_snapshot set_last_snapshot: u64;
    104 fixed_len set_fixed_len: u16;
    106 name_len set_name_len: u8;
    108 state set_state: u32;
    112 dir_hash_key set_dir_hash_key: [u8; 16];
    128 pending_ino set_pending_ino: u64;
    136 cursor set_cursor: Cursor;
    160 crypt_root set_crypt_root: u64;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Living,
    Deleted,
    Receiving,
}

/// What a subvolume is, if everything in its item says the same.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status {
    pub state: State,
    pub encrypted: bool,
}

impl Status {
    /// Make the fields of subvolume `number` agree with this. What does not tell
    /// the state or the encryption stays, and so does the node that the root
    /// pointer names, but for an encrypted one that is being deleted. An
    /// encrypted one shows nothing of its inside.
    pub fn write(self, item: &mut [u8], number: u64) -> Result<()> {
        let kind = match self.encrypted {
            true => NODE_ENCRYPTED,
            false => NODE_PLAIN,
        };
        let old = SubvolRef::parse(item)?;
        let root = match old.tree().0.is_none() || self.encrypted && self.state == State::Deleted {
            true => TreePtr::NONE,
            false => old.root_as(kind),
        };
        let (flag, state) = match self.state {
            State::Living => (0, STATE_LIVING),
            State::Deleted => (SUBVOL_DELETED, STATE_DELETED),
            State::Receiving => (SUBVOL_RECEIVING, STATE_RECEIVING),
        };
        let mut flags = old.flags() & !(SUBVOL_DELETED | SUBVOL_RECEIVING | SUBVOL_ENCRYPTED);
        flags |= flag;
        if self.encrypted {
            flags |= SUBVOL_ENCRYPTED;
        }
        let mut new = SubvolMut::over(item)?;
        new.set_tree(Ptr40(root))
            .set_flags(flags)
            .set_state(state)
            .set_crypt_root(if self.encrypted { number } else { 0 });
        if self.state == State::Living {
            new.set_cursor(Cursor::BEGIN);
        }
        if self.encrypted {
            new.set_next_ino(0)
                .set_pending_ino(0)
                .set_dir_hash_key([0; 16]);
        }
        Ok(())
    }
}

impl<'a> SubvolRef<'a> {
    /// Largest `fixed_len`, so that every name still fits.
    pub const MAX_FIXED: usize = MAX_ITEM - MAX_NAME;

    /// Can the parts be found? Whether they fit together: `status`.
    pub fn parse(b: &'a [u8]) -> Result<Self> {
        let s = Self::over(b)?;
        let fixed = usize::from(s.fixed_len());
        must(
            (Self::LEN..=Self::MAX_FIXED).contains(&fixed)
                && fixed + usize::from(s.name_len()) == b.len(),
            "subvolume: length",
        )?;
        Ok(s)
    }

    pub fn name(&self) -> &'a [u8] {
        self.0.get(self.fixed_len().into()..).unwrap_or(&[])
    }

    pub fn has(&self, flag: u32) -> bool {
        self.flags() & flag != 0
    }

    /// Whether what is in it can be understood. (Its name and its place in the list of
    /// subvolumes are what they always are.)
    pub fn understood(flags: u32) -> Result<()> {
        match flags & SUBVOL_NEEDS {
            0 => Ok(()),
            needs => Err(FormatError::Unsupported {
                what: "flag of a subvolume",
                number: needs.trailing_zeros().into(),
            }),
        }
    }

    /// The root pointer, if it is one of this kind.
    pub fn root_as(&self, kind: u8) -> TreePtr {
        let mut p = self.tree().0;
        p.kind = kind;
        p.tag = match kind {
            NODE_ENCRYPTED => Field::get(self.0, PTR_LEN),
            _ => [0; 16],
        };
        p
    }

    /// How many of the fields besides the root pointer say that it is encrypted.
    pub fn encryption_marks(&self) -> usize {
        usize::from(self.has(SUBVOL_ENCRYPTED)) + usize::from(self.crypt_root() != 0)
    }

    /// Whether any field says so.
    pub fn may_be_encrypted(&self) -> bool {
        let root = self.tree().0;
        self.encryption_marks() > 0 || !root.is_none() && root.kind == NODE_ENCRYPTED
    }

    /// The state of a plain one, also if its flags and its field `state` contradict each
    /// other (REPAIR 2). `None`: nobody can tell.
    pub fn plain_state(&self) -> Option<State> {
        let (deleted, receiving) = (self.has(SUBVOL_DELETED), self.has(SUBVOL_RECEIVING));
        let begun = self.tree().0.is_none() || self.cursor() != Cursor::BEGIN;
        match (self.state(), deleted, receiving) {
            (STATE_LIVING, true, _) if begun => None,
            (STATE_LIVING, ..) => Some(State::Living),
            (STATE_DELETED, ..) => Some(State::Deleted),
            (STATE_RECEIVING, ..) => Some(State::Receiving),
            (_, false, false) => Some(State::Living),
            (_, true, false) => Some(State::Deleted),
            (_, false, true) => Some(State::Receiving),
            (_, true, true) => None,
        }
    }

    /// The places that tell the state and the signs of encryption must agree.
    /// If they do not, no work is done in it or on it.
    pub fn status(&self, vol: &Volume, number: u64) -> Result<Status> {
        let state = match (
            self.has(SUBVOL_DELETED),
            self.has(SUBVOL_RECEIVING),
            self.state(),
        ) {
            (false, false, STATE_LIVING) => State::Living,
            (true, false, STATE_DELETED) => State::Deleted,
            (false, true, STATE_RECEIVING) => State::Receiving,
            _ => return Err(FormatError::Damaged("subvolume: flags and state")),
        };
        let deleted = state == State::Deleted;
        let tree = self.tree().0;
        if !tree.is_none() {
            vol.check_ptr(&tree)?;
        }
        let kind = if tree.is_none() { 0 } else { tree.kind };
        let encrypted = match (self.has(SUBVOL_ENCRYPTED), kind) {
            (false, NODE_PLAIN) => false,
            (false, 0) if deleted => false,
            (true, NODE_ENCRYPTED) if !deleted => true,
            (true, 0) if deleted => true,
            _ => return Err(FormatError::Damaged("subvolume: signs of encryption")),
        };
        must(
            !(encrypted && state == State::Receiving),
            "subvolume: encrypted and receiving",
        )?;
        let owner = self.crypt_root();
        if encrypted && owner != number && is_subvol(owner) && vol.later {
            // A snapshot of a later version, with the keys of its origin.
            return Err(FormatError::Unsupported {
                what: "key owner of a subvolume",
                number: owner,
            });
        }
        must(
            owner == if encrypted { number } else { 0 },
            "subvolume: signs of encryption",
        )?;
        must(
            state != State::Living || self.cursor() == Cursor::BEGIN,
            "subvolume: living, but a deletion has begun",
        )?;
        Ok(Status { state, encrypted })
    }

    /// Although `status` failed: its root is a plain node that the pointer
    /// proves, and nothing has begun to delete it. So it can be mounted
    /// read-only.
    pub fn is_still_readable(&self, vol: &Volume) -> bool {
        let tree = self.tree().0;
        self.state() == STATE_LIVING
            && self.cursor() == Cursor::BEGIN
            && tree.kind == NODE_PLAIN
            && vol.check_ptr(&tree).is_ok()
    }

    /// The first field that is outside its range and hides nothing.
    /// `next_ino` is not asked here: `check` knows the numbers in use.
    pub fn odd_field(&self, vol: &Volume) -> Option<&'static str> {
        let encrypted = self.has(SUBVOL_ENCRYPTED);
        let must_be = [
            (
                self.name().is_empty() || is_name(self.name()),
                "subvolume: name",
            ),
            (
                (1..=vol.generation).contains(&self.birth()),
                "subvolume: number of birth",
            ),
            (
                self.created_nanos() < 1_000_000_000,
                "subvolume: creation time",
            ),
            (
                // A snapshot was the result of one when it was made.
                (self.birth()..=vol.generation).contains(&self.last_snapshot())
                    || self.last_snapshot() == 0 && self.parent() == 0,
                "subvolume: last snapshot",
            ),
            (
                !(encrypted && self.has(SUBVOL_BASIC)),
                "subvolume: encrypted, but for small readers",
            ),
            (
                encrypted || self.pending_ino() == 0 || is_inode(self.pending_ino()),
                "subvolume: inode with unfinished work",
            ),
            (
                self.parent() == 0 || is_subvol(self.parent()),
                "subvolume: parent",
            ),
            (
                vol.later || Self::understood(self.flags()).is_ok(),
                "subvolume: flag that no feature of the volume explains",
            ),
            (
                !encrypted
                    || self.next_ino() == 0
                        && self.pending_ino() == 0
                        && self.dir_hash_key() == [0; 16],
                "subvolume: encrypted, but shows something of its inside",
            ),
        ];
        must_be.iter().find(|(right, _)| !right).map(|&(_, n)| n)
    }

    /// The same item with another name. `None`: this is no name.
    pub fn renamed(&self, name: &[u8]) -> Option<Vec<u8>> {
        if !is_name(name) {
            return None;
        }
        let mut v = self.0.get(..self.fixed_len().into())?.to_vec();
        SubvolMut::over(&mut v).ok()?.set_name_len(name.len() as u8);
        v.extend_from_slice(name);
        Some(v)
    }
}

/// The item of a new subvolume: lengths and name. All else is 0 and must be
/// set. The name can be empty: that of the first subvolume.
pub fn new_subvol(name: &[u8]) -> Option<Vec<u8>> {
    if !name.is_empty() && !is_name(name) {
        return None;
    }
    let mut v = SubvolRef::blank();
    SubvolMut(&mut v)
        .set_fixed_len(SubvolRef::LEN as u16)
        .set_name_len(name.len() as u8);
    v.extend_from_slice(name);
    Some(v)
}
