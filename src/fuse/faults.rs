// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Lines for the log about bad blocks that reads met. A program gets only "I/O error", and
//! nothing at all if another copy was good.

use super::*;
use nxfs::engine::store::Fault;

/// No more lines than this in `PERIOD`: a dead disk has many bad blocks.
const MOST: u32 = 20;
const PERIOD: Duration = Duration::from_secs(60);

static LIMIT: Mutex<Limit> = Mutex::new(Limit {
    since: None,
    lines: 0,
});

struct Limit {
    since: Option<Instant>,
    lines: u32,
}

impl Limit {
    fn line(&mut self, fault: Fault, now: Instant) -> Option<String> {
        if self.since.is_none_or(|s| now.duration_since(s) >= PERIOD) {
            (self.since, self.lines) = (Some(now), 0);
        }
        self.lines = self.lines.saturating_add(1);
        match self.lines {
            ..=MOST => Some(format!("nxfs: WARNING: {fault}")),
            n if n == MOST + 1 => {
                Some("nxfs: WARNING: more bad blocks; `nxfs fsck` finds them all".into())
            }
            _ => None,
        }
    }
}

/// What reads have met since the last call. Print it with `tell`, without the lock.
pub(super) fn take<D: BlockDevice>(v: &Volume<D>) -> Vec<Fault> {
    std::iter::from_fn(|| v.take_fault()).collect()
}

pub(super) fn tell(faults: Vec<Fault>) {
    if faults.is_empty() {
        return;
    }
    let mut limit = LIMIT.lock().unwrap_or_else(|p| p.into_inner());
    let now = Instant::now();
    for line in faults.into_iter().filter_map(|f| limit.line(f, now)) {
        eprintln!("{line}");
    }
}

#[test]
fn a_dead_disk_does_not_fill_the_log() {
    let mut limit = Limit {
        since: None,
        lines: 0,
    };
    let fault = |block| Fault {
        block,
        tree: None,
        error: Some(NxfsError::Io),
    };
    let start = Instant::now();
    let mut told = |now| -> Vec<String> {
        (0..1000)
            .filter_map(|b| limit.line(fault(b), now))
            .collect()
    };
    let lines = told(start);
    assert_eq!(lines.len(), 21);
    assert_eq!(
        lines[7],
        "nxfs: WARNING: block 7, data of a file, cannot be read"
    );
    assert_eq!(told(start + PERIOD / 2).len(), 0);
    assert_eq!(told(start + PERIOD).len(), 21);
}
