//! High-throughput unboxed binary operations:
//! - 64-bit / 32-byte auto-vectorized repeating 4-byte XOR masking (`xor_mask4`)
//! - Zero-slice scoped SIMD substring search (`find_from`)
//! - RFC 7541 / RFC 9204 canonical Huffman 64-bit bit-buffer encoder & 4-bit nibble table decoder

use std::sync::OnceLock;

/// Official RFC 7541 Appendix B canonical Huffman table `(code_lsb_aligned, bit_len)` for bytes `0..=255`.
const HPACK_HUFF_ENC: [(u32, u8); 256] = [
    (0x00001ff8, 13),
    (0x007fffd8, 23),
    (0x0fffffe2, 28),
    (0x0fffffe3, 28),
    (0x0fffffe4, 28),
    (0x0fffffe5, 28),
    (0x0fffffe6, 28),
    (0x0fffffe7, 28),
    (0x0fffffe8, 28),
    (0x00ffffea, 24),
    (0x3ffffffc, 30),
    (0x0fffffe9, 28),
    (0x0fffffea, 28),
    (0x3ffffffd, 30),
    (0x0fffffeb, 28),
    (0x0fffffec, 28),
    (0x0fffffed, 28),
    (0x0fffffee, 28),
    (0x0fffffef, 28),
    (0x0ffffff0, 28),
    (0x0ffffff1, 28),
    (0x0ffffff2, 28),
    (0x3ffffffe, 30),
    (0x0ffffff3, 28),
    (0x0ffffff4, 28),
    (0x0ffffff5, 28),
    (0x0ffffff6, 28),
    (0x0ffffff7, 28),
    (0x0ffffff8, 28),
    (0x0ffffff9, 28),
    (0x0ffffffa, 28),
    (0x0ffffffb, 28),
    (0x00000014, 6),
    (0x000003f8, 10),
    (0x000003f9, 10),
    (0x00000ffa, 12),
    (0x00001ff9, 13),
    (0x00000015, 6),
    (0x000000f8, 8),
    (0x000007fa, 11),
    (0x000003fa, 10),
    (0x000003fb, 10),
    (0x000000f9, 8),
    (0x000007fb, 11),
    (0x000000fa, 8),
    (0x00000016, 6),
    (0x00000017, 6),
    (0x00000018, 6),
    (0x00000000, 5),
    (0x00000001, 5),
    (0x00000002, 5),
    (0x00000019, 6),
    (0x0000001a, 6),
    (0x0000001b, 6),
    (0x0000001c, 6),
    (0x0000001d, 6),
    (0x0000001e, 6),
    (0x0000001f, 6),
    (0x0000005c, 7),
    (0x000000fb, 8),
    (0x00007ffc, 15),
    (0x00000020, 6),
    (0x00000ffb, 12),
    (0x000003fc, 10),
    (0x00001ffa, 13),
    (0x00000021, 6),
    (0x0000005d, 7),
    (0x0000005e, 7),
    (0x0000005f, 7),
    (0x00000060, 7),
    (0x00000061, 7),
    (0x00000062, 7),
    (0x00000063, 7),
    (0x00000064, 7),
    (0x00000065, 7),
    (0x00000066, 7),
    (0x00000067, 7),
    (0x00000068, 7),
    (0x00000069, 7),
    (0x0000006a, 7),
    (0x0000006b, 7),
    (0x0000006c, 7),
    (0x0000006d, 7),
    (0x0000006e, 7),
    (0x0000006f, 7),
    (0x00000070, 7),
    (0x00000071, 7),
    (0x00000072, 7),
    (0x000000fc, 8),
    (0x00000073, 7),
    (0x000000fd, 8),
    (0x00001ffb, 13),
    (0x0007fff0, 19),
    (0x00001ffc, 13),
    (0x00003ffc, 14),
    (0x00000022, 6),
    (0x00007ffd, 15),
    (0x00000003, 5),
    (0x00000023, 6),
    (0x00000004, 5),
    (0x00000024, 6),
    (0x00000005, 5),
    (0x00000025, 6),
    (0x00000026, 6),
    (0x00000027, 6),
    (0x00000006, 5),
    (0x00000074, 7),
    (0x00000075, 7),
    (0x00000028, 6),
    (0x00000029, 6),
    (0x0000002a, 6),
    (0x00000007, 5),
    (0x0000002b, 6),
    (0x00000076, 7),
    (0x0000002c, 6),
    (0x00000008, 5),
    (0x00000009, 5),
    (0x0000002d, 6),
    (0x00000077, 7),
    (0x00000078, 7),
    (0x00000079, 7),
    (0x0000007a, 7),
    (0x0000007b, 7),
    (0x00007ffe, 15),
    (0x000007fc, 11),
    (0x00003ffd, 14),
    (0x00001ffd, 13),
    (0x0ffffffc, 28),
    (0x000fffe6, 20),
    (0x003fffd2, 22),
    (0x000fffe7, 20),
    (0x000fffe8, 20),
    (0x003fffd3, 22),
    (0x003fffd4, 22),
    (0x003fffd5, 22),
    (0x007fffd9, 23),
    (0x003fffd6, 22),
    (0x007fffda, 23),
    (0x007fffdb, 23),
    (0x007fffdc, 23),
    (0x007fffdd, 23),
    (0x007fffde, 23),
    (0x00ffffeb, 24),
    (0x007fffdf, 23),
    (0x00ffffec, 24),
    (0x00ffffed, 24),
    (0x003fffd7, 22),
    (0x007fffe0, 23),
    (0x00ffffee, 24),
    (0x007fffe1, 23),
    (0x007fffe2, 23),
    (0x007fffe3, 23),
    (0x007fffe4, 23),
    (0x001fffdc, 21),
    (0x003fffd8, 22),
    (0x007fffe5, 23),
    (0x003fffd9, 22),
    (0x007fffe6, 23),
    (0x007fffe7, 23),
    (0x00ffffef, 24),
    (0x003fffda, 22),
    (0x001fffdd, 21),
    (0x000fffe9, 20),
    (0x003fffdb, 22),
    (0x003fffdc, 22),
    (0x007fffe8, 23),
    (0x007fffe9, 23),
    (0x001fffde, 21),
    (0x007fffea, 23),
    (0x003fffdd, 22),
    (0x003fffde, 22),
    (0x00fffff0, 24),
    (0x001fffdf, 21),
    (0x003fffdf, 22),
    (0x007fffeb, 23),
    (0x007fffec, 23),
    (0x001fffe0, 21),
    (0x001fffe1, 21),
    (0x003fffe0, 22),
    (0x001fffe2, 21),
    (0x007fffed, 23),
    (0x003fffe1, 22),
    (0x007fffee, 23),
    (0x007fffef, 23),
    (0x000fffea, 20),
    (0x003fffe2, 22),
    (0x003fffe3, 22),
    (0x003fffe4, 22),
    (0x007ffff0, 23),
    (0x003fffe5, 22),
    (0x003fffe6, 22),
    (0x007ffff1, 23),
    (0x03ffffe0, 26),
    (0x03ffffe1, 26),
    (0x000fffeb, 20),
    (0x0007fff1, 19),
    (0x003fffe7, 22),
    (0x007ffff2, 23),
    (0x003fffe8, 22),
    (0x01ffffec, 25),
    (0x03ffffe2, 26),
    (0x03ffffe3, 26),
    (0x03ffffe4, 26),
    (0x07ffffde, 27),
    (0x07ffffdf, 27),
    (0x03ffffe5, 26),
    (0x00fffff1, 24),
    (0x01ffffed, 25),
    (0x0007fff2, 19),
    (0x001fffe3, 21),
    (0x03ffffe6, 26),
    (0x07ffffe0, 27),
    (0x07ffffe1, 27),
    (0x03ffffe7, 26),
    (0x07ffffe2, 27),
    (0x00fffff2, 24),
    (0x001fffe4, 21),
    (0x001fffe5, 21),
    (0x03ffffe8, 26),
    (0x03ffffe9, 26),
    (0x0ffffffd, 28),
    (0x07ffffe3, 27),
    (0x07ffffe4, 27),
    (0x07ffffe5, 27),
    (0x000fffec, 20),
    (0x00fffff3, 24),
    (0x000fffed, 20),
    (0x001fffe6, 21),
    (0x003fffe9, 22),
    (0x001fffe7, 21),
    (0x001fffe8, 21),
    (0x007ffff3, 23),
    (0x003fffea, 22),
    (0x003fffeb, 22),
    (0x01ffffee, 25),
    (0x01ffffef, 25),
    (0x00fffff4, 24),
    (0x00fffff5, 24),
    (0x03ffffea, 26),
    (0x007ffff4, 23),
    (0x03ffffeb, 26),
    (0x07ffffe6, 27),
    (0x03ffffec, 26),
    (0x03ffffed, 26),
    (0x07ffffe7, 27),
    (0x07ffffe8, 27),
    (0x07ffffe9, 27),
    (0x07ffffea, 27),
    (0x07ffffeb, 27),
    (0x0ffffffe, 28),
    (0x07ffffec, 27),
    (0x07ffffed, 27),
    (0x07ffffee, 27),
    (0x07ffffef, 27),
    (0x07fffff0, 27),
    (0x03ffffee, 26),
];

