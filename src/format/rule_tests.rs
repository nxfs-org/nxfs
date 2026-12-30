// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

// One test for each rule that no other test notices, and the line between
// "damaged" and "of a later version" (COMPATIBILITY 5, FORMAT 7.1).

use super::feature::*;
use super::item_tests::*;
use super::items::crypt::*;
use super::items::device::*;
use super::items::extent::*;
use super::items::file_extent::*;
use super::items::inode::FileType;
use super::items::names::*;
use super::items::root::*;
use super::items::subvol::*;
use super::items::*;
use super::node::Tree;
use super::ptr::*;
use super::records::*;
use super::registry::*;
use super::slot::*;
use super::slot_tests::{slot, slot_bytes, with_records};
use super::*;

const DAMAGED: Option<u64> = None;
const ROOTS: Tree = Tree::Plain(TREE_ROOT);

fn changed(good: Vec<u8>, off: usize, bytes: &[u8]) -> Vec<u8> {
    let mut v = good;
    v[off..off + bytes.len()].copy_from_slice(bytes);
    v
}

/// The unknown number, or `None` for damage.
#[track_caller]
fn refused<T>(r: Result<T>) -> Option<u64> {
    match r {
        Err(FormatError::Unsupported { number, .. }) => Some(number),
        Err(FormatError::Damaged(_)) => None,
        Ok(_) => panic!("accepted"),
    }
}

/// Where kinds begin at 1, a 0 is damage. All larger ones may come.
#[test]
fn kind_0_is_damage_and_a_later_kind_is_not() {
    let k = Key::new;
    let mut root = RootItemRef::blank();
    RootItemMut::over(&mut root)
        .unwrap()
        .set_tree(ptr(NODE_PLAIN));
    let places: [(Tree, Key, Vec<u8>, usize, u8); 8] = [
        (ROOTS, k(16, ROOT, 0), root, 21, 3),
        (
            Tree::Plain(TREE_EXTENT),
            k(5000, EXTENT, 1),
            node_extent(),
            24,
            4,
        ),
        (
            Tree::Plain(TREE_EXTENT),
            k(5000, EXTENT, 1),
            node_extent(),
            26,
            2,
        ),
        (Tree::Plain(TREE_GROUP), k(G, GROUP, G), group(), 16, 5),
        (
            Tree::Plain(TREE_DEVICE),
            k(G, CHUNK, G),
            chunk(PROFILE_SINGLE, 1, 0, CHUNK_DATA),
            0,
            6,
        ),
        (
            ROOTS,
            k(300, CRYPT_ROOT, 0),
            vec![1, 1, 0, 0, 0, 0, 0, 0],
            0,
            2,
        ),
        (CRYPT, k(0, CRYPT_META, 0), crypt_meta(), 0, 2),
        (CRYPT, k(0, CRYPT_META, 0), crypt_meta(), 16 + 21, 3),
    ];
    for (tree, key, good, off, first_unknown) in places {
        assert_eq!(check(&(tree, key, good.clone())), Ok(()), "{key:?}");
        let with = |n| refused(check(&(tree, key, changed(good.clone(), off, &[n]))));
        assert_eq!(with(0), DAMAGED, "{key:?} {off}");
        for n in [first_unknown, 255] {
            assert_eq!(with(n), Some(n.into()), "{key:?} {off}");
        }
    }
    // These begin at 0.
    for (off, first_unknown) in [(0, 4), (1, 2)] {
        let v = changed(written(100, 1), off, &[first_unknown]);
        let r = FileExtentRef::parse(&VOL, 0, &v);
        assert_eq!(refused(r), Some(first_unknown.into()));
    }
    let v = attribute(2, 3, &[1, 2, 3]);
    assert_eq!(
        refused(check(&(SUB, k(257, XATTR, 1), v))),
        Some(2),
        "kind of a value"
    );
}

