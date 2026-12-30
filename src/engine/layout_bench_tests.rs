// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Ordinary-path layout and commit-heap measurements.

use alloc::vec;
use alloc::vec::Vec;

use super::fs::*;
use super::fs_tests::vol;
use super::windows_tests::peak_of;
use crate::storage::MemoryDisk;

const BLOCKS: usize = 32_768;
const GROUP: u32 = 4096;
const CACHE_NODES: usize = 64;
const CACHE_BYTES: usize = 64 * 1024;
const BLOCK: usize = 4096;

#[derive(Clone, Copy)]
struct CommitStat {
    peak: usize,
    dirty: usize,
}

fn mounted() -> Volume<MemoryDisk> {
    let v = vol(BLOCKS, GROUP);
    let mut v = Volume::mount_with(
        v.into_dev(),
        false,
        (1000, 0),
        &MountOptions {
            cache_limit: CACHE_NODES,
            cache_bytes: Some(CACHE_BYTES),
            reclaim_on_request: std::env::var("NXFS_BENCH_NEXOS").is_ok(),
            locality: std::env::var("NXFS_BENCH_NEXOS").is_ok(),
            ..MountOptions::default()
        },
    )
    .unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: usize::MAX,
    })
    .unwrap();
    v
}

fn commit(v: &mut Volume<MemoryDisk>) -> CommitStat {
    let dirty = v.store.dirty_len();
    let ((), peak) = peak_of(|| v.commit_batch().unwrap());
    CommitStat { peak, dirty }
}

fn median_max(values: impl IntoIterator<Item = usize>) -> (usize, usize) {
    let mut values: Vec<_> = values.into_iter().collect();
    values.sort_unstable();
    let median = values[values.len() / 2];
    (median, *values.last().unwrap())
}

fn report(name: &str, stats: &[CommitStat], v: &mut Volume<MemoryDisk>) {
    let (median_peak, max_peak) = median_max(stats.iter().map(|s| s.peak));
    let (median_dirty, max_dirty) = median_max(stats.iter().map(|s| s.dirty));
    let maps = v.extent_maps();
    let spread = maps
        .data_extents
        .keys()
        .next()
        .zip(maps.data_extents.keys().next_back())
        .map_or_else(|| "none".into(), |(min, max)| format!("{min}..{max}"));
    println!(
        "{name}: median_peak={median_peak} max_peak={max_peak} \
         median_dirty={median_dirty} max_dirty={max_dirty} \
         final_data_extent_spread={spread} final_data_extents={}",
        maps.data_extents.len()
    );
}

fn w1() {
    let mut v = mounted();
    let root = v.root().unwrap();
    let data = vec![0x11; 64 * 1024];
    let mut stats = Vec::new();
    for i in 0..200 {
        let f = v
            .create(root, format!("w1-{i:03}").as_bytes(), 0o644)
            .unwrap();
        v.write_at(f, 0, &data).unwrap();
        if (i + 1) % 10 == 0 {
            stats.push(commit(&mut v));
        }
    }
    report("W1", &stats, &mut v);
}

fn w2() {
    let mut v = mounted();
    let root = v.root().unwrap();
    let f = v.create(root, b"w2", 0o644).unwrap();
    let data = [0x22; BLOCK];
    let mut state = 0x9e37_79b9_u64;
    let mut stats = Vec::new();
    for i in 0..4000 {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        let block = (state as usize) % (16 * 1024 * 1024 / BLOCK);
        v.write_at(f, (block * BLOCK) as u64, &data).unwrap();
        if (i + 1) % 50 == 0 {
            stats.push(commit(&mut v));
        }
    }
    report("W2", &stats, &mut v);
}

fn churn(snapshot: bool) {
    let mut v = mounted();
    let root = v.root().unwrap();
    if snapshot {
        v.snapshot(b"w4-before", true).unwrap();
    }
    let data = vec![0x33; 16 * 1024];
    let mut ops = 0;
    let mut stats = Vec::new();
    for i in 0..2000 {
        let name = format!("w3-{i:04}");
        let f = v.create(root, name.as_bytes(), 0o644).unwrap();
        ops += 1;
        v.write_at(f, 0, &data).unwrap();
        ops += 1;
        v.unlink(root, name.as_bytes()).unwrap();
        ops += 1;
        if ops >= 20 {
            stats.push(commit(&mut v));
            ops = 0;
        }
    }
    if ops != 0 {
        stats.push(commit(&mut v));
    }
    report(if snapshot { "W4" } else { "W3" }, &stats, &mut v);
}

