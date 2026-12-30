// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Minimal `#![no_std]` LZ4 block codec for NXFS transparent compression.
#![allow(clippy::result_unit_err, clippy::collapsible_if)]

/// From the start of the last match to the end of the block at least.
const LAST_MATCH: usize = 12;
/// At the end of the block, not a part of a match.
const LAST_LITERALS: usize = 5;

/// Compress a single block (up to 64 KiB) using the standard LZ4 block format.
/// Returns the number of bytes written to `output`, or `None` if output is too small or
/// there is no memory for the table: the caller then stores the bytes as they are.
///
/// The end is as the format wants it, and as other decoders demand it: the last match
/// starts at least 12 bytes before the end, and the last 5 bytes are literals.
pub fn compress_block(input: &[u8], output: &mut [u8]) -> Option<usize> {
    if input.is_empty() {
        return Some(0);
    }
    const HASH_LOG: usize = 12; // 4096 hash slots
    const HASH_SIZE: usize = 1 << HASH_LOG;
    // (On the heap: 8 KiB are half of a kernel's stack.)
    let mut table = alloc::vec::Vec::new();
    table.try_reserve_exact(HASH_SIZE).ok()?;
    table.resize(HASH_SIZE, 0u16);

    let mut in_pos = 0usize;
    let mut anchor = 0usize;
    let mut out_pos = 0usize;
    let mut misses = 0usize;

    let hash = |val: u32| -> usize { ((val.wrapping_mul(2654435761)) >> (32 - HASH_LOG)) as usize };

    while in_pos + LAST_MATCH <= input.len() {
        let val = u32::from_le_bytes([
            input[in_pos],
            input[in_pos + 1],
            input[in_pos + 2],
            input[in_pos + 3],
        ]);
        let h = hash(val);
        let match_pos = table[h] as usize;
        table[h] = in_pos as u16;

        if match_pos < in_pos
            && (in_pos - match_pos) <= 65535
            && input[match_pos..match_pos + 4] == input[in_pos..in_pos + 4]
        {
            // Match found!
            // 1. Emit literals from anchor..in_pos
            let lit_len = in_pos - anchor;
            let token_pos = out_pos;
            if out_pos >= output.len() {
                return None;
            }
            out_pos += 1;

            let lit_token = if lit_len >= 15 { 15 } else { lit_len as u8 };
            if lit_len >= 15 {
                let mut rem = lit_len - 15;
                while rem >= 255 {
                    if out_pos >= output.len() {
                        return None;
                    }
                    output[out_pos] = 255;
                    out_pos += 1;
                    rem -= 255;
                }
                if out_pos >= output.len() {
                    return None;
                }
                output[out_pos] = rem as u8;
                out_pos += 1;
            }
            if out_pos + lit_len > output.len() {
                return None;
            }
            output[out_pos..out_pos + lit_len].copy_from_slice(&input[anchor..anchor + lit_len]);
            out_pos += lit_len;

            // 2. Emit offset
            let offset = (in_pos - match_pos) as u16;
            if out_pos + 2 > output.len() {
                return None;
            }
            output[out_pos..out_pos + 2].copy_from_slice(&offset.to_le_bytes());
            out_pos += 2;

            // 3. Find match length beyond 4
            let end = input.len() - LAST_LITERALS;
            let match_len = 4 + same_bytes(input, match_pos + 4, in_pos + 4, end);
            in_pos += match_len;
            anchor = in_pos;
            misses = 0;

            // 4. Encode match length in token
            let m_len_code = match_len - 4;
            let match_token = if m_len_code >= 15 {
                15
            } else {
                m_len_code as u8
            };
            output[token_pos] = (lit_token << 4) | match_token;

            if m_len_code >= 15 {
                let mut rem = m_len_code - 15;
                while rem >= 255 {
                    if out_pos >= output.len() {
                        return None;
                    }
                    output[out_pos] = 255;
                    out_pos += 1;
                    rem -= 255;
                }
                if out_pos >= output.len() {
                    return None;
                }
                output[out_pos] = rem as u8;
                out_pos += 1;
            }
            continue;
        }
        // Longer steps through what does not repeat.
        misses += 1;
        in_pos += 1 + (misses >> 6);
    }

    // Trailing literals
    let lit_len = input.len() - anchor;
    let token_pos = out_pos;
    if out_pos >= output.len() {
        return None;
    }
    out_pos += 1;

    let lit_token = if lit_len >= 15 { 15 } else { lit_len as u8 };
    output[token_pos] = lit_token << 4;

    if lit_len >= 15 {
        let mut rem = lit_len - 15;
        while rem >= 255 {
            if out_pos >= output.len() {
                return None;
            }
            output[out_pos] = 255;
            out_pos += 1;
            rem -= 255;
        }
        if out_pos >= output.len() {
            return None;
        }
        output[out_pos] = rem as u8;
        out_pos += 1;
    }
    if out_pos + lit_len > output.len() {
        return None;
    }
    output[out_pos..out_pos + lit_len].copy_from_slice(&input[anchor..anchor + lit_len]);
    out_pos += lit_len;

    Some(out_pos)
}

