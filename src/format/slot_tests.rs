// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

// Label, slot, records, features: what a version does with a volume that a
// later one has written (COMPATIBILITY 7).

use super::feature::*;
use super::label::*;
use super::ptr::{Ptr24, TreePtr};
use super::records::*;
use super::registry::*;
use super::slot::*;
use super::*;

const UUID: [u8; 16] = [7; 16];

pub(super) fn label_bytes() -> [u8; BLOCK] {
    let n = NewLabel {
        volume_uuid: UUID,
        device_uuid: [8; 16],
        device_id: 0,
        format_blocks: 10_000,
        format_time: -5,
        group_blocks: MAX_GROUP_BLOCKS,
    };
    new_label(&n, 16)
}

/// Changes a label or slot like a later version: with a right CRC.
pub(super) fn later(mut b: [u8; BLOCK], off: usize, bytes: &[u8]) -> [u8; BLOCK] {
    b[off..off + bytes.len()].copy_from_slice(bytes);
    super::label::seal(&mut b);
    b
}

#[test]
fn a_label_has_its_place() {
    let b = label_bytes();
    let l = LabelRef::parse(&b, 16).unwrap();
    assert_eq!((l.format_blocks(), l.format_time()), (10_000, -5));
    assert!(LabelRef::parse(&b, 48).is_err());
    // Bytes that a later version has written go into the copy.
    let b = later(b, 2000, b"later");
    let l = LabelRef::parse(&b, 16).unwrap();
    let c = copy_label(&l, 48);
    let c = LabelRef::parse(&c, 48).unwrap();
    assert!(c.same_as(&l) && c.bytes()[2000..2005] == *b"later");
    let other = later(b, 100, &[1]);
    assert!(!LabelRef::parse(&other, 16).unwrap().same_as(&l));
}

#[test]
fn a_label_that_is_too_new_is_not_a_bad_one() {
    // A later block size moves `self_block` too: the size is asked first.
    for (off, bytes) in [
        (8, &[2u8, 0][..]),
        (14, &[2]),
        (50, &[13]),
        (51, &[14]),
        (52, &[32]),
    ] {
        let b = later(later(label_bytes(), 56, &[8]), off, bytes);
        let e = LabelRef::parse(&b, 16).unwrap_err();
        assert!(matches!(e, FormatError::Unsupported { .. }), "{off}: {e}");
    }
    // One wrong bit in the same places, with the CRC of before: a bad copy.
    for off in [8, 14, 50, 51, 52, 56, 0, 4095] {
        let mut b = label_bytes();
        b[off] ^= 4;
        let e = LabelRef::parse(&b, 16).unwrap_err();
        assert!(matches!(e, FormatError::Damaged(_)), "{off}: {e}");
    }
    for (off, bytes) in [
        (12, &[127u8, 0][..]),
        (16, &[0; 16]),
        (32, &[0; 16]),
        (64, &[0xff, 3]),
        (64, &[0xff; 8]),
        (48, &[0xff; 2]),
        (96, &[1, 0, 4, 0]),
        (96, &[0, 0, 8, 0]),
    ] {
        let b = later(label_bytes(), off, bytes);
        let bad = LabelRef::parse(&b, 16);
        assert!(matches!(bad, Err(FormatError::Damaged(_))), "{off}");
    }
    let r = LabelRef::parse(&later(label_bytes(), 0, b"X"), 16).map(|_| ());
    assert_eq!(r, Err(FormatError::Damaged("label: magic")));
    // A longer label of a later version is read.
    let b = later(later(label_bytes(), 10, &[2]), 12, &[0, 1]);
    assert!(LabelRef::parse(&b, 16).is_ok());
}

pub(super) fn slot_bytes(change: impl FnOnce(&mut SlotMut<'_>)) -> [u8; BLOCK] {
    let mut b = *new_slot(UUID);
    let ptr = |block| {
        Ptr24(TreePtr {
            block,
            generation: 18,
            crc: 1,
            kind: NODE_PLAIN,
            ..TreePtr::default()
        })
    };
    let mut s = SlotMut::edit(&mut b);
    s.set_generation(18)
        .set_total_blocks(10_000)
        .set_root_tree(ptr(64))
        .set_extent_tree(ptr(65))
        .set_group_tree(ptr(66))
        .set_nodes([1, 1, 1, 0, 0, 0])
        .set_used_blocks(100)
        .set_next_subvol_id(257);
    change(&mut s);
    seal_slot(&mut b);
    b
}

pub(super) fn slot(b: &[u8; BLOCK]) -> SlotRef<'_> {
    SlotRef::parse(b, &UUID, 2).unwrap()
}

