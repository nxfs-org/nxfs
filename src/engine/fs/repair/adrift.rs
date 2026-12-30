// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Files and folders that nothing leads to.

use super::files::{Files, FilesLog, Name, shown};
use super::*;

/// What came of a try to give an inode a name in `/lost+found`.
enum Moved {
    To(Name),
    /// The root folder cannot take it.
    NoPlace,
    NoRoom,
}

impl<D: BlockDevice> Volume<D> {
    /// An inode without a name that is not deleted gets one in `/lost+found`; so
    /// does one folder of each circle that nothing leads to. `links` are all names
    /// that lead to an inode.
    #[inline(never)]
    pub(super) fn settle_adrift(
        &mut self,
        id: u64,
        f: &Files,
        mut links: BTreeMap<Name, u8>,
        log: &mut FilesLog,
    ) -> Result<()> {
        let named: BTreeSet<u64> = links.keys().map(|n| n.2).collect();
        let filled: BTreeSet<u64> = links.keys().map(|n| n.0).collect();
        let deleted = self.marked_as_deleted(id)?;
        let adrift: Vec<u64> = f
            .inodes
            .keys()
            .copied()
            .filter(|i| *i != ROOT_INO && !named.contains(i) && !deleted.contains(i))
            .collect();
        if f.names_hidden {
            if let Some(first) = adrift.first() {
                log.refused.push(format!(
                    "subvolume {id}: {} inodes have no name (the first: {first}): left alone, as an item that may hold it cannot be read",
                    adrift.len()
                ));
            }
            return Ok(());
        }
        // What stays where it is, and what is below it.
        let mut anchors = BTreeSet::from([ROOT_INO]);
        let mut unlinked: Vec<u64> = Vec::new();
        for ino in adrift {
            let Some(i) = f.inodes.get(&ino) else {
                continue;
            };
            if i.nlink == 0 && !filled.contains(&ino) {
                let done = self.step(id, log, &mut |v| v.store.mark_set(id, ino))?;
                if done.is_some() {
                    log.acts.push(format!(
                        "subvolume {id}: unreachable inode {ino} (nlink 0) queued for reclamation"
                    ));
                }
                continue;
            }
            anchors.insert(ino);
            match self.move_adrift(id, ino, i, None, log)? {
                Moved::To(name) => {
                    log.acts.push(format!(
                        "subvolume {id}: unreachable inode {ino} linked as /lost+found/{}",
                        String::from_utf8_lossy(&name.3)
                    ));
                    anchors.insert(name.0);
                    links.insert(name, file_type(i.mode));
                }
                Moved::NoPlace => unlinked.push(ino),
                Moved::NoRoom => {}
            }
        }
        self.open_circles(id, f, links, anchors, &mut unlinked, log)?;
        if let Some(first) = unlinked.first() {
            log.refused.push(format!(
                "subvolume {id}: {} unreachable inodes (the first: {first}) not linked into /lost+found: the root directory cannot be read, or its counter for new entries is at its end",
                unlinked.len()
            ));
        }
        Ok(())
    }

    /// Give `ino` a name in `/lost+found`, and take the one away that is in the
    /// circle, both in one step.
    fn move_adrift(
        &mut self,
        id: u64,
        ino: u64,
        i: &InodeItem,
        old: Option<(&Name, Option<Key>)>,
        log: &mut FilesLog,
    ) -> Result<Moved> {
        let done = self.step(id, log, &mut |v| {
            let Some(dir) = v.lost_and_found()? else {
                return Ok(None);
            };
            if let Some((name, back)) = old {
                v.take_name(name, back)?;
            }
            let mut text = format!("{ino}");
            for suffix in 1..=1000u32 {
                match v.find_entry_ino(dir, text.as_bytes()) {
                    Ok(None) => break,
                    Ok(Some(_)) | Err(NxfsError::Corrupted) => {}
                    Err(e) => return Err(e),
                }
                text = format!("{ino}.{suffix}");
            }
            let text = text.into_bytes();
            let index = v.add_entry(dir, &text, ino, file_type(i.mode))?;
            v.add_ref(ino, dir, index, &text)?;
            if i.is_dir() {
                let mut d = v.inode(dir)?;
                d.nlink = d.nlink.checked_add(1).ok_or(NxfsError::TooManyLinks)?;
                v.put_inode(dir, &mut d)?;
            }
            Ok(Some((dir, index, ino, text)))
        })?;
        Ok(match done {
            None => Moved::NoRoom,
            Some(None) => Moved::NoPlace,
            Some(Some(name)) => Moved::To(name),
        })
    }

