#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade

"""NXFS v1 image corruption tool: legacy random mode + targeted B-tree mode.

Legacy random-byte mode (backward compatible with existing run-tests.sh):
    corrupt.py <seed> <src.img> <dst.img>

Targeted B-tree metadata-node modes:
    corrupt.py list <src.img> [--json]
    corrupt.py plan <src.img> [--seed N] [--json]
    corrupt.py target <src.img> <dst.img> --tree <fs|root|...>
                      --role <root|internal|leaf> --damage <KIND>
                      [--seed N] [--block B] [--root-ino-leaf] [--no-fallback]
    corrupt.py target <src.img> <dst.img> --damage link_count --ino N
    corrupt.py self-test
"""

import argparse
import io
import json
import os
import random
import shutil
import struct
import sys

# ---------------------------------------------------------------------------
# Disk format v1 constants (docs/v1/FORMAT.md and src/format/)
# ---------------------------------------------------------------------------

# FORMAT.md §0 Conventions, §1 Layout of a device, §10 Limits
BLOCK = 4096
RING_SLOTS = 16
RING_A = 17
FIRST_DATA_BLOCK = 64
TAIL_BLOCKS = 1 + RING_SLOTS  # 17: last label + commit ring B
MIN_TOTAL_BLOCKS = 4096
MAX_TOTAL_BLOCKS = 1 << 48
MAX_GENERATION = (1 << 48) - 1
MIN_GROUP_BLOCKS = 1 << 15
MAX_GROUP_BLOCKS = 1 << 18
MAX_LEVEL = 15
MAX_TREE_DEPTH = MAX_LEVEL + 1  # 16

# FORMAT.md §2 Label
LABEL_MAGIC = b"NXFSLBL\x00"
LABEL_BLOCKS_FRONT = (16, 48)
LABEL_LEN = 128
FORMAT_EPOCH = 1
LABEL_VERSION = 1
CHECKSUM_KIND_CRC32C = 1
BLOCK_LOG2 = 12
NODE_LOG2 = 12
END_DEVICE = 0xFFFF

LABEL_OFF_MAGIC = 0
LABEL_OFF_FORMAT_EPOCH = 8
LABEL_OFF_LABEL_VERSION = 10
LABEL_OFF_FIXED_LEN = 12
LABEL_OFF_CHECKSUM_KIND = 14
LABEL_OFF_VOLUME_UUID = 16
LABEL_OFF_DEVICE_UUID = 32
LABEL_OFF_DEVICE_ID = 48
LABEL_OFF_BLOCK_LOG2 = 50
LABEL_OFF_NODE_LOG2 = 51
LABEL_OFF_RING_SLOTS = 52
LABEL_OFF_SELF_BLOCK = 56
LABEL_OFF_FORMAT_BLOCKS = 64
LABEL_OFF_FORMAT_TIME = 72
LABEL_OFF_GROUP_BLOCKS = 96
LABEL_CRC_AT = BLOCK - 4  # 4092: CRC32C of bytes [0, 4092)

# FORMAT.md §3 Commit slot (§3.1 Fixed part, §3.2 Records)
SLOT_MAGIC = b"NXFSCMT\x00"
SLOT_VERSION = 1
SLOT_FIXED_LEN = 512
SLOT_RECORDS_END = 4088
SLOT_CRC_AT = BLOCK - 4  # 4092: CRC32C of bytes [0, 4092)
SLOT_CLEAN = 1 << 0
SLOT_DEGRADED = 1 << 1
SLOT_WORK = 1 << 2

SLOT_OFF_MAGIC = 0
SLOT_OFF_VERSION = 8
SLOT_OFF_FIXED_LEN = 10
SLOT_OFF_FLAGS = 12
SLOT_OFF_VOLUME_UUID = 16
SLOT_OFF_GENERATION = 32
SLOT_OFF_TOTAL_BLOCKS = 40
SLOT_OFF_INCOMPAT = 48
SLOT_OFF_RO_COMPAT = 80
SLOT_OFF_COMPAT = 112
SLOT_OFF_ROOT_TREE = 144
SLOT_OFF_EXTENT_TREE = 168
SLOT_OFF_GROUP_TREE = 192
SLOT_OFF_DEVICE_TREE = 216
SLOT_OFF_USED_BLOCKS = 240
SLOT_OFF_RESERVE_BLOCKS = 248
SLOT_OFF_NEXT_SUBVOL_ID = 256
SLOT_OFF_COMMIT_SEC = 264
SLOT_OFF_COMMIT_NSEC = 272
SLOT_OFF_MOUNT_COUNT = 280
SLOT_OFF_PARENT_ID = 288
SLOT_OFF_SESSION_ID = 296
SLOT_OFF_PUBLIC_UUID = 304
SLOT_OFF_TREES_ID = 320
SLOT_OFF_PARENT_TREES_ID = 328
SLOT_OFF_NODES = 336
SLOT_OFF_EXTENT_ITEMS = 384
SLOT_OFF_MAX_HEIGHT = 392
SLOT_OFF_MAX_TAG_HEIGHT = 393
FEATURE_SET_BYTES = 32

RECORD_HEADER_LEN = 8
RECORD_FEATURES = 1
RECORD_NAME = 2
RECORD_GROWN = 3
RECORD_MEMBERS = 16
RECORD_SYSTEM_CHUNKS = 17
KNOWN_RECORDS = {
    RECORD_FEATURES: (0, 1),
    RECORD_NAME: (0, 1),
    RECORD_MEMBERS: (2, 1),
    RECORD_SYSTEM_CHUNKS: (2, 1),
}

# FORMAT.md §11 Registry (incompat feature bits)
FIRST_LOCAL_BIT = 128
POOL_FEATURE_BIT = 0
RAIDZ_FEATURE_BIT = 1
LZ4_FEATURE_BIT = 128
ENCRYPTION_FEATURE_BIT = 129
KNOWN_INCOMPAT_BITS = {
    POOL_FEATURE_BIT,
    RAIDZ_FEATURE_BIT,
    LZ4_FEATURE_BIT,
    ENCRYPTION_FEATURE_BIT,
}

# FORMAT.md §4 Tree pointer
PTR_LEN = 24
TAGGED_PTR_LEN = 40
NODE_PLAIN = 1
NODE_ENCRYPTED = 2

PTR_OFF_BLOCK = 0
PTR_OFF_GENERATION = 8
PTR_OFF_CRC = 16
PTR_OFF_LEVEL = 20
PTR_OFF_KIND = 21
PTR_OFF_FILL = 22
PTR_OFF_TAG = 24

# FORMAT.md §5 Node (plain node layout)
NODE_MAGIC = b"NXFN"
ENCRYPTED_NODE_MAGIC = b"NXFE"
NODE_VERSION = 1
NODE_OF_TAGS = 1 << 1
HEADER_LEN = 96
MAX_ITEM = 1967

NODE_OFF_MAGIC = 0
NODE_OFF_CRC = 4
NODE_CRC_FROM = 8  # CRC32C of bytes [8, 4096)
NODE_OFF_VOLUME_UUID = 8
NODE_OFF_BLOCK = 24
NODE_OFF_OWNER = 32
NODE_OFF_GENERATION = 40
NODE_OFF_LEVEL = 48
NODE_OFF_FLAGS = 49
NODE_OFF_VERSION = 50
NODE_OFF_RES51 = 51
NODE_OFF_COUNT = 52
NODE_OFF_ENTRY_LEN = 54
NODE_OFF_LOW = 56
NODE_OFF_HIGH = 73
NODE_OFF_RES90 = 90

# FORMAT.md §5 & §6 Keys
KEY_LEN = 17
LEAF_ENTRY = KEY_LEN + 4  # 21
INTERNAL_ENTRY = KEY_LEN + PTR_LEN  # 41
MAX_LEAF_ENTRIES = (BLOCK - HEADER_LEN) // LEAF_ENTRY  # 190
MAX_INTERNAL = (BLOCK - HEADER_LEN) // INTERNAL_ENTRY  # 97

# FORMAT.md §7 Trees & §11 Registry
ROOT_TREE = 1
EXTENT_TREE = 2
GROUP_TREE = 3
CSUM_TREE = 4
DEVICE_TREE = 6
FIRST_LATER_TREE = 16
FIRST_SUBVOL = 256
END_SUBVOL = 1 << 47
ROOT_INO = 256

T_INODE = 1
T_INODE_REF = 2
T_DIR_HASH = 3
T_DIR_INDEX = 4
T_EXTENT_DATA = 5
T_XATTR = 6
T_INODE_EXTREF = 7
T_CRYPT_META = 8
T_PENDING = 10
T_ROOT_ITEM = 20
T_SUBVOL = 21
T_DEFAULT_SUBVOL = 22
T_RECEIVED = 23
T_CRYPT_ROOT = 24
T_SALVAGE = 25
T_EXTENT = 30
T_GROUP = 31
T_CSUM = 50
T_CRYPT_TAG = 51

# FORMAT.md §7.1 Root item & Subvolume item
ROOT_ITEM_LEN = 48
ROOT_ITEM_OFF_TREE = 0
SUBVOL_ITEM_FIXED_LEN = 176
SUBVOL_OFF_TREE = 0
SUBVOL_OFF_FLAGS = 84
SUBVOL_FLAG_ENCRYPTED = 1 << 3

# FORMAT.md §7.2 Extent item; that of a node has the key (block, EXTENT, 1)
EXTENT_ITEM_LEN = 56
EXTENT_OFF_CRC = 20
EXTENT_IS_NODE = 1 << 1

# FORMAT.md §7.7 Inode item
INODE_LEN = 160
INODE_NLINK = 44
INODE_FLAGS = 56

KEY_MIN = (0, 0, 0)
KEY_MAX = (0xFFFFFFFFFFFFFFFF, 0xFF, 0xFFFFFFFFFFFFFFFF)
KEY_MAX_BYTES = b"\xff" * KEY_LEN

READ_VISITED_TYPES = {T_INODE, T_DIR_HASH, T_DIR_INDEX, T_EXTENT_DATA}
PREFERRED_LEAF_VALUE_TYPES = (T_INODE, T_DIR_INDEX, T_DIR_HASH, T_EXTENT_DATA)
ROOT_MOUNT_VALUE_TYPES = (T_SUBVOL, T_ROOT_ITEM, T_DEFAULT_SUBVOL)

TREE_NAMES = {
    ROOT_TREE: "root",
    EXTENT_TREE: "extent",
    GROUP_TREE: "group",
    CSUM_TREE: "checksum",
}

INTERNAL_DAMAGES = (
    "crc",
    "level",
    "flags",
    "node_version",
    "entry_len",
    "owner",
    "fence_low",
    "fence_high",
    "item_count",
    "item_count_zero",
    "key_order",
    "key_max",
    "child_block_oob",
    "child_self_loop",
    "child_misdirected",
    "child_level",
    "child_kind",
    "child_gen",
    "child_sep_first",
)

LEAF_DAMAGES = (
    "crc",
    "level",
    "flags",
    "node_version",
    "entry_len",
    "owner",
    "fence_low",
    "fence_high",
    "item_count",
    "val_offset_dir",
    "val_offset_oob",
    "val_overlap",
    "key_order",
    "key_max",
    "leaf_value",
)

