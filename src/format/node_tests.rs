// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

// Which bytes are a node (FORMAT 5): every rule is broken once, alone.

use super::fields::Field;
use super::node::*;
use super::ptr::*;
use super::registry::*;
use super::sealed::{node_aad, nonce};
use super::*;
use crate::engine::crypt::{aes_256_gcm_siv_decrypt_detached, aes_256_gcm_siv_encrypt_detached};

const UUID: [u8; 16] = [7; 16];
const HERE: u64 = 3000;
const NOW: u64 = 9;

type Block = [u8; BLOCK];

fn k(object: u64) -> Key {
    Key::new(object, 5, 1)
}

fn expect(tree: Tree, level: u8, limits: Option<Limits>) -> Expect {
    Expect {
        volume_uuid: UUID,
        tree,
        ptr: TreePtr {
            block: HERE,
            generation: NOW,
            level,
            kind: tree.shape().kind(),
            ..TreePtr::default()
        },
        limits,
        later: false,
    }
}

/// Header of a node as `e` wants it, without entries.
fn head(e: &Expect, count: usize) -> Block {
    let mut b = [0; BLOCK];
    let shape = e.tree.shape();
    let (owner, flags) = match e.tree {
        Tree::Plain(t) | Tree::Encrypted(t) => (t, 0),
        Tree::Tags(t) => (t, NODE_OF_TAGS),
    };
    let own = e.limits.unwrap_or(Limits::ALL);
    HeadMut::over(&mut b)
        .unwrap()
        .set_magic(shape.magic())
        .set_volume_uuid(e.volume_uuid)
        .set_block(e.ptr.block)
        .set_owner(owner)
        .set_generation(e.ptr.generation)
        .set_level(e.ptr.level)
        .set_flags(flags)
        .set_node_version(1);
    let len = match e.ptr.level {
        0 => LEAF_ENTRY,
        _ => shape.child_entry(),
    };
    HeadMut::over(&mut b[shape.shift()..])
        .unwrap()
        .set_count(count as u16)
        .set_entry_len(len as u16)
        .set_low(own.low)
        .set_high(own.high);
    b
}

/// A leaf with its data packed at the end, as it is written.
fn leaf(e: &Expect, items: &[(Key, Vec<u8>)]) -> Block {
    let mut b = head(e, items.len());
    let mut end = BLOCK;
    for (i, (key, data)) in items.iter().enumerate() {
        let at = e.tree.shape().entries() + i * LEAF_ENTRY;
        end -= data.len();
        b[end..end + data.len()].copy_from_slice(data);
        key.put(&mut b, at);
        put_u16(&mut b, at + KEY_LEN, end as u16);
        put_u16(&mut b, at + KEY_LEN + 2, data.len() as u16);
    }
    b
}

fn child(e: &Expect, n: u64) -> TreePtr {
    TreePtr {
        block: 100 + n,
        generation: NOW - 1,
        crc: 5,
        level: e.ptr.level - 1,
        kind: e.tree.shape().kind(),
        fill: 40,
        tag: match e.tree.shape() {
            Shape::Plain => [0; 16],
            Shape::Encrypted => [n as u8; 16],
        },
    }
}

fn internal(e: &Expect, keys: &[Key]) -> Block {
    let shape = e.tree.shape();
    let mut b = head(e, keys.len());
    for (i, key) in keys.iter().enumerate() {
        let at = shape.entries() + i * shape.child_entry();
        key.put(&mut b, at);
        let ptr = child(e, i as u64);
        match shape {
            Shape::Plain => Ptr24(ptr).put(&mut b, at + KEY_LEN),
            Shape::Encrypted => Ptr40(ptr).put(&mut b, at + KEY_LEN),
        }
    }
    b
}

/// The node with a right CRC in it and in its pointer. (An encrypted one is
/// taken as already decrypted.)
fn parse<'a>(b: &'a mut Block, e: &Expect) -> Result<NodeRef<'a>> {
    let mut e = *e;
    e.ptr.crc = seal_node(b);
    match e.tree.shape() {
        Shape::Plain => NodeRef::parse(b, &e),
        Shape::Encrypted => NodeRef::opened(b, &e),
    }
}

const LIMITS: Limits = Limits {
    low: Key::new(10, 0, 0),
    high: Key::new(90, 0, 0),
};

fn trees() -> [Tree; 4] {
    [
        Tree::Plain(TREE_EXTENT),
        Tree::Plain(300),
        Tree::Encrypted(300),
        Tree::Tags(300),
    ]
}

