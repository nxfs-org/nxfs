// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! The names of a subvolume. Each one is in three places: two items of its folder,
//! by hash and by index, and the reference back in the items of its inode. What
//! two of them say, the third one gets back; one alone is enough for that only
//! with `--salvage`.

use super::files::{Files, FilesLog, How, Name, shown};
use super::*;

/// Where a name is.
#[derive(Clone, Copy, Default)]
struct Places {
    /// The type of the inode that the item says.
    index: Option<u8>,
    hash: Option<(u64, u8)>,
    back: Option<Key>,
}

impl Places {
    fn count(&self) -> usize {
        usize::from(self.index.is_some())
            + usize::from(self.hash.is_some())
            + usize::from(self.back.is_some())
    }
}

fn one_less(all: &mut BTreeMap<(u64, Vec<u8>), u32>, name: &(u64, Vec<u8>)) {
    if let Some(n) = all.get_mut(name) {
        *n -= 1;
        if *n == 0 {
            all.remove(name);
        }
    }
}

/// How many names have two places at least that agree on them, by folder and name, and by
/// folder and number.
type Agreed = (BTreeMap<(u64, Vec<u8>), u32>, BTreeMap<(u64, u64), u32>);

fn agreed(names: &BTreeMap<Name, Places>) -> Agreed {
    let (mut texts, mut numbers) = Agreed::default();
    for (n, _) in names.iter().filter(|(_, at)| at.count() > 1) {
        *texts.entry((n.0, n.3.clone())).or_default() += 1;
        *numbers.entry((n.0, n.1)).or_default() += 1;
    }
    (texts, numbers)
}

/// Names that work, but are not whole.
#[derive(Default)]
struct Half {
    n: usize,
    first: Option<Name>,
}

impl Half {
    fn add(&mut self, name: &Name) {
        self.n += 1;
        self.first.get_or_insert_with(|| name.clone());
    }
}

/// Hash entries by folder and name.
type ByName = BTreeMap<(u64, Vec<u8>), usize>;

impl<D: BlockDevice> Volume<D> {
    /// Take one entry out of the item at hash `at` of folder `dir`.
    pub(super) fn take_hash_entry(&mut self, dir: u64, at: u64, e: &HashEntry) -> Result<()> {
        let k = Key::new(dir, T_DIR_HASH, at);
        let Some(item) = self.store.get(SV, &k)? else {
            return Ok(());
        };
        let (cont, mut list) = decode_hash(&item)?;
        let Some(n) = list.iter().position(|x| x == e) else {
            return Ok(());
        };
        list.remove(n);
        match list.is_empty() && !cont.goes_on() {
            true => self.store.delete(SV, &k).map(|_| ()),
            false => self.store.insert(SV, k, &encode_hash(cont, &list)),
        }
    }

    /// Take the reference back to `name` out of item `k`.
    pub(super) fn take_ref(&mut self, k: Key, name: &Name) -> Result<()> {
        let Some(item) = self.store.get(SV, &k)? else {
            return Ok(());
        };
        let left = if k.ty == T_INODE_REF {
            let mut list = decode_refs(&item)?;
            let n = list.iter().rposition(|r| r.0 == name.1 && r.1 == name.3);
            n.map(|n| list.remove(n));
            encode_refs(&list)
        } else {
            let mut list = decode_extrefs(&item)?;
            let n = list
                .iter()
                .rposition(|r| r.0 == name.0 && r.1 == name.1 && r.2 == name.3);
            n.map(|n| list.remove(n));
            encode_extrefs(&list)
        };
        match left.is_empty() {
            true => self.store.delete(SV, &k).map(|_| ()),
            false => self.store.insert(SV, k, &left),
        }
    }

    /// Which hash entry a search finds, by folder and name; and all the others.
    fn found_by_hash(&self, f: &Files) -> Result<(ByName, Vec<usize>)> {
        let mut found = BTreeMap::new();
        let mut hidden = Vec::new();
        for (n, (dir, at, e)) in f.hashes.iter().enumerate() {
            let on_chain = f.on_chain(Key::new(*dir, T_DIR_HASH, *at), self.name_hash(&e.name)?);
            let name = (*dir, e.name.clone());
            if !on_chain || found.contains_key(&name) {
                try_push(&mut hidden, n)?;
            } else {
                found.insert(name, n);
            }
        }
        Ok((found, hidden))
    }