fn crypt_meta() -> Vec<u8> {
    let mut v = CryptMetaRef::blank();
    CryptMetaMut::over(&mut v)
        .unwrap()
        .set_version(1)
        .set_next_ino(257)
        .set_tags(ptr(NODE_ENCRYPTED));
    v
}

#[test]
fn a_tag_tree_is_encrypted_or_not_there() {
    let with = |p| {
        let mut v = crypt_meta();
        CryptMetaMut::over(&mut v).unwrap().set_tags(p);
        CryptMetaRef::parse(&VOL, &v).map(|_| ())
    };
    assert_eq!(with(Ptr40::default()), Ok(()));
    assert_eq!(refused(with(ptr(NODE_PLAIN))), DAMAGED);
}

#[test]
fn a_key_slot_that_is_not_known_is_passed_over() {
    let good = key_slot(SLOT_PASSPHRASE);
    let with = |off, bytes: &[u8]| {
        let v = changed(good.clone(), off, bytes);
        KeySlotRef::parse(3, &v).map(|s| s.is_some())
    };
    assert_eq!(with(0, &[1]), Ok(true));
    // A later version or kind: nothing in it is judged but these two bytes.
    assert_eq!(with(0, &[2, 99]), Ok(false));
    assert_eq!(with(0, &[2, 2, 0]), Ok(false));
    assert_eq!(with(2, &[4]), Ok(false));
    assert_eq!(
        KeySlotRef::parse(3, &[1, 0, 4]).map(|s| s.is_some()),
        Ok(false)
    );
    for (off, bytes) in [
        (0, &[0][..]),      // version
        (1, &[3]),          // index
        (2, &[0]),          // kind
        (4, &[103]),        // fixed_len
        (4, &[105]),        // fixed_len and the length of the item
        (6, &[43]),         // params_len
        (4, &[106, 0, 42]), // parameters of a passphrase
    ] {
        assert_eq!(refused(with(off, bytes)), DAMAGED, "{off} {bytes:?}");
    }
    assert!(KeySlotRef::parse(0, &good).is_err() && KeySlotRef::parse(9, &good).is_err());
    assert!(KeySlotRef::parse(3, &[1, 2]).is_err());
    // As long as an item can be, and not longer.
    let long = |len: usize| {
        let mut v = key_slot(SLOT_KEY_FILE);
        let more = (len - KeySlotRef::LEN) as u16;
        KeySlotMut::over(&mut v).unwrap().set_params_len(more);
        v.resize(len, 0);
        KeySlotRef::parse(3, &v).map(|s| s.is_some())
    };
    assert_eq!(long(MAX_ITEM), Ok(true));
    assert_eq!(refused(long(MAX_ITEM + 1)), DAMAGED);
    // The header too.
    let header = |len| CryptHeaderRef::parse(&changed(vec![0; len], 0, &[1, 1])).is_ok();
    assert!(header(MAX_ITEM) && !header(MAX_ITEM + 1));

    let key = Key::new(255, CRYPT_ROOT, 3);
    assert_eq!(refused(check(&(ROOTS, key, good.clone()))), DAMAGED);
}