#[test]
fn a_leaf_is_read_as_it_was_written() {
    for tree in trees() {
        let e = expect(tree, 0, Some(LIMITS));
        let items = [
            (k(10), vec![1; 5]),
            (k(20), vec![]),
            (k(30), vec![3; 7]),
            (k(89), vec![4]),
        ];
        let mut b = leaf(&e, &items);
        let n = parse(&mut b, &e).unwrap();
        assert!(n.is_leaf() && n.count() == 4 && n.limits() == LIMITS);
        assert!(
            n.items()
                .eq(items.iter().map(|(key, v)| (*key, v.as_slice())))
        );
        assert_eq!(n.fill(), 4 * 21 + 13);
        assert_eq!((n.find(k(30)), n.find(k(31))), (Ok(2), Err(3)));
        assert_eq!((n.find(k(1)), n.find(k(99))), (Err(0), Err(4)));
        assert!(n.item(4).is_none() && n.key(4).is_none() && n.child(0).is_none());
    }
}

#[test]
fn a_child_gets_its_limits_from_the_keys() {
    for tree in trees() {
        let e = expect(tree, 2, Some(LIMITS));
        let keys = [LIMITS.low, k(20), k(30)];
        let mut b = internal(&e, &keys);
        let n = parse(&mut b, &e).unwrap();
        let want = [
            (LIMITS.low, k(20), 0),
            (k(20), k(30), 1),
            (k(30), LIMITS.high, 2),
        ]
        .map(|(low, high, i)| (Limits { low, high }, child(&e, i)));
        assert!(n.children().eq(want));
        assert_eq!(n.fill() as usize, 3 * tree.shape().child_entry());
        for (key, want) in [
            (Key::new(9, 9, 9), None),
            (LIMITS.low, Some(0)),
            (Key::new(20, 5, 0), Some(0)),
            (k(20), Some(1)),
            (Key::new(89, 255, 9), Some(2)),
            (LIMITS.high, None),
        ] {
            assert_eq!(n.child_for(key), want, "{key:?}");
        }
        assert!(n.item(0).is_none() && n.child(3).is_none());
    }
}

/// Sizes that FORMAT 5 names.
#[test]
fn as_much_as_the_text_says_fits_into_a_node() {
    for (tree, max) in [(Tree::Plain(300), 97), (Tree::Encrypted(300), 69)] {
        assert_eq!(tree.shape().max_children(), max);
        let e = expect(tree, 1, None);
        let keys: Vec<Key> = (0..max as u64).map(|i| Key::new(i, 0, 0)).collect();
        let mut b = internal(&e, &keys);
        assert_eq!(parse(&mut b, &e).unwrap().count(), max);
        // One more is damage, although a plain node would have the room.
        let mut b = internal(&e, &keys);
        put_u16(&mut b, 52 + tree.shape().shift(), max as u16 + 1);
        assert!(parse(&mut b, &e).is_err());

        let e = expect(tree, 0, None);
        let two = [(k(1), vec![1; MAX_ITEM]), (k(2), vec![2; MAX_ITEM])];
        let mut b = leaf(&e, &two);
        assert_eq!(parse(&mut b, &e).unwrap().items().count(), 2);
        let mut b = leaf(&e, &[(k(1), vec![1; MAX_ITEM + 1])]);
        assert_eq!(
            parse(&mut b, &e).unwrap_err(),
            FormatError::Damaged("leaf: length of an item")
        );
        // Full of items without data.
        let full = (BLOCK - tree.shape().entries()) / LEAF_ENTRY;
        let items: Vec<_> = (0..full as u64).map(|i| (k(i), vec![])).collect();
        let mut b = leaf(&e, &items);
        assert_eq!(parse(&mut b, &e).unwrap().count(), full);
        put_u16(&mut b, 52 + tree.shape().shift(), full as u16 + 1);
        assert!(parse(&mut b, &e).is_err());
    }
}

/// Place of a number in the entry of item `i` of a leaf.
fn number(e: &Expect, i: usize, off: usize) -> usize {
    e.tree.shape().entries() + i * LEAF_ENTRY + KEY_LEN + off
}