# One inode (--ino) in a leaf that is valid otherwise; not part of the plan.
INODE_DAMAGES = ("link_count", "later_flag")

ALL_DAMAGES = sorted(set(INTERNAL_DAMAGES) | set(LEAF_DAMAGES) | set(INODE_DAMAGES))


def _make_crc32c_table():
    tbl = []
    for i in range(256):
        c = i
        for _ in range(8):
            c = ((c >> 1) ^ 0x82F63B78) if (c & 1) else (c >> 1)
        tbl.append(c)
    return tbl


_CRC32C_TABLE = _make_crc32c_table()


def crc32c(data):
    """CRC32C (Castagnoli), seed 0xFFFFFFFF, final XOR 0xFFFFFFFF."""
    crc = 0xFFFFFFFF
    tbl = _CRC32C_TABLE
    for b in data:
        crc = tbl[(crc ^ b) & 0xFF] ^ (crc >> 8)
    return crc ^ 0xFFFFFFFF


def recompute_node_crc(blk):
    struct.pack_into("<I", blk, NODE_OFF_CRC, crc32c(memoryview(blk)[NODE_CRC_FROM:]))


def recompute_slot_crc(blk):
    struct.pack_into("<I", blk, SLOT_CRC_AT, crc32c(memoryview(blk)[:SLOT_CRC_AT]))


def decode_key(buf, off):
    return struct.unpack_from("<QBQ", buf, off)


def encode_key(key):
    return struct.pack("<QBQ", key[0], key[1], key[2])


def decode_ptr(buf, off, tagged=False):
    block, gen, crc, level, kind, fill = struct.unpack_from("<QQIBBH", buf, off)
    if block == 0:
        return {
            "block": 0,
            "generation": 0,
            "crc": 0,
            "level": 0,
            "kind": 0,
            "fill": 0,
            "tag": b"\x00" * 16,
        }
    if kind not in (NODE_PLAIN, NODE_ENCRYPTED) or level > MAX_LEVEL or gen == 0 or gen > MAX_GENERATION:
        return None
    tag = bytes(buf[off + PTR_LEN : off + TAGGED_PTR_LEN]) if (tagged and kind == NODE_ENCRYPTED) else b"\x00" * 16
    return {
        "block": block,
        "generation": gen,
        "crc": crc,
        "level": level,
        "kind": kind,
        "fill": fill,
        "tag": tag,
    }


def encode_ptr(ptr):
    return struct.pack(
        "<QQIBBH",
        ptr["block"],
        ptr["generation"],
        ptr["crc"],
        ptr["level"],
        ptr["kind"],
        ptr["fill"],
    )


def owner_ok(node_owner, expected_owner):
    return node_owner == expected_owner or (
        expected_owner >= FIRST_SUBVOL and FIRST_SUBVOL <= node_owner < END_SUBVOL
    )


def key_in_range(k, low, high):
    return k >= low and (high is None or k < high) and k != KEY_MAX


def read_block(f, block):
    f.seek(block * BLOCK)
    data = f.read(BLOCK)
    if len(data) != BLOCK:
        raise ValueError(f"short read at block {block}")
    return data


def _feature_bits(bitset):
    bits = []
    for byte_idx, val in enumerate(bitset):
        if val:
            for bit in range(8):
                if val & (1 << bit):
                    bits.append(byte_idx * 8 + bit)
    return bits


def decode_label(blk, place):
    if len(blk) != BLOCK or blk[LABEL_OFF_MAGIC : LABEL_OFF_MAGIC + 8] != LABEL_MAGIC:
        return None, None
    if struct.unpack_from("<I", blk, LABEL_CRC_AT)[0] != crc32c(blk[:LABEL_CRC_AT]):
        return None, None

    format_epoch = struct.unpack_from("<H", blk, LABEL_OFF_FORMAT_EPOCH)[0]
    checksum_kind = blk[LABEL_OFF_CHECKSUM_KIND]
    block_log2 = blk[LABEL_OFF_BLOCK_LOG2]
    node_log2 = blk[LABEL_OFF_NODE_LOG2]
    ring_slots = blk[LABEL_OFF_RING_SLOTS]
    for what, got, known in (
        ("format_epoch", format_epoch, FORMAT_EPOCH),
        ("checksum_kind", checksum_kind, CHECKSUM_KIND_CRC32C),
        ("block_log2", block_log2, BLOCK_LOG2),
        ("node_log2", node_log2, NODE_LOG2),
        ("ring_slots", ring_slots, RING_SLOTS),
    ):
        if got != known:
            return None, f"unsupported label {what}={got}"

    self_block = struct.unpack_from("<Q", blk, LABEL_OFF_SELF_BLOCK)[0]
    fixed_len = struct.unpack_from("<H", blk, LABEL_OFF_FIXED_LEN)[0]
    volume_uuid = blk[LABEL_OFF_VOLUME_UUID : LABEL_OFF_VOLUME_UUID + 16]
    device_uuid = blk[LABEL_OFF_DEVICE_UUID : LABEL_OFF_DEVICE_UUID + 16]
    device_id = struct.unpack_from("<H", blk, LABEL_OFF_DEVICE_ID)[0]
    format_blocks = struct.unpack_from("<Q", blk, LABEL_OFF_FORMAT_BLOCKS)[0]
    format_time = struct.unpack_from("<q", blk, LABEL_OFF_FORMAT_TIME)[0]
    group_blocks = struct.unpack_from("<I", blk, LABEL_OFF_GROUP_BLOCKS)[0]

    if (
        self_block != place
        or fixed_len < LABEL_LEN
        or volume_uuid == b"\x00" * 16
        or device_uuid == b"\x00" * 16
        or format_blocks < MIN_TOTAL_BLOCKS
        or format_blocks > MAX_TOTAL_BLOCKS
        or device_id == END_DEVICE
        or group_blocks == 0
        or (group_blocks & (group_blocks - 1)) != 0
        or group_blocks < MIN_GROUP_BLOCKS
        or group_blocks > MAX_GROUP_BLOCKS
    ):
        return None, None

    return {
        "uuid": volume_uuid,
        "device_uuid": device_uuid,
        "device_id": device_id,
        "format_blocks": format_blocks,
        "format_time": format_time,
        "group_blocks": group_blocks,
    }, None


def is_foreign_slot(blk, volume_uuid):
    return (
        len(blk) == BLOCK
        and blk[SLOT_OFF_MAGIC : SLOT_OFF_MAGIC + 8] == SLOT_MAGIC
        and struct.unpack_from("<I", blk, SLOT_CRC_AT)[0] == crc32c(blk[:SLOT_CRC_AT])
        and blk[SLOT_OFF_VOLUME_UUID : SLOT_OFF_VOLUME_UUID + 16] != volume_uuid
    )


def _check_slot_records(blk, fixed_len):
    if fixed_len < SLOT_FIXED_LEN or fixed_len > SLOT_RECORDS_END or (fixed_len % 8) != 0:
        return False, False
    at = fixed_len
    seen_tags = set()
    refused = False
    while at + RECORD_HEADER_LEN <= SLOT_RECORDS_END:
        tag = struct.unpack_from("<H", blk, at)[0]
        if tag == 0:
            break
        rclass = blk[at + 2]
        rver = blk[at + 3]
        rlen = struct.unpack_from("<I", blk, at + 4)[0]
        if rlen > SLOT_RECORDS_END:
            return False, False
        end = at + RECORD_HEADER_LEN + ((rlen + 7) & ~7)
        if end > SLOT_RECORDS_END or tag in seen_tags:
            return False, False
        seen_tags.add(tag)
        if tag in KNOWN_RECORDS:
            kclass, kver = KNOWN_RECORDS[tag]
            if rclass != kclass or rver == 0:
                return False, False
            if rver > kver:
                refused = True
        else:
            if rclass not in (0, 1):
                refused = True
        at = end
    return True, refused


def decode_slot(blk, label, index, dev_blocks):
    if len(blk) != BLOCK or blk[SLOT_OFF_MAGIC : SLOT_OFF_MAGIC + 8] != SLOT_MAGIC:
        return None
    if struct.unpack_from("<I", blk, SLOT_CRC_AT)[0] != crc32c(blk[:SLOT_CRC_AT]):
        return None
    if blk[SLOT_OFF_VOLUME_UUID : SLOT_OFF_VOLUME_UUID + 16] != label["uuid"]:
        return None
    gen = struct.unpack_from("<Q", blk, SLOT_OFF_GENERATION)[0]
    if gen == 0 or gen > MAX_GENERATION or (gen % RING_SLOTS) != index:
        return None

    incompat_bytes = blk[SLOT_OFF_INCOMPAT : SLOT_OFF_INCOMPAT + FEATURE_SET_BYTES]
    incompat_bits = _feature_bits(incompat_bytes)
    if POOL_FEATURE_BIT in incompat_bits:
        raise ValueError("pool images are not supported by targeted single-device corrupt.py")
    if RAIDZ_FEATURE_BIT in incompat_bits:
        raise ValueError("raidz images are not supported by targeted single-device corrupt.py")

    for bit in incompat_bits:
        if bit < FIRST_LOCAL_BIT and bit not in KNOWN_INCOMPAT_BITS:
            return None

    fixed_len = struct.unpack_from("<H", blk, SLOT_OFF_FIXED_LEN)[0]
    rec_ok, rec_refused = _check_slot_records(blk, fixed_len)
    if not rec_ok or rec_refused:
        return None

    total_blocks = struct.unpack_from("<Q", blk, SLOT_OFF_TOTAL_BLOCKS)[0]
    if total_blocks < MIN_TOTAL_BLOCKS or total_blocks > min(MAX_TOTAL_BLOCKS, dev_blocks):
        return None
    data_end = total_blocks - TAIL_BLOCKS
    space = data_end - FIRST_DATA_BLOCK

    used_blocks = struct.unpack_from("<Q", blk, SLOT_OFF_USED_BLOCKS)[0]
    reserve_blocks = struct.unpack_from("<Q", blk, SLOT_OFF_RESERVE_BLOCKS)[0]
    next_subvol_id = struct.unpack_from("<Q", blk, SLOT_OFF_NEXT_SUBVOL_ID)[0]
    if (
        used_blocks > space
        or reserve_blocks > space
        or next_subvol_id <= FIRST_SUBVOL
        or next_subvol_id > END_SUBVOL
    ):
        return None

    root_ptr = decode_ptr(blk, SLOT_OFF_ROOT_TREE)
    extent_ptr = decode_ptr(blk, SLOT_OFF_EXTENT_TREE)
    group_ptr = decode_ptr(blk, SLOT_OFF_GROUP_TREE)
    device_ptr = decode_ptr(blk, SLOT_OFF_DEVICE_TREE)
    nodes = struct.unpack_from("<6Q", blk, SLOT_OFF_NODES)
    extent_items = struct.unpack_from("<Q", blk, SLOT_OFF_EXTENT_ITEMS)[0]
    max_height = blk[SLOT_OFF_MAX_HEIGHT]
    max_tag_height = blk[SLOT_OFF_MAX_TAG_HEIGHT]

    for idx, p in enumerate((root_ptr, extent_ptr, group_ptr)):
        if (
            p is None
            or p["block"] < FIRST_DATA_BLOCK
            or p["block"] >= data_end
            or p["kind"] != NODE_PLAIN
            or p["generation"] == 0
            or p["generation"] > gen
            or nodes[idx] == 0
            or nodes[idx] > used_blocks
        ):
            return None
    if device_ptr is None or device_ptr["block"] != 0:
        return None
    if max(nodes[3], nodes[5]) > used_blocks:
        return None
    if extent_items > nodes[1] * MAX_LEAF_ENTRIES:
        return None
    if max(max_height, max_tag_height) > MAX_TREE_DEPTH:
        return None

    return {
        "generation": gen,
        "total_blocks": total_blocks,
        "root_tree": root_ptr,
        "extent_tree": extent_ptr,
        "group_tree": group_ptr,
    }


