// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Encrypted nodes with the engine's types: `closed_node`. The bytes themselves
//! are checked by `format::node_tests` and `format::vector_tests`.

use alloc::vec;
use alloc::vec::Vec;

use super::closed_node::{close, derive_node_key, open, plain_stands_here, stands_here};
use super::crypt::CIPHER_AES_256_GCM_SIV as CIPHER_GCM_SIV;
use super::crypt::{KEY_LEN, MasterKey, NodeKey};
use super::format::{
    BLOCK, FIRST_SUBVOL, Key, MAX_GENERATION, NODE_ENCRYPTED, NODE_PLAIN, TreePtr, put_u64,
};
use super::node::{Body, Expect, Node, TreeSort};
use super::tests::UUID;
use crate::error::NxfsError;
use crate::format::node::{NODE_OF_TAGS, OPEN_HEAD, SEALED_FROM, seal_node};

const OWNER: u64 = FIRST_SUBVOL + 1;
const AT: u64 = 1000;
const GENERATION: u64 = 7;
const SORTS: [TreeSort; 2] = [TreeSort::Encrypted, TreeSort::Tags];

fn key(seed: u8) -> NodeKey {
    let master = MasterKey::from_bytes(&[seed; KEY_LEN]).unwrap();
    derive_node_key(&master, CIPHER_GCM_SIV).unwrap()
}

fn leaf(sort: TreeSort, items: Vec<(Key, Vec<u8>)>) -> Node {
    Node {
        body: Body::Leaf(items),
        ..Node::empty(sort, OWNER)
    }
}

fn sample(sort: TreeSort) -> Node {
    leaf(
        sort,
        vec![
            (Key::new(256, 1, 0), vec![0xaa, 0xbb, 0xcc]),
            (Key::new(256, 2, 5), vec![]),
            (Key::new(300, 5, 4096), vec![0x5a; 128]),
        ],
    )
}

fn internal(sort: TreeSort, children: u64) -> Node {
    let child = |i: u64| {
        let key = if i == 0 {
            Key::MIN
        } else {
            Key::new(256 + i, 1, i * 16)
        };
        let ptr = TreePtr {
            crc: i as u32 * 77,
            tag: [i as u8 + 1; 16],
            fill: 100 + i as u16,
            ..TreePtr::open(100 + i, 1 + i % 3, 0, NODE_ENCRYPTED)
        };
        (key, ptr)
    };
    Node {
        level: 1,
        body: Body::Internal((0..children).map(child).collect()),
        ..Node::empty(sort, OWNER)
    }
}

/// The block of `n` at `(at, generation)`, and what asks for it.
fn closed_at(k: &NodeKey, n: &Node, at: u64, generation: u64) -> ([u8; BLOCK], Expect) {
    let mut b = [0; BLOCK];
    n.lay_out(&mut b, &UUID, at, generation).unwrap();
    let (crc, tag) = close(k, &mut b).unwrap();
    let ptr = TreePtr {
        crc,
        tag,
        ..TreePtr::open(at, generation, n.level, NODE_ENCRYPTED)
    };
    let e = if n.low == Key::MIN && n.high.is_none() {
        Expect::root(n.owner, ptr)
    } else {
        Expect::child(n.owner, ptr, n.low, n.high)
    };
    (b, e.of(n.sort))
}

fn closed(k: &NodeKey, n: &Node) -> ([u8; BLOCK], Expect) {
    closed_at(k, n, AT, GENERATION)
}

/// `open`, which must leave nothing of the node behind.
fn opened(k: &NodeKey, b: &[u8; BLOCK], e: &Expect) -> Result<Node, NxfsError> {
    let mut b = *b;
    let before = b;
    let r = open(k, &mut b, &UUID, e);
    // (Not touched at all, if the open part says already that it is another.)
    assert!(b == before || b[SEALED_FROM..].iter().all(|&x| x == 0));
    assert!(r.is_err() || b != before);
    r
}

/// The changed block with a right CRC, and `e` that asks for it: what somebody
/// can do who has the device and not the key.
fn forged(mut b: [u8; BLOCK], e: Expect) -> ([u8; BLOCK], Expect) {
    let crc = seal_node(&mut b);
    (b, Expect { crc, ..e })
}

#[test]
fn a_closed_node_is_opened_again() {
    let k = key(3);
    for sort in SORTS {
        let high = Some(Key::new(400, 0, 0));
        let bounded = Node {
            low: Key::new(256, 0, 0),
            high,
            ..sample(sort)
        };
        for n in [
            Node::empty(sort, OWNER),
            sample(sort),
            bounded,
            internal(sort, 1),
            internal(sort, 69),
        ] {
            let (b, e) = closed(&k, &n);
            assert_eq!(opened(&k, &b, &e).unwrap(), n);
            assert_eq!(b, closed(&k, &n).0, "the same again");
            if let Body::Leaf(items) = &n.body
                && let Some((_, v)) = items.last()
            {
                assert!(!b.windows(v.len()).any(|w| w == v), "readable");
            }
        }
    }
}