#[test]
fn data_lies_anywhere_behind_the_entries_but_not_twice() {
    for tree in trees() {
        let e = expect(tree, 0, Some(LIMITS));
        let items = [(k(20), vec![1; 10]), (k(30), vec![2; 20]), (k(40), vec![])];
        let good = leaf(&e, &items);
        let places = |a: [u16; 3]| {
            let mut b = good;
            for (i, off) in a.into_iter().enumerate() {
                put_u16(&mut b, number(&e, i, 0), off);
            }
            parse(&mut b, &e).map(|_| ())
        };
        let begin = (e.tree.shape().entries() + 3 * LEAF_ENTRY) as u16;
        // Upwards, with gaps, touching, at the first possible place. The item
        // without data overlaps nothing, wherever it lies.
        for right in [
            [4086, 4066, 4096],
            [2000, 3000, 4096],
            [3000, 3010, 3015],
            [begin, begin + 10, begin],
        ] {
            assert_eq!(places(right), Ok(()), "{right:?}");
        }
        for wrong in [
            [4086, 4067, 4096],
            [3000, 3009, 4096],
            [3009, 3000, 4096],
            [3005, 3000, 4096],
            [4087, 4000, 4096],
            [begin - 1, 4000, 4096],
            [4086, 4066, 4097],
            [4086, 4066, begin - 1],
            [65535, 4066, 4096],
        ] {
            assert!(places(wrong).is_err(), "{wrong:?}");
        }
        // A length that leads out of the block.
        let mut b = good;
        put_u16(&mut b, number(&e, 1, 2), u16::MAX);
        assert!(parse(&mut b, &e).is_err());
    }
}

#[test]
fn only_a_root_leaf_may_be_empty() {
    for tree in trees() {
        let root = expect(tree, 0, None);
        assert_eq!(
            parse(&mut head(&root, 0), &root).unwrap().items().count(),
            0
        );
        let below = expect(tree, 0, Some(Limits::ALL));
        assert!(parse(&mut head(&below, 0), &below).is_err());
        let internal = expect(tree, 1, None);
        assert!(parse(&mut head(&internal, 0), &internal).is_err());
    }
}

#[test]
fn limits_may_be_narrower_but_never_wider() {
    let wide = Limits {
        low: Key::new(9, 255, u64::MAX),
        high: Key::new(90, 0, 1),
    };
    for tree in trees() {
        for level in [0, 1] {
            let e = expect(tree, level, Some(LIMITS));
            let make = |e: &Expect| match level {
                0 => leaf(e, &[(k(50), vec![1])]),
                _ => internal(e, &[LIMITS.low]),
            };
            let given = |limits| Expect { limits, ..e };
            assert!(parse(&mut make(&e), &given(Some(wide))).is_ok());
            for narrow in [
                Limits {
                    low: Key::new(10, 0, 1),
                    ..LIMITS
                },
                Limits {
                    high: Key::new(89, 255, u64::MAX),
                    ..LIMITS
                },
            ] {
                assert!(parse(&mut make(&e), &given(Some(narrow))).is_err());
            }
            // Not a root; and one with no limits is right below a parent too.
            assert_eq!(
                parse(&mut make(&e), &given(None)).unwrap_err(),
                FormatError::Damaged("node: a root with limits")
            );
        }
    }
}

#[test]
fn keys_increase_and_stay_inside() {
    let leaf_of = |keys: &[Key]| {
        let e = expect(Tree::Plain(300), 0, Some(LIMITS));
        let items: Vec<_> = keys.iter().map(|&key| (key, vec![1])).collect();
        parse(&mut leaf(&e, &items), &e).map(|_| ())
    };
    assert_eq!(leaf_of(&[LIMITS.low, Key::new(89, 255, u64::MAX)]), Ok(()));
    assert!(leaf_of(&[k(20), k(20)]).is_err());
    assert!(leaf_of(&[k(20), k(19)]).is_err());
    assert!(leaf_of(&[k(9)]).is_err());
    assert!(leaf_of(&[LIMITS.high]).is_err());

    let internal_of = |keys: &[Key]| {
        let e = expect(Tree::Plain(300), 1, Some(LIMITS));
        parse(&mut internal(&e, keys), &e).map(|_| ())
    };
    assert_eq!(internal_of(&[LIMITS.low, k(20)]), Ok(()));
    assert!(internal_of(&[LIMITS.low, LIMITS.low]).is_err());
    assert!(internal_of(&[k(20), k(30)]).is_err(), "first key");
    assert!(internal_of(&[LIMITS.low, LIMITS.high]).is_err());

    // "No limit" is no key, not even in a root.
    let e = expect(Tree::Plain(300), 0, None);
    assert!(parse(&mut leaf(&e, &[(Key::NO_LIMIT, vec![])]), &e).is_err());
}