def decode_node(blk, uuid, exp=None):
    if len(blk) != BLOCK or blk[NODE_OFF_MAGIC : NODE_OFF_MAGIC + 4] != NODE_MAGIC:
        return None
    stored_crc = struct.unpack_from("<I", blk, NODE_OFF_CRC)[0]
    if stored_crc != crc32c(blk[NODE_CRC_FROM:]):
        return None
    if exp is not None and exp.get("crc") is not None and stored_crc != exp["crc"]:
        return None
    if blk[NODE_OFF_VERSION] != NODE_VERSION:
        return None
    flags = blk[NODE_OFF_FLAGS]
    if (flags & ~NODE_OF_TAGS) != 0 or (flags & NODE_OF_TAGS) != 0:
        return None
    if blk[NODE_OFF_VOLUME_UUID : NODE_OFF_VOLUME_UUID + 16] != uuid:
        return None

    self_block = struct.unpack_from("<Q", blk, NODE_OFF_BLOCK)[0]
    owner = struct.unpack_from("<Q", blk, NODE_OFF_OWNER)[0]
    generation = struct.unpack_from("<Q", blk, NODE_OFF_GENERATION)[0]
    level = blk[NODE_OFF_LEVEL]
    if level > MAX_LEVEL:
        return None
    item_count = struct.unpack_from("<H", blk, NODE_OFF_COUNT)[0]
    entry_len = struct.unpack_from("<H", blk, NODE_OFF_ENTRY_LEN)[0]
    low = decode_key(blk, NODE_OFF_LOW)
    high = (
        None
        if blk[NODE_OFF_HIGH : NODE_OFF_HIGH + KEY_LEN] == KEY_MAX_BYTES
        else decode_key(blk, NODE_OFF_HIGH)
    )

    if exp is not None:
        if (
            self_block != exp["block"]
            or not owner_ok(owner, exp["owner"])
            or generation != exp["generation"]
            or level != exp["level"]
        ):
            return None
        if exp.get("is_root"):
            if low != KEY_MIN or high is not None:
                return None
        else:
            if low < exp["low"]:
                return None
            if exp["high"] is not None and (high is None or high > exp["high"]):
                return None

    node = {
        "block": self_block,
        "owner": owner,
        "generation": generation,
        "level": level,
        "flags": flags,
        "node_version": NODE_VERSION,
        "item_count": item_count,
        "entry_len": entry_len,
        "low": low,
        "high": high,
        "crc": stored_crc,
    }
    if level == 0:
        if entry_len != LEAF_ENTRY:
            return None
        is_root = True if exp is None else bool(exp.get("is_root"))
        if item_count == 0 and not is_root:
            return None
        dir_end = HEADER_LEN + item_count * LEAF_ENTRY
        if dir_end > BLOCK:
            return None
        items = []
        last_k = None
        spans = []
        for i in range(item_count):
            pos = HEADER_LEN + i * LEAF_ENTRY
            k = decode_key(blk, pos)
            if not key_in_range(k, low, high) or (last_k is not None and k <= last_k):
                return None
            last_k = k
            off, length = struct.unpack_from("<HH", blk, pos + KEY_LEN)
            if off < dir_end or off + length > BLOCK or length > MAX_ITEM:
                return None
            if length > 0:
                spans.append((off, off + length))
            items.append((k, off, length, blk[off : off + length]))
        spans.sort()
        for idx in range(len(spans) - 1):
            if spans[idx][1] > spans[idx + 1][0]:
                return None
        node["items"] = items
    else:
        if entry_len != INTERNAL_ENTRY or item_count == 0 or item_count > MAX_INTERNAL:
            return None
        children = []
        last_k = None
        for i in range(item_count):
            pos = HEADER_LEN + i * INTERNAL_ENTRY
            k = decode_key(blk, pos)
            if not key_in_range(k, low, high) or (last_k is not None and k <= last_k):
                return None
            if i == 0 and k != low:
                return None
            last_k = k
            p = decode_ptr(blk, pos + KEY_LEN)
            if (
                p is None
                or p["block"] == 0
                or p["kind"] != NODE_PLAIN
                or p["level"] + 1 != level
                or p["generation"] > generation
            ):
                return None
            children.append((k, p))
        node["children"] = children
    return node


def walk_tree(f, label, total_blocks, tree_name, tree_id, root_ptr):
    nodes = []
    leaf_items = []
    item_locs = {}
    seen = set()
    data_end = total_blocks - TAIL_BLOCKS

    def visit(ptr, parent_block, child_index, low, high, is_root):
        blk_no = ptr["block"]
        if blk_no in seen or blk_no < FIRST_DATA_BLOCK or blk_no >= data_end:
            return
        seen.add(blk_no)
        raw = read_block(f, blk_no)
        exp = {
            "owner": tree_id,
            "block": blk_no,
            "generation": ptr["generation"],
            "crc": ptr["crc"],
            "level": ptr["level"],
            "low": low,
            "high": high,
            "is_root": is_root,
        }
        node = decode_node(raw, label["uuid"], exp)
        if node is None:
            return
        if is_root:
            role = "root"
        elif node["level"] > 0:
            role = "internal"
        else:
            role = "leaf"

        info = {
            "tree_name": tree_name,
            "tree_id": tree_id,
            "block": blk_no,
            "level": node["level"],
            "role": role,
            "is_leaf": node["level"] == 0,
            "generation": node["generation"],
            "owner": node["owner"],
            "item_count": node["item_count"],
            "low": list(node["low"]),
            "high": list(node["high"]) if node["high"] is not None else None,
            "parent_block": parent_block,
            "child_index": child_index,
            "mount_critical": False,
            "critical_child_idx": None,
            "has_root_ino": False,
            "item_types": [],
            "child_blocks": [],
        }

        if node["level"] == 0:
            items = node["items"]
            info["item_types"] = sorted({k[1] for k, _, _, _ in items})
            info["has_root_ino"] = any(k == (ROOT_INO, T_INODE, 0) for k, _, _, _ in items)
            info["has_read_visited"] = any(
                k[1] in READ_VISITED_TYPES for k, _, _, _ in items
            )
            nodes.append(info)
            leaf_items.extend(items)
            for idx, (k, off, length, _) in enumerate(items):
                item_locs[k] = {
                    "leaf_block": blk_no,
                    "item_index": idx,
                    "data_off": off,
                    "data_len": length,
                }
        else:
            children = node["children"]
            info["child_blocks"] = [p["block"] for _, p in children]
            nodes.append(info)
            for idx, (ck, cp) in enumerate(children):
                ch_high = children[idx + 1][0] if idx + 1 < len(children) else high
                visit(cp, blk_no, idx, ck, ch_high, False)

    visit(root_ptr, None, None, KEY_MIN, None, True)
    return nodes, leaf_items, item_locs


def inspect_image_stream(f):
    f.seek(0, os.SEEK_END)
    fsize = f.tell()
    if fsize < MIN_TOTAL_BLOCKS * BLOCK or (fsize % BLOCK) != 0:
        raise ValueError(f"invalid image size {fsize}")
    dev_blocks = fsize // BLOCK

    label = None
    label_place = None
    candidates = list(LABEL_BLOCKS_FRONT) + [dev_blocks - TAIL_BLOCKS]
    for lb in candidates:
        if lb < 0 or lb >= dev_blocks:
            continue
        cand, unsup = decode_label(read_block(f, lb), lb)
        if unsup is not None:
            raise ValueError(unsup)
        if cand is not None:
            label = cand
            label_place = lb
            break
    if label is None:
        raise ValueError("no valid v1 label found")

    if label_place not in LABEL_BLOCKS_FRONT:
        for i in range(RING_SLOTS):
            if is_foreign_slot(read_block(f, RING_A + i), label["uuid"]):
                raise ValueError("label at device end belongs behind foreign ring A slot")

    slots = []
    ring_a_ends = set()
    for i in range(RING_SLOTS):
        sb = RING_A + i
        sl = decode_slot(read_block(f, sb), label, i, dev_blocks)
        if sl is not None:
            sl["slot_block"] = sb
            slots.append(sl)
            ring_a_ends.add(sl["total_blocks"])

    if ring_a_ends:
        ends = sorted(ring_a_ends)
    else:
        ends = sorted({label["format_blocks"], dev_blocks})

    for end in ends:
        if end < MIN_TOTAL_BLOCKS or end > dev_blocks:
            continue
        ring_b = end - RING_SLOTS
        for i in range(RING_SLOTS):
            sb = ring_b + i
            sl = decode_slot(read_block(f, sb), label, i, dev_blocks)
            if sl is not None and sl["total_blocks"] == end:
                sl["slot_block"] = sb
                slots.append(sl)

    slots.sort(key=lambda s: s["generation"], reverse=True)
    if not slots:
        raise ValueError("no valid commit slot found")

    chosen = None
    for sl in slots:
        rptr = sl["root_tree"]
        exp = {
            "owner": ROOT_TREE,
            "block": rptr["block"],
            "generation": rptr["generation"],
            "crc": rptr["crc"],
            "level": rptr["level"],
            "low": KEY_MIN,
            "high": None,
            "is_root": True,
        }
        if decode_node(read_block(f, rptr["block"]), label["uuid"], exp) is not None:
            chosen = sl
            break
    if chosen is None:
        raise ValueError("no commit slot has a valid root tree")

    total = chosen["total_blocks"]
    root_nodes, root_items, root_locs = walk_tree(
        f, label, total, "root", ROOT_TREE, chosen["root_tree"]
    )
    root_map = {k: val for k, _, _, val in root_items}

    def_key = (0, T_DEFAULT_SUBVOL, 0)
    if def_key in root_map and len(root_map[def_key]) >= 8:
        default_subvol = struct.unpack_from("<Q", root_map[def_key], 0)[0]
    else:
        default_subvol = FIRST_SUBVOL

    sv_key = (default_subvol, T_SUBVOL, 0)
    csum_key = (CSUM_TREE, T_ROOT_ITEM, 0)
    mount_keys = [
        def_key,
        csum_key,
        sv_key,
    ]
    for info in root_nodes:
        lo = tuple(info["low"])
        hi = tuple(info["high"]) if info["high"] is not None else None
        info["mount_critical"] = any(key_in_range(mk, lo, hi) for mk in mount_keys)
        if not info["is_leaf"]:
            raw = read_block(f, info["block"])
            nd = decode_node(raw, label["uuid"])
            if nd is not None:
                children = nd["children"]
                for idx, (ck, _) in enumerate(children):
                    ch_hi = children[idx + 1][0] if idx + 1 < len(children) else hi
                    if key_in_range(sv_key, ck, ch_hi) or key_in_range(csum_key, ck, ch_hi):
                        info["critical_child_idx"] = idx
                        break

    all_nodes = list(root_nodes)

    sv_val = root_map.get(sv_key)
    if sv_val is None or len(sv_val) < SUBVOL_ITEM_FIXED_LEN:
        raise ValueError(f"default subvolume {default_subvol} not found in root tree")
    sv_flags = struct.unpack_from("<I", sv_val, SUBVOL_OFF_FLAGS)[0]
    if sv_flags & SUBVOL_FLAG_ENCRYPTED:
        raise ValueError(f"default subvolume {default_subvol} is encrypted")
    sv_ptr = decode_ptr(sv_val, SUBVOL_OFF_TREE, tagged=True)
    if sv_ptr is None or sv_ptr["block"] == 0 or sv_ptr["kind"] != NODE_PLAIN:
        raise ValueError(f"invalid TreePtr for default subvolume {default_subvol}")
    fs_nodes, _, _ = walk_tree(f, label, total, "fs", default_subvol, sv_ptr)
    all_nodes.extend(fs_nodes)

    root_ptrs = {default_subvol: root_locs[sv_key]}

    for tid, slot_ptr in ((EXTENT_TREE, chosen["extent_tree"]), (GROUP_TREE, chosen["group_tree"])):
        t_nodes, _, _ = walk_tree(f, label, total, TREE_NAMES[tid], tid, slot_ptr)
        all_nodes.extend(t_nodes)

    rval = root_map.get(csum_key)
    if rval is not None and len(rval) >= ROOT_ITEM_LEN:
        rptr = decode_ptr(rval, ROOT_ITEM_OFF_TREE, tagged=True)
        if rptr is not None and rptr["block"] != 0 and rptr["kind"] == NODE_PLAIN:
            t_nodes, _, _ = walk_tree(f, label, total, TREE_NAMES[CSUM_TREE], CSUM_TREE, rptr)
            all_nodes.extend(t_nodes)
            root_ptrs[CSUM_TREE] = root_locs[csum_key]

    newest_slot_blocks = sorted(
        {sl["slot_block"] for sl in slots if sl["generation"] == chosen["generation"]}
    )
    older_slot_blocks = sorted(
        {sl["slot_block"] for sl in slots if sl["generation"] < chosen["generation"]}
    )

    inv = {
        "total_blocks": total,
        "uuid": label["uuid"].hex(),
        "generation": chosen["generation"],
        "default_subvol": default_subvol,
        "older_slot_blocks": older_slot_blocks,
        "nodes": all_nodes,
    }
    meta = {
        "newest_slot_blocks": newest_slot_blocks,
        "root_ptrs": root_ptrs,
    }
    return inv, meta