const NIBBLE_FLAG_SYM: u32 = 1 << 16;
const NIBBLE_FLAG_FAIL: u32 = 1 << 17;
const NIBBLE_FLAG_ACCEPT: u32 = 1 << 18;

type NibbleDecodeTable = [[u32; 16]; 256];

fn hpack_decode_table() -> &'static NibbleDecodeTable {
    static TABLE: OnceLock<Box<NibbleDecodeTable>> = OnceLock::new();
    TABLE.get_or_init(|| {
        // Build binary trie of 256 interior nodes (`0..=255`) for 257 leaves (`0..=255` + EOS `256`).
        // Edge encoding: >= 0 => next interior node `0..=255`; < 0 => leaf symbol `-(edge + 1)` (`0..=256`).
        let mut trie = [[i32::MIN; 2]; 256];
        let mut next_node = 1usize;

        for (sym, &(code, bl)) in HPACK_HUFF_ENC
            .iter()
            .enumerate()
            .chain(std::iter::once((256usize, &(0x3fff_ffffu32, 30u8))))
        {
            let mut cur = 0usize;
            for bit_idx in (0..bl).rev() {
                let bit = ((code >> bit_idx) & 1) as usize;
                if bit_idx == 0 {
                    trie[cur][bit] = -((sym as i32) + 1);
                } else {
                    let edge = trie[cur][bit];
                    if edge == i32::MIN {
                        let alloc = next_node;
                        next_node += 1;
                        trie[cur][bit] = alloc as i32;
                        cur = alloc;
                    } else {
                        debug_assert!(edge >= 0);
                        cur = edge as usize;
                    }
                }
            }
        }
        debug_assert_eq!(next_node, 256);

        // Identify the 8 valid EOS-padding states (0..=7 consecutive `1` bits from root `0`).
        let mut accept_state = [false; 256];
        accept_state[0] = true;
        let mut spine = 0usize;
        for _ in 1..=7 {
            let edge = trie[spine][1];
            if edge >= 0 {
                spine = edge as usize;
                accept_state[spine] = true;
            }
        }

        let mut nibble_tbl = Box::new([[0u32; 16]; 256]);
        for (start_state, row) in nibble_tbl.iter_mut().enumerate() {
            for (nib, slot) in row.iter_mut().enumerate() {
                let mut cur = start_state;
                let mut emitted: Option<u8> = None;
                let mut failed = false;
                for shift in (0..4).rev() {
                    let bit = (nib >> shift) & 1;
                    let edge = trie[cur][bit];
                    if edge < 0 {
                        let sym = (-edge - 1) as usize;
                        if sym == 256 {
                            failed = true;
                            break;
                        }
                        debug_assert!(emitted.is_none());
                        emitted = Some(sym as u8);
                        cur = 0;
                    } else {
                        cur = edge as usize;
                    }
                }
                let mut entry = (cur as u32) & 0xFF;
                if failed {
                    entry |= NIBBLE_FLAG_FAIL;
                } else {
                    if let Some(sym) = emitted {
                        entry |= NIBBLE_FLAG_SYM | (u32::from(sym) << 8);
                    }
                    if accept_state[cur] {
                        entry |= NIBBLE_FLAG_ACCEPT;
                    }
                }
                *slot = entry;
            }
        }
        nibble_tbl
    })
}