    /// Every name that leads to an inode, with the type it says: also one that has
    /// only one of its two items in the folder.
    pub(super) fn working_names(&self, f: &Files) -> Result<BTreeMap<Name, u8>> {
        let mut out = BTreeMap::new();
        for ((_, _), n) in self.found_by_hash(f)?.0 {
            if let Some((dir, _, e)) = f.hashes.get(n) {
                out.insert((*dir, e.index, e.ino, e.name.clone()), e.ty);
            }
        }
        for (&(dir, index), (child, ty, name)) in &f.index {
            out.insert((dir, index, *child, name.clone()), *ty);
        }
        Ok(out)
    }

    /// Put the names of the selected subvolume in order, and return all that lead
    /// to an inode after it.
    #[inline(never)]
    pub(super) fn settle_names(
        &mut self,
        id: u64,
        how: How,
        f: &mut Files,
        log: &mut FilesLog,
    ) -> Result<BTreeMap<Name, u8>> {
        let encrypted = self.selected_is_encrypted();
        let mut spare = 0;
        for (k, name) in core::mem::take(&mut f.spare_refs) {
            if !f.inodes.contains_key(&name.2) {
                continue;
            }
            // (Where nothing finds it, or a second time.)
            let done = self.step(id, log, &mut |v| {
                v.take_ref(k, &name)?;
                match f.refs.contains_key(&name) {
                    true => Ok(()),
                    false => v.add_ref(name.2, name.0, name.1, &name.3),
                }
            })?;
            if done.is_some() {
                f.refs.entry(name).or_insert(k);
                spare += 1;
            }
        }
        if spare > 0 {
            log.acts.push(format!(
                "subvolume {id}: put {spare} references back to their names in their places"
            ));
        }
        let mut names: BTreeMap<Name, Places> = BTreeMap::new();
        for (&(dir, index), (child, ty, name)) in &f.index {
            let at = names.entry((dir, index, *child, name.clone())).or_default();
            at.index = Some(*ty);
        }
        for (name, k) in &f.refs {
            names.entry(name.clone()).or_default().back = Some(*k);
        }
        let (found, hidden) = self.found_by_hash(f)?;
        for n in found.into_values() {
            if let Some((dir, at, e)) = f.hashes.get(n) {
                let name = (*dir, e.index, e.ino, e.name.clone());
                names.entry(name).or_default().hash = Some((*at, e.ty));
            }
        }
        let mut behind = Vec::new();
        for n in hidden {
            if let Some((dir, at, e)) = f.hashes.get(n)
                && !self.settle_hidden(id, how, f, (*dir, *at, e), &mut names, log)?
            {
                try_push(&mut behind, (*dir, e.index, e.ino, e.name.clone()))?;
            }
        }
        // Names that lead to nothing first: another one can have been there before.
        let lone = |at: &Places| at.index.is_none() && at.hash.is_none();
        let dangling: Vec<Name> = names
            .iter()
            .filter(|(n, at)| !lone(at) && !f.is_there(n.2))
            .map(|(n, _)| n.clone())
            .collect();
        for name in dangling {
            let at = names.get(&name).copied().unwrap_or_default();
            if self.remove_dangling(id, f, &name, &at, log)? {
                names.remove(&name);
                if at.index.is_some() {
                    f.index.remove(&(name.0, name.1));
                }
            }
        }
        if how != How::Careful && !f.names_hidden {
            self.drop_contradicted(id, f, &mut names, log)?;
        }
        // What stood before them can be gone now.
        for name in behind {
            let say = shown(&name.3, name.1, encrypted);
            let dir = name.0;
            if let Some(Some((k, e))) = unless_damaged(self.locate_entry(dir, &name.3))?
                && (e.index, e.ino) == (name.1, name.2)
                && let Some(at) = names.get_mut(&name)
            {
                at.hash = Some((k.offset, e.ty));
                log.acts.push(format!(
                    "subvolume {id}: entry {say} in directory {dir} can be found again"
                ));
            } else {
                log.refused.push(format!(
                    "subvolume {id}: entry {say} in directory {dir} is where no search finds it, and its place is taken or damaged: left alone"
                ));
            }
        }
        // (Folder, one that it is in), to build no circle. On a damaged volume a folder
        // can be in two others.
        let mut above: BTreeSet<(u64, u64)> = BTreeSet::new();
        let mut places: BTreeMap<u64, u32> = BTreeMap::new();
        for (n, at) in names.iter().filter(|(n, _)| f.is_dir(n.2)) {
            if at.index.is_some() || at.hash.is_some() {
                above.insert((n.2, n.0));
                *places.entry(n.2).or_default() += 1;
            }
        }
        // Items that have a name in a folder.
        let mut by_index: BTreeMap<(u64, Vec<u8>), u32> = BTreeMap::new();
        let mut by_hash = by_index.clone();
        for (n, at) in &names {
            if at.index.is_some() {
                *by_index.entry((n.0, n.3.clone())).or_default() += 1;
            }
            if at.hash.is_some() {
                *by_hash.entry((n.0, n.3.clone())).or_default() += 1;
            }
        }
        let (texts, numbers) = agreed(&names);
        let mut links = BTreeMap::new();
        let (mut no_index, mut no_hash) = (Half::default(), Half::default());
        for (name, at) in &names {
            let (dir, index, child, text) = name;
            let say = shown(text, *index, encrypted);
            // (For what could not be made nothing is given up: it is tried again later.)
            let left_out = log.left_out;
            if lone(at) {
                let is_dir = f.is_dir(*child);
                let free = !f.index.contains_key(&(*dir, *index))
                    && !f.odd_index.contains(&(*dir, *index))
                    && !by_index.contains_key(&(*dir, text.clone()))
                    && !by_hash.contains_key(&(*dir, text.clone()))
                    && !(is_dir && (places.contains_key(child) || is_above(&above, *child, *dir)));
                if how != How::Careful
                    && free
                    && let Some(ty) = self.name_from_ref(id, f, name, log)?
                {
                    f.index.insert((*dir, *index), (*child, ty, text.clone()));
                    by_index.insert((*dir, text.clone()), 1);
                    by_hash.insert((*dir, text.clone()), 1);
                    if is_dir {
                        above.insert((*child, *dir));
                        places.insert(*child, 1);
                    }
                    links.insert(name.clone(), ty);
                } else if (log.left_out > left_out
                    || !self.remove_lone_ref(id, f, name, at, log)?)
                    && let Some(i) = f.inodes.get(child)
                {
                    // (Still its name: it does not go to /lost+found.)
                    links.insert(name.clone(), file_type(i.mode));
                }
                continue;
            }
            let said = at.index.or(at.hash.map(|h| h.1)).unwrap_or(0);
            let kind = f.inodes.get(child).map(|i| file_type(i.mode));
            links.insert(name.clone(), kind.unwrap_or(said));
            let (Some(kind), true) = (kind, f.is_dir(*dir)) else {
                continue; // one of the two cannot be read
            };
            let entry = HashEntry {
                ino: *child,
                ty: kind,
                index: *index,
                name: text.clone(),
            };
            if at.index.is_some_and(|t| t != kind) || at.hash.is_some_and(|h| h.1 != kind) {
                let done = self.step(id, log, &mut |v| v.set_entry_type(*dir, at, &entry))?;
                if done.is_some() {
                    log.acts.push(format!(
                        "subvolume {id}: entry {say} in directory {dir} has the type of inode {child} again"
                    ));
                }
            }
            let is_dir = f.is_dir(*child);
            // (A reference back can be in an item that cannot be read.)
            let alone = how != How::Careful && *child != ROOT_INO && !f.odd.contains(child);
            let sure = at.back.is_some() || alone;
            let done = match (at.index, at.hash, at.back) {
                (Some(_), Some(_), Some(_)) => continue,
                (Some(_), Some(_), None) => {
                    // (It can be in an item that cannot be read.)
                    if *child == ROOT_INO || f.odd.contains(child) {
                        continue;
                    }
                    self.step(id, log, &mut |v| v.add_ref(*child, *dir, *index, text))?
                        .map(|()| {
                            format!(
                                "recreated missing inode ref for inode {child} in directory {dir}"
                            )
                        })
                }
                (Some(_), None, _) if sure && !by_hash.contains_key(&(*dir, text.clone())) => {
                    let done = self.step(id, log, &mut |v| {
                        // (Its place in the folder can be damaged.)
                        match unless_damaged(v.locate_entry(*dir, text))? {
                            Some(None) => v.insert_hash_entry(*dir, entry.clone())?,
                            _ => return Ok(false),
                        }
                        v.complete_ref(name, at.back).map(|()| true)
                    })?;
                    (done == Some(true)).then(|| {
                        format!(
                            "restored the hash item of {say} in directory {dir} from its index item"
                        )
                    })
                }
                (None, Some(_), _)
                    if sure
                        && !f.index.contains_key(&(*dir, *index))
                        && !f.odd_index.contains(&(*dir, *index))
                        && !by_index.contains_key(&(*dir, text.clone()))
                        && !(is_dir
                            && (places.get(child).is_some_and(|n| *n > 1)
                                || is_above(&above, *child, *dir))) =>
                {
                    let done = self.step(id, log, &mut |v| {
                        let item = encode_index(*child, kind, text);
                        v.store
                            .insert(SV, Key::new(*dir, T_DIR_INDEX, *index), &item)?;
                        v.complete_ref(name, at.back)
                    })?;
                    done.map(|()| {
                        f.index.insert((*dir, *index), (*child, kind, text.clone()));
                        by_index.insert((*dir, text.clone()), 1);
                        format!(
                            "restored the index item of {say} in directory {dir} from its hash item"
                        )
                    })
                }
                _ => None,
            };
            // What another name has taken the place of, goes; without any name the inode
            // gets one in /lost+found.
            let half = at.index.is_none() || at.hash.is_none();
            let no_room = log.left_out != left_out;
            let place = (*dir, text.clone());
            let other = match at.index {
                Some(_) => by_hash.contains_key(&place),
                None => by_index.contains_key(&place) || f.index.contains_key(&(*dir, *index)),
            };
            // (Two places that agree do not give way to a single one.)
            let stronger = at.count() > 1
                && texts.get(&place).is_none_or(|n| *n < 2)
                && numbers.get(&(*dir, *index)).is_none_or(|n| *n < 2);
            let gives_way = alone && !(other && stronger);
            if done.is_none() && half && gives_way && !f.names_hidden && !no_room {
                let taken = self.step(id, log, &mut |v| v.take_name(name, at.back))?;
                if taken.is_some() {
                    links.remove(name);
                    match other {
                        true => log.acts.push(format!(
                            "subvolume {id}: removed the name {say} of inode {child} in directory {dir}: another one has its place"
                        )),
                        false => log.lost.push(format!(
                            "subvolume {id}: the name {say} of inode {child} in directory {dir}: only a part of it was left, and it cannot be made again there"
                        )),
                    }
                    // (Now the next one can have it.)
                    if at.index.is_some() {
                        f.index.remove(&(*dir, *index));
                        one_less(&mut by_index, &place);
                    }
                    if at.hash.is_some() {
                        one_less(&mut by_hash, &place);
                    }
                }
                continue;
            }
            match done {
                Some(line) => log.acts.push(format!("subvolume {id}: {line}")),
                None if at.index.is_none() => no_index.add(name),
                None if at.hash.is_none() => no_hash.add(name),
                None => {}
            }
        }
        for (half, what, how) in [
            (
                no_index,
                "no index item",
                "they still work and count as links, but are not listed",
            ),
            (
                no_hash,
                "no hash item that fits",
                "they are listed and count as links, but cannot be opened",
            ),
        ] {
            if let Some((dir, index, child, text)) = &half.first {
                log.refused.push(format!(
                    "subvolume {id}: {} names have {what} (the first: {} of inode {child} in directory {dir}), and nothing decides what is right: {how}",
                    half.n,
                    shown(text, *index, encrypted)
                ));
            }
        }
        Ok(links)
    }