def inspect_image(path):
    with open(path, "rb") as f:
        inv, _ = inspect_image_stream(f)
        return inv


def _bump_key(k):
    obj, ty, off = k
    if off < 0xFFFFFFFFFFFFFFFF:
        return (obj, ty, off + 1)
    if ty < 0xFF:
        return (obj, ty + 1, 0)
    if obj < 0xFFFFFFFFFFFFFFFF:
        return (obj + 1, 0, 0)
    return (obj, ty, off - 1)


def apply_node_damage(blk, node_info, damage, total_blocks, default_subvol, rng, ino=None):
    """Mutate one field of 4 KiB node block `blk` in place. Returns (offset_in_block, detail)."""
    level = blk[NODE_OFF_LEVEL]
    item_count = struct.unpack_from("<H", blk, NODE_OFF_COUNT)[0]
    entry_len = struct.unpack_from("<H", blk, NODE_OFF_ENTRY_LEN)[0]
    is_leaf = level == 0
    block_no = node_info["block"]

    if damage == "crc":
        blk[NODE_OFF_CRC] ^= 0x5A
        return NODE_OFF_CRC, "XOR 0x5a on CRC32C byte 4 (no CRC recompute)"

    if damage == "level":
        if level == 0:
            new_level = 1
        else:
            choices = [0]
            if level + 1 < MAX_TREE_DEPTH:
                choices.append(level + 1)
            new_level = rng.choice(choices)
        blk[NODE_OFF_LEVEL] = new_level
        recompute_node_crc(blk)
        return NODE_OFF_LEVEL, f"level {level} -> {new_level} (CRC recomputed)"

    if damage == "flags":
        orig_flags = blk[NODE_OFF_FLAGS]
        new_flags = orig_flags ^ NODE_OF_TAGS
        blk[NODE_OFF_FLAGS] = new_flags
        recompute_node_crc(blk)
        return NODE_OFF_FLAGS, f"flags {orig_flags:#x} -> {new_flags:#x} (CRC recomputed)"

    if damage == "node_version":
        orig_ver = blk[NODE_OFF_VERSION]
        blk[NODE_OFF_VERSION] = 0
        recompute_node_crc(blk)
        return NODE_OFF_VERSION, f"node_version {orig_ver} -> 0 (CRC recomputed)"

    if damage == "entry_len":
        new_elen = entry_len + 1
        struct.pack_into("<H", blk, NODE_OFF_ENTRY_LEN, new_elen)
        recompute_node_crc(blk)
        return NODE_OFF_ENTRY_LEN, f"entry_len {entry_len} -> {new_elen} (CRC recomputed)"

    if damage == "owner":
        orig_owner = struct.unpack_from("<Q", blk, NODE_OFF_OWNER)[0]
        if orig_owner >= FIRST_SUBVOL:
            # owner_ok accepts any subvol in [256, 2^47), so corrupt to a core tree id.
            new_owner = EXTENT_TREE
        else:
            new_owner = FIRST_SUBVOL
        struct.pack_into("<Q", blk, NODE_OFF_OWNER, new_owner)
        recompute_node_crc(blk)
        return NODE_OFF_OWNER, f"owner {orig_owner} -> {new_owner} (CRC recomputed)"

    if damage == "fence_low":
        orig_low = decode_key(blk, NODE_OFF_LOW)
        if node_info["role"] == "root" or item_count == 0:
            new_low = _bump_key(orig_low)
        else:
            # Narrower limits are valid in v1 unless low exceeds entry[0].key.
            new_low = _bump_key(decode_key(blk, HEADER_LEN))
        blk[NODE_OFF_LOW : NODE_OFF_LOW + KEY_LEN] = encode_key(new_low)
        recompute_node_crc(blk)
        return NODE_OFF_LOW, f"low fence {orig_low} -> {new_low} (CRC recomputed)"

    if damage == "fence_high":
        if bytes(blk[NODE_OFF_HIGH : NODE_OFF_HIGH + KEY_LEN]) == KEY_MAX_BYTES:
            if node_info["role"] != "root" and item_count >= 1:
                esize = LEAF_ENTRY if is_leaf else INTERNAL_ENTRY
                new_high = decode_key(blk, HEADER_LEN + (item_count - 1) * esize)
            else:
                new_high = (1, 0, 0)
            blk[NODE_OFF_HIGH : NODE_OFF_HIGH + KEY_LEN] = encode_key(new_high)
            detail = f"high fence +inf -> {new_high} (CRC recomputed)"
        else:
            blk[NODE_OFF_HIGH : NODE_OFF_HIGH + KEY_LEN] = KEY_MAX_BYTES
            detail = "high fence finite -> +inf (CRC recomputed)"
        recompute_node_crc(blk)
        return NODE_OFF_HIGH, detail

    if damage == "item_count":
        new_count = (MAX_LEAF_ENTRIES + 10) if is_leaf else (MAX_INTERNAL + 1)
        struct.pack_into("<H", blk, NODE_OFF_COUNT, new_count)
        recompute_node_crc(blk)
        return NODE_OFF_COUNT, f"item_count {item_count} -> {new_count} (CRC recomputed)"

    if damage == "item_count_zero":
        if is_leaf:
            raise ValueError("item_count_zero applies only to internal nodes")
        struct.pack_into("<H", blk, NODE_OFF_COUNT, 0)
        recompute_node_crc(blk)
        return NODE_OFF_COUNT, f"item_count {item_count} -> 0 on internal node (CRC recomputed)"

    if damage == "val_offset_dir":
        if not is_leaf or item_count < 1:
            raise ValueError("val_offset_dir requires a non-empty leaf")
        idx = rng.randrange(item_count)
        pos = HEADER_LEN + idx * LEAF_ENTRY
        struct.pack_into("<H", blk, pos + KEY_LEN, HEADER_LEN)
        recompute_node_crc(blk)
        return pos + KEY_LEN, f"leaf item[{idx}].data_off -> {HEADER_LEN} (< dir_end, CRC recomputed)"

    if damage == "val_offset_oob":
        if not is_leaf or item_count < 1:
            raise ValueError("val_offset_oob requires a non-empty leaf")
        idx = rng.randrange(item_count)
        pos = HEADER_LEN + idx * LEAF_ENTRY
        struct.pack_into("<HH", blk, pos + KEY_LEN, BLOCK - 6, 32)
        recompute_node_crc(blk)
        return pos + KEY_LEN, f"leaf item[{idx}] off={BLOCK - 6} len=32 (> {BLOCK}, CRC recomputed)"

    if damage == "val_overlap":
        if not is_leaf or item_count < 2:
            raise ValueError("val_overlap requires a leaf with >= 2 items")
        non_empty = []
        for i in range(item_count):
            pos = HEADER_LEN + i * LEAF_ENTRY
            off, length = struct.unpack_from("<HH", blk, pos + KEY_LEN)
            if length >= 1:
                non_empty.append((i, off, length))
        if non_empty:
            i, off_i, len_i = non_empty[rng.randrange(len(non_empty))]
            j = (i + 1) % item_count
            pos_j = HEADER_LEN + j * LEAF_ENTRY
            _, len_j = struct.unpack_from("<HH", blk, pos_j + KEY_LEN)
            new_len = min(len_i, max(1, len_j))
            struct.pack_into("<HH", blk, pos_j + KEY_LEN, off_i, new_len)
            recompute_node_crc(blk)
            return (
                pos_j + KEY_LEN,
                f"leaf item[{j}] overlaps item[{i}] at off={off_i} len={new_len} (CRC recomputed)",
            )
        dir_end = HEADER_LEN + item_count * LEAF_ENTRY
        if dir_end + 8 > BLOCK:
            raise ValueError("no space in leaf for val_overlap")
        pos0 = HEADER_LEN
        pos1 = HEADER_LEN + LEAF_ENTRY
        struct.pack_into("<HH", blk, pos0 + KEY_LEN, BLOCK - 8, 8)
        struct.pack_into("<HH", blk, pos1 + KEY_LEN, BLOCK - 8, 8)
        recompute_node_crc(blk)
        return pos1 + KEY_LEN, f"leaf item[0,1] overlap at off={BLOCK - 8} (CRC recomputed)"

    if damage == "key_order":
        if item_count < 2:
            raise ValueError("key_order requires >= 2 items")
        esize = LEAF_ENTRY if is_leaf else INTERNAL_ENTRY
        if is_leaf:
            i = rng.randrange(item_count - 1)
            p0 = HEADER_LEN + i * esize
            p1 = HEADER_LEN + (i + 1) * esize
            k0 = bytes(blk[p0 : p0 + KEY_LEN])
            k1 = bytes(blk[p1 : p1 + KEY_LEN])
            blk[p0 : p0 + KEY_LEN] = k1
            blk[p1 : p1 + KEY_LEN] = k0
            recompute_node_crc(blk)
            return p0, f"swapped leaf keys [{i}] and [{i + 1}] (CRC recomputed)"
        if item_count >= 3:
            i = rng.randrange(1, item_count - 1)
            p0 = HEADER_LEN + i * esize
            p1 = HEADER_LEN + (i + 1) * esize
            k0 = bytes(blk[p0 : p0 + KEY_LEN])
            k1 = bytes(blk[p1 : p1 + KEY_LEN])
            blk[p0 : p0 + KEY_LEN] = k1
            blk[p1 : p1 + KEY_LEN] = k0
            recompute_node_crc(blk)
            return p0, f"swapped internal separator keys [{i}] and [{i + 1}] (CRC recomputed)"
        p0 = HEADER_LEN
        p1 = HEADER_LEN + esize
        blk[p1 : p1 + KEY_LEN] = blk[p0 : p0 + KEY_LEN]
        recompute_node_crc(blk)
        return p1, "duplicated internal separator key [0] -> [1] (CRC recomputed)"

    if damage == "key_max":
        if item_count < 1:
            raise ValueError("key_max requires >= 1 item")
        esize = LEAF_ENTRY if is_leaf else INTERNAL_ENTRY
        idx = item_count - 1
        pos = HEADER_LEN + idx * esize
        blk[pos : pos + KEY_LEN] = KEY_MAX_BYTES
        recompute_node_crc(blk)
        return pos, f"entry[{idx}].key -> Key::MAX (CRC recomputed)"

    if damage == "leaf_value":
        if not is_leaf or item_count < 1:
            raise ValueError("leaf_value requires a non-empty leaf")
        candidates = []
        if node_info["tree_id"] == ROOT_TREE:
            for i in range(item_count):
                pos = HEADER_LEN + i * LEAF_ENTRY
                k = decode_key(blk, pos)
                _, length = struct.unpack_from("<HH", blk, pos + KEY_LEN)
                if k == (default_subvol, T_SUBVOL, 0) and length >= 2:
                    candidates.append((0, i, k, length))
                elif k[1] in ROOT_MOUNT_VALUE_TYPES and length >= 2:
                    candidates.append((1, i, k, length))
        else:
            for i in range(item_count):
                pos = HEADER_LEN + i * LEAF_ENTRY
                k = decode_key(blk, pos)
                _, length = struct.unpack_from("<HH", blk, pos + KEY_LEN)
                if k[1] in PREFERRED_LEAF_VALUE_TYPES and length >= 2:
                    prio = PREFERRED_LEAF_VALUE_TYPES.index(k[1])
                    candidates.append((prio, i, k, length))
        if not candidates:
            for i in range(item_count):
                pos = HEADER_LEN + i * LEAF_ENTRY
                k = decode_key(blk, pos)
                _, length = struct.unpack_from("<HH", blk, pos + KEY_LEN)
                if length >= 2:
                    candidates.append((9, i, k, length))
        if not candidates:
            raise ValueError("leaf has no item with data_len >= 2")
        best_prio = min(c[0] for c in candidates)
        best = [c for c in candidates if c[0] == best_prio]
        _, idx, k, orig_len = best[rng.randrange(len(best))]
        pos = HEADER_LEN + idx * LEAF_ENTRY
        struct.pack_into("<H", blk, pos + KEY_LEN + 2, 1)
        recompute_node_crc(blk)
        return (
            pos + KEY_LEN + 2,
            f"leaf item[{idx}] key={k} data_len {orig_len} -> 1 (CRC recomputed)",
        )

    if damage == "later_flag":
        at = find_leaf_value(blk, (ino, T_INODE, 0))
        if at is None:
            raise ValueError(f"no inode {ino} in this leaf")
        flags = struct.unpack_from("<Q", blk, at + INODE_FLAGS)[0]
        struct.pack_into("<Q", blk, at + INODE_FLAGS, flags | 1 << 40)
        recompute_node_crc(blk)
        return at + INODE_FLAGS, f"inode {ino} has flag 40 (CRC recomputed)"

    if damage == "link_count":
        for i in range(item_count if is_leaf else 0):
            pos = HEADER_LEN + i * LEAF_ENTRY
            if decode_key(blk, pos) != (ino, T_INODE, 0):
                continue
            off = struct.unpack_from("<H", blk, pos + KEY_LEN)[0] + INODE_NLINK
            nlink = struct.unpack_from("<I", blk, off)[0]
            if nlink == 0:
                raise ValueError(f"inode {ino} has no links")
            struct.pack_into("<I", blk, off, nlink - 1)
            recompute_node_crc(blk)
            return off, f"inode {ino} link count {nlink} -> {nlink - 1} (CRC recomputed)"
        raise ValueError(f"no inode {ino} in this leaf")

    # Internal-node child pointer mutations below.
    if is_leaf or item_count < 1:
        raise ValueError(f"{damage} requires a non-empty internal node")

    crit = node_info.get("critical_child_idx")
    if node_info["tree_id"] == ROOT_TREE and crit is not None and 0 <= crit < item_count:
        cidx = crit
    else:
        cidx = rng.randrange(item_count)
    cpos = HEADER_LEN + cidx * INTERNAL_ENTRY + KEY_LEN

    if damage == "child_block_oob":
        bad_block = 0 if (rng.randrange(2) == 0) else (total_blocks + 100)
        struct.pack_into("<Q", blk, cpos + PTR_OFF_BLOCK, bad_block)
        recompute_node_crc(blk)
        return cpos + PTR_OFF_BLOCK, f"child[{cidx}].block -> {bad_block} (OOB, CRC recomputed)"

    if damage == "child_self_loop":
        struct.pack_into("<Q", blk, cpos + PTR_OFF_BLOCK, block_no)
        recompute_node_crc(blk)
        return cpos + PTR_OFF_BLOCK, f"child[{cidx}].block -> {block_no} (self-loop, CRC recomputed)"

    if damage == "child_misdirected":
        if item_count < 2:
            raise ValueError("child_misdirected requires >= 2 children")
        other = (cidx + 1) % item_count
        opos = HEADER_LEN + other * INTERNAL_ENTRY + KEY_LEN
        blk[cpos : cpos + PTR_LEN] = blk[opos : opos + PTR_LEN]
        recompute_node_crc(blk)
        return cpos, f"child[{cidx}].ptr copied from sibling child[{other}] (CRC recomputed)"

    if damage == "child_level":
        struct.pack_into("<B", blk, cpos + PTR_OFF_LEVEL, level)
        recompute_node_crc(blk)
        return cpos + PTR_OFF_LEVEL, f"child[{cidx}].level -> {level} (== parent level, CRC recomputed)"

    if damage == "child_kind":
        orig_kind = blk[cpos + PTR_OFF_KIND]
        new_kind = 0 if (rng.randrange(2) == 0) else NODE_ENCRYPTED
        blk[cpos + PTR_OFF_KIND] = new_kind
        recompute_node_crc(blk)
        return cpos + PTR_OFF_KIND, f"child[{cidx}].kind {orig_kind} -> {new_kind} (CRC recomputed)"

    if damage == "child_gen":
        parent_gen = struct.unpack_from("<Q", blk, NODE_OFF_GENERATION)[0]
        bad_gen = parent_gen + 1
        struct.pack_into("<Q", blk, cpos + PTR_OFF_GENERATION, bad_gen)
        recompute_node_crc(blk)
        return (
            cpos + PTR_OFF_GENERATION,
            f"child[{cidx}].gen -> {bad_gen} (> parent gen {parent_gen}, CRC recomputed)",
        )

    if damage == "child_sep_first":
        pos0 = HEADER_LEN
        orig_k = decode_key(blk, pos0)
        new_k = _bump_key(orig_k)
        blk[pos0 : pos0 + KEY_LEN] = encode_key(new_k)
        recompute_node_crc(blk)
        return pos0, f"internal entry[0].key {orig_k} -> {new_k} (!= low fence, CRC recomputed)"

    raise ValueError(f"unknown damage kind: {damage}")


