// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

// Items: what is right in itself, and what stays when one is changed
// (COMPATIBILITY 4 and 5, REPAIR 3 and its tests 15, 17, 18).

use super::fields::Time;
use super::items::crypt::*;
use super::items::device::*;
use super::items::extent::*;
use super::items::file_extent::*;
use super::items::inode::*;
use super::items::names::*;
use super::items::root::*;
use super::items::subvol::*;
use super::items::window::*;
use super::items::xattr::*;
use super::items::*;
use super::node::Tree;
use super::ptr::*;
use super::registry::*;
use super::*;

pub(super) const VOL: Volume = Volume {
    generation: 9,
    end_block: 1 << 24,
    group_blocks: MAX_GROUP_BLOCKS,
    later: false,
};
pub(super) const LATER: Volume = Volume { later: true, ..VOL };
pub(super) const G: u64 = MAX_GROUP_BLOCKS as u64;
pub(super) const SUB: Tree = Tree::Plain(300);
pub(super) const CRYPT: Tree = Tree::Encrypted(300);

pub(super) type Item = (Tree, Key, Vec<u8>);

pub(super) fn ptr(kind: u8) -> Ptr40 {
    Ptr40(TreePtr {
        block: 5000,
        generation: 8,
        crc: 1,
        level: 1,
        kind,
        fill: 0,
        tag: [if kind == NODE_ENCRYPTED { 7 } else { 0 }; 16],
    })
}

pub(super) fn plain_subvol() -> Vec<u8> {
    let mut v = new_subvol(b"home").unwrap();
    SubvolMut::over(&mut v)
        .unwrap()
        .set_tree(ptr(NODE_PLAIN))
        .set_birth(3)
        .set_next_ino(257);
    v
}

pub(super) fn encrypted_subvol() -> Vec<u8> {
    let mut v = new_subvol(b"secret").unwrap();
    SubvolMut::over(&mut v)
        .unwrap()
        .set_tree(ptr(NODE_ENCRYPTED))
        .set_birth(3)
        .set_flags(SUBVOL_ENCRYPTED)
        .set_crypt_root(300);
    v
}

pub(super) fn node_extent() -> Vec<u8> {
    let mut v = ExtentRef::blank();
    ExtentMut::over(&mut v)
        .unwrap()
        .set_references(1)
        .set_generation(8)
        .set_flags(EXTENT_IS_NODE)
        .set_crc(5)
        .set_owner_kind(OWNER_NODE)
        .set_crc_kind(CRC_KIND_CRC32C)
        .set_owner(300);
    v
}

pub(super) fn data_extent(kind: u8) -> Vec<u8> {
    let mut v = ExtentRef::blank();
    let mut e = ExtentMut::over(&mut v).unwrap();
    e.set_references(2)
        .set_generation(8)
        .set_flags(EXTENT_OF_DATA)
        .set_owner_kind(kind)
        .set_owner(300);
    if kind == OWNER_DATA {
        e.set_inode(257).set_file_offset(8192);
    }
    v
}

pub(super) fn group() -> Vec<u8> {
    let mut v = GroupRef::blank();
    GroupMut::over(&mut v)
        .unwrap()
        .set_used(100)
        .set_bitmap_start(G + 10)
        .set_kind(GROUP_MIXED)
        .set_valid(3)
        .set_written(1);
    v
}

pub(super) fn regular() -> Vec<u8> {
    let mut v = InodeRef::blank();
    let t = Time {
        seconds: -1,
        nanos: 999_999_999,
    };
    InodeMut::over(&mut v)
        .unwrap()
        .set_created_generation(3)
        .set_changed_generation(4)
        .set_size(5000)
        .set_mapped_blocks(2)
        .set_mode(0o100_644)
        .set_links(1)
        .set_mtime(t);
    v
}

pub(super) fn written(first: u64, blocks: u64) -> Vec<u8> {
    let mut v = new_file_extent();
    FileExtentMut::over(&mut v)
        .unwrap()
        .set_first_block(first)
        .set_blocks(blocks)
        .set_length(blocks * 4096)
        .set_generation(8);
    v
}

pub(super) fn chunk(profile: u8, width: u8, parity: u8, flags: u8) -> Vec<u8> {
    let mut v = ChunkRef::blank();
    ChunkMut::over(&mut v)
        .unwrap()
        .set_profile(profile)
        .set_width(width)
        .set_parity(parity)
        .set_flags(flags);
    for i in 0..width {
        v.extend(u16::from(i).to_le_bytes());
        v.extend(64u64.to_le_bytes());
    }
    v
}

pub(super) fn attribute(kind: u8, value_len: u32, stored: &[u8]) -> Vec<u8> {
    let mut v = vec![0];
    let a = Attribute {
        name: b"user.x",
        kind,
        value_len,
        stored,
    };
    a.append_to(&mut v);
    v
}

pub(super) fn runs(list: &[(u64, u64)]) -> Vec<u8> {
    let mut v = Vec::new();
    Runs::append_to(8, list, &mut v);
    v
}

pub(super) fn key_slot(kind: u8) -> Vec<u8> {
    let mut v = KeySlotRef::blank();
    let params = if kind == SLOT_PASSPHRASE { 44 } else { 0 };
    KeySlotMut::over(&mut v)
        .unwrap()
        .set_version(1)
        .set_index(2)
        .set_kind(kind)
        .set_fixed_len(104)
        .set_params_len(params);
    v.resize(v.len() + usize::from(params), 1);
    v
}

pub(super) const NAME: Ref<'static> = Ref {
    index: 2,
    name: b"a file",
};

pub(super) fn entry(kind: FileType) -> Named<'static> {
    Named {
        inode: 258,
        kind,
        index: NAME.index,
        name: NAME.name,
    }
}

