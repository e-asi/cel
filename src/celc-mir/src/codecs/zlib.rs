//! Bounded pure-Rust DEFLATE (RFC 1951), zlib (RFC 1950), gzip (RFC 1952),
//! CRC-32 (IEEE 802.3), and Adler-32 codecs.
//!
//! All decompression enforces `max_codec_bytes()` strictly during decoding to prevent
//! zip-bomb memory exhaustion.
use std::sync::OnceLock;
use super::max_codec_bytes;

type Result<T> = std::result::Result<T, String>;

const CRC32_TABLES: [[u32; 256]; 4] = {
    const POLY: u32 = 0xEDB8_8320;
    let mut tables = [[0u32; 256]; 4];
    let mut i = 0usize;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            let mask = (c & 1).wrapping_neg();
            c = (c >> 1) ^ (POLY & mask);
            k += 1;
        }
        tables[0][i] = c;
        i += 1;
    }
    let mut i = 0usize;
    while i < 256 {
        let mut c = tables[0][i];
        let mut t = 1usize;
        while t < 4 {
            c = tables[0][(c & 0xFF) as usize] ^ (c >> 8);
            tables[t][i] = c;
            t += 1;
        }
        i += 1;
    }
    tables
};

/// IEEE 802.3 CRC-32 checksum (used by gzip and ZIP).
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    let mut chunks = data.chunks_exact(4);
    for chunk in &mut chunks {
        crc ^= u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        crc = CRC32_TABLES[3][(crc & 0xFF) as usize]
            ^ CRC32_TABLES[2][((crc >> 8) & 0xFF) as usize]
            ^ CRC32_TABLES[1][((crc >> 16) & 0xFF) as usize]
            ^ CRC32_TABLES[0][(crc >> 24) as usize];
    }
    for &b in chunks.remainder() {
        crc = CRC32_TABLES[0][((crc ^ u32::from(b)) & 0xFF) as usize] ^ (crc >> 8);
    }
    !crc
}

/// RFC 1950 Adler-32 checksum (used by zlib).
pub fn adler32(data: &[u8]) -> u32 {
    const MOD: u32 = 65521;
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for chunk in data.chunks(5552) {
        let mut pairs = chunk.chunks_exact(4);
        for p in &mut pairs {
            a += u32::from(p[0]); b += a;
            a += u32::from(p[1]); b += a;
            a += u32::from(p[2]); b += a;
            a += u32::from(p[3]); b += a;
        }
        for &byte in pairs.remainder() {
            a += u32::from(byte);
            b += a;
        }
        a %= MOD;
        b %= MOD;
    }
    (b << 16) | a
}

// ---------------------------------------------------------------------------
// DEFLATE Encoder (RFC 1951): LZ77 + Fixed Huffman, with stored fallback
// ---------------------------------------------------------------------------

const fn rev_bits(value: u32, count: u32) -> u16 {
    (value.reverse_bits() >> (32 - count)) as u16
}

/// Pre-reversed fixed Huffman (code, bit_len) table for literal/length symbols 0..=287.
const FIXED_LITLEN: [(u16, u8); 288] = {
    let mut t = [(0u16, 0u8); 288];
    let mut s = 0usize;
    while s <= 143 {
        t[s] = (rev_bits(0x30 + s as u32, 8), 8);
        s += 1;
    }
    while s <= 255 {
        t[s] = (rev_bits(0x190 + (s - 144) as u32, 9), 9);
        s += 1;
    }
    while s <= 279 {
        t[s] = (rev_bits((s - 256) as u32, 7), 7);
        s += 1;
    }
    while s <= 287 {
        t[s] = (rev_bits(0xC0 + (s - 280) as u32, 8), 8);
        s += 1;
    }
    t
};

/// Pre-reversed 5-bit fixed Huffman distance codes 0..=31.
const REV5: [u8; 32] = {
    let mut t = [0u8; 32];
    let mut i = 0usize;
    while i < 32 {
        t[i] = rev_bits(i as u32, 5) as u8;
        i += 1;
    }
    t
};

struct BitWriter<'a> {
    out: &'a mut Vec<u8>,
    max_out: usize,
    bit_buf: u64,
    bit_len: u32,
}

