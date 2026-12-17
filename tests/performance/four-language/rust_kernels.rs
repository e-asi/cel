use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::thread;
use std::time::Duration;

#[path = "binary_kernels.rs"]
mod binary_kernels;
#[path = "scalar_kernels.rs"]
mod scalar_kernels;

fn item(i: u64, seed: u64) -> u64 {
    (i * 73 + seed * 29 + (i % 13) * 11) % 257
}

pub fn mix(total: u64, value: u64) -> u64 {
    (total * 33 + value) % 1_000_000_007
}

fn integer_branch(n: u64, seed: u64) -> u64 {
    let mut x = seed;
    let mut total = 0;
    for _ in 0..n {
        x = (x * 48271 + 1) % 65521;
        total += match x % 4 {
            0 => x,
            1 => 2 * x + 1,
            2 => x / 3,
            _ => x + 7,
        };
    }
    total
}

fn float_accumulate(n: u64, seed: u64) -> u64 {
    let mut x = 0.0_f64;
    let mut hits = 0;
    for i in 0..n {
        x = if (i + seed) % 3 == 0 {
            x + 1.25
        } else {
            x * 0.5 + 0.75
        };
        hits += u64::from(x > 2.0);
    }
    hits
}

fn insertion_sort(n: u64, seed: u64) -> u64 {
    let mut sorted = Vec::new();
    for i in 0..n {
        let x = item(i, seed);
        let mut pos = sorted.len();
        while pos > 0 && sorted[pos - 1] > x {
            pos -= 1;
        }
        sorted.insert(pos, x);
    }
    sorted.into_iter().fold(0, mix)
}