#[test]
fn a_good_slot() {
    let b = slot_bytes(|_| ());
    slot(&b).check_ranges_single(10_000).unwrap();
    assert!(SlotRef::parse(&b, &UUID, 3).is_err());
    assert!(SlotRef::parse(&b, &[9; 16], 2).is_err());
    assert_eq!(slot_blocks(18, 10_000), [19, 9986]);
    for g in [0, MAX_GENERATION + 1] {
        let b = slot_bytes(|s| {
            s.set_generation(g);
        });
        assert!(SlotRef::parse(&b, &UUID, 0).is_err());
    }
    for off in [0, 20, 300, 3000, 4090, 4093] {
        let mut c = b;
        c[off] ^= 1;
        assert!(SlotRef::parse(&c, &UUID, 2).is_err());
    }
}

#[test]
fn ranges_of_a_slot() {
    let wrong = |change: fn(&mut SlotMut<'_>)| {
        let b = slot_bytes(change);
        assert!(slot(&b).check_ranges_single(10_000).is_err());
    };
    wrong(|s| {
        s.set_total_blocks(10_001);
    });
    wrong(|s| {
        s.set_total_blocks(MIN_TOTAL_BLOCKS - 1);
    });
    wrong(|s| {
        s.set_used_blocks(10_000 - 80);
    });
    wrong(|s| {
        s.set_reserve_blocks(10_000 - 80);
    });
    wrong(|s| {
        s.set_next_subvol_id(256);
    });
    wrong(|s| {
        s.set_next_subvol_id(END_SUBVOL + 1);
    });
    wrong(|s| {
        s.set_nodes([1, 1, 1, 101, 0, 0]);
    });
    wrong(|s| {
        s.set_nodes([1, 1, 1, 0, 0, 101]);
    });
    wrong(|s| {
        let mut p = s.as_ref().group_tree();
        p.0.kind = NODE_ENCRYPTED;
        s.set_group_tree(p);
    });
    wrong(|s| {
        s.set_nodes([0, 1, 1, 0, 0, 0]);
    });
    wrong(|s| {
        s.set_nodes([1, 1, 101, 0, 0, 0]);
    });
    wrong(|s| {
        s.set_fixed_len(4096);
    });
    wrong(|s| {
        s.set_fixed_len(516);
    });
    wrong(|s| {
        s.set_device_tree(s.as_ref().root_tree());
    });
    wrong(|s| {
        s.set_max_height(17);
    });
    wrong(|s| {
        s.set_max_tag_height(17);
    });
    let items = |more: u64| {
        slot_bytes(|s| {
            let nodes = s.as_ref().nodes()[1];
            s.set_extent_items(nodes * 190 + more)
                .set_max_height(16)
                .set_max_tag_height(16);
        })
    };
    slot(&items(0)).check_ranges_single(10_000).unwrap();
    assert!(slot(&items(1)).check_ranges_single(10_000).is_err());
    for block in [0, 63, 10_000 - 17, u64::MAX] {
        let b = slot_bytes(|s| {
            let mut p = s.as_ref().extent_tree();
            p.0.block = block;
            s.set_extent_tree(p);
        });
        assert!(slot(&b).check_ranges_single(10_000).is_err(), "{block}");
    }
    let last = slot_bytes(|s| {
        s.set_used_blocks(10_000 - 81)
            .set_next_subvol_id(END_SUBVOL);
    });
    slot(&last).check_ranges_single(u64::MAX).unwrap();
}

#[test]
fn an_unknown_kind_of_pointer_is_unsupported() {
    let p = |kind, level, generation| {
        TreePtr {
            block: 70,
            generation,
            level,
            kind,
            ..TreePtr::default()
        }
        .check(18)
    };
    assert_eq!(p(NODE_PLAIN, 15, 18), Ok(()));
    assert!(matches!(p(3, 0, 1), Err(FormatError::Unsupported { .. })));
    for bad in [p(1, 16, 1), p(1, 0, 0), p(1, 0, 19), p(0, 0, 1)] {
        assert!(matches!(bad, Err(FormatError::Damaged(_))));
    }
}