/// One good item or more of every type.
pub(super) fn good() -> Vec<Item> {
    let root = Tree::Plain(TREE_ROOT);
    let device = Tree::Plain(TREE_DEVICE);
    let list = |flag: Option<u8>, add: &dyn Fn(&mut Vec<u8>)| {
        let mut v: Vec<u8> = flag.into_iter().collect();
        add(&mut v);
        v
    };
    let mut root_item = RootItemRef::blank();
    RootItemMut::over(&mut root_item)
        .unwrap()
        .set_tree(ptr(NODE_PLAIN));
    let mut received = ReceivedRef::blank();
    received[16] = 4;
    let mut salvage = SalvageRef::blank();
    SalvageMut::over(&mut salvage)
        .unwrap()
        .set_new_tree(ptr(NODE_PLAIN));
    let mut meta = CryptMetaRef::blank();
    CryptMetaMut::over(&mut meta)
        .unwrap()
        .set_version(1)
        .set_next_ino(257)
        .set_tags(ptr(NODE_ENCRYPTED));
    let mut moved = MigrateRef::blank();
    MigrateMut::over(&mut moved)
        .unwrap()
        .set_to(1)
        .set_to_block(64)
        .set_cursor(G + 5);
    let mut gone = GoneRef::blank();
    GoneMut::over(&mut gone).unwrap().set_device_uuid([3; 16]);
    let raidz = chunk(PROFILE_RAIDZ2, 5, 2, CHUNK_DATA);

    let k = Key::new;
    vec![
        (root, k(4, ROOT, 0), root_item.clone()),
        (root, k(16, ROOT, 0), root_item),
        (root, k(300, SUBVOL, 0), plain_subvol()),
        (root, k(300, SUBVOL, 0), encrypted_subvol()),
        (root, k(0, DEFAULT_SUBVOL, 0), 256u64.to_le_bytes().to_vec()),
        (root, k(300, RECEIVED, 0), received),
        (root, k(300, CRYPT_ROOT, 0), vec![1, 1, 0, 0, 0, 0, 0, 0]),
        (root, k(300, CRYPT_ROOT, 3), key_slot(SLOT_PASSPHRASE)),
        (root, k(300, CRYPT_ROOT, 3), key_slot(SLOT_RECOVERY)),
        (root, k(300, SALVAGE, 0), salvage),
        (Tree::Plain(TREE_EXTENT), k(5000, EXTENT, 1), node_extent()),
        (
            Tree::Plain(TREE_EXTENT),
            k(5000, EXTENT, 4096),
            data_extent(OWNER_DATA),
        ),
        (
            Tree::Plain(TREE_EXTENT),
            k(5000, EXTENT, 7),
            data_extent(OWNER_ENCRYPTED_DATA),
        ),
        (Tree::Plain(TREE_GROUP), k(G, GROUP, G), group()),
        (
            Tree::Plain(TREE_CHECKSUM),
            k(512, CSUM, 0),
            Checksums::build(512, |b| (b % 3 == 0).then_some([b as u8; 4])).unwrap(),
        ),
        (
            Tree::Tags(300),
            k(64, CRYPT_TAG, 0),
            Tags::build(64, |b| (b != 70).then_some([b as u8; 16])).unwrap(),
        ),
        (device, k(G, CHUNK, G), chunk(PROFILE_MIRROR2, 2, 0, 6)),
        (device, k(2 * G, CHUNK, 3 * 1000), raidz),
        (device, k(G, MIGRATE, 0), moved),
        (device, GoneRef::key(&[3; 16], 7), gone),
        (SUB, k(257, INODE, 0), regular()),
        (
            SUB,
            k(257, INODE_REF, 256),
            list(None, &|v| NAME.append_to(v)),
        ),
        (
            SUB,
            k(257, INODE_EXTREF, 77),
            list(None, &|v| {
                let e = ExtRef {
                    parent: 256,
                    index: 9,
                    name: b"b",
                };
                e.append_to(v);
            }),
        ),
        (
            SUB,
            k(256, DIR_HASH, 77),
            list(Some(0), &|v| entry(FileType::Regular).append_to(v)),
        ),
        (
            SUB,
            k(256, DIR_INDEX, 2),
            DirIndex {
                inode: 257,
                kind: FileType::Folder,
                name: b"sub",
            }
            .to_bytes(),
        ),
        (SUB, k(257, EXTENT_DATA, 4096), written(7000, 2)),
        (
            SUB,
            k(257, EXTENT_DATA, 0),
            new_inline(b"hello", 8).unwrap(),
        ),
        (
            SUB,
            k(257, XATTR, 5),
            attribute(VALUE_INLINE, 3, &[1, 2, 3]),
        ),
        (
            SUB,
            k(257, XATTR, 5),
            attribute(VALUE_IN_EXTENTS, 9000, &runs(&[(80, 1), (90, 2)])),
        ),
        (SUB, k(0, PENDING, 257), vec![]),
        (CRYPT, k(0, CRYPT_META, 0), meta),
        (CRYPT, k(257, INODE, 0), regular()),
    ]
}

pub(super) fn check(item: &Item) -> Result<()> {
    check_item(&VOL, item.0, item.1, &item.2)
}

pub(super) fn is_damaged(r: Result<()>) -> bool {
    matches!(r, Err(FormatError::Damaged(_)))
}

pub(super) fn unsupported(r: Result<()>) -> Option<(&'static str, u64)> {
    match r {
        Err(FormatError::Unsupported { what, number }) => Some((what, number)),
        _ => None,
    }
}

#[test]
fn every_type_has_a_good_example() {
    let mut types: Vec<u8> = good().iter().map(|i| i.1.ty).collect();
    types.sort_unstable();
    types.dedup();
    let all: Vec<u8> = ITEM_TYPES.iter().map(|t| t.0).collect();
    assert_eq!(types, all);
    for item in good() {
        assert_eq!(check(&item), Ok(()), "{:?}", item.1);
    }
}

