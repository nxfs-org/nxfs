// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

/// Why a snapshot could not be read, and which file it was.
fn send_error(vol: &mut Vol, e: NxfsError) -> String {
    match with_vol!(*vol, v => v.send_failed_at()) {
        Some(file) => format!("send: {file}: {e}"),
        None => format!("send: {e}"),
    }
}

pub(super) fn write_stream_file(
    vol: &mut Vol,
    snap_id: u64,
    parent_id: Option<u64>,
    opts: &SendOptions,
    path: &str,
    file: File,
) -> Result<(u64, u64), String> {
    let mut sink = IoSink::new(file);
    let res = with_vol!(*vol, v => v.send(snap_id, parent_id, opts, &mut sink));
    if let Err(e) = res {
        return Err(match sink.io_err.take() {
            Some(io_e) => format!("send: write {path}: {io_e}"),
            None => send_error(vol, e),
        });
    }
    let (file, records, bytes) = sink
        .finish()
        .map_err(|e| format!("send: write {path}: {e}"))?;
    file.sync_all()
        .map_err(|e| format!("send: fsync {path}: {e}"))?;
    Ok((records, bytes))
}

pub(super) fn send_to_file(
    vol: &mut Vol,
    snap_id: u64,
    parent_id: Option<u64>,
    opts: &SendOptions,
    path: &str,
) -> Result<(u64, u64), String> {
    let partial = format!("{path}.partial");
    let file = File::create(&partial).map_err(|e| format!("send: create {path}: {e}"))?;
    let res = write_stream_file(vol, snap_id, parent_id, opts, path, file).and_then(|stats| {
        std::fs::rename(&partial, path)
            .map_err(|e| format!("send: rename {partial} to {path}: {e}"))?;
        // Make the rename durable too: a finished stream must not vanish
        // in a power cut after `send` reported success.
        let dir = match std::path::Path::new(path).parent() {
            Some(d) if !d.as_os_str().is_empty() => d,
            _ => std::path::Path::new("."),
        };
        File::open(dir)
            .and_then(|d| d.sync_all())
            .map_err(|e| format!("send: fsync {}: {e}", dir.display()))?;
        Ok(stats)
    });
    if res.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    res
}

/// Where the pieces of a stream come from: it calls the function for each one, and returns
/// how it ended (an error number, 0 for none, and a message).
type Pieces<'a> =
    &'a mut dyn FnMut(&mut dyn FnMut(&[u8]) -> Result<(), String>) -> Result<(u32, String), String>;

pub(super) fn receive_mounted_send_to_file(
    pieces: Pieces<'_>,
    path: &str,
) -> Result<(u64, u64), String> {
    let partial = format!("{path}.partial");
    let mut out: Option<BufWriter<File>> = None;
    let mut created = false;
    let mut tracker = FrameTracker::default();
    let res = pieces(&mut |chunk| {
        let w = match out.as_mut() {
            Some(w) => w,
            None => {
                let file =
                    File::create(&partial).map_err(|e| format!("send: create {path}: {e}"))?;
                created = true;
                out.insert(BufWriter::with_capacity(STREAM_BUF_BYTES, file))
            }
        };
        w.write_all(chunk)
            .map_err(|e| format!("send: write {path}: {e}"))?;
        tracker.observe(chunk);
        Ok(())
    })
    .and_then(|(errno, msg)| {
        if errno != 0 {
            return Err(if msg.is_empty() {
                format!("send: errno {errno}")
            } else {
                msg
            });
        }
        let Some(writer) = out.take() else {
            return Err("send: the stream is empty".into());
        };
        let file = writer
            .into_inner()
            .map_err(|e| format!("send: write {path}: {}", e.into_error()))?;
        file.sync_all()
            .map_err(|e| format!("send: fsync {path}: {e}"))?;
        drop(file);
        std::fs::rename(&partial, path)
            .map_err(|e| format!("send: rename {partial} to {path}: {e}"))?;
        let dir = match std::path::Path::new(path).parent() {
            Some(d) if !d.as_os_str().is_empty() => d,
            _ => std::path::Path::new("."),
        };
        File::open(dir)
            .and_then(|d| d.sync_all())
            .map_err(|e| format!("send: fsync {}: {e}", dir.display()))?;
        Ok((tracker.completed_records, tracker.bytes))
    });
    if res.is_err() {
        drop(out);
        // Only remove a .partial this run made: a daemon refusal before any
        // data must not delete a file of the same name (review finding).
        if created {
            let _ = std::fs::remove_file(&partial);
        }
    }
    res
}

