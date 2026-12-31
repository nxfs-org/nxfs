// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;
use crate::format::items::crypt::CryptMetaMut;
use crate::format::items::subvol::{SUBVOL_WORK, SubvolMut, SubvolRef};
use crate::format::node::HeadRef;
use crate::format::ptr::Ptr40;

fn mark_key(ino: u64) -> Key {
    Key::new(0, T_PENDING, ino)
}

impl<D: BlockDevice> Store<D> {
    /// Mark `ino` in subvolume `sv` for unfinished work (FORMAT 7.5); marking it
    /// twice is the same as once. Such a mark has one meaning only: the inode
    /// has extents to free, all if it has no link, else those behind its end.
    pub(crate) fn mark_set(&mut self, sv: u64, ino: u64) -> Result<()> {
        if self.mark_has(sv, ino)? {
            return Ok(());
        }
        self.insert(sv, mark_key(ino), &[])?;
        self.work_flag(sv, true)
    }

    /// The same without a new item, in the one place that a subvolume has for it
    /// (SPACE 5). `false`: another inode stands there, whose work comes first.
    pub(crate) fn mark_set_in_field(&mut self, sv: u64, ino: u64) -> Result<bool> {
        if self.mark_has(sv, ino)? {
            return Ok(true);
        }
        if self.pending_ino(sv)? != 0 {
            return Ok(false);
        }
        self.set_pending_ino(sv, ino)?;
        self.work_flag(sv, true)?;
        Ok(true)
    }

    pub(crate) fn mark_has(&mut self, sv: u64, ino: u64) -> Result<bool> {
        Ok(self.get(sv, &mark_key(ino))?.is_some() || self.pending_ino(sv)? == ino)
    }

    /// Remove the mark of `ino`; `false` if there was none.
    pub(crate) fn mark_clear(&mut self, sv: u64, ino: u64) -> Result<bool> {
        let mut had = self.delete(sv, &mark_key(ino))?;
        if ino != 0 && self.pending_ino(sv)? == ino {
            self.set_pending_ino(sv, 0)?;
            had = true;
        }
        if had && self.next_mark(sv, 0)?.is_none() {
            self.work_flag(sv, false)?;
        }
        Ok(had)
    }

    /// The first marked inode from `ino` on.
    pub(crate) fn next_mark(&mut self, sv: u64, ino: u64) -> Result<Option<u64>> {
        let next = self.first_in(sv, &mark_key(ino), &Key::all_of(0, T_PENDING).1)?;
        let item = next.map(|(k, _)| k.offset);
        let field = Some(self.pending_ino(sv)?).filter(|&f| f != 0 && f >= ino);
        Ok(item.into_iter().chain(field).min())
    }

    /// All marked inodes.
    pub(crate) fn all_marks(&mut self, sv: u64) -> Result<BTreeSet<u64>> {
        let mut all = BTreeSet::new();
        let mut from = Some(0);
        while let Some(ino) = from
            && let Some(ino) = self.next_mark(sv, ino)?
        {
            all.insert(ino);
            from = ino.checked_add(1);
        }
        Ok(all)
    }

    #[cfg(test)]
    pub(crate) fn marks(&mut self, sv: u64) -> Vec<u64> {
        self.all_marks(sv).unwrap().into_iter().collect()
    }

    /// The field of subvolume `sv` for one marked inode, or 0. In an encrypted one
    /// it stands inside, where only the key leads to.
    pub(crate) fn pending_ino(&self, sv: u64) -> Result<u64> {
        let (tree, key) = self.pending_place(sv);
        self.get_with_shared(tree, &key, |v| {
            let v = v.ok_or(NxfsError::Corrupted)?;
            if tree == ROOT_TREE {
                Ok(SubvolRef::parse(v)?.pending_ino())
            } else {
                Ok(super::super::fs::CryptMetaItem::decode(v)?.pending_ino)
            }
        })
    }

    fn set_pending_ino(&mut self, sv: u64, ino: u64) -> Result<()> {
        let (tree, key) = self.pending_place(sv);
        let mut item = self.get(tree, &key)?.ok_or(NxfsError::Corrupted)?;
        if tree == ROOT_TREE {
            SubvolMut::over(&mut item)?.set_pending_ino(ino);
        } else {
            super::super::fs::CryptMetaItem::decode(&item)?;
            CryptMetaMut::over(&mut item)?.set_pending_ino(ino);
        }
        self.insert(tree, key, &item)
    }