impl<'a> BitWriter<'a> {
    fn new(out: &'a mut Vec<u8>, max_out: usize) -> Self {
        Self { out, max_out, bit_buf: 0, bit_len: 0 }
    }

    #[inline(always)]
    fn write_bits(&mut self, value: u32, count: u32) -> Result<()> {
        self.bit_buf |= u64::from(value) << self.bit_len;
        self.bit_len += count;
        if self.bit_len >= 32 {
            if self.out.len() + 4 > self.max_out {
                return self.flush_bytes_checked();
            }
            self.out.extend_from_slice(&(self.bit_buf as u32).to_le_bytes());
            self.bit_buf >>= 32;
            self.bit_len -= 32;
        }
        Ok(())
    }

    #[cold]
    fn flush_bytes_checked(&mut self) -> Result<()> {
        while self.bit_len >= 8 {
            if self.out.len() >= self.max_out {
                return Err("compressed output exceeds codec byte limit".into());
            }
            self.out.push((self.bit_buf & 0xFF) as u8);
            self.bit_buf >>= 8;
            self.bit_len -= 8;
        }
        Ok(())
    }

    #[inline(always)]
    fn write_fixed_litlen(&mut self, sym: usize) -> Result<()> {
        let (code, bits) = FIXED_LITLEN[sym];
        self.write_bits(u32::from(code), u32::from(bits))
    }

    fn finish(mut self) -> Result<()> {
        while self.bit_len >= 8 {
            if self.out.len() >= self.max_out {
                return Err("compressed output exceeds codec byte limit".into());
            }
            self.out.push((self.bit_buf & 0xFF) as u8);
            self.bit_buf >>= 8;
            self.bit_len -= 8;
        }
        if self.bit_len > 0 {
            if self.out.len() >= self.max_out {
                return Err("compressed output exceeds codec byte limit".into());
            }
            self.out.push((self.bit_buf & 0xFF) as u8);
        }
        Ok(())
    }
}

const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115,
    131, 163, 195, 227, 258,
];
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12,
    13, 13,
];

/// O(1) lookup table for match length 3..=258 -> (symbol, extra_bits, extra_val).
const LEN_ENCODE_TABLE: [(u16, u8, u8); 259] = {
    let mut t = [(257u16, 0u8, 0u8); 259];
    let mut l = 3usize;
    while l <= 257 {
        let mut i = 27usize;
        loop {
            if l as u16 >= LEN_BASE[i] {
                t[l] = (257 + i as u16, LEN_EXTRA[i], (l as u16 - LEN_BASE[i]) as u8);
                break;
            }
            if i == 0 {
                break;
            }
            i -= 1;
        }
        l += 1;
    }
    t[258] = (285, 0, 0);
    t
};

#[inline(always)]
fn encode_distance(dist: usize) -> (usize, u8, u32) {
    let d = (dist - 1) as u32;
    let sym = if d < 4 {
        d as usize
    } else {
        let msb = 31 - d.leading_zeros();
        ((msb << 1) + ((d >> (msb - 1)) & 1)) as usize
    };
    (sym, DIST_EXTRA[sym], dist as u32 - u32::from(DIST_BASE[sym]))
}

#[inline(always)]
fn match_len(data: &[u8], p: usize, pos: usize, max_len: usize) -> usize {
    let mut mlen = 0usize;
    while mlen + 8 <= max_len {
        let a = u64::from_ne_bytes(data[p + mlen..p + mlen + 8].try_into().unwrap());
        let b = u64::from_ne_bytes(data[pos + mlen..pos + mlen + 8].try_into().unwrap());
        let diff = a ^ b;
        if diff != 0 {
            #[cfg(target_endian = "little")]
            let eq = (diff.trailing_zeros() >> 3) as usize;
            #[cfg(target_endian = "big")]
            let eq = (diff.leading_zeros() >> 3) as usize;
            return mlen + eq;
        }
        mlen += 8;
    }
    while mlen < max_len && data[p + mlen] == data[pos + mlen] {
        mlen += 1;
    }
    mlen
}

