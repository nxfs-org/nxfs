// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Deterministic interrupted-commit / unclean-mount fixture generator for the
//! NXFS Linux kernel module test suite (`kmod/linux/test/run-unclean.sh`).
//!
//! Uses the engine's own `BlockDevice` write/flush log model (`CrashDisk`) to
//! produce raw 4 KiB-aligned single-device v1 images (with production
//! `DEFAULT_GROUP_BLOCKS`, LZ4, and inline-data features) torn at every commit
//! phase, label update, ring fallback, and pending-reclaim state.
//!
//! Usage:
//!   cargo run --release --example unclean_fixtures -- --out-dir <DIR> [--seed <N>]

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use nxfs::NxfsError;
use nxfs::engine::format::{
    CommitSlot, DEFAULT_GROUP_BLOCKS, EXTENT_TREE, LABEL_MAGIC, Label, RING_A, RING_SLOTS,
    SLOT_MAGIC, WITH_INLINE, WITH_LZ4, get_u64, label_blocks, put_u32, put_u64, slot_blocks,
};
use nxfs::engine::fs::{Durability, FALLOC_KEEP_SIZE, MountOptions, S_IFIFO, Volume};
use nxfs::engine::node::NODE_MAGIC;
use nxfs::storage::{BLOCK_SIZE, BlockDevice, crc32c};

const TOTAL_BLOCKS: u64 = 8192;
const BASE_TIME: u64 = 1_700_000_000;

#[derive(Clone, Copy)]
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed | 1)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn fill(&mut self, buf: &mut [u8]) {
        for b in buf {
            *b = (self.next() & 0xff) as u8;
        }
    }
}

#[derive(Clone)]
struct Image {
    total: u64,
    blocks: BTreeMap<u64, Box<[u8; BLOCK_SIZE]>>,
}

impl Image {
    fn new(total: u64) -> Self {
        Self {
            total,
            blocks: BTreeMap::new(),
        }
    }

    fn get(&self, b: u64) -> [u8; BLOCK_SIZE] {
        match self.blocks.get(&b) {
            Some(d) => **d,
            None => [0u8; BLOCK_SIZE],
        }
    }

    fn put(&mut self, b: u64, d: &[u8; BLOCK_SIZE]) {
        self.blocks.insert(b, Box::new(*d));
    }

    fn tear_block(&mut self, b: u64, new_data: &[u8; BLOCK_SIZE], cut: usize) {
        let mut blk = self.get(b);
        blk[..cut].copy_from_slice(&new_data[..cut]);
        self.put(b, &blk);
    }

    fn write_to_file(&self, path: &Path) -> Result<(), String> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(path)
            .map_err(|e| format!("create {}: {e}", path.display()))?;
        file.set_len(self.total * BLOCK_SIZE as u64)
            .map_err(|e| format!("set_len {}: {e}", path.display()))?;
        for (&blk, data) in &self.blocks {
            if data.iter().all(|&x| x == 0) {
                continue;
            }
            file.write_all_at(&data[..], blk * BLOCK_SIZE as u64)
                .map_err(|e| format!("write block {blk} to {}: {e}", path.display()))?;
        }
        file.sync_data()
            .map_err(|e| format!("sync {}: {e}", path.display()))?;
        Ok(())
    }
}

#[derive(Clone)]
enum Ev {
    W(u64, Box<[u8; BLOCK_SIZE]>),
    F,
}

struct CrashDisk {
    img: Image,
    log: Rc<RefCell<Vec<Ev>>>,
}

impl CrashDisk {
    fn new(img: Image, log: Rc<RefCell<Vec<Ev>>>) -> Self {
        Self { img, log }
    }

    fn readonly(img: Image) -> Self {
        Self {
            img,
            log: Rc::new(RefCell::new(Vec::new())),
        }
    }
}

impl BlockDevice for CrashDisk {
    fn read_block(&self, b: u64, buf: &mut [u8; BLOCK_SIZE]) -> Result<(), i32> {
        if b >= self.img.total {
            return Err(5);
        }
        match self.img.blocks.get(&b) {
            Some(d) => buf.copy_from_slice(&d[..]),
            None => buf.fill(0),
        }
        Ok(())
    }

    fn write_block(&mut self, b: u64, buf: &[u8; BLOCK_SIZE]) -> Result<(), i32> {
        if b >= self.img.total {
            return Err(5);
        }
        self.img.put(b, buf);
        self.log.borrow_mut().push(Ev::W(b, Box::new(*buf)));
        Ok(())
    }

    fn total_blocks(&self) -> u64 {
        self.img.total
    }

    fn flush(&mut self) -> Result<(), i32> {
        self.log.borrow_mut().push(Ev::F);
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Variant {
    Prefix,
    Subset(u64),
    TornLast(usize),
}

fn crash_image(base: &Image, log: &[Ev], k: usize, var: Variant) -> Image {
    let mut img = base.clone();
    let last_flush = log[..k].iter().rposition(|e| matches!(e, Ev::F));
    let durable_end = last_flush.map_or(0, |i| i + 1);
    for e in &log[..durable_end] {
        if let Ev::W(b, d) = e {
            img.put(*b, d);
        }
    }
    let pending: Vec<(u64, &[u8; BLOCK_SIZE])> = log[durable_end..k]
        .iter()
        .filter_map(|e| match e {
            Ev::W(b, d) => Some((*b, &**d)),
            Ev::F => None,
        })
        .collect();
    match var {
        Variant::Prefix => {
            for (b, d) in &pending {
                img.put(*b, d);
            }
        }
        Variant::Subset(seed) => {
            let mut rng = Rng::new(0x1234_5678 ^ seed.rotate_left(17) ^ k as u64);
            for (b, d) in &pending {
                if rng.below(2) == 0 {
                    img.put(*b, d);
                }
            }
        }
        Variant::TornLast(cut) => {
            for (i, (b, d)) in pending.iter().enumerate() {
                if i + 1 == pending.len() {
                    img.tear_block(*b, d, cut);
                } else {
                    img.put(*b, d);
                }
            }
        }
    }
    img
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExpectFsck {
    Clean,
    LabelWarn,
    Fallback,
    SlotCopies,
    /// An older commit than the one before the newest: it can be read completely, but
    /// may lack its bitmaps (FORMAT 8).
    Bitmaps,
    Refuse,
}

impl ExpectFsck {
    fn as_str(self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::LabelWarn => "label_warn",
            Self::Fallback => "fallback",
            Self::SlotCopies => "slot_copies",
            Self::Bitmaps => "bitmaps",
            Self::Refuse => "refuse",
        }
    }
}

struct CaseSpec<'a> {
    id: &'a str,
    category: &'a str,
    expect_mount: bool,
    expect_gen: Option<u64>,
    expect_fallback: Option<u64>,
    expect_fsck: ExpectFsck,
    desc: &'a str,
}

struct Emitter {
    out_dir: PathBuf,
    rows: Vec<String>,
}

impl Emitter {
    fn new(out_dir: PathBuf) -> Result<Self, String> {
        fs::create_dir_all(&out_dir)
            .map_err(|e| format!("create dir {}: {e}", out_dir.display()))?;
        Ok(Self {
            out_dir,
            rows: Vec::new(),
        })
    }