    fn pending_place(&self, sv: u64) -> (u64, Key) {
        if self.is_encrypted_tree(sv) {
            (sv, Key::new(0, T_CRYPT_META, 0))
        } else {
            (ROOT_TREE, Key::new(sv, T_SUBVOL, 0))
        }
    }

    /// Set or clear the flag that says that subvolume `sv` may have marks.
    pub(crate) fn work_flag(&mut self, sv: u64, on: bool) -> Result<()> {
        // (Of a new tree nobody knows until it takes the place of the old one.)
        if self.is_in_new_tree() {
            return Ok(());
        }
        let key = Key::new(sv, T_SUBVOL, 0);
        let mut item = self.get(ROOT_TREE, &key)?.ok_or(NxfsError::Corrupted)?;
        let flags = SubvolRef::parse(&item)?.flags();
        let new = if on {
            flags | SUBVOL_WORK
        } else {
            flags & !SUBVOL_WORK
        };
        if new == flags {
            return Ok(());
        }
        SubvolMut::over(&mut item)?.set_flags(new);
        self.insert(ROOT_TREE, key, &item)
    }

    /// Key for the hashes of names, attributes and further links in the
    /// selected subvolume. That of an encrypted one comes from its master key,
    /// that of a plain one stands in its item (FORMAT 7.1).
    pub(crate) fn dir_hash_key_for_selected(&self) -> Result<[u8; 16]> {
        self.dir_hash_key_for(self.selected)
    }

    /// The same for subvolume `id`.
    pub(crate) fn dir_hash_key_for(&self, id: u64) -> Result<[u8; 16]> {
        if let Some(keys) = self.get_crypt_keys(id) {
            return Ok(*keys.dirhash.as_bytes());
        }
        if self.name_key.0 == id {
            return Ok(self.name_key.1);
        }
        self.read_name_key(id)
    }

    pub(super) fn read_name_key(&self, id: u64) -> Result<[u8; 16]> {
        self.get_with_shared(ROOT_TREE, &Key::new(id, T_SUBVOL, 0), |v| {
            let v = v.ok_or(NxfsError::Corrupted)?;
            super::super::fs::SubvolItem::to_open(&self.subvol_view(id, v)?, id, self.later)?;
            super::super::fs::SubvolItem::dir_hash_key_of(v)
        })
    }

    /// See `unknown_is_damage`.
    pub(crate) fn begin_repair(&mut self, on: bool) {
        self.unknown_is_damage = on && !self.later;
    }

