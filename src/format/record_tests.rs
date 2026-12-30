// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

// What stands in records 2, 3, 16 and 17, and the range check of a slot of a
// pool (FORMAT 3.2 and 3.3, POOLS 2 and 3).

use super::feature::*;
use super::item_tests::{G, LATER, VOL, chunk, ptr};
use super::items::Volume;
use super::items::device::*;
use super::ptr::{Ptr24, TreePtr};
use super::records::*;
use super::records_pool::*;
use super::records_volume::*;
use super::registry::*;
use super::slot::*;
use super::slot_pool::*;
use super::slot_tests::{slot, slot_bytes, with_records};
use super::unlock_tests::random;
use super::*;

#[track_caller]
fn damaged<T>(r: Result<T>) -> &'static str {
    match r {
        Err(FormatError::Damaged(what)) => what,
        Err(e) => panic!("{e}"),
        Ok(_) => panic!("accepted"),
    }
}

#[test]
fn a_volume_name() {
    assert_eq!(volume_name(b"Gro\xc3\x9fe Platte"), Ok("Gro\u{df}e Platte"));
    assert_eq!(volume_name(b""), Ok(""));
    // 128 bytes, not letters.
    let long = "\u{e9}".repeat(64);
    assert_eq!(volume_name(long.as_bytes()), Ok(&long[..]));
    assert_eq!(new_volume_name(&long).unwrap(), long.as_bytes());
    let longer = long + "x";
    let e = damaged(volume_name(longer.as_bytes()));
    assert_eq!(e, "volume name: too long");
    assert_eq!(new_volume_name(&longer), None);
    for bad in [&b"\xff"[..], b"a\xc3", b"\xed\xa0\x80", b"\xc0\x80"] {
        assert_eq!(damaged(volume_name(bad)), "volume name: not UTF-8");
    }
    // No name: no record.
    let b = with_records(&[(RECORD_NAME, 0, 1, b"old")], |_| ());
    let mut r = Records::read(&slot(&b)).unwrap();
    r.set(RECORD_NAME, new_volume_name("").unwrap());
    assert_eq!(r, Records::default());
}

fn sizes(list: &[u64]) -> Vec<u8> {
    list.iter().flat_map(|n| n.to_le_bytes()).collect()
}

#[test]
fn old_sizes_of_a_volume() {
    let parse = |list: &[u64]| OldSizes::parse(&sizes(list)).map(|s| s.iter().collect::<Vec<_>>());
    for good in [
        vec![4096],
        vec![1 << 48],
        // A later version may have made it smaller in between.
        vec![5000, 5001, 1 << 48],
        (0..32).map(|i| 4096 + 17 * i).collect(),
    ] {
        assert_eq!(parse(&good), Ok(good));
    }
    let many: Vec<u64> = (0..33).map(|i| 4096 + 17 * i).collect();
    for (bad, what) in [
        (&[][..], "old sizes: how many"),
        (&many, "old sizes: how many"),
        (
            &[MIN_TOTAL_BLOCKS - 1, 5000],
            "old sizes: no size of a volume",
        ),
        (&[5000, (1 << 48) + 1], "old sizes: no size of a volume"),
        (&[5000, 5000], "old sizes: order"),
        (&[5000, 6000, 5500], "old sizes: order"),
    ] {
        assert_eq!(damaged(parse(bad)), what, "{bad:?}");
    }
    for len in [1, 7, 9, 12] {
        let b = &sizes(&[5000, 6000])[..len];
        assert_eq!(damaged(OldSizes::parse(b)), "old sizes: length");
    }
}

#[test]
fn only_sizes_17_blocks_below_name_an_old_end() {
    let b = sizes(&[5000, 6000, 1 << 48]);
    let s = OldSizes::parse(&b).unwrap();
    let ends = |total| s.ends(total).collect::<Vec<_>>();
    assert_eq!(ends(6017), [5000, 6000]);
    assert_eq!(ends(6016), [5000]);
    assert_eq!(ends(5016), [0; 0]);
    assert_eq!(ends(0), [0; 0]);
    assert_eq!(ends(u64::MAX), [5000, 6000, 1 << 48]);
}

const GEN: u64 = 18;

/// Two members of 100,000 blocks: 0 is current, 1 is behind, with a base and
/// in the middle of its rebuild.
fn two_members() -> Vec<u8> {
    let mut v = new_members(PROFILE_RAIDZ1, PROFILE_MIRROR2);
    for id in 0..2 {
        v = add_member(&v, [id + 1; 16], 100_000).unwrap().unwrap();
    }
    change(&mut v, 1, |m| {
        m.set_state(MEMBER_BEHIND)
            .set_base_gen(17)
            .set_base_id(5)
            .set_base_parent(6)
            .set_base_trees(7)
            .set_base_parent_trees(8)
            .set_cursor(G)
            .set_cursor_slot(9)
            .set_given_up(10);
    });
    v
}