#[test]
fn ids_of_a_commit() {
    let b = slot_bytes(|_| ());
    assert_eq!(slot(&b).effective_trees_id(), slot(&b).commit_id());
    let c = slot_bytes(|s| {
        s.set_trees_id(5);
    });
    assert_eq!(slot(&c).effective_trees_id(), 5);
    assert_ne!(slot(&c).commit_id(), slot(&b).commit_id());
}

pub(super) fn with_records(
    list: &[(u16, u8, u8, &[u8])],
    change: fn(&mut SlotMut<'_>),
) -> [u8; BLOCK] {
    let mut b = slot_bytes(change);
    let mut at = usize::from(slot(&b).fixed_len());
    for &(tag, class, version, data) in list {
        put_u16(&mut b, at, tag);
        b[at + 2] = class;
        b[at + 3] = version;
        put_u32(&mut b, at + 4, data.len() as u32);
        b[at + 8..at + 8 + data.len()].copy_from_slice(data);
        at += 8 + data.len().next_multiple_of(8);
    }
    seal_slot(&mut b);
    b
}

#[test]
fn a_record_may_end_at_4088_and_not_later() {
    let long = [1; 3568];
    let b = with_records(&[(900, 0, 1, &long)], |_| ());
    let r = Records::read(&slot(&b)).unwrap();
    assert_eq!(r.get(900).unwrap().data, long);
    let mut c = slot_bytes(|_| ());
    assert_eq!(r.write(&mut c), Ok(()));
    seal_slot(&mut c);
    assert_eq!(c, b);

    // One byte more: the zeros behind it would end at 4096.
    let mut d = b;
    put_u32(&mut d, 516, 3569);
    seal_slot(&mut d);
    assert!(Records::read(&slot(&d)).is_err());
    let mut r = r;
    r.set(RECORD_NAME, b"x".to_vec());
    assert_eq!(r.write(&mut c), Err(NoRoom));
    assert_eq!(c, b, "nothing changed");

    for len in [u32::MAX, u32::MAX - 7, 4096] {
        put_u32(&mut d, 516, len);
        seal_slot(&mut d);
        assert!(Records::read(&slot(&d)).is_err());
    }
}

#[test]
fn records_end_at_the_first_tag_0() {
    let b = with_records(
        &[(2, 0, 1, b"name"), (0, 9, 9, b"what"), (3, 1, 1, &[0; 8])],
        |_| (),
    );
    let r = Records::read(&slot(&b)).unwrap();
    assert_eq!(r.iter().map(|r| r.tag).collect::<Vec<_>>(), [2]);
    let twice = with_records(&[(2, 0, 1, b"a"), (2, 0, 1, b"b")], |_| ());
    assert!(Records::read(&slot(&twice)).is_err());
}

#[test]
fn an_unknown_record_is_kept() {
    let b = with_records(
        &[
            (2, 0, 1, b"old"),
            (700, 0, 3, b"later"),
            (3, 1, 1, &[1; 16]),
        ],
        |_| (),
    );
    let mut r = Records::read(&slot(&b)).unwrap();
    r.set(RECORD_NAME, b"a longer name".to_vec());
    r.set(RECORD_GROWN, Vec::new());
    let mut c = b;
    r.write(&mut c).unwrap();
    seal_slot(&mut c);
    let again = Records::read(&slot(&c)).unwrap();
    assert_eq!(again.get(2).unwrap().data, b"a longer name");
    let kept = again.get(700).unwrap();
    assert_eq!(
        (kept.class, kept.version, &kept.data[..]),
        (0, 3, &b"later"[..])
    );
    assert!(again.get(3).is_none());
}

#[test]
fn names_are_left_out_from_the_highest_bit() {
    let mut data = Vec::new();
    for f in FEATURES {
        data = set_feature_use(&data, f.class as u8, f.bit, Some(f.bit.into())).unwrap();
    }
    let mut r = Records::read(&slot(&slot_bytes(|_| ()))).unwrap();
    r.set(RECORD_FEATURES, data);
    // Room for the four entries without 16 bytes of names.
    let all: usize = 8 + 4 * 16 + 8 + 8 + 8 + 16;
    let named = |room: usize| {
        let mut r = r.clone();
        let filler = RECORDS_END - 512 - room - 8;
        r.push(Record {
            tag: 900,
            class: 0,
            version: 1,
            data: vec![1; filler],
        });
        let mut b = slot_bytes(|_| ());
        r.write(&mut b)?;
        seal_slot(&mut b);
        let r = Records::read(&slot(&b)).unwrap();
        let data = &r.get(RECORD_FEATURES).unwrap().data;
        let uses = feature_uses(data).unwrap();
        assert!(uses.iter().all(|u| u.count() == u.bit().into()));
        Ok(uses
            .iter()
            .filter_map(|u| u.name().map(String::from))
            .collect::<Vec<_>>())
    };
    assert_eq!(named(all).unwrap(), ["pool", "raidz", "lz4", "encryption"]);
    assert_eq!(named(all - 8).unwrap(), ["pool", "raidz", "lz4"]);
    assert_eq!(named(all - 24).unwrap(), ["pool", "raidz"]);
    assert_eq!(named(all - 40).unwrap(), [""; 0]);
    assert_eq!(named(all - 48), Err(NoRoom));
}

#[test]
fn counting_a_feature_changes_nothing_else() {
    let one = set_feature_use(&[], 0, 128, Some(3)).unwrap();
    let mut later = one.clone();
    later[2] = 0xaa; // reserved bytes that a later version has filled
    later[5] = 0xbb;
    let two = set_feature_use(&later, 0, 129, Some(1)).unwrap();
    let up = set_feature_use(&two, 0, 128, Some(4)).unwrap();
    let uses = feature_uses(&up).unwrap();
    assert_eq!((uses[0].count(), uses[0].name()), (4, Some("lz4")));
    assert_eq!((up[2], up[5]), (0xaa, 0xbb));
    assert_eq!(set_feature_use(&up, 0, 129, None).unwrap().len(), one.len());
    // A name that is too long, or an entry that is cut off.
    later[3] = 25;
    assert!(feature_uses(&later).is_err());
    assert!(feature_uses(&two[..two.len() - 1]).is_err());
}

fn bits(list: &[u8]) -> [u8; 32] {
    let mut f = FeatureSet::default();
    list.iter().for_each(|&b| f.insert(b));
    f.0
}

pub(super) fn asked(b: &[u8; BLOCK], wish: Wish) -> Access {
    access(&slot(b), &KNOWN, wish).unwrap()
}

#[test]
fn unknown_compatible_feature_mounts() {
    let b = slot_bytes(|s| {
        s.set_compat(bits(&[0, 9, 255]));
    });
    assert_eq!(asked(&b, Wish::ReadWrite), Access::ReadWrite);
    let b = with_records(&[(700, 0, 1, b"x"), (2, 0, 9, b"later")], |_| ());
    assert_eq!(asked(&b, Wish::ReadWrite), Access::ReadWrite);
}

#[test]
fn unknown_ro_feature_mounts_read_only() {
    let b = slot_bytes(|s| {
        s.set_ro_compat(bits(&[200]));
    });
    for wish in [Wish::ReadWrite, Wish::ReadOnly, Wish::ReadOnlyLocal] {
        let Access::ReadOnly(why) = asked(&b, wish) else {
            panic!()
        };
        assert_eq!(why.len(), 1);
    }
    for (tag, version) in [(700, 1), (RECORD_GROWN, 2)] {
        let b = with_records(&[(tag, 1, version, b"x")], |_| ());
        let why = vec![Unknown::Record {
            tag,
            class: 1,
            version,
        }];
        assert_eq!(asked(&b, Wish::ReadWrite), Access::ReadOnly(why));
    }
}

#[test]
fn unknown_incompatible_feature_is_refused_by_name() {
    let mut uses = vec![0; 24];
    uses[1] = 77;
    uses[3] = 5;
    uses[16..21].copy_from_slice(b"magic");
    let b = with_records(&[(1, 0, 1, &uses)], |s| {
        s.set_incompat(bits(&[0, 77, 200]));
    });
    let magic = |name: Option<&str>| Unknown::Feature {
        class: Class::Incompat,
        bit: 77,
        name: name.map(String::from),
    };
    let Access::Refused(why) = asked(&b, Wish::ReadOnly) else {
        panic!()
    };
    assert_eq!((why.len(), &why[0]), (2, &magic(Some("magic"))));
    // The local one does not stop a boot reader. The other one does.
    assert_eq!(
        asked(&b, Wish::ReadOnlyLocal),
        Access::Refused(vec![magic(Some("magic"))])
    );
    // Records that are damaged do not hide the reason.
    let b = with_records(&[(1, 0, 1, &uses), (1, 0, 1, &uses)], |s| {
        s.set_incompat(bits(&[77]));
    });
    assert_eq!(
        asked(&b, Wish::ReadWrite),
        Access::Refused(vec![magic(None)])
    );
}

#[test]
fn unknown_local_feature_mounts_read_only_if_asked() {
    let b = slot_bytes(|s| {
        s.set_incompat(bits(&[128, 200]));
    });
    assert!(matches!(asked(&b, Wish::ReadWrite), Access::Refused(w) if w.len() == 1));
    assert!(matches!(asked(&b, Wish::ReadOnly), Access::Refused(_)));
    assert!(matches!(asked(&b, Wish::ReadOnlyLocal), Access::ReadOnly(w) if w.len() == 1));
}

#[test]
fn record_of_class_2_always_refuses() {
    for (tag, class, version) in [(700, 2, 1), (700, 3, 1), (RECORD_MEMBERS, 2, 2)] {
        let b = with_records(&[(tag, class, version, b"x")], |_| ());
        for wish in [Wish::ReadWrite, Wish::ReadOnly, Wish::ReadOnlyLocal] {
            let why = vec![Unknown::Record {
                tag,
                class,
                version,
            }];
            assert_eq!(asked(&b, wish), Access::Refused(why));
        }
    }
    // The class of a known record is known too.
    let b = with_records(&[(RECORD_MEMBERS, 0, 1, b"x")], |_| ());
    assert!(access(&slot(&b), &KNOWN, Wish::ReadWrite).is_err());
    // And 0 is no version, whatever the record is.
    let b = with_records(&[(900, 0, 0, b"x")], |_| ());
    assert!(access(&slot(&b), &KNOWN, Wish::ReadWrite).is_err());
}

#[test]
fn a_larger_slot_version_is_kept() {
    let old = with_records(&[(2, 0, 1, b"name")], |s| {
        s.set_slot_version(2).set_fixed_len(520).set_flags(1 << 9);
    });
    let mut old = old;
    old[400] = 0x5a;
    old[515] = 0x5b;
    seal_slot(&mut old);
    // The next commit of this version.
    let mut b = old;
    SlotMut::edit(&mut b).set_generation(19).set_used_blocks(7);
    let mut r = Records::read(&slot(&old)).unwrap();
    r.set(RECORD_NAME, b"other".to_vec());
    r.write(&mut b).unwrap();
    seal_slot(&mut b);
    let s = SlotRef::parse(&b, &UUID, 3).unwrap();
    assert_eq!(
        (s.slot_version(), s.fixed_len(), s.flags()),
        (2, 520, 1 << 9)
    );
    assert_eq!((b[400], b[515]), (0x5a, 0x5b));
    assert_eq!(Records::read(&s).unwrap().get(2).unwrap().data, b"other");
}

#[test]
fn features_can_be_listed_without_knowing_them() {
    let uses = set_feature_use(&[], 0, 128, Some(5)).unwrap();
    let uses = set_feature_use(&uses, 2, 33, Some(NOT_COUNTED)).unwrap();
    let b = with_records(&[(1, 0, 1, &uses)], |s| {
        s.set_incompat(bits(&[1, 128])).set_compat(bits(&[33]));
    });
    let list = used_features(&slot(&b), &KNOWN).unwrap();
    let short: Vec<_> = list
        .iter()
        .map(|u| (u.bit, u.local, u.name.as_deref(), u.count, u.known))
        .collect();
    assert_eq!(
        short,
        [
            (1, false, Some("raidz"), None, true),
            (128, true, Some("lz4"), Some(5), true),
            (33, false, None, None, false),
        ]
    );
}

/// Damage with a right CRC, as a faulty program or a later version leaves it,
/// in labels, slots, records and features.
#[test]
fn random_labels_and_slots() {
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    let mut random = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (x >> 11) as usize
    };
    let mut uses = Vec::new();
    for f in FEATURES {
        uses = set_feature_use(&uses, f.class as u8, f.bit, Some(3)).unwrap();
    }
    let mut good = slot_bytes(|_| ());
    let mut records = Records::default();
    records.set(RECORD_FEATURES, uses);
    let mut known = good;
    records.write(&mut known).unwrap();
    for (tag, class, len) in [(900, 0, 5), (901, 1, 0), (902, 2, 16)] {
        records.push(Record {
            tag,
            class,
            version: 1,
            data: vec![tag as u8; len],
        });
    }
    records.write(&mut good).unwrap();
    let end = 512 + 8 * 40;

    let (mut read, mut mounted, mut labels) = (0, 0, 0);
    for round in 0..20_000 {
        let label = round % 4 == 0;
        let mut b = match round % 4 {
            0 => label_bytes(),
            1 => good,
            _ => known,
        };
        for _ in 0..1 + random() % 3 {
            let at = match random() % 8 {
                0 => random() % BLOCK,
                1 => random() % 128,
                2 if !label => 48 + random() % 96,
                _ if label => random() % 104,
                _ => 512 + random() % (end - 512),
            };
            b[at] = match random() % 3 {
                0 => b[at] ^ (1 << (random() % 8)),
                1 => random() as u8,
                _ => [0, 0xff][random() % 2],
            };
        }
        if label {
            super::label::seal(&mut b);
            let Ok(l) = LabelRef::parse(&b, 16) else {
                continue;
            };
            labels += 1;
            let c = copy_label(&l, 48);
            assert!(LabelRef::parse(&c, 48).unwrap().same_as(&l));
            continue;
        }
        seal_slot(&mut b);
        let Ok(s) = SlotRef::parse(&b, &UUID, 2) else {
            continue;
        };
        let _ = (s.commit_id(), s.effective_trees_id());
        let _ = s.check_ranges_single(1 << (random() % 64));
        let _ = used_features(&s, &KNOWN);
        for wish in [Wish::ReadWrite, Wish::ReadOnly, Wish::ReadOnlyLocal] {
            if access(&s, &KNOWN, wish) == Ok(Access::ReadWrite) {
                mounted += 1;
                assert_eq!(wish, Wish::ReadWrite);
                // Nothing unknown may be written to, but for `compat`.
                let known = |class, set| {
                    let set = FeatureSet(set);
                    set.bits()
                        .all(|b| FEATURES.iter().any(|f| (f.class, f.bit) == (class, b)))
                };
                assert!(known(Class::Incompat, s.incompat()));
                assert!(known(Class::RoCompat, s.ro_compat()));
            }
        }
        let Ok(records) = Records::read(&s) else {
            continue;
        };
        read += 1;
        // Written again, every record is what it was, whatever it says.
        let mut again = b;
        records.write(&mut again).unwrap();
        seal_slot(&mut again);
        let again = SlotRef::parse(&again, &UUID, 2).unwrap();
        assert_eq!(Records::read(&again).unwrap(), records);
        if let Some(r) = records.get(RECORD_FEATURES) {
            let class = random() as u8 % 4;
            if let Ok(more) = set_feature_use(&r.data, class, random() as u8, Some(9)) {
                feature_uses(&more).unwrap();
            }
        }
    }
    let seen = [read, mounted, labels];
    assert!(seen.iter().all(|&n| n > 1_000), "{seen:?}");
}

