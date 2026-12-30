// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

// Which commit a pool is opened with, and what each device is then (POOLS 5).
// No device is read here: the caller has read all slots and gives the device
// trees that are asked for.

use super::records_pool::{MemberRef, Members};
use alloc::vec::Vec;

pub type DeviceUuid = [u8; 16];

/// What a record or a GONE item says about a device that is not current.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Known {
    pub base_id: u64,
    pub base_parent: u64,
    pub base_trees: u64,
    pub base_parent_trees: u64,
    pub cursor_slot: u64,
    pub given_up: u64,
}

/// A member as a commit records it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Seat {
    pub device: DeviceUuid,
    pub number: u16,
    pub current: bool,
    pub known: Known,
}

impl Seat {
    fn of(m: &MemberRef<'_>) -> Self {
        Seat {
            device: m.device_uuid(),
            number: m.device_id(),
            current: m.is_current(),
            known: Known {
                base_id: m.base_id(),
                base_parent: m.base_parent(),
                base_trees: m.base_trees(),
                base_parent_trees: m.base_parent_trees(),
                cursor_slot: m.cursor_slot(),
                given_up: m.given_up(),
            },
        }
    }

    pub fn all(members: &Members<'_>) -> Vec<Self> {
        members.iter().map(|m| Self::of(&m)).collect()
    }
}

/// A good slot, as far as it matters here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Commit {
    pub generation: u64,
    pub id: u64,
    /// 0: there was none.
    pub parent: u64,
    /// `SlotRef::effective_trees_id`.
    pub trees: u64,
    pub parent_trees: u64,
    pub seats: Vec<Seat>,
    /// It has a feature that is not known: only the numbers above may be used, and
    /// `seats` is empty.
    pub unknown: bool,
}

impl Commit {
    fn seat(&self, device: &DeviceUuid) -> Option<&Seat> {
        self.seats.iter().find(|s| s.device == *device)
    }

    /// Whether it counts the device as current; `None`: it does not name it.
    fn says(&self, device: &DeviceUuid) -> Option<bool> {
        self.seat(device).map(|s| s.current)
    }
}

/// A device that takes part (POOLS 5, step 1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub device: DeviceUuid,
    /// The good slots of both rings, the newest first, each once.
    pub slots: Vec<Commit>,
}

impl Device {
    pub fn newest(&self) -> Option<&Commit> {
        self.slots.first()
    }
}

/// A chunk, as far as reading it needs to know.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stripes {
    /// So many stripes may be missing: 0 for a single copy, all but one for a
    /// mirror, the parities for RAID-Z.
    pub spare: usize,
    pub seats: Vec<u16>,
}

/// What a device tree says.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tree {
    pub chunks: Vec<Stripes>,
    pub gone: Vec<(DeviceUuid, Known)>,
}

/// Asks for the device tree of a commit.
pub enum TreeRead {
    Read(Tree),
    /// No copy of a node is good, although members that have it are here.
    Damaged,
    /// The members of a system chunk that are current are not here.
    Missing,
}

/// What a device is under a head.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Current,
    /// It lacks something that it should have. It is rebuilt from the start.
    Damaged,
    /// It has nothing of its own. `now`: only slots say so that will be written
    /// over, so it has to be recorded ("What is known only for now").
    Behind {
        now: bool,
    },
    /// The head does not name it, and it has nothing of its own.
    Outside {
        now: bool,
    },
    /// It knows a commit that the head does not know.
    NewerElsewhere,
    /// It has something of its own.
    Separate,
    /// Its newest slot has a feature that is not known, and nothing else explains
    /// the device.
    Unknown,
}

/// The place of a commit: slot `.1` of device `.0`.
pub type At = (usize, usize);

/// A commit that the pool could be opened with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub at: At,
    /// One for each device.
    pub roles: Vec<Role>,
    /// The current members that are here are enough to read it.
    pub readable: bool,
    /// Its device tree cannot be read, so only an older commit can be shown, and
    /// nothing is written (step 4).
    pub no_tree: bool,
}

impl Candidate {
    fn has(&self, role: Role) -> bool {
        self.roles.contains(&role)
    }
}

/// The result of step 3.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Choice {
    Head(Candidate),
    /// This device knows a feature that this version does not.
    Unknown(usize),
    /// The best one, but some devices know a newer commit, and those that have it
    /// are not here.
    NewerElsewhere(Candidate),
    /// This would be the right one, but it needs members that are not here.
    MembersMissing(Candidate),
    /// The parts, each with its newest commit; the best one is the last.
    UsedInParts(Vec<Candidate>),
    /// No commit can be read with the devices here.
    NothingReadable,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Opening {
    pub choice: Choice,
    /// Commits that were passed over because their device tree is damaged and nothing
    /// else says what a device is that they do not name. A message about a pool that
    /// cannot be opened begins with them. (If the members that have it are not here, that
    /// is what the message says.)
    pub undecided: Vec<At>,
}

