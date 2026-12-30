// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

// The code against the text of the format, and against the locked registry.

use super::fields::FieldInfo;
use super::registry::*;
use super::*;
use std::fmt::Write;

const FORMAT: &str = include_str!("../../docs/v1/FORMAT.md");
const ENCRYPTION: &str = include_str!("../../docs/v1/ENCRYPTION.md");
const POOLS: &str = include_str!("../../docs/v1/POOLS.md");
const STREAM: &str = include_str!("../../docs/v1/STREAM.md");
const NAMESPACE: &str = include_str!("../../docs/v1/NAMESPACE.md");

/// Off and size of every field in the first table behind `anchor`, without
/// the reserved ones and what lies behind `len`.
fn table(text: &str, anchor: &str, len: usize) -> Vec<(usize, usize)> {
    let at = text.find(anchor).unwrap_or_else(|| panic!("no {anchor}"));
    text[at..]
        .lines()
        .skip_while(|l| !l.starts_with("| Off |"))
        .skip(2)
        .take_while(|l| l.starts_with('|'))
        .filter_map(|l| {
            let c: Vec<&str> = l.split('|').map(str::trim).collect();
            let (off, size) = (c[1].parse().ok()?, c[2].parse().ok()?);
            (!c[3].starts_with("reserved") && off < len).then_some((off, size))
        })
        .collect()
}

fn compare(anchor: &str, len: usize, fields: &[FieldInfo]) {
    compare_in(FORMAT, anchor, len, fields);
}

fn compare_in(text: &str, anchor: &str, len: usize, fields: &[FieldInfo]) {
    let ours: Vec<_> = fields.iter().map(|f| (f.off, f.size)).collect();
    assert_eq!(ours, table(text, anchor, len), "{anchor}");
}

#[test]
fn field_tables_match_the_text() {
    compare("## 2. Label", 128, label::LABEL_FIELDS);
    compare("### 3.1 Fixed part", 512, slot::SLOT_FIELDS);
    compare("## 5. Node", 96, node::HEAD_FIELDS);
    use items::{crypt, extent, file_extent, inode, subvol};
    compare("**Subvolume item**", 176, subvol::SUBVOL_FIELDS);
    compare("### 7.2 Extent tree", 56, extent::EXTENT_FIELDS);
    compare("### 7.3 Group tree", 64, extent::GROUP_FIELDS);
    compare("**Inode item**", 160, inode::INODE_FIELDS);
    compare("**File extent item**", 48, file_extent::FILE_EXTENT_FIELDS);
    let e = ENCRYPTION;
    compare_in(e, "**Offset 0, header**", 8, crypt::CRYPT_HEADER_FIELDS);
    compare_in(e, "**Offset 1 + index", 104, crypt::KEY_SLOT_FIELDS);
    let meta = "It is found only from the item `(0, CRYPT_META, 0)`";
    compare_in(e, meta, 64, crypt::CRYPT_META_FIELDS);
}

/// The same for a layout that stands in one line of the text, like
/// `` `count u16 | reserved 6` ``: the first one behind `anchor`. It ends with
/// the first part that has no fixed size. Gives its length too.
fn line_of_fields(text: &str, anchor: &str) -> (Vec<(usize, usize)>, usize) {
    let at = text.find(anchor).unwrap_or_else(|| panic!("no {anchor}"));
    let line = text[at + anchor.len()..].split('`').nth(1).unwrap();
    let (mut fields, mut off) = (Vec::new(), 0);
    for part in line.replace('\\', "").split(['|', ',']) {
        let size = part.split_whitespace().find_map(|w| match w {
            "u8" => Some(1),
            "u16" => Some(2),
            "u32" => Some(4),
            "u64" | "i64" => Some(8),
            // "reserved 6", "salt 32"
            n if part.split_whitespace().count() == 2 => n.parse().ok(),
            _ => None,
        });
        let Some(size) = size else { break };
        if !part.trim().starts_with("reserved") {
            fields.push((off, size));
        }
        off += size;
    }
    (fields, off)
}

#[test]
fn records_and_headers_match_the_text() {
    compare_in(
        POOLS,
        "## 2. The member record",
        96,
        records_pool::MEMBER_FIELDS,
    );
    for (text, anchor, fields, len) in [
        (
            POOLS,
            "Header, 32 bytes: ",
            records_pool::MEMBERS_HEAD_FIELDS,
            records_pool::MembersHeadRef::LEN,
        ),
        (
            POOLS,
            "Record 17 has them: ",
            records_pool::SYSTEM_HEAD_FIELDS,
            records_pool::SystemHeadRef::LEN,
        ),
        (
            POOLS,
            "`count u16 | reserved 6`, then for each ",
            records_pool::SYSTEM_ENTRY_FIELDS,
            records_pool::SystemEntryRef::LEN,
        ),
        (
            ENCRYPTION,
            "| 1 | Argon2id of the passphrase, 32 bytes | ",
            items::crypt::ARGON2_FIELDS,
            items::crypt::Argon2Params::LEN,
        ),
        (
            NAMESPACE,
            "stored only if it saves at least one block: ",
            lz4_head::LZ4_HEAD_FIELDS,
            lz4_head::Lz4HeadRef::LEN,
        ),
    ] {
        let ours: Vec<_> = fields.iter().map(|f| (f.off, f.size)).collect();
        assert_eq!((ours, len), line_of_fields(text, anchor), "{anchor}");
    }
}