/// Types of which a later version can make a longer one, because nothing
/// depends on their exact length (COMPATIBILITY 4, rule 1).
pub(super) fn may_grow(item: &Item) -> bool {
    match item.1.ty {
        ROOT | DEFAULT_SUBVOL | RECEIVED | SALVAGE | GROUP | INODE | PENDING | CRYPT_META => true,
        CRYPT_ROOT => item.1.offset == 0,
        // These say themselves how long they are; the last one is not inline.
        SUBVOL | EXTENT_DATA => false,
        _ => false,
    }
}

#[test]
fn a_longer_item_is_read_and_a_shorter_one_is_damage() {
    for item in good() {
        let (tree, key, value) = item.clone();
        let mut longer = value.clone();
        longer.extend([0xee; 30]);
        let r = check(&(tree, key, longer));
        let says_its_length =
            matches!(key.ty, SUBVOL | EXTENT_DATA) || key.ty == CRYPT_ROOT && key.offset > 0;
        if may_grow(&item) {
            assert_eq!(r, Ok(()), "{key:?}");
        } else if !says_its_length {
            assert!(is_damaged(r), "{key:?}");
        }
        if key.ty == PENDING {
            continue;
        }
        for len in 0..value.len() {
            let r = check(&(tree, key, value[..len].to_vec()));
            // (A list that ends between two entries, or an empty chain.)
            let whole = matches!(key.ty, DIR_HASH | XATTR) && len == 1;
            assert_eq!(is_damaged(r), !whole, "{key:?} {len} {r:?}");
        }
    }
}

/// `fixed_len` larger than this version knows: the variable part is found, and
/// what lies between stays when the item is changed.
#[test]
fn a_longer_fixed_part_is_passed_over_and_kept() {
    let mut v = plain_subvol();
    let name = v.split_off(176);
    v.extend(b"a later field");
    let fixed = v.len() as u16;
    v.extend(name);
    SubvolMut::over(&mut v).unwrap().set_fixed_len(fixed);
    let s = SubvolRef::parse(&v).unwrap();
    assert_eq!(s.name(), b"home");
    let new = s.renamed(b"other").unwrap();
    let n = SubvolRef::parse(&new).unwrap();
    assert_eq!((n.name(), n.fixed_len()), (&b"other"[..], fixed));
    assert_eq!(&new[176..189], b"a later field");
    assert_eq!(new[..106], v[..106]);

    // Every name still fits into the longest fixed part, and no more.
    let mut v = SubvolRef::blank();
    v.resize(1712, 0);
    SubvolMut::over(&mut v).unwrap().set_fixed_len(1712);
    let long = SubvolRef::parse(&v).unwrap().renamed(&[b'x'; 255]).unwrap();
    assert_eq!(long.len(), MAX_ITEM);
    assert!(SubvolRef::parse(&long).is_ok());
    v.push(0);
    SubvolMut::over(&mut v).unwrap().set_fixed_len(1713);
    assert!(SubvolRef::parse(&v).is_err());

    let mut v = new_inline(b"xxhello", 8).unwrap();
    FileExtentMut::over(&mut v)
        .unwrap()
        .set_fixed_len(50)
        .set_length(5);
    let e = FileExtentRef::parse(&VOL, 0, &v).unwrap();
    assert_eq!(e.inline(), b"hello");
    // A written one with later fields behind it.
    let mut v = written(100, 1);
    v.extend([1; 8]);
    FileExtentMut::over(&mut v).unwrap().set_fixed_len(56);
    assert!(FileExtentRef::parse(&VOL, 0, &v).is_ok());

    let mut v = key_slot(SLOT_PASSPHRASE);
    let params = v.split_off(104);
    v.extend([9; 8]);
    v.extend(&params);
    KeySlotMut::over(&mut v).unwrap().set_fixed_len(112);
    let s = KeySlotRef::parse(3, &v).unwrap().unwrap();
    assert_eq!(s.params(), params);
}

/// A setter changes its own bytes and no other, whatever stands there.
#[test]
fn a_setter_leaves_everything_else() {
    macro_rules! each {
        ($Ref:ident, $Mut:ident, $FIELDS:ident: $($get:ident $set:ident)*) => {
            $({
                let old: Vec<u8> = (0..$Ref::LEN + 40).map(|i| i as u8 ^ 0xa5).collect();
                let mut other = old.clone();
                other.iter_mut().for_each(|b| *b = !*b);
                let value = $Ref::over(&other).unwrap().$get();
                let mut new = old.clone();
                $Mut::over(&mut new).unwrap().$set(value);
                let f = $FIELDS.iter().find(|f| f.name == stringify!($get)).unwrap();
                for i in 0..new.len() {
                    if !(f.off..f.off + f.size).contains(&i) {
                        assert_eq!(new[i], old[i], "{} {i}", f.name);
                    }
                }
                assert_ne!(new, old, "{}", f.name);
            })*
        };
    }
    each!(SubvolRef, SubvolMut, SUBVOL_FIELDS:
        tree set_tree uuid set_uuid parent set_parent birth set_birth
        created_seconds set_created_seconds created_nanos set_created_nanos
        flags set_flags next_ino set_next_ino last_snapshot set_last_snapshot
        state set_state dir_hash_key set_dir_hash_key pending_ino set_pending_ino
        cursor set_cursor crypt_root set_crypt_root);
    each!(InodeRef, InodeMut, INODE_FIELDS:
        created_generation set_created_generation change_seq set_change_seq size set_size
        mapped_blocks set_mapped_blocks mode set_mode uid set_uid gid set_gid links set_links
        device set_device flags set_flags atime set_atime mtime set_mtime ctime set_ctime
        created set_created changed_generation set_changed_generation
        attributes set_attributes next_index set_next_index project set_project);
    each!(GroupRef, GroupMut, GROUP_FIELDS:
        used set_used bitmap_start set_bitmap_start valid set_valid written set_written
        crcs set_crcs);
    each!(FileExtentRef, FileExtentMut, FILE_EXTENT_FIELDS:
        first_block set_first_block blocks set_blocks offset set_offset length set_length
        generation set_generation);
    each!(ExtentRef, ExtentMut, EXTENT_FIELDS:
        references set_references generation set_generation flags set_flags crc set_crc
        owner_kind set_owner_kind level set_level crc_kind set_crc_kind owner set_owner
        inode set_inode file_offset set_file_offset);
    each!(CryptMetaRef, CryptMetaMut, CRYPT_META_FIELDS:
        flags set_flags next_ino set_next_ino tags set_tags pending_ino set_pending_ino);
    // Reserved bytes inside a field stay too.
    let mut v = SubvolRef::blank();
    v[156..160].fill(0xee);
    SubvolMut::over(&mut v).unwrap().set_cursor(Cursor::BEGIN);
    assert_eq!(v[156..160], [0xee; 4]);
}