pub(super) fn receive_mounted_send_to_stdout(pieces: Pieces<'_>) -> Result<(u64, u64), String> {
    let stdout = io::stdout();
    let mut writer = BufWriter::with_capacity(STREAM_BUF_BYTES, stdout.lock());
    let mut tracker = FrameTracker::default();
    let (errno, msg) = pieces(&mut |chunk| {
        writer
            .write_all(chunk)
            .map_err(|e| format!("send: write stdout: {e}"))?;
        tracker.observe(chunk);
        Ok(())
    })?;
    if errno != 0 {
        return Err(if msg.is_empty() {
            format!("send: errno {errno}")
        } else {
            msg
        });
    }
    if tracker.bytes == 0 {
        return Err("send: the stream is empty".into());
    }
    writer
        .flush()
        .map_err(|e| format!("send: write stdout: {e}"))?;
    Ok((tracker.completed_records, tracker.bytes))
}

pub(super) fn cmd_send(args: &[String]) -> Result<(), String> {
    let (target, tail) = parse_target(args)?;
    let snap_spec = tail.first().ok_or(USAGE)?;
    let mut parent_spec: Option<&str> = None;
    let mut lz4 = false;
    let mut out_path: Option<&str> = None;
    let mut i = 1;
    while i < tail.len() {
        match tail[i].as_str() {
            "--parent" => {
                i += 1;
                let p = tail
                    .get(i)
                    .ok_or_else(|| format!("--parent requires an argument\n{USAGE}"))?;
                if parent_spec.replace(p.as_str()).is_some() {
                    return Err(format!("--parent specified more than once\n{USAGE}"));
                }
            }
            "--lz4" => lz4 = true,
            "-o" => {
                i += 1;
                let o = tail
                    .get(i)
                    .ok_or_else(|| format!("-o requires an argument\n{USAGE}"))?;
                if out_path.replace(o.as_str()).is_some() {
                    return Err(format!("-o specified more than once\n{USAGE}"));
                }
            }
            other => {
                if let Some(val) = other.strip_prefix("-o")
                    && !val.is_empty()
                {
                    if out_path.replace(val).is_some() {
                        return Err(format!("-o specified more than once\n{USAGE}"));
                    }
                } else {
                    return Err(format!("unknown option {other}\n{USAGE}"));
                }
            }
        }
        i += 1;
    }

    let target_file = match out_path {
        None | Some("-") => None,
        Some(p) => Some(p),
    };
    // SAFETY: isatty has no memory-safety preconditions; STDOUT_FILENO is a valid fd.
    if target_file.is_none() && unsafe { libc::isatty(libc::STDOUT_FILENO) } != 0 {
        return Err(
            "send: refusing to write binary stream to a terminal (use -o FILE or redirect stdout)"
                .into(),
        );
    }

    match target {
        Target::Image(img) => {
            let mut vol = mount(img, true)?;
            let subs = with_vol!(vol, v => v.list_subvols()).map_err(err)?;
            let snap = resolve_subvol(&subs, snap_spec, "snapshot")?;
            let snap_id = snap.id;
            let snap_name = if snap.name.is_empty() {
                snap.id.to_string()
            } else {
                String::from_utf8_lossy(&snap.name).into_owned()
            };
            let parent_id = match parent_spec {
                Some(p) => Some(resolve_subvol(&subs, p, "parent snapshot")?.id),
                None => None,
            };

            let opts = SendOptions::new().with_lz4(lz4);
            let (records, bytes) = match target_file {
                None => {
                    let stdout = io::stdout();
                    let mut sink = IoSink::new(stdout.lock());
                    let res = with_vol!(vol, v => v.send(snap_id, parent_id, &opts, &mut sink));
                    if let Err(e) = res {
                        return Err(match sink.io_err.take() {
                            Some(io_e) => format!("send: write stdout: {io_e}"),
                            None => send_error(&mut vol, e),
                        });
                    }
                    let (_out, records, bytes) = sink
                        .finish()
                        .map_err(|e| format!("send: write stdout: {e}"))?;
                    (records, bytes)
                }
                Some(path) => send_to_file(&mut vol, snap_id, parent_id, &opts, path)?,
            };

            let kind = if parent_id.is_some() {
                "incremental"
            } else {
                "full"
            };
            eprintln!("nxfs: sent {snap_name} ({kind}, {records} records, {bytes} bytes)");
        }
        Target::Mount(dir) => {
            let mut req = vec!["send", snap_spec.as_str()];
            if let Some(p) = parent_spec {
                req.push("--parent");
                req.push(p);
            }
            if lz4 {
                req.push("--lz4");
            }
            let save = |pieces: Pieces<'_>| match target_file {
                None => receive_mounted_send_to_stdout(pieces),
                Some(path) => receive_mounted_send_to_file(pieces, path),
            };
            #[cfg(target_os = "linux")]
            let on = module::open(dir);
            #[cfg(not(target_os = "linux"))]
            let on: Option<File> = None;
            let (records, bytes) = match on {
                #[cfg(target_os = "linux")]
                Some(on) => {
                    let mut stream = module_stream(&on, snap_spec, parent_spec, lz4)?;
                    save(&mut |each| {
                        let mut buf = vec![0; 64 * 1024];
                        loop {
                            match stream.read(&mut buf) {
                                Ok(0) => return Ok((0, String::new())),
                                Ok(n) => each(&buf[..n])?,
                                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                                Err(e) => return Err(format!("send: {e} (see the kernel log)")),
                            }
                        }
                    })?
                }
                _ => {
                    let mut stream = ctl::connect(dir)?;
                    ctl::write_request(&mut stream, &req)
                        .map_err(|e| format!("send: write control request: {e}"))?;
                    save(&mut |each| ctl::read_stream_chunks(&mut stream, each))?
                }
            };
            let kind = if parent_spec.is_some() {
                "incremental"
            } else {
                "full"
            };
            eprintln!("nxfs: sent {snap_spec} ({kind}, {records} records, {bytes} bytes)");
        }
    }
    Ok(())
}