#[test]
fn a_node_takes_what_the_format_allows_and_no_byte_more() {
    let k = key(4);
    let mut b = [0; BLOCK];
    for sort in SORTS {
        let room = 4096 - 120;
        assert_eq!(sort.room(), room);
        let full = |more: usize| {
            let v = vec![0x77; (room - 2 * 21) / 2 + more];
            leaf(
                sort,
                vec![
                    (Key::new(256, 5, 0), vec![0x33; (room - 2 * 21) / 2]),
                    (Key::new(257, 5, 0), v),
                ],
            )
        };
        assert!(full(0).fits());
        let (closed_full, e) = closed(&k, &full(0));
        assert_eq!(opened(&k, &closed_full, &e).unwrap(), full(0));
        for n in [full(1), internal(sort, 70)] {
            assert!(!n.fits());
            assert!(n.lay_out(&mut b, &UUID, AT, GENERATION).is_err());
        }
    }
}

/// The parent has the tag of its child: an older node, written to the same
/// block by the same generation before a power cut, is not taken for it.
#[test]
fn an_older_node_is_not_taken_for_the_present_one() {
    let k = key(7);
    let one = |s: &[u8]| {
        let item = (Key::new(256, 1, 0), s.to_vec());
        closed(&k, &leaf(TreeSort::Encrypted, vec![item]))
    };
    let ((a, ask_a), (b, ask_b)) = (one(b"one"), one(b"two"));
    assert_ne!(ask_a.tag, ask_b.tag);
    assert!(opened(&k, &a, &ask_a).is_ok());
    assert_eq!(opened(&k, &a, &ask_b), Err(NxfsError::Corrupted));
    // Also if the CRC, which proves nothing, were the same.
    let same_crc = Expect {
        crc: ask_a.crc,
        ..ask_b
    };
    assert_eq!(opened(&k, &a, &same_crc), Err(NxfsError::Corrupted));
    // Nor with the tag of the other in its header.
    let mut c = b;
    c[OPEN_HEAD..SEALED_FROM].copy_from_slice(&ask_a.tag);
    let (c, ask) = forged(c, ask_a);
    assert_eq!(opened(&k, &c, &ask), Err(NxfsError::Corrupted));
}

#[test]
fn every_changed_byte_is_noticed_even_with_a_right_crc() {
    let k = key(5);
    let (b, e) = closed(&k, &sample(TreeSort::Encrypted));
    for at in (0..SEALED_FROM).chain((SEALED_FROM..BLOCK).step_by(61)) {
        let mut x = b;
        x[at] ^= 1;
        assert_eq!(opened(&k, &x, &e), Err(NxfsError::Corrupted), "byte {at}");
        if (4..8).contains(&at) {
            continue; // the CRC itself
        }
        let (x, ask) = forged(x, e);
        assert!(opened(&k, &x, &ask).is_err(), "byte {at}, right CRC");
    }
}

/// Every field that the header has in the clear is bound to the content: a node
/// is not opened in another place, even if header and pointer agree.
#[test]
fn a_node_is_not_opened_as_another_one() {
    let k = key(6);
    let (b, e) = closed(&k, &sample(TreeSort::Encrypted));
    type Change = fn(&mut [u8; BLOCK], &mut Expect);
    let changes: [(&str, Change); 5] = [
        ("block", |b, e| {
            put_u64(b, 24, AT + 1);
            e.block += 1;
        }),
        ("owner", |b, e| {
            put_u64(b, 32, OWNER + 1);
            e.owner += 1;
        }),
        ("generation", |b, e| {
            put_u64(b, 40, GENERATION + 1);
            e.generation += 1;
        }),
        ("level", |b, e| {
            b[48] = 1;
            e.level = 1;
        }),
        ("tag tree", |b, e| {
            b[49] = NODE_OF_TAGS;
            e.sort = TreeSort::Tags;
        }),
    ];
    for (what, change) in changes {
        let (mut x, mut ask) = (b, e);
        change(&mut x, &mut ask);
        let (x, ask) = forged(x, ask);
        assert_eq!(opened(&k, &x, &ask), Err(NxfsError::Corrupted), "{what}");
        // Nor as it is.
        let ask = Expect { crc: e.crc, ..ask };
        assert_eq!(opened(&k, &b, &ask), Err(NxfsError::Corrupted), "{what}");
    }
    for ask in [
        Expect {
            low: Key::new(1, 0, 0),
            root: false,
            ..e
        },
        Expect {
            high: Some(Key::new(299, 0, 0)),
            root: false,
            ..e
        },
    ] {
        assert!(opened(&k, &b, &ask).is_err(), "other limits");
    }
    assert_eq!(opened(&key(8), &b, &e), Err(NxfsError::Corrupted));
}