    fn emit(&mut self, spec: &CaseSpec<'_>, img: &Image) -> Result<(), String> {
        let id = spec.id;
        // Self-verify against the engine's read-only mount path before writing.
        match Volume::mount(
            CrashDisk::readonly(img.clone()),
            true,
            (BASE_TIME + 9999, 0),
        ) {
            Ok(mut vol) => {
                if !spec.expect_mount {
                    return Err(format!(
                        "case {id}: expected mount refusal, but mounted gen {}",
                        vol.store.generation()
                    ));
                }
                let got_gen = vol.store.generation();
                if let Some(want_gen) = spec.expect_gen
                    && got_gen != want_gen
                {
                    return Err(format!(
                        "case {id}: expected gen {want_gen}, engine selected {got_gen}"
                    ));
                }
                let got_fb = vol.mounted_fallback();
                if got_fb != spec.expect_fallback {
                    return Err(format!(
                        "case {id}: expected fallback {:?}, got {got_fb:?}",
                        spec.expect_fallback
                    ));
                }
                let report = vol.check();
                match spec.expect_fsck {
                    ExpectFsck::Fallback => {
                        // One finding: the newest commit. The older one has none.
                        let p = &report.problems;
                        let newest = format!("newest commit (generation {})", got_fb.unwrap_or(0));
                        if p.len() != 1 || !p[0].starts_with(&newest) {
                            return Err(format!(
                                "case {id}: expected only the newest commit in fsck, got {p:?}"
                            ));
                        }
                    }
                    ExpectFsck::SlotCopies => {
                        let p = &report.problems;
                        if p.len() != 1 || !p[0].ends_with("two copies are valid but differ") {
                            return Err(format!(
                                "case {id}: expected only differing slot copies in fsck, got {p:?}"
                            ));
                        }
                    }
                    ExpectFsck::Bitmaps => {
                        let newest = got_fb.map(|g| format!("newest commit (generation {g})"));
                        let known = |p: &String| {
                            p.starts_with("block group ") && p.contains("bitmap")
                                || newest.as_ref().is_some_and(|n| p.starts_with(n))
                        };
                        if !report.problems.iter().all(known) {
                            return Err(format!(
                                "case {id}: expected only bitmaps in fsck, got {:?}",
                                report.problems
                            ));
                        }
                    }
                    ExpectFsck::Clean => {
                        if !report.ok() {
                            return Err(format!(
                                "case {id}: expected clean fsck, got {:?}",
                                report.problems
                            ));
                        }
                    }
                    ExpectFsck::LabelWarn => {
                        if report.problems.is_empty()
                            || !report.problems.iter().all(|p| p.starts_with("labels:"))
                        {
                            return Err(format!(
                                "case {id}: expected label-only fsck problems, got {:?}",
                                report.problems
                            ));
                        }
                    }
                    ExpectFsck::Refuse => {
                        return Err(format!("case {id}: Refuse fsck requires mount refusal"));
                    }
                }
            }
            Err(e) => {
                if spec.expect_mount {
                    return Err(format!(
                        "case {id}: expected mount success, got engine error {e:?}"
                    ));
                }
                if !matches!(e, NxfsError::Corrupted | NxfsError::Invalid) {
                    return Err(format!("case {id}: unexpected mount refusal error {e:?}"));
                }
            }
        }

        let img_path = self.out_dir.join(format!("{id}.img"));
        img.write_to_file(&img_path)?;
        let mount_s = if spec.expect_mount { "ok" } else { "refuse" };
        let gen_s = spec
            .expect_gen
            .map_or_else(|| "none".to_string(), |g| g.to_string());
        let fb_s = spec
            .expect_fallback
            .map_or_else(|| "none".to_string(), |g| g.to_string());
        self.rows.push(format!(
            "{id}\t{}\t{}\t{mount_s}\t{gen_s}\t{fb_s}\t{}\t{}",
            img_path.display(),
            spec.category,
            spec.expect_fsck.as_str(),
            spec.desc,
        ));
        Ok(())
    }

