// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;
use crate::format::FormatError;
use crate::format::items::file_extent::FileExtentMut;
use crate::format::items::inode::{FileType, InodeMut, InodeRef};
use crate::format::items::{check_item, is_subvol};
use crate::format::node::Tree;
use crate::format::registry::{CRYPT_ROOT, RECEIVED, SALVAGE};

/// The last key slot: `(subvol, CRYPT_ROOT, 0 … 8)`.
const LAST_KEY_SLOT: u64 = 8;

/// What is on the volume, but not right in itself (REPAIR 3 and 3.1): it cannot be
/// understood, or stands where it cannot belong. One wrong bit makes such an item
/// out of one that names blocks. So the view is incomplete as long as there is one.
#[derive(Default)]
pub(super) struct Odd {
    /// Items of the root tree. Each can stand for a whole tree.
    pub(super) in_root: Vec<(Key, FormatError)>,
    /// Others in the root tree, which hide nothing.
    pub(super) harmless: Vec<Key>,
    /// Subvolumes with such items.
    pub(super) in_subvols: BTreeMap<u64, OddItems>,
    /// Plain subvolumes with a damaged node.
    pub(super) damaged: BTreeSet<u64>,
    /// Trees that a later version has made.
    pub(super) later: BTreeSet<u64>,
    /// Subvolume and inode: the type of a file that has a wrong one, as its names and
    /// its items say. (Nothing is hidden by that.)
    pub(super) kinds: BTreeMap<(u64, u64), u8>,
    /// Subvolume and key: data of a file of which only the generation is wrong. (It
    /// hides nothing either.)
    pub(super) late: Vec<(u64, Key)>,
}

impl Odd {
    pub(super) fn is_empty(&self) -> bool {
        self.in_root.is_empty()
            && self.in_subvols.is_empty()
            && self.damaged.is_empty()
            && self.later.is_empty()
    }

    /// Subvolume `id` has something that only a salvage gets rid of.
    pub(super) fn needs_salvage(&self, id: u64) -> bool {
        self.damaged.contains(&id) || self.in_subvols.contains_key(&id)
    }

    fn add(&mut self, tree: u64, k: Key, why: FormatError) {
        self.in_subvols.entry(tree).or_default().add(k, why);
    }
}

/// The items of one subvolume that are not right in themselves.
#[derive(Default)]
pub(super) struct OddItems {
    /// How many, the first, and why.
    pub(super) n: u64,
    pub(super) first: Option<(Key, FormatError)>,
    keys: BTreeSet<Key>,
    /// All items of an inode from the first key to the second: in the order of the
    /// keys, none in another.
    all: Vec<(Key, Key)>,
}

impl OddItems {
    fn count(&mut self, n: u64, k: Key, why: FormatError) {
        self.n += n;
        if self.first.is_none_or(|(first, _)| k < first) {
            self.first = Some((k, why));
        }
    }

    fn add(&mut self, k: Key, why: FormatError) {
        self.count(1, k, why);
        self.keys.insert(k);
    }

    /// Whether one of them can have been an item with names.
    pub(super) fn may_hide_names(&self) -> bool {
        let no_names = |k: &Key| matches!(k.ty, T_INODE | T_EXTENT_DATA | T_XATTR);
        !self.keys.iter().all(no_names)
    }

    pub(super) fn contains(&self, k: &Key) -> bool {
        let before = self.all.partition_point(|(from, _)| from <= k);
        self.keys.contains(k) || before > 0 && *k <= self.all[before - 1].1
    }
}

/// What a tree has of one inode.
#[derive(Default)]
struct Parts {
    /// The type in its mode, also one that there is not.
    kind: Option<u8>,
    /// Why its item cannot be used, if that is all that is wrong with it.
    bad: Option<FormatError>,
    /// It has another item that is not right in itself.
    odd: bool,
    names: Said,
    /// The first directory item and the first file extent, and how many.
    entries: Option<(Key, u64)>,
    extents: Option<(Key, u64)>,
}

/// The type that the entries of an inode say.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Said {
    #[default]
    Nothing,
    One(u8),
    Different,
}