/// A head, and the devices that are current by the second line of the first
/// table. All slots of these are "slots in our line".
struct Line<'a> {
    head: &'a Commit,
    gone: &'a [(DeviceUuid, Known)],
    current: Vec<bool>,
}

/// Reads the device tree of a commit with the devices that are marked.
pub type ReadTree<'r> = dyn FnMut(At, &[bool]) -> TreeRead + 'r;

/// The devices that take part.
pub struct Devices<'a>(pub &'a [Device]);

impl Devices<'_> {
    pub fn commit(&self, at: At) -> &Commit {
        &self.0[at.0].slots[at.1]
    }

    fn line<'a>(&self, head: &'a Commit, gone: &'a [(DeviceUuid, Known)]) -> Line<'a> {
        let current = |d: &Device| match (d.newest(), head.seat(&d.device)) {
            (Some(x), Some(r)) => r.current && has_all_of(x, head, &r.known),
            _ => false,
        };
        Line {
            head,
            gone,
            current: self.0.iter().map(current).collect(),
        }
    }

    /// The slots in our line, with their places.
    fn ours(&self, line: &Line<'_>) -> impl Iterator<Item = (At, &Commit)> {
        let devices = self.0.iter().enumerate();
        let current = devices.filter(|(i, _)| line.current[*i]);
        current.flat_map(|(i, d)| d.slots.iter().enumerate().map(move |(j, s)| ((i, j), s)))
    }

    /// `trees` is that of a slot in our line, or of a base that the head records.
    fn trees_in_line(&self, line: &Line<'_>, trees: u64) -> bool {
        let members = line.head.seats.iter().map(|s| &s.known);
        let mut bases = members.chain(line.gone.iter().map(|g| &g.1));
        self.ours(line).any(|(_, s)| is(trees, s.trees)) || bases.any(|k| is_base_trees(trees, k))
    }

    /// The first table: `by` says that the device is current. (`by` is the head, or
    /// the older commit that is asked in its place.)
    fn as_current(&self, line: &Line<'_>, by: &Commit, i: usize, r: &Known) -> Role {
        let d = &self.0[i];
        let Some(x) = d.newest() else {
            return Role::Damaged;
        };
        if has_all_of(x, by, r) {
            return Role::Current;
        }
        let in_line = self.ours(line).any(|(_, s)| s.id == x.id);
        let trees = !hides(x, line.head);
        if in_line && trees && x.trees == by.trees && x.says(&d.device) == Some(true) {
            return Role::Current;
        }
        // (A slot in our line that is neither the head nor its parent is older.)
        if in_line {
            return Role::Damaged;
        }
        let known = x.trees == by.trees || is(x.trees, by.parent_trees);
        if trees && (known || self.trees_in_line(line, x.trees)) {
            return Role::Behind { now: true };
        }
        alone(x, &d.device)
    }

    /// The second table: a record or a GONE item of `by` says that the device is
    /// behind.
    fn as_behind(&self, line: &Line<'_>, by: &Commit, i: usize, r: &Known) -> Role {
        let d = &self.0[i];
        let Some(x) = d.newest() else {
            return Role::Behind { now: false };
        };
        let says = x.says(&d.device);
        // What the record itself knows, it will know tomorrow too.
        let lasting = is_base(x, r)
            || is(x.id, r.given_up)
            || !hides(x, line.head) && is_base_trees(x.trees, r)
            || says == Some(false) && is(x.id, r.cursor_slot);
        if lasting {
            return Role::Behind { now: false };
        }
        let now = Role::Behind { now: true };
        if !hides(x, line.head) {
            let same = r.base_id != 0 && x.trees == by.trees;
            if same || self.trees_in_line(line, x.trees) {
                return now;
            }
        }
        // (Or it follows the commit before the base, and has the generation of the base: its
        // place could not be read when the base was written.)
        if (is(x.parent, r.base_id) || is(x.parent, r.base_parent))
            && says == Some(true)
            && let Some(unreported) = self.is_unreported(line, x, &d.device)
        {
            return match unreported {
                true => now,
                false => Role::NewerElsewhere,
            };
        }
        if says == Some(false) && (x.id == by.id || is(x.id, by.parent)) {
            return now;
        }
        if r.base_id == 0 && !x.unknown && says.is_none() {
            return Role::Behind { now: false };
        }
        alone(x, &d.device)
    }

    /// "One commit more": whether nobody was told about `x`, which only this device
    /// and others that have nothing newer can have. `None`: it counts no other
    /// member as current.
    fn is_unreported(&self, line: &Line<'_>, x: &Commit, device: &DeviceUuid) -> Option<bool> {
        let others = x.seats.iter().filter(|s| s.current && s.device != *device);
        let (mut some, mut plain, mut all) = (false, false, true);
        for o in others {
            some = true;
            let here = self.0.iter().position(|e| e.device == o.device);
            let explained = here.is_some_and(|e| self.is_plain(line, e));
            let has_it =
                here.is_some_and(|e| self.0[e].newest().is_some_and(|newest| newest.id == x.id));
            plain |= explained;
            all &= explained || has_it;
        }
        some.then_some(plain && all)
    }

    /// Explained under the head as current, or as behind by the base, the
    /// `trees_id` or the `cursor_slot` of its own record.
    fn is_plain(&self, line: &Line<'_>, i: usize) -> bool {
        let d = &self.0[i];
        let Some(x) = d.newest() else {
            return false;
        };
        let r = match line.head.seat(&d.device) {
            Some(r) if r.current => {
                return self.as_current(line, line.head, i, &r.known) == Role::Current;
            }
            Some(r) => &r.known,
            None => match line.gone.iter().find(|g| g.0 == d.device) {
                Some(g) => &g.1,
                None => return false,
            },
        };
        let same = r.base_id != 0 && x.trees == line.head.trees;
        is_base(x, r)
            || is(x.id, r.cursor_slot)
            || !hides(x, line.head) && (same || is_base_trees(x.trees, r))
    }

    /// What `by` says about the device, in a record or in one of its GONE items.
    fn by_record(
        &self,
        line: &Line<'_>,
        by: &Commit,
        gone: &[(DeviceUuid, Known)],
        i: usize,
    ) -> Option<Role> {
        let device = &self.0[i].device;
        if let Some(r) = by.seat(device) {
            return Some(match r.current {
                true => self.as_current(line, by, i, &r.known),
                false => self.as_behind(line, by, i, &r.known),
            });
        }
        let g = gone.iter().find(|g| g.0 == *device)?;
        Some(self.as_behind(line, by, i, &g.1))
    }

    /// The role of device `i`. `None`: the head does not name it, and what is left
    /// does not explain it.
    fn role(&self, line: &Line<'_>, i: usize) -> Option<Role> {
        let d = &self.0[i];
        if line.head.seat(&d.device).is_some() {
            return self.by_record(line, line.head, &[], i);
        }
        // It was never finished adding.
        let nothing = |x: &Commit| !x.unknown && x.says(&d.device).is_none();
        let Some(x) = d.newest().filter(|x| !nothing(x)) else {
            return Some(Role::Outside { now: false });
        };
        if let Some(role) = self.by_record(line, line.head, line.gone, i) {
            return Some(outside(role));
        }
        let ours = !hides(x, line.head) && self.trees_in_line(line, x.trees);
        ours.then_some(Role::Outside { now: true })
    }

    /// The commits of the line before the head `at`, the newest first (step 4). The
    /// first one that `read_older` can read is used, if its volume trees can be
    /// read as well.
    pub fn older(&self, at: At) -> Vec<At> {
        let head = self.commit(at);
        let line = self.line(head, &[]);
        let mut all: Vec<(At, &Commit)> = Vec::new();
        for (at, s) in self.ours(&line) {
            if s.generation < head.generation && all.iter().all(|o| o.1.id != s.id) {
                all.push((at, s));
            }
        }
        // Of several of one generation the one that the next slot names is meant.
        let named = |s: &Commit| self.ours(&line).any(|(_, n)| is(n.parent, s.id));
        let meant = |s: &Commit| {
            let mut twins = all
                .iter()
                .filter(|o| o.1.generation == s.generation && o.1.id != s.id);
            twins.clone().next().is_none() || named(s) && !twins.any(|o| named(o.1))
        };
        let mut found: Vec<_> = all.iter().filter(|(_, s)| !s.unknown && meant(s)).collect();
        found.sort_unstable_by_key(|(_, s)| core::cmp::Reverse(s.generation));
        found.into_iter().map(|(at, _)| *at).collect()
    }

    /// The device tree of an older commit, if all its chunks can be read with the
    /// members that it counts as current itself.
    pub fn read_older(&self, at: At, read: &mut ReadTree<'_>) -> Option<Tree> {
        let c = self.commit(at);
        let current = |d: &Device| c.says(&d.device) == Some(true);
        let here: Vec<bool> = self.0.iter().map(current).collect();
        match read(at, &here) {
            TreeRead::Read(tree) if self.can_read(c, &tree, &here) => Some(tree),
            _ => None,
        }
    }

    /// Whether the marked devices are enough for all chunks.
    fn can_read(&self, c: &Commit, tree: &Tree, here: &[bool]) -> bool {
        let has = |number: &u16| {
            let mut devices = self.0.iter().zip(here).filter(|(_, here)| **here);
            devices.any(|(d, _)| c.seat(&d.device).is_some_and(|s| s.number == *number))
        };
        tree.chunks.iter().all(|k| {
            let missing = k.seats.iter().filter(|s| !has(s)).count();
            missing <= k.spare
        })
    }

    /// Step 2 for one candidate. `None`: its device tree is damaged, and nothing says what
    /// some device is.
    fn judge(&self, at: At, read: &mut ReadTree<'_>) -> Option<Candidate> {
        let head = self.commit(at);
        // Which members are current does not depend on the GONE items.
        let line = self.line(head, &[]);
        let roles: Vec<_> = (0..self.0.len()).map(|i| self.role(&line, i)).collect();
        let current: Vec<_> = roles.iter().map(|r| *r == Some(Role::Current)).collect();
        let tree = match read(at, &current) {
            TreeRead::Read(tree) => tree,
            no => {
                let damaged = matches!(no, TreeRead::Damaged);
                let c = self.judge_without_tree(&line, at, roles.clone(), damaged, read);
                // (Without the members that have the tree it cannot be the head, but the
                // message is about them.)
                let short = || Candidate {
                    at,
                    roles: (roles.iter().map(|r| r.unwrap_or(Role::Separate))).collect(),
                    readable: false,
                    no_tree: true,
                };
                return c.or_else(|| (!damaged).then(short));
            }
        };
        let line = self.line(head, &tree.gone);
        let role = |(i, d): (usize, &Device)| {
            let own = || d.newest().map_or(Role::Separate, |x| alone(x, &d.device));
            self.role(&line, i).unwrap_or_else(own)
        };
        Some(Candidate {
            at,
            roles: self.0.iter().enumerate().map(role).collect(),
            readable: self.can_read(head, &tree, &current),
            no_tree: false,
        })
    }

    /// What nothing explains yet is judged by the older commit that would be shown,
    /// but with the line of the head.
    fn judge_without_tree(
        &self,
        line: &Line<'_>,
        at: At,
        roles: Vec<Option<Role>>,
        readable: bool,
        read: &mut ReadTree<'_>,
    ) -> Option<Candidate> {
        let mut older = None;
        if roles.contains(&None) {
            let mut all = self.older(at).into_iter();
            older = Some(all.find_map(|o| Some((o, self.read_older(o, read)?)))?);
        }
        let by_older = |i: usize| {
            let (o, tree) = older.as_ref()?;
            let role = self.by_record(line, self.commit(*o), &tree.gone, i);
            let d = &self.0[i];
            Some(outside(role.unwrap_or(alone(d.newest()?, &d.device))))
        };
        let roles = roles.into_iter().enumerate();
        Some(Candidate {
            at,
            roles: roles
                .map(|(i, r)| r.or_else(|| by_older(i)))
                .collect::<Option<_>>()?,
            readable,
            no_tree: true,
        })
    }

    /// All candidates, the best one last, and those about which nothing can be said.
    fn candidates(&self, read: &mut ReadTree<'_>) -> (Vec<Candidate>, Vec<At>) {
        let newest = |id: u64| {
            let has = |d: &&Device| d.newest().is_some_and(|x| x.id == id);
            self.0.iter().filter(has).count()
        };
        let mut all: Vec<(u64, usize, u64, At)> = Vec::new();
        for (i, d) in self.0.iter().enumerate() {
            if let Some(x) = d.newest()
                && !x.unknown
                && all.iter().all(|o| o.2 != x.id)
            {
                all.push((x.generation, newest(x.id), x.id, (i, 0)));
            }
        }
        all.sort_unstable();
        let (mut found, mut undecided) = (Vec::new(), Vec::new());
        for (.., at) in all {
            match self.judge(at, read) {
                Some(c) => found.push(c),
                None => undecided.push(at),
            }
        }
        (found, undecided)
    }

    /// Steps 2 and 3.
    pub fn choose(&self, read: &mut ReadTree<'_>) -> Opening {
        let (all, mut undecided) = self.candidates(read);
        undecided.retain(|at| !self.is_old(*at, &all));
        Opening {
            choice: self.best(all),
            undecided,
        }
    }

    /// One of `later` is not older and explains the device of this commit: it is an old
    /// one of a line that went on, for example the one that a rebuild began with.
    fn is_old(&self, at: At, later: &[Candidate]) -> bool {
        let open = [Role::NewerElsewhere, Role::Separate, Role::Unknown];
        later.iter().any(|c| {
            let generation = self.commit(c.at).generation;
            generation >= self.commit(at).generation && !open.contains(&c.roles[at.0])
        })
    }

    fn best(&self, all: Vec<Candidate>) -> Choice {
        let refused = [Role::NewerElsewhere, Role::Separate, Role::Unknown];
        let best = |f: &dyn Fn(&Candidate) -> bool| all.iter().rfind(|c| f(c)).cloned();
        if let Some(c) = best(&|c| c.readable && !refused.iter().any(|r| c.has(*r))) {
            return Choice::Head(c);
        }
        // (It is not a pool in parts, and must not look like one.)
        let mut roles = all.iter().rev().map(|c| &c.roles);
        if let Some(i) = roles.find_map(|r| r.iter().position(|r| *r == Role::Unknown)) {
            return Choice::Unknown(i);
        }
        if all.is_empty() {
            let unknown = |d: &Device| d.newest().is_some_and(|x| x.unknown);
            let i = self.0.iter().position(unknown);
            return i.map_or(Choice::NothingReadable, Choice::Unknown);
        }
        if let Some(c) = best(&|c| c.readable && !c.has(Role::Separate)) {
            return Choice::NewerElsewhere(c);
        }
        if let Some(c) = best(&|c| !c.readable && !c.has(Role::Separate)) {
            return Choice::MembersMissing(c);
        }
        match all.iter().any(|c| c.readable) {
            true => {
                let mut parts = Vec::new();
                for (i, c) in all.iter().enumerate() {
                    if !self.is_old(c.at, &all[i + 1..]) {
                        parts.push(c.clone());
                    }
                }
                Choice::UsedInParts(parts)
            }
            // Nothing can be read, in parts or not.
            false => match best(&|c| self.lacks_members(c.at)) {
                Some(c) => Choice::MembersMissing(c),
                None => Choice::NothingReadable,
            },
        }
    }

    /// Whether a member that the commit counts as current is not here.
    fn lacks_members(&self, at: At) -> bool {
        let here = |s: &Seat| self.0.iter().any(|d| d.device == s.device);
        self.commit(at).seats.iter().any(|s| s.current && !here(s))
    }

    /// `-o part`: the best commit that counts `device` as current. What is separate
    /// or newer elsewhere under it is given up. `None`: another device has to be
    /// named.
    pub fn part_of(&self, device: usize, read: &mut ReadTree<'_>) -> Option<Candidate> {
        let (all, _) = self.candidates(read);
        // (What a later version has written is not given up by this one.)
        all.into_iter()
            .rfind(|c| c.readable && c.roles[device] == Role::Current && !c.has(Role::Unknown))
    }
}