fn deflate_stored_into(data: &[u8], out: &mut Vec<u8>, max_out: usize) -> Result<()> {
    let mut pos = 0usize;
    loop {
        let remaining = data.len() - pos;
        let chunk_len = remaining.min(65535);
        let is_final = pos + chunk_len == data.len();
        if out.len() + 5 + chunk_len > max_out {
            return Err("compressed output exceeds codec byte limit".into());
        }
        out.push(if is_final { 1 } else { 0 });
        let len16 = chunk_len as u16;
        out.extend_from_slice(&len16.to_le_bytes());
        out.extend_from_slice(&(!len16).to_le_bytes());
        out.extend_from_slice(&data[pos..pos + chunk_len]);
        pos += chunk_len;
        if is_final {
            break;
        }
    }
    Ok(())
}

fn deflate_raw_into(data: &[u8], out: &mut Vec<u8>, max_out: usize) -> Result<()> {
    let prefix_len = out.len();
    if data.is_empty() {
        let mut w = BitWriter::new(out, max_out);
        w.write_bits(0b011, 3)?; // BFINAL = 1, BTYPE = 01 (fixed Huffman)
        w.write_fixed_litlen(256)?;
        return w.finish();
    }

    const HASH_BITS: usize = 12;
    const HASH_SIZE: usize = 1 << HASH_BITS;
    let mut head = [u32::MAX; HASH_SIZE];
    let mut w = BitWriter::new(out, max_out);
    w.write_bits(0b011, 3)?; // BFINAL = 1, BTYPE = 01 (fixed Huffman)

    let hash3 = |p: usize| -> usize {
        let v = (u32::from(data[p]) << 16)
            ^ (u32::from(data[p + 1]) << 8)
            ^ u32::from(data[p + 2]);
        ((v.wrapping_mul(0x1E35_A7BD)) >> (32 - HASH_BITS)) as usize
    };

    let len = data.len();
    let mut pos = 0usize;
    while pos < len {
        let mut best_len = 0usize;
        let mut best_dist = 0usize;
        if pos + 3 <= len {
            let h = hash3(pos);
            let prev = head[h];
            head[h] = pos as u32;
            if prev != u32::MAX {
                let p = prev as usize;
                let dist = pos - p;
                if dist > 0 && dist <= 32768 {
                    let max_len = (len - pos).min(258);
                    let mlen = match_len(data, p, pos, max_len);
                    if mlen >= 3 {
                        best_len = mlen;
                        best_dist = dist;
                    }
                }
            }
        }
        if best_len >= 3 {
            let (lsym, lextra_bits, lextra_val) = LEN_ENCODE_TABLE[best_len];
            w.write_fixed_litlen(lsym as usize)?;
            if lextra_bits > 0 {
                w.write_bits(u32::from(lextra_val), u32::from(lextra_bits))?;
            }
            let (dsym, dextra_bits, dextra_val) = encode_distance(best_dist);
            w.write_bits(u32::from(REV5[dsym]), 5)?;
            if dextra_bits > 0 {
                w.write_bits(dextra_val, u32::from(dextra_bits))?;
            }
            // Insert head entries for short matches; for long runs cap hash insertions.
            let insert_end = best_len.min(16);
            for step in 1..insert_end {
                if pos + step + 3 <= len {
                    let h = hash3(pos + step);
                    head[h] = (pos + step) as u32;
                }
            }
            pos += best_len;
        } else {
            w.write_fixed_litlen(usize::from(data[pos]))?;
            pos += 1;
        }
    }
    w.write_fixed_litlen(256)?;
    w.finish()?;
    if out.len() - prefix_len > len + 5 {
        out.truncate(prefix_len);
        deflate_stored_into(data, out, max_out)?;
    }
    Ok(())
}

/// Raw DEFLATE compression (RFC 1951).
pub fn deflate_raw(data: &[u8]) -> Result<Vec<u8>> {
    let max_out = max_codec_bytes();
    if data.len() > max_out {
        return Err("binary exceeds codec byte limit".into());
    }
    let mut out = Vec::with_capacity(data.len() / 2 + 16);
    deflate_raw_into(data, &mut out, max_out)?;
    Ok(out)
}

