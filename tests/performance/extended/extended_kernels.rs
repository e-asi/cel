use std::collections::HashMap;
use std::env;
use std::hint::black_box;
use std::time::Instant;

#[inline]
fn mix(total: u64, value: u64) -> u64 {
    (total.wrapping_mul(33).wrapping_add(value)) % 1_000_000_007
}

fn fp_matmul_hash(n: u64, seed: u64) -> u64 {
    let n_usize = n as usize;
    let size = n_usize * n_usize;
    let mut a = Vec::with_capacity(size);
    let mut b = Vec::with_capacity(size);
    let mut va = 0.25f64;
    let mut vb = 0.5f64;
    for i in 0..size as u64 {
        va += if (i + seed) % 2 == 0 { 0.125 } else { 0.25 };
        if va >= 8.0 { va -= 8.0; }
        vb += if (i + seed) % 3 == 0 { 0.25 } else { 0.125 };
        if vb >= 8.0 { vb -= 8.0; }
        a.push(va);
        b.push(vb);
    }
    let mut hits = 0u64;
    for r in 0..n_usize {
        for c in 0..n_usize {
            let mut sum = 0.0f64;
            for k in 0..n_usize {
                sum += a[r * n_usize + k] * b[k * n_usize + c];
            }
            if sum > 300.0 { hits += 1; }
        }
    }
    hits
}

fn resp_parser(n: u64, seed: u64) -> u64 {
    let frame = b"*3\r\n$3\r\nSET\r\n$5\r\nkey01\r\n$8\r\nvalue123\r\n";
    let flen = frame.len();
    let mut total = seed % 1_000_000_007;
    for _ in 0..n {
        let mut pos = 0usize;
        if pos < flen && frame[pos] == b'*' {
            pos += 1;
            let mut argc = 0u64;
            while pos < flen && frame[pos] != b'\r' {
                argc = argc * 10 + u64::from(frame[pos] - b'0');
                pos += 1;
            }
            pos += 2;
            for _ in 0..argc {
                if pos < flen && frame[pos] == b'$' {
                    pos += 1;
                    let mut blen = 0usize;
                    while pos < flen && frame[pos] != b'\r' {
                        blen = blen * 10 + usize::from(frame[pos] - b'0');
                        pos += 1;
                    }
                    pos += 2;
                    for _ in 0..blen {
                        if pos < flen {
                            total = mix(total, u64::from(frame[pos]));
                            pos += 1;
                        }
                    }
                    pos += 2;
                }
            }
        }
    }
    total
}

fn large_map_cow_iter(n: u64, seed: u64) -> u64 {
    let mut m: HashMap<u64, u64> = HashMap::with_capacity(n as usize);
    for i in 0..n {
        m.insert(i, (i * 13 + seed) % 65521);
    }
    let snap = m.clone();
    for j in 0..n {
        let k = (j * 29 + seed) % n;
        let prev = m.get(&k).copied().unwrap_or(0);
        m.insert(k, (prev + j + 7) % 65521);
    }
    let mut total = 0u64;
    for q in 0..n {
        let v1 = snap.get(&q).copied().unwrap_or(0);
        let v2 = m.get(&q).copied().unwrap_or(0);
        total = mix(total, (v1 + v2) % 65521);
    }
    total
}

fn large_binary_chunk_concat(n: u64, seed: u64) -> u64 {
    let mut buf: Vec<u8> = Vec::with_capacity((n * 4) as usize);
    for i in 0..n {
        buf.push(((i + seed) & 255) as u8);
        buf.push(((i * 3 + seed) & 255) as u8);
        buf.push(((i * 7 + seed) & 255) as u8);
        buf.push(((i * 11 + seed) & 255) as u8);
    }
    let mut total = buf.len() as u64;
    for &b in &buf {
        total = mix(total, u64::from(b));
    }
    total
}

fn run_one(name: &str, n: u64, seed: u64, reps: usize) {
    let f: fn(u64, u64) -> u64 = match name {
        "fp_matmul_hash" => fp_matmul_hash,
        "resp_parser" => resp_parser,
        "large_map_cow_iter" => large_map_cow_iter,
        "large_binary_chunk_concat" => large_binary_chunk_concat,
        other => panic!("unknown kernel: {other}"),
    };
    let _ = black_box(f(black_box(n), black_box(seed)));
    let mut times = Vec::with_capacity(reps);
    let mut checksum = 0u64;
    for _ in 0..reps {
        let t0 = Instant::now();
        checksum = black_box(f(black_box(n), black_box(seed)));
        times.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    times.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let med = times[times.len() / 2];
    println!("{{\"lang\":\"rust\",\"kernel\":\"{name}\",\"n\":{n},\"median_ms\":{med:.4},\"checksum\":{checksum}}}");
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let reps: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(5);
    let quick = args.iter().any(|a| a == "--quick");
    if quick {
        run_one("fp_matmul_hash", 24, 7, reps);
        run_one("resp_parser", 2000, 7, reps);
        run_one("large_map_cow_iter", 2048, 7, reps);
        run_one("large_binary_chunk_concat", 4096, 7, reps);
    } else {
        run_one("fp_matmul_hash", 48, 7, reps);
        run_one("resp_parser", 10000, 7, reps);
        run_one("large_map_cow_iter", 8192, 7, reps);
        run_one("large_binary_chunk_concat", 32768, 7, reps);
    }
}