#[test]
fn an_unknown_type_is_not_called_damaged() {
    for ty in 0..=255u8 {
        let known = item_is_known(ty);
        let value = vec![0xee; 20];
        for tree in [Tree::Plain(TREE_ROOT), SUB, CRYPT] {
            let r = check(&(tree, Key::new(300, ty, 0), value.clone()));
            match ty {
                0 | 255 => assert!(is_damaged(r)),
                192..=254 => assert_eq!(r, Ok(())),
                _ if known => assert!(r.is_err() || ty == PENDING, "{ty}"),
                _ => assert_eq!(unsupported(r), Some(("type of an item", ty.into()))),
            }
        }
        for tree in [TREE_EXTENT, TREE_GROUP, TREE_CHECKSUM, TREE_DEVICE]
            .map(Tree::Plain)
            .into_iter()
            .chain([Tree::Tags(300)])
        {
            let r = check(&(tree, Key::new(300, ty, 0), value.clone()));
            // 192 – 254 do not belong there, so this is damage.
            if known || ty >= 192 || ty == 0 {
                // (A chunk of these bytes has an unknown profile.)
                let chunk = ty == CHUNK && tree == Tree::Plain(TREE_DEVICE);
                assert!(is_damaged(r) != chunk, "{ty} {tree:?}");
            } else {
                assert_eq!(unsupported(r), Some(("type of an item", ty.into())));
            }
        }
    }
    let r = check(&(Tree::Plain(16), Key::new(1, INODE, 0), vec![]));
    assert_eq!(unsupported(r), Some(("tree", 16)));
}

/// REPAIR, test 17, the part for one item: whatever type a good item gets, it
/// is noticed, but for pairs that no single item can tell apart.
#[test]
fn every_type_changed_into_every_other() {
    let mut unseen = Vec::new();
    for (tree, key, value) in good() {
        for ty in 1..=191u8 {
            if ty != key.ty && check(&(tree, Key { ty, ..key }, value.clone())).is_ok() {
                unseen.push((key.ty, ty));
            }
        }
    }
    unseen.sort_unstable();
    unseen.dedup();
    // All three begin like the other one and may be longer. Then the number
    // has no subvolume item, or one item SALVAGE too few; the first is what
    // REPAIR 3 calls "not right in itself", the second only leaves a leak.
    assert_eq!(
        unseen,
        [(SUBVOL, RECEIVED), (SUBVOL, SALVAGE), (SALVAGE, RECEIVED)]
    );
}

/// A strange number that hides nothing is a finding, but not a reason to give
/// up the item.
#[test]
fn odd_fields_do_not_make_an_item_damaged() {
    let inode = |change: &dyn Fn(&mut InodeMut<'_>)| {
        let mut v = regular();
        change(&mut InodeMut::over(&mut v).unwrap());
        InodeRef::parse(&v).map(|i| i.odd_field(&VOL))
    };
    assert_eq!(inode(&|_| {}), Ok(None));
    let late = Time {
        seconds: 0,
        nanos: 1_000_000_000,
    };
    for (change, field) in [
        (
            &(|i: &mut InodeMut<'_>| {
                i.set_mode(1 << 16 | 0o100_644);
            }) as &dyn Fn(&mut InodeMut<'_>),
            "inode: mode",
        ),
        (
            &|i| {
                i.set_created_generation(0);
            },
            "inode: generation",
        ),
        (
            &|i| {
                i.set_changed_generation(10);
            },
            "inode: generation",
        ),
        (
            &|i| {
                i.set_changed_generation(2);
            },
            "inode: generation",
        ),
        (
            &|i| {
                i.set_change_seq(u64::MAX);
            },
            "inode: change counter",
        ),
        (
            &|i| {
                i.set_device(1);
            },
            "inode: device number",
        ),
        (
            &|i| {
                i.set_next_index(2);
            },
            "inode: next index",
        ),
        (
            &|i| {
                i.set_ctime(late);
            },
            "inode: time",
        ),
        (
            &|i| {
                i.set_mode(0o040_755);
            },
            "inode: size",
        ),
        (
            &|i| {
                i.set_mode(0o120_777);
            },
            "inode: size",
        ),
    ] {
        assert_eq!(inode(change), Ok(Some(field)));
    }
    let folder = |index| {
        inode(&|i| {
            i.set_mode(0o040_755).set_size(0).set_next_index(index);
        })
    };
    assert_eq!(folder(2), Ok(None));
    assert_eq!(folder(u64::MAX), Ok(None));
    assert_eq!(folder(1), Ok(Some("inode: next index")));
    let device = |d| {
        inode(&|i| {
            i.set_mode(0o060_600).set_size(0).set_device(d);
        })
    };
    assert_eq!(device(0xffff_ffff), Ok(None));
    assert_eq!(device(1 << 32), Ok(Some("inode: device number")));

    // These two make the inode unreadable.
    assert!(
        inode(&|i| {
            i.set_mode(0o644);
        })
        .is_err()
    );
    assert!(
        inode(&|i| {
            i.set_size(1 << 63);
        })
        .is_err()
    );

    let subvol = |change: &dyn Fn(&mut SubvolMut<'_>)| {
        let mut v = plain_subvol();
        change(&mut SubvolMut::over(&mut v).unwrap());
        SubvolRef::parse(&v).unwrap().odd_field(&VOL)
    };
    assert_eq!(subvol(&|_| {}), None);
    assert!(
        subvol(&|s| {
            s.set_birth(0);
        })
        .is_some()
    );
    assert!(
        subvol(&|s| {
            s.set_last_snapshot(10);
        })
        .is_some()
    );
    assert!(
        subvol(&|s| {
            s.set_created_nanos(1_000_000_000);
        })
        .is_some()
    );
    assert!(
        subvol(&|s| {
            s.set_parent(5);
        })
        .is_some()
    );
    let mut v = encrypted_subvol();
    let odd = |v: &[u8]| SubvolRef::parse(v).unwrap().odd_field(&VOL).is_some();
    assert!(!odd(&v));
    SubvolMut::over(&mut v).unwrap().set_next_ino(300);
    assert!(odd(&v));
    let mut v = plain_subvol();
    let end = v.len() - 1;
    v[end] = b'/';
    assert!(odd(&v));
}

