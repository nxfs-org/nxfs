// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Checksums and tags: one item for each window of blocks (FORMAT 7.4).

use super::*;
use crate::format::items::window::Window;

/// The value of each block that gets one.
type NewValues<'a, const N: usize> = Option<&'a dyn Fn(u64) -> [u8; N]>;

/// The item `old` of a window with other values for the blocks `[from, to)`,
/// which lie in it. An item that cannot be decoded holds nothing. `None`: no
/// block has a value.
fn spliced<const M: usize, const N: usize>(
    key: Key,
    old: Option<&[u8]>,
    from: u64,
    to: u64,
    new: NewValues<'_, N>,
) -> Result<Option<Vec<u8>>> {
    let old = old.and_then(|v| Window::<M, N>::parse(key, v).ok());
    let (mut mask, before, after) = match &old {
        Some(w) => (w.mask(), w.values(0, from), w.values(to, u64::MAX)),
        None => ([0; M], &[][..], &[][..]),
    };
    for b in from..to {
        let i = (b - key.objectid) as usize;
        if new.is_some() {
            mask[i / 8] |= 1 << (i % 8);
        } else {
            mask[i / 8] &= !(1 << (i % 8));
        }
    }
    if mask == [0; M] {
        return Ok(None);
    }
    let added = new.map_or(0, |_| (to - from) as usize * N);
    let mut v = try_vec_with_capacity(M + before.len() + added + after.len())?;
    v.extend_from_slice(&mask);
    v.extend_from_slice(before);
    if let Some(value) = new {
        for b in from..to {
            v.extend_from_slice(&value(b));
        }
    }
    v.extend_from_slice(after);
    Ok(Some(v))
}

impl<D: BlockDevice> Store<D> {
    /// Give the blocks `[start, start + len)` new values, or none.
    #[inline(never)]
    fn put_windows<const M: usize, const N: usize>(
        &mut self,
        tree: u64,
        ty: u8,
        start: u64,
        len: u64,
        new: NewValues<'_, N>,
    ) -> Result<()> {
        let end = start.checked_add(len).ok_or(NxfsError::Corrupted)?;
        let mut at = start;
        while at < end {
            let first = Window::<M, N>::start(at);
            let to = first.saturating_add(Window::<M, N>::BLOCKS).min(end);
            let key = Key::new(first, ty, 0);
            match self.window_with::<M, N>(tree, key, at, to, new)? {
                Some(Some(v)) => self.insert_vec(tree, key, v)?,
                Some(None) => self.delete_existing(tree, &key)?,
                None => {}
            }
            at = to;
        }
        Ok(())
    }

    /// The new value of the item `key` when the blocks `[at, to)` in it get new values.
    /// `None`: it stays as it is; `Some(None)`: nothing is left of it.
    #[inline(never)]
    #[allow(clippy::option_option)]
    fn window_with<const M: usize, const N: usize>(
        &self,
        tree: u64,
        key: Key,
        at: u64,
        to: u64,
        new: NewValues<'_, N>,
    ) -> Result<Option<Option<Vec<u8>>>> {
        self.get_with_shared(tree, &key, |old| {
            let v = spliced::<M, N>(key, old, at, to, new)?;
            Ok((v.as_deref() != old).then_some(v))
        })
    }

    /// The value of each block in `[start, end)`, in order. `Corrupted` if one
    /// has none.
    #[inline(never)]
    fn read_windows<const M: usize, const N: usize>(
        &self,
        tree: u64,
        ty: u8,
        start: u64,
        end: u64,
        take: &mut dyn FnMut([u8; N]),
    ) -> Result<()> {
        let mut at = start;
        while at < end {
            let first = Window::<M, N>::start(at);
            let to = first.saturating_add(Window::<M, N>::BLOCKS).min(end);
            let key = Key::new(first, ty, 0);
            self.get_with_shared(tree, &key, |v| {
                let w = Window::<M, N>::parse(key, v.ok_or(NxfsError::Corrupted)?)?;
                let (values, _) = w.values(at, to).as_chunks::<N>();
                if values.len() as u64 != to - at {
                    return Err(NxfsError::Corrupted);
                }
                values.iter().for_each(|v| take(*v));
                Ok(())
            })?;
            at = to;
        }
        Ok(())
    }

    fn get_in_window<const M: usize, const N: usize>(
        &self,
        tree: u64,
        ty: u8,
        block: u64,
    ) -> Result<Option<[u8; N]>> {
        let key = Key::new(Window::<M, N>::start(block), ty, 0);
        self.get_with_shared(tree, &key, |v| {
            let Some(v) = v else { return Ok(None) };
            Ok(Window::<M, N>::parse(key, v)?.get(block))
        })
    }

    /// Checksums for the blocks from `start` on, in the place of any that a lost
    /// extent has left there.
    pub(crate) fn csum_insert(&mut self, start: u64, crcs: &[u32]) -> Result<()> {
        let value = |b: u64| crcs[(b - start) as usize].to_le_bytes();
        let len = crcs.len() as u64;
        if len == 0 {
            return Ok(());
        }
        self.ensure_tree(CSUM_TREE, TreeSort::Plain, CSUM_TREE)?;
        self.put_windows::<32, 4>(CSUM_TREE, T_CSUM, start, len, Some(&value))
    }

    /// Remove the checksums of `[start, start + len)`.
    pub(crate) fn csum_clear(&mut self, start: u64, len: u64) -> Result<()> {
        if !self.has_csum_tree()? {
            return Ok(());
        }
        self.put_windows::<32, 4>(CSUM_TREE, T_CSUM, start, len, None)
    }