    /// Of the three places of a name two agree, and the third one says something else in
    /// the same place of the folder: it is wrong, and goes. Then the name is whole again.
    #[inline(never)]
    fn drop_contradicted(
        &mut self,
        id: u64,
        f: &mut Files,
        names: &mut BTreeMap<Name, Places>,
        log: &mut FilesLog,
    ) -> Result<()> {
        let (texts, numbers) = agreed(names);
        let wrong: Vec<(Name, Places)> = names
            .iter()
            .filter(|(n, at)| {
                at.count() == 1
                    && at.back.is_none()
                    && f.is_dir(n.0)
                    && !f.odd.contains(&n.2)
                    && (texts.contains_key(&(n.0, n.3.clone()))
                        || numbers.contains_key(&(n.0, n.1)))
            })
            .map(|(n, at)| (n.clone(), *at))
            .collect();
        for (name, at) in wrong {
            if self
                .step(id, log, &mut |v| v.take_name(&name, None))?
                .is_none()
            {
                continue;
            }
            names.remove(&name);
            if at.index.is_some() {
                f.index.remove(&(name.0, name.1));
            }
            let (dir, index, child, text) = &name;
            log.acts.push(format!(
                "subvolume {id}: removed {} for {} of inode {child} in directory {dir}: two other places agree on what is there",
                match at.index {
                    Some(_) => "an index item",
                    None => "a hash item",
                },
                shown(text, *index, self.selected_is_encrypted())
            ));
        }
        Ok(())
    }