#[test]
fn a_plain_node_is_never_taken_for_an_encrypted_one() {
    let k = key(9);
    let n = Node {
        sort: TreeSort::Plain,
        ..sample(TreeSort::Encrypted)
    };
    let mut b = [0; BLOCK];
    n.lay_out(&mut b, &UUID, AT, GENERATION).unwrap();
    let crc = seal_node(&mut b);
    for kind in [NODE_PLAIN, NODE_ENCRYPTED] {
        let ptr = TreePtr {
            crc,
            ..TreePtr::open(AT, GENERATION, 0, kind)
        };
        for sort in SORTS {
            let e = Expect::root(OWNER, ptr).of(sort);
            assert_eq!(opened(&k, &b, &e), Err(NxfsError::Corrupted));
        }
        let at = (AT, 0, GENERATION);
        assert!(stands_here(&b, &UUID, OWNER, at, None).is_err());
        assert!(stands_here(&b, &UUID, OWNER, at, Some(&ptr)).is_err());
    }
    assert!(plain_stands_here(&b, &UUID, OWNER, (AT, 0, GENERATION)));
    for (owner, at) in [
        (OWNER + 1, (AT, 0, GENERATION)),
        (OWNER, (AT + 1, 0, GENERATION)),
        (OWNER, (AT, 1, GENERATION)),
        (OWNER, (AT, 0, GENERATION + 1)),
    ] {
        assert!(!plain_stands_here(&b, &UUID, owner, at));
    }
    b[BLOCK - 1] ^= 1;
    assert!(!plain_stands_here(&b, &UUID, OWNER, (AT, 0, GENERATION)));
}

/// Without a key: which node it is, tells the open part.
#[test]
fn a_locked_node_is_recognised_by_its_open_part() {
    let k = key(10);
    let at = (AT, 0, GENERATION);
    for sort in SORTS {
        let (b, e) = closed(&k, &sample(sort));
        assert!(!plain_stands_here(&b, &UUID, OWNER, at));
        assert!(stands_here(&b, &UUID, OWNER, at, None).is_ok());
        // The subvolume item points to the subvolume tree, never to the tag tree.
        let root = stands_here(&b, &UUID, OWNER, at, Some(&e.ptr()));
        assert_eq!(root.is_ok(), sort == TreeSort::Encrypted);

        for (owner, at) in [
            (OWNER + 1, at),
            (OWNER, (AT + 1, 0, GENERATION)),
            (OWNER, (AT, 1, GENERATION)),
            (OWNER, (AT, 0, GENERATION + 1)),
        ] {
            assert!(stands_here(&b, &UUID, owner, at, None).is_err());
        }
        let mut other = UUID;
        other[3] ^= 1;
        assert!(stands_here(&b, &other, OWNER, at, None).is_err());

        let mut wrong = e.ptr();
        wrong.tag[15] ^= 1;
        assert!(stands_here(&b, &UUID, OWNER, at, Some(&wrong)).is_err());
        let mut wrong = e.ptr();
        wrong.crc ^= 1;
        assert!(stands_here(&b, &UUID, OWNER, at, Some(&wrong)).is_err());

        let mut x = b;
        x[BLOCK - 1] ^= 1;
        assert!(stands_here(&x, &UUID, OWNER, at, None).is_err());
    }
}

/// A node that cannot get a nonce of its own is not written in any form.
#[test]
fn a_node_outside_the_nonces_is_refused() {
    let k = key(11);
    for (at, generation) in [(1 << 48, 1), (AT, 0), (AT, MAX_GENERATION + 1), (63, 1)] {
        let mut b = [0; BLOCK];
        // (`lay_out` may refuse it already.)
        if sample(TreeSort::Encrypted)
            .lay_out(&mut b, &UUID, at, generation)
            .is_ok()
        {
            assert!(close(&k, &mut b).is_err(), "{at}, {generation}");
            assert_eq!(b, [0; BLOCK], "nothing readable is left");
        }
    }
}

/// What a later version writes into reserved bytes stays there.
#[test]
fn reserved_bytes_are_kept() {
    let k = key(12);
    for sort in SORTS {
        let n = Node {
            kept: core::array::from_fn(|i| i as u8 + 1),
            ..sample(sort)
        };
        let (b, e) = closed(&k, &n);
        assert_eq!(b[51], 1);
        assert_eq!(opened(&k, &b, &e).unwrap(), n);
    }
}