/// Copy the `len` bytes that begin `offset` before `at` to `at`. They may overlap: then
/// what was copied repeats.
#[inline]
fn copy_match(out: &mut [u8], at: usize, offset: usize, len: usize) {
    let from = at - offset;
    if offset >= 16
        && len <= 16
        && let Some(whole) = out.get_mut(from..at + 16)
    {
        // Most of them. (What is behind the match is written later.)
        let (old, new) = whole.split_at_mut(offset);
        new.copy_from_slice(&old[..16]);
        return;
    }
    let mut done = 0;
    while done < len {
        // All from `from` to here repeats every `offset` bytes.
        let n = (offset + done).min(len - done);
        out.copy_within(from..from + n, at + done);
        done += n;
    }
}

/// How many bytes from `a` and from `b` on are the same, before `end` (`a < b`).
#[inline]
fn same_bytes(data: &[u8], a: usize, b: usize, end: usize) -> usize {
    let (x, y) = (&data[a..a + (end - b)], &data[b..end]);
    let (xs, ys) = (x.as_chunks::<8>().0, y.as_chunks::<8>().0);
    let mut n = 0;
    for (p, q) in xs.iter().zip(ys) {
        let differ = u64::from_le_bytes(*p) ^ u64::from_le_bytes(*q);
        if differ != 0 {
            return n + (differ.trailing_zeros() / 8) as usize;
        }
        n += 8;
    }
    n + x[n..]
        .iter()
        .zip(&y[n..])
        .take_while(|(p, q)| p == q)
        .count()
}

