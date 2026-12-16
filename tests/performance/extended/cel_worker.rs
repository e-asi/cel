use std::{
    env,
    hint::black_box,
    time::Instant,
};

use cel_eval::{Options, PreparedSyncProgram};
use celc_mir::sum_layout::Value;

#[global_allocator]
static ALLOCATOR: cel_allocator::RuntimeAllocator = cel_allocator::RuntimeAllocator;

const EXTENDED_SOURCE: &str = include_str!("extended_kernels.cer");

struct KernelSpec {
    name: &'static str,
    entry: &'static str,
    n: u64,
    returns_result: bool,
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

fn run_kernel(
    compiled: &PreparedSyncProgram,
    name: &str,
    entry: &str,
    n: u64,
    reps: usize,
) {
    // 1 warmup iteration (matches Rust & Erlang harnesses: warms JIT & caches)
    let warm = black_box(
        compiled
            .run_entry(entry, Options::default())
            .unwrap_or_else(|e| panic!("{name} warmup failed: {e:?}")),
    );
    assert_eq!(warm.outcome.error, None, "{name} warmup error: {:?}", warm.outcome.error);
    let expected = match warm.outcome.reply {
        Some(Value::U64(v)) => v,
        other => panic!("{name} expected U64 reply, got {other:?}"),
    };

    let mut samples_ms = Vec::with_capacity(reps);
    for _ in 0..reps {
        let t0 = Instant::now();
        let exec = black_box(
            compiled
                .run_entry(entry, Options::default())
                .unwrap_or_else(|e| panic!("{name} run failed: {e:?}")),
        );
        let ms = t0.elapsed().as_secs_f64() * 1e3;
        assert_eq!(exec.outcome.error, None, "{name} run error: {:?}", exec.outcome.error);
        let got = match exec.outcome.reply {
            Some(Value::U64(v)) => v,
            other => panic!("{name} expected U64 reply, got {other:?}"),
        };
        assert_eq!(got, expected, "{name} non-deterministic checksum");
        samples_ms.push(ms);
    }

    let med = median(samples_ms);
    println!(
        "{{\"lang\":\"cel\",\"kernel\":\"{name}\",\"n\":{n},\"median_ms\":{med:.4},\"checksum\":{expected}}}"
    );
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let quick = args.iter().any(|a| a == "--quick");
    let reps: usize = args
        .iter()
        .skip(1)
        .find(|a| !a.starts_with("--"))
        .and_then(|s| s.parse().ok())
        .unwrap_or(if quick { 3 } else { 5 });

    let kernels = [
        KernelSpec {
            name: "fp_matmul_hash",
            entry: "__bench_fp_matmul_hash",
            n: if quick { 24 } else { 48 },
            returns_result: false,
        },
        KernelSpec {
            name: "resp_parser",
            entry: "__bench_resp_parser",
            n: if quick { 2000 } else { 10000 },
            returns_result: false,
        },
        KernelSpec {
            name: "large_map_cow_iter",
            entry: "__bench_large_map_cow_iter",
            n: if quick { 2048 } else { 8192 },
            returns_result: false,
        },
        KernelSpec {
            name: "large_binary_chunk_concat",
            entry: "__bench_large_binary_chunk_concat",
            n: if quick { 4096 } else { 32768 },
            returns_result: false,
        },
        KernelSpec {
            name: "codecs_zlib_roundtrip",
            entry: "__bench_codecs_zlib_roundtrip",
            n: if quick { 50 } else { 200 },
            returns_result: true,
        },
        KernelSpec {
            name: "codecs_crypto_sha256",
            entry: "__bench_codecs_crypto_sha256",
            n: if quick { 500 } else { 2000 },
            returns_result: true,
        },
        KernelSpec {
            name: "codecs_re_match",
            entry: "__bench_codecs_re_match",
            n: if quick { 500 } else { 2000 },
            returns_result: true,
        },
        KernelSpec {
            name: "codecs_json_parse",
            entry: "__bench_codecs_json_parse",
            n: if quick { 500 } else { 2000 },
            returns_result: true,
        },
    ];

    let mut full_source = String::with_capacity(EXTENDED_SOURCE.len() + 1024);
    full_source.push_str(EXTENDED_SOURCE);
    full_source.push('\n');
    for k in &kernels {
        if k.returns_result {
            full_source.push_str(&format!(
                "fn {}() -> u64 {{ return case {}({}, 7) of Ok(v) -> v; _ -> 0 end; }}\n",
                k.entry, k.name, k.n
            ));
        } else {
            full_source.push_str(&format!(
                "fn {}() -> u64 {{ return {}({}, 7); }}\n",
                k.entry, k.name, k.n
            ));
        }
    }

    let t_compile = Instant::now();
    let compiled = PreparedSyncProgram::compile_standalone(&full_source, "extended_kernels.cer")
        .unwrap_or_else(|e| panic!("compile_standalone failed: {e:?}"))
        .expect("extended_kernels.cer did not produce a synchronous compiled program");
    let compile_ms = t_compile.elapsed().as_secs_f64() * 1e3;
    println!(
        "{{\"lang\":\"cel\",\"kernel\":\"cel_compile_all\",\"n\":{},\"median_ms\":{compile_ms:.4},\"checksum\":0}}",
        kernels.len()
    );

    for k in &kernels {
        run_kernel(&compiled, k.name, k.entry, k.n, reps);
    }
}