// ---------------------------------------------------------------------------
// DEFLATE Decoder (RFC 1951): Stored + Fixed + Dynamic Huffman
// ---------------------------------------------------------------------------

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    bit_buf: u64,
    bit_len: u32,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0, bit_buf: 0, bit_len: 0 }
    }

    #[inline(always)]
    fn refill(&mut self) {
        if self.bit_len <= 32 && self.pos + 4 <= self.data.len() {
            let word = u32::from_le_bytes([
                self.data[self.pos],
                self.data[self.pos + 1],
                self.data[self.pos + 2],
                self.data[self.pos + 3],
            ]);
            self.bit_buf |= u64::from(word) << self.bit_len;
            self.pos += 4;
            self.bit_len += 32;
        } else {
            while self.bit_len <= 56 && self.pos < self.data.len() {
                self.bit_buf |= u64::from(self.data[self.pos]) << self.bit_len;
                self.pos += 1;
                self.bit_len += 8;
            }
        }
    }

    #[inline(always)]
    fn ensure(&mut self, bits: u32) -> Result<()> {
        if self.bit_len >= bits {
            return Ok(());
        }
        self.refill();
        while self.bit_len < bits {
            if self.pos >= self.data.len() {
                return Err("unexpected end of deflate stream".into());
            }
            self.bit_buf |= u64::from(self.data[self.pos]) << self.bit_len;
            self.pos += 1;
            self.bit_len += 8;
        }
        Ok(())
    }

    #[inline(always)]
    fn read_bits(&mut self, bits: u32) -> Result<u32> {
        if bits == 0 {
            return Ok(0);
        }
        self.ensure(bits)?;
        let val = (self.bit_buf & ((1u64 << bits) - 1)) as u32;
        self.bit_buf >>= bits;
        self.bit_len -= bits;
        Ok(val)
    }

    fn align_byte(&mut self) {
        let drop = self.bit_len % 8;
        self.bit_buf >>= drop;
        self.bit_len -= drop;
    }

    fn read_bytes(&mut self, count: usize) -> Result<&'a [u8]> {
        self.align_byte();
        let buffered = (self.bit_len / 8) as usize;
        if buffered > 0 {
            self.pos -= buffered;
            self.bit_buf = 0;
            self.bit_len = 0;
        }
        let end = self.pos.checked_add(count).ok_or("deflate length overflow")?;
        if end > self.data.len() {
            return Err("unexpected end of stored deflate block".into());
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn byte_position(&self) -> usize {
        self.pos - (self.bit_len / 8) as usize
    }
}

const FAST_BITS: u32 = 9;
const FAST_SIZE: usize = 1 << FAST_BITS;
const FAST_MASK: u64 = (FAST_SIZE as u64) - 1;

struct HuffmanTree {
    fast: [u32; FAST_SIZE],
    counts: [u16; 16],
    symbols: Vec<u16>,
}

impl HuffmanTree {
    fn from_lengths(lengths: &[u8]) -> Result<Self> {
        let mut counts = [0u16; 16];
        for &len in lengths {
            if len as usize >= 16 {
                return Err("invalid huffman code length".into());
            }
            if len > 0 {
                counts[len as usize] += 1;
            }
        }
        let mut offsets = [0u16; 16];
        let mut total = 0u16;
        for bits in 1..16 {
            offsets[bits] = total;
            total = total.checked_add(counts[bits]).ok_or("huffman table overflow")?;
        }
        let mut next_code = [0u32; 16];
        let mut code = 0u32;
        for bits in 1..16 {
            code = (code + u32::from(counts[bits - 1])) << 1;
            next_code[bits] = code;
        }
        let mut fast = [0u32; FAST_SIZE];
        let mut symbols = vec![0u16; total as usize];
        for (sym, &len) in lengths.iter().enumerate() {
            if len > 0 {
                let l = len as usize;
                let idx = offsets[l] as usize;
                symbols[idx] = sym as u16;
                offsets[l] += 1;

                let c = next_code[l];
                next_code[l] += 1;
                if u32::from(len) <= FAST_BITS {
                    let rev = (c.reverse_bits() >> (32 - u32::from(len))) as usize;
                    let step = 1usize << len;
                    let entry = ((sym as u32) << 8) | u32::from(len);
                    let mut p = rev;
                    while p < FAST_SIZE {
                        fast[p] = entry;
                        p += step;
                    }
                }
            }
        }
        Ok(Self { fast, counts, symbols })
    }

