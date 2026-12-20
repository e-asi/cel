//! Cel-only frontend & compilation pipeline benchmark (`cel_frontend_bench`).
//!
//! Measures staged in-process latency (no CLI cold-start overhead):
//!   - `parse`   : `celc_parser::parse`
//!   - `prepare` : `celc_actor::local_actor::prepare` (HIR + typecheck + actor lowering)
//!   - `compile` : `Catalog::compile` (MIR + Cranelift JIT)
//!   - `total`   : end-to-end `parse + prepare + compile`
//!
//! across `small`, `medium`, and `large` `.cer` programs.
use std::{env, sync::Arc, time::Instant};

use cel_code_lifetime::CodeImage;
use cel_nested_vm::local_actor::Catalog;

#[global_allocator]
static ALLOCATOR: cel_allocator::RuntimeAllocator = cel_allocator::RuntimeAllocator;

fn make_small_source() -> String {
    r#"
actor Counter {
    state { value: u64 = 0; }
    on Inc(delta: u64) -> u64 {
        state.value += delta;
        return state.value;
    }
    on Get() -> u64 {
        return state.value;
    }
}
"#
    .to_string()
}

fn make_medium_source() -> String {
    let mut s = String::from("fn mix(a: u64, b: u64) -> u64 { return (a * 33 + b) % 1000000007; }\n");
    for idx in 0..8 {
        s.push_str(&format!(
            r#"
actor Worker{idx} {{
    state {{ acc: u64 = {idx}; count: u64 = 0; }}
    on Step(x: u64) -> u64 {{
        i: u64 = 0;
        total: u64 = state.acc;
        while i < 16 {{
            if (x + i) % 3 == 0 -> begin
                total = mix(total, x + i * 7);
            end; true -> begin
                total = mix(total, x + (i + 1) * 13);
            end end
            i += 1;
        }}
        state.acc = total;
        state.count += 1;
        return total;
    }}
    on Stats() -> u64 {{
        return state.acc + state.count;
    }}
}}
"#
        ));
    }
    s
}

fn make_large_source() -> String {
    let mut s = String::from(
        r#"
fn mix(a: u64, b: u64) -> u64 { return (a * 33 + b) % 1000000007; }
fn clamp(v: u64, lo: u64, hi: u64) -> u64 {
    if v < lo -> begin return lo; end end
    if v > hi -> begin return hi; end end
    return v;
}
"#,
    );
    for idx in 0..24 {
        s.push_str(&format!(
            r#"
actor Service{idx} {{
    state {{
        total: u64 = {idx};
        hits: u64 = 0;
        misses: u64 = 0;
    }}
    on Handle(key: u64, weight: u64) -> Result<u64, String> {{
        w = clamp(weight, 1, 1000);
        if key == 0 -> begin
            state.misses += 1;
            return Err("zero key");
        end end
        i: u64 = 0;
        acc: u64 = state.total;
        while i < 8 {{
            acc = mix(acc, key + w + i * {step});
            i += 1;
        }}
        state.total = acc;
        state.hits += 1;
        return Ok(acc);
    }}
    on Summary() -> u64 {{
        return state.total + state.hits + state.misses;
    }}
}}
"#,
            step = (idx % 7) + 1
        ));
    }
    s
}

fn percentile_us(sorted_ns: &[u64], num: usize, den: usize) -> f64 {
    if sorted_ns.is_empty() {
        return 0.0;
    }
    let idx = (sorted_ns.len().saturating_sub(1) * num) / den;
    sorted_ns[idx] as f64 / 1000.0
}