    fn complete_ref(&mut self, name: &Name, back: Option<Key>) -> Result<()> {
        match back {
            Some(_) => Ok(()),
            None => self.add_ref(name.2, name.0, name.1, &name.3),
        }
    }

    /// Give the items of `e` in folder `dir` the type that `e` has.
    fn set_entry_type(&mut self, dir: u64, at: &Places, e: &HashEntry) -> Result<()> {
        if at.index.is_some() {
            let item = encode_index(e.ino, e.ty, &e.name);
            self.store
                .insert(SV, Key::new(dir, T_DIR_INDEX, e.index), &item)?;
        }
        if let Some((at, _)) = at.hash {
            let k = Key::new(dir, T_DIR_HASH, at);
            let item = self.store.get(SV, &k)?.ok_or(NxfsError::Corrupted)?;
            let (cont, mut list) = decode_hash(&item)?;
            for x in &mut list {
                if (x.ino, x.index, &x.name) == (e.ino, e.index, &e.name) {
                    x.ty = e.ty;
                }
            }
            self.store.insert(SV, k, &encode_hash(cont, &list))?;
        }
        Ok(())
    }

    /// A hash entry that no search finds. If it is there twice, it goes; if one of
    /// the other two places has its name, it is put where it belongs. `false`: another one
    /// is there.
    fn settle_hidden(
        &mut self,
        id: u64,
        how: How,
        f: &Files,
        (dir, at, e): (u64, u64, &HashEntry),
        names: &mut BTreeMap<Name, Places>,
        log: &mut FilesLog,
    ) -> Result<bool> {
        let encrypted = self.selected_is_encrypted();
        let name = (dir, e.index, e.ino, e.name.clone());
        let places = names.get(&name).copied().unwrap_or_default();
        let say = shown(&e.name, e.index, encrypted);
        let twice = places.hash.is_some();
        let known = places.index.is_some() || places.back.is_some();
        // Two other places agree on another name with this number.
        let wrong = how != How::Careful && !twice && !known && {
            let number = (dir, e.index);
            let same = names.range((dir, e.index, 0, Vec::new())..);
            let mut same = same.take_while(|(n, _)| (n.0, n.1) == number);
            same.any(|(_, at)| at.count() > 1)
        };
        if !f.is_dir(dir) || !twice && !(known && f.is_there(e.ino)) {
            // (Nobody can follow it, so nothing is lost with it.)
            if f.is_dir(dir) && (wrong || !f.is_there(e.ino)) {
                self.step(id, log, &mut |v| v.take_hash_entry(dir, at, e))?;
            } else {
                log.refused.push(format!(
                    "subvolume {id}: entry {say} in directory {dir} is where no search finds it, and nothing else knows it: left alone"
                ));
            }
            return Ok(true);
        }
        let done = self.step(id, log, &mut |v| {
            if twice {
                return v.take_hash_entry(dir, at, e).map(|()| true);
            }
            match unless_damaged(v.locate_entry(dir, &e.name))? {
                Some(None) => {
                    v.take_hash_entry(dir, at, e)?;
                    v.insert_hash_entry(dir, e.clone()).map(|()| true)
                }
                // (The chain before it was closed again.)
                Some(Some((k, found))) => Ok(k.offset == at && found == *e),
                None => Ok(false),
            }
        })?;
        match done {
            Some(true) => {
                log.acts.push(match twice {
                    true => format!(
                        "subvolume {id}: entry {say} in directory {dir} was there twice: removed one"
                    ),
                    false => format!(
                        "subvolume {id}: entry {say} in directory {dir} can be found again"
                    ),
                });
                if !twice {
                    names.entry(name).or_default().hash = Some((self.hash_place(dir, e)?, e.ty));
                }
            }
            Some(false) => return Ok(false),
            None => {}
        }
        Ok(true)
    }