#[test]
fn every_rule_of_the_header_counts() {
    for tree in trees() {
        let shape = tree.shape();
        let e = expect(tree, 1, None);
        let good = internal(&e, &[Key::FIRST, k(5)]);
        assert!(parse(&mut good.clone(), &e).is_ok());
        let broken = |off: usize, bytes: &[u8]| {
            let mut b = good;
            b[off..off + bytes.len()].copy_from_slice(bytes);
            parse(&mut b, &e).map(|_| ()).unwrap_err()
        };
        let other_magic = match shape {
            Shape::Plain => ENCRYPTED_NODE_MAGIC,
            Shape::Encrypted => NODE_MAGIC,
        };
        let damage: &[(&str, usize, &[u8])] = &[
            ("magic", 0, &other_magic),
            ("an older magic", 0, b"NXN1"),
            ("volume", 23, &[8]),
            ("address", 24, &[1]),
            ("owner", 32, &7u64.to_le_bytes()),
            ("generation", 40, &[8]),
            ("level", 48, &[0]),
            ("version 0", 50, &[0]),
            ("entry_len of a leaf", 54 + shape.shift(), &[21]),
            ("longer entries", 54 + shape.shift(), &[58]),
        ];
        for (what, off, bytes) in damage {
            assert!(
                matches!(broken(*off, bytes), FormatError::Damaged(_)),
                "{what}"
            );
        }
        // The flag of the tag tree is asked both ways.
        let flag = good[49] ^ NODE_OF_TAGS;
        assert_eq!(
            broken(49, &[flag]),
            FormatError::Damaged("node: flag of the tag tree")
        );
        // What only a later version can have written is not called damage;
        // and the version is asked before everything else.
        assert_eq!(
            broken(49, &[good[49] | 4]),
            FormatError::Unsupported {
                what: "flags of a node",
                number: 4
            }
        );
        let mut b = good;
        b[8..].fill(0xee);
        b[50] = 2;
        assert_eq!(
            parse(&mut b, &e).unwrap_err(),
            FormatError::Unsupported {
                what: "version of a node",
                number: 2
            }
        );
        // Reserved bytes are not looked at.
        let mut b = good;
        b[51] = 1;
        b[90 + shape.shift()] = 1;
        assert!(parse(&mut b, &e).is_ok());
    }
}

#[test]
fn the_pointer_proves_the_node() {
    let e = expect(Tree::Plain(300), 0, None);
    let mut old = leaf(&e, &[(k(1), vec![1])]);
    let mut new = leaf(&e, &[(k(1), vec![2])]);
    let mut e = e;
    e.ptr.crc = seal_node(&mut new);
    seal_node(&mut old);
    assert!(NodeRef::parse(&new, &e).is_ok());
    // A perfect older node with the same address and generation.
    assert_eq!(
        NodeRef::parse(&old, &e).unwrap_err(),
        FormatError::Damaged("node: CRC")
    );
    // The right number in the header does not help if the bytes differ.
    new[4000] ^= 1;
    assert!(!is_the_copy(&new, &e.ptr));
    for wrong in [
        TreePtr { kind: 2, ..e.ptr },
        TreePtr { block: 1, ..e.ptr },
        TreePtr { level: 1, ..e.ptr },
    ] {
        new[4000] = 0;
        let ptr = TreePtr {
            crc: seal_node(&mut new),
            ..wrong
        };
        assert!(NodeRef::parse(&new, &Expect { ptr, ..e }).is_err());
    }
}

#[test]
fn only_subvolumes_that_can_share_do() {
    let owners = |tree| {
        let e = expect(tree, 0, None);
        [2, 4, 255, 256, 300, 301, END_SUBVOL - 1, END_SUBVOL].map(|owner| {
            let mut b = head(&e, 0);
            HeadMut::over(&mut b).unwrap().set_owner(owner);
            parse(&mut b, &e).is_ok()
        })
    };
    let (y, n) = (true, false);
    assert_eq!(owners(Tree::Plain(2)), [y, n, n, n, n, n, n, n]);
    assert_eq!(owners(Tree::Plain(300)), [n, n, n, y, y, y, y, n]);
    assert_eq!(owners(Tree::Encrypted(300)), [n, n, n, n, y, n, n, n]);
    assert_eq!(owners(Tree::Tags(300)), [n, n, n, n, y, n, n, n]);
    // Only a feature of a later version could explain it.
    for (tree, later, want) in [
        (Tree::Encrypted(300), true, false),
        (Tree::Encrypted(300), false, true),
        (Tree::Plain(2), true, true),
    ] {
        let e = Expect {
            later,
            ..expect(tree, 0, None)
        };
        let mut b = head(&e, 0);
        HeadMut::over(&mut b).unwrap().set_owner(301);
        let error = parse(&mut b, &e).unwrap_err();
        assert_eq!(matches!(error, FormatError::Damaged(_)), want, "{error}");
    }
}