    pub(crate) fn csum_get(&self, block: u64) -> Result<Option<u32>> {
        if !self.has_csum_tree()? {
            return Ok(None);
        }
        let c = self.get_in_window::<32, 4>(CSUM_TREE, T_CSUM, block)?;
        Ok(c.map(u32::from_le_bytes))
    }

    /// The checksums of `[start, end)` into `crcs`; each block must have one.
    pub(crate) fn csum_run(&self, start: u64, end: u64, crcs: &mut Vec<u32>) -> Result<()> {
        crcs.clear();
        if start < end && !self.has_csum_tree()? {
            return Err(NxfsError::Corrupted);
        }
        crcs.try_reserve_exact((end - start) as usize)
            .map_err(|_| no_mem())?;
        self.read_windows::<32, 4>(CSUM_TREE, T_CSUM, start, end, &mut |c| {
            crcs.push(u32::from_le_bytes(c));
        })
    }

    /// Tags for the blocks from `start` on of the unlocked subvolume `subvol`.
    pub(crate) fn tag_insert(
        &mut self,
        subvol: u64,
        start: u64,
        tags: &[[u8; TAG_LEN]],
    ) -> Result<()> {
        if tags.is_empty() {
            return Ok(());
        }
        let tt = self.ensure_tag_tree(subvol)?;
        let value = |b: u64| tags[(b - start) as usize];
        self.put_windows::<8, 16>(tt, T_CRYPT_TAG, start, tags.len() as u64, Some(&value))
    }

    /// Remove the tags of `[start, start + len)`.
    pub(crate) fn tag_remove_range(&mut self, subvol: u64, start: u64, len: u64) -> Result<()> {
        #[cfg(any(test, feature = "test-internals"))]
        TEST_TAG_REMOVALS.with(|n| n.set(n.get() + 1));
        if self.tag_tree_root(subvol)?.is_none() {
            return Ok(());
        }
        let tt = self.ensure_tag_tree(subvol)?;
        self.put_windows::<8, 16>(tt, T_CRYPT_TAG, start, len, None)
    }

    /// The tag of `block` of the unlocked subvolume `subvol`.
    pub(crate) fn tag_get_shared(&self, subvol: u64, block: u64) -> Result<Option<[u8; TAG_LEN]>> {
        if self.tag_tree_root(subvol)?.is_none() {
            return Ok(None);
        }
        self.get_in_window::<8, 16>(tag_tree_id(subvol), T_CRYPT_TAG, block)
    }

    /// The tags of `[start, end)`; each block must have one.
    pub(crate) fn tag_run(&self, subvol: u64, start: u64, end: u64) -> Result<Vec<[u8; TAG_LEN]>> {
        if self.tag_tree_root(subvol)?.is_none() {
            return Err(NxfsError::Corrupted);
        }
        let mut tags = try_vec_with_capacity((end - start) as usize)?;
        let tt = tag_tree_id(subvol);
        self.read_windows::<8, 16>(tt, T_CRYPT_TAG, start, end, &mut |t| tags.push(t))?;
        Ok(tags)
    }

    /// Every copy of `block` can be read, and none has this checksum.
    #[inline(never)]
    pub(crate) fn no_copy_matches(&self, block: u64, crc: u32) -> Result<bool> {
        if block < FIRST_DATA_BLOCK || block >= self.data_end() || self.dev.copies_missing(block) {
            return Ok(false);
        }
        let mut buf = try_boxed_zero_block()?;
        for i in 0..self.dev.copies(block).max(1) {
            if but_no_mem_dev(self.dev.read_copy(block, i, &mut buf))?.is_none()
                || crate::storage::crc32c(&buf[..]) == crc
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::items::window::{Checksums, Tags};

    /// Any change of a window gives the item that `build` makes of the values.
    #[test]
    fn a_spliced_window_is_a_built_one() {
        let mut rng = super::super::super::tests::Rng(5);
        let first = 256 * 7;
        let key = Key::new(first, T_CSUM, 0);
        let mut model = [None; 256];
        let mut item: Option<Vec<u8>> = None;
        for round in 0..3000 {
            let a = rng.below(256) as usize;
            let len = 1 + rng.below(if round % 9 == 0 { 256 } else { 9 }) as usize;
            let z = (a + len).min(256);
            let set = rng.below(2) == 0;
            let stamp = |b: u64| [(b - first) as u8, round as u8, (round >> 8) as u8, 7];
            for (i, m) in model.iter_mut().enumerate().take(z).skip(a) {
                *m = set.then(|| stamp(first + i as u64));
            }
            let new: NewValues<'_, 4> = if set { Some(&stamp) } else { None };
            let (from, to) = (first + a as u64, first + z as u64);
            item = spliced::<32, 4>(key, item.as_deref(), from, to, new).unwrap();
            let built = Checksums::build(first, |b| model[(b - first) as usize]);
            assert_eq!(item, built, "round {round}");
            if let Some(v) = &item {
                let w = Checksums::parse(key, v).unwrap();
                for b in 0..256 {
                    assert_eq!(w.get(first + b), model[b as usize]);
                }
                assert_eq!(w.get(first + 256), None);
                assert_eq!(w.get(first - 1), None);
            }
        }
        // What cannot be decoded holds nothing.
        let odd = [0xff; 40];
        assert_eq!(
            spliced::<32, 4>(key, Some(&odd), first, first + 9, None),
            Ok(None)
        );
        let new = spliced::<32, 4>(key, Some(&odd), first, first + 1, Some(&|_| [1; 4]));
        assert_eq!(new.unwrap().unwrap().len(), 36);
    }

    #[test]
    fn windows_have_the_sizes_of_the_estimates() {
        assert_eq!(Checksums::BLOCKS, super::super::super::fs::CSUM_PER_ITEM);
        assert_eq!(Tags::BLOCKS, CRYPT_TAGS_PER_ITEM);
    }
}
