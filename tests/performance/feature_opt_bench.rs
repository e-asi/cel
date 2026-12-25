use std::{
    hint::black_box,
    sync::{Arc, Barrier},
    thread,
    time::{Duration, Instant},
};
use cel_code_lifetime::CodeImage;
use cel_eval::{Options, PreparedProgram, PreparedSyncProgram};
use cel_nested_vm::wait_registry::{WaitRegistry, WaitSource};
use cel_scheduler::{Runnable, Scheduler};
use celc_mir::sum_layout::Value;

#[global_allocator]
static ALLOCATOR: cel_allocator::RuntimeAllocator = cel_allocator::RuntimeAllocator;

struct NoopTask;
impl Runnable for NoopTask {
    fn run(&self, _budget: usize) -> bool {
        false
    }
}

fn bench_options() -> Options {
    Options::default()
}


fn is_jsonl_mode() -> bool {
    std::env::args().any(|a| a == "--jsonl")
}

fn slug_scenario(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut prev_us = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_us = false;
        } else if !prev_us && !out.is_empty() {
            out.push('_');
            prev_us = true;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    out
}

fn emit_feature_opt_jsonl(
    name: &str,
    ops: u64,
    med_us: f64,
    ns_per_op: f64,
    mops: f64,
    compile_ms: Option<f64>,
) {
    let scenario = slug_scenario(name);
    let compile_str = compile_ms
        .map(|v| format!("{v:.3}"))
        .unwrap_or_else(|| "null".to_string());
    println!(
        "{{\"suite\":\"feature-opt\",\"backend\":\"cel\",\"scenario\":\"{scenario}\",\"ops\":{ops},\"median_us\":{med_us:.3},\"p50_ns\":{ns_per_op:.3},\"mops\":{mops:.4},\"compile_ms\":{compile_str}}}"
    );
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

fn bench_compiled(name: &str, source: &str, ops_per_run: u64, expected: i64) -> f64 {
    const WARMUP: usize = 2;
    const SAMPLES: usize = 7;

    let t_compile = Instant::now();
    let compiled = PreparedSyncProgram::compile_standalone(source, "<bench>")
        .unwrap_or_else(|e| panic!("{name} compile failed: {e:?}"))
        .unwrap_or_else(|| panic!("{name} did not produce a compiled program"));
    let compile_ms = t_compile.elapsed().as_secs_f64() * 1e3;

    let mut samples_us = Vec::with_capacity(SAMPLES);
    for trial in 0..WARMUP + SAMPLES {
        let start = Instant::now();
        let exec = black_box(
            compiled
                .run_entry("main", bench_options())
                .unwrap_or_else(|e| panic!("{name} run failed: {e:?}")),
        );
        let us = start.elapsed().as_secs_f64() * 1e6;
        assert_eq!(exec.outcome.error, None, "{name}: {:?}", exec.outcome);
        assert_eq!(exec.outcome.reply, Some(Value::I64(expected)), "{name}");
        if trial >= WARMUP {
            samples_us.push(us);
        }
    }
    let med_us = median(samples_us);
    let ns_per_op = (med_us * 1e3) / (ops_per_run as f64);
    let mops = (ops_per_run as f64) / med_us;
    if is_jsonl_mode() {
        emit_feature_opt_jsonl(name, ops_per_run, med_us, ns_per_op, mops, Some(compile_ms));
    } else {
        println!(
            "{name:<40} | {med_us:>9.1} us | {ns_per_op:>8.2} ns/op | {mops:>7.2} Mops/s | compile {compile_ms:>5.1} ms"
        );
    }
    ns_per_op
}

fn bench_compiled_no_elision(name: &str, source: &str, ops_per_run: u64, expected: i64) -> f64 {
    let prev = std::env::var_os("CEL_CLONE_ELISION");
    std::env::set_var("CEL_CLONE_ELISION", "0");
    let t_compile = Instant::now();
    let compiled = PreparedSyncProgram::compile_standalone(source, "<bench>")
        .unwrap_or_else(|e| panic!("{name} compile failed: {e:?}"))
        .unwrap_or_else(|| panic!("{name} did not produce a compiled program"));
    let compile_ms = t_compile.elapsed().as_secs_f64() * 1e3;
    match prev {
        Some(v) => std::env::set_var("CEL_CLONE_ELISION", v),
        None => std::env::remove_var("CEL_CLONE_ELISION"),
    }

    const WARMUP: usize = 2;
    const SAMPLES: usize = 7;
    let mut samples_us = Vec::with_capacity(SAMPLES);
    for trial in 0..WARMUP + SAMPLES {
        let start = Instant::now();
        let exec = black_box(
            compiled
                .run_entry("main", bench_options())
                .unwrap_or_else(|e| panic!("{name} run failed: {e:?}")),
        );
        let us = start.elapsed().as_secs_f64() * 1e6;
        assert_eq!(exec.outcome.error, None, "{name}: {:?}", exec.outcome);
        assert_eq!(exec.outcome.reply, Some(Value::I64(expected)), "{name}");
        if trial >= WARMUP {
            samples_us.push(us);
        }
    }
    let med_us = median(samples_us);
    let ns_per_op = (med_us * 1e3) / (ops_per_run as f64);
    let mops = (ops_per_run as f64) / med_us;
    if is_jsonl_mode() {
        emit_feature_opt_jsonl(name, ops_per_run, med_us, ns_per_op, mops, Some(compile_ms));
    } else {
        println!(
            "{name:<40} | {med_us:>9.1} us | {ns_per_op:>8.2} ns/op | {mops:>7.2} Mops/s | compile {compile_ms:>5.1} ms"
        );
    }
    ns_per_op
}

fn bench_compiled_managed(name: &str, source: &str, ops_per_run: u64, expected: i64) -> f64 {
    const WARMUP: usize = 1;
    const SAMPLES: usize = 5;

    let t_compile = Instant::now();
    let compiled = PreparedProgram::compile_standalone(source, "<bench>")
        .unwrap_or_else(|e| panic!("{name} compile failed: {e:?}"));
    let compile_ms = t_compile.elapsed().as_secs_f64() * 1e3;

    let mut samples_us = Vec::with_capacity(SAMPLES);
    for trial in 0..WARMUP + SAMPLES {
        let start = Instant::now();
        let exec = black_box(
            compiled
                .run_main(bench_options())
                .unwrap_or_else(|e| panic!("{name} run failed: {e:?}")),
        );
        let us = start.elapsed().as_secs_f64() * 1e6;
        assert_eq!(exec.outcome.error, None, "{name}: {:?}", exec.outcome);
        assert_eq!(exec.outcome.reply, Some(Value::I64(expected)), "{name}");
        if trial >= WARMUP {
            samples_us.push(us);
        }
    }
    let med_us = median(samples_us);
    let ns_per_op = (med_us * 1e3) / (ops_per_run as f64);
    let mops = (ops_per_run as f64) / med_us;
    if is_jsonl_mode() {
        emit_feature_opt_jsonl(name, ops_per_run, med_us, ns_per_op, mops, Some(compile_ms));
    } else {
        println!(
            "{name:<40} | {med_us:>9.1} us | {ns_per_op:>8.2} ns/op | {mops:>7.2} Mops/s | compile {compile_ms:>5.1} ms"
        );
    }
    ns_per_op
}

fn bench_wait_registry(threads: usize, ops_per_thread: u64, sharded_timers: bool) {
    let mut scheduler = Scheduler::new(threads.max(1), 64);
    let registry = Arc::new(WaitRegistry::new(scheduler.handle(), 262_144).unwrap());
    if sharded_timers {
        registry.enable_sharded_timers(threads.max(2));
    }
    let barrier = Arc::new(Barrier::new(threads));

    let start = Instant::now();
    thread::scope(|s| {
        for tid in 0..threads {
            let registry = Arc::clone(&registry);
            let code = Arc::new(CodeImage::new(1, [0u8; 32], 1, ()));
            let task: Arc<dyn Runnable> = Arc::new(NoopTask);
            let barrier = Arc::clone(&barrier);
            s.spawn(move || {
                let base = (tid as u64) * 1_000_000 + 1;
                barrier.wait();
                let deadline = Instant::now() + Duration::from_secs(60);
                for i in 0..ops_per_thread {
                    let id = base + i;
                    let ticket = if sharded_timers {
                        registry
                            .register_timer(id, Arc::clone(&code), Arc::clone(&task), deadline, None)
                            .unwrap()
                    } else {
                        registry
                            .register(
                                WaitSource::Rpc(id as u128),
                                Arc::clone(&code),
                                Arc::clone(&task),
                                Some(deadline),
                            )
                            .unwrap()
                    };
                    let _ = registry.cancel(ticket).unwrap();
                    let _ = registry.take_ready(ticket);
                }
            });
        }
    });
    let elapsed_s = start.elapsed().as_secs_f64();
    let total_ops = (threads as u64) * ops_per_thread;
    let mops = (total_ops as f64) / (elapsed_s * 1e6);
    let ns_per_op = (elapsed_s * 1e9) / (total_ops as f64);
    let label = format!(
        "p1_wait_reg_{}t_{}",
        threads,
        if sharded_timers { "sharded_timer" } else { "rpc_shard" }
    );
    if is_jsonl_mode() {
        emit_feature_opt_jsonl(&label, total_ops, elapsed_s * 1e6, ns_per_op, mops, None);
    } else {
        println!(
            "{label:<40} | {:>9.1} us | {ns_per_op:>8.2} ns/op | {mops:>7.2} Mops/s | {total_ops} ops",
            elapsed_s * 1e6
        );
    }
    registry.close();
    scheduler.shutdown();
}

fn main() {
    let jsonl = is_jsonl_mode();
    if !jsonl {
        println!("=== Cel Feature & Optimization Microbenchmark Suite (Release) ===");
        println!(
            "{:<40} | {:>12} | {:>14} | {:>14} | Notes",
            "Benchmark", "Median Time", "Latency", "Throughput"
        );
        println!("{}", "-".repeat(108));
    }

    // 1. P0: MapString::Const vs dynamic string keys
    let map_const_ns = bench_compiled(
        "p0_map_const_key_lookup (100k)", include_str!("feature_opt/p0_map_const_key_lookup_100k.cer"),
        100_000,
        300_000,
    );
    let map_dyn_ns = bench_compiled(
        "p0_map_dynamic_key_lookup (100k)", include_str!("feature_opt/p0_map_dynamic_key_lookup_100k.cer"),
        100_000,
        300_000,
    );
    if !jsonl {
        println!(
        "  -> P0 MapString::Const speedup vs dynamic concat key: {:.2}x",
        map_dyn_ns / map_const_ns
            );
    }

    // 2. P1.1: 16-shard WaitRegistry + ShardedTimerService scaling
    bench_wait_registry(1, 50_000, false);
    bench_wait_registry(4, 50_000, false);
    bench_wait_registry(8, 50_000, false);
    bench_wait_registry(1, 50_000, true);
    bench_wait_registry(4, 50_000, true);
    bench_wait_registry(8, 50_000, true);

    // 3. P1.2: Flat scalar Vec<f64> hot loop
    bench_compiled(
        "p1_vec_f64_push_sum (100k)", include_str!("feature_opt/p1_vec_f64_push_sum_100k.cer"),
        200_000,
        150_000,
    );

    // 4. P2.1: Auto read-only borrows (no clone) vs explicit clone
    let ro_no_clone = bench_compiled(
        "p2_readonly_auto_borrow_no_clone (100k)", include_str!("feature_opt/p2_readonly_auto_borrow_no_clone_100k.cer"),
        100_000,
        7_200_000,
    );
    let ro_with_clone = bench_compiled_no_elision(
        "p2_readonly_explicit_clone (100k)", include_str!("feature_opt/p2_readonly_explicit_clone_100k.cer"),
        100_000,
        7_200_000,
    );
    if !jsonl {
        println!(
        "  -> P2.1 Auto read-only borrow speedup vs clone(): {:.2}x",
        ro_with_clone / ro_no_clone
            );
    }

    // 4b. P2.1: Auto read-only borrows on Vec<i64> (1000 elems) vs explicit clone(v)
    let vec_ro_no_clone = bench_compiled(
        "p2_vec_readonly_no_clone (10k x 1k)", include_str!("feature_opt/p2_vec_readonly_no_clone_10k_x_1k.cer"),
        10_000,
        10_000_000,
    );
    let vec_ro_with_clone = bench_compiled_no_elision(
        "p2_vec_readonly_explicit_clone (10k x 1k)", include_str!("feature_opt/p2_vec_readonly_explicit_clone_10k_x_1k.cer"),
        10_000,
        10_000_000,
    );
    if !jsonl {
        println!(
        "  -> P2.1 Vec<i64>(1k) Auto read-only borrow speedup vs clone(): {:.2}x",
        vec_ro_with_clone / vec_ro_no_clone
            );
    }

    // 5. Phase 4: Disjoint struct field partial move (no clone) vs clone
    let field_no_clone = bench_compiled(
        "p4_disjoint_field_move_no_clone (50k)", include_str!("feature_opt/p4_disjoint_field_move_no_clone_50k.cer"),
        50_000,
        2_450_000,
    );
    let field_with_clone = bench_compiled_no_elision(
        "p4_disjoint_field_move_with_clone (50k)", include_str!("feature_opt/p4_disjoint_field_move_with_clone_50k.cer"),
        50_000,
        2_450_000,
    );
    if !jsonl {
        println!(
        "  -> Phase 4 Field-level partial move speedup vs clone(): {:.2}x",
        field_with_clone / field_no_clone
            );
    }

    // 5b. Phase 4: Loop-carried in-place Vec & Map mutation across back-edges (no clone) vs clone
    let loop_vec_no_clone = bench_compiled(
        "p4_loop_carried_vec_no_clone (50k)", include_str!("feature_opt/p4_loop_carried_vec_mutation_no_clone_50k.cer"),
        50_000,
        50_000,
    );
    let loop_vec_with_clone = bench_compiled_no_elision(
        "p4_loop_carried_vec_with_clone (50k)", include_str!("feature_opt/p4_loop_carried_vec_mutation_with_clone_50k.cer"),
        50_000,
        50_000,
    );
    if !jsonl {
        println!(
            "  -> Phase 4 Loop-carried Vec in-place mutation speedup vs clone(): {:.2}x",
            loop_vec_with_clone / loop_vec_no_clone
        );
    }

    let loop_map_no_clone = bench_compiled(
        "p4_loop_carried_map_no_clone (20k)", include_str!("feature_opt/p4_loop_carried_map_mutation_no_clone_20k.cer"),
        20_000,
        200_490_000,
    );
    let loop_map_with_clone = bench_compiled_no_elision(
        "p4_loop_carried_map_with_clone (20k)", include_str!("feature_opt/p4_loop_carried_map_mutation_with_clone_20k.cer"),
        20_000,
        200_490_000,
    );
    if !jsonl {
        println!(
            "  -> Phase 4 Loop-carried Map in-place mutation speedup vs clone(): {:.2}x",
            loop_map_with_clone / loop_map_no_clone
        );
    }

    // 6. P2.4 + Phase 2: Auto-captured Fn vs Explicit-captured Fn in Vec dispatch
    let fn_auto_ns = bench_compiled(
        "p2_fn_auto_capture_vec_dispatch (200k)", include_str!("feature_opt/p2_fn_auto_capture_vec_dispatch_200k.cer"),
        200_000,
        1_200_000,
    );
    let fn_explicit_ns = bench_compiled(
        "p2_fn_explicit_capture_vec_disp (200k)", include_str!("feature_opt/p2_fn_explicit_capture_vec_disp_200k.cer"),
        200_000,
        1_200_000,
    );
    if !jsonl {
        println!(
        "  -> Phase 2 Auto-capture vs Explicit-capture ratio: {:.2}x (1.00x = zero overhead)",
        fn_auto_ns / fn_explicit_ns
            );
    }

    // 7. Phase 3: Turbofish generic call & fn_ref(id::<i64>) vs direct concrete fn
    let turbo_ns = bench_compiled(
        "p3_turbofish_call_and_fn_ref (200k)", include_str!("feature_opt/p3_turbofish_call_and_fn_ref_200k.cer"),
        200_000,
        300_000,
    );
    let direct_ns = bench_compiled(
        "p3_nongeneric_direct_and_fn_ref (200k)", include_str!("feature_opt/p3_nongeneric_direct_and_fn_ref_200k.cer"),
        200_000,
        300_000,
    );
    if !jsonl {
        println!(
        "  -> Phase 3 Turbofish vs Non-generic ratio: {:.2}x (1.00x = zero overhead)",
        turbo_ns / direct_ns
            );
    }

    // 8. Phase 1: const Range pattern vs literal Range pattern
    let const_range_ns = bench_compiled(
        "p1_const_range_pattern (200k)", include_str!("feature_opt/p1_const_range_pattern_200k.cer"),
        200_000,
        140_000,
    );
    let lit_range_ns = bench_compiled(
        "p1_literal_range_pattern (200k)", include_str!("feature_opt/p1_literal_range_pattern_200k.cer"),
        200_000,
        140_000,
    );
    if !jsonl {
        println!(
        "  -> Phase 1 const Range vs literal Range ratio: {:.2}x (1.00x = zero overhead)",
        const_range_ns / lit_range_ns
            );
    }

    // 9. P2 + Phase 3: Direct variable Map pattern #{k := v} (read-only in loop!), Zero-field struct, Trait generic method where
    bench_compiled(
        "p2_direct_var_map_pattern (100k)", include_str!("feature_opt/p2_direct_var_map_pattern_100k.cer"),
        100_000,
        2_000_000,
    );

    bench_compiled(
        "p3_zero_struct_and_trait_where (200k)", include_str!("feature_opt/p3_zero_struct_and_trait_where_200k.cer"),
        200_000,
        400_000,
    );

    // 10. P2.2: Actor constructor spawn(Counter(a, b)) + 5k calls
    bench_compiled_managed(
        "p2_actor_ctor_spawn_and_5k_calls", include_str!("feature_opt/p2_actor_ctor_spawn_and_5k_calls.cer"),
        5_000,
        5_010,
    );

    // 11. Phase 4: Large 70-slot (560-byte) Owned async frame across 1k awaits
    let mut lets = String::new();
    let mut adds = String::new();
    for i in 0..70 {
        lets.push_str(&format!("    v{i}: i64 = 1;\n"));
        adds.push_str(&format!("    sum = sum + v{i};\n"));
    }
    let large_async_src = format!(
        "async fn ping() -> i64 {{ return 1; }}\nasync fn main() -> i64 {{\n{lets}    total = 0;\n    k = 0;\n    while k < 1000 {{\n        total = total + await ping(),\n        k = k + 1\n    }}\n    sum = 0;\n{adds}    return total + sum;\n}}\n"
    );
    bench_compiled_managed("p4_large_async_frame_70_slots (1k await)", &large_async_src, 1_000, 1_070);

    // 12. Scheme A Binary Bitfields (1..=64 bit, signed 12/24/48-bit, UTF-16/UTF-32) vs Byte-Aligned Binary Matching
    let bin_aligned_tlv_ns = bench_compiled(
        "p5_binary_aligned_tlv (200k)",
        include_str!("feature_opt/p5_binary_aligned_tlv_200k.cer"),
        200_000,
        202_400_000,
    );
    let bin_bitfield_tlv_ns = bench_compiled(
        "p5_binary_bitfield_tlv (200k)",
        include_str!("feature_opt/p5_binary_bitfield_tlv_200k.cer"),
        200_000,
        202_400_000,
    );
    if !jsonl {
        println!(
            "  -> Scheme A sub-byte bitfield (1+3+12 bit) vs byte-aligned TLV ratio: {:.2}x",
            bin_bitfield_tlv_ns / bin_aligned_tlv_ns
        );
    }

    let bin_aligned_signed_ns = bench_compiled(
        "p5_binary_aligned_signed (200k)",
        include_str!("feature_opt/p5_binary_aligned_signed_200k.cer"),
        200_000,
        1_000_000,
    );
    let bin_bitfield_signed_ns = bench_compiled(
        "p5_binary_bitfield_signed_24_48 (200k)",
        include_str!("feature_opt/p5_binary_bitfield_signed_24_48_200k.cer"),
        200_000,
        1_000_000,
    );
    if !jsonl {
        println!(
            "  -> Scheme A signed 4+12+24+48-bit vs byte-aligned 16+32+64-bit ratio: {:.2}x",
            bin_bitfield_signed_ns / bin_aligned_signed_ns
        );
    }

    let bin_utf8_ns = bench_compiled(
        "p5_binary_utf8_decode (200k)",
        include_str!("feature_opt/p5_binary_utf8_decode_200k.cer"),
        200_000,
        (20013 + 128640) * 200_000,
    );
    let bin_utf16_u32_ns = bench_compiled(
        "p5_binary_utf16_utf32_decode (200k)",
        include_str!("feature_opt/p5_binary_utf16_utf32_decode_200k.cer"),
        200_000,
        (20013 + 128640) * 200_000,
    );
    if !jsonl {
        println!(
            "  -> Scheme A UTF-16LE + UTF-32BE vs UTF-8 decode ratio: {:.2}x",
            bin_utf16_u32_ns / bin_utf8_ns
        );
    }
}