/// Scoped zero-slice SIMD substring search in `subject[start..]`, returning absolute byte offset.
#[inline]
pub fn find_from(subject: &[u8], pattern: &[u8], start: usize) -> Option<u64> {
    if start > subject.len() {
        return None;
    }
    if pattern.is_empty() {
        return Some(start as u64);
    }
    let hay = &subject[start..];
    let rel = match pattern.len() {
        1 => memchr::memchr(pattern[0], hay),
        _ => memchr::memmem::find(hay, pattern),
    }?;
    Some((start + rel) as u64)
}

/// Apply a repeating 4-byte XOR mask (`mask_be32` low 32 bits in network byte order `[m0, m1, m2, m3]`)
/// across `data` using 32-byte unrolled 64-bit word operations.
pub fn xor_mask4(data: &[u8], mask_be32: u64, max_bytes: usize) -> Result<Vec<u8>, String> {
    if data.len() > max_bytes {
        return Err("binary exceeds codec byte limit".into());
    }
    let mut out = vec![0u8; data.len()];
    xor_mask4_into(data, &mut out, mask_be32);
    Ok(out)
}

#[inline]
pub fn xor_mask4_into(src: &[u8], dst: &mut [u8], mask_be32: u64) {
    debug_assert_eq!(src.len(), dst.len());
    let [m0, m1, m2, m3] = (mask_be32 as u32).to_be_bytes();
    if (m0 | m1 | m2 | m3) == 0 || src.is_empty() {
        dst.copy_from_slice(src);
        return;
    }
    let mask64 = u64::from_ne_bytes([m0, m1, m2, m3, m0, m1, m2, m3]);
    let (src_chunks, src_rem) = src.as_chunks::<32>();
    let (dst_chunks, dst_rem) = dst.as_chunks_mut::<32>();
    for (s32, d32) in src_chunks.iter().zip(dst_chunks.iter_mut()) {
        let w0 = u64::from_ne_bytes([s32[0], s32[1], s32[2], s32[3], s32[4], s32[5], s32[6], s32[7]]) ^ mask64;
        let w1 = u64::from_ne_bytes([s32[8], s32[9], s32[10], s32[11], s32[12], s32[13], s32[14], s32[15]]) ^ mask64;
        let w2 = u64::from_ne_bytes([s32[16], s32[17], s32[18], s32[19], s32[20], s32[21], s32[22], s32[23]]) ^ mask64;
        let w3 = u64::from_ne_bytes([s32[24], s32[25], s32[26], s32[27], s32[28], s32[29], s32[30], s32[31]]) ^ mask64;
        d32[0..8].copy_from_slice(&w0.to_ne_bytes());
        d32[8..16].copy_from_slice(&w1.to_ne_bytes());
        d32[16..24].copy_from_slice(&w2.to_ne_bytes());
        d32[24..32].copy_from_slice(&w3.to_ne_bytes());
    }
    let (s8s, s_tail) = src_rem.as_chunks::<8>();
    let (d8s, d_tail) = dst_rem.as_chunks_mut::<8>();
    for (s8, d8) in s8s.iter().zip(d8s.iter_mut()) {
        let w = u64::from_ne_bytes(*s8) ^ mask64;
        d8.copy_from_slice(&w.to_ne_bytes());
    }
    let mask_arr = [m0, m1, m2, m3];
    for (i, (&sb, db)) in s_tail.iter().zip(d_tail.iter_mut()).enumerate() {
        *db = sb ^ mask_arr[i & 3];
    }
}