    fn hash_place(&self, dir: u64, e: &HashEntry) -> Result<u64> {
        let found = self.locate_entry(dir, &e.name)?;
        Ok(found.ok_or(NxfsError::Corrupted)?.0.offset)
    }

    /// Only the inode knows this name; its folder does not. `false`: it stays.
    fn remove_lone_ref(
        &mut self,
        id: u64,
        f: &Files,
        name: &Name,
        at: &Places,
        log: &mut FilesLog,
    ) -> Result<bool> {
        let (dir, index, child, text) = name;
        let Some(k) = at.back else { return Ok(false) };
        if f.may_have_name(*dir) || !f.inodes.contains_key(child) {
            return Ok(false);
        }
        let done = self.step(id, log, &mut |v| v.take_ref(k, name))?;
        if done.is_some() {
            log.acts.push(format!(
                "subvolume {id}: inode {child} had a reference back to {} in directory {dir}, where it is not any more: removed",
                shown(text, *index, self.selected_is_encrypted())
            ));
        }
        Ok(done.is_some())
    }

    /// Make both items of the folder for a name of which only the reference back is
    /// left. Returns the type of the inode; `None`: nothing was done.
    fn name_from_ref(
        &mut self,
        id: u64,
        f: &Files,
        name: &Name,
        log: &mut FilesLog,
    ) -> Result<Option<u8>> {
        let (dir, index, child, text) = name;
        let Some(ty) = f.inodes.get(child).map(|i| file_type(i.mode)) else {
            return Ok(None);
        };
        if f.names_hidden || !f.is_dir(*dir) || *child == ROOT_INO || f.odd.contains(child) {
            return Ok(None);
        }
        let done = self.step(id, log, &mut |v| {
            // (Its place in the folder can be damaged.)
            if unless_damaged(v.locate_entry(*dir, text))? != Some(None) {
                return Ok(false);
            }
            let item = encode_index(*child, ty, text);
            v.store
                .insert(SV, Key::new(*dir, T_DIR_INDEX, *index), &item)?;
            let entry = HashEntry {
                ino: *child,
                ty,
                index: *index,
                name: text.clone(),
            };
            v.insert_hash_entry(*dir, entry).map(|()| true)
        })?;
        if done != Some(true) {
            return Ok(None);
        }
        log.acts.push(format!(
            "subvolume {id}: made the name {} of inode {child} in directory {dir} again from the reference back to it",
            shown(text, *index, self.selected_is_encrypted())
        ));
        Ok(Some(ty))
    }