def find_leaf_value(blk, key):
    """Where the value of `key` begins in a good leaf, or None."""
    want = encode_key(key)
    for i in range(struct.unpack_from("<H", blk, NODE_OFF_COUNT)[0]):
        pos = HEADER_LEN + i * LEAF_ENTRY
        if blk[pos : pos + KEY_LEN] == want:
            return struct.unpack_from("<H", blk, pos + KEY_LEN)[0]
    return None


def apply_target_to_stream(f, inv, meta, node, damage, seed, ino=None, no_fallback=False):
    """Apply `damage` to `node` in seekable stream `f`, propagating pointer CRCs up to the slot."""
    rng = random.Random(seed ^ 0x9E3779B9)
    blk = bytearray(read_block(f, node["block"]))
    in_blk_off, detail = apply_node_damage(
        blk, node, damage, inv["total_blocks"], inv["default_subvol"], rng, ino
    )
    f.seek(node["block"] * BLOCK)
    f.write(blk)

    if damage != "crc":
        node_by_key = {(n["tree_id"], n["block"]): n for n in inv["nodes"]}
        new_crcs = {}

        def propagate_in_tree(start_node, child_crc):
            cur = start_node
            crc_val = child_crc
            while cur["parent_block"] is not None:
                p_block = cur["parent_block"]
                c_idx = cur["child_index"]
                p_blk = bytearray(read_block(f, p_block))
                crc_off = HEADER_LEN + c_idx * INTERNAL_ENTRY + KEY_LEN + PTR_OFF_CRC
                struct.pack_into("<I", p_blk, crc_off, crc_val)
                recompute_node_crc(p_blk)
                f.seek(p_block * BLOCK)
                f.write(p_blk)
                crc_val = struct.unpack_from("<I", p_blk, NODE_OFF_CRC)[0]
                new_crcs[p_block] = crc_val
                cur = node_by_key[(cur["tree_id"], p_block)]
            return cur, crc_val

        new_crc = struct.unpack_from("<I", blk, NODE_OFF_CRC)[0]
        new_crcs[node["block"]] = new_crc
        root_node, root_crc = propagate_in_tree(node, new_crc)
        tid = root_node["tree_id"]

        # The nodes of a subvolume have extent items, which name their checksum too.
        extent_root_crc = None
        if tid >= FIRST_SUBVOL:
            for block, crc_val in sorted(new_crcs.items()):
                for leaf in inv["nodes"]:
                    if leaf["tree_id"] != EXTENT_TREE or leaf["level"] != 0:
                        continue
                    e_blk = bytearray(read_block(f, leaf["block"]))
                    at = find_leaf_value(e_blk, (block, T_EXTENT, 1))
                    if at is None:
                        continue
                    struct.pack_into("<I", e_blk, at + EXTENT_OFF_CRC, crc_val)
                    recompute_node_crc(e_blk)
                    f.seek(leaf["block"] * BLOCK)
                    f.write(e_blk)
                    leaf_crc = struct.unpack_from("<I", e_blk, NODE_OFF_CRC)[0]
                    _, extent_root_crc = propagate_in_tree(leaf, leaf_crc)
                    break
                else:
                    raise ValueError(f"node {block} has no extent item")

        slot_ptr_offsets = {
            ROOT_TREE: SLOT_OFF_ROOT_TREE,
            EXTENT_TREE: SLOT_OFF_EXTENT_TREE,
            GROUP_TREE: SLOT_OFF_GROUP_TREE,
        }
        if tid in slot_ptr_offsets:
            slot_ptr_off = slot_ptr_offsets[tid]
            final_root_crc = root_crc
        else:
            loc = meta["root_ptrs"][tid]
            leaf_blk_no = loc["leaf_block"]
            r_leaf = bytearray(read_block(f, leaf_blk_no))
            struct.pack_into("<I", r_leaf, loc["data_off"] + PTR_OFF_CRC, root_crc)
            recompute_node_crc(r_leaf)
            f.seek(leaf_blk_no * BLOCK)
            f.write(r_leaf)
            leaf_crc = struct.unpack_from("<I", r_leaf, NODE_OFF_CRC)[0]
            _, final_root_crc = propagate_in_tree(node_by_key[(ROOT_TREE, leaf_blk_no)], leaf_crc)
            slot_ptr_off = SLOT_OFF_ROOT_TREE

        for sb in meta["newest_slot_blocks"]:
            s_blk = bytearray(read_block(f, sb))
            struct.pack_into("<I", s_blk, slot_ptr_off + PTR_OFF_CRC, final_root_crc)
            if extent_root_crc is not None:
                struct.pack_into("<I", s_blk, SLOT_OFF_EXTENT_TREE + PTR_OFF_CRC, extent_root_crc)
            recompute_slot_crc(s_blk)
            f.seek(sb * BLOCK)
            f.write(s_blk)

    zeroed_slots = []
    if no_fallback:
        zero = b"\x00" * BLOCK
        for sb in inv["older_slot_blocks"]:
            f.seek(sb * BLOCK)
            f.write(zero)
            zeroed_slots.append(sb)

    return in_blk_off, detail, zeroed_slots


