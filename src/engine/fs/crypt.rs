// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Encrypted subvolumes and their key slots (ENCRYPTION 3 and 4).
//!
//! Creates empty encrypted subvolumes (the subvolume item with its flag, the
//! header at offset 0 of `T_CRYPT_ROOT` and one slot item each at `1 + index`,
//! and the feature `encryption`, all in one commit) and manages their key slots.
//! Once set on a volume, the feature `encryption` stays set even if all encrypted
//! subvolumes are later deleted.

use alloc::vec::Vec;

use zeroize::Zeroize;

use super::super::closed_node::derive_node_key;
use super::super::crypt::{
    CRYPT_FLAG_LZ4, CRYPT_FLAGS_KNOWN, CryptSlot, MAX_SLOTS, MIN_SLOTS, MasterKey, NewSlot,
    RootHeader, SlotInfo, SlotKey, SlotType, compute_key_commitment, derive_data_key,
    derive_name_key, unwrap_slot, wrap_slot,
};
use super::*;

/// Proof that an encryption root was unlocked on this volume: only
/// [`Volume::crypt_unlock_check`] makes one, so slot changes cannot be made
/// with a wrong or made-up master key. Holds the master key (zeroized on
/// drop); no `Clone`, and `Debug` omits the key.
pub struct UnlockedRoot {
    volume_uuid: [u8; 16],
    root: u64,
    header: RootHeader,
    /// With its bytes: copies of an image share the uuid and root ids, and a
    /// rewritten slot has different ones.
    slot: CryptSlot,
    master: MasterKey,
}

/// Redacted: never prints key material.
impl core::fmt::Debug for UnlockedRoot {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("UnlockedRoot")
            .field("root", &self.root)
            .field("slot", &self.slot.index())
            .finish_non_exhaustive()
    }
}

impl UnlockedRoot {
    /// The encryption root (subvolume id) this proves access to.
    pub fn root(&self) -> u64 {
        self.root
    }
    /// The slot index whose key unlocked it.
    pub fn slot_index(&self) -> u8 {
        self.slot.index()
    }
    /// The unwrapped master key.
    pub fn master(&self) -> &MasterKey {
        &self.master
    }
}

/// Everything an unlocked root needs that comes from its master key. Whether to
/// compress is in its tree (`crypt_unlock_with`).
#[inline(never)]
fn session_keys(
    master: &MasterKey,
    hdr: &RootHeader,
) -> Result<super::super::store::RootSessionKeys> {
    let cipher = hdr.known_cipher()?;
    Ok(super::super::store::RootSessionKeys {
        node: derive_node_key(master, cipher)?,
        data: derive_data_key(master, cipher)?,
        dirhash: derive_name_key(master, cipher)?,
        commitment: compute_key_commitment(master)?,
        allow_lz4: false,
    })
}

impl<D: BlockDevice> Volume<D> {
    fn crypt_check_subvol(&mut self, root: u64) -> Result<()> {
        let sv = self.subvol_item(root)?;
        if sv.flags & (SUBVOL_DELETING | SUBVOL_RECEIVING) != 0 {
            return Err(NxfsError::NotFound);
        }
        if sv.flags & SUBVOL_F_ENCRYPTED == 0 {
            return Err(NxfsError::Invalid);
        }
        Ok(())
    }

    /// The item of subvolume `id` if its fields contradict each other: nothing is done
    /// in it or on it until a repair has put them right.
    pub(super) fn contradicting_item(&mut self, id: u64) -> Result<Option<Vec<u8>>> {
        match self.subvol_item(id) {
            Err(NxfsError::Corrupted | NxfsError::NotSupported) => {}
            r => return r.map(|_| None),
        }
        let item = self.store.get(ROOT_TREE, &Key::new(id, T_SUBVOL, 0))?;
        let item = item.ok_or(NxfsError::NotFound)?;
        SubvolRef::parse(&item)?;
        Ok(Some(item))
    }

    fn read_crypt_header(&mut self, root: u64) -> Result<RootHeader> {
        let v = self
            .store
            .get(ROOT_TREE, &Key::new(root, T_CRYPT_ROOT, 0))?
            .ok_or(NxfsError::Corrupted)?;
        RootHeader::parse(v)
    }

    /// The header and all slots. Fewer slots than a subvolume is made with, a
    /// damaged one or one that this version does not know are nothing that
    /// stops the others here; `check` reports what is wrong.
    pub(crate) fn crypt_raw_slots(&mut self, root: u64) -> Result<(RootHeader, Vec<CryptSlot>)> {
        self.crypt_check_subvol(root)?;
        self.read_crypt_slots(root)
    }