impl Said {
    fn add(&mut self, ty: u8) {
        *self = match *self {
            Said::Nothing => Said::One(ty),
            Said::One(t) if t == ty => Said::One(ty),
            _ => Said::Different,
        };
    }
}

const FOLDER: u8 = FileType::Folder as u8;
const FILE: u8 = FileType::Regular as u8;
const LINK: u8 = FileType::Symlink as u8;

impl Parts {
    /// Whether an inode of type `kind` can have what is there.
    fn fit(&self, kind: u8) -> bool {
        (self.entries.is_none() || kind == FOLDER)
            && (self.extents.is_none() || matches!(kind, FILE | LINK))
    }
}

fn count(of: &mut Option<(Key, u64)>, k: Key) {
    let (first, n) = of.get_or_insert((k, 0));
    *first = k.min(*first);
    *n += 1;
}

/// The file extent item `v` with another generation.
fn with_generation(v: &[u8], generation: u64) -> Option<Vec<u8>> {
    let mut v = v.to_vec();
    FileExtentMut::over(&mut v).ok()?.set_generation(generation);
    Some(v)
}

impl<D: BlockDevice> Volume<D> {
    /// Look at every item of the root tree and of the subvolumes that can be read.
    /// (Those that are being deleted hide nothing: nobody needs their blocks.)
    #[inline(never)]
    pub(super) fn find_odd_items(&mut self, off: &OffLimits) -> Result<Odd> {
        let mut odd = Odd::default();
        let vol = self.store.item_volume();
        let live = self.subvol_entries()?;
        let all: BTreeMap<u64, u32> = live.iter().copied().collect();
        let flags_of = |id: u64| all.get(&id).copied();
        for (k, v) in self
            .store
            .range(ROOT_TREE, Key::MIN, Key::MAX, usize::MAX)?
        {
            let id = k.objectid;
            let trees = crate::format::registry::FIRST_LATER_TREE..FIRST_SUBVOL;
            if k.ty == T_ROOT_ITEM && k.offset == 0 && trees.contains(&id) {
                odd.later.insert(id);
            }
            let alone = matches!(k.ty, RECEIVED | SALVAGE) && flags_of(id).is_none();
            // (Without any subvolume they are the trace of one that was lost.)
            let of_plain =
                k.ty == CRYPT_ROOT && flags_of(id).is_some_and(|f| f & SUBVOL_F_ENCRYPTED == 0);
            let why = match check_item(&vol, Tree::Plain(ROOT_TREE), k, &v) {
                // (An undecided subvolume is off limits, and has a line.)
                _ if k.ty == T_SUBVOL && k.offset == 0 && off.kept.contains(&id) => continue,
                Ok(()) if alone && !off.kept.contains(&id) => {
                    FormatError::Damaged("no subvolume has this number")
                }
                Ok(()) if of_plain && !off.kept.contains(&id) => {
                    FormatError::Damaged("the subvolume with this number is not encrypted")
                }
                Ok(()) => continue,
                Err(why) => why,
            };
            // What tells something of a subvolume that is there hides nothing, and the
            // default subvolume is written again.
            let harmless = match k.ty {
                RECEIVED | SALVAGE => k.offset == 0 && flags_of(id).is_some(),
                T_DEFAULT_SUBVOL => k == Key::new(0, T_DEFAULT_SUBVOL, 0),
                CRYPT_ROOT => {
                    k.offset <= LAST_KEY_SLOT
                        && (off.kept.contains(&id)
                            || flags_of(id).is_some_and(|f| f & SUBVOL_F_ENCRYPTED != 0))
                }
                _ => false,
            };
            if !harmless {
                odd.in_root.push((k, why));
            } else if matches!(k.ty, RECEIVED | SALVAGE) {
                odd.harmless.push(k);
            }
        }
        for (id, flags) in live {
            if flags & (SUBVOL_DELETING | SUBVOL_RECEIVING) == 0 && !off.contains(id) {
                self.find_odd_in(id, flags & SUBVOL_F_ENCRYPTED != 0, &mut odd)?;
            }
        }
        Ok(odd)
    }