/// The stream of a snapshot of a volume that the kernel module has mounted.
#[cfg(target_os = "linux")]
fn module_stream(on: &File, snap: &str, parent: Option<&str>, lz4: bool) -> Result<File, String> {
    let (subs, _) = module::list(on).map_err(|e| format!("send: {e}"))?;
    let id = resolve_subvol(&subs, snap, "snapshot")?.id;
    let parent = match parent {
        Some(p) => Some(resolve_subvol(&subs, p, "parent snapshot")?.id),
        None => None,
    };
    module::send(on, id, parent, lz4).map_err(|e| format!("send: {e}"))
}

/// What a stream has that this version does not know: names of features, for a message,
/// and the number of records that were passed over.
pub(super) fn not_known<R: StreamSource>(reader: &StreamReader<'_, R>) -> (String, u64) {
    (
        reader.unknown_features().join(", "),
        reader.skipped_optional(),
    )
}

pub(super) fn receive_err(
    input_label: &str,
    io_err: Option<io::Error>,
    e: NxfsError,
    lacks: String,
) -> String {
    let detail = match io_err {
        Some(io_e) => format!("read {input_label}: {io_e}"),
        None if !lacks.is_empty() => format!("the stream needs what this version lacks: {lacks}"),
        None => format!("{e}"),
    };
    format!(
        "receive: {detail} (any partial subvolume is left RECEIVING and will be reclaimed on the next mount, receive, or repair)"
    )
}

pub(super) fn cmd_receive(args: &[String]) -> Result<(), String> {
    let img = args.first().ok_or(USAGE)?;
    let mut in_path: Option<&str> = None;
    let mut name_override: Option<&str> = None;
    let mut basic = false;
    let mut i = 1;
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
            "--basic" => basic = true,
            "--name" => {
                i += 1;
                let n = args
                    .get(i)
                    .ok_or_else(|| format!("--name requires an argument\n{USAGE}"))?;
                if name_override.replace(n.as_str()).is_some() {
                    return Err(format!("--name specified more than once\n{USAGE}"));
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

    let source_file = match in_path {
        None | Some("-") => None,
        Some(p) => Some(p),
    };
    let mut opts = ReceiveOptions::new().with_basic(basic);
    opts.name = name_override.map(|n| n.as_bytes().to_vec());

    let opened_file = match source_file {
        Some(path) => Some((
            path,
            File::open(path).map_err(|e| format!("receive: open {path}: {e}"))?,
        )),
        None => None,
    };

    let mut vol = mount(img, false)?;
    let (id, skipped) = match opened_file {
        Some((path, file)) => {
            let mut src = IoSource::new(file);
            let mut reader = StreamReader::new(&mut src);
            let r = with_vol!(vol, v => v.receive_from(&mut reader, &opts));
            let (lacks, skipped) = not_known(&reader);
            match r {
                Ok(id) => (id, skipped),
                Err(e) => return Err(receive_err(path, src.io_err, e, lacks)),
            }
        }
        None => {
            let stdin = io::stdin();
            let mut src = IoSource::new(stdin.lock());
            let mut reader = StreamReader::new(&mut src);
            let r = with_vol!(vol, v => v.receive_from(&mut reader, &opts));
            let (lacks, skipped) = not_known(&reader);
            match r {
                Ok(id) => (id, skipped),
                Err(e) => return Err(receive_err("stdin", src.io_err, e, lacks)),
            }
        }
    };

    let name = match name_override {
        Some(n) => n.to_string(),
        None => {
            let subs = with_vol!(vol, v => v.list_subvols()).map_err(err)?;
            subs.into_iter()
                .find(|s| s.id == id)
                .map(|s| String::from_utf8_lossy(&s.name).into_owned())
                .unwrap_or_else(|| id.to_string())
        }
    };
    close(vol)?;
    println!("nxfs: received {name} as subvolume {id}");
    if skipped > 0 {
        println!("note: records of a later version that were passed over: {skipped}");
    }
    Ok(())
}