/// Encode `raw` using RFC 7541 Appendix B canonical Huffman codes with 1-bit EOS MSB padding.
pub fn hpack_huffman_encode(raw: &[u8], max_bytes: usize) -> Result<Vec<u8>, String> {
    if raw.len() > max_bytes {
        return Err("binary exceeds codec byte limit".into());
    }
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::with_capacity(raw.len());
    let mut acc: u64 = 0;
    let mut bits: u32 = 0;
    for &sym in raw {
        let (code, bl) = HPACK_HUFF_ENC[usize::from(sym)];
        let bl_u32 = u32::from(bl);
        acc = (acc << bl_u32) | u64::from(code);
        bits += bl_u32;
        while bits >= 8 {
            bits -= 8;
            if out.len() >= max_bytes {
                return Err("HPACK Huffman output exceeds codec byte limit".into());
            }
            out.push(((acc >> bits) & 0xFF) as u8);
        }
        if bits == 0 {
            acc = 0;
        } else {
            acc &= (1u64 << bits) - 1;
        }
    }
    if bits > 0 {
        let pad = 8 - bits;
        if out.len() >= max_bytes {
            return Err("HPACK Huffman output exceeds codec byte limit".into());
        }
        let b = ((acc << pad) | ((1u64 << pad) - 1)) & 0xFF;
        out.push(b as u8);
    }
    Ok(out)
}