#[test]
fn stream_records_match_the_text() {
    use stream::*;
    compare_in(STREAM, "## 2. Records", 16, HEAD_FIELDS);
    compare_in(STREAM, "## 3. HEADER", 104, HEADER_FIELDS);
    compare_in(STREAM, "## 4. INODE", 104, INODE_FIELDS);
    let records: [(u16, &str, &[FieldInfo], usize); 11] = [
        (REC_SUBVOL, "SUBVOL", SUBVOL_FIELDS, SubvolRef::LEN),
        (REC_LINK, "LINK", LINK_FIELDS, LinkRef::LEN),
        (REC_UNLINK, "UNLINK", NAMED_FIELDS, NamedRef::LEN),
        (REC_SYMLINK, "SYMLINK", NAMED_FIELDS, NamedRef::LEN),
        (REC_WRITE, "WRITE", WRITE_FIELDS, WriteRef::LEN),
        (REC_HOLE, "HOLE", HOLE_FIELDS, HoleRef::LEN),
        (REC_TRUNCATE, "TRUNCATE", TRUNCATE_FIELDS, TruncateRef::LEN),
        (REC_XATTR_SET, "XATTR_SET", XATTR_FIELDS, XattrRef::LEN),
        (REC_XATTR_DEL, "XATTR_DEL", NAMED_FIELDS, NamedRef::LEN),
        (REC_DELETE, "DELETE", DELETE_FIELDS, DeleteRef::LEN),
        (REC_END, "END", END_FIELDS, EndRef::LEN),
    ];
    for (number, name, fields, len) in records {
        let ours: Vec<_> = fields.iter().map(|f| (f.off, f.size)).collect();
        let anchor = format!("| {number} | {name} | ");
        assert_eq!((ours, len), line_of_fields(STREAM, &anchor), "{name}");
    }
    let limit = "`fixed_len` ≤ `len` ≤ 1 MiB + 1024";
    assert!(STREAM.contains(limit) && MAX_PAYLOAD == (1 << 20) + 1024);
}

fn registry_text() -> String {
    let mut t = String::new();
    for (n, name) in TREES {
        writeln!(t, "tree {n} {name}").unwrap();
    }
    for (n, name) in ITEM_TYPES {
        writeln!(t, "item {n} {name}").unwrap();
    }
    for f in FEATURES {
        writeln!(t, "feature {:?} {} {}", f.class, f.bit, f.name).unwrap();
    }
    for (tag, class, version, name) in RECORDS {
        writeln!(t, "record {tag} class {class} version {version} {name}").unwrap();
    }
    for (what, n, name) in KINDS {
        writeln!(t, "{what} {n} {name}").unwrap();
    }
    t
}

/// A line may be added to `registry.lock`. None may ever change or go.
#[test]
fn registry_matches_the_locked_copy() {
    assert_eq!(registry_text(), include_str!("registry.lock"));
}

#[test]
fn registry_matches_the_text() {
    let at = FORMAT.find("**Item types.**").unwrap();
    let mut types: Vec<(u8, String)> = FORMAT[at..]
        .lines()
        .skip_while(|l| !l.starts_with("| No."))
        .skip(2)
        .take_while(|l| l.starts_with('|'))
        .flat_map(|l| {
            let c: Vec<&str> = l.split('|').map(str::trim).collect();
            [(c[1], c[2]), (c[3], c[4])].map(|(n, name)| (n.to_string(), name.to_string()))
        })
        .filter_map(|(n, name)| Some((n.parse().ok()?, name)))
        .collect();
    types.sort();
    let ours: Vec<_> = ITEM_TYPES
        .iter()
        .map(|&(n, s)| (n, s.to_string()))
        .collect();
    assert_eq!(ours, types);

    for f in FEATURES {
        let row = format!("| incompat | {} | `{}` |", f.bit, f.name);
        assert!(FORMAT.contains(&row), "{row}");
        let local = FORMAT.lines().find(|l| l.starts_with(&row)).unwrap();
        let says = local.split('|').nth(4).unwrap().trim();
        assert_eq!(says == "yes", f.bit >= FIRST_LOCAL_BIT, "{row}");
    }
}

#[test]
fn numbers_are_used_once() {
    fn once<T: Ord + Copy>(mut v: Vec<T>) {
        let n = v.len();
        v.sort();
        v.dedup();
        assert_eq!(v.len(), n);
    }
    once(ITEM_TYPES.iter().map(|t| t.0).collect());
    once(TREES.iter().map(|t| t.0).collect());
    once(RECORDS.iter().map(|r| r.0).collect());
    once(FEATURES.iter().map(|f| (f.class, f.bit)).collect());
    once(KINDS.iter().map(|k| (k.0, k.1)).collect());
}

#[test]
fn a_number_says_what_an_old_version_does() {
    for ty in 0..=255 {
        let want = match ty {
            0 | 255 => None,
            1..=127 => Some(Class::Incompat),
            128..=191 => Some(Class::RoCompat),
            _ => Some(Class::Compat),
        };
        assert_eq!(item_class(ty), want);
    }
    // Every item of the first version must be known to every version.
    assert!(ITEM_TYPES.iter().all(|t| t.0 < 128));
}

#[test]
fn keys_are_ordered_and_have_a_next() {
    let k = Key::new(7, 3, 9);
    assert_eq!(Key::read(&k.to_bytes()).unwrap(), k);
    assert!(Key::read(&k.to_bytes()[..16]).is_err());
    assert_eq!(k.next(), Some(Key::new(7, 3, 10)));
    assert_eq!(Key::new(7, 3, u64::MAX).next(), Some(Key::new(7, 4, 0)));
    assert_eq!(Key::new(7, 255, u64::MAX).next(), Some(Key::new(8, 0, 0)));
    assert_eq!(Key::NO_LIMIT.next(), None);
    assert!(Key::new(1, 9, 9) < Key::new(2, 0, 0) && Key::new(1, 1, 9) < Key::new(1, 2, 0));
}