    /// The same also if the fields of the subvolume contradict each other. Only for
    /// looking at them, and for a key that a repair needs.
    fn crypt_slots_to_read(&mut self, root: u64) -> Result<(RootHeader, Vec<CryptSlot>)> {
        if self.contradicting_item(root)?.is_none() {
            self.crypt_check_subvol(root)?;
        }
        self.read_crypt_slots(root)
    }

    fn read_crypt_slots(&mut self, root: u64) -> Result<(RootHeader, Vec<CryptSlot>)> {
        let hdr = self.read_crypt_header(root)?;
        let raw = self.store.range(
            ROOT_TREE,
            Key::new(root, T_CRYPT_ROOT, 1),
            Key::new(root, T_CRYPT_ROOT, 1 + MAX_SLOTS as u64),
            usize::MAX,
        )?;
        if raw.is_empty() {
            return Err(NxfsError::Corrupted);
        }
        let mut slots = Vec::new();
        slots.try_reserve_exact(raw.len()).map_err(|_| no_mem())?;
        for (k, v) in raw {
            slots.push(CryptSlot::new((k.offset - 1) as u8, v));
        }
        Ok((hdr, slots))
    }

    /// Create a new empty encrypted subvolume with default flags (LZ4 off).
    /// Requires exactly one recovery slot and at least one other slot (2..=8
    /// total). Creates the subvolume, writes the `T_CRYPT_ROOT` header item
    /// and slot items, and sets the feature `encryption` all in one atomic commit.
    pub fn crypt_create(
        &mut self,
        name: &[u8],
        master: &MasterKey,
        slots: &[NewSlot],
    ) -> Result<u64> {
        self.crypt_create_with(name, master, slots, 0, (0, 0))
    }

    /// Create a new empty encrypted subvolume with explicit flags of its
    /// `CRYPT_META` (e.g. `CRYPT_FLAG_LZ4`), its root directory owned by
    /// `owner` (user, group).
    pub fn crypt_create_with(
        &mut self,
        name: &[u8],
        master: &MasterKey,
        slots: &[NewSlot],
        flags: u32,
        owner: (u32, u32),
    ) -> Result<u64> {
        if self.store.is_read_only() {
            return Err(NxfsError::ReadOnly);
        }
        valid_name(name)?;
        if flags & !CRYPT_FLAGS_KNOWN != 0 || !(MIN_SLOTS..=MAX_SLOTS).contains(&slots.len()) {
            return Err(NxfsError::Invalid);
        }
        let recovery = slots
            .iter()
            .filter(|s| s.slot_type() == SlotType::Recovery)
            .count();
        if recovery != 1 {
            return Err(NxfsError::Invalid);
        }
        for s in slots {
            if !s.kdf.matches_type(s.slot_type()) {
                return Err(NxfsError::Invalid);
            }
        }
        self.name_is_free(name)?;
        let hdr = RootHeader::new()?;
        let mut temp_keys = Some(session_keys(master, &hdr)?);
        let mut created_dst: Option<u64> = None;
        let res = self.admin_txn(Class::Adding, Cost::SUBVOL, |v| {
            let dst = v.store.next_subvol_id()?;
            if v.store
                .get(ROOT_TREE, &Key::new(dst, T_SUBVOL, 0))?
                .is_some()
                || !v
                    .store
                    .range(
                        ROOT_TREE,
                        Key::new(dst, T_CRYPT_ROOT, 0),
                        Key::new(dst, T_CRYPT_ROOT + 1, 0),
                        1,
                    )?
                    .is_empty()
            {
                return Err(NxfsError::Corrupted);
            }
            created_dst = Some(dst);
            let keys = temp_keys.take().ok_or(NxfsError::Invalid)?;
            v.store.register_crypt_keys(dst, keys);
            let root = v.store.create_empty_encrypted_subvol(dst)?;
            let tgen = v.store.txn_gen();
            let mut root_inode = InodeItem::new_dir(tgen, 0o755, v.now);
            (root_inode.uid, root_inode.gid) = owner;
            v.store
                .insert(dst, Key::new(ROOT_INO, T_INODE, 0), &root_inode.encode())?;
            let mut meta = CryptMetaItem::empty(FIRST_FREE_INO);
            meta.flags = flags;
            v.store
                .insert(dst, Key::new(0, T_CRYPT_META, 0), &meta.encode())?;
            let volume_uuid = v.store.label.volume_uuid;
            v.store
                .insert(ROOT_TREE, Key::new(dst, T_CRYPT_ROOT, 0), hdr.raw())?;
            for (idx, spec) in slots.iter().enumerate() {
                let raw = wrap_slot(&volume_uuid, dst, &hdr, idx as u8, spec, master)?;
                v.store
                    .insert(ROOT_TREE, Key::new(dst, T_CRYPT_ROOT, 1 + idx as u64), &raw)?;
            }
            let uuid = v.new_subvol_uuid(dst);
            let item = SubvolItem {
                root,
                uuid,
                parent_generation: tgen,
                created: v.now,
                flags: SUBVOL_F_ENCRYPTED,
                crypt_root: dst,
                name: name.to_vec(),
                ..SubvolItem::default()
            };
            v.store
                .insert(ROOT_TREE, Key::new(dst, T_SUBVOL, 0), &item.encode())?;
            Ok(dst)
        });
        // Creation leaves the new encryption root locked (no key or plaintext
        // node stays resident in this session until `crypt_unlock`).
        if let Some(dst) = created_dst {
            self.store.lock_root(dst);
        }
        res
    }