#[test]
fn types_of_files_are_seven() {
    let right: Vec<u8> = (0..=255).filter(|&n| FileType::read(n).is_ok()).collect();
    assert_eq!(right, [1, 2, 4, 6, 8, 10, 12]);
    for (major, minor) in [(0, 0), (8, 1), (259, 300), (0xfff, 0xf_ffff)] {
        let d = device_number(major, minor).unwrap();
        assert!(d <= u32::MAX.into());
        assert_eq!(major_minor(d), (major, minor));
    }
    // As Linux writes it.
    assert_eq!(device_number(259, 0x12345), Some(0x1231_0345));
    assert!(device_number(1 << 12, 0).is_none() && device_number(0, 1 << 20).is_none());
}

#[test]
fn keys_must_fit_their_type() {
    let find = |ty| good().into_iter().find(|i| i.1.ty == ty).unwrap();
    let k = Key::new;
    for (key, right) in [
        (k(5, ROOT, 0), false),
        (k(1, ROOT, 0), false),
        (k(15, ROOT, 0), false),
        (k(255, ROOT, 0), true),
        (k(256, ROOT, 0), false),
        (k(4, ROOT, 1), false),
        (k(255, SUBVOL, 0), false),
        (k(256, SUBVOL, 0), true),
        (k(END_SUBVOL - 1, SUBVOL, 0), true),
        (k(END_SUBVOL, SUBVOL, 0), false),
        (k(300, SUBVOL, 1), false),
        (k(300, DEFAULT_SUBVOL, 0), false),
        (k(0, DEFAULT_SUBVOL, 1), false),
        (k(0, RECEIVED, 0), false),
        (k(300, SALVAGE, 1), false),
        (k(255, INODE, 0), false),
        (k(u64::MAX - 2, INODE, 0), true),
        (k(u64::MAX - 1, INODE, 0), false),
        (k(257, INODE, 1), false),
        (k(256, INODE_REF, 256), false),
        (k(257, INODE_REF, 255), false),
        (k(257, INODE_EXTREF, (1 << 63) - 1), true),
        (k(257, INODE_EXTREF, 1 << 63), false),
        (k(256, INODE_EXTREF, 1), false),
        (k(256, DIR_HASH, (1 << 63) + 65_534), true),
        (k(256, DIR_HASH, (1 << 63) + 65_535), false),
        (k(256, DIR_INDEX, 1), false),
        (k(256, DIR_INDEX, u64::MAX - 1), true),
        (k(256, DIR_INDEX, u64::MAX), false),
        (k(257, XATTR, (1 << 63) + 65_534), true),
        (k(257, XATTR, (1 << 63) + 65_535), false),
        (k(257, EXTENT_DATA, 4095), false),
        (k(257, EXTENT_DATA, (1 << 63) - 8192), true),
        (k(257, EXTENT_DATA, (1 << 63) - 4096), false),
        (k(257, PENDING, 257), false),
        (k(0, PENDING, 255), false),
        (k(1, CRYPT_META, 0), false),
        (k(0, CRYPT_META, 1), false),
        (k(511, CSUM, 0), false),
        (k(512, CSUM, 1), false),
        (k(65, CRYPT_TAG, 0), false),
        (k(5000, EXTENT, 0), false),
        (k(5000, EXTENT, 2), false),
        (k(0, EXTENT, 1), false),
        (k((1 << 24) - 1, EXTENT, 1), true),
        (k(1 << 24, EXTENT, 1), false),
        (k(u64::MAX, EXTENT, 1), false),
        (k(G + 1, GROUP, G), false),
        (k(G, GROUP, G + 1), false),
        (k(G, GROUP, 0), false),
        (k(1 << 24, GROUP, 5), false),
        (k(0, CHUNK, G), false),
        (k(G + 1, CHUNK, 5), false),
        (k(G, CHUNK, G + 1), false),
        (k(G, MIGRATE, 1), false),
        (k(G + 6, MIGRATE, 0), false),
        (k(5, GONE, 7), false),
    ] {
        let (tree, _, value) = find(key.ty);
        let r = check(&(tree, key, value));
        assert_eq!(r.is_ok(), right, "{key:?} {r:?}");
        assert!(right || is_damaged(r), "{key:?} {r:?}");
    }
    // CRYPT_META does not belong into a plain tree.
    let (_, key, value) = find(CRYPT_META);
    assert!(is_damaged(check(&(SUB, key, value))));
    let (_, key, value) = good().into_iter().find(|i| i.1.ty == CRYPT_ROOT).unwrap();
    assert!(is_damaged(check(&(
        Tree::Plain(TREE_ROOT),
        Key { offset: 9, ..key },
        value
    ))));
}