    fn write_manifest(&self) -> Result<PathBuf, String> {
        let path = self.out_dir.join("manifest.tsv");
        let mut f = File::create(&path).map_err(|e| format!("create {}: {e}", path.display()))?;
        for row in &self.rows {
            writeln!(f, "{row}").map_err(|e| format!("write {}: {e}", path.display()))?;
        }
        Ok(path)
    }
}

fn seeded_uuid(rng: &mut Rng) -> [u8; 16] {
    let mut u = [0u8; 16];
    rng.fill(&mut u);
    u
}

fn write_gen_marker(v: &mut Volume<CrashDisk>, step: &str, target_gen: u64) -> Result<(), String> {
    let root = v.root().map_err(|e| format!("root: {e:?}"))?;
    let payload = format!("gen={target_gen} step={step}\n");
    let f = match v.lookup(root, b"_gen") {
        Ok(r) => {
            v.truncate(r, 0).map_err(|e| format!("trunc _gen: {e:?}"))?;
            r
        }
        Err(NxfsError::NotFound) => v
            .create(root, b"_gen", 0o644)
            .map_err(|e| format!("create _gen: {e:?}"))?,
        Err(e) => return Err(format!("lookup _gen: {e:?}")),
    };
    v.write_at(f, 0, payload.as_bytes())
        .map_err(|e| format!("write _gen: {e:?}"))?;
    Ok(())
}

fn commit_batch_checked(v: &mut Volume<CrashDisk>, step: &str, ts: u64) -> Result<u64, String> {
    let want = v.store.generation() + 1;
    v.set_now((ts, 0)).map_err(|e| format!("set_now: {e:?}"))?;
    write_gen_marker(v, step, want)?;
    v.commit_batch()
        .map_err(|e| format!("commit {step}: {e:?}"))?;
    let got = v.store.generation();
    if got != want {
        return Err(format!("step {step}: expected gen {want}, got {got}"));
    }
    Ok(got)
}

fn corrupt_slot_crc(img: &mut Image, generation: u64) {
    for sb in slot_blocks(img.total, generation % RING_SLOTS) {
        let mut blk = img.get(sb);
        blk[BLOCK_SIZE - 1] ^= 0xa5;
        img.put(sb, &blk);
    }
}

fn corrupt_node_crc(img: &mut Image, block: u64) {
    let mut blk = img.get(block);
    blk[4] ^= 0x5a;
    img.put(block, &blk);
}

fn make_unclean_mount_opts(reclaim_on_request: bool, items_per_txn: usize) -> MountOptions {
    let mut opts = MountOptions::default();
    opts.reclaim_on_request = reclaim_on_request;
    opts.reclaim_items_per_txn = items_per_txn;
    opts
}

struct CommitTrace {
    base: Image,
    after: Image,
    log: Vec<Ev>,
    prev_gen: u64,
    next_gen: u64,
    prev_root_block: u64,
    next_root_block: u64,
    next_extent_root_block: u64,
    data_indices: Vec<usize>,
    node_indices: Vec<usize>,
    flush1_idx: usize,
    primary_slot_idx: usize,
    backup_slot_idx: usize,
    flush2_idx: usize,
}

/// Build a realistic multi-commit volume (fills all 16 ring slots with distinct
/// generations) and record a rich batched commit (`prev_gen -> next_gen`) so
/// every commit phase can be sliced deterministically.
fn build_primary_commit_trace(rng: &mut Rng) -> Result<(CommitTrace, Vec<u64>), String> {
    let log = Rc::new(RefCell::new(Vec::new()));
    let dev = CrashDisk::new(Image::new(TOTAL_BLOCKS), Rc::clone(&log));
    let uuid = seeded_uuid(rng);
    let hkey = seeded_uuid(rng);
    let mut v = Volume::format_features(
        dev,
        uuid,
        hkey,
        (BASE_TIME, 0),
        DEFAULT_GROUP_BLOCKS,
        WITH_LZ4 | WITH_INLINE,
    )
    .map_err(|e| format!("format: {e:?}"))?;
    v.set_durability(Durability::Batched {
        max_dirty_nodes: usize::MAX,
    })
    .map_err(|e| format!("set_durability: {e:?}"))?;

    let mut root_blocks_by_gen: Vec<(u64, u64)> = vec![(1, v.store.committed.root_tree.block)];

    // Commit 2: initial directory layout, inline, regular, LZ4, sparse, links, FIFO.
    {
        let root = v.root().unwrap();
        let d1 = v.mkdir(root, b"d1", 0o755).unwrap();
        let d2 = v.mkdir(root, b"d2", 0o755).unwrap();
        let links = v.mkdir(root, b"links", 0o755).unwrap();
        v.mkdir(root, b"sticky", 0o1777).unwrap();

        let inline_f = v.create(d1, b"inline.txt", 0o644).unwrap();
        v.write_at(inline_f, 0, b"initial inline payload v1\n")
            .unwrap();

        let reg_f = v.create(d1, b"multi.bin", 0o644).unwrap();
        let mut buf = vec![0u8; 4096 * 8 + 777];
        rng.fill(&mut buf);
        v.write_at(reg_f, 0, &buf).unwrap();

        let lz4_f = v.create(d1, b"comp.txt", 0o644).unwrap();
        v.set_compression(lz4_f, true).unwrap();
        let comp_data = b"nxfs-v1-lz4-compressible-line-0123456789\n".repeat(1200);
        v.write_at(lz4_f, 0, &comp_data).unwrap();

        let sparse_f = v.create(d2, b"sparse.bin", 0o644).unwrap();
        v.write_at(sparse_f, 0, b"HEAD").unwrap();
        v.write_at(sparse_f, 256 * 1024 - 4, b"TAIL").unwrap();

        let prealloc_f = v.create(d2, b"prealloc.bin", 0o644).unwrap();
        v.fallocate(prealloc_f, FALLOC_KEEP_SIZE, 0, 16 * 4096)
            .unwrap();
        v.write_at(prealloc_f, 4096, b"converted-in-place").unwrap();

        let suid_f = v.create(d2, b"suid.dat", 0o4755).unwrap();
        v.write_at(suid_f, 0, b"world-readable-suid").unwrap();

        v.symlink(links, b"short", b"../d1/inline.txt").unwrap();
        v.symlink(links, b"dangling", b"no-such-target").unwrap();
        let long_target = format!("/{}end", "seg/".repeat(520));
        v.symlink(links, b"long", long_target.as_bytes()).unwrap();
        v.link(reg_f, links, b"hard_multi").unwrap();
        v.mknod(links, b"pipe", S_IFIFO | 0o644, 0).unwrap();

        let old_f = v.create(d2, b"to_unlink", 0o644).unwrap();
        v.write_at(old_f, 0, b"will be replaced in later commit")
            .unwrap();

        let ren_f = v.create(d2, b"to_rename", 0o644).unwrap();
        v.write_at(ren_f, 0, b"will be renamed").unwrap();

        let g = commit_batch_checked(&mut v, "init-populate", BASE_TIME + 10)?;
        root_blocks_by_gen.push((g, v.store.committed.root_tree.block));
    }

    // Commits 3..=18: advance past one full 16-slot ring wraparound so every ring
    // slot holds a distinct, populated generation with unique data & _gen.
    for round in 1..=RING_SLOTS {
        let root = v.root().unwrap();
        let d1 = v.lookup(root, b"d1").unwrap();
        let fname = format!("ring_step_{round}.dat");
        let f = v.create(d1, fname.as_bytes(), 0o644).unwrap();
        let mut payload = vec![0u8; 4096 * (round as usize + 2) + 333];
        rng.fill(&mut payload);
        v.write_at(f, 0, &payload).unwrap();

        let inline_f = v.lookup(d1, b"inline.txt").unwrap();
        let msg = format!("inline payload after round {round}\n");
        v.truncate(inline_f, 0).unwrap();
        v.write_at(inline_f, 0, msg.as_bytes()).unwrap();

        let step = format!("ring-round-{round}");
        let g = commit_batch_checked(&mut v, &step, BASE_TIME + 20 + round)?;
        root_blocks_by_gen.push((g, v.store.committed.root_tree.block));
    }

    let prev_gen = v.store.generation();
    let prev_root_block = v.store.committed.root_tree.block;
    let prev_extent_root_block = v.store.root_of(EXTENT_TREE).unwrap().block;
    let base = v.store.dev.img.clone();
    log.borrow_mut().clear();

    // Recorded commit (prev_gen -> next_gen): touches data (plain + LZ4 +
    // sparse + inline), metadata nodes, links, renames, unlinks, and _gen.
    {
        let root = v.root().unwrap();
        let d1 = v.lookup(root, b"d1").unwrap();
        let d2 = v.lookup(root, b"d2").unwrap();
        let links = v.lookup(root, b"links").unwrap();

        let multi = v.lookup(d1, b"multi.bin").unwrap();
        let mut new_data = vec![0u8; 4096 * 12 + 511];
        rng.fill(&mut new_data);
        v.write_at(multi, 4096, &new_data).unwrap();

        let comp = v.lookup(d1, b"comp.txt").unwrap();
        let comp2 = b"updated-lz4-payload-after-commit-9876543210\n".repeat(1500);
        v.truncate(comp, 0).unwrap();
        v.write_at(comp, 0, &comp2).unwrap();

        let inline_f = v.lookup(d1, b"inline.txt").unwrap();
        v.truncate(inline_f, 0).unwrap();
        v.write_at(inline_f, 0, b"inline payload in next_gen\n")
            .unwrap();

        let added = v.create(d2, b"added_in_next.bin", 0o644).unwrap();
        let mut added_bytes = vec![0u8; 4096 * 6 + 123];
        rng.fill(&mut added_bytes);
        v.write_at(added, 0, &added_bytes).unwrap();

        v.unlink(d2, b"to_unlink").unwrap();
        v.rename(d2, b"to_rename", d1, b"renamed_ok", 0).unwrap();
        v.symlink(links, b"new_link", b"../d2/added_in_next.bin")
            .unwrap();

        commit_batch_checked(&mut v, "target-commit", BASE_TIME + 100)?;
    }

    let next_gen = v.store.generation();
    let next_root_block = v.store.committed.root_tree.block;
    let next_extent_root_block = v.store.root_of(EXTENT_TREE).unwrap().block;
    assert_eq!(next_gen, prev_gen + 1);
    assert_ne!(prev_root_block, next_root_block);
    assert_ne!(prev_extent_root_block, next_extent_root_block);

    let after = v.store.dev.img.clone();
    let events = log.borrow().clone();

    let flush_positions: Vec<usize> = events
        .iter()
        .enumerate()
        .filter_map(|(i, e)| matches!(e, Ev::F).then_some(i))
        .collect();
    if flush_positions.len() < 2 {
        return Err(format!(
            "expected at least 2 flushes in target commit, got {}",
            flush_positions.len()
        ));
    }
    let flush1_idx = flush_positions[0];
    let flush2_idx = flush_positions[1];

    let mut data_indices = Vec::new();
    let mut node_indices = Vec::new();
    for (i, ev) in events.iter().enumerate().take(flush1_idx) {
        if let Ev::W(_, data) = ev {
            if data[..4] == NODE_MAGIC {
                node_indices.push(i);
            } else {
                data_indices.push(i);
            }
        }
    }
    if data_indices.len() < 4 || node_indices.len() < 3 {
        return Err(format!(
            "expected >=4 data writes and >=3 node writes before flush1, got data={} nodes={}",
            data_indices.len(),
            node_indices.len()
        ));
    }

    let [pri_slot_blk, bak_slot_blk] = slot_blocks(TOTAL_BLOCKS, next_gen % RING_SLOTS);
    let primary_slot_idx = events[flush1_idx + 1..flush2_idx]
        .iter()
        .position(|e| matches!(e, Ev::W(b, d) if *b == pri_slot_blk && d[..8] == SLOT_MAGIC))
        .map(|off| flush1_idx + 1 + off)
        .ok_or("primary commit slot write not found between flush1 and flush2")?;
    let backup_slot_idx = events[flush1_idx + 1..flush2_idx]
        .iter()
        .position(|e| matches!(e, Ev::W(b, d) if *b == bak_slot_blk && d[..8] == SLOT_MAGIC))
        .map(|off| flush1_idx + 1 + off)
        .ok_or("backup commit slot write not found between flush1 and flush2")?;
    assert!(primary_slot_idx < backup_slot_idx);
    assert!(backup_slot_idx < flush2_idx);

    root_blocks_by_gen.push((next_gen, next_root_block));
    let recent_root_blocks: Vec<u64> = root_blocks_by_gen.into_iter().map(|(_, b)| b).collect();

    Ok((
        CommitTrace {
            base,
            after,
            log: events,
            prev_gen,
            next_gen,
            prev_root_block,
            next_root_block,
            next_extent_root_block,
            data_indices,
            node_indices,
            flush1_idx,
            primary_slot_idx,
            backup_slot_idx,
            flush2_idx,
        },
        recent_root_blocks,
    ))
}

fn emit_phase_cases(em: &mut Emitter, tr: &CommitTrace, seed: u64) -> Result<(), String> {
    let g_prev = Some(tr.prev_gen);
    let g_next = Some(tr.next_gen);

    // 1. Data writes partial (half of data blocks, 0 nodes).
    let mid_data_k = tr.data_indices[tr.data_indices.len() / 2] + 1;
    let img = crash_image(&tr.base, &tr.log, mid_data_k, Variant::Prefix);
    em.emit(
        &CaseSpec {
            id: "01-phase-data-partial",
            category: "commit-phase",
            expect_mount: true,
            expect_gen: g_prev,
            expect_fallback: None,
            expect_fsck: ExpectFsck::Clean,
            desc: "half of new data blocks written, no nodes, no slot",
        },
        &img,
    )?;

    // 2. Last data write torn at 512 bytes.
    let img = crash_image(&tr.base, &tr.log, mid_data_k, Variant::TornLast(512));
    em.emit(
        &CaseSpec {
            id: "02-phase-data-torn-512",
            category: "commit-phase",
            expect_mount: true,
            expect_gen: g_prev,
            expect_fallback: None,
            expect_fsck: ExpectFsck::Clean,
            desc: "data block torn at 512B before any node or slot write",
        },
        &img,
    )?;

    // 3. All data blocks written, 0 dirty nodes written.
    let all_data_k = *tr.data_indices.last().unwrap() + 1;
    let img = crash_image(&tr.base, &tr.log, all_data_k, Variant::Prefix);
    em.emit(
        &CaseSpec {
            id: "03-phase-data-all-no-nodes",
            category: "commit-phase",
            expect_mount: true,
            expect_gen: g_prev,
            expect_fallback: None,
            expect_fsck: ExpectFsck::Clean,
            desc: "all new data blocks written, 0 dirty nodes written",
        },
        &img,
    )?;

    // 4. All data + half of dirty nodes written (unflushed).
    let mid_node_k = tr.node_indices[tr.node_indices.len() / 2] + 1;
    let img = crash_image(&tr.base, &tr.log, mid_node_k, Variant::Prefix);
    em.emit(
        &CaseSpec {
            id: "04-phase-nodes-partial",
            category: "commit-phase",
            expect_mount: true,
            expect_gen: g_prev,
            expect_fallback: None,
            expect_fsck: ExpectFsck::Clean,
            desc: "all data and half of dirty B-tree nodes written, no flush",
        },
        &img,
    )?;

    // 5. Seeded random subset of unflushed data + node writes.
    let img = crash_image(&tr.base, &tr.log, tr.flush1_idx, Variant::Subset(seed));
    em.emit(
        &CaseSpec {
            id: "05-phase-nodes-subset",
            category: "commit-phase",
            expect_mount: true,
            expect_gen: g_prev,
            expect_fallback: None,
            expect_fsck: ExpectFsck::Clean,
            desc: "seeded reordered subset of unflushed data+node writes",
        },
        &img,
    )?;

    // 6. All data + nodes written, last dirty node torn at 2048 bytes.
    let img = crash_image(&tr.base, &tr.log, tr.flush1_idx, Variant::TornLast(2048));
    em.emit(
        &CaseSpec {
            id: "06-phase-nodes-torn-2048",
            category: "commit-phase",
            expect_mount: true,
            expect_gen: g_prev,
            expect_fallback: None,
            expect_fsck: ExpectFsck::Clean,
            desc: "last dirty node block torn at 2048B before flush1",
        },
        &img,
    )?;

    // 7. All data + all dirty nodes written, before flush 1.
    let img = crash_image(&tr.base, &tr.log, tr.flush1_idx, Variant::Prefix);
    em.emit(
        &CaseSpec {
            id: "07-phase-nodes-all-unflushed",
            category: "commit-phase",
            expect_mount: true,
            expect_gen: g_prev,
            expect_fallback: None,
            expect_fsck: ExpectFsck::Clean,
            desc: "all data and dirty nodes written, before flush1, no slot",
        },
        &img,
    )?;

    // 8. Flush 1 completed, 0 commit slots written.
    let img = crash_image(&tr.base, &tr.log, tr.flush1_idx + 1, Variant::Prefix);
    em.emit(
        &CaseSpec {
            id: "08-phase-nodes-flushed-no-slot",
            category: "commit-phase",
            expect_mount: true,
            expect_gen: g_prev,
            expect_fallback: None,
            expect_fsck: ExpectFsck::Clean,
            desc: "flush1 complete (data+nodes durable), no slot write yet",
        },
        &img,
    )?;

    // 9. Primary commit slot torn at 512 bytes, backup slot untouched.
    let img = crash_image(
        &tr.base,
        &tr.log,
        tr.primary_slot_idx + 1,
        Variant::TornLast(512),
    );
    em.emit(
        &CaseSpec {
            id: "09-phase-slot-primary-torn-512",
            category: "commit-phase",
            expect_mount: true,
            expect_gen: g_prev,
            expect_fallback: None,
            expect_fsck: ExpectFsck::Clean,
            desc: "primary commit slot torn at 512B, backup untouched",
        },
        &img,
    )?;

    // 10. Primary commit slot torn at 2048 bytes, backup slot untouched.
    let img = crash_image(
        &tr.base,
        &tr.log,
        tr.primary_slot_idx + 1,
        Variant::TornLast(2048),
    );
    em.emit(
        &CaseSpec {
            id: "10-phase-slot-primary-torn-2048",
            category: "commit-phase",
            expect_mount: true,
            expect_gen: g_prev,
            expect_fallback: None,
            expect_fsck: ExpectFsck::Clean,
            desc: "primary commit slot torn at 2048B, backup untouched",
        },
        &img,
    )?;

    // 11. Primary commit slot intact, backup slot not yet written.
    let img = crash_image(&tr.base, &tr.log, tr.primary_slot_idx + 1, Variant::Prefix);
    em.emit(
        &CaseSpec {
            id: "11-phase-slot-primary-only",
            category: "commit-phase",
            expect_mount: true,
            expect_gen: g_next,
            expect_fallback: None,
            expect_fsck: ExpectFsck::Clean,
            desc: "primary commit slot intact, backup slot not written yet",
        },
        &img,
    )?;

    // 12. Primary commit slot intact, backup slot torn at 2048 bytes.
    let img = crash_image(
        &tr.base,
        &tr.log,
        tr.backup_slot_idx + 1,
        Variant::TornLast(2048),
    );
    em.emit(
        &CaseSpec {
            id: "12-phase-slot-primary-ok-backup-torn",
            category: "commit-phase",
            expect_mount: true,
            expect_gen: g_next,
            expect_fallback: None,
            expect_fsck: ExpectFsck::Clean,
            desc: "primary commit slot intact, backup commit slot torn at 2048B",
        },
        &img,
    )?;

    // 13. Reordered before flush 2: backup slot intact, primary slot torn at 512 bytes.
    let mut img = crash_image(&tr.base, &tr.log, tr.flush1_idx + 1, Variant::Prefix);
    let (Ev::W(pri_blk, pri_data), Ev::W(bak_blk, bak_data)) =
        (&tr.log[tr.primary_slot_idx], &tr.log[tr.backup_slot_idx])
    else {
        return Err("slot event mismatch".into());
    };
    img.tear_block(*pri_blk, pri_data, 512);
    img.put(*bak_blk, bak_data);
    em.emit(
        &CaseSpec {
            id: "13-phase-slot-reordered-backup-only",
            category: "commit-phase",
            expect_mount: true,
            expect_gen: g_next,
            expect_fallback: None,
            expect_fsck: ExpectFsck::Clean,
            desc: "reordered: primary slot torn at 512B, backup slot intact",
        },
        &img,
    )?;

    // 14. Both primary and backup slots written, before flush 2.
    let img = crash_image(&tr.base, &tr.log, tr.flush2_idx, Variant::Prefix);
    em.emit(
        &CaseSpec {
            id: "14-phase-slot-both-written-unflushed",
            category: "commit-phase",
            expect_mount: true,
            expect_gen: g_next,
            expect_fallback: None,
            expect_fsck: ExpectFsck::Clean,
            desc: "both primary and backup commit slots written, pre-flush2",
        },
        &img,
    )?;

    // 15. Both primary and backup slots torn at 2048 bytes (power loss during slot flush).
    let mut img = crash_image(&tr.base, &tr.log, tr.flush1_idx + 1, Variant::Prefix);
    img.tear_block(*pri_blk, pri_data, 2048);
    img.tear_block(*bak_blk, bak_data, 2048);
    em.emit(
        &CaseSpec {
            id: "15-phase-slot-both-torn",
            category: "commit-phase",
            expect_mount: true,
            expect_gen: g_prev,
            expect_fallback: None,
            expect_fsck: ExpectFsck::Clean,
            desc: "both primary and backup commit slots torn at 2048B",
        },
        &img,
    )?;

    // 16. Complete commit (flush 2 done, unclean — no SLOT_CLEAN flag).
    let img = crash_image(&tr.base, &tr.log, tr.flush2_idx + 1, Variant::Prefix);
    em.emit(
        &CaseSpec {
            id: "16-phase-commit-complete-unclean",
            category: "commit-phase",
            expect_mount: true,
            expect_gen: g_next,
            expect_fallback: None,
            expect_fsck: ExpectFsck::Clean,
            desc: "flush2 complete without clean unmount (SLOT_CLEAN unset)",
        },
        &img,
    )?;

    Ok(())
}

fn emit_label_and_format_cases(
    em: &mut Emitter,
    tr: &CommitTrace,
    rng: &mut Rng,
) -> Result<(), String> {
    let [pri_lbl, pri_lbl2, bak_lbl] = label_blocks(tr.after.total);
    let g_next = Some(tr.next_gen);

    // 17. Primary label (block 16) torn at 512 bytes, copies at 48 and tail intact.
    let mut img = tr.after.clone();
    let mut junk = [0xeeu8; BLOCK_SIZE];
    rng.fill(&mut junk);
    img.tear_block(pri_lbl, &junk, 512);
    em.emit(
        &CaseSpec {
            id: "17-label-primary-torn-512",
            category: "label",
            expect_mount: true,
            expect_gen: g_next,
            expect_fallback: None,
            expect_fsck: ExpectFsck::LabelWarn,
            desc: "primary label torn at 512B, secondary and backup labels intact",
        },
        &img,
    )?;

    // 18. Primary label zeroed, secondary (48) and backup intact.
    let mut img = tr.after.clone();
    img.put(pri_lbl, &[0u8; BLOCK_SIZE]);
    em.emit(
        &CaseSpec {
            id: "18-label-primary-zeroed",
            category: "label",
            expect_mount: true,
            expect_gen: g_next,
            expect_fallback: None,
            expect_fsck: ExpectFsck::LabelWarn,
            desc: "primary label zeroed, secondary and backup labels intact",
        },
        &img,
    )?;

    // 19. Front labels intact, backup label torn at 2048 bytes.
    let mut img = tr.after.clone();
    img.tear_block(bak_lbl, &junk, 2048);
    em.emit(
        &CaseSpec {
            id: "19-label-backup-torn-2048",
            category: "label",
            expect_mount: true,
            expect_gen: g_next,
            expect_fallback: None,
            expect_fsck: ExpectFsck::LabelWarn,
            desc: "front labels intact, backup label torn at 2048B",
        },
        &img,
    )?;

    // 20. All three labels torn.
    let mut img = tr.after.clone();
    img.tear_block(pri_lbl, &junk, 512);
    img.tear_block(pri_lbl2, &junk, 512);
    img.tear_block(bak_lbl, &junk, 2048);
    em.emit(
        &CaseSpec {
            id: "20-label-all-torn",
            category: "label",
            expect_mount: false,
            expect_gen: None,
            expect_fallback: None,
            expect_fsck: ExpectFsck::Refuse,
            desc: "all three labels torn",
        },
        &img,
    )?;

    // 23. Stale tail with foreign slot: both front labels (16, 48) zeroed,
    //     ring A holds an intact slot of another UUID (`is_foreign_slot`).
    let mut img = tr.after.clone();
    let lbl =
        Label::decode(&img.get(pri_lbl), pri_lbl).map_err(|e| format!("decode label: {e:?}"))?;
    img.put(pri_lbl, &[0u8; BLOCK_SIZE]);
    img.put(pri_lbl2, &[0u8; BLOCK_SIZE]);
    let mut foreign = img.get(RING_A);
    let mut other_uuid = seeded_uuid(rng);
    if other_uuid == lbl.volume_uuid {
        other_uuid[0] ^= 0xff;
    }
    foreign[16..32].copy_from_slice(&other_uuid);
    let crc = crc32c(&foreign[..BLOCK_SIZE - 4]);
    put_u32(&mut foreign, BLOCK_SIZE - 4, crc);
    img.put(RING_A, &foreign);
    em.emit(
        &CaseSpec {
            id: "23-label-stale-tail-foreign-slot",
            category: "label",
            expect_mount: false,
            expect_gen: None,
            expect_fallback: None,
            expect_fsck: ExpectFsck::Refuse,
            desc: "front labels zeroed and ring A holds foreign UUID slot",
        },
        &img,
    )?;

    // 24 & 25. Format interrupted before labels vs after primary label only.
    let fmt_log = Rc::new(RefCell::new(Vec::new()));
    let fmt_dev = CrashDisk::new(Image::new(TOTAL_BLOCKS), Rc::clone(&fmt_log));
    let fmt_uuid = seeded_uuid(rng);
    let fmt_hkey = seeded_uuid(rng);
    let _v = Volume::format_features(
        fmt_dev,
        fmt_uuid,
        fmt_hkey,
        (BASE_TIME + 500, 0),
        DEFAULT_GROUP_BLOCKS,
        WITH_LZ4 | WITH_INLINE,
    )
    .map_err(|e| format!("format trace: {e:?}"))?;
    let events = fmt_log.borrow().clone();
    let fmt_base = Image::new(TOTAL_BLOCKS);
    let pri_lbl_write = events
        .iter()
        .rposition(|e| matches!(e, Ev::W(b, d) if *b == pri_lbl && d[..8] == LABEL_MAGIC))
        .ok_or("primary label write not found in format log")?;

    let img_no_lbl = crash_image(&fmt_base, &events, pri_lbl_write, Variant::Prefix);
    em.emit(
        &CaseSpec {
            id: "24-format-interrupted-no-labels",
            category: "format",
            expect_mount: false,
            expect_gen: None,
            expect_fallback: None,
            expect_fsck: ExpectFsck::Refuse,
            desc: "mkfs interrupted just before writing labels",
        },
        &img_no_lbl,
    )?;

    let img_pri_only = crash_image(&fmt_base, &events, pri_lbl_write + 1, Variant::Prefix);
    em.emit(
        &CaseSpec {
            id: "25-format-interrupted-primary-label-only",
            category: "format",
            expect_mount: true,
            expect_gen: Some(1),
            expect_fallback: None,
            expect_fsck: ExpectFsck::LabelWarn,
            desc: "mkfs interrupted after primary label write, before 48 and backup label",
        },
        &img_pri_only,
    )?;

    Ok(())
}

fn emit_slot_corruption_cases(
    em: &mut Emitter,
    tr: &CommitTrace,
    recent_root_blocks: &[u64],
) -> Result<(), String> {
    let g = tr.next_gen;
    let g1 = g - 1;
    let g2 = g - 2;

    // 26. Newest slot CRC corrupt (both copies) -> falls back cleanly to G-1.
    let mut img = tr.after.clone();
    corrupt_slot_crc(&mut img, g);
    em.emit(
        &CaseSpec {
            id: "26-slot-newest-crc-corrupt",
            category: "slot-fallback",
            expect_mount: true,
            expect_gen: Some(g1),
            expect_fallback: None,
            expect_fsck: ExpectFsck::Clean,
            desc: "newest commit slot CRC corrupt in both copies -> G-1",
        },
        &img,
    )?;

    // 27. Newest slot valid CRC, root_tree root block CRC corrupt -> fallback to G-1.
    let mut img = tr.after.clone();
    corrupt_node_crc(&mut img, tr.next_root_block);
    em.emit(
        &CaseSpec {
            id: "27-slot-newest-root-corrupt-fallback",
            category: "slot-fallback",
            expect_mount: true,
            expect_gen: Some(g1),
            expect_fallback: Some(g),
            expect_fsck: ExpectFsck::Fallback,
            desc: "newest slot valid CRC but root_tree root corrupt -> RO fallback G-1",
        },
        &img,
    )?;

    // 28. Newest slot valid CRC & valid root_tree, extent_tree root corrupt -> fallback G-1.
    //     (The root of a subvolume leads to no older commit: FORMAT 3.3, step 5. What the
    //     kernel does with one is in run-btree-corrupt.sh.)
    let mut img = tr.after.clone();
    corrupt_node_crc(&mut img, tr.next_extent_root_block);
    em.emit(
        &CaseSpec {
            id: "28-slot-newest-extent-root-corrupt-fallback",
            category: "slot-fallback",
            expect_mount: true,
            expect_gen: Some(g1),
            expect_fallback: Some(g),
            expect_fsck: ExpectFsck::Fallback,
            desc: "newest slot valid CRC but extent_tree root corrupt -> RO fallback G-1",
        },
        &img,
    )?;

    // 29. Both newest slots (G and G-1) CRC corrupt -> falls back to G-2.
    let mut img = tr.after.clone();
    corrupt_slot_crc(&mut img, g);
    corrupt_slot_crc(&mut img, g1);
    em.emit(
        &CaseSpec {
            id: "29-slot-two-newest-crc-corrupt",
            category: "slot-fallback",
            expect_mount: true,
            expect_gen: Some(g2),
            expect_fallback: None,
            expect_fsck: ExpectFsck::Bitmaps,
            desc: "both newest slots (G and G-1) CRC corrupt -> G-2",
        },
        &img,
    )?;

    // 30. Both G and G-1 slots valid CRC, both have corrupt root_tree roots -> fallback G-2.
    let g1_root_block = recent_root_blocks[recent_root_blocks.len() - 2];
    assert_eq!(g1_root_block, tr.prev_root_block);
    let mut img = tr.after.clone();
    corrupt_node_crc(&mut img, tr.next_root_block);
    corrupt_node_crc(&mut img, g1_root_block);
    em.emit(
        &CaseSpec {
            id: "30-slot-two-newest-roots-corrupt-fallback",
            category: "slot-fallback",
            expect_mount: true,
            expect_gen: Some(g2),
            expect_fallback: Some(g),
            expect_fsck: ExpectFsck::Bitmaps,
            desc: "both newest slots (G and G-1) have corrupt root_tree roots -> G-2",
        },
        &img,
    )?;

    // 31. Three newest slots (G .. G-2) CRC corrupt -> G-3, the oldest commit that is
    //     always complete (FORMAT 8).
    let mut img = tr.after.clone();
    for k in 0..3 {
        corrupt_slot_crc(&mut img, g - k);
    }
    em.emit(
        &CaseSpec {
            id: "31-slot-three-newest-crc-corrupt",
            category: "slot-fallback",
            expect_mount: true,
            expect_gen: Some(g - 3),
            expect_fallback: None,
            expect_fsck: ExpectFsck::Bitmaps,
            desc: "three newest slots CRC corrupt -> G-3, the oldest complete commit",
        },
        &img,
    )?;

    // 32. All 16 ring slots CRC corrupt -> refused.
    let mut img = tr.after.clone();
    for k in 0..RING_SLOTS {
        corrupt_slot_crc(&mut img, g - k);
    }
    em.emit(
        &CaseSpec {
            id: "32-slot-all-sixteen-corrupt",
            category: "slot-fallback",
            expect_mount: false,
            expect_gen: None,
            expect_fallback: None,
            expect_fsck: ExpectFsck::Refuse,
            desc: "all sixteen ring slots corrupt in both copies -> refused",
        },
        &img,
    )?;

    // 33. Divergent newest slot copies: valid CRCs & same gen, differing commit_seconds.
    let mut img = tr.after.clone();
    let [pri_lbl, _, _] = label_blocks(img.total);
    let [_pri_sb, bak_sb] = slot_blocks(img.total, g % RING_SLOTS);
    let mut bak = img.get(bak_sb);
    let old_ts = get_u64(&bak, 264);
    put_u64(&mut bak, 264, old_ts + 1);
    let crc = crc32c(&bak[..BLOCK_SIZE - 4]);
    put_u32(&mut bak, BLOCK_SIZE - 4, crc);
    let lbl =
        Label::decode(&img.get(pri_lbl), pri_lbl).map_err(|e| format!("label decode: {e:?}"))?;
    let decoded =
        CommitSlot::decode(&bak, &lbl.volume_uuid).map_err(|e| format!("slot decode: {e:?}"))?;
    assert_eq!(decoded.generation, g);
    img.put(bak_sb, &bak);
    em.emit(
        &CaseSpec {
            id: "33-slot-divergent-copies",
            category: "slot-fallback",
            expect_mount: true,
            expect_gen: Some(g),
            expect_fallback: None,
            expect_fsck: ExpectFsck::SlotCopies,
            desc: "primary and backup copies of newest slot G disagree -> forced RO mount",
        },
        &img,
    )?;

    Ok(())
}

fn emit_pending_reclaim_and_remount_cases(
    em: &mut Emitter,
    tr: &CommitTrace,
    rng: &mut Rng,
) -> Result<(), String> {
    // 34. Unclean pending orphan (unlinked fragmented file with reclaim deferred).
    let orphan_img = {
        let log = Rc::new(RefCell::new(Vec::new()));
        let dev = CrashDisk::new(tr.after.clone(), Rc::clone(&log));
        let opts = make_unclean_mount_opts(true, 8);
        let mut v = Volume::mount_with(dev, false, (BASE_TIME + 200, 0), &opts)
            .map_err(|e| format!("mount orphan setup: {e:?}"))?;
        let root = v.root().unwrap();
        let victim = v.create(root, b"orphan_victim", 0o644).unwrap();
        for i in 0..20u64 {
            let mut blk = [0u8; BLOCK_SIZE];
            rng.fill(&mut blk);
            v.write_at(victim, i * 8192, &blk).unwrap();
        }
        v.set_durability(Durability::Batched {
            max_dirty_nodes: usize::MAX,
        })
        .unwrap();
        v.unlink(root, b"orphan_victim").unwrap();
        let g = commit_batch_checked(&mut v, "pending-orphan", BASE_TIME + 202)?;
        assert!(v.reclaim_pending().unwrap());
        let img = v.into_dev().img;
        em.emit(
            &CaseSpec {
                id: "34-unclean-pending-orphan",
                category: "unclean-reclaim",
                expect_mount: true,
                expect_gen: Some(g),
                expect_fallback: None,
                expect_fsck: ExpectFsck::Clean,
                desc: "unclean state with durable T_PENDING orphan awaiting reclamation",
            },
            &img,
        )?;
        (img, g)
    };

    // 35. Unclean pending truncate tail (shrunk fragmented file with T_PENDING marker).
    {
        let log = Rc::new(RefCell::new(Vec::new()));
        let dev = CrashDisk::new(tr.after.clone(), Rc::clone(&log));
        let opts = make_unclean_mount_opts(true, 8);
        let mut v = Volume::mount_with(dev, false, (BASE_TIME + 210, 0), &opts)
            .map_err(|e| format!("mount trunc setup: {e:?}"))?;
        let root = v.root().unwrap();
        let victim = v.create(root, b"trunc_victim", 0o644).unwrap();
        for i in 0..24u64 {
            let mut blk = [0u8; BLOCK_SIZE];
            rng.fill(&mut blk);
            v.write_at(victim, i * 8192, &blk).unwrap();
        }
        v.set_durability(Durability::Batched {
            max_dirty_nodes: usize::MAX,
        })
        .unwrap();
        v.truncate(victim, 3973).unwrap();
        let g = commit_batch_checked(&mut v, "pending-trunc-tail", BASE_TIME + 212)?;
        assert!(v.reclaim_pending().unwrap());
        let img = v.into_dev().img;
        em.emit(
            &CaseSpec {
                id: "35-unclean-pending-trunc-tail",
                category: "unclean-reclaim",
                expect_mount: true,
                expect_gen: Some(g),
                expect_fallback: None,
                expect_fsck: ExpectFsck::Clean,
                desc: "unclean state with durable T_PENDING tail marker awaiting reclamation",
            },
            &img,
        )?;
    }

    // 36. Unclean pending subvolume drop (snapshot deleted, SUBVOL_DELETED awaiting reclaim).
    {
        let log = Rc::new(RefCell::new(Vec::new()));
        let dev = CrashDisk::new(tr.after.clone(), Rc::clone(&log));
        let opts = make_unclean_mount_opts(true, 8);
        let mut v = Volume::mount_with(dev, false, (BASE_TIME + 220, 0), &opts)
            .map_err(|e| format!("mount drop setup: {e:?}"))?;
        let snap_id = v.snapshot(b"drop_snap", true).unwrap();
        v.set_durability(Durability::Batched {
            max_dirty_nodes: usize::MAX,
        })
        .unwrap();
        commit_batch_checked(&mut v, "before-subvol-drop", BASE_TIME + 221)?;
        v.set_now((BASE_TIME + 222, 0)).unwrap();
        v.delete_subvol(snap_id).unwrap();
        assert!(v.reclaim_pending().unwrap());
        let g = v.store.generation();
        let img = v.into_dev().img;
        em.emit(
            &CaseSpec {
                id: "36-unclean-pending-subvol-drop",
                category: "unclean-reclaim",
                expect_mount: true,
                expect_gen: Some(g),
                expect_fallback: None,
                expect_fsck: ExpectFsck::Clean,
                desc: "unclean state with deleting snapshot awaiting reclamation",
            },
            &img,
        )?;
    }

    // 37. Crash during recovery itself: mount Case 34 RW with budget=4 so mount_reclaim
    //     issues multiple reclaim commits, then crash mid-nodes of the 2nd reclaim commit.
    {
        let (orphan_base, g_before) = orphan_img;
        let rec_log = Rc::new(RefCell::new(Vec::new()));
        let dev = CrashDisk::new(orphan_base.clone(), Rc::clone(&rec_log));
        let opts = make_unclean_mount_opts(false, 4);
        let mut v = Volume::mount_with(dev, false, (BASE_TIME + 230, 0), &opts)
            .map_err(|e| format!("recovery mount: {e:?}"))?;
        assert!(!v.reclaim_pending().unwrap());
        let events = rec_log.borrow().clone();
        // The nodes of commit 2 lie between the two flushes before its slot. (The mount
        // writes the slot it found again, so counting flushes from the start is no use.)
        let [pri_lbl, _, _] = label_blocks(orphan_base.total);
        let lbl = Label::decode(&orphan_base.get(pri_lbl), pri_lbl)
            .map_err(|e| format!("label decode: {e:?}"))?;
        let is_slot = |e: &Ev| {
            matches!(e, Ev::W(_, d) if d[..SLOT_MAGIC.len()] == SLOT_MAGIC
                && CommitSlot::decode(d, &lbl.volume_uuid).is_ok_and(|s| s.generation == g_before + 2))
        };
        let flush_before = |k: usize| events[..k].iter().rposition(|e| matches!(e, Ev::F));
        let (start, end) = events
            .iter()
            .position(is_slot)
            .and_then(flush_before)
            .and_then(|end| Some((flush_before(end)?, end)))
            .ok_or("orphan recovery made less than two commits")?;
        let mid_k = start + 1 + ((end - start - 1) / 2).max(1);
        let img = crash_image(&orphan_base, &events, mid_k, Variant::TornLast(2048));
        em.emit(
            &CaseSpec {
                id: "37-unclean-mid-recovery-reclaim",
                category: "unclean-reclaim",
                expect_mount: true,
                expect_gen: Some(g_before + 1),
                expect_fallback: None,
                expect_fsck: ExpectFsck::Clean,
                desc: "crashed mid-nodes of 2nd orphan-reclaim commit during RW recovery",
            },
            &img,
        )?;
    }

    // 38. Remount older-slot protection: remount RW (`protect_older_slots`), perform
    //     3 heavy overwrites (gen G0+1..=G0+3), then corrupt slots G0+1..=G0+3 so mount
    //     must fall back to pre-remount slot G0 with all its data still intact.
    {
        let dev = CrashDisk::new(tr.after.clone(), Rc::new(RefCell::new(Vec::new())));
        let mut v = Volume::mount(dev, false, (BASE_TIME + 300, 0))
            .map_err(|e| format!("remount setup: {e:?}"))?;
        v.set_durability(Durability::Batched {
            max_dirty_nodes: usize::MAX,
        })
        .unwrap();
        let g0 = v.store.generation();
        let root = v.root().unwrap();
        let d1 = v.lookup(root, b"d1").unwrap();
        let multi = v.lookup(d1, b"multi.bin").unwrap();
        for step in 1..=3u64 {
            let mut chunk = vec![0u8; 4096 * 96];
            rng.fill(&mut chunk);
            v.write_at(multi, 0, &chunk).unwrap();
            let tag = format!("post-remount-{step}");
            commit_batch_checked(&mut v, &tag, BASE_TIME + 300 + step)?;
        }
        let newest = v.store.generation();
        assert_eq!(newest, g0 + 3);
        let mut img = v.into_dev().img;
        for bad_g in g0 + 1..=newest {
            corrupt_slot_crc(&mut img, bad_g);
        }
        em.emit(
            &CaseSpec {
                id: "38-remount-fallback-oldest-slot",
                category: "remount-fallback",
                expect_mount: true,
                expect_gen: Some(g0),
                expect_fallback: None,
                expect_fsck: ExpectFsck::Bitmaps,
                desc: "after RW remount + 3 overwrites, wiping newer slots falls back to G0",
            },
            &img,
        )?;
    }

    Ok(())
}

fn parse_args() -> Result<(PathBuf, u64), String> {
    let args: Vec<String> = env::args().collect();
    let mut out_dir: Option<PathBuf> = None;
    let mut seed: u64 = 1;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--out-dir" => {
                i += 1;
                out_dir = Some(PathBuf::from(
                    args.get(i).ok_or("--out-dir requires a path")?,
                ));
            }
            "--seed" => {
                i += 1;
                seed = args
                    .get(i)
                    .ok_or("--seed requires an integer")?
                    .parse::<u64>()
                    .map_err(|_| "--seed must be an unsigned integer")?;
            }
            other => {
                return Err(format!(
                    "unknown argument: {other}\n\
                     usage: unclean_fixtures --out-dir <DIR> [--seed <N>]"
                ));
            }
        }
        i += 1;
    }
    let out_dir = out_dir.ok_or("missing --out-dir <DIR>")?;
    Ok((out_dir, seed))
}

fn run() -> Result<(), String> {
    let (out_dir, seed) = parse_args()?;
    let mut rng = Rng::new(seed ^ 0x517c_c1b7_2722_0a95);
    let mut em = Emitter::new(out_dir)?;

    let (trace, recent_root_blocks) = build_primary_commit_trace(&mut rng)?;
    emit_phase_cases(&mut em, &trace, seed)?;
    emit_label_and_format_cases(&mut em, &trace, &mut rng)?;
    emit_slot_corruption_cases(&mut em, &trace, &recent_root_blocks)?;
    emit_pending_reclaim_and_remount_cases(&mut em, &trace, &mut rng)?;

    let manifest = em.write_manifest()?;
    println!(
        "unclean_fixtures: generated {} deterministic images (seed={seed}) -> {}",
        em.rows.len(),
        manifest.display()
    );
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("unclean_fixtures error: {e}");
        std::process::exit(1);
    }
}