    /// Unlock encryption root `root` in this session using `slot_key`.
    /// Unwraps the master key, derives and verifies the node key against the
    /// root node and the tag in the subvolume item, and registers
    /// the session keys on the store (zeroized on lock or volume drop).
    pub fn crypt_unlock(&mut self, root: u64, slot_key: &SlotKey) -> Result<()> {
        let unlocked = self.crypt_unlock_check(root, slot_key)?;
        self.crypt_unlock_with(&unlocked)
    }

    /// [`Self::crypt_unlock`] for a key slot already opened by
    /// [`Self::crypt_unlock_check`] (deriving a passphrase key is slow, so
    /// callers do it once).
    pub fn crypt_unlock_with(&mut self, unlocked: &UnlockedRoot) -> Result<()> {
        let root = self.unlocked_root_id(unlocked)?;
        let (hdr, slots) = self.crypt_raw_slots(root)?;
        Self::check_unlock_slot(&hdr, &slots, unlocked)?;
        let sv = self.subvol_item(root)?;
        if sv.flags & SUBVOL_F_ENCRYPTED == 0 {
            return Err(NxfsError::Invalid);
        }
        let keys = session_keys(unlocked.master(), &hdr)?;
        self.store
            .verify_encrypted_root_with_key(root, sv.root, &keys.node)?;
        self.keep_root_keys(root, keys)
    }

    /// [`Self::crypt_unlock_with`] for a volume that is repaired next. If the fields of
    /// the subvolume contradict each other, this key and its root node prove what it
    /// is, and [`Self::repair`] puts them right (REPAIR 2). Nothing but `repair` can
    /// be done with such a subvolume before that.
    pub fn crypt_unlock_for_repair(&mut self, unlocked: &UnlockedRoot) -> Result<()> {
        let root = self.unlocked_root_id(unlocked)?;
        let Some(item) = self.contradicting_item(root)? else {
            return self.crypt_unlock_with(unlocked);
        };
        let (hdr, slots) = self.read_crypt_slots(root)?;
        Self::check_unlock_slot(&hdr, &slots, unlocked)?;
        let keys = session_keys(unlocked.master(), &hdr)?;
        let ptr = SubvolRef::parse(&item)?.root_as(NODE_ENCRYPTED);
        if ptr.is_none() {
            return Err(NxfsError::Corrupted);
        }
        self.store
            .verify_encrypted_root_with_key(root, ptr, &keys.node)?;
        let truth = Status {
            state: State::Living,
            encrypted: true,
        };
        self.store.seen_through.insert(root, Some(truth));
        let r = self.keep_root_keys(root, keys);
        self.store.seen_through.remove(&root);
        r
    }

    /// Unlock `root` with keys that open its root node.
    fn keep_root_keys(
        &mut self,
        root: u64,
        keys: super::super::store::RootSessionKeys,
    ) -> Result<()> {
        // If it is unlocked already, these are the keys that it has.
        let was_unlocked = self.store.is_root_unlocked(root);
        if !was_unlocked {
            self.store.register_crypt_keys(root, keys);
        }
        let lz4 = match self.crypt_meta(root) {
            Ok(m) => m.flags & CRYPT_FLAG_LZ4 != 0,
            // Damage: what is left can still be read, and `check` reports it.
            Err(NxfsError::Corrupted) => false,
            Err(e) => {
                // It is as before: files of it may be open, and the open batch
                // may have changes, but none of a root that was locked.
                if !was_unlocked {
                    self.store.forget_keys(root);
                }
                return Err(e);
            }
        };
        self.store.set_allow_lz4(root, lz4);
        Ok(())
    }