/// Decompress a single LZ4 block from `input` into `output`.
/// Returns the number of uncompressed bytes produced.
/// (Bytes of `output` behind that length may have been overwritten.)
pub fn decompress_block(input: &[u8], output: &mut [u8]) -> Result<usize, ()> {
    let mut in_pos = 0usize;
    let mut out_pos = 0usize;

    while in_pos < input.len() {
        let token = input[in_pos];
        in_pos += 1;

        let mut lit_len = (token >> 4) as usize;
        if lit_len == 15 {
            loop {
                if in_pos >= input.len() {
                    return Err(());
                }
                let extra = input[in_pos] as usize;
                in_pos += 1;
                lit_len = lit_len.checked_add(extra).ok_or(())?;
                if extra < 255 {
                    break;
                }
            }
        }

        let literal_end = in_pos.checked_add(lit_len).ok_or(())?;
        let output_end = out_pos.checked_add(lit_len).ok_or(())?;
        if literal_end > input.len() || output_end > output.len() {
            return Err(());
        }
        match (
            output.get_mut(out_pos..out_pos + 16),
            input.get(in_pos..in_pos + 16),
        ) {
            // Most of them. (What is behind them is written later.)
            (Some(new), Some(old)) if lit_len <= 16 => new.copy_from_slice(old),
            _ => output[out_pos..output_end].copy_from_slice(&input[in_pos..literal_end]),
        }
        in_pos = literal_end;
        out_pos = output_end;

        if in_pos >= input.len() {
            break;
        }

        if in_pos + 2 > input.len() {
            return Err(());
        }
        let offset = u16::from_le_bytes([input[in_pos], input[in_pos + 1]]) as usize;
        in_pos += 2;
        if offset == 0 || offset > out_pos {
            return Err(());
        }

        let mut match_len = (token & 0x0F) as usize + 4;
        if (token & 0x0F) == 15 {
            loop {
                if in_pos >= input.len() {
                    return Err(());
                }
                let extra = input[in_pos] as usize;
                in_pos += 1;
                match_len = match_len.checked_add(extra).ok_or(())?;
                if extra < 255 {
                    break;
                }
            }
        }

        let match_end = out_pos.checked_add(match_len).ok_or(())?;
        if match_end > output.len() {
            return Err(());
        }

        copy_match(output, out_pos, offset, match_len);
        out_pos = match_end;
    }

    Ok(out_pos)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_lz4_roundtrip_basic() {
        let text = b"The quick brown fox jumps over the lazy dog. The quick brown fox jumps over the lazy dog.";
        let mut comp = [0u8; 256];
        let clen = compress_block(text, &mut comp).expect("compression failed");
        let mut decomp = [0u8; 256];
        let dlen = decompress_block(&comp[..clen], &mut decomp).expect("decompression failed");
        assert_eq!(dlen, text.len());
        assert_eq!(&decomp[..dlen], text);
    }

    /// The format read in the plainest way.
    fn plain_decompress(input: &[u8], most: usize) -> Result<Vec<u8>, ()> {
        let mut out: Vec<u8> = Vec::new();
        let mut rest = input.iter().copied();
        let long = |rest: &mut dyn Iterator<Item = u8>, nibble: u8| {
            let mut len = usize::from(nibble);
            let mut more = if nibble == 15 { 255 } else { 0 };
            while more == 255 {
                more = rest.next().ok_or(())?;
                len += usize::from(more);
            }
            Ok(len)
        };
        while let Some(token) = rest.next() {
            for _ in 0..long(&mut rest, token >> 4)? {
                out.push(rest.next().ok_or(())?);
            }
            let Some(low) = rest.next() else { break };
            let offset = usize::from(low) + 256 * usize::from(rest.next().ok_or(())?);
            let len = long(&mut rest, token & 15)? + 4;
            if offset == 0 || offset > out.len() || out.len() + len > most {
                return Err(());
            }
            for _ in 0..len {
                out.push(out[out.len() - offset]);
            }
        }
        if out.len() > most { Err(()) } else { Ok(out) }
    }

    #[test]
    fn the_fast_decoder_reads_the_same_as_a_plain_one() {
        let mut state = 7u64;
        let mut random = |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 8) as usize % n
        };
        let mut refused = 0;
        for round in 0..6000 {
            // Pieces that are new, and pieces that were there before.
            let len = 1 + random([40, 300, 5000, 65536][round % 4]);
            let mut data: Vec<u8> = Vec::new();
            while data.len() < len {
                let n = 1 + random([6, 20, 300][round % 3]);
                let near = [4, 30, 3000][random(3)];
                let back = 1 + random(near);
                for _ in 0..n {
                    match data.len().checked_sub(back).filter(|_| n % 4 != 0) {
                        Some(at) => data.push(data[at]),
                        None => data.push(random(256) as u8),
                    }
                }
            }
            data.truncate(len);
            let mut block = vec![0; len + len / 255 + 16];
            let n = compress_block(&data, &mut block).unwrap();
            block.truncate(n);
            assert_eq!(plain_decompress(&block, len).as_ref(), Ok(&data));
            let mut out = vec![0xEE; len];
            assert_eq!(decompress_block(&block, &mut out), Ok(len));
            assert!(out == data);
            // Less room than wanted is refused, and also without room it does not panic.
            assert_eq!(compress_block(&data, &mut vec![0; n - 1]), None);
            for _ in 0..4 {
                let mut bad = block.clone();
                match random(3) {
                    0 => bad.truncate(random(n)),
                    _ => bad[random(n.min(200))] = random(256) as u8,
                }
                let want = plain_decompress(&bad, len);
                let got = decompress_block(&bad, &mut out);
                assert_eq!(got, want.as_ref().map(|w| w.len()).map_err(|_| ()));
                match want {
                    Ok(w) => assert!(out[..w.len()] == w),
                    Err(()) => refused += 1,
                }
            }
        }
        assert!(refused > 3000, "{refused}");
    }

    /// Where the matches of a block start and end in the data.
    fn matches(block: &[u8]) -> (Vec<(usize, usize)>, usize) {
        let (mut at, mut out, mut found) = (0, 0, Vec::new());
        let long = |at: &mut usize, nibble: u8| {
            let mut len = usize::from(nibble);
            let mut more = if nibble == 15 { 255 } else { 0 };
            while more == 255 {
                more = block[*at];
                *at += 1;
                len += usize::from(more);
            }
            len
        };
        loop {
            let token = block[at];
            at += 1;
            let literals = long(&mut at, token >> 4);
            at += literals;
            out += literals;
            if at == block.len() {
                assert_eq!(token & 15, 0);
                return (found, out);
            }
            at += 2;
            let len = 4 + long(&mut at, token & 15);
            found.push((out, out + len));
            out += len;
        }
    }

    #[test]
    fn lz4_blocks_end_as_other_decoders_demand() {
        let mut state = 1u32;
        let mut random = || {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (state >> 16) as u8
        };
        for len in (1..200).chain([4096, 8192, 8193, 65535, 65536]) {
            let noise: Vec<u8> = (0..len).map(|_| random()).collect();
            for period in [1, 3, 4, 7, 11, 64, 5000] {
                let data: Vec<u8> = (0..len).map(|i| noise[i % period % len]).collect();
                let mut block = vec![0; len + len / 255 + 16];
                let n = compress_block(&data, &mut block).unwrap();
                let (found, end) = matches(&block[..n]);
                assert_eq!(end, len);
                for (from, to) in found {
                    assert!(
                        from + 12 <= len && to + 5 <= len,
                        "{len} {period}: {from}..{to}"
                    );
                }
                let mut back = vec![0; len];
                assert_eq!(decompress_block(&block[..n], &mut back), Ok(len));
                assert_eq!(back, data);
            }
        }
    }
}