#[test]
fn extents_say_one_thing() {
    let with = |good: &[u8], len: u64, change: &dyn Fn(&mut ExtentMut<'_>)| {
        let mut v = good.to_vec();
        change(&mut ExtentMut::over(&mut v).unwrap());
        check(&(Tree::Plain(TREE_EXTENT), Key::new(5000, EXTENT, len), v)).is_ok()
    };
    let (node, data) = (node_extent(), data_extent(OWNER_DATA));
    let closed = data_extent(OWNER_ENCRYPTED_DATA);
    // An unknown flag is kept, and says nothing to this version.
    assert!(with(&node, 1, &|e| {
        e.set_flags(EXTENT_IS_NODE | 1 << 9);
    }));
    assert!(with(&node, 1, &|e| {
        e.set_owner(16);
    }));
    assert!(with(&data, 1, &|e| {
        e.set_owner(255);
    }));
    assert!(with(&data, 1, &|e| {
        {
            e.set_flags(EXTENT_OF_DATA | EXTENT_OF_LZ4);
        }
    }));
    assert!(with(&data, 1, &|e| {
        e.set_file_offset(OFFSET_OF_ATTRIBUTE);
    }));
    assert!(!with(&data, 4097, &|_| {}));
    for wrong in [
        &(|e: &mut ExtentMut<'_>| {
            e.set_references(0);
        }) as &dyn Fn(&mut ExtentMut<'_>),
        &|e| {
            e.set_generation(0);
        },
        &|e| {
            e.set_generation(10);
        },
        &|e| {
            e.set_flags(0);
        },
        &|e| {
            e.set_flags(EXTENT_OF_DATA | EXTENT_IS_NODE);
        },
        &|e| {
            e.set_owner_kind(0);
        },
        &|e| {
            e.set_owner(2);
        },
        &|e| {
            e.set_owner(END_SUBVOL);
        },
        &|e| {
            e.set_file_offset(OFFSET_OF_ATTRIBUTE + 4096);
        },
    ] {
        for v in [&node, &data, &closed] {
            assert!(!with(v, 1, wrong));
        }
    }
    assert!(!with(&node, 1, &|e| {
        e.set_level(16);
    }));
    assert!(!with(&node, 1, &|e| {
        e.set_crc_kind(0);
    }));
    assert!(!with(&node, 1, &|e| {
        e.set_inode(257);
    }));
    assert!(!with(&node, 1, &|e| {
        {
            e.set_flags(EXTENT_IS_NODE | EXTENT_OF_LZ4);
        }
    }));
    assert!(!with(&data, 1, &|e| {
        e.set_crc(1);
    }));
    assert!(!with(&data, 1, &|e| {
        e.set_level(1);
    }));
    assert!(!with(&data, 1, &|e| {
        e.set_inode(0);
    }));
    assert!(!with(&data, 1, &|e| {
        e.set_file_offset(1);
    }));
    assert!(!with(&closed, 1, &|e| {
        e.set_inode(257);
    }));
    assert!(!with(&closed, 1, &|e| {
        e.set_file_offset(4096);
    }));
    assert!(!with(&closed, 1, &|e| {
        e.set_owner(16);
    }));
}

/// The table in NAMESPACE 2, column by column.
#[test]
fn file_extents_follow_the_table() {
    #[derive(Clone, Copy)]
    struct E {
        kind: u8,
        lz4: u8,
        at: u64,
        first: u64,
        blocks: u64,
        offset: u64,
        length: u64,
    }
    let check = |e: E| {
        let mut v = new_file_extent();
        FileExtentMut::over(&mut v)
            .unwrap()
            .set_kind(e.kind)
            .set_compression(e.lz4)
            .set_first_block(e.first)
            .set_blocks(e.blocks)
            .set_offset(e.offset)
            .set_length(e.length)
            .set_generation(9);
        if e.kind == DATA_INLINE {
            v.extend([1; 5]);
        }
        FileExtentRef::parse(&VOL, e.at, &v).is_ok()
    };
    let e = |kind, lz4, at, first, blocks, offset, length| E {
        kind,
        lz4,
        at,
        first,
        blocks,
        offset,
        length,
    };
    const B: u64 = 4096;
    let inline = e(DATA_INLINE, 0, 0, 0, 0, 0, 5);
    let plain = e(DATA_WRITTEN, 0, B, 100, 3, 0, 3 * B);
    let packed = e(DATA_WRITTEN, 1, B, 100, 3, 2 * B, 4 * B);
    let empty = E {
        kind: DATA_PREALLOCATED,
        ..plain
    };
    let lost = e(DATA_LOST, 0, B, 0, 0, 0, 9000 * B);
    let all = [inline, plain, packed, empty, lost];
    for (i, good) in all.into_iter().enumerate() {
        assert!(check(good), "{i}");
        for wrong in [
            E { length: 0, ..good },
            E {
                at: good.at + 1,
                ..good
            },
            E {
                offset: good.offset + 1,
                ..good
            },
            E {
                length: good.length + 1,
                ..good
            },
            E {
                length: 1 << 63,
                ..good
            },
            E {
                first: if good.first == 0 { 100 } else { 0 },
                ..good
            },
            E {
                blocks: if good.blocks == 0 { 1 } else { 0 },
                ..good
            },
            E {
                first: good.first + (1 << 24),
                ..good
            },
        ] {
            assert!(!check(wrong), "{i}");
        }
        if good.lz4 == 0 {
            assert!(!check(E { offset: B, ..good }), "{i}");
        }
        if good.kind != DATA_WRITTEN {
            assert!(!check(E { lz4: 1, ..good }), "{i}");
        }
    }
    for good in [plain, empty] {
        let sized = |blocks, length| {
            check(E {
                blocks,
                length: length * B,
                ..good
            })
        };
        assert!(sized(4096, 4096) && !sized(4097, 4097) && !sized(3, 2) && !sized(3, 4));
    }
    let sized = |blocks, offset, length| {
        check(E {
            blocks,
            offset: offset * B,
            length: length * B,
            ..packed
        })
    };
    assert!(sized(15, 0, 16) && !sized(16, 0, 16));
    assert!(sized(1, 15, 1) && !sized(1, 15, 2) && !sized(1, 16, 1));

    assert!(new_inline(b"", 9).is_none());
    assert!(new_inline(&[1; 1920], 9).is_none());
    let v = new_inline(&[1; 1919], 9).unwrap();
    assert_eq!(v.len(), MAX_ITEM);
    assert!(FileExtentRef::parse(&VOL, 0, &v).is_ok());
}