#[test]
fn pointers_in_a_node_are_checked() {
    for tree in trees() {
        let e = expect(tree, 2, None);
        let good = internal(&e, &[Key::FIRST, k(5)]);
        let at = tree.shape().entries() + tree.shape().child_entry() + KEY_LEN;
        let with = |change: &dyn Fn(&mut TreePtr)| {
            let mut b = good;
            let mut ptr = child(&e, 1);
            change(&mut ptr);
            Ptr24(ptr).put(&mut b, at);
            parse(&mut b, &e).map(|_| ())
        };
        assert_eq!(with(&|_| {}), Ok(()));
        assert_eq!(with(&|p| p.generation = NOW), Ok(()));
        for wrong in [
            &(|p: &mut TreePtr| p.block = 0) as &dyn Fn(&mut TreePtr),
            &|p| p.generation = NOW + 1,
            &|p| p.generation = 0,
            &|p| p.level = 0,
            &|p| p.level = 2,
            &|p| p.level = 255,
            &|p| p.kind = 3 - p.kind,
            &|p| p.kind = 0,
        ] {
            assert!(with(wrong).is_err());
        }
        assert_eq!(
            with(&|p| p.kind = 9),
            Err(FormatError::Unsupported {
                what: "kind of a tree pointer",
                number: 9
            })
        );
    }
}

fn why(r: Result<()>) -> &'static str {
    match r {
        Err(FormatError::Damaged(why)) => why,
        r => panic!("{r:?}"),
    }
}

fn closed(b: &Block, e: &Expect) -> &'static str {
    why(ClosedNode::parse(b, e).map(|_| ()))
}

/// VECTORS.md, "node".
#[test]
fn an_encrypted_node_is_the_one_of_the_vectors() {
    let key: [u8; 32] = vector_tests::bytes("| key for nodes");
    let tag: [u8; 16] = vector_tests::bytes("| node: tag");
    let crc = vector_tests::value("| the same node: CRC") as u32;
    let mut e = expect(Tree::Encrypted(257), 0, None);
    e.volume_uuid = core::array::from_fn(|i| 0x10 + i as u8);
    e.ptr = TreePtr {
        generation: 7,
        crc,
        tag,
        ..e.ptr
    };
    let mut meta = vec![0; 64];
    meta[0] = 1;
    put_u64(&mut meta, 8, 257);
    let items = [
        (Key::new(0, CRYPT_META, 0), meta),
        (Key::new(0, PENDING, 300), vec![]),
    ];
    let mut b = leaf(&e, &items);
    // (The model puts an item without data at 4096, not behind the last one.)
    put_u16(&mut b, number(&e, 1, 0), 4096);
    let plain = b;

    let nonce = nonce(HERE, 7).unwrap();
    let aad = node_aad(&b);
    let made = aes_256_gcm_siv_encrypt_detached(&key, &nonce, &aad, &mut b[SEALED_FROM..]).unwrap();
    assert_eq!(made, tag);
    b[OPEN_HEAD..SEALED_FROM].copy_from_slice(&made);
    assert_eq!(seal_node(&mut b), crc);

    let node = ClosedNode::parse(&b, &e).unwrap();
    assert_eq!([b"NXFS-NODE1".as_slice(), node.proven_head()].concat(), aad);
    let mut open = b;
    open[SEALED_FROM..].copy_from_slice(node.ciphertext());
    let tag = node.tag();
    aes_256_gcm_siv_decrypt_detached(&key, &nonce, &aad, &mut open[SEALED_FROM..], &tag).unwrap();
    assert_eq!(open[SEALED_FROM..], plain[SEALED_FROM..]);
    assert_eq!(NodeRef::opened(&open, &e).unwrap().count(), 2);

    // Another tag in the pointer: an older node, or one put there.
    let mut other = e;
    other.ptr.tag[3] ^= 1;
    assert_eq!(
        ClosedNode::parse(&b, &other).unwrap_err(),
        FormatError::Damaged("node: another tag")
    );
    // Nothing plain is accepted in an encrypted tree, and the other way round.
    assert!(NodeRef::parse(&b, &e).is_err());
    let plain_tree = Expect {
        tree: Tree::Plain(257),
        ..e
    };
    assert!(ClosedNode::parse(&b, &plain_tree).is_err());
    assert!(NodeRef::parse(&b, &plain_tree).is_err());
    assert_eq!(closed(&b, &plain_tree), "node: of a plain tree");
    let opened = NodeRef::opened(&open, &plain_tree).map(|_| ());
    assert_eq!(why(opened), "node: of a plain tree");
    let parsed = NodeRef::parse(&b, &e).map(|_| ());
    assert_eq!(why(parsed), "node: of an encrypted subvolume");
    // The CRC is asked before any key is used: another copy may be right.
    for at in [8, SEALED_FROM, BLOCK - 1] {
        let mut b = b;
        b[at] ^= 1;
        assert_eq!(closed(&b, &e), "node: CRC", "{at}");
    }
    // The tag of the tag tree stands in its own flag, and the owner is this
    // subvolume.
    for tree in [Tree::Tags(257), Tree::Encrypted(258)] {
        assert!(ClosedNode::parse(&b, &Expect { tree, ..e }).is_err());
    }
}