/// The two tables of FORMAT 7.1.
#[test]
fn places_that_tell_the_state_must_agree() {
    let none = Ptr40::default();
    let (plain, closed) = (ptr(NODE_PLAIN), ptr(NODE_ENCRYPTED));
    let begun = Cursor {
        key: Key::new(257, INODE, 0),
        level: 2,
        index: 3,
    };
    let lines = [
        (plain, 0, STATE_LIVING, 0, State::Living, false),
        (
            plain,
            SUBVOL_DELETED,
            STATE_DELETED,
            0,
            State::Deleted,
            false,
        ),
        (
            none,
            SUBVOL_DELETED,
            STATE_DELETED,
            0,
            State::Deleted,
            false,
        ),
        (
            plain,
            SUBVOL_RECEIVING,
            STATE_RECEIVING,
            0,
            State::Receiving,
            false,
        ),
        (
            closed,
            SUBVOL_ENCRYPTED,
            STATE_LIVING,
            300,
            State::Living,
            true,
        ),
        (
            none,
            SUBVOL_ENCRYPTED | SUBVOL_DELETED,
            STATE_DELETED,
            300,
            State::Deleted,
            true,
        ),
    ];
    let item = |tree, flags, state, owner, cursor| {
        let mut v = new_subvol(b"x").unwrap();
        SubvolMut::over(&mut v)
            .unwrap()
            .set_tree(tree)
            .set_birth(3)
            .set_flags(flags)
            .set_state(state)
            .set_crypt_root(owner)
            .set_cursor(cursor);
        v
    };
    let status = |vol: &Volume, v: &[u8]| SubvolRef::parse(v).unwrap().status(vol, 300);
    // Every combination of the four places: right are these lines only.
    let mut right = 0;
    for tree in [none, plain, closed] {
        for flags in 0..64 {
            for state in [STATE_LIVING, STATE_DELETED, STATE_RECEIVING, 7] {
                for owner in [0, 300, 301, 5] {
                    let v = item(tree, flags, state, owner, Cursor::BEGIN);
                    // The other three flags say nothing here.
                    let asked = flags & (SUBVOL_DELETED | SUBVOL_RECEIVING | SUBVOL_ENCRYPTED);
                    let want = lines
                        .iter()
                        .find(|l| (l.0, l.1, l.2, l.3) == (tree, asked, state, owner))
                        .map(|l| Status {
                            state: l.4,
                            encrypted: l.5,
                        });
                    let got = status(&VOL, &v);
                    assert_eq!(got.ok(), want, "{tree:?} {flags} {state} {owner}");
                    right += u32::from(want.is_some());
                    // A later version may take the keys of another subvolume.
                    // Everything else is damage there too.
                    let foreign = owner == 301
                        && lines
                            .iter()
                            .any(|l| l.5 && (l.0, l.1, l.2) == (tree, asked, state));
                    if want.is_none() {
                        let n = refused(status(&LATER, &v));
                        assert_eq!(n, foreign.then_some(301), "{tree:?} {flags} {state}");
                    }
                }
            }
        }
    }
    assert_eq!(right, 6 * 8);
    // Only of a living one the cursor must be at the beginning.
    for (tree, flags, state, owner, what, _) in lines {
        let v = item(tree, flags, state, owner, begun);
        assert_eq!(status(&VOL, &v).is_ok(), what != State::Living);
        assert_eq!(SubvolRef::parse(&v).unwrap().cursor(), begun);
    }
    // One wrong bit never leads from one line to another.
    for (tree, flags, state, owner, ..) in lines {
        let good = item(tree, flags, state, owner, Cursor::BEGIN);
        let was = status(&VOL, &good).unwrap();
        for bit in 0..SubvolRef::LEN * 8 {
            let mut v = good.clone();
            v[bit / 8] ^= 1 << (bit % 8);
            if let Ok(s) = SubvolRef::parse(&v).and_then(|s| s.status(&VOL, 300)) {
                assert_eq!(s, was, "bit {bit}");
            }
        }
    }
    // The pointer of a root is asked too.
    let mut p = plain;
    p.0.block = VOL.end_block;
    let v = item(p, 0, STATE_LIVING, 0, Cursor::BEGIN);
    assert_eq!(refused(status(&VOL, &v)), DAMAGED);
    // But an item whose places do not agree still leads to a tree.
    let key = Key::new(300, SUBVOL, 0);
    assert_eq!(check(&(ROOTS, key, v)), Ok(()));
}

