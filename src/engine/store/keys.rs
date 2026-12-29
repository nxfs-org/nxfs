// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

impl<D: BlockDevice> Store<D> {
    /// Whether any encrypted root is currently unlocked in this session.
    #[inline]
    pub(super) fn has_crypt_keys(&self) -> bool {
        self.crypt_keys.is_some()
    }

    #[inline]
    pub(super) fn get_crypt_keys(&self, root: u64) -> Option<&RootSessionKeys> {
        self.crypt_keys.as_ref().and_then(|m| m.get(&root))
    }

    /// Register the unlocked session keys for encryption root `root`.
    pub(crate) fn register_crypt_keys(&mut self, root: u64, keys: RootSessionKeys) {
        self.crypt_keys
            .get_or_insert_with(Box::default)
            .insert(root, keys);
    }

    #[cfg(test)]
    pub(crate) fn with_test_keys<T>(&self, root: u64, f: impl FnOnce(&RootSessionKeys) -> T) -> T {
        f(self.get_crypt_keys(root).unwrap())
    }

    /// The commitment of the master key of the unlocked `root`.
    pub(crate) fn key_commitment(&self, root: u64) -> Option<[u8; 32]> {
        self.get_crypt_keys(root).map(|keys| keys.commitment)
    }

    /// Whether new data of the unlocked `root` is compressed.
    pub(crate) fn set_allow_lz4(&mut self, root: u64, on: bool) {
        if let Some(keys) = self.crypt_keys.as_mut().and_then(|m| m.get_mut(&root)) {
            keys.allow_lz4 = on;
        }
    }

    /// Drop the session keys for `root` (zeroizing on drop), abort any
    /// leftover uncommitted transaction state, evict and zeroize every cached
    /// node belonging to `root`, and wipe the node scratch buffer.
    pub(crate) fn lock_root(&mut self, root: u64) {
        if self.txn.is_some() {
            self.abort();
        }
        self.forget_keys(root);
    }

    /// The same for a `root` that has no changes: an open transaction, which
    /// has those of others, goes on.
    pub(crate) fn forget_keys(&mut self, root: u64) {
        if self
            .check_pin
            .as_ref()
            .is_some_and(|p| p.unlocked_roots.contains(&root))
        {
            self.revoke_check_pin(check_pin::CheckAbort::StateChanged);
        }
        if let Some(keys) = self.crypt_keys.as_mut() {
            keys.remove(&root);
            if keys.is_empty() {
                self.crypt_keys = None;
            }
        }
        let nc = self.nc.get_mut();
        nc.evict_owner(root);
        nc.scratch().zeroize();
    }

    /// Lock `root` for the length of a repair and hand its session keys to
    /// the caller, who gives them back with `register_crypt_keys`.
    pub(crate) fn park_root(&mut self, root: u64) -> Option<RootSessionKeys> {
        let keys = self.crypt_keys.as_mut()?.remove(&root);
        self.lock_root(root);
        keys
    }

    /// Encryption root id for `tree` (maps internal tag-tree ids to their
    /// owning subvolume id).
    #[inline]
    pub(super) const fn enc_root_of_tree(tree: u64) -> u64 {
        if is_tag_tree_id(tree) {
            tag_tree_owner(tree)
        } else {
            tree
        }
    }

    /// Whether encryption root `root` is currently unlocked in this session.
    #[inline]
    pub(crate) fn is_root_unlocked(&self, root: u64) -> bool {
        self.crypt_keys
            .as_ref()
            .is_some_and(|m| m.contains_key(&root))
    }

    /// Whether `tree` (an encrypted subvolume FS tree OR its internal data-tag
    /// tree) belongs to a currently unlocked encryption root.
    #[inline]
    pub(super) fn is_tree_unlocked(&self, tree: u64) -> bool {
        self.crypt_keys
            .as_ref()
            .is_some_and(|m| m.contains_key(&Self::enc_root_of_tree(tree)))
    }

    /// Whether unlocked encryption root `root` permits LZ4 compression
    /// (`CRYPT_FLAG_LZ4` in its `CRYPT_META`).
    #[inline]
    pub(crate) fn allow_lz4_for_root(&self, root: u64) -> bool {
        self.get_crypt_keys(root).is_some_and(|keys| keys.allow_lz4)
    }

    /// Whether the currently selected encrypted root permits LZ4 compression
    /// (`CRYPT_FLAG_LZ4` in its `CRYPT_META`).
    #[inline]
    pub(crate) fn allow_lz4_for_selected(&self) -> bool {
        self.allow_lz4_for_root(self.selected)
    }

    /// The back-reference of a data extent the running transaction adds to
    /// the selected subvolume.
    pub(crate) fn data_backref(&self, ino: u64, offset: u64) -> BackRef {
        match self.key_owner() {
            Some(subvol) => BackRef::Encrypted { subvol },
            None => BackRef::Data {
                subvol: self.selected,
                ino,
                offset,
            },
        }
    }

    /// The number of the selected subvolume if it is encrypted, and unlocked:
    /// the owner that the extents of its data have.
    pub(crate) fn key_owner(&self) -> Option<u64> {
        self.key_owner_of(self.selected)
    }

    pub(crate) fn key_owner_of(&self, subvol: u64) -> Option<u64> {
        self.is_root_unlocked(subvol).then_some(subvol)
    }
}
