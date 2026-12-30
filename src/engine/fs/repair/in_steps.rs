// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Many changes of one kind on a volume that can be full (REPAIR 3, "On a full
//! volume"; SPACE 5: one step is the smallest piece).

use super::*;

/// Changes in one commit at most.
const PER_COMMIT: usize = 1024;
/// So many in a row without room, and the others are not tried any more. (Some need a
/// new node, and most do not.)
const MISSES: usize = 64;

impl<D: BlockDevice> Volume<D> {
    /// `change` for each of `what`, as many in one commit as there is room for.
    /// `cost`: what one of them costs, at most or nearly always. Returns the places
    /// in `what` of those that found no room, in order: they have changed nothing.
    pub(super) fn in_steps<T>(
        &mut self,
        class: Class,
        cost: &Cost,
        what: &[T],
        mut change: impl FnMut(&mut Self, &T) -> Result<()>,
    ) -> Result<Vec<usize>> {
        let mut left = Vec::new();
        let (mut at, mut most, mut misses) = (0, PER_COMMIT, 0);
        while at < what.len() {
            let r = self.txn_now(class, |v| {
                let mut n = 0;
                for x in what[at..].iter().take(most) {
                    if n > 0 && (v.store.batch_is_long() || !v.store.may(class, cost)) {
                        break;
                    }
                    change(v, x)?;
                    n += 1;
                }
                Ok(n)
            });
            match r {
                Ok(n) => {
                    at += n;
                    (most, misses) = ((most * 2).min(PER_COMMIT), 0);
                }
                Err(NxfsError::NoSpace) if self.store.needs_remount() => {
                    return Err(NxfsError::NoSpace);
                }
                Err(NxfsError::NoSpace) if most > 1 => most = (most / 8).max(1),
                Err(NxfsError::NoSpace) => {
                    misses += 1;
                    let to = match misses {
                        MISSES => what.len(),
                        _ => at + 1,
                    };
                    for i in at..to {
                        try_push(&mut left, i)?;
                    }
                    at = to;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(left)
    }
}