    fn find_odd_in(&mut self, id: u64, encrypted: bool, odd: &mut Odd) -> Result<()> {
        let vol = self.store.item_volume();
        let tree = match encrypted {
            true => Tree::Encrypted(id),
            false => Tree::Plain(id),
        };
        let mut parts: BTreeMap<u64, Parts> = BTreeMap::new();
        // What the entries say of which a folder is not known yet, by its number: the
        // walk goes from right to left, and it can have the wrong type itself.
        let mut later: BTreeMap<u64, Vec<(u64, u8)>> = BTreeMap::new();
        let mut bad = Vec::new();
        let stand_ins = self.store.stand_in_blocks();
        let mut stands_in = false;
        self.walk_past_damage(
            id,
            &mut BTreeSet::new(),
            &mut |b, n, _| {
                stands_in |= stand_ins.contains(&b);
                let super::super::super::node::Body::Leaf(items) = &n.body else {
                    return Ok(());
                };
                for (k, v) in items {
                    let p = parts.entry(k.objectid).or_default();
                    let wrong = check_item(&vol, tree, *k, v).err();
                    let only_late = |v: Vec<u8>| check_item(&vol, tree, *k, &v).is_ok();
                    if wrong.is_some()
                        && !encrypted
                        && k.ty == T_EXTENT_DATA
                        && with_generation(v, vol.generation).is_some_and(only_late)
                    {
                        try_push(&mut odd.late, (id, *k))?;
                    } else if let Some(why) = wrong {
                        match InodeRef::over(v) {
                            Ok(i) if k.ty == T_INODE && k.offset == 0 && i.kind().is_err() => {
                                p.kind = Some((i.mode() >> 12 & 0xf) as u8);
                                p.bad = Some(why);
                            }
                            _ => {
                                p.odd = true;
                                odd.add(id, *k, why);
                            }
                        }
                        continue;
                    }
                    let folder = k.objectid == ROOT_INO || p.kind == Some(FOLDER);
                    match k.ty {
                        T_INODE => p.kind = Some((InodeItem::decode(v)?.mode >> 12 & 0xf) as u8),
                        T_DIR_HASH => {
                            count(&mut p.entries, *k);
                            for e in decode_hash(v)?.1 {
                                match folder {
                                    true => parts.entry(e.ino).or_default().names.add(e.ty),
                                    false => try_push(
                                        later.entry(k.objectid).or_default(),
                                        (e.ino, e.ty),
                                    )?,
                                }
                            }
                        }
                        T_DIR_INDEX => {
                            count(&mut p.entries, *k);
                            let e = decode_index(v)?;
                            match folder {
                                true => parts.entry(e.0).or_default().names.add(e.1),
                                false => {
                                    try_push(later.entry(k.objectid).or_default(), (e.0, e.1))?
                                }
                            }
                        }
                        T_EXTENT_DATA => count(&mut p.extents, *k),
                        _ => {}
                    }
                }
                Ok(())
            },
            &mut bad,
        )?;
        if !bad.is_empty() || stands_in {
            odd.damaged.insert(id);
        }
        // (One can say of the next one that it is a folder.)
        loop {
            let mut folders = Vec::new();
            for &dir in later.keys() {
                let Some(p) = parts.get(&dir) else { continue };
                if p.kind == Some(FOLDER) || self.kind_by_names(id, dir, p)? == Some(FOLDER) {
                    try_push(&mut folders, dir)?;
                }
            }
            if folders.is_empty() {
                break;
            }
            for (ino, ty) in folders.iter().filter_map(|dir| later.remove(dir)).flatten() {
                parts.entry(ino).or_default().names.add(ty);
            }
        }
        for (ino, p) in parts {
            // (Those of an inode that is missing name their blocks: step 6.)
            let Some(mut kind) = p.kind else { continue };
            if let Some(right) = self.kind_by_names(id, ino, &p)? {
                odd.kinds.insert((id, ino), right);
                kind = right;
            } else if let Some(why) = p.bad {
                odd.add(id, Key::new(ino, T_INODE, 0), why);
                continue;
            }
            let wrong = [
                (
                    (T_DIR_HASH, T_DIR_INDEX),
                    p.entries.filter(|_| kind != FOLDER),
                    "entries of an inode that is no folder",
                ),
                (
                    (T_EXTENT_DATA, T_EXTENT_DATA),
                    p.extents.filter(|_| !matches!(kind, FILE | LINK)),
                    "data of an inode that has none",
                ),
            ];
            for ((from, to), of, why) in wrong {
                if let Some((first, n)) = of {
                    let items = odd.in_subvols.entry(id).or_default();
                    items.count(n, first, FormatError::Damaged(why));
                    let all = (Key::new(ino, from, 0), Key::new(ino, to, u64::MAX));
                    items.all.push(all);
                }
            }
        }
        Ok(())
    }