    /// Remove a name that leads to nothing. `false`: it stays.
    fn remove_dangling(
        &mut self,
        id: u64,
        f: &Files,
        name: &Name,
        at: &Places,
        log: &mut FilesLog,
    ) -> Result<bool> {
        let (dir, index, child, text) = name;
        let said = at.index.or(at.hash.map(|h| h.1));
        let say = shown(text, *index, self.selected_is_encrypted());
        let mut why = None;
        if !f.is_dir(*dir) {
            why = Some("the directory cannot be read");
        } else if at.hash.is_none() && unless_damaged(self.locate_entry(*dir, text))?.is_none() {
            why = Some("its hash item cannot be read");
        }
        let mut gone = false;
        if why.is_none() {
            let done = self.step(id, log, &mut |v| {
                if at.index.is_some() {
                    v.store.delete(SV, &Key::new(*dir, T_DIR_INDEX, *index))?;
                }
                if let Some((hash, ty)) = at.hash {
                    let e = HashEntry {
                        ino: *child,
                        ty,
                        index: *index,
                        name: text.clone(),
                    };
                    v.take_hash_entry(*dir, hash, &e)?;
                }
                Ok(())
            })?;
            gone = done.is_some();
        }
        let g = log.gone.entry(*child).or_insert_with(|| GoneInode {
            stays: true,
            ..GoneInode::default()
        });
        g.stays &= !gone;
        g.directory |= said == Some(file_type(S_IFDIR));
        g.file |= said != Some(file_type(S_IFDIR));
        g.names.insert((*dir, text.clone()));
        if gone {
            log.acts.push(format!(
                "subvolume {id}: removed dangling entry {say} in directory {dir} (inode {child} missing)"
            ));
        } else if let Some(why) = why {
            log.refused.push(format!(
                "subvolume {id}: dangling entry {say} in directory {dir} not removed: {why}"
            ));
        }
        Ok(gone)
    }
}