#[test]
fn names_are_checked_and_entries_cut_out_whole() {
    for (name, right) in [
        (&b"a"[..], true),
        (b"...", true),
        (b"\xff\xfe", true),
        (&[b'x'; 255], true),
        (&[b'x'; 256], false),
        (b"", false),
        (b".", false),
        (b"..", false),
        (b"a/b", false),
        (b"a\0", false),
    ] {
        assert_eq!(is_name(name), right);
        assert_eq!(new_subvol(name).is_some(), right || name.is_empty());
        if name.len() > 255 {
            continue;
        }
        let e = Named {
            name,
            ..entry(FileType::Socket)
        };
        let mut v = vec![0];
        e.append_to(&mut v);
        assert_eq!(DirHash::parse(&v).is_ok(), right);
        let i = DirIndex {
            inode: 258,
            kind: FileType::Socket,
            name,
        };
        assert_eq!(DirIndex::parse(&i.to_bytes()).is_ok(), right);
    }
    // Three names with one hash; the middle one goes. Unknown flags stay.
    let entries = [
        entry(FileType::Regular),
        Named {
            inode: 999,
            name: b"second",
            ..entry(FileType::Folder)
        },
        Named {
            index: 77,
            ..entry(FileType::Fifo)
        },
    ];
    let mut v = vec![0x80 | CHAIN_GOES_ON];
    entries.iter().for_each(|e| e.append_to(&mut v));
    let d = DirHash::parse(&v).unwrap();
    assert!(d.goes_on() && d.flags == 0x81 && d.names.iter().eq(entries));
    let (place, _) = d.names.with_places().find(|(_, e)| e.inode == 999).unwrap();
    v.drain(place);
    let d = DirHash::parse(&v).unwrap();
    assert!(d.flags == 0x81 && d.names.iter().eq([entries[0], entries[2]]));
    // An empty chain item is right; an empty reference is not.
    assert!(DirHash::parse(&[1]).unwrap().names.is_empty());
    assert!(Attributes::parse(&[1]).unwrap().entries.is_empty());
    assert!(Refs::parse(&[]).is_err() && ExtRefs::parse(&[]).is_err());

    for wrong in [
        Named {
            inode: 255,
            ..entries[0]
        },
        Named {
            index: 1,
            ..entries[0]
        },
        Named {
            index: u64::MAX,
            ..entries[0]
        },
    ] {
        let mut v = vec![0];
        wrong.append_to(&mut v);
        assert!(DirHash::parse(&v).is_err());
    }
}

#[test]
fn values_of_attributes_have_their_limits() {
    let value = |kind, len, stored: &[u8]| {
        check(&(SUB, Key::new(257, XATTR, 1), attribute(kind, len, stored))).is_ok()
    };
    assert!(value(0, 0, &[]) && value(0, 1024, &[1; 1024]));
    assert!(!value(0, 1025, &[1; 1025]) && !value(0, 2, &[1]));
    assert!(value(1, 1025, &runs(&[(80, 1)])));
    assert!(!value(1, 1024, &runs(&[(80, 1)])));
    assert!(value(1, 1 << 20, &runs(&[(80, 256)])));
    assert!(!value(1, (1 << 20) + 1, &runs(&[(80, 256)])));
    // Fewer blocks than it needs: its file is being deleted.
    assert!(value(1, 9000, &runs(&[(80, 1)])));
    assert!(!value(1, 9000, &runs(&[(80, 4)])));
    assert!(!value(1, 9000, &runs(&[(80, 1), (90, 0)])));
    assert!(!value(1, 9000, &runs(&[(0, 1)])));
    assert!(!value(1, 9000, &runs(&[(1 << 24, 1)])));
    assert!(!value(1, 9000, &runs(&[(80, u64::MAX), (90, 2)])));
    let many: Vec<_> = (0..33).map(|i| (100 + 2 * i, 1)).collect();
    assert!(value(1, 1 << 20, &runs(&many[..32])));
    let mut v = runs(&many[..32]);
    v[8] = 33;
    v.extend([1; 16]);
    assert!(!value(1, 1 << 20, &v));
    let mut v = runs(&many[..2]);
    v[8] = 0;
    assert!(!value(1, 1 << 20, &v));
    v[8] = 2;
    v[0] = 10;
    assert!(!value(1, 1 << 20, &v), "a generation that is not yet");

    let v = attribute(1, 9000, &runs(&[(80, 1), (90, 2)]));
    let a = Attributes::parse(&v)
        .unwrap()
        .entries
        .iter()
        .next()
        .unwrap();
    let Ok(Value::InExtents(r)) = a.value(&VOL) else {
        panic!("{a:?}")
    };
    assert!(r.iter().eq([(80, 1), (90, 2)]));
    assert_eq!((r.blocks(), a.blocks_needed(), r.generation), (3, 3, 8));
}

#[test]
fn windows_give_each_block_its_value() {
    let has = |b: u64| b == 512 || b == 767 || (600..620).contains(&b);
    let v = Checksums::build(512, |b| has(b).then_some((b as u32).to_le_bytes())).unwrap();
    assert_eq!(v.len(), 32 + 4 * 22);
    let w = Checksums::parse(Key::new(512, CSUM, 0), &v).unwrap();
    for b in 0..1200 {
        let want = has(b).then_some((b as u32).to_le_bytes());
        assert_eq!(w.get(b), want, "{b}");
    }
    assert!(w.iter().map(|(b, _)| b).eq((512..768).filter(|&b| has(b))));
    assert_eq!((Checksums::start(767), Checksums::start(768)), (512, 768));
    assert!(Checksums::build(0, |_| None).is_none());
    assert!(Checksums::parse(Key::new(0, CSUM, 0), &[0; 32]).is_err());

    let full = Tags::build(64, |b| Some([b as u8; 16])).unwrap();
    assert_eq!((full.len(), Tags::MAX_LEN), (1032, 1032));
    assert_eq!(Checksums::MAX_LEN, 1056);
    let w = Tags::parse(Key::new(64, CRYPT_TAG, 0), &full).unwrap();
    assert_eq!((w.get(63), w.get(127)), (None, Some([127; 16])));
}