fn binary_search(n: u64, seed: u64) -> u64 {
    let values: Vec<_> = (0..n).map(|i| seed + i * 2).collect();
    let mut total = 0;
    for i in 0..n {
        let needle = seed + (i * 37 + seed) % (2 * n + 5);
        let (mut lo, mut hi) = (0, values.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if values[mid] < needle {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let hit = if values.get(lo) == Some(&needle) {
            lo as u64 + 1
        } else {
            0
        };
        total = mix(total, hit);
    }
    total
}

fn filter_map(n: u64, seed: u64) -> u64 {
    let input: Vec<_> = (0..n).map(|i| item(i, seed)).collect();
    let output: Vec<_> = input
        .into_iter()
        .filter(|x| x % 3 == 0)
        .map(|x| x * 3 + 1)
        .collect();
    output.into_iter().fold(0, mix)
}

fn map_updates(n: u64, seed: u64) -> u64 {
    let key = |i| (i * 73 + seed) % 65521;
    let mut entries = HashMap::new();
    for i in 0..n {
        entries.insert(key(i), i + seed);
    }
    for i in (0..n).step_by(3) {
        entries.insert(key(i), i + 2 * seed);
    }
    for i in (0..n).step_by(2) {
        entries.remove(&key(i));
    }
    (0..n).fold(entries.len() as u64, |total, i| {
        mix(total, *entries.get(&key(i)).unwrap_or(&0))
    })
}

fn indexed_update(n: u64, seed: u64) -> u64 {
    let mut values: Vec<_> = (0..n).map(|i| item(i, seed)).collect();
    for i in 0..n {
        let index = ((i * 73 + seed) % n) as usize;
        values[index] += seed % 17 + 1;
    }
    values.into_iter().fold(0, mix)
}

fn text_search(n: u64, seed: u64) -> u64 {
    let mut text = String::new();
    for i in 0..n {
        text.push_str(if (i + seed) % 7 == 0 {
            "xyz:tag!"
        } else {
            "abc|def,"
        });
    }
    let at = text.find("tag!").map_or(0, |i| i as u64 + 1);
    mix(
        text.len() as u64,
        at + 1_000_000 * u64::from(text.contains("missing")),
    )
}

struct Record {
    x: u64,
    y: u64,
    enabled: bool,
}

fn normalize(entry: Record) -> Result<u64, u64> {
    if entry.enabled {
        Ok(entry.x + entry.y)
    } else {
        Err(entry.y + 1)
    }
}

fn records_result(n: u64, seed: u64) -> u64 {
    let rows: Vec<_> = (0..n)
        .map(|i| Record {
            x: item(i, seed),
            y: i % 19,
            enabled: (i + seed) % 5 != 0,
        })
        .collect();
    rows.into_iter()
        .map(|row| normalize(row).unwrap_or_else(|error| 1024 + error))
        .fold(0, mix)
}

fn binary_roundtrip(n: u64, seed: u64) -> u64 {
    let mut data = Vec::new();
    for i in 0..n {
        let value = (i * 521 + seed * 29) % 65536;
        data.extend_from_slice(&(value as u16).to_be_bytes());
    }
    data.chunks_exact(2)
        .map(|pair| u64::from(u16::from_be_bytes([pair[0], pair[1]])))
        .fold(0, mix)
}

enum Chain {
    End,
    Link(u64, Box<Chain>),
}

fn fib_pure(value: u64) -> u64 {
    if value < 2 {
        value
    } else {
        fib_pure(value - 1) + fib_pure(value - 2)
    }
}

fn depth_walk(value: u64) -> u64 {
    if value == 0 {
        0
    } else {
        (value * 7 + 3) % 1009 + depth_walk(value - 1)
    }
}

fn recursion(n: u64, seed: u64) -> u64 {
    let rounds = n / 4096 + 1;
    let mut total = 0;
    for i in 0..rounds {
        total = mix(total, fib_pure(18 + (i + seed) % 3));
        total = mix(total, depth_walk(90 + i % 9));
    }
    total
}

struct Cell {
    a: u64,
    b: u64,
    c: u64,
}

fn alloc_churn(n: u64, seed: u64) -> u64 {
    let mut total = 0;
    let mut batch: Vec<Cell> = Vec::new();
    for i in 0..n {
        batch.push(Cell {
            a: i + seed,
            b: (i * 31 + seed) % 4096,
            c: i % 97,
        });
        if batch.len() >= 256 {
            for cell in &batch {
                total = mix(total, cell.a + cell.b + cell.c);
            }
            batch = Vec::new();
        }
    }
    for cell in &batch {
        total = mix(total, cell.a + cell.b + cell.c);
    }
    total
}

fn chain_build(n: u64, seed: u64) -> Chain {
    if n == 0 {
        Chain::End
    } else {
        Chain::Link(item(n, seed), Box::new(chain_build(n - 1, seed)))
    }
}

fn chain_sum(chain: &Chain) -> u64 {
    match chain {
        Chain::End => 0,
        Chain::Link(value, rest) => value + chain_sum(rest),
    }
}

fn list_recursion(n: u64, seed: u64) -> u64 {
    let rounds = n / 64 + 1;
    let mut total = 0;
    for i in 0..rounds {
        total = mix(total, chain_sum(&chain_build(64, seed + i)));
    }
    total
}

fn bitmix(n: u64, seed: u64) -> u64 {
    const MASK: u64 = 0xFFFF_FFFF;
    let mut hash: u64 = 2_166_136_261;
    let mut data: Vec<u8> = Vec::with_capacity(n as usize * 2);
    for i in 0..n {
        let value = (i * 2654435761 + seed * 40503) % 65536;
        data.push((value >> 8) as u8);
        data.push((value & 255) as u8);
        hash = (hash ^ value) * 16777619;
        hash &= MASK;
        hash = ((hash << 7) | (hash >> 25)) & MASK;
    }
    let mut total = mix(data.len() as u64, hash);
    for byte in &data {
        total = mix(total, u64::from(*byte) * 31 + (total >> 3));
    }
    total
}

fn validate(value: u64, ok: bool) -> Result<u64, u64> {
    if ok {
        Ok((value * 3 + 1) % 1_000_003)
    } else {
        Err((value * 3 + 2) % 1_000_003)
    }
}

fn ok_path(n: u64, seed: u64) -> u64 {
    let mut total = 0;
    for i in 0..n {
        total = match validate(item(i, seed), true) {
            Ok(value) => mix(total, value),
            Err(error) => mix(total, 1024 + error),
        };
    }
    total
}

fn error_path(n: u64, seed: u64) -> u64 {
    let mut total = 0;
    for i in 0..n {
        total = match validate(item(i, seed), i % 2 == 0) {
            Ok(value) => mix(total, value),
            Err(error) => mix(total, 1024 + error),
        };
    }
    total
}

pub fn kernel(name: &str) -> fn(u64, u64) -> u64 {
    match name {
        "integer_branch" => integer_branch,
        "float_accumulate" => float_accumulate,
        "insertion_sort" => insertion_sort,
        "binary_search" => binary_search,
        "filter_map" => filter_map,
        "indexed_update" => indexed_update,
        "map_updates" => map_updates,
        "text_search" => text_search,
        "records_result" => records_result,
        "binary_roundtrip" => binary_roundtrip,
        "recursion" => recursion,
        "alloc_churn" => alloc_churn,
        "list_recursion" => list_recursion,
        "owned_recursion" => list_recursion,
        "bitmix" => bitmix,
        "ok_path" => ok_path,
        "error_path" => error_path,
        "binary_match" => binary_kernels::binary_match,
        "binary_construct" => binary_kernels::binary_construct,
        "binary_append_byte" => binary_kernels::binary_append_byte,
        "binary_append_chunk" => binary_kernels::binary_append_chunk,
        _ => scalar_kernels::kernel(name).unwrap_or_else(|| panic!("unknown kernel {name}")),
    }
}

pub fn process_case(name: &str) -> u64 {
    match name {
        "startup" => 42,
        "startup_medium" => 42,
        "startup_large" => 42,
        "file_pipeline" => {
            let mut output = Vec::new();
            for index in 0..4 {
                output.extend(fs::read(format!("input-{index}.bin")).unwrap());
                output.extend([index, 255]);
            }
            fs::write("output.bin", &output).unwrap();
            output.len() as u64
        }
        "worker_fanout" => {
            let workers: Vec<_> = (37..41)
                .map(|seed| thread::spawn(move || integer_branch(4096, seed)))
                .collect();
            workers
                .into_iter()
                .map(|worker| worker.join().unwrap())
                .fold(0, mix)
        }
        _ => panic!("unknown process case {name}"),
    }
}

pub fn tcp_echo(port: &str, payload_str: &str) -> u64 {
    let payload = payload_str.as_bytes();
    let mut socket = TcpStream::connect(("127.0.0.1", port.parse::<u16>().unwrap())).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    socket.write_all(payload).unwrap();
    socket.shutdown(Shutdown::Write).unwrap();
    let mut reply = Vec::new();
    socket.take(1025).read_to_end(&mut reply).unwrap();
    assert_eq!(reply, payload);
    reply.iter().fold(0u64, |acc, &b| mix(acc, b as u64))
}
