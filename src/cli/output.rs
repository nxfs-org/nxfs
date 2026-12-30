// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

/// Set when standard output could not be written.
pub(super) static OUTPUT_FAILED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// `println!` that does not panic when standard output is closed or full
/// (`nxfs ls ... | head`): the command still ends its work and closes the
/// volume, and `main` reports the failure.
pub(super) fn print_line(line: std::fmt::Arguments<'_>) {
    if let Err(e) = writeln!(io::stdout(), "{line}") {
        output_failed(&e);
    }
}

/// The same for `print!`.
pub(super) fn print_text(text: std::fmt::Arguments<'_>) {
    if let Err(e) = io::stdout().write_fmt(text) {
        output_failed(&e);
    }
}

pub(super) fn output_failed(e: &io::Error) {
    if !OUTPUT_FAILED.swap(true, std::sync::atomic::Ordering::Relaxed)
        && e.kind() != io::ErrorKind::BrokenPipe
    {
        eprintln!("nxfs: cannot write the output: {e}");
    }
}
