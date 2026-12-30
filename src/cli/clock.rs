// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

/// Set while the kernel keeps file times itself (`-o writeback`): the
/// engine then stamps from the same coarse clock. Mixing in the precise one,
/// up to a tick ahead, would make a file look read after it was written and
/// lose its first relatime update.
#[cfg(feature = "fuse")]
pub(super) static KERNEL_KEEPS_TIMES: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub(super) fn clock() -> (u64, u32) {
    #[cfg(all(feature = "fuse", target_os = "linux"))]
    if KERNEL_KEEPS_TIMES.load(std::sync::atomic::Ordering::Relaxed) {
        let mut t = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `t` is a valid timespec for the call to fill.
        if unsafe { libc::clock_gettime(libc::CLOCK_REALTIME_COARSE, &mut t) } == 0 {
            return (t.tv_sec as u64, t.tv_nsec as u32);
        }
    }
    system_stamp(SystemTime::now())
}

pub(super) fn system_stamp(t: SystemTime) -> (u64, u32) {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_secs().min(i64::MAX as u64), d.subsec_nanos()),
        Err(e) => {
            let d = e.duration();
            if d.subsec_nanos() == 0 {
                let magnitude = d.as_secs().min(i64::MAX as u64 + 1);
                let seconds = -(magnitude as i128) as i64;
                (seconds as u64, 0)
            } else {
                let magnitude = d.as_secs();
                if magnitude > i64::MAX as u64 {
                    (i64::MIN as u64, 0)
                } else {
                    let seconds = if magnitude == i64::MAX as u64 {
                        i64::MIN
                    } else {
                        -(magnitude as i64) - 1
                    };
                    (seconds as u64, 1_000_000_000 - d.subsec_nanos())
                }
            }
        }
    }
}

/// Only the FUSE frontend turns stored times back into `SystemTime`.
#[cfg(feature = "fuse")]
pub(super) fn system_time((s, ns): (u64, u32)) -> SystemTime {
    let signed = s as i64;
    let converted = if signed >= 0 {
        UNIX_EPOCH.checked_add(Duration::new(signed as u64, ns))
    } else {
        UNIX_EPOCH
            .checked_sub(Duration::from_secs(signed.unsigned_abs()))
            .and_then(|t| t.checked_add(Duration::from_nanos(u64::from(ns))))
    };
    converted.unwrap_or(UNIX_EPOCH)
}