def select_candidate_node(
    inv, tree, role, damage, seed, block=None, root_ino_leaf=False, ino=None
):
    nodes = inv["nodes"]
    if damage in INODE_DAMAGES:
        key = (ino, T_INODE, 0)
        for n in nodes:
            high = tuple(n["high"]) if n["high"] is not None else None
            if n["tree_name"] == "fs" and n["is_leaf"] and key_in_range(key, tuple(n["low"]), high):
                return n
        raise ValueError(f"no leaf for inode {ino}")
    if block is not None:
        matches = [n for n in nodes if n["block"] == block]
        if not matches:
            raise ValueError(f"block {block} not found in image node inventory")
        return matches[0]

    cands = [n for n in nodes if n["tree_name"] == tree and n["role"] == role]
    if not cands:
        raise ValueError(f"no nodes found for tree={tree} role={role}")

    if tree == "root" and role == "leaf":
        crit = [n for n in cands if n["mount_critical"]]
        if crit:
            cands = crit

    if tree == "fs" and role == "leaf":
        if root_ino_leaf:
            r = [n for n in cands if n["has_root_ino"]]
            if r:
                cands = r
        else:
            non_root = [n for n in cands if not n["has_root_ino"] and n.get("has_read_visited")]
            if non_root:
                cands = non_root

    if damage in ("val_overlap", "key_order", "child_misdirected"):
        multi = [n for n in cands if n["item_count"] >= 2]
        if multi:
            cands = multi
    elif damage != "item_count_zero":
        non_empty = [n for n in cands if n["item_count"] >= 1]
        if non_empty:
            cands = non_empty

    cands.sort(key=lambda n: n["block"])
    rng = random.Random(seed)
    return cands[rng.randrange(len(cands))]


def build_plan(inv, base_seed):
    cases = []
    idx = 0

    def add_case(tree, role, damage, no_fallback, expect, root_ino_leaf=False):
        nonlocal idx
        idx += 1
        case_seed = base_seed * 1000 + idx
        node = select_candidate_node(
            inv, tree, role, damage, case_seed, root_ino_leaf=root_ino_leaf
        )
        suffix = "-rootino" if root_ino_leaf else ""
        if tree == "root" and not no_fallback:
            suffix += "-fallback"
        cid = f"{idx:02d}-{tree}-{role}{suffix}-{damage}"
        cases.append(
            {
                "id": cid,
                "seed": case_seed,
                "tree": tree,
                "role": role,
                "block": node["block"],
                "level": node["level"],
                "damage": damage,
                "root_ino_leaf": root_ino_leaf,
                "no_fallback": no_fallback,
                "expect": expect,
            }
        )

    def has_role(tree, role):
        return any(n["tree_name"] == tree and n["role"] == role for n in inv["nodes"])

    def role_node(tree, role):
        return next(n for n in inv["nodes"] if n["tree_name"] == tree and n["role"] == role)

    # 1. fs/subvolume tree: root, internal, leaf
    if has_role("fs", "root"):
        rn = role_node("fs", "root")
        damages = LEAF_DAMAGES if rn["is_leaf"] else INTERNAL_DAMAGES
        for d in damages:
            if d in ("val_overlap", "key_order", "child_misdirected") and rn["item_count"] < 2:
                continue
            expect = (
                "walk_err"
                if d in ("child_block_oob", "child_self_loop", "child_misdirected")
                else "mount_fail"
            )
            add_case("fs", "root", d, False, expect)

    if has_role("fs", "internal"):
        for d in INTERNAL_DAMAGES:
            if d in ("key_order", "child_misdirected") and not any(
                n["tree_name"] == "fs" and n["role"] == "internal" and n["item_count"] >= 2
                for n in inv["nodes"]
            ):
                continue
            add_case("fs", "internal", d, False, "walk_err")

    if has_role("fs", "leaf"):
        for d in LEAF_DAMAGES:
            add_case("fs", "leaf", d, False, "walk_err", root_ino_leaf=False)
        for d in ("crc", "val_offset_oob"):
            add_case("fs", "leaf", d, False, "mount_fail", root_ino_leaf=True)

    # 2. root tree: root, internal (if any), mount-critical leaf
    if has_role("root", "root"):
        rn = role_node("root", "root")
        damages = LEAF_DAMAGES if rn["is_leaf"] else INTERNAL_DAMAGES
        for d in damages:
            if d in ("val_overlap", "key_order", "child_misdirected") and rn["item_count"] < 2:
                continue
            add_case("root", "root", d, True, "mount_fail")
        if inv["older_slot_blocks"]:
            for d in ("crc", "owner"):
                add_case("root", "root", d, False, "fallback_ok")

    if has_role("root", "internal"):
        for d in INTERNAL_DAMAGES:
            if d in ("key_order", "child_misdirected") and not any(
                n["tree_name"] == "root" and n["role"] == "internal" and n["item_count"] >= 2
                for n in inv["nodes"]
            ):
                continue
            add_case("root", "internal", d, True, "mount_fail")

    if has_role("root", "leaf"):
        for d in LEAF_DAMAGES:
            if d in ("val_overlap", "key_order") and not any(
                n["tree_name"] == "root"
                and n["role"] == "leaf"
                and n["mount_critical"]
                and n["item_count"] >= 2
                for n in inv["nodes"]
            ):
                continue
            add_case("root", "leaf", d, True, "mount_fail")

    return cases


def run_random_mode(seed, src, dst):
    r = random.Random(seed)
    shutil.copy(src, dst)
    with open(dst, "r+b") as f:
        f.seek(0, 2)
        n = f.tell() // BLOCK
        for _ in range(r.choice([1, 3, 10, 40])):
            # Blocks 0..16 are never read by the engine; metadata starts at block 16.
            b = r.choice([r.randrange(RING_A - 1, FIRST_DATA_BLOCK), r.randrange(RING_A - 1, n)])
            off = b * BLOCK + r.randrange(0, BLOCK - 32)
            f.seek(off)
            f.write(bytes(r.randrange(256) for _ in range(r.choice([1, 4, 32]))))


def cmd_list(args):
    inv = inspect_image(args.image)
    if args.json:
        print(json.dumps(inv, indent=2))
        return 0
    print(
        f"# total_blocks={inv['total_blocks']} gen={inv['generation']} "
        f"default_subvol={inv['default_subvol']} older_slots={len(inv['older_slot_blocks'])}"
    )
    print(f"{'TREE':<8} {'TID':>4} {'ROLE':<8} {'LVL':>3} {'BLOCK':>8} {'GEN':>5} {'ITEMS':>5} {'FLAGS'}")
    for n in inv["nodes"]:
        flags = []
        if n["mount_critical"]:
            flags.append("mount-crit")
        if n["has_root_ino"]:
            flags.append("root-ino")
        print(
            f"{n['tree_name']:<8} {n['tree_id']:>4} {n['role']:<8} "
            f"{n['level']:>3} {n['block']:>8} {n['generation']:>5} "
            f"{n['item_count']:>5} {','.join(flags)}"
        )
    return 0


def cmd_plan(args):
    inv = inspect_image(args.image)
    cases = build_plan(inv, args.seed)
    if args.json:
        print(json.dumps(cases, indent=2))
        return 0
    for c in cases:
        print(
            f"{c['id']:<36} tree={c['tree']:<4} role={c['role']:<8} "
            f"blk={c['block']:>6} lvl={c['level']} dmg={c['damage']:<18} "
            f"seed={c['seed']} no_fb={int(c['no_fallback'])} expect={c['expect']}"
        )
    return 0


def cmd_target(args):
    with open(args.src, "rb") as f:
        inv, meta = inspect_image_stream(f)
    node = select_candidate_node(
        inv,
        args.tree,
        args.role,
        args.damage,
        args.seed,
        block=args.block,
        root_ino_leaf=args.root_ino_leaf,
        ino=args.ino,
    )
    shutil.copy(args.src, args.dst)
    with open(args.dst, "r+b") as f:
        in_blk_off, detail, zeroed_slots = apply_target_to_stream(
            f, inv, meta, node, args.damage, args.seed, args.ino, args.no_fallback
        )
    byte_off = node["block"] * BLOCK + in_blk_off
    print(
        f"CORRUPT tree={node['tree_name']} role={node['role']} block={node['block']} "
        f"level={node['level']} damage={args.damage} seed={args.seed} "
        f"byte_offset={byte_off} zeroed_older_slots={len(zeroed_slots)} :: {detail}"
    )
    return 0