/// An ordinary commit changes the count where it stands. The slot is the same as the
/// one that is made from its records.
#[test]
fn a_count_in_its_place_is_the_same_as_a_new_record() {
    let mut data = set_feature_use(&[], 0, 128, Some(3)).unwrap();
    data = set_feature_use(&data, 0, 129, Some(8)).unwrap();
    data[2] = 0xaa;
    let b = with_records(
        &[(900, 0, 7, b"before"), (1, 0, 1, &data), (901, 1, 1, b"z")],
        |_| (),
    );
    for (bit, n) in [(128, 0), (129, 1 << 40), (129, u64::MAX - 1)] {
        let mut place = b;
        assert!(put_count(&mut place, 0, bit, n));
        seal_slot(&mut place);
        let mut r = Records::read(&slot(&b)).unwrap();
        r.set(
            RECORD_FEATURES,
            set_feature_use(&data, 0, bit, Some(n)).unwrap(),
        );
        let mut new = b;
        r.write(&mut new).unwrap();
        seal_slot(&mut new);
        assert!(place == new, "{bit} {n}");
        let r = Walk::find(&slot(&place), RECORD_FEATURES).unwrap().unwrap();
        let u = find_use(r.data, 0, bit).unwrap().unwrap().1;
        assert_eq!(u.count(), n);
    }
    // Not there, or damaged: nothing changes.
    let mut same = b;
    assert!(!put_count(&mut same, 0, 130, 1) && !put_count(&mut same, 1, 128, 1));
    assert!(same == b);
    let twice = with_records(&[(1, 0, 1, &data), (1, 0, 1, &data)], |_| ());
    let mut same = twice;
    assert!(!put_count(&mut same, 0, 128, 1) && same == twice);
}