/// Decode `wire` using RFC 7541 Appendix B 4-bit nibble state machine with strict Section 5.2 EOS validation.
pub fn hpack_huffman_decode(wire: &[u8], max_bytes: usize) -> Result<Vec<u8>, String> {
    if wire.len() > max_bytes {
        return Err("binary exceeds codec byte limit".into());
    }
    if wire.is_empty() {
        return Ok(Vec::new());
    }
    let tbl = hpack_decode_table();
    let cap = (wire.len().saturating_mul(8) / 5).min(max_bytes);
    let mut out = Vec::with_capacity(cap);
    let mut state = 0usize;
    let mut accept = true;
    for &b in wire {
        let e_hi = tbl[state][usize::from(b >> 4)];
        if (e_hi & NIBBLE_FLAG_FAIL) != 0 {
            return Err("invalid HPACK Huffman code or EOS in stream".into());
        }
        if (e_hi & NIBBLE_FLAG_SYM) != 0 {
            if out.len() >= max_bytes {
                return Err("decoded HPACK Huffman string exceeds codec byte limit".into());
            }
            out.push((e_hi >> 8) as u8);
        }
        state = (e_hi & 0xFF) as usize;

        let e_lo = tbl[state][usize::from(b & 0x0F)];
        if (e_lo & NIBBLE_FLAG_FAIL) != 0 {
            return Err("invalid HPACK Huffman code or EOS in stream".into());
        }
        if (e_lo & NIBBLE_FLAG_SYM) != 0 {
            if out.len() >= max_bytes {
                return Err("decoded HPACK Huffman string exceeds codec byte limit".into());
            }
            out.push((e_lo >> 8) as u8);
        }
        state = (e_lo & 0xFF) as usize;
        accept = (e_lo & NIBBLE_FLAG_ACCEPT) != 0;
    }
    if !accept {
        return Err("invalid HPACK Huffman EOS padding".into());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xor_mask4_roundtrips_arbitrary_lengths_and_alignments() {
        let mask = 0x37fa_213du64;
        for len in [0, 1, 2, 3, 4, 7, 8, 15, 31, 32, 33, 63, 64, 1025, 65537] {
            let orig: Vec<u8> = (0..len).map(|i| ((i * 73 + 19) & 0xFF) as u8).collect();
            let masked = xor_mask4(&orig, mask, 1 << 20).unwrap();
            if len > 0 {
                assert_ne!(masked, orig);
            }
            let unmasked = xor_mask4(&masked, mask, 1 << 20).unwrap();
            assert_eq!(unmasked, orig);
        }
    }

    #[test]
    fn hpack_huffman_rfc7541_vectors_and_strict_eos_padding() {
        // RFC 7541 Appendix C.4.1 examples
        let cases: &[(&[u8], &[u8])] = &[
            (b"www.example.com", &[0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90, 0xf4, 0xff]),
            (b"no-cache", &[0xa8, 0xeb, 0x10, 0x64, 0x9c, 0xbf]),
            (b"custom-key", &[0x25, 0xa8, 0x49, 0xe9, 0x5b, 0xa9, 0x7d, 0x7f]),
            (b"custom-value", &[0x25, 0xa8, 0x49, 0xe9, 0x5b, 0xb8, 0xe8, 0xb4, 0xbf]),
        ];
        for &(plain, expected_wire) in cases {
            let enc = hpack_huffman_encode(plain, 4096).unwrap();
            assert_eq!(enc, expected_wire);
            let dec = hpack_huffman_decode(&enc, 4096).unwrap();
            assert_eq!(dec, plain);
        }

        // Full 256-byte alphabet roundtrip
        let all_bytes: Vec<u8> = (0..=255u8).collect();
        let enc_all = hpack_huffman_encode(&all_bytes, 4096).unwrap();
        let dec_all = hpack_huffman_decode(&enc_all, 4096).unwrap();
        assert_eq!(dec_all, all_bytes);

        // Padding > 7 bits (extra 0xff after byte-aligned output) must fail
        let mut over_padded = hpack_huffman_encode(b"a", 4096).unwrap(); // 'a' is 5 bits + 3 bits 1-pad = 1 byte
        over_padded.push(0xff); // 3 + 8 = 11 bits of 1-padding -> invalid!
        assert!(hpack_huffman_decode(&over_padded, 4096).is_err());

        // Non-1 padding bit must fail
        let bad_pad = [0x18u8]; // 'a' (00011) + 000 padding instead of 111
        assert!(hpack_huffman_decode(&bad_pad, 4096).is_err());

        // Embedded 30-bit EOS (0x3fffffff + 11 -> 0xff, 0xff, 0xff, 0xff) must fail
        assert!(hpack_huffman_decode(&[0xff, 0xff, 0xff, 0xff], 4096).is_err());
    }
}