fn change(v: &mut [u8], id: u16, how: impl FnOnce(&mut MemberMut<'_>)) {
    how(&mut member_mut(v, id).unwrap().unwrap());
}

#[test]
fn members_of_a_pool() {
    let v = two_members();
    assert_eq!(v.len(), 32 + 2 * 96);
    let m = Members::parse(&v, GEN).unwrap();
    let h = m.head();
    assert_eq!((h.next_device_id(), h.count(), h.entry_len()), (2, 2, 96));
    let short = |m: Option<MemberRef<'_>>| m.map(|m| (m.device_id(), m.is_current()));
    assert_eq!(short(m.seat(0)), Some((0, true)));
    assert_eq!(short(m.seat(1)), Some((1, false)));
    assert_eq!(short(m.seat(2)), None);
    assert_eq!(short(m.device(&[2; 16])), Some((1, false)));
    assert_eq!(short(m.device(&[3; 16])), None);

    // 16 and no more; a number is never used again.
    let mut v = v;
    for id in 2..16 {
        v = add_member(&v, [id + 1; 16], 4096).unwrap().unwrap();
    }
    assert_eq!(Members::parse(&v, GEN).unwrap().iter().count(), 16);
    assert_eq!(add_member(&v, [99; 16], 4096), Ok(None));
    let v = remove_member(&v, 15).unwrap();
    assert_eq!(remove_member(&v, 15).unwrap(), v);
    let v = add_member(&v, [99; 16], 4096).unwrap().unwrap();
    let m = Members::parse(&v, GEN).unwrap();
    assert!(m.seat(15).is_none());
    assert_eq!(m.device(&[99; 16]).unwrap().device_id(), 16);

    // The last number is 65,534.
    let mut v = two_members();
    put_u16(&mut v, 0, 65_534);
    let mut v = add_member(&v, [3; 16], 4096).unwrap().unwrap();
    let m = Members::parse(&v, GEN).unwrap();
    assert_eq!((m.head().next_device_id(), m.iter().count()), (65_535, 3));
    assert!(m.seat(65_534).is_some());
    assert_eq!(add_member(&v, [4; 16], 4096), Ok(None));
    change(&mut v, 65_534, |m| {
        m.set_device_id(65_535);
    });
    assert_eq!(damaged(Members::parse(&v, GEN)), "member: number");
}

/// (off, bytes) in the record of two members, and what is wrong then.
#[test]
fn a_damaged_record_of_members() {
    let good = two_members();
    let with = |off: usize, bytes: &[u8]| {
        let mut v = good.clone();
        v[off..off + bytes.len()].copy_from_slice(bytes);
        Members::parse(&v, GEN).map(|_| ())
    };
    let (a, b) = (32, 32 + 96);
    let n = |n: u64| n.to_le_bytes();
    for (off, bytes, what) in [
        (0, &[1, 0][..], "member: number"),
        (0, &[0, 0], "member: number"),
        (2, &[1, 0], "members: length of the record"),
        (2, &[3, 0], "members: length of the record"),
        (4, &[0], "members: profile"),
        (5, &[0], "members: profile"),
        // RAID-Z is for data, and one copy of the metadata too few beside it.
        (5, &[PROFILE_RAIDZ1], "members: profile of the metadata"),
        (5, &[PROFILE_RAIDZ2], "members: profile of the metadata"),
        (5, &[PROFILE_SINGLE], "members: profile of the metadata"),
        (6, &[95, 0], "members: length of an entry"),
        (6, &[97, 0], "members: length of the record"),
        (a, &[0; 16], "member: device uuid"),
        (a, &[2; 16], "members: one of them twice"),
        (b + 16, &[0, 0], "members: one of them twice"),
        (b + 16, &[2, 0], "member: number"),
        (a + 18, &[0], "member: state"),
        (a + 18, &[3], "member: state"),
        (a + 18, &[MEMBER_BEHIND], "members: none is current"),
        (a + 24, &n(MIN_TOTAL_BLOCKS - 1), "member: size"),
        (a + 24, &n((1 << 48) + 1), "member: size"),
        (b + 32, &n(0), "member: base"),
        (b + 32, &n(GEN), "member: base"),
        (b + 40, &n(0), "member: base"),
        (b + 56, &n(0), "member: base"),
        (b + 72, &n((1 << 47) + 1), "member: cursor"),
        (b + 80, &n(0), "member: cursor without its slot"),
    ] {
        assert_eq!(damaged(with(off, bytes)), what, "{off} {bytes:?}");
    }
    // A current member has nothing in [32, 96) but the slot of its cursor.
    for off in (32..96).step_by(8) {
        let r = with(a + off, &n(1));
        if off == 80 {
            assert_eq!(r, Ok(()));
        } else {
            assert_eq!(damaged(r), "member: current, but with a base", "{off}");
        }
    }
    // Without a base every one of its fields is 0.
    for off in [32, 40, 48, 56, 64] {
        let mut v = good.clone();
        v[b + 32..b + 72].fill(0);
        assert!(Members::parse(&v, GEN).is_ok());
        v[b + off] = 1;
        assert_eq!(damaged(Members::parse(&v, GEN)), "member: base", "{off}");
    }
    // The values at the borders.
    for (off, bytes) in [
        (a + 24, n(4096)),
        (a + 24, n(1 << 48)),
        (b + 32, n(1)),
        // The first commit has none before it.
        (b + 48, n(0)),
        (b + 64, n(0)),
        (b + 72, n(0)),
        (b + 72, n(1 << 47)),
        (b + 88, n(0)),
    ] {
        assert_eq!(with(off, &bytes), Ok(()), "{off}");
    }
    for len in 0..good.len() {
        assert!(Members::parse(&good[..len], GEN).is_err(), "{len}");
    }
    assert!(Members::parse(&[&good[..], &[0; 8]].concat(), GEN).is_err());
    let none = new_members(PROFILE_SINGLE, PROFILE_SINGLE);
    assert_eq!(damaged(Members::parse(&none, GEN)), "members: how many");
    let mut many = none;
    put_u16(&mut many, 0, 17);
    put_u16(&mut many, 2, 17);
    many.resize(32 + 17 * 96, 0);
    assert_eq!(damaged(Members::parse(&many, GEN)), "members: how many");
}

#[test]
fn profiles_of_a_pool() {
    for data in 0..=7 {
        for metadata in 0..=7 {
            let v = new_members(data, metadata);
            let v = add_member(&v, [1; 16], 4096).unwrap().unwrap();
            let got = Members::parse(&v, GEN).map(|_| ());
            if data == 0 || (metadata == 0 && data <= 5) {
                assert_eq!(damaged(got), "members: profile");
            } else if data > 5 || metadata > 5 {
                let number = if data > 5 { data } else { metadata }.into();
                let what = "profile of a pool";
                assert_eq!(got, Err(FormatError::Unsupported { what, number }));
            } else {
                let least = if data >= PROFILE_RAIDZ1 { 2 } else { 1 };
                let right = (least..=3).contains(&metadata);
                assert_eq!(got.is_ok(), right, "{data} {metadata}");
            }
        }
    }
}

/// Everything that a later version may have put into record 16 stays.
#[test]
fn longer_members_of_a_later_version() {
    let old = two_members();
    let mut v = old[..32].to_vec();
    put_u16(&mut v, 6, 107);
    v[8..32].fill(0xa1);
    for one in old[32..].as_chunks::<96>().0 {
        let at = v.len();
        v.extend_from_slice(one);
        v.extend([0xa2; 11]);
        v[at + 19] |= 0xf0; // unknown flags
        v[at + 20..at + 24].fill(0xa3);
    }
    let m = Members::parse(&v, GEN).unwrap();
    assert_eq!(m.seat(1).unwrap().bytes().len(), 107);
    assert_eq!(m.seat(1).unwrap().given_up(), 10);

    let mut w = v.clone();
    change(&mut w, 1, |m| {
        let flags = m.as_ref().flags();
        m.set_cursor(2 * G).set_flags(flags | MEMBER_REMOVING);
    });
    let differ: Vec<usize> = (0..v.len()).filter(|&i| v[i] != w[i]).collect();
    let second = 32 + 107;
    assert!(differ.contains(&(second + 19)));
    assert!(
        differ
            .iter()
            .all(|&i| i == second + 19 || (second + 72..second + 80).contains(&i))
    );
    assert_eq!(w[second + 19], 0xf1);

    // One more is as long as the others, with zeros where nothing is known.
    let more = add_member(&v, [3; 16], 5000).unwrap().unwrap();
    assert_eq!((&more[4..v.len()], more.len()), (&v[4..], v.len() + 107));
    assert_eq!(more[v.len() + 96..], [0; 11]);
    assert!(Members::parse(&more, GEN).is_ok());
    let less = remove_member(&more, 2).unwrap();
    assert_eq!((&less[2..], less[0]), (&v[2..], 3));
    let less = remove_member(&v, 0).unwrap();
    assert_eq!(less[32..], v[second..]);
    assert!(member_mut(&mut v, 7).unwrap().is_none());
    assert!(member_mut(&mut v[..99], 0).is_err());
}

fn mirror(stripes: &[(u16, u64)]) -> Vec<u8> {
    let mut v = chunk(stripes.len() as u8, stripes.len() as u8, 0, CHUNK_SYSTEM);
    for (i, s) in stripes.iter().enumerate() {
        put_u16(&mut v, 8 + 10 * i, s.0);
        put_u64(&mut v, 10 + 10 * i, s.1);
    }
    v
}

const POOL: Volume = Volume {
    end_block: POOL_TOTAL_BLOCKS,
    ..VOL
};

/// Record 17 with a chunk of 4096 blocks at each of these starts, in units of
/// a group, all mirrored at different places on the members 0 and 1.
fn system_record(starts: &[u64]) -> Vec<u8> {
    let mut v = Vec::new();
    for (i, s) in (0..).zip(starts) {
        let first = 64 + 4096 * i;
        v = with_chunk(&v, s * G, 4096, &mirror(&[(0, first), (1, first)])).unwrap();
    }
    v
}

fn with_chunk(record: &[u8], start: u64, length: u64, item: &[u8]) -> Option<Vec<u8>> {
    let c = ChunkRef::parse(&POOL, Key::new(start, CHUNK, length), item).unwrap();
    set_system_chunk(record, start, Some((length, &c))).unwrap()
}

#[test]
fn system_chunks_of_a_pool() {
    // The bytes as POOLS 3 has them.
    let item = mirror(&[(0, 64), (1, 200)]);
    let v = with_chunk(&[], 3 * G, 2047, &item).unwrap();
    let mut want = vec![1, 0, 0, 0, 0, 0, 0, 0];
    want.extend((3 * G).to_le_bytes());
    want.extend(2047u64.to_le_bytes());
    want.extend([28, 0, 0, 0, 0, 0, 0, 0]);
    want.extend(&item);
    want.extend([0; 4]);
    assert_eq!(v, want);

    let list = system_chunks(&POOL, &v).unwrap();
    let c = &list[0];
    assert_eq!((list.len(), c.start, c.length), (1, 3 * G, 2047));
    assert_eq!(c.chunk.bytes(), item);
    assert!(c.contains(3 * G) && c.contains(3 * G + 2046));
    assert!(!c.contains(3 * G - 1) && !c.contains(3 * G + 2047) && !c.contains(0));
    // Small, but it works.
    assert!(c.odd_field().is_some());
    let v = with_chunk(&v, 3 * G, 2048, &item).unwrap();
    let list = system_chunks(&POOL, &v).unwrap();
    assert_eq!((list.len(), list[0].odd_field()), (1, None));

    let eight = system_record(&[1, 2, 3, 4, 5, 6, 7, 8]);
    assert_eq!(system_chunks(&POOL, &eight).unwrap().len(), 8);
    assert_eq!(with_chunk(&eight, 9 * G, 4096, &item), None);
    assert!(with_chunk(&eight, 8 * G, 4096, &item).is_some());
    let seven = set_system_chunk(&eight, 4 * G, None).unwrap().unwrap();
    let starts: Vec<u64> = system_chunks(&POOL, &seven)
        .unwrap()
        .iter()
        .map(|c| c.start / G)
        .collect();
    assert_eq!(starts, [1, 2, 3, 5, 6, 7, 8]);
    assert_eq!(set_system_chunk(&seven, 4 * G, None), Ok(Some(seven)));
    // A pool always has one.
    assert_eq!(set_system_chunk(&v, 3 * G, None), Ok(None));
    assert_eq!(set_system_chunk(&[], G, None), Ok(None));
}

#[test]
fn a_damaged_record_of_system_chunks() {
    let good = system_record(&[1, 2]);
    let parse = |v: &[u8]| system_chunks(&POOL, v).map(|_| ());
    let with = |off: usize, bytes: &[u8]| {
        let mut v = good.clone();
        v[off..off + bytes.len()].copy_from_slice(bytes);
        parse(&v)
    };
    let n = |n: u64| n.to_le_bytes();
    let second = 8 + 24 + 32;
    for (off, bytes, what) in [
        (0, &[0, 0][..], "system chunks: how many"),
        (0, &[9, 0], "system chunks: how many"),
        (0, &[1, 0], "system chunks: length of the record"),
        (0, &[3, 0], "SystemEntryRef: too short"),
        (8, &n(0), "chunk: place"),
        (8, &n(G + 1), "chunk: place"),
        (8, &n(POOL_TOTAL_BLOCKS), "chunk: place"),
        (second, &n(G), "system chunks: one of them twice"),
        (16, &n(0), "chunk: place"),
        (16, &n(G + 1), "chunk: place"),
        (24, &[27, 0], "chunk: length of the item"),
        (24, &[29, 0], "chunk: length of the item"),
        (24, &[0xff, 0xff], "system chunks: an entry is cut off"),
        (32, &[0], "chunk: profile"),
        (35, &[CHUNK_DATA], "system chunks: another chunk"),
        (35, &[CHUNK_METADATA], "system chunks: another chunk"),
        (
            35,
            &[CHUNK_SYSTEM | CHUNK_METADATA],
            "chunk: what it may hold",
        ),
        (35, &[0], "chunk: what it may hold"),
    ] {
        assert_eq!(damaged(with(off, bytes)), what, "{off} {bytes:?}");
    }
    let what = "profile of a chunk";
    let later = Err(FormatError::Unsupported { what, number: 6 });
    assert_eq!(with(32, &[6]), later);
    // The last group of the pool.
    assert_eq!(with(8, &n(POOL_TOTAL_BLOCKS - G)), Ok(()));
    for len in 0..good.len() {
        assert!(parse(&good[..len]).is_err(), "{len}");
    }
    assert!(parse(&[&good[..], &[0; 8]].concat()).is_err());
    assert!(set_system_chunk(&good[..99], G, None).is_err());
}

#[test]
fn changing_a_system_chunk_changes_nothing_else() {
    let mut v = system_record(&[1, 2, 3]);
    let entry = |i: usize| 8 + i * (24 + 32);
    // Reserved bytes, unknown flags, and what fills up an entry.
    v[2..8].fill(0xb1);
    for i in 0..3 {
        v[entry(i) + 18..entry(i) + 24].fill(0xb2);
        v[entry(i) + 24 + 3] |= 0xf8;
        v[entry(i) + 24 + 28..entry(i) + 56].fill(0xb3);
    }
    assert_eq!(system_chunks(&POOL, &v).unwrap().len(), 3);
    let item = mirror(&[(0, 90_000), (1, 90_000), (2, 90_000)]);
    let w = with_chunk(&v, 2 * G, 5000, &item).unwrap();
    assert_eq!(w[..entry(1)], v[..entry(1)]);
    assert_eq!(w[entry(1) + 18..entry(1) + 24], [0xb2; 6]);
    assert_eq!(w[entry(1) + 24..][..38], item);
    assert_eq!(w[entry(1) + 24 + 40..], v[entry(2)..]);
    let list = system_chunks(&POOL, &w).unwrap();
    assert_eq!((list[1].start, list[1].length), (2 * G, 5000));
    let w = set_system_chunk(&v, 2 * G, None).unwrap().unwrap();
    assert_eq!((w[0], &w[1..entry(1)]), (2, &v[1..entry(1)]));
    assert_eq!(w[entry(1)..], v[entry(2)..]);
}

/// POOLS 2, "Room in the slot".
#[test]
fn room_for_the_records_of_a_pool() {
    let room = |data: &[u8]| 8 + data.len().next_multiple_of(8);
    let mut members = new_members(PROFILE_SINGLE, PROFILE_SINGLE);
    for id in 1..=16 {
        members = add_member(&members, [id; 16], 4096).unwrap().unwrap();
    }
    assert_eq!(room(&members), 1576);
    let mut system = Vec::new();
    for i in 1..=8 {
        let item = mirror(&[(0, 64), (1, 64), (2, 64)]);
        system = with_chunk(&system, i * G, 4096, &item).unwrap();
    }
    assert_eq!(room(&system), 528);
    assert_eq!(room(&new_volume_name(&"x".repeat(128)).unwrap()), 136);
    assert_eq!(RECORDS_END - SlotRef::LEN, 3576);
}

fn device_tree(block: u64) -> Ptr24 {
    Ptr24(TreePtr {
        block,
        ..ptr(NODE_PLAIN).0
    })
}

/// A slot of a pool: a system chunk in group 2, metadata in group 5.
fn pool_slot(records: &[(u16, u8, u8, &[u8])], how: impl FnOnce(&mut SlotMut<'_>)) -> [u8; BLOCK] {
    let mut b = with_records(records, |_| ());
    let mut incompat = FeatureSet::default();
    incompat.insert(POOL_FEATURE.bit);
    let mut s = SlotMut::edit(&mut b);
    s.set_total_blocks(POOL_TOTAL_BLOCKS)
        .set_incompat(incompat.0)
        .set_root_tree(device_tree(5 * G))
        .set_extent_tree(device_tree(5 * G + 1))
        .set_group_tree(device_tree(5 * G + 999))
        .set_device_tree(device_tree(2 * G + 7))
        .set_nodes([1, 1, 1, 0, 0, 1]);
    how(&mut s);
    seal_slot(&mut b);
    b
}

fn check_slot(b: &[u8; BLOCK]) -> Result<(usize, usize)> {
    let s = slot(b);
    let records = Records::read(&s).map_err(|_| FormatError::Damaged("records"))?;
    let p = check_pool_slot(&s, &records, MAX_GROUP_BLOCKS)?;
    Ok((p.members.iter().count(), p.system.len()))
}

#[test]
fn a_slot_of_a_pool() {
    let (members, system) = (two_members(), system_record(&[2]));
    let good = [
        (RECORD_MEMBERS, 2, 1, &members[..]),
        (RECORD_SYSTEM_CHUNKS, 2, 1, &system[..]),
    ];
    let b = pool_slot(&good, |_| ());
    assert_eq!(check_slot(&b), Ok((2, 1)));
    let asked = access(&slot(&b), &KNOWN, Wish::ReadWrite);
    assert_eq!(asked, Ok(Access::ReadWrite));
    assert!(slot(&b).check_ranges_single(u64::MAX).is_err());

    let wrong = |how: fn(&mut SlotMut<'_>)| damaged(check_slot(&pool_slot(&good, how)));
    let without = wrong(|s| {
        s.set_incompat([0; 32]);
    });
    assert_eq!(without, "pool: without its feature");
    for total in [POOL_TOTAL_BLOCKS - 1, POOL_TOTAL_BLOCKS + 1, 1 << 48] {
        let b = pool_slot(&good, |s| {
            s.set_total_blocks(total);
        });
        assert_eq!(damaged(check_slot(&b)), "pool: size of the volume");
    }
    // The device tree: there, plain, of this commit or before, in a system
    // chunk, with nodes.
    let tree = |change: fn(&mut TreePtr)| {
        let b = pool_slot(&good, |s| {
            let mut p = s.as_ref().device_tree();
            change(&mut p.0);
            s.set_device_tree(p);
        });
        check_slot(&b)
    };
    for block in [2 * G, 2 * G + 4095] {
        let b = pool_slot(&good, |s| {
            s.set_device_tree(device_tree(block));
        });
        assert!(check_slot(&b).is_ok(), "{block}");
    }
    let outside = "pool: device tree outside the system chunks";
    assert_eq!(damaged(tree(|p| p.block = 2 * G - 1)), outside);
    assert_eq!(damaged(tree(|p| p.block = 2 * G + 4096)), outside);
    assert_eq!(damaged(tree(|p| p.block = 5 * G)), outside);
    assert_eq!(damaged(tree(|p| p.block = 0)), "pointer: none");
    assert_eq!(damaged(tree(|p| p.kind = 0)), "pointer: kind");
    assert_eq!(damaged(tree(|p| p.level = 16)), "pointer: level");
    assert_eq!(damaged(tree(|p| p.generation = 19)), "pointer: generation");
    assert!(tree(|p| p.generation = 18).is_ok());
    let kind = tree(|p| p.kind = NODE_ENCRYPTED);
    assert_eq!(damaged(kind), "pool: kind of the device tree");
    assert!(matches!(
        tree(|p| p.kind = 3),
        Err(FormatError::Unsupported { number: 3, .. })
    ));
    for (nodes, right) in [(0, false), (1, true), (100, true), (101, false)] {
        let b = pool_slot(&good, |s| {
            s.set_nodes([1, 1, 1, 0, 0, nodes]);
        });
        assert_eq!(check_slot(&b).is_ok(), right, "{nodes}");
    }
    // The generation of the slot counts for the base of a member.
    let mut late = members.clone();
    change(&mut late, 1, |m| {
        m.set_base_gen(18);
    });
    let b = pool_slot(&[(RECORD_MEMBERS, 2, 1, &late), good[1]], |_| ());
    assert_eq!(damaged(check_slot(&b)), "member: base");
}

#[test]
fn records_that_a_pool_must_have() {
    let (members, system) = (two_members(), system_record(&[2]));
    let members = (RECORD_MEMBERS, 2, 1, &members[..]);
    let system = (RECORD_SYSTEM_CHUNKS, 2, 1, &system[..]);
    let old = sizes(&[5000]);
    let grown = (RECORD_GROWN, 1, 1, &old[..]);
    let check = |list: &[_]| damaged(check_slot(&pool_slot(list, |_| ())));
    assert_eq!(check(&[members]), "pool: no record of the system chunks");
    assert_eq!(check(&[system]), "pool: no record of the members");
    let what = "pool: only a single device grows";
    assert_eq!(check(&[members, system, grown]), what);
    // The size of a group is that of the label.
    let b = pool_slot(&[members, system], |_| ());
    let records = Records::read(&slot(&b)).unwrap();
    assert!(check_pool_slot(&slot(&b), &records, 1 << 17).is_ok());
    let mut other = b;
    let two = system_record(&[1]);
    let mut r = records.clone();
    r.set(RECORD_SYSTEM_CHUNKS, two);
    r.write(&mut other).unwrap();
    SlotMut::edit(&mut other).set_device_tree(device_tree(G));
    seal_slot(&mut other);
    assert!(check_slot(&other).is_ok());
}

/// Group and length of a chunk; member and first block of its stripes.
type Placed<'a> = (u64, u64, &'a [(u16, u64)]);

#[test]
fn stripes_of_the_system_chunks() {
    let members = two_members();
    let check = |list: &[Placed<'_>]| {
        let mut record = Vec::new();
        for &(group, length, stripes) in list {
            record = with_chunk(&record, group * G, length, &mirror(stripes)).unwrap();
        }
        let records = [
            (RECORD_MEMBERS, 2, 1, &members[..]),
            (RECORD_SYSTEM_CHUNKS, 2, 1, &record[..]),
        ];
        check_slot(&pool_slot(&records, |_| ())).map(|_| ())
    };
    let nobody = check(&[(2, 4096, &[(0, 64), (2, 64)])]);
    assert_eq!(damaged(nobody), "system chunk: on no member");
    // The members have 100,000 blocks, and 17 at the end are not for data.
    let last = 100_000 - 17 - 4096;
    assert_eq!(check(&[(2, 4096, &[(0, 64), (1, last)])]), Ok(()));
    let over = check(&[(2, 4096, &[(0, 64), (1, last + 1)])]);
    assert_eq!(damaged(over), "system chunk: outside the member");
    let far = MAX_TOTAL_BLOCKS - TAIL_BLOCKS - 4096;
    let over = check(&[(2, 4096, &[(0, far)])]);
    assert_eq!(damaged(over), "system chunk: outside the member");
    // Side by side, and one block over each other.
    let two = |a, b, len| check(&[(2, 4096, &[(0, a)]), (3, len, &[(0, b)])]);
    let twice = "system chunk: two stripes in one place";
    assert_eq!(two(64, 64 + 4096, 3000), Ok(()));
    assert_eq!(damaged(two(64, 64 + 4095, 3000)), twice);
    assert_eq!(two(5000, 2000, 3000), Ok(()));
    assert_eq!(damaged(two(5000, 2001, 3000)), twice);
    assert_eq!(damaged(two(5000, 6000, 3000)), twice);
    // On another member it is another place.
    assert_eq!(
        check(&[(2, 4096, &[(0, 64)]), (3, 4096, &[(1, 64)])]),
        Ok(())
    );
}

#[test]
fn ranges_of_a_slot_of_a_pool() {
    let part = |group: u64, length, holds| ChunkRange {
        start: group * G,
        length,
        holds,
    };
    let chunks = [
        part(2, 4096, CHUNK_SYSTEM),
        part(5, 1000, CHUNK_METADATA),
        part(6, 500, CHUNK_DATA),
        part(7, 200, CHUNK_METADATA | CHUNK_DATA),
    ];
    let space = 4096 + 1000 + 500 + 200;
    let check = |how: &dyn Fn(&mut SlotMut<'_>)| {
        let b = pool_slot(&[], how);
        check_ranges_pool(&slot(&b), chunks.iter().copied())
    };
    assert_eq!(check(&|_| ()), Ok(()));
    for (n, right) in [(space, true), (space + 1, false), (u64::MAX, false)] {
        let used = check(&|s| {
            s.set_used_blocks(n);
        });
        let reserve = check(&|s| {
            s.set_reserve_blocks(n);
        });
        assert_eq!((used.is_ok(), reserve.is_ok()), (right, right), "{n}");
    }
    // Trees of the volume lie where metadata may lie: not in the hole between
    // two chunks, with the device tree, or among data.
    for (block, right) in [
        (5 * G, true),
        (5 * G - 1, false),
        (5 * G + 999, true),
        (5 * G + 1000, false),
        (7 * G + 199, true),
        (7 * G + 200, false),
        (2 * G, false),
        (6 * G, false),
        (100, false),
        (u64::MAX, false),
    ] {
        let set: [fn(&mut SlotMut<'_>, Ptr24); 3] = [
            |s, p| {
                s.set_root_tree(p);
            },
            |s, p| {
                s.set_extent_tree(p);
            },
            |s, p| {
                s.set_group_tree(p);
            },
        ];
        for set in set {
            let r = check(&|s| set(s, device_tree(block)));
            assert_eq!(r.is_ok(), right, "{block}");
        }
    }
    assert!(check_ranges_pool(&slot(&pool_slot(&[], |_| ())), [].into_iter()).is_err());
    // Chunks that were not checked do not overflow.
    let odd = [
        part(5, 1000, CHUNK_METADATA | CHUNK_DATA),
        part(1, u64::MAX, 0),
    ];
    let b = pool_slot(&[], |s| {
        s.set_used_blocks(2000);
    });
    assert_eq!(check_ranges_pool(&slot(&b), odd.into_iter()), Ok(()));
}

/// Record 16 and 17 with random damage, read and changed.
#[test]
fn random_records() {
    let mut random = random();
    let (members, system) = (two_members(), system_record(&[2, 3, 4]));
    let old = sizes(&[5000, 6000, 7000]);
    let new = mirror(&[(0, 64), (1, 64)]);
    let new = ChunkRef::parse(&POOL, Key::new(9 * G, CHUNK, 100), &new).unwrap();
    let mut seen = [0; 5];
    for round in 0..60_000 {
        let good = [&members, &system, &old][round % 3];
        let mut v = good.clone();
        for _ in 0..1 + random() % 3 {
            let at = match random() % 3 {
                0 => random() % 8,
                _ => random() % v.len(),
            };
            v[at] = match random() % 3 {
                0 => v[at] ^ (1 << (random() % 8)),
                1 => random() as u8,
                _ => [0, 0xff][random() % 2],
            };
        }
        if random().is_multiple_of(8) {
            v.truncate(random() % (v.len() + 1));
        }
        // Every one of them may be anything.
        let generation = random() as u64 % 40;
        let _ = volume_name(&v);
        if let Ok(s) = OldSizes::parse(&v) {
            seen[0] += 1;
            assert!(s.ends(random() as u64).count() <= s.iter().count());
        }
        if let Ok(m) = Members::parse(&v, generation) {
            seen[1] += 1;
            assert_eq!(m.iter().count(), usize::from(m.head().count()));
            assert!(m.iter().any(|m| m.is_current()));
        }
        if let Ok(Some(more)) = add_member(&v, [9; 16], 5000) {
            seen[2] += 1;
            assert_eq!(more[4..v.len()], v[4..]);
            // Which is right only if all the others are.
            let next = v[0..2].to_vec();
            let less = remove_member(&more, get_u16(&next, 0)).unwrap();
            assert!(less.len() <= v.len());
        }
        let vol = [POOL, LATER][random() % 2];
        if let Ok(list) = system_chunks(&vol, &v) {
            seen[3] += 1;
            assert!((1..=MAX_SYSTEM_CHUNKS).contains(&list.len()));
        }
        if let Ok(Some(more)) = set_system_chunk(&v, 9 * G, Some((100, &new))) {
            seen[4] += 1;
            if system_chunks(&POOL, &v).is_ok() {
                system_chunks(&POOL, &more).unwrap();
            }
        }
        // A slot with them, whose CRC is right.
        let tag = [RECORD_MEMBERS, RECORD_SYSTEM_CHUNKS, RECORD_GROWN][round % 3];
        let b = slot_bytes(|_| ());
        let mut r = Records::read(&slot(&b)).unwrap();
        r.set(RECORD_MEMBERS, members.clone());
        r.set(RECORD_SYSTEM_CHUNKS, system.clone());
        r.set(tag, v);
        let mut b = pool_slot(&[], |_| ());
        r.write(&mut b).unwrap();
        for _ in 0..random() % 3 {
            // Pointers and counters.
            b[144 + random() % 256] = random() as u8;
        }
        seal_slot(&mut b);
        let _ = check_slot(&b);
        let chunks = [0; 3].map(|_| ChunkRange {
            start: random() as u64 >> (random() % 64),
            length: random() as u64 >> (random() % 64),
            holds: random() as u8,
        });
        let _ = check_ranges_pool(&slot(&b), chunks.into_iter());
    }
    assert!(seen.iter().all(|&n| n > 1_000), "{seen:?}");
}