    #[inline(always)]
    fn decode(&self, reader: &mut BitReader<'_>) -> Result<u16> {
        if reader.bit_len < 15 {
            reader.refill();
        }
        if reader.bit_len > 0 {
            let entry = self.fast[(reader.bit_buf & FAST_MASK) as usize];
            let bits = entry & 0xFF;
            if bits != 0 && bits <= reader.bit_len {
                reader.bit_buf >>= bits;
                reader.bit_len -= bits;
                return Ok((entry >> 8) as u16);
            }
        }
        self.decode_slow(reader)
    }

    #[cold]
    fn decode_slow(&self, reader: &mut BitReader<'_>) -> Result<u16> {
        let mut code = 0i32;
        let mut first = 0i32;
        let mut index = 0i32;
        for len in 1..16 {
            code |= reader.read_bits(1)? as i32;
            let count = i32::from(self.counts[len]);
            if code - count < first {
                let pos = (index + (code - first)) as usize;
                return self.symbols.get(pos).copied().ok_or_else(|| "invalid huffman code".into());
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        Err("invalid huffman code".into())
    }
}

fn fixed_trees() -> &'static (HuffmanTree, HuffmanTree) {
    static FIXED: OnceLock<(HuffmanTree, HuffmanTree)> = OnceLock::new();
    FIXED.get_or_init(|| {
        let mut lit_lengths = [0u8; 288];
        for b in &mut lit_lengths[0..144] { *b = 8; }
        for b in &mut lit_lengths[144..256] { *b = 9; }
        for b in &mut lit_lengths[256..280] { *b = 7; }
        for b in &mut lit_lengths[280..288] { *b = 8; }
        let dist_lengths = [5u8; 32];
        (
            HuffmanTree::from_lengths(&lit_lengths).expect("fixed litlen tree"),
            HuffmanTree::from_lengths(&dist_lengths).expect("fixed dist tree"),
        )
    })
}

fn dynamic_trees(reader: &mut BitReader<'_>) -> Result<(HuffmanTree, HuffmanTree)> {
    const CL_ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];
    let hlit = reader.read_bits(5)? as usize + 257;
    let hdist = reader.read_bits(5)? as usize + 1;
    let hclen = reader.read_bits(4)? as usize + 4;
    if hlit > 286 || hdist > 30 {
        return Err("invalid dynamic huffman header".into());
    }
    let mut cl_lengths = [0u8; 19];
    for i in 0..hclen {
        cl_lengths[CL_ORDER[i]] = reader.read_bits(3)? as u8;
    }
    let cl_tree = HuffmanTree::from_lengths(&cl_lengths)?;
    let total = hlit + hdist;
    let mut lengths = Vec::with_capacity(total);
    while lengths.len() < total {
        let sym = cl_tree.decode(reader)?;
        match sym {
            0..=15 => lengths.push(sym as u8),
            16 => {
                let prev = *lengths.last().ok_or("invalid huffman repeat code")?;
                let repeat = reader.read_bits(2)? as usize + 3;
                if lengths.len() + repeat > total {
                    return Err("huffman length overflow".into());
                }
                lengths.resize(lengths.len() + repeat, prev);
            }
            17 => {
                let repeat = reader.read_bits(3)? as usize + 3;
                if lengths.len() + repeat > total {
                    return Err("huffman length overflow".into());
                }
                lengths.resize(lengths.len() + repeat, 0);
            }
            18 => {
                let repeat = reader.read_bits(7)? as usize + 11;
                if lengths.len() + repeat > total {
                    return Err("huffman length overflow".into());
                }
                lengths.resize(lengths.len() + repeat, 0);
            }
            _ => return Err("invalid code length symbol".into()),
        }
    }
    Ok((
        HuffmanTree::from_lengths(&lengths[..hlit])?,
        HuffmanTree::from_lengths(&lengths[hlit..])?,
    ))
}