#[test]
fn a_plain_root_can_be_read_although_the_places_do_not_agree() {
    let with = |change: &dyn Fn(&mut SubvolMut<'_>)| {
        let mut v = plain_subvol();
        change(&mut SubvolMut::over(&mut v).unwrap());
        SubvolRef::parse(&v).unwrap().is_still_readable(&VOL)
    };
    assert!(with(&|_| ()));
    assert!(with(&|s| {
        s.set_flags(u32::MAX).set_crypt_root(5);
    }));
    assert!(!with(&|s| {
        s.set_state(STATE_DELETED);
    }));
    assert!(!with(&|s| {
        s.set_state(1);
    }));
    assert!(!with(&|s| {
        s.set_tree(Ptr40::default());
    }));
    assert!(!with(&|s| {
        s.set_tree(ptr(NODE_ENCRYPTED));
    }));
    for bad in [63, VOL.end_block] {
        let mut p = ptr(NODE_PLAIN);
        p.0.block = bad;
        assert!(!with(&|s| {
            s.set_tree(p);
        }));
    }
    for cursor in [
        (Key::new(1, 0, 0), 0, 0),
        (Key::FIRST, 1, 0),
        (Key::FIRST, 0, 1),
    ] {
        assert!(!with(&|s| {
            s.set_cursor(Cursor {
                key: cursor.0,
                level: cursor.1,
                index: cursor.2,
            });
        }));
    }
}

#[test]
fn odd_fields_of_a_subvolume() {
    let odd = |v: Vec<u8>, change: &dyn Fn(&mut SubvolMut<'_>)| {
        let mut v = v;
        change(&mut SubvolMut::over(&mut v).unwrap());
        SubvolRef::parse(&v).unwrap().odd_field(&VOL)
    };
    let snapshot = |last, parent| {
        odd(plain_subvol(), &|s| {
            s.set_last_snapshot(last).set_parent(parent);
        })
    };
    // Its number of birth is 3, that of the commit 9.
    let wrong = Some("subvolume: last snapshot");
    assert_eq!((snapshot(0, 0), snapshot(0, 256)), (None, wrong));
    assert_eq!((snapshot(3, 0), snapshot(3, 256)), (None, None));
    assert_eq!((snapshot(9, 256), snapshot(10, 256)), (None, wrong));
    assert_eq!((snapshot(2, 0), snapshot(2, 256)), (wrong, wrong));

    let pending = |ino| {
        odd(plain_subvol(), &|s| {
            s.set_pending_ino(ino);
        })
    };
    assert_eq!((pending(0), pending(257)), (None, None));
    assert_eq!(pending(255), Some("subvolume: inode with unfinished work"));

    let basic = |v| {
        odd(v, &|s| {
            let flags = s.as_ref().flags();
            s.set_flags(flags | SUBVOL_BASIC);
        })
    };
    assert_eq!(basic(plain_subvol()), None);
    let wrong = Some("subvolume: encrypted, but for small readers");
    assert_eq!(basic(encrypted_subvol()), wrong);
    // It can be used all the same: repair takes the flag away.
    let v = changed(
        encrypted_subvol(),
        84,
        &(SUBVOL_ENCRYPTED | SUBVOL_BASIC).to_le_bytes(),
    );
    assert!(SubvolRef::parse(&v).unwrap().status(&VOL, 300).is_ok());
}

/// What an item says about the inside of a subvolume goes when it is written as an
/// encrypted one, and stays in a plain one.
#[test]
fn an_encrypted_subvolume_shows_nothing_of_its_inside() {
    for state in [State::Living, State::Deleted, State::Receiving] {
        for encrypted in [true, false] {
            let mut v = plain_subvol();
            SubvolMut::over(&mut v)
                .unwrap()
                .set_next_ino(400)
                .set_pending_ino(300)
                .set_dir_hash_key([7; 16]);
            Status { state, encrypted }.write(&mut v, 300).unwrap();
            let s = SubvolRef::parse(&v).unwrap();
            let shown = (s.next_ino(), s.pending_ino(), s.dir_hash_key());
            let right = match encrypted {
                true => (0, 0, [0; 16]),
                false => (400, 300, [7; 16]),
            };
            assert_eq!(shown, right, "{state:?}");
        }
    }
}