    /// The item `CRYPT_META` of an unlocked root.
    fn crypt_meta(&mut self, root: u64) -> Result<CryptMetaItem> {
        let v = self.store.get(root, &Key::new(0, T_CRYPT_META, 0))?;
        CryptMetaItem::decode(&v.ok_or(NxfsError::Corrupted)?)
    }

    /// Unlock an encryption root and select it, as mounting it does: its
    /// pending orphans and truncate tails, which the volume mount had to
    /// leave, are reclaimed first (best effort, like any mount).
    pub fn crypt_mount(&mut self, unlocked: &UnlockedRoot) -> Result<()> {
        if !self.open.is_empty() {
            return Err(NxfsError::Invalid);
        }
        self.crypt_unlock_with(unlocked)?;
        if self.compress && !self.store.allow_lz4_for_root(unlocked.root) {
            self.forget_root_key(unlocked.root);
            return Err(NxfsError::NotSupported);
        }
        if !self.reclaim_on_request {
            self.mount_reclaim();
        }
        // Not `select_subvol`: its sync would reclaim again and fail on
        // damage in some other subvolume, which must not stop this mount.
        let res = self
            .commit_batch()
            .and_then(|()| self.select_inner(unlocked.root));
        if res.is_err() {
            self.forget_root_key(unlocked.root);
        }
        res
    }

    /// Lock encryption root `root`: commits any open batch while the key is
    /// still live, then drops (zeroizes) the root's session keys, evicts and
    /// zeroizes every cached node belonging to `root`, and wipes I/O scratch
    /// buffers. Refuses with `Invalid` if `root` is currently selected and has
    /// open file handles.
    pub fn crypt_lock(&mut self, root: u64) -> Result<()> {
        // (What is unlocked can be locked, whatever became of its item.)
        if !self.store.is_root_unlocked(root) {
            self.crypt_check_subvol(root)?;
        }
        if root == self.store.selected() && !self.open.is_empty() {
            return Err(NxfsError::Invalid);
        }
        let commit_res = self.commit_batch();
        self.forget_root_key(root);
        commit_res
    }

    /// Drop the keys of `root` and wipe what was decrypted with them.
    pub(super) fn forget_root_key(&mut self, root: u64) {
        self.store.lock_root(root);
        if let Some(buf) = self.io_block.get_mut() {
            buf.as_mut_slice().zeroize();
        }
        if let Some((_, mut cached)) = self.zcache.get_mut().take() {
            cached.zeroize();
        }
    }

    /// Whether encryption root `root` is currently unlocked in this session.
    pub fn crypt_is_unlocked(&self, root: u64) -> bool {
        self.store.is_root_unlocked(root)
    }

    /// Try `slot_key` on every slot of encryption root `root`. Returns the
    /// proof with the master key, or `BadKey` if it opens none of them.
    pub fn crypt_unlock_check(&mut self, root: u64, slot_key: &SlotKey) -> Result<UnlockedRoot> {
        let (header, slots) = self.crypt_slots_to_read(root)?;
        let volume_uuid = self.store.label.volume_uuid;
        for slot in slots {
            match unwrap_slot(&volume_uuid, root, &header, &slot, slot_key) {
                Ok(master) => {
                    return Ok(UnlockedRoot {
                        volume_uuid,
                        root,
                        header,
                        slot,
                        master,
                    });
                }
                Err(NxfsError::BadKey) => {}
                Err(e) => return Err(e),
            }
        }
        Err(NxfsError::BadKey)
    }

    /// The root an [`UnlockedRoot`] proves access to, if it was made on
    /// this volume.
    fn unlocked_root_id(&self, unlocked: &UnlockedRoot) -> Result<u64> {
        if unlocked.volume_uuid != self.store.label.volume_uuid {
            return Err(NxfsError::Invalid);
        }
        Ok(unlocked.root)
    }

    /// The header and slot item that made `unlocked` must still be on disk
    /// unchanged.
    fn check_unlock_slot(
        hdr: &RootHeader,
        slots: &[CryptSlot],
        unlocked: &UnlockedRoot,
    ) -> Result<()> {
        if *hdr != unlocked.header || !slots.contains(&unlocked.slot) {
            return Err(NxfsError::Invalid);
        }
        Ok(())
    }