fn inflate_huffman_block(
    reader: &mut BitReader<'_>,
    lit_tree: &HuffmanTree,
    dist_tree: &HuffmanTree,
    out: &mut Vec<u8>,
    max_out: usize,
) -> Result<()> {
    loop {
        let sym = lit_tree.decode(reader)?;
        match sym {
            0..=255 => {
                if out.len() >= max_out {
                    return Err("decompressed output exceeds codec byte limit".into());
                }
                out.push(sym as u8);
            }
            256 => break,
            257..=285 => {
                let idx = (sym - 257) as usize;
                let extra = u32::from(LEN_EXTRA[idx]);
                let length = usize::from(LEN_BASE[idx])
                    + if extra > 0 { reader.read_bits(extra)? as usize } else { 0 };
                let dsym = dist_tree.decode(reader)? as usize;
                if dsym >= DIST_BASE.len() {
                    return Err("invalid deflate distance symbol".into());
                }
                let dextra = u32::from(DIST_EXTRA[dsym]);
                let dist = usize::from(DIST_BASE[dsym])
                    + if dextra > 0 { reader.read_bits(dextra)? as usize } else { 0 };
                if dist == 0 || dist > out.len() {
                    return Err("invalid deflate back-reference distance".into());
                }
                if out.len() + length > max_out {
                    return Err("decompressed output exceeds codec byte limit".into());
                }
                let start = out.len() - dist;
                if dist >= length {
                    out.extend_from_within(start..start + length);
                } else if dist == 1 {
                    let b = out[start];
                    out.resize(out.len() + length, b);
                } else {
                    out.reserve(length);
                    let mut rem = length;
                    let mut cur = start;
                    while rem > 0 {
                        let copy_n = rem.min(out.len() - cur);
                        out.extend_from_within(cur..cur + copy_n);
                        cur += copy_n;
                        rem -= copy_n;
                    }
                }
            }
            _ => return Err("invalid deflate literal/length symbol".into()),
        }
    }
    Ok(())
}

fn inflate_with_consumed(data: &[u8], max_out: usize) -> Result<(Vec<u8>, usize)> {
    let mut reader = BitReader::new(data);
    let mut out = Vec::with_capacity(data.len().saturating_mul(3).min(max_out).min(65536));
    loop {
        let bfinal = reader.read_bits(1)?;
        let btype = reader.read_bits(2)?;
        match btype {
            0 => {
                let hdr = reader.read_bytes(4)?;
                let len = u16::from_le_bytes([hdr[0], hdr[1]]);
                let nlen = u16::from_le_bytes([hdr[2], hdr[3]]);
                if len != !nlen {
                    return Err("corrupt stored deflate block length".into());
                }
                let block = reader.read_bytes(usize::from(len))?;
                if out.len() + block.len() > max_out {
                    return Err("decompressed output exceeds codec byte limit".into());
                }
                out.extend_from_slice(block);
            }
            1 => {
                let (lit_tree, dist_tree) = fixed_trees();
                inflate_huffman_block(&mut reader, lit_tree, dist_tree, &mut out, max_out)?;
            }
            2 => {
                let (lit_tree, dist_tree) = dynamic_trees(&mut reader)?;
                inflate_huffman_block(&mut reader, &lit_tree, &dist_tree, &mut out, max_out)?;
            }
            _ => return Err("invalid deflate block type".into()),
        }
        if bfinal != 0 {
            break;
        }
    }
    let consumed = reader.byte_position();
    Ok((out, consumed))
}

/// Raw INFLATE decompression (RFC 1951).
pub fn inflate_raw(data: &[u8]) -> Result<Vec<u8>> {
    if data.len() > max_codec_bytes() {
        return Err("binary exceeds codec byte limit".into());
    }
    let (out, _) = inflate_with_consumed(data, max_codec_bytes())?;
    Ok(out)
}

/// RFC 1950 zlib compress (CMF/FLG header + DEFLATE + Adler-32 trailer).
pub fn zlib_compress(data: &[u8]) -> Result<Vec<u8>> {
    let max_out = max_codec_bytes();
    if data.len() > max_out {
        return Err("binary exceeds codec byte limit".into());
    }
    let mut out = Vec::with_capacity(data.len() / 2 + 22);
    out.push(0x78); // CM=8 (deflate), CINFO=7 (32K window)
    out.push(0x9C); // FCHECK makes (0x78*256 + 0x9C) % 31 == 0
    deflate_raw_into(data, &mut out, max_out.saturating_sub(4))?;
    if out.len() + 4 > max_out {
        return Err("compressed output exceeds codec byte limit".into());
    }
    out.extend_from_slice(&adler32(data).to_be_bytes());
    Ok(out)
}