/// Blocks 0 – 63 belong to labels and rings, and nothing goes over the border
/// of a group (FORMAT 1 and 7.2).
#[test]
fn blocks_of_an_item_lie_in_one_group_of_the_data_region() {
    let small = Volume {
        group_blocks: 1 << 15,
        ..VOL
    };
    let border = 1 << 15;
    let extent = |vol: &Volume, start, len| {
        let v = data_extent(OWNER_DATA);
        check_item(
            vol,
            Tree::Plain(TREE_EXTENT),
            Key::new(start, EXTENT, len),
            &v,
        )
        .is_ok()
    };
    assert!(!extent(&VOL, 63, 1) && extent(&VOL, 64, 1));
    assert!(extent(&small, border - 2, 2) && extent(&small, border, 2));
    assert!(!extent(&small, border - 2, 3) && extent(&VOL, border - 2, 3));
    let mapping =
        |vol: &Volume, first, blocks| FileExtentRef::parse(vol, 0, &written(first, blocks)).is_ok();
    assert!(!mapping(&VOL, 63, 1) && mapping(&VOL, 64, 1));
    assert!(mapping(&small, border - 2, 2) && !mapping(&small, border - 2, 3));
    let run = |vol: &Volume, first, blocks| {
        let v = attribute(VALUE_IN_EXTENTS, 9000, &runs(&[(first, blocks)]));
        check_item(vol, SUB, Key::new(257, XATTR, 1), &v).is_ok()
    };
    assert!(!run(&VOL, 63, 1) && run(&VOL, 64, 1));
    assert!(run(&small, border - 2, 2) && !run(&small, border - 1, 2));
    let bitmaps = |start| {
        let mut v = group();
        GroupMut::over(&mut v)
            .unwrap()
            .set_valid(1)
            .set_written(1)
            .set_bitmap_start(start);
        let key = Key::new(border, GROUP, border);
        check_item(&small, Tree::Plain(TREE_GROUP), key, &v).is_ok()
    };
    assert!(!bitmaps(63) && bitmaps(64) && bitmaps(border - 2) && !bitmaps(border - 1));

    let root = |block| {
        let mut p = ptr(NODE_PLAIN);
        p.0.block = block;
        let mut v = RootItemRef::blank();
        RootItemMut::over(&mut v).unwrap().set_tree(p);
        RootItemRef::parse(&VOL, &v).is_ok()
    };
    // Block 0: no tree.
    assert!(root(0) && !root(1) && !root(63) && root(64));
    assert!(root(VOL.end_block - 1) && !root(VOL.end_block));
}