    /// Take a name out of all three places.
    pub(super) fn take_name(&mut self, name: &Name, back: Option<Key>) -> Result<()> {
        let (dir, index, child, text) = name;
        let at = Key::new(*dir, T_DIR_INDEX, *index);
        if let Some(item) = self.store.get(SV, &at)? {
            let e = decode_index(&item)?;
            if e.0 == *child && e.2 == *text {
                self.store.delete(SV, &at)?;
            }
        }
        if let Some((k, e)) = self.locate_entry(*dir, text)?
            && (e.ino, e.index) == (*child, *index)
        {
            self.take_hash_entry(*dir, k.offset, &e)?;
        }
        match back {
            Some(k) => self.take_ref(k, name),
            None => Ok(()),
        }
    }

    /// Folders that lead only to each other: the one with the lowest number loses its
    /// name in the circle.
    #[inline(never)]
    fn open_circles(
        &mut self,
        id: u64,
        f: &Files,
        mut links: BTreeMap<Name, u8>,
        mut anchors: BTreeSet<u64>,
        unlinked: &mut Vec<u64>,
        log: &mut FilesLog,
    ) -> Result<()> {
        let encrypted = self.selected_is_encrypted();
        // (What is in a folder that cannot be read is where it belongs.)
        anchors.extend(links.keys().map(|n| n.0).filter(|d| !f.is_dir(*d)));
        while let Some(name) = first_circle(f, &links, &anchors) {
            let ino = name.2;
            let Some(i) = f.inodes.get(&ino) else {
                return Ok(());
            };
            let back = f.refs.get(&name).copied();
            let more = links.keys().any(|n| n.2 == ino && *n != name);
            // Damage can have given it a name outside of this circle as well.
            let moved = match more {
                true => self
                    .step(id, log, &mut |v| v.take_name(&name, back))?
                    .map_or(Moved::NoRoom, |()| Moved::To(name.clone())),
                false => self.move_adrift(id, ino, i, Some((&name, back)), log)?,
            };
            anchors.insert(ino);
            match moved {
                Moved::To(new) => {
                    log.acts.push(format!(
                        "subvolume {id}: directory {ino} was in a circle that nothing leads to: its name {} in directory {} is removed{}",
                        shown(&name.3, name.1, encrypted),
                        name.0,
                        match more {
                            true => String::new(),
                            false => format!(", and it is /lost+found/{} now", String::from_utf8_lossy(&new.3)),
                        }
                    ));
                    links.remove(&name);
                    if more {
                        anchors.remove(&ino);
                    } else {
                        anchors.insert(new.0);
                        links.insert(new, file_type(i.mode));
                    }
                }
                Moved::NoPlace => unlinked.push(ino),
                Moved::NoRoom => {}
            }
        }
        Ok(())
    }
}

/// A name in a circle of folders that nothing in `anchors` leads to: that of the
/// folder with the lowest number.
fn first_circle(f: &Files, links: &BTreeMap<Name, u8>, anchors: &BTreeSet<u64>) -> Option<Name> {
    let mut inside: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
    let mut above: BTreeMap<u64, &Name> = BTreeMap::new();
    for name in links.keys().filter(|n| f.is_dir(n.2)) {
        inside.entry(name.0).or_default().push(name.2);
        above.entry(name.2).or_insert(name);
    }
    let mut reached: BTreeSet<u64> = BTreeSet::new();
    let mut open: Vec<u64> = anchors.iter().copied().collect();
    while let Some(d) = open.pop() {
        if reached.insert(d)
            && let Some(list) = inside.get(&d)
        {
            open.extend(list);
        }
    }
    // Up from one that is not reached. Nothing above it is, so this ends in a circle.
    let mut at = *above.keys().find(|d| !reached.contains(d))?;
    let mut path: Vec<u64> = Vec::new();
    let circle = loop {
        if let Some(n) = path.iter().position(|&d| d == at) {
            break &path[n..];
        }
        path.push(at);
        at = above.get(&at)?.0;
    };
    let low = circle.iter().min()?;
    above.get(low).map(|&n| n.clone())
}