def cmd_self_test(_args):
    assert struct.calcsize("<QBQ") == KEY_LEN
    assert struct.calcsize("<QQIBBH") == PTR_LEN
    assert crc32c(b"") == 0
    assert crc32c(b"123456789") == 0xE3069283

    total = MIN_TOTAL_BLOCKS  # 4096
    uuid = bytes([0x11] * 16)
    dev_uuid = bytes([0x22] * 16)

    def build_label(place):
        b = bytearray(BLOCK)
        b[LABEL_OFF_MAGIC : LABEL_OFF_MAGIC + 8] = LABEL_MAGIC
        struct.pack_into("<HHH", b, LABEL_OFF_FORMAT_EPOCH, FORMAT_EPOCH, LABEL_VERSION, LABEL_LEN)
        b[LABEL_OFF_CHECKSUM_KIND] = CHECKSUM_KIND_CRC32C
        b[LABEL_OFF_VOLUME_UUID : LABEL_OFF_VOLUME_UUID + 16] = uuid
        b[LABEL_OFF_DEVICE_UUID : LABEL_OFF_DEVICE_UUID + 16] = dev_uuid
        struct.pack_into("<H", b, LABEL_OFF_DEVICE_ID, 0)
        b[LABEL_OFF_BLOCK_LOG2] = BLOCK_LOG2
        b[LABEL_OFF_NODE_LOG2] = NODE_LOG2
        b[LABEL_OFF_RING_SLOTS] = RING_SLOTS
        struct.pack_into("<QQ", b, LABEL_OFF_SELF_BLOCK, place, total)
        struct.pack_into("<q", b, LABEL_OFF_FORMAT_TIME, 1_700_000_000)
        struct.pack_into("<I", b, LABEL_OFF_GROUP_BLOCKS, MIN_GROUP_BLOCKS)
        struct.pack_into("<I", b, LABEL_CRC_AT, crc32c(b[:LABEL_CRC_AT]))
        return b

    def build_leaf(block, owner, gen, low, high, items):
        b = bytearray(BLOCK)
        b[NODE_OFF_MAGIC : NODE_OFF_MAGIC + 4] = NODE_MAGIC
        b[NODE_OFF_VOLUME_UUID : NODE_OFF_VOLUME_UUID + 16] = uuid
        struct.pack_into("<QQQ", b, NODE_OFF_BLOCK, block, owner, gen)
        b[NODE_OFF_LEVEL] = 0
        b[NODE_OFF_FLAGS] = 0
        b[NODE_OFF_VERSION] = NODE_VERSION
        struct.pack_into("<HH", b, NODE_OFF_COUNT, len(items), LEAF_ENTRY)
        b[NODE_OFF_LOW : NODE_OFF_LOW + KEY_LEN] = encode_key(low)
        b[NODE_OFF_HIGH : NODE_OFF_HIGH + KEY_LEN] = KEY_MAX_BYTES if high is None else encode_key(high)
        data_end = BLOCK
        data_bytes = 0
        for idx, (k, val) in enumerate(items):
            data_end -= len(val)
            data_bytes += len(val)
            b[data_end : data_end + len(val)] = val
            pos = HEADER_LEN + idx * LEAF_ENTRY
            b[pos : pos + KEY_LEN] = encode_key(k)
            struct.pack_into("<HH", b, pos + KEY_LEN, data_end, len(val))
        recompute_node_crc(b)
        ptr = {
            "block": block,
            "generation": gen,
            "crc": struct.unpack_from("<I", b, NODE_OFF_CRC)[0],
            "level": 0,
            "kind": NODE_PLAIN,
            "fill": len(items) * LEAF_ENTRY + data_bytes,
        }
        return b, ptr

    def build_internal(block, owner, gen, level, low, high, children):
        b = bytearray(BLOCK)
        b[NODE_OFF_MAGIC : NODE_OFF_MAGIC + 4] = NODE_MAGIC
        b[NODE_OFF_VOLUME_UUID : NODE_OFF_VOLUME_UUID + 16] = uuid
        struct.pack_into("<QQQ", b, NODE_OFF_BLOCK, block, owner, gen)
        b[NODE_OFF_LEVEL] = level
        b[NODE_OFF_FLAGS] = 0
        b[NODE_OFF_VERSION] = NODE_VERSION
        struct.pack_into("<HH", b, NODE_OFF_COUNT, len(children), INTERNAL_ENTRY)
        b[NODE_OFF_LOW : NODE_OFF_LOW + KEY_LEN] = encode_key(low)
        b[NODE_OFF_HIGH : NODE_OFF_HIGH + KEY_LEN] = KEY_MAX_BYTES if high is None else encode_key(high)
        for idx, (k, ptr) in enumerate(children):
            pos = HEADER_LEN + idx * INTERNAL_ENTRY
            b[pos : pos + KEY_LEN] = encode_key(k)
            b[pos + KEY_LEN : pos + KEY_LEN + PTR_LEN] = encode_ptr(ptr)
        recompute_node_crc(b)
        ptr = {
            "block": block,
            "generation": gen,
            "crc": struct.unpack_from("<I", b, NODE_OFF_CRC)[0],
            "level": level,
            "kind": NODE_PLAIN,
            "fill": len(children) * INTERNAL_ENTRY,
        }
        return b, ptr

    def build_slot(gen, root_p, ext_p, grp_p):
        b = bytearray(BLOCK)
        b[SLOT_OFF_MAGIC : SLOT_OFF_MAGIC + 8] = SLOT_MAGIC
        struct.pack_into("<HHI", b, SLOT_OFF_VERSION, SLOT_VERSION, SLOT_FIXED_LEN, SLOT_CLEAN)
        b[SLOT_OFF_VOLUME_UUID : SLOT_OFF_VOLUME_UUID + 16] = uuid
        struct.pack_into("<QQ", b, SLOT_OFF_GENERATION, gen, total)
        rp = dict(root_p, fill=0)
        ep = dict(ext_p, fill=0)
        gp = dict(grp_p, fill=0)
        b[SLOT_OFF_ROOT_TREE : SLOT_OFF_ROOT_TREE + PTR_LEN] = encode_ptr(rp)
        b[SLOT_OFF_EXTENT_TREE : SLOT_OFF_EXTENT_TREE + PTR_LEN] = encode_ptr(ep)
        b[SLOT_OFF_GROUP_TREE : SLOT_OFF_GROUP_TREE + PTR_LEN] = encode_ptr(gp)
        struct.pack_into("<QQQ", b, SLOT_OFF_USED_BLOCKS, 10, 10, FIRST_SUBVOL + 1)
        b[SLOT_OFF_PUBLIC_UUID : SLOT_OFF_PUBLIC_UUID + 16] = uuid
        struct.pack_into("<6Q", b, SLOT_OFF_NODES, 1, 1, 1, 0, 0, 0)
        recompute_slot_crc(b)
        return b

    def make_inode_bytes(nlink):
        v = bytearray(INODE_LEN)
        struct.pack_into("<I", v, INODE_NLINK, nlink)
        return bytes(v)

    # Build a valid 3-level fs tree (blocks 67..72) + root/extent/group trees (blocks 64..66).
    gen = 2
    grp_blk, grp_ptr = build_leaf(65, GROUP_TREE, gen, KEY_MIN, None, [])

    fs_leaf0, fs_leaf0_ptr = build_leaf(
        70,
        FIRST_SUBVOL,
        gen,
        KEY_MIN,
        (258, T_INODE, 0),
        [
            ((ROOT_INO, T_INODE, 0), make_inode_bytes(2)),
            ((257, T_INODE, 0), make_inode_bytes(2)),
        ],
    )
    fs_leaf1, fs_leaf1_ptr = build_leaf(
        71,
        FIRST_SUBVOL,
        gen,
        (258, T_INODE, 0),
        (260, T_INODE, 0),
        [
            ((258, T_INODE, 0), make_inode_bytes(1)),
            ((259, T_INODE, 0), make_inode_bytes(1)),
        ],
    )
    fs_leaf2, fs_leaf2_ptr = build_leaf(
        72,
        FIRST_SUBVOL,
        gen,
        (260, T_INODE, 0),
        None,
        [((260, T_INODE, 0), make_inode_bytes(1))],
    )
    fs_int0, fs_int0_ptr = build_internal(
        68,
        FIRST_SUBVOL,
        gen,
        1,
        KEY_MIN,
        (260, T_INODE, 0),
        [(KEY_MIN, fs_leaf0_ptr), ((258, T_INODE, 0), fs_leaf1_ptr)],
    )
    fs_int1, fs_int1_ptr = build_internal(
        69,
        FIRST_SUBVOL,
        gen,
        1,
        (260, T_INODE, 0),
        None,
        [((260, T_INODE, 0), fs_leaf2_ptr)],
    )
    fs_root, fs_root_ptr = build_internal(
        67,
        FIRST_SUBVOL,
        gen,
        2,
        KEY_MIN,
        None,
        [(KEY_MIN, fs_int0_ptr), ((260, T_INODE, 0), fs_int1_ptr)],
    )

    fs_nodes = [
        (67, fs_root_ptr),
        (68, fs_int0_ptr),
        (69, fs_int1_ptr),
        (70, fs_leaf0_ptr),
        (71, fs_leaf1_ptr),
        (72, fs_leaf2_ptr),
    ]

    def make_extent_bytes(ptr):
        v = bytearray(EXTENT_ITEM_LEN)
        struct.pack_into("<QQII", v, 0, 1, gen, EXTENT_IS_NODE, ptr["crc"])
        v[25] = ptr["level"]
        v[26] = CHECKSUM_KIND_CRC32C
        struct.pack_into("<Q", v, 32, FIRST_SUBVOL)
        return bytes(v)

    ext_blk, ext_ptr = build_leaf(
        64,
        EXTENT_TREE,
        gen,
        KEY_MIN,
        None,
        [((b, T_EXTENT, 1), make_extent_bytes(p)) for b, p in fs_nodes],
    )

    sv_item = bytearray(SUBVOL_ITEM_FIXED_LEN)
    sv_item[SUBVOL_OFF_TREE : SUBVOL_OFF_TREE + PTR_LEN] = encode_ptr(dict(fs_root_ptr, fill=0))
    sv_item[40:56] = uuid
    struct.pack_into("<Q", sv_item, 64, 1)
    struct.pack_into("<Q", sv_item, 88, 261)
    struct.pack_into("<H", sv_item, 104, SUBVOL_ITEM_FIXED_LEN)
    root_blk, root_ptr = build_leaf(
        66,
        ROOT_TREE,
        gen,
        KEY_MIN,
        None,
        [((FIRST_SUBVOL, T_SUBVOL, 0), bytes(sv_item))],
    )

    img_buf = bytearray(total * BLOCK)
    for lb in (LABEL_BLOCKS_FRONT[0], LABEL_BLOCKS_FRONT[1], total - TAIL_BLOCKS):
        img_buf[lb * BLOCK : (lb + 1) * BLOCK] = build_label(lb)

    for g in (1, gen):
        slot_blk = build_slot(g, root_ptr, ext_ptr, grp_ptr)
        for sb in (RING_A + (g % RING_SLOTS), total - RING_SLOTS + (g % RING_SLOTS)):
            img_buf[sb * BLOCK : (sb + 1) * BLOCK] = slot_blk

    for bno, data in (
        (64, ext_blk),
        (65, grp_blk),
        (66, root_blk),
        (67, fs_root),
        (68, fs_int0),
        (69, fs_int1),
        (70, fs_leaf0),
        (71, fs_leaf1),
        (72, fs_leaf2),
    ):
        img_buf[bno * BLOCK : (bno + 1) * BLOCK] = data

    base_bytes = bytes(img_buf)
    inv, meta = inspect_image_stream(io.BytesIO(base_bytes))
    assert inv["total_blocks"] == total
    assert inv["generation"] == gen
    assert len(meta["newest_slot_blocks"]) == 2

    node_by_block = {n["block"]: n for n in inv["nodes"]}
    assert node_by_block[67]["role"] == "root" and node_by_block[67]["level"] == 2
    assert node_by_block[68]["role"] == "internal" and node_by_block[68]["level"] == 1
    assert node_by_block[70]["role"] == "leaf" and node_by_block[70]["level"] == 0

    def changed_blocks(a, b):
        return {
            i
            for i in range(total)
            if a[i * BLOCK : (i + 1) * BLOCK] != b[i * BLOCK : (i + 1) * BLOCK]
        }

    def check_target_damage(target_blk, damage, path_ancestors, extra_checks=None):
        stream = io.BytesIO(base_bytes)
        in_blk_off, _, _ = apply_target_to_stream(
            stream, inv, meta, node_by_block[target_blk], damage, 42, ino=257
        )
        mut_bytes = stream.getvalue()
        assert mut_bytes != base_bytes, f"{damage} changed nothing"
        ch_blks = changed_blocks(base_bytes, mut_bytes)

        if damage == "crc":
            assert ch_blks == {target_blk}, f"crc changed unexpected blocks {ch_blks}"
            t_slice = mut_bytes[target_blk * BLOCK : (target_blk + 1) * BLOCK]
            assert struct.unpack_from("<I", t_slice, NODE_OFF_CRC)[0] != crc32c(t_slice[NODE_CRC_FROM:])
            return

        expected_blks = {target_blk} | set(path_ancestors) | {64, 66} | set(meta["newest_slot_blocks"])
        assert ch_blks == expected_blks, f"{damage}: changed {ch_blks}, expected {expected_blks}"

        # Verify target node CRC is valid and differs only in the damaged field + CRC bytes [4:8].
        t_orig = base_bytes[target_blk * BLOCK : (target_blk + 1) * BLOCK]
        t_mut = mut_bytes[target_blk * BLOCK : (target_blk + 1) * BLOCK]
        t_crc = struct.unpack_from("<I", t_mut, NODE_OFF_CRC)[0]
        assert t_crc == crc32c(t_mut[NODE_CRC_FROM:]), f"{damage} target bad CRC"
        t_diff = {i for i in range(BLOCK) if t_orig[i] != t_mut[i]}
        assert t_diff - set(range(NODE_OFF_CRC, NODE_OFF_CRC + 4)), f"{damage} changed only CRC?"

        # Verify every ancestor along the path + root_tree leaf + slots has valid CRC and matching ptr.crc.
        chain = [target_blk] + list(path_ancestors) + [66]
        for idx in range(len(chain) - 1):
            c_blk = chain[idx]
            p_blk = chain[idx + 1]
            c_crc = struct.unpack_from("<I", mut_bytes, c_blk * BLOCK + NODE_OFF_CRC)[0]
            p_orig = base_bytes[p_blk * BLOCK : (p_blk + 1) * BLOCK]
            p_mut = mut_bytes[p_blk * BLOCK : (p_blk + 1) * BLOCK]
            p_crc = struct.unpack_from("<I", p_mut, NODE_OFF_CRC)[0]
            assert p_crc == crc32c(p_mut[NODE_CRC_FROM:]), f"{damage} parent {p_blk} bad CRC"
            p_diff = {i for i in range(BLOCK) if p_orig[i] != p_mut[i]}
            if p_blk == 66:
                ptr_off = meta["root_ptrs"][FIRST_SUBVOL]["data_off"]
            else:
                c_idx = node_by_block[c_blk]["child_index"]
                ptr_off = HEADER_LEN + c_idx * INTERNAL_ENTRY + KEY_LEN
            assert struct.unpack_from("<I", p_mut, ptr_off + PTR_OFF_CRC)[0] == c_crc
            expected_p_diff = set(range(NODE_OFF_CRC, NODE_OFF_CRC + 4)) | set(
                range(ptr_off + PTR_OFF_CRC, ptr_off + PTR_OFF_CRC + 4)
            )
            assert p_diff <= expected_p_diff, f"{damage} parent {p_blk} extra bytes changed: {p_diff}"

        # The extent items of the changed nodes, and of no others, have the new checksums.
        e_orig = base_bytes[64 * BLOCK : 65 * BLOCK]
        e_mut = mut_bytes[64 * BLOCK : 65 * BLOCK]
        ext_crc = struct.unpack_from("<I", e_mut, NODE_OFF_CRC)[0]
        assert ext_crc == crc32c(e_mut[NODE_CRC_FROM:]), f"{damage} extent leaf bad CRC"
        expected_e_diff = set(range(NODE_OFF_CRC, NODE_OFF_CRC + 4))
        for b, _ in fs_nodes:
            at = find_leaf_value(e_mut, (b, T_EXTENT, 1)) + EXTENT_OFF_CRC
            b_crc = struct.unpack_from("<I", mut_bytes, b * BLOCK + NODE_OFF_CRC)[0]
            assert struct.unpack_from("<I", e_mut, at)[0] == b_crc, f"{damage} extent item of {b}"
            if b in chain:
                expected_e_diff |= set(range(at, at + 4))
        e_diff = {i for i in range(BLOCK) if e_orig[i] != e_mut[i]}
        assert e_diff <= expected_e_diff, f"{damage} extent leaf extra bytes changed"

        root66_crc = struct.unpack_from("<I", mut_bytes, 66 * BLOCK + NODE_OFF_CRC)[0]
        for sb in meta["newest_slot_blocks"]:
            s_orig = base_bytes[sb * BLOCK : (sb + 1) * BLOCK]
            s_mut = mut_bytes[sb * BLOCK : (sb + 1) * BLOCK]
            s_crc = struct.unpack_from("<I", s_mut, SLOT_CRC_AT)[0]
            assert s_crc == crc32c(s_mut[:SLOT_CRC_AT]), f"{damage} slot {sb} bad CRC"
            assert struct.unpack_from("<I", s_mut, SLOT_OFF_ROOT_TREE + PTR_OFF_CRC)[0] == root66_crc
            assert struct.unpack_from("<I", s_mut, SLOT_OFF_EXTENT_TREE + PTR_OFF_CRC)[0] == ext_crc
            s_diff = {i for i in range(BLOCK) if s_orig[i] != s_mut[i]}
            expected_s_diff = set(range(SLOT_CRC_AT, SLOT_CRC_AT + 4)) | set(
                range(SLOT_OFF_ROOT_TREE + PTR_OFF_CRC, SLOT_OFF_ROOT_TREE + PTR_OFF_CRC + 4)
            ) | set(range(SLOT_OFF_EXTENT_TREE + PTR_OFF_CRC, SLOT_OFF_EXTENT_TREE + PTR_OFF_CRC + 4))
            assert s_diff <= expected_s_diff, f"{damage} slot {sb} extra bytes changed: {s_diff}"

        if extra_checks is not None:
            extra_checks(mut_bytes, in_blk_off)

    # Leaf damages on 3-level tree leaf (block 70 -> internal 68 -> root 67 -> root_tree 66 -> slots).
    for d in LEAF_DAMAGES:
        check_target_damage(70, d, [68, 67])

    # link_count on inode 257 in leaf 70.
    def verify_link_count(mut_bytes, in_blk_off):
        assert struct.unpack_from("<I", mut_bytes, 70 * BLOCK + in_blk_off)[0] == 1
        assert inspect_image_stream(io.BytesIO(mut_bytes))[0]["generation"] == gen

    check_target_damage(70, "link_count", [68, 67], verify_link_count)

    # Internal damages on level-1 internal node (block 68 -> root 67 -> root_tree 66 -> slots)
    # and level-2 root node (block 67 -> root_tree 66 -> slots).
    for d in INTERNAL_DAMAGES:
        check_target_damage(68, d, [67])
        check_target_damage(67, d, [])

    print("corrupt.py self-test OK")
    return 0