    /// The item of subvolume `id` as it is in truth (`seen_through`, `right_roots`).
    pub(crate) fn subvol_view<'a>(&self, id: u64, item: &'a [u8]) -> Result<Cow<'a, [u8]>> {
        let (found, root) = (self.seen_through.get(&id), self.right_roots.get(&id));
        if found.is_none() && root.is_none() {
            return Ok(Cow::Borrowed(item));
        }
        let mut item = try_vec_from_slice(item)?;
        if let Some(root) = root {
            SubvolMut::over(&mut item)?.set_tree(Ptr40(*root));
        }
        if let Some(found) = found {
            found.ok_or(NxfsError::Corrupted)?.write(&mut item, id)?;
        }
        Ok(Cow::Owned(item))
    }

    /// Of what kind the root node of subvolume `id` is that the pointer in `item`
    /// names, whatever kind that pointer has. `None`: it is that node in no copy.
    #[inline(never)]
    pub(crate) fn kind_of_root(&self, id: u64, item: &[u8]) -> Result<Option<u8>> {
        let item = SubvolRef::parse(item)?;
        let plain = Self::root_expect(id, item.root_as(NODE_PLAIN));
        let mut found = Ok(None);
        for (kind, r) in [
            (NODE_PLAIN, self.with_node(&plain, |_| Ok(()))),
            (
                NODE_ENCRYPTED,
                self.check_closed_root(id, &item.root_as(NODE_ENCRYPTED)),
            ),
        ] {
            match r {
                Ok(()) => return Ok(Some(kind)),
                Err(NxfsError::Corrupted) => {}
                Err(e) => found = Err(e),
            }
        }
        found
    }

    /// The root node that `item` of subvolume `id` names, if it is there, and its owner:
    /// a plain one can be that of the origin.
    pub(crate) fn top_node(&self, id: u64, item: &[u8]) -> Result<Option<(u64, TreePtr)>> {
        let Some(kind) = self.kind_of_root(id, item)? else {
            return Ok(None);
        };
        let top = SubvolRef::parse(item)?.root_as(kind);
        let owner = match kind {
            NODE_PLAIN => self.with_node(&Self::root_expect(id, top), |n| Ok(n.owner))?,
            _ => id,
        };
        Ok(Some((owner, top)))
    }

    /// Whether `tree` is the tree of an encrypted subvolume or its tag tree, in
    /// this session or transaction.
    #[inline]
    pub(crate) fn is_encrypted_tree(&self, tree: u64) -> bool {
        self.is_tree_unlocked(tree)
            || self
                .txn
                .as_ref()
                .and_then(|t| t.roots.get(&tree))
                .is_some_and(|p| p.kind == NODE_ENCRYPTED)
    }

    /// Encrypt one 4096-byte data block in place for unlocked encryption root
    /// `root`, returning its detached 16-byte GCM-SIV tag.
    #[inline(never)]
    pub(crate) fn seal_data_block_for(
        &self,
        root: u64,
        block: u64,
        write_gen: u64,
        buf: &mut [u8; BLOCK],
    ) -> Result<[u8; TAG_LEN]> {
        let Some(keys) = self.get_crypt_keys(root) else {
            buf.zeroize();
            return Err(NxfsError::Locked);
        };
        seal_data_block(
            &keys.data,
            &self.label.volume_uuid,
            root,
            block,
            write_gen,
            buf,
        )
    }

    /// Whether `key` opens the root node of the encrypted subvolume `id`, before
    /// it is kept for this session.
    #[inline(never)]
    pub(crate) fn verify_encrypted_root_with_key(
        &self,
        id: u64,
        ptr: TreePtr,
        key: &NodeKey,
    ) -> Result<()> {
        let uuid = self.label.volume_uuid;
        let exp = Expect::root(id, ptr).of(TreeSort::Encrypted);
        self.look_at(ptr.block, |b| {
            closed_node::open(key, b, &uuid, &exp).map(|mut n| zeroize_node_plaintext(&mut n))
        })
    }

    /// The same with the key that was given for `id` in this session: whether it proves
    /// the root node that `item` names, whatever else that says.
    pub(crate) fn key_proves_root(&self, id: u64, item: &[u8]) -> Result<bool> {
        let ptr = SubvolRef::parse(item)?.root_as(NODE_ENCRYPTED);
        let Some(keys) = self.get_crypt_keys(id).filter(|_| !ptr.is_none()) else {
            return Ok(false);
        };
        match self.verify_encrypted_root_with_key(id, ptr, &keys.node) {
            // (That says nothing about it.)
            Err(e @ NxfsError::Io) => Err(e),
            r => Ok(but_no_mem(r)?.is_some()),
        }
    }

    /// Without a key: whether the root node of the encrypted subvolume `id` is
    /// the one that `ptr` means, as far as that can be seen.
    #[inline(never)]
    pub(crate) fn check_closed_root(&self, id: u64, ptr: &TreePtr) -> Result<()> {
        self.check_closed(
            id,
            (ptr.block, ptr.level, ptr.generation),
            ptr.crc,
            Some(ptr),
        )
    }

    /// Without a key: whether an encrypted node of `owner` stands at `block`,
    /// `at` (block, level, generation) and with `crc`, as its extent item says. With `root` it must be the node that this
    /// pointer in the subvolume item means.
    #[inline(never)]
    pub(crate) fn check_closed(
        &self,
        owner: u64,
        at: (u64, u8, u64),
        crc: u32,
        root: Option<&TreePtr>,
    ) -> Result<()> {
        let uuid = self.label.volume_uuid;
        self.look_at(at.0, |b| {
            if HeadRef::over(b)?.crc() != crc {
                return Err(NxfsError::Corrupted);
            }
            closed_node::stands_here(b, &uuid, owner, at, root)
        })
    }

    /// `accept` for a copy of `block`, outside the cache.
    pub(super) fn look_at(
        &self,
        block: u64,
        accept: impl Fn(&mut [u8; BLOCK]) -> Result<()>,
    ) -> Result<()> {
        if block < FIRST_DATA_BLOCK || block >= self.data_end() {
            return Err(NxfsError::Corrupted);
        }
        let mut buf = self.nc.with(|c| c.try_take_scratch())?;
        let res = self.first_good_copy(block, &mut buf, accept);
        self.nc.with(|c| {
            c.put_scratch(buf);
            res.map(|_| ()).inspect_err(|&e| c.note_unread(block, e))
        })
    }
}