#[test]
fn chunks_fit_their_profile() {
    let len = |len: u64, v: Vec<u8>| {
        check(&(Tree::Plain(TREE_DEVICE), Key::new(G, CHUNK, len), v)).is_ok()
    };
    // Width and parity that each profile allows.
    for profile in 1..=5u8 {
        for width in 0..=20u8 {
            for parity in 0..=3u8 {
                let want = match profile {
                    1..=3 => width == profile && parity == 0,
                    p => parity == p - 3 && (parity + 2..=16).contains(&width),
                };
                let rows = u64::from(width.saturating_sub(parity)).max(1);
                let v = chunk(profile, width, parity, CHUNK_DATA);
                assert_eq!(len(100 * rows, v), want, "{profile} {width} {parity}");
            }
        }
    }
    for flags in 0..=15u8 {
        let kind = [1, 2, 4, 6].contains(&(flags & 7));
        assert_eq!(len(G, chunk(1, 1, 0, flags)), kind, "{flags}");
        assert_eq!(len(200, chunk(4, 3, 1, flags)), flags & 7 == CHUNK_DATA);
        let v = chunk(1, 1, 0, flags);
        if kind {
            let c = ChunkRef::parse(&VOL, Key::new(G, CHUNK, G), &v).unwrap();
            let want = [0, 4, 2, 0, 3, 0, 1, 0][usize::from(flags & 7)];
            assert_eq!(c.group_kind(), Some(want));
        }
    }
    assert!(!len(201, chunk(4, 3, 1, CHUNK_DATA)), "half a row");
    let mut twice = chunk(2, 2, 0, CHUNK_MIXED_FLAGS);
    twice[18] = 0;
    assert!(!len(G, twice));
    let mut nobody = chunk(1, 1, 0, CHUNK_DATA);
    nobody[8..10].fill(0xff);
    assert!(!len(G, nobody));
}
pub(super) const CHUNK_MIXED_FLAGS: u8 = CHUNK_METADATA | CHUNK_DATA;

#[test]
fn groups_have_only_the_bitmaps_that_exist() {
    let small = Volume {
        group_blocks: 1 << 16,
        ..VOL
    };
    let with = |vol: &Volume, change: &dyn Fn(&mut GroupMut<'_>)| {
        let mut v = group();
        change(&mut GroupMut::over(&mut v).unwrap());
        let key = Key::new(G, GROUP, 1 << 15);
        check_item(vol, Tree::Plain(TREE_GROUP), key, &v).is_ok()
    };
    assert!(with(&VOL, &|g| {
        g.set_valid(0xff).set_written(0xff);
    }));
    assert!(with(&small, &|g| {
        g.set_valid(3).set_written(3);
    }));
    assert!(!with(&small, &|g| {
        g.set_valid(4);
    }));
    assert!(!with(&small, &|g| {
        g.set_written(4);
    }));
    assert!(with(&small, &|g| {
        g.set_used(1 << 15);
    }));
    // (Such a group is closed, the item is none that is damaged.)
    assert!(with(&small, &|g| {
        g.set_used((1 << 15) + 1);
    }));
    assert!(!with(&small, &|g| {
        g.set_bitmap_start(0);
    }));
    let last = (1 << 24) - 4;
    assert!(with(&small, &|g| {
        g.set_bitmap_start(last);
    }));
    assert!(!with(&small, &|g| {
        g.set_bitmap_start(last + 1);
    }));
}

/// Whatever the bytes are: no panic, and what is accepted can be walked.
#[test]
fn changed_items_never_panic() {
    let mut x = 0x1234_5678_9abc_def1u64;
    let mut random = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x as usize
    };
    let all = good();
    let mut accepted = 0;
    for round in 0..200_000 {
        let (tree, mut key, mut v) = all[round % all.len()].clone();
        for _ in 0..1 + random() % 3 {
            match random() % 10 {
                0 => v.truncate(random() % (v.len() + 1)),
                1 => v.extend((0..random() % 40).map(|i| i as u8)),
                2 => key.offset ^= 1 << (random() % 64),
                3 => key.objectid ^= 1 << (random() % 64),
                4 => key.ty = random() as u8,
                _ if v.is_empty() => {}
                5 => {
                    let at = random() % v.len();
                    v[at] = [0, 1, 0xff, 0x7f][random() % 4];
                }
                _ => {
                    let at = random() % v.len();
                    v[at] ^= 1 << (random() % 8);
                }
            }
        }
        let vol = [VOL, LATER][random() % 2];
        if check_item(&vol, tree, key, &v).is_err() {
            continue;
        }
        accepted += 1;
        match key.ty {
            SUBVOL => {
                let s = SubvolRef::parse(&v).unwrap();
                let _ = (s.status(&vol, key.objectid), s.odd_field(&vol));
                let _ = (s.is_still_readable(&vol), s.renamed(b"new"));
            }
            INODE => {
                let _ = InodeRef::parse(&v).unwrap().odd_field(&vol);
            }
            XATTR => {
                for a in Attributes::parse(&v).unwrap().entries.iter() {
                    if let Ok(Value::InExtents(r)) = a.value(&vol) {
                        assert!(r.blocks() <= 256);
                    }
                }
            }
            CSUM => assert!(Checksums::parse(key, &v).unwrap().iter().count() > 0),
            CRYPT_TAG => assert!(Tags::parse(key, &v).unwrap().iter().count() > 0),
            CHUNK => {
                let c = ChunkRef::parse(&vol, key, &v).unwrap();
                assert_eq!(c.stripes().count(), usize::from(c.width()));
            }
            _ => {}
        }
    }
    assert!(accepted > 20_000, "{accepted}");
}
