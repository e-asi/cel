use super::mix;
use std::hint::black_box;

fn packet(word: u16) -> Vec<u8> {
    let [low, high] = word.to_le_bytes();
    vec![202, 3, low, high, low, 201, 17]
}

fn decode_packet(data: &[u8]) -> u64 {
    match data {
        [202, 3, low, high, a, b, c] => {
            u64::from(u16::from_le_bytes([*low, *high]))
                + u64::from(*a) * 3
                + u64::from(*b) * 5
                + u64::from(*c) * 7
        }
        _ => 0,
    }
}

pub fn binary_match(n: u64, seed: u64) -> u64 {
    let packets = [
        packet(seed as u16),
        vec![203, 3, 0, 0, 1, 201, 17],
        packet((seed + 1) as u16),
        vec![202, 4, 0, 0, 1, 201, 17],
    ];
    (0..n)
        .map(|i| decode_packet(black_box(&packets[((i + seed) & 3) as usize])))
        .sum()
}

fn digest_bytes(data: &[u8]) -> u64 {
    data.iter()
        .fold(data.len() as u64, |sum, byte| mix(sum, u64::from(*byte)))
}

pub fn binary_construct(n: u64, seed: u64) -> u64 {
    (0..n).fold(0, |sum, i| {
        let data = packet((i * 257 + seed) as u16);
        mix(sum, digest_bytes(black_box(&data)))
    })
}

pub fn binary_append_byte(n: u64, seed: u64) -> u64 {
    let mut data = Vec::new();
    for i in 0..n {
        data.push((i + seed) as u8);
    }
    digest_bytes(&data)
}

pub fn binary_append_chunk(n: u64, seed: u64) -> u64 {
    let mut data = Vec::new();
    for i in 0..n {
        let word = (i * 257 + seed) as u16;
        let [low, high] = word.to_le_bytes();
        let [other_high, other_low] = (!word).to_be_bytes();
        data.extend_from_slice(&[low, high, other_high, other_low]);
    }
    digest_bytes(&data)
}

fn bitfield_packet(word24: u32) -> Vec<u8> {
    let b0 = (word24 & 0xFF) as u8;
    let b1 = ((word24 >> 8) & 0xFF) as u8;
    let b2 = ((word24 >> 16) & 0xFF) as u8;
    vec![(13u8 << 4) | 3u8, b0, b1, b2, b0, 201, 17]
}

fn decode_bitfield_packet(data: &[u8]) -> u64 {
    if data.len() < 4 {
        return 0;
    }
    let magic = data[0] >> 4;
    let length = (data[0] & 0x0F) as usize;
    if magic != 13 || length != 3 || data.len() != 4 + length {
        return 0;
    }
    let word24 = u64::from(data[1]) | (u64::from(data[2]) << 8) | (u64::from(data[3]) << 16);
    word24 + u64::from(data[4]) * 3 + u64::from(data[5]) * 5 + u64::from(data[6]) * 7
}

pub fn bitfield_match(n: u64, seed: u64) -> u64 {
    let w0 = ((seed * 257) & 0xFF_FFFF) as u32;
    let w1 = (((seed + 1) * 257) & 0xFF_FFFF) as u32;
    let packets = [
        bitfield_packet(w0),
        vec![0xE3, 0, 0, 0, 1, 201, 17],
        bitfield_packet(w1),
        vec![0xD4, 0, 0, 0, 1, 201, 17],
    ];
    (0..n)
        .map(|i| decode_bitfield_packet(black_box(&packets[((i + seed) & 3) as usize])))
        .sum()
}

pub fn bitfield_construct(n: u64, seed: u64) -> u64 {
    (0..n).fold(0, |sum, i| {
        let data = bitfield_packet(((i * 65793 + seed) & 0xFF_FFFF) as u32);
        mix(sum, digest_bytes(black_box(&data)))
    })
}