/// What a later version has written is said before anything is called damaged.
#[test]
fn a_later_kind_is_named_before_damage() {
    for tree in trees() {
        let e = expect(tree, 0, None);
        let good = leaf(&e, &[]);
        let with = |change: &dyn Fn(&mut Block, &mut TreePtr)| {
            let (mut b, mut e) = (good, e);
            change(&mut b, &mut e.ptr);
            parse(&mut b, &e).map(|_| ())
        };
        assert_eq!(with(&|_, _| ()), Ok(()));
        let unknown = |r| match r {
            Err(FormatError::Unsupported { number, .. }) => Some(number),
            Err(FormatError::Damaged(_)) => None,
            Ok(()) => panic!("accepted"),
        };
        let kind = with(&|b, p| {
            p.kind = 3;
            b[32] = 99;
        });
        assert_eq!(unknown(kind), Some(3));
        // Unknown flags, and an owner that is not the right one here.
        let flags = with(&|b, _| {
            b[49] |= 4;
            b[32..40].fill(0xee);
        });
        assert_eq!(unknown(flags), Some(4));
        // The pointer itself is asked too.
        for wrong in [
            &(|_: &mut Block, p: &mut TreePtr| p.kind = 0) as &dyn Fn(&mut Block, &mut TreePtr),
            &|b, p| {
                b[48] = 16;
                p.level = 16;
            },
            &|b, p| {
                b[24..32].fill(0);
                p.block = 0;
            },
            &|b, p| {
                b[40..48].fill(0);
                p.generation = 0;
            },
        ] {
            assert_eq!(unknown(with(wrong)), None);
        }
    }
}

/// Whatever the bytes are: no panic, and what is accepted can be read.
#[test]
fn changed_nodes_never_panic() {
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    let mut random = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x as usize
    };
    let mut accepted = 0;
    for round in 0..40_000 {
        let tree = trees()[round % 4];
        let level = (round / 4 % 3) as u8;
        let e = expect(tree, level, [None, Some(Limits::ALL)][round / 12 % 2]);
        let mut b = match level {
            0 => leaf(
                &e,
                &[(k(1), vec![1; 9]), (k(2), vec![]), (k(3), vec![3; 99])],
            ),
            _ => internal(&e, &[Key::FIRST, k(2), k(3)]),
        };
        for _ in 0..1 + random() % 3 {
            // Mostly where something stands.
            let at = if random() % 8 == 0 {
                random() % BLOCK
            } else {
                48 + random() % 240
            };
            b[at] = match random() % 3 {
                0 => b[at] ^ (1 << (random() % 8)),
                1 => [0, 1, 0xff][random() % 3],
                _ => random() as u8,
            };
        }
        if let Ok(n) = parse(&mut b, &e) {
            accepted += 1;
            assert_eq!(n.items().count() + n.children().count(), n.count());
            assert!(usize::from(n.fill()) <= BLOCK - tree.shape().entries());
            for i in 0..n.count() {
                let key = n.key(i).unwrap();
                assert_eq!(n.find(key), Ok(i));
                assert!(n.limits().contain(key));
            }
        }
    }
    assert!(accepted > 4_000, "{accepted}");
}