#[test]
fn places_in_the_group_and_the_device_tree() {
    // The last group ends with the volume.
    let vol = Volume {
        end_block: 2 * G + 1000,
        ..VOL
    };
    let tree = Tree::Plain(TREE_GROUP);
    let group = |len| check_item(&vol, tree, Key::new(2 * G, GROUP, len), &group()).is_ok();
    assert!(group(1000) && !group(1001));

    // A size of groups that no label has must not make a shift too long.
    for group_blocks in [0, 1, u32::MAX] {
        let odd = Volume {
            group_blocks,
            ..VOL
        };
        for (tree, key, v) in good() {
            let _ = check_item(&odd, tree, key, &v);
        }
    }

    let tree = Tree::Plain(TREE_DEVICE);
    let stripe = |v: Vec<u8>, len, first: u64| {
        let v = changed(v, 8 + 2, &first.to_le_bytes());
        check(&(tree, Key::new(G, CHUNK, len), v)).is_ok()
    };
    let end = MAX_TOTAL_BLOCKS - TAIL_BLOCKS;
    let single = || chunk(PROFILE_SINGLE, 1, 0, CHUNK_DATA);
    assert!(!stripe(single(), 200, 63) && stripe(single(), 200, 64));
    assert!(stripe(single(), 200, end - 200) && !stripe(single(), 200, end - 199));
    assert!(!stripe(single(), 200, u64::MAX) && !stripe(single(), 200, 0));
    // Two columns: each is half as long as the chunk.
    let raid = || chunk(PROFILE_RAIDZ1, 3, 1, CHUNK_DATA);
    assert!(stripe(raid(), 200, end - 100) && !stripe(raid(), 200, end - 99));

    let moved = |object, change: &dyn Fn(&mut MigrateMut<'_>)| {
        let mut v = MigrateRef::blank();
        let mut m = MigrateMut::over(&mut v).unwrap();
        m.set_to(1).set_to_block(64).set_cursor(object);
        change(&mut m);
        check(&(tree, Key::new(object, MIGRATE, 0), v)).is_ok()
    };
    assert!(moved(G, &|_| ()) && moved(3 * G, &|_| ()));
    assert!(!moved(0, &|_| ()) && !moved(G + 1, &|_| ()) && !moved(VOL.end_block, &|_| ()));
    for (cursor, right) in [(G - 1, false), (2 * G, true), (2 * G + 1, false)] {
        assert_eq!(
            moved(G, &|m| {
                m.set_cursor(cursor);
            }),
            right
        );
    }
    assert!(!moved(G, &|m| {
        m.set_from(END_DEVICE);
    }));
    assert!(!moved(G, &|m| {
        m.set_to(END_DEVICE);
    }));
    assert!(!moved(G, &|m| {
        m.set_to_block(63);
    }));
    assert!(!moved(G, &|m| {
        m.set_to_block(u64::MAX - 10);
    }));

    let gone = |id: u64| {
        let mut v = GoneRef::blank();
        GoneMut::over(&mut v).unwrap().set_device_uuid([3; 16]);
        check(&(tree, GoneRef::key(&[3; 16], id), v)).is_ok()
    };
    assert!(gone(65_534) && !gone(65_535));
}

#[test]
fn small_rules_of_the_items() {
    let default = |n: u64| default_subvol(&n.to_le_bytes()).is_ok();
    assert!(default(256) && !default(255) && !default(END_SUBVOL));

    // The checksum tree is a plain one; a later tree may be of either kind.
    let root = |object, kind| {
        let mut v = RootItemRef::blank();
        RootItemMut::over(&mut v).unwrap().set_tree(ptr(kind));
        check(&(ROOTS, Key::new(object, ROOT, 0), v)).is_ok()
    };
    assert!(root(TREE_CHECKSUM, NODE_PLAIN) && !root(TREE_CHECKSUM, NODE_ENCRYPTED));
    assert!(root(16, NODE_PLAIN) && root(16, NODE_ENCRYPTED));

    let extref = |parent| {
        let mut v = Vec::new();
        let r = ExtRef {
            parent,
            index: 9,
            name: b"b",
        };
        r.append_to(&mut v);
        ExtRefs::parse(&v).is_ok()
    };
    assert!(extref(256) && !extref(255) && !extref(END_INODE));
    let folder = |inode| {
        let i = DirIndex {
            inode,
            kind: FileType::Folder,
            name: b"b",
        };
        DirIndex::parse(&i.to_bytes()).is_ok()
    };
    assert!(folder(256) && !folder(255) && !folder(END_INODE));

    // Names of attributes have any bytes but NUL.
    for (byte, right) in [(b'/', true), (0xff, true), (0, false)] {
        let mut v = attribute(VALUE_INLINE, 1, &[1]);
        v[2] = byte;
        assert_eq!(xattr::Attributes::parse(&v).is_ok(), right);
    }
    let mut empty = vec![0];
    xattr::Attribute {
        name: b"",
        kind: VALUE_INLINE,
        value_len: 0,
        stored: b"",
    }
    .append_to(&mut empty);
    assert!(xattr::Attributes::parse(&empty).is_err());

    // The fixed part of a file extent: not shorter, not behind the item, and
    // the item not longer than an item can be.
    let fixed = |n: u16| {
        let v = changed(written(100, 1), 2, &n.to_le_bytes());
        FileExtentRef::parse(&VOL, 0, &v).is_ok()
    };
    assert!(!fixed(47) && fixed(48) && !fixed(49));
    let mut v = new_inline(&[1; FileExtentRef::MAX_INLINE], 9).unwrap();
    v.push(1);
    let len = v.len() as u64 - 48;
    let v = changed(v, 32, &len.to_le_bytes());
    assert!(FileExtentRef::parse(&VOL, 0, &v).is_err());

    // Another name, with all that a later version has put before it.
    let mut v = changed(plain_subvol(), 104, &[184]);
    v.splice(176..176, *b"later on");
    let s = SubvolRef::parse(&v).unwrap();
    assert_eq!(s.name(), b"home");
    let w = s.renamed(b"other").unwrap();
    let t = SubvolRef::parse(&w).unwrap();
    assert_eq!((t.name(), &w[176..184]), (&b"other"[..], &b"later on"[..]));
    assert_eq!((&w[..106], &w[107..176]), (&v[..106], &v[107..176]));
    assert!(s.renamed(b"a/b").is_none());
}