/// RFC 1950 zlib uncompress with Adler-32 check and output limit.
pub fn zlib_uncompress(data: &[u8]) -> Result<Vec<u8>> {
    if data.len() > max_codec_bytes() {
        return Err("binary exceeds codec byte limit".into());
    }
    if data.len() < 6 {
        return Err("zlib stream too short".into());
    }
    let cmf = data[0];
    let flg = data[1];
    if (cmf & 0x0F) != 8 || (cmf >> 4) > 7 {
        return Err("unsupported zlib compression method".into());
    }
    if ((u16::from(cmf) << 8) | u16::from(flg)) % 31 != 0 {
        return Err("invalid zlib header checksum".into());
    }
    if (flg & 0x20) != 0 {
        return Err("preset zlib dictionaries are not supported".into());
    }
    let payload = &data[2..data.len() - 4];
    let (out, _) = inflate_with_consumed(payload, max_codec_bytes())?;
    let expected = u32::from_be_bytes([
        data[data.len() - 4],
        data[data.len() - 3],
        data[data.len() - 2],
        data[data.len() - 1],
    ]);
    if adler32(&out) != expected {
        return Err("zlib adler32 checksum mismatch".into());
    }
    Ok(out)
}

/// RFC 1952 gzip compress.
pub fn gzip_compress(data: &[u8]) -> Result<Vec<u8>> {
    let max_out = max_codec_bytes();
    if data.len() > max_out {
        return Err("binary exceeds codec byte limit".into());
    }
    let mut out = Vec::with_capacity(data.len() / 2 + 34);
    out.extend_from_slice(&[0x1F, 0x8B, 0x08, 0x00, 0, 0, 0, 0, 0x00, 0xFF]);
    deflate_raw_into(data, &mut out, max_out.saturating_sub(8))?;
    if out.len() + 8 > max_out {
        return Err("compressed output exceeds codec byte limit".into());
    }
    out.extend_from_slice(&crc32(data).to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    Ok(out)
}

/// RFC 1952 gunzip with CRC-32 and ISIZE verification.
pub fn gunzip_decompress(data: &[u8]) -> Result<Vec<u8>> {
    if data.len() > max_codec_bytes() {
        return Err("binary exceeds codec byte limit".into());
    }
    if data.len() < 18 || data[0] != 0x1F || data[1] != 0x8B || data[2] != 0x08 {
        return Err("invalid gzip header".into());
    }
    let flg = data[3];
    let mut pos = 10usize;
    if (flg & 0x04) != 0 {
        if pos + 2 > data.len() { return Err("truncated gzip extra field".into()); }
        let xlen = u16::from_le_bytes([data[pos], data[pos + 1]]) as usize;
        pos += 2 + xlen;
    }
    if (flg & 0x08) != 0 {
        while pos < data.len() && data[pos] != 0 { pos += 1; }
        pos += 1;
    }
    if (flg & 0x10) != 0 {
        while pos < data.len() && data[pos] != 0 { pos += 1; }
        pos += 1;
    }
    if (flg & 0x02) != 0 {
        pos += 2;
    }
    if pos + 8 > data.len() {
        return Err("truncated gzip stream".into());
    }
    let payload = &data[pos..data.len() - 8];
    let (out, _) = inflate_with_consumed(payload, max_codec_bytes())?;
    let trailer = &data[data.len() - 8..];
    let expected_crc = u32::from_le_bytes([trailer[0], trailer[1], trailer[2], trailer[3]]);
    let expected_size = u32::from_le_bytes([trailer[4], trailer[5], trailer[6], trailer[7]]);
    if crc32(&out) != expected_crc {
        return Err("gzip crc32 checksum mismatch".into());
    }
    if (out.len() as u32) != expected_size {
        return Err("gzip size mismatch".into());
    }
    Ok(out)
}