fn emit_stage(size: &str, lines: usize, stage: &str, samples_ns: &mut [u64], checksum: u64) {
    samples_ns.sort_unstable();
    let total_ns: u64 = samples_ns.iter().sum();
    let elapsed_ms = total_ns as f64 / 1e6;
    let ops = samples_ns.len() as u64;
    let qps = if elapsed_ms > 0.0 {
        (ops as f64) / (elapsed_ms / 1000.0)
    } else {
        0.0
    };
    let p50_us = percentile_us(samples_ns, 50, 100);
    let p99_us = percentile_us(samples_ns, 99, 100);
    println!(
        "{{\"suite\":\"cel-self\",\"bench\":\"cel_frontend_bench\",\"scenario\":\"{size}_{stage}\",\"lines\":{lines},\"ops\":{ops},\"elapsed_ms\":{elapsed_ms:.4},\"qps\":{qps:.2},\"p50_us\":{p50_us:.2},\"p99_us\":{p99_us:.2},\"checksum\":{checksum}}}"
    );
}

fn catalog_digest(catalog: &Catalog) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    let mut names: Vec<&String> = catalog.plans().keys().collect();
    names.sort();
    for name in names {
        for &b in name.as_bytes() {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        let plan = &catalog.plans()[name];
        for h in &plan.contract().handlers {
            for &b in h.name.as_bytes() {
                hash ^= u64::from(b);
                hash = hash.wrapping_mul(0x100000001b3);
            }
            hash ^= u64::from(h.id);
            hash = hash.wrapping_mul(0x100000001b3);
        }
    }
    hash
}

fn bench_program(name: &str, source: &str, expected_actors: usize, iters: usize) {
    let lines = source.lines().count();
    let image = Arc::new(CodeImage::new(1, [9; 32], 1, ()));

    // Warmup & capture reference structural digest
    let mut expected_digest = 0u64;
    for _ in 0..3 {
        let parsed = celc_parser::parse(source).expect("parse warmup");
        let prepared = celc_actor::local_actor::prepare(&parsed).expect("prepare warmup");
        let catalog = Catalog::compile(&prepared, Arc::clone(&image)).expect("compile warmup");
        assert_eq!(catalog.plans().len(), expected_actors, "actor count mismatch");
        expected_digest = catalog_digest(&catalog);
    }

    let mut parse_ns = Vec::with_capacity(iters);
    let mut prepare_ns = Vec::with_capacity(iters);
    let mut compile_ns = Vec::with_capacity(iters);
    let mut total_ns = Vec::with_capacity(iters);
    let mut checksum = 0u64;

    for _ in 0..iters {
        let t0 = Instant::now();
        let parsed = celc_parser::parse(source).expect("parse");
        let t1 = Instant::now();
        let prepared = celc_actor::local_actor::prepare(&parsed).expect("prepare");
        let t2 = Instant::now();
        let catalog = Catalog::compile(&prepared, Arc::clone(&image)).expect("compile");
        let t3 = Instant::now();

        let digest = catalog_digest(&catalog);
        assert_eq!(catalog.plans().len(), expected_actors, "actor count mismatch");
        assert_eq!(digest, expected_digest, "compiled catalog digest mismatch");

        parse_ns.push((t1 - t0).as_nanos() as u64);
        prepare_ns.push((t2 - t1).as_nanos() as u64);
        compile_ns.push((t3 - t2).as_nanos() as u64);
        total_ns.push((t3 - t0).as_nanos() as u64);
        checksum = checksum.wrapping_add(digest);
    }

    emit_stage(name, lines, "parse", &mut parse_ns, checksum);
    emit_stage(name, lines, "prepare", &mut prepare_ns, checksum);
    emit_stage(name, lines, "compile", &mut compile_ns, checksum);
    emit_stage(name, lines, "total", &mut total_ns, checksum);
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let quick = args.iter().any(|a| a == "--quick");
    let small_iters = if quick { 20 } else { 80 };
    let med_iters = if quick { 10 } else { 40 };
    let large_iters = if quick { 5 } else { 20 };

    bench_program("small", &make_small_source(), 1, small_iters);
    bench_program("medium", &make_medium_source(), 8, med_iters);
    bench_program("large", &make_large_source(), 24, large_iters);
}
