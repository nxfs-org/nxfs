// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Encrypted nodes: what is done with the key of a subvolume (ENCRYPTION 6).
//! Which bytes are a node, and which node a pointer means, `format::node` says.
//!
//! No randomness, no `std`. The cipher works in the block that the caller has;
//! where it held a decrypted node, it is zeroed before a function here returns.

use zeroize::Zeroize;

use super::crypt::{
    MasterKey, TAG_LEN, aes_256_gcm_siv_decrypt_detached, aes_256_gcm_siv_encrypt_detached,
    derive_key,
};
use super::format::{BLOCK, NODE_PLAIN, Result, TreePtr};
use super::node::{Expect, Node, TreeSort};
use crate::error::NxfsError;
use crate::format::fields::Field;
use crate::format::node::{
    ClosedNode, Expect as OnDisk, HeadRef, Limits, NODE_OF_TAGS, NodeRef, OPEN_HEAD, SEALED_FROM,
    Tree, seal_node,
};
use crate::format::sealed::{NODE_KEY, node_aad, nonce};

pub use super::crypt::NodeKey;

/// The node key of a subvolume.
#[inline(never)]
pub fn derive_node_key(master: &MasterKey, cipher: u8) -> Result<NodeKey> {
    let mut key = NodeKey::try_new_zeroed()?;
    derive_key(master, NODE_KEY, cipher, key.as_mut_bytes())?;
    Ok(key)
}

/// Encrypts the node that `Node::lay_out` has written to `b`, and returns its
/// CRC and tag, which belong into the pointer to it. After an error `b` holds
/// nothing of the node.
#[inline(never)]
pub(super) fn close(key: &NodeKey, b: &mut [u8; BLOCK]) -> Result<(u32, [u8; TAG_LEN])> {
    let r = encrypt(key, b);
    if r.is_err() {
        b.zeroize();
    }
    r
}

fn encrypt(key: &NodeKey, b: &mut [u8; BLOCK]) -> Result<(u32, [u8; TAG_LEN])> {
    let head = HeadRef::over(b)?;
    let nonce = nonce(head.block(), head.generation())?;
    let aad = node_aad(b);
    let tag =
        aes_256_gcm_siv_encrypt_detached(key.as_bytes(), &nonce, &aad, &mut b[SEALED_FROM..])?;
    tag.put(b, OPEN_HEAD);
    Ok((seal_node(b), tag))
}

/// The encrypted node in `b`, if it is the one that `exp` means and `key` opens
/// it. `b` holds nothing of the node afterwards.
#[inline(never)]
pub(super) fn open(
    key: &NodeKey,
    b: &mut [u8; BLOCK],
    uuid: &[u8; 16],
    exp: &Expect,
) -> Result<Node> {
    let on_disk = exp.on_disk(uuid);
    let closed = ClosedNode::parse(b, &on_disk)?;
    let nonce = nonce(exp.block, exp.generation)?;
    let (aad, tag) = (node_aad(b), closed.tag());
    let r =
        aes_256_gcm_siv_decrypt_detached(key.as_bytes(), &nonce, &aad, &mut b[SEALED_FROM..], &tag)
            .map_err(|e| match e {
                NxfsError::NoMem => e,
                _ => NxfsError::Corrupted,
            })
            .and_then(|()| Node::of(&NodeRef::opened(b, &on_disk)?, exp));
    b[SEALED_FROM..].zeroize();
    r
}

/// Whether `b` is an encrypted node of `owner`, as far as this can be seen
/// without its key and its parent: `at` its place, level and generation, from
/// its extent item. `root` is the pointer in the subvolume item, if `b` is to be
/// the node it means.
pub(super) fn stands_here(
    b: &[u8; BLOCK],
    uuid: &[u8; 16],
    owner: u64,
    at: (u64, u8, u64),
    root: Option<&TreePtr>,
) -> Result<()> {
    let (block, level, generation) = at;
    let head = HeadRef::over(b)?;
    let sort = if head.flags() & NODE_OF_TAGS != 0 {
        TreeSort::Tags
    } else {
        TreeSort::Encrypted
    };
    let itself = TreePtr {
        crc: head.crc(),
        tag: Field::get(b, OPEN_HEAD),
        ..TreePtr::open(block, generation, level, sort.kind())
    };
    let exp = match root {
        // The root of the tag tree is found from inside.
        Some(p) if !p.same_node(&itself) => return Err(NxfsError::Corrupted),
        Some(p) => Expect::root(owner, *p).of(TreeSort::Encrypted),
        None => Expect::root(owner, itself).of(sort),
    };
    ClosedNode::parse(b, &exp.on_disk(uuid))?;
    Ok(())
}

/// Whether `b` is a good plain node of `owner` that belongs there: `at` as in
/// `stands_here`.
pub(super) fn plain_stands_here(
    b: &[u8; BLOCK],
    uuid: &[u8; 16],
    owner: u64,
    at: (u64, u8, u64),
) -> bool {
    let (block, level, generation) = at;
    HeadRef::over(b).is_ok_and(|head| {
        let itself = OnDisk {
            volume_uuid: *uuid,
            tree: Tree::Plain(owner),
            ptr: TreePtr {
                crc: head.crc(),
                ..TreePtr::open(block, generation, level, NODE_PLAIN)
            },
            limits: Some(Limits::ALL),
            later: false,
        };
        NodeRef::parse(b, &itself).is_ok_and(|n| n.owner() == owner)
    })
}