#[test]
#[ignore = "manual readdir CPU comparison"]
fn readdir_visit_cpu_comparison() {
    fn owned(v: &mut Volume<MemoryDisk>, root: InodeRef) -> usize {
        let mut cookie = 0;
        let mut total = 0;
        loop {
            let entries = v.readdir(root, cookie, 128).unwrap();
            if entries.is_empty() {
                return total;
            }
            total += entries.len();
            cookie = entries.last().unwrap().next;
            std::hint::black_box(entries);
        }
    }
    fn borrowed(v: &mut Volume<MemoryDisk>, root: InodeRef) -> usize {
        let mut total = 0;
        v.readdir_visit(root, 0, usize::MAX, |entry| {
            total += 1;
            std::hint::black_box(entry);
            Ok(true)
        })
        .unwrap();
        total
    }

    let mut v = mounted();
    let root = v.root().unwrap();
    for i in 0..5000 {
        v.create(root, format!("f{i:06}").as_bytes(), 0o644)
            .unwrap();
    }
    for _ in 0..2 {
        owned(&mut v, root);
        borrowed(&mut v, root);
    }
    for run in 0..5 {
        let at = std::time::Instant::now();
        for _ in 0..20 {
            std::hint::black_box(owned(&mut v, root));
        }
        let owned_ns = at.elapsed().as_nanos();
        let at = std::time::Instant::now();
        for _ in 0..20 {
            std::hint::black_box(borrowed(&mut v, root));
        }
        let visit_ns = at.elapsed().as_nanos();
        println!("READDIR_CPU run={run} owned_ns={owned_ns} visit_ns={visit_ns}");
    }
}

#[test]
fn layout_bench() {
    w1();
    w2();
    churn(false);
    churn(true);
}

/// Engine CPU per metadata call with the FUSE frontend's mount settings
/// (default cache, batched durability, 2048 dirty nodes). Manual:
/// `cargo test --release --lib meta_cpu -- --ignored --nocapture`.
#[test]
#[ignore = "manual metadata CPU measurement"]
fn meta_cpu_per_call() {
    use std::time::Instant;
    let v = vol(BLOCKS, GROUP);
    let mut v =
        Volume::mount_with(v.into_dev(), false, (1000, 0), &MountOptions::default()).unwrap();
    // NXFS_BENCH_PERCALL=1: per-call durability (the NexOS default).
    if std::env::var_os("NXFS_BENCH_PERCALL").is_none() {
        v.set_durability(Durability::Batched {
            max_dirty_nodes: 2048,
        })
        .unwrap();
    }
    let root = v.root().unwrap();
    let d = v.mkdir(root, b"m", 0o755).unwrap();
    const N: usize = 5000;
    let names: Vec<Vec<u8>> = (0..N).map(|i| format!("f{i:06}").into_bytes()).collect();
    let renamed: Vec<Vec<u8>> = names
        .iter()
        .map(|n| [n.as_slice(), b"r"].concat())
        .collect();
    let t = Instant::now();
    for n in &names {
        let (r, _) = v.create_open(d, n, 0o644).unwrap();
        v.release(r).unwrap();
    }
    let c = t.elapsed();
    let t = Instant::now();
    for (a, b) in names.iter().zip(&renamed) {
        v.rename(d, a, d, b, 0).unwrap();
    }
    let r = t.elapsed();
    let t = Instant::now();
    for b in &renamed {
        v.unlink(d, b).unwrap();
    }
    let u = t.elapsed();
    std::println!(
        "engine us/call: create+open+release {:.1}, rename {:.1}, unlink {:.1}",
        c.as_secs_f64() * 1e6 / N as f64,
        r.as_secs_f64() * 1e6 / N as f64,
        u.as_secs_f64() * 1e6 / N as f64
    );
}