    /// Add a new non-recovery key slot to the unlocked encryption root.
    /// Writes only the new `(root, T_CRYPT_ROOT, 1 + index)` item in one
    /// transaction, also beside damaged slots. Returns the assigned slot index
    /// in `0..8`. Maximum 8 slots total.
    pub fn crypt_add_slot(&mut self, unlocked: &UnlockedRoot, slot: &NewSlot) -> Result<u8> {
        if self.store.is_read_only() {
            return Err(NxfsError::ReadOnly);
        }
        let root = self.unlocked_root_id(unlocked)?;
        let master = unlocked.master();
        if slot.slot_type() == SlotType::Recovery || !slot.kdf.matches_type(slot.slot_type()) {
            return Err(NxfsError::Invalid);
        }
        let _ = self.crypt_raw_slots(root)?;
        self.admin_txn(Class::Adding, Cost::ROOTS, |v| {
            let (hdr, slots) = v.crypt_raw_slots(root)?;
            Self::check_unlock_slot(&hdr, &slots, unlocked)?;
            if slots.len() >= MAX_SLOTS {
                return Err(NxfsError::Invalid);
            }
            let idx = (0..MAX_SLOTS as u8)
                .find(|i| !slots.iter().any(|s| s.index() == *i))
                .ok_or(NxfsError::Invalid)?;
            let volume_uuid = v.store.label.volume_uuid;
            let raw = wrap_slot(&volume_uuid, root, &hdr, idx, slot, master)?;
            v.store.insert(
                ROOT_TREE,
                Key::new(root, T_CRYPT_ROOT, 1 + u64::from(idx)),
                &raw,
            )?;
            Ok(idx)
        })
    }

    /// Remove key slot `index` from the unlocked encryption root. Deletes only
    /// `(root, T_CRYPT_ROOT, 1 + index)` in one transaction. Refuses to remove
    /// the recovery slot or the last remaining other one. A damaged slot opens
    /// nothing and can go, unless it may be the only recovery slot: no new one
    /// can be made.
    pub fn crypt_remove_slot(&mut self, unlocked: &UnlockedRoot, index: u8) -> Result<()> {
        if self.store.is_read_only() {
            return Err(NxfsError::ReadOnly);
        }
        let root = self.unlocked_root_id(unlocked)?;
        if usize::from(index) >= MAX_SLOTS {
            return Err(NxfsError::Invalid);
        }
        let _ = self.crypt_raw_slots(root)?;
        self.admin_txn(Class::Giving, Cost::ROOTS.without_new(), |v| {
            let (hdr, slots) = v.crypt_raw_slots(root)?;
            Self::check_unlock_slot(&hdr, &slots, unlocked)?;
            let commit = compute_key_commitment(unlocked.master())?;
            let target = slots.iter().find(|s| s.index() == index);
            let target = target.ok_or(NxfsError::NotFound)?;
            let mut rest = slots.iter().filter(|s| s.index() != index);
            // A slot that this version does not know is not a recovery key.
            let recovery = |s: &CryptSlot| s.info().slot_type == Some(SlotType::Recovery);
            let good = |s: &CryptSlot| !s.is_damaged(&commit);
            let may_go = if good(target) {
                !recovery(target) && rest.any(|s| good(s) && !recovery(s))
            } else {
                // (Of two damaged ones, that which says so is the recovery slot.)
                let left = |s: &CryptSlot| {
                    recovery(s) && good(s)
                        || !good(s) && s.says_recovery() && !target.says_recovery()
                };
                !target.may_be_recovery() || rest.any(left)
            };
            if !may_go {
                return Err(NxfsError::Invalid);
            }
            let deleted = v.store.delete(
                ROOT_TREE,
                &Key::new(root, T_CRYPT_ROOT, 1 + u64::from(index)),
            )?;
            if !deleted {
                return Err(NxfsError::Corrupted);
            }
            Ok(())
        })
    }

    /// List public metadata (index, type, KDF parameters) of all key slots
    /// on encryption root `root`. Never returns key or ciphertext bytes.
    pub fn crypt_list_slots(&mut self, root: u64) -> Result<Vec<SlotInfo>> {
        let (_, slots) = self.crypt_slots_to_read(root)?;
        Ok(slots.iter().map(CryptSlot::info).collect())
    }

    /// The number of the cipher of encryption root `root`; perhaps one that
    /// this version does not know.
    pub fn crypt_cipher(&mut self, root: u64) -> Result<u8> {
        Ok(self.crypt_slots_to_read(root)?.0.cipher())
    }

    /// The flags of encryption root `root` (`CRYPT_FLAG_LZ4`). They are in its
    /// tree: `None` while it is locked.
    pub fn crypt_root_flags(&mut self, root: u64) -> Result<Option<u32>> {
        self.crypt_check_subvol(root)?;
        if !self.store.is_root_unlocked(root) {
            return Ok(None);
        }
        Ok(Some(self.crypt_meta(root)?.flags))
    }
}