    /// The type of inode `ino`, if it has a wrong one: all its names say the same
    /// other one, and with that everything is right (REPAIR 3, step 1). One wrong
    /// bit makes a socket out of a file.
    fn kind_by_names(&mut self, id: u64, ino: u64, p: &Parts) -> Result<Option<u8>> {
        let right = match p.names {
            _ if ino == ROOT_INO => FOLDER,
            Said::One(kind) => kind,
            _ => return Ok(None),
        };
        if p.kind == Some(right)
            || p.odd
            || !p.fit(right)
            // (Such a link would only be removed.)
            || right == LINK && p.extents.is_none()
        {
            return Ok(None);
        }
        let k = Key::new(ino, T_INODE, 0);
        let Some(Some(mut item)) = unless_damaged(self.store.get(id, &k))? else {
            return Ok(None);
        };
        let mode = InodeRef::over(&item)?.mode();
        InodeMut::over(&mut item)?.set_mode(mode & !S_IFMT | u32::from(right) << 12);
        let vol = self.store.item_volume();
        // (All else must be right as well, or following it leads to a wrong place.)
        let read = InodeRef::parse(&item);
        let fits = read.is_ok_and(|i| i.kind().is_ok() && i.odd_field(&vol).is_none());
        Ok(fits.then_some(right))
    }

    /// Correct what `find_odd_items` has put into `late`.
    pub(super) fn correct_generations(
        &mut self,
        off: &mut OffLimits,
        log: &mut RepairLog,
    ) -> Result<()> {
        let late = core::mem::take(&mut off.odd.late);
        // (That of the newest commit: a send never passes over the data then.)
        let now = self.store.generation();
        let left = self.in_steps(Class::Freeing, &Cost::INODE, &late, |v, (id, k)| {
            let item = v.store.get(*id, k)?.ok_or(NxfsError::Corrupted)?;
            let right = with_generation(&item, now).ok_or(NxfsError::Corrupted)?;
            v.store.insert(*id, *k, &right).map(|_| ())
        })?;
        for (i, (id, k)) in late.iter().enumerate() {
            let what = format!(
                "subvolume {id}: inode {}: the generation of its data at byte {} is not possible",
                k.objectid, k.offset
            );
            match left.binary_search(&i) {
                Err(_) => log.actions.push(format!("{what}: corrected")),
                Ok(_) => log.refused.push(format!(
                    "{what}, and there is no room to correct it: {NO_ROOM}"
                )),
            }
        }
        Ok(())
    }

    /// Say what is not right in itself, and what waits for it.
    pub(super) fn tell_odd_items(&mut self, odd: &Odd, log: &mut RepairLog) -> Result<()> {
        for (k, why) in &odd.in_root {
            let of = match is_subvol(k.objectid) {
                true => format!("subvolume {}", k.objectid),
                false => format!("tree {}", k.objectid),
            };
            log.refused.push(format!(
                "root tree: item {k:?} ({why}) can stand for a whole tree, {of}: left alone, and no leaked space that may be its is freed. --drop-tree={} gives it up", k.objectid
            ));
        }
        for id in &odd.later {
            log.refused.push(format!(
                "tree {id} is of a later version: no leaked space that may be its is freed"
            ));
        }
        Ok(())
    }
}
