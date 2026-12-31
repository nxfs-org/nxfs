// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Why a volume cannot be written.

use super::*;
use crate::format::feature::Unknown;

/// Why this session is read-only although nobody asked for it, or could not be
/// made writable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WhyReadOnly {
    /// The place of this generation cannot be read in either ring, so a newer
    /// commit than the one mounted may be there (FORMAT 3.3, step 4).
    NewestUnread(u64),
    /// The trees of the newest commit, of this generation, are damaged. An older
    /// one is mounted.
    NewestDamaged(u64),
    /// Two good slots of this generation, the newest, are different.
    SlotsDiffer(u64),
    /// The first ring has no good slot, so newer commits may be lost. `repair`
    /// writes it again if all of it can be `read`.
    FirstRingLost { read: bool },
    /// A later version has put this on the volume, which this version does not
    /// know.
    LaterVersion(Vec<Unknown>),
    /// The volume has grown, and the list of its old sizes is damaged: nobody knows which
    /// blocks must stay as they are.
    OldSizesDamaged,
    /// The groups of blocks cannot be read, so nobody knows which blocks are free.
    GroupsUnread,
    /// Members of the pool are missing: there is no place for metadata where all
    /// members are. The option `degraded` allows to write.
    MembersMissing,
    /// The device, or a member of the pool, refused a write during the mount.
    WriteRefused,
}

impl core::fmt::Display for WhyReadOnly {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::NewestUnread(g) => write!(
                f,
                "the device cannot read the place of commit {g}, and it may hold newer changes"
            ),
            Self::NewestDamaged(g) => write!(
                f,
                "the newest commit (generation {g}) is damaged, and an older one is shown"
            ),
            Self::SlotsDiffer(g) => {
                write!(f, "the two copies of commit {g} are good but different")
            }
            Self::FirstRingLost { read } => {
                f.write_str(
                    "the first ring of commit slots is lost, and newer changes may be lost",
                )?;
                f.write_str(if *read {
                    " (repair writes it again)"
                } else {
                    ""
                })
            }
            Self::LaterVersion(unknown) => {
                f.write_str("a later version of NXFS has written it, with ")?;
                for (i, u) in unknown.iter().enumerate() {
                    f.write_str(if i > 0 { ", " } else { "" })?;
                    match u {
                        Unknown::Feature {
                            name: Some(name), ..
                        } => write!(f, "the feature \"{name}\"")?,
                        Unknown::Feature { class, bit, .. } => {
                            write!(f, "the feature {class:?} {bit}")?;
                        }
                        Unknown::Record { tag, version, .. } => {
                            write!(f, "the record {tag} version {version}")?;
                        }
                    }
                }
                Ok(())
            }
            Self::OldSizesDamaged => {
                f.write_str("the list of the sizes that it had before is damaged")
            }
            Self::GroupsUnread => {
                f.write_str("the list of its groups of blocks is damaged or cannot be read")
            }
            Self::MembersMissing => {
                f.write_str("members are missing (it can be written with the option `degraded`)")
            }
            Self::WriteRefused => f.write_str("the device refused a write during the mount"),
        }
    }
}

impl<D: BlockDevice> Store<D> {
    /// Make this session read-only for good. The first reason stays.
    pub(crate) fn force_read_only(&mut self, why: WhyReadOnly) {
        self.read_only = true;
        self.why_read_only.get_or_insert(why);
    }

    /// The mount could not write the newest slot again: nothing else is written,
    /// and `fsync` must not say that what the slot holds is durable.
    pub(crate) fn not_renewed(&mut self) {
        self.force_read_only(WhyReadOnly::WriteRefused);
        self.needs_remount = true;
    }

    pub(crate) fn first_ring_lost(&self) -> Option<WhyReadOnly> {
        let read = self.first_ring_lost?;
        Some(WhyReadOnly::FirstRingLost { read })
    }

    pub(crate) fn why_read_only(&self) -> Option<&WhyReadOnly> {
        self.why_read_only.as_ref()
    }

    /// For `repair`: if only the loss of the first ring keeps a volume that was
    /// mounted for writing from being written, go on from the second one. It
    /// writes both rings again (REPAIR 3, step 1). `ReadOnly`: something else does.
    #[inline(never)]
    pub(crate) fn go_on_from_second_ring(&mut self, now: (u64, u32), extra: &[u8]) -> Result<()> {
        if self.asked_read_only
            || self.later
            || self.why_read_only != Some(WhyReadOnly::FirstRingLost { read: true })
        {
            return Err(NxfsError::ReadOnly);
        }
        self.start_session(now, extra);
        self.start_writing()?;
        if self.needs_remount {
            return Err(NxfsError::Io);
        }
        self.session_mount_count = self.committed.mount_count.saturating_add(1);
        self.why_read_only = None;
        self.first_ring_lost = None;
        self.read_only = false;
        Ok(())
    }
}