def main(argv):
    # Preserve legacy positional CLI: corrupt.py <seed> <src> <dst>
    if len(argv) == 4 and argv[1] not in ("list", "plan", "target", "self-test", "-h", "--help"):
        try:
            seed = int(argv[1])
        except ValueError:
            pass
        else:
            run_random_mode(seed, argv[2], argv[3])
            return 0

    p = argparse.ArgumentParser(description="NXFS v1 B-tree node inspector and corrupter")
    sub = p.add_subparsers(dest="cmd", required=True)

    p_list = sub.add_parser("list", help="list B-tree nodes in a v1 image")
    p_list.add_argument("image")
    p_list.add_argument("--json", action="store_true")
    p_list.set_defaults(func=cmd_list)

    p_plan = sub.add_parser("plan", help="generate deterministic targeted corruption plan")
    p_plan.add_argument("image")
    p_plan.add_argument("--seed", type=int, default=1)
    p_plan.add_argument("--json", action="store_true")
    p_plan.set_defaults(func=cmd_plan)

    p_tgt = sub.add_parser("target", help="apply one targeted B-tree node mutation")
    p_tgt.add_argument("src")
    p_tgt.add_argument("dst")
    p_tgt.add_argument("--tree", choices=["root", "fs", "extent", "group", "checksum"])
    p_tgt.add_argument("--role", choices=["root", "internal", "leaf"])
    p_tgt.add_argument("--damage", required=True, choices=ALL_DAMAGES)
    p_tgt.add_argument("--seed", type=int, default=1)
    p_tgt.add_argument("--block", type=int, default=None)
    p_tgt.add_argument("--ino", type=int, default=None)
    p_tgt.add_argument("--root-ino-leaf", action="store_true")
    p_tgt.add_argument("--no-fallback", action="store_true")
    p_tgt.set_defaults(func=cmd_target)

    p_self = sub.add_parser("self-test", help="verify CRC32C and all mutation helpers")
    p_self.set_defaults(func=cmd_self_test)

    args = p.parse_args(argv[1:])
    if args.cmd == "target":
        if args.damage in INODE_DAMAGES:
            if args.ino is None:
                p.error(f"{args.damage} needs --ino")
        elif args.tree is None or args.role is None:
            p.error(f"{args.damage} needs --tree and --role")
    return args.func(args)


if __name__ == "__main__":
    sys.exit(main(sys.argv))
