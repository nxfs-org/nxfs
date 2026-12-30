// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

pub(super) fn fmt_uuid(u: &[u8; 16]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(36);
    for (i, b) in u.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        let _ = write!(out, "{b:02x}");
    }
    out
}

#[derive(Default)]
pub(super) struct SendInfoCounts {
    pub(super) header: u64,
    pub(super) subvol: u64,
    pub(super) inode: u64,
    inode_final: u64,
    pub(super) link: u64,
    pub(super) unlink: u64,
    pub(super) symlink: u64,
    pub(super) write: u64,
    write_lz4: u64,
    pub(super) hole: u64,
    pub(super) truncate: u64,
    xattr_set: u64,
    xattr_del: u64,
    pub(super) delete: u64,
    pub(super) end: u64,
}

pub(super) fn inspect_stream<R: Read>(input: R, label: &str) -> Result<(), String> {
    let tracker = Cell::new(FrameTracker::default());
    let mut src = IoSource::with_tracker(input, &tracker);
    let mut reader = StreamReader::new(&mut src);

    let mut header = None;
    let mut subvol = None;
    let mut end_rec = None;
    let mut counts = SendInfoCounts::default();
    let mut seq = 0u64;
    let mut err_info: Option<(FrameTracker, NxfsError)> = None;

    let fail_at = |t: FrameTracker, msg: &str| -> String {
        format!(
            "send-info: {label}: record {} (offset {}): {msg}",
            t.cur_record_index, t.cur_record_offset
        )
    };

    loop {
        match reader.next_record_with_flags() {
            Ok(Some((rec, flags))) => {
                let pos = tracker.get();
                if seq == 0 {
                    match rec {
                        Record::Header(h) => {
                            header = Some(h);
                            counts.header += 1;
                        }
                        _ => return Err(fail_at(pos, "expected HEADER as first record")),
                    }
                } else if seq == 1 {
                    match rec {
                        Record::Subvol(s) => {
                            subvol = Some(s);
                            counts.subvol += 1;
                        }
                        _ => return Err(fail_at(pos, "expected SUBVOL as second record")),
                    }
                } else {
                    match rec {
                        Record::Header(_) => {
                            return Err(fail_at(pos, "unexpected duplicate HEADER record"));
                        }
                        Record::Subvol(_) => {
                            return Err(fail_at(pos, "unexpected duplicate SUBVOL record"));
                        }
                        Record::Inode(_) => {
                            counts.inode += 1;
                            if flags & FLAG_FINAL != 0 {
                                counts.inode_final += 1;
                            }
                        }
                        Record::Link { .. } => counts.link += 1,
                        Record::Unlink { .. } => counts.unlink += 1,
                        Record::Symlink { .. } => counts.symlink += 1,
                        Record::Write { .. } => {
                            counts.write += 1;
                            if flags & FLAG_LZ4 != 0 {
                                counts.write_lz4 += 1;
                            }
                        }
                        Record::Hole { .. } => counts.hole += 1,
                        Record::Truncate { .. } => counts.truncate += 1,
                        Record::XattrSet { .. } => counts.xattr_set += 1,
                        Record::XattrDel { .. } => counts.xattr_del += 1,
                        Record::Delete { .. } => counts.delete += 1,
                        Record::End(e) => {
                            counts.end += 1;
                            end_rec = Some(e);
                        }
                    }
                }
                seq += 1;
            }
            Ok(None) => break,
            Err(e) => {
                err_info = Some((tracker.get(), e));
                break;
            }
        }
    }

    let (lacks, skipped_optional) = not_known(&reader);
    if let Some((pos, e)) = err_info {
        let msg = match src.io_err.take() {
            Some(io_e) => format!("read error: {io_e}"),
            None if !lacks.is_empty() => format!("needs what this version lacks: {lacks}"),
            None => format!("{e}"),
        };
        return Err(fail_at(pos, &msg));
    }

    let final_pos = tracker.get();
    let (Some(hdr), Some(sv), Some(end)) = (header, subvol, end_rec) else {
        return Err(fail_at(
            final_pos,
            "truncated stream (missing HEADER, SUBVOL, or END)",
        ));
    };

    let kind = if hdr.is_incremental() {
        "incremental"
    } else {
        "full"
    };
    println!("stream version: {STREAM_VERSION}");
    println!("program version: {}", hdr.engine_version);
    println!("kind: {kind}");
    println!("volume uuid: {}", fmt_uuid(&hdr.volume_uuid));
    println!(
        "snapshot uuid: {} (generation {})",
        fmt_uuid(&hdr.snapshot_uuid),
        hdr.snapshot_generation
    );
    if hdr.is_incremental() {
        println!(
            "parent uuid: {} (generation {})",
            fmt_uuid(&hdr.parent_uuid),
            hdr.parent_generation
        );
    }
    if counts.write_lz4 > 0 {
        println!("compression: lz4 ({} WRITE record(s))", counts.write_lz4);
    } else {
        println!("compression: none");
    }
    println!(
        "subvol: {} (next_ino {})",
        String::from_utf8_lossy(&sv.name),
        sv.next_ino
    );
    println!("records:");
    println!("  HEADER:    {}", counts.header);
    println!("  SUBVOL:    {}", counts.subvol);
    println!(
        "  INODE:     {} ({} final)",
        counts.inode, counts.inode_final
    );
    println!("  LINK:      {}", counts.link);
    println!("  UNLINK:    {}", counts.unlink);
    println!("  SYMLINK:   {}", counts.symlink);
    println!("  WRITE:     {} ({} lz4)", counts.write, counts.write_lz4);
    println!("  HOLE:      {}", counts.hole);
    println!("  TRUNCATE:  {}", counts.truncate);
    println!("  XATTR_SET: {}", counts.xattr_set);
    println!("  XATTR_DEL: {}", counts.xattr_del);
    println!("  DELETE:    {}", counts.delete);
    if skipped_optional > 0 {
        println!("  OPTIONAL:  {skipped_optional} (skipped)");
    }
    println!("  END:       {}", counts.end);
    println!(
        "totals: {} records (excluding END), {} payload bytes, {} stream bytes, chained crc 0x{:08x}",
        end.record_count, end.total_payload_bytes, final_pos.bytes, end.chained_crc
    );
    Ok(())
}

pub(super) fn cmd_send_info(args: &[String]) -> Result<(), String> {
    let mut in_path: Option<&str> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-i" => {
                i += 1;
                let p = args
                    .get(i)
                    .ok_or_else(|| format!("-i requires an argument\n{USAGE}"))?;
                if in_path.replace(p.as_str()).is_some() {
                    return Err(format!("-i specified more than once\n{USAGE}"));
                }
            }
            other => {
                if let Some(val) = other.strip_prefix("-i")
                    && !val.is_empty()
                {
                    if in_path.replace(val).is_some() {
                        return Err(format!("-i specified more than once\n{USAGE}"));
                    }
                } else {
                    return Err(format!("unknown option {other}\n{USAGE}"));
                }
            }
        }
        i += 1;
    }
    match in_path {
        None | Some("-") => {
            let stdin = io::stdin();
            inspect_stream(stdin.lock(), "stdin")
        }
        Some(path) => {
            let file = File::open(path).map_err(|e| format!("send-info: open {path}: {e}"))?;
            inspect_stream(file, path)
        }
    }
}