/// Each rule for a good slot has its own message, and the CRC is right.
#[test]
fn a_slot_begins_with_its_magic() {
    let b = slot_bytes(|s| {
        s.set_magic(*b"NXFSSLOX");
    });
    let r = SlotRef::parse(&b, &[7; 16], 2).map(|_| ());
    assert_eq!(r, Err(FormatError::Damaged("slot: magic")));
}

#[test]
fn a_wrong_time_does_not_cost_the_newest_commit() {
    let b = slot_bytes(|s| {
        s.set_commit_nanos(1_000_000_000);
    });
    slot(&b).check_ranges_single(10_000).unwrap();
    assert_eq!(slot(&b).odd_field(), Some("slot: time of the commit"));
    let b = slot_bytes(|s| {
        s.set_commit_nanos(999_999_999);
    });
    assert_eq!(slot(&b).odd_field(), None);
    // Numbers that only a pool can have do not overflow.
    let b = slot_bytes(|s| {
        s.set_used_blocks(u64::MAX)
            .set_nodes([1, u64::MAX, 1, 0, 0, 0])
            .set_extent_items(u64::MAX);
    });
    slot(&b).check_ranges(u64::MAX, |_| true).unwrap();
}

#[test]
fn versions_of_records() {
    let b = with_records(&[(RECORD_MEMBERS, 2, 0, b"x")], |_| ());
    let r = access(&slot(&b), &KNOWN, Wish::ReadWrite);
    assert_eq!(r, Err(crate::error::NxfsError::Corrupted));
    // New contents have the version that this program writes.
    let b = with_records(&[(RECORD_NAME, 0, 9, b"later")], |_| ());
    let mut r = Records::read(&slot(&b)).unwrap();
    r.set(RECORD_NAME, b"mine".to_vec());
    let r = r.get(RECORD_NAME).unwrap();
    assert_eq!((r.version, &r.data[..]), (1, &b"mine"[..]));

    // Records never go over the fixed part of a slot.
    for fixed_len in [0, 504, 516, 4096] {
        let mut b = slot_bytes(|s| {
            s.set_fixed_len(fixed_len);
        });
        let was = b;
        assert_eq!(Records::default().write(&mut b), Err(NoRoom));
        assert_eq!(b, was);
    }
    // The name of a feature has a longest length.
    let entry = |n: u8| {
        let mut v = vec![b'a'; 16 + usize::from(n).next_multiple_of(8)];
        v[..16].fill(0);
        v[3] = n;
        feature_uses(&v).is_ok()
    };
    assert!(entry(24) && !entry(25));
}