/// The same id, and there is one.
fn is(a: u64, b: u64) -> bool {
    a != 0 && a == b
}

/// A device with the newest slot `x` has all blocks of `by`, which counts it as
/// current (POOLS 4, C1).
fn has_all_of(x: &Commit, by: &Commit, r: &Known) -> bool {
    x.id == by.id || is(x.id, by.parent) || is(x.id, r.cursor_slot)
}

fn is_base(x: &Commit, r: &Known) -> bool {
    is(x.id, r.base_id) || is(x.id, r.base_parent)
}

fn is_base_trees(trees: u64, r: &Known) -> bool {
    r.base_id != 0 && (is(trees, r.base_trees) || is(trees, r.base_parent_trees))
}

/// A later version may have changed something that this one does not see: no
/// `trees_id` explains such a slot if it is not older than the head.
fn hides(x: &Commit, head: &Commit) -> bool {
    x.unknown && x.generation >= head.generation
}

/// It has something of its own, or knows somebody who has.
fn alone(x: &Commit, device: &DeviceUuid) -> Role {
    if x.unknown {
        Role::Unknown
    } else if x.says(device) == Some(false) {
        Role::NewerElsewhere
    } else {
        Role::Separate
    }
}

/// The same for a device that the head does not name.
fn outside(r: Role) -> Role {
    match r {
        Role::Behind { now } => Role::Outside { now },
        Role::Current | Role::Damaged => Role::Outside { now: true },
        r => r,
    }
}
