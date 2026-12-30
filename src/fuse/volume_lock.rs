// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

pub(super) type Shared<D> = Arc<VolLock<D>>;

/// The volume behind its lock; `None` once it is closed.
pub(super) struct VolLock<D: BlockDevice> {
    pub(super) vol: RwLock<Option<Volume<D>>>,
    /// Changes that were reported as done may be lost. Kept next to the
    /// volume, so that a `close` need not wait for a running commit.
    pub(super) lost: AtomicBool,
}

impl<D: BlockDevice> VolLock<D> {
    pub(super) fn new(vol: Option<Volume<D>>) -> Self {
        Self {
            vol: RwLock::new(vol),
            lost: AtomicBool::new(false),
        }
    }

    pub(super) fn read(&self) -> LockResult<RwLockReadGuard<'_, Option<Volume<D>>>> {
        self.vol.read()
    }

    pub(super) fn write(&self) -> LockResult<VolGuard<'_, D>> {
        let lost = &self.lost;
        match self.vol.write() {
            Ok(vol) => Ok(VolGuard { vol, lost }),
            Err(p) => {
                let vol = p.into_inner();
                Err(PoisonError::new(VolGuard { vol, lost }))
            }
        }
    }

    pub(super) fn changes_lost(&self) -> bool {
        self.lost.load(Ordering::Acquire)
    }
}

/// The write lock. Whoever had it, `lost` is right when it is free again.
pub(super) struct VolGuard<'a, D: BlockDevice> {
    pub(super) vol: RwLockWriteGuard<'a, Option<Volume<D>>>,
    pub(super) lost: &'a AtomicBool,
}

impl<D: BlockDevice> std::ops::Deref for VolGuard<'_, D> {
    type Target = Option<Volume<D>>;
    fn deref(&self) -> &Self::Target {
        &self.vol
    }
}

impl<D: BlockDevice> std::ops::DerefMut for VolGuard<'_, D> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.vol
    }
}

impl<D: BlockDevice> Drop for VolGuard<'_, D> {
    fn drop(&mut self) {
        // After a panic nothing is committed any more.
        if std::thread::panicking() || self.vol.as_ref().is_some_and(Volume::changes_lost) {
            self.lost.store(true, Ordering::Release);
        }
    }
}
