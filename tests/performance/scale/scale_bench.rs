//! Scalability regression benchmark suite (`--suite scale`).
//!
//! Covers key scale-degradation fixes from the 2026-12-16/17 audit:
//!   1. `actor_directory_cumulative_spawn` — cumulative spawns across waves past legacy cap
//!   2. `actor_mass_exit_reap`             — bulk actor stop + reap throughput
//!   3. `actor_idle_reclaim_rss`           — burst traffic + paged `reclaim_idle_caches`
//!   4. `container_ordered_map_cow_slope`  — shared `OrderedMap` new-key delta slope T(2N)/T(N)
//!   5. `table_cache_byte_eviction`        — `CacheTable` concurrent large-value byte eviction
//!   6. `table_ordered_set_4slot_walk`     — `OrderedSetTable` 4-table interleaved `WalkCacheSet`
//!   7. `table_duplicate_bag_hot_delete`   — `BagTable` (`DuplicateBag`) hot-key indexed `delete_object`
//!   8. `regex_sharded_lru_concurrency`    — 16-shard regex LRU with >512 concurrent patterns
//!   9. `timer_wheel_long_horizon_and_shrink` — 6-level `HierarchicalWheel` 24h/72h + burst drain
//!
//! Emits one JSONL record per scenario to stdout.
use std::{
    borrow::Cow,
    sync::Arc,
    time::{Duration, Instant},
};

use cel_code_lifetime::CodeImage;
use cel_nested_vm::{
    async_actor::Plan,
    scheduled_actor::{Config, Service},
};
use cel_runtime::Vm;
use cel_table::{
    bag::BagTable,
    cache::CacheTable,
    ordered_set::OrderedSetTable,
    snapshots::Condition,
};
use celc_mir::{
    codecs,
    ordered_map::OrderedMap,
    sum_layout::Value,
};
use celc_parser::value_builtins::ValueBuiltin;

fn read_rss_bytes() -> u64 {
    #[cfg(target_os = "linux")]
    {
        if let Ok(s) = std::fs::read_to_string("/proc/self/statm") {
            let mut it = s.split_whitespace();
            let _size = it.next();
            if let Some(res) = it.next() {
                if let Ok(pages) = res.parse::<u64>() {
                    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
                    if page_size > 0 {
                        return pages.saturating_mul(page_size as u64);
                    }
                }
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        #[repr(C)]
        struct ProcessMemoryCounters {
            cb: u32,
            page_fault_count: u32,
            peak_working_set_size: usize,
            working_set_size: usize,
            quota_peak_paged_pool_usage: usize,
            quota_paged_pool_usage: usize,
            quota_peak_non_paged_pool_usage: usize,
            quota_non_paged_pool_usage: usize,
            pagefile_usage: usize,
            peak_pagefile_usage: usize,
        }
        extern "system" {
            fn GetCurrentProcess() -> *mut std::ffi::c_void;
            fn K32GetProcessMemoryInfo(
                process: *mut std::ffi::c_void,
                ppsmem_counters: *mut ProcessMemoryCounters,
                cb: u32,
            ) -> i32;
        }
        let mut counters = ProcessMemoryCounters {
            cb: std::mem::size_of::<ProcessMemoryCounters>() as u32,
            page_fault_count: 0,
            peak_working_set_size: 0,
            working_set_size: 0,
            quota_peak_paged_pool_usage: 0,
            quota_paged_pool_usage: 0,
            quota_peak_non_paged_pool_usage: 0,
            quota_non_paged_pool_usage: 0,
            pagefile_usage: 0,
            peak_pagefile_usage: 0,
        };
        let ok = unsafe {
            K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb)
        };
        if ok != 0 {
            return counters.working_set_size as u64;
        }
    }
    0
}

fn percentile_ns(sorted: &[u64], num: usize, den: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = (sorted.len().saturating_sub(1) * num) / den;
    sorted[idx]
}

#[allow(clippy::too_many_arguments)]
fn emit_jsonl(
    scenario: &str,
    workers: usize,
    ops: u64,
    elapsed_ms: f64,
    p50_ns: u64,
    p99_ns: u64,
    rss_bytes: u64,
    slope_ratio: Option<f64>,
    rss_reclaim_ratio: Option<f64>,
    note: Option<&str>,
) {
    let mops = if elapsed_ms > 0.0 {
        (ops as f64) / (elapsed_ms * 1_000.0)
    } else {
        0.0
    };
    let slope_str = slope_ratio
        .map(|v| format!("{v:.4}"))
        .unwrap_or_else(|| "null".to_string());
    let reclaim_str = rss_reclaim_ratio
        .map(|v| format!("{v:.4}"))
        .unwrap_or_else(|| "null".to_string());
    let note_str = match note {
        Some(n) => format!("\"{}\"", n.replace('\\', "\\\\").replace('"', "\\\"")),
        None => "null".to_string(),
    };
    println!(
        "{{\"scenario\":\"{scenario}\",\"backend\":\"cel\",\"workers\":{workers},\"ops\":{ops},\"elapsed_ms\":{elapsed_ms:.3},\"p50_ns\":{p50_ns},\"p99_ns\":{p99_ns},\"mops\":{mops:.4},\"rss_bytes\":{rss_bytes},\"slope_ratio\":{slope_str},\"rss_reclaim_ratio\":{reclaim_str},\"note\":{note_str}}}"
    );
}

fn bench_actor_directory_cumulative_spawn(quick: bool, workers: usize) {
    let waves: usize = if quick { 27 } else { 35 };
    let per_wave: usize = 10_000;
    let parsed = celc_parser::parse("actor Leaf{state{v:u64=0;}on Ping(x:u64)->u64{state.v=x;return state.v;}}").unwrap();
    let plan = Arc::new(Plan::compile(&parsed, "Leaf", 1).unwrap());
    let image = Arc::new(CodeImage::new(1, [1; 32], 1, ()));

    let vm = Vm::new(workers, 4096).unwrap();
    let service = Service::attach(
        &vm,
        Config {
            max_actors: per_wave * 2,
            ..Default::default()
        },
    )
    .unwrap();

    let mut wave_ns = Vec::with_capacity(waves);
    let total_start = Instant::now();
    for _ in 0..waves {
        let w_start = Instant::now();
        let mut ids = Vec::with_capacity(per_wave);
        for _ in 0..per_wave {
            let a = service.spawn(plan.clone(), image.clone(), 0).unwrap();
            ids.push(a.id());
        }
        for id in ids {
            service.stop(id);
        }
        service.maintain();
        wave_ns.push(w_start.elapsed().as_nanos() as u64);
    }
    let elapsed_ms = total_start.elapsed().as_secs_f64() * 1e3;
    let first = *wave_ns.first().unwrap_or(&1) as f64;
    let last = *wave_ns.last().unwrap_or(&1) as f64;
    let slope = last / first.max(1.0);
    let mut per_op_ns: Vec<u64> = wave_ns.iter().map(|&ns| ns / per_wave as u64).collect();
    per_op_ns.sort_unstable();
    let rss = read_rss_bytes();
    service.shutdown();
    drop(vm);

    emit_jsonl(
        "actor_directory_cumulative_spawn",
        workers,
        (waves * per_wave) as u64,
        elapsed_ms,
        percentile_ns(&per_op_ns, 50, 100),
        percentile_ns(&per_op_ns, 99, 100),
        rss,
        Some(slope),
        None,
        Some("cel-only cumulative spawn/stop/maintain directory wave probe"),
    );
}

fn run_mass_exit_case(label: &str, count: usize, workers: usize, with_pg: bool) {
    // Both with_pg and no_pg use identical Service::attach_local + compile_managed construction (P-11);
    // only whether actors[0] invokes std::pg::join differs.
    let src = "actor Leaf{state{v:u64=0;}on Join(id:u64)->Result<bool,String>{pids:Vec<u64>=vec_new();vec_push(pids,id);_ = std::pg::start('bench')?;return std::pg::join('bench',\"grp\",pids);}}";
    let mut parsed = celc_parser::parse(src).unwrap();
    let image = Arc::new(CodeImage::new(1, [2; 32], 1, ()));
    let vm = Vm::new(workers, 4096).unwrap();
    celc_actor::local_actor::infer_suspension(&mut parsed).unwrap();
    let prepared = celc_actor::local_actor::prepare(&parsed).unwrap();
    let catalog = Arc::new(
        cel_nested_vm::local_actor::Catalog::compile_managed(&prepared, image.clone()).unwrap(),
    );
    let plan = catalog.plans().get("Leaf").unwrap().clone();
    let service = Service::attach_local(
        &vm,
        Config {
            max_actors: count + 64,
            ..Default::default()
        },
        catalog,
        64,
        None,
    )
    .unwrap();
    let mut actors = Vec::with_capacity(count);
    for _ in 0..count {
        actors.push(service.spawn(plan.clone(), image.clone(), 0).unwrap());
    }
    if with_pg {
        // Have 1 actor join a pg group so owner.pg is active (A/B vs 0 pg users).
        let call = actors[0].try_call(1, vec![Value::U64(actors[0].id())]).unwrap();
        let reply = call.receiver().recv().unwrap().unwrap();
        assert!(!format!("{reply:?}").contains("Err"), "pg::join failed: {reply:?}");
    }
    let ids: Vec<u64> = actors.iter().map(|a| a.id()).collect();
    drop(actors);

    let mut samples = Vec::with_capacity(count / 64 + 1);
    let start = Instant::now();
    for chunk in ids.chunks(64) {
        let c_start = Instant::now();
        for &id in chunk {
            service.stop(id);
        }
        service.maintain();
        samples.push(c_start.elapsed().as_nanos() as u64 / chunk.len() as u64);
    }
    service.maintain();
    let elapsed_ms = start.elapsed().as_secs_f64() * 1e3;
    samples.sort_unstable();
    let rss = read_rss_bytes();
    service.shutdown();
    drop(vm);

    emit_jsonl(
        label,
        workers,
        count as u64,
        elapsed_ms,
        percentile_ns(&samples, 50, 100),
        percentile_ns(&samples, 99, 100),
        rss,
        None,
        None,
        Some("per-chunk stop + maintain() included in p50/p99; identical attach_local path for A/B"),
    );
}

fn bench_actor_mass_exit_reap(quick: bool, workers: usize) {
    let count: usize = if quick { 4_000 } else { 20_000 };
    run_mass_exit_case("actor_mass_exit_reap_no_pg", count, workers, false);
    run_mass_exit_case("actor_mass_exit_reap_with_pg", count, workers, true);
}

fn bench_actor_idle_reclaim_rss(quick: bool, workers: usize) {
    let count: usize = if quick { 512 } else { 4_000 };
    let msgs_per_actor: usize = 64;
    let parsed = celc_parser::parse("actor Leaf{state{v:u64=0;}on Ping(x:u64,s:String)->u64{state.v=x;return state.v;}}").unwrap();
    let plan = Arc::new(Plan::compile(&parsed, "Leaf", 1).unwrap());
    let image = Arc::new(CodeImage::new(1, [3; 32], 1, ()));

    let vm = Vm::new(workers, 4096).unwrap();
    let service = Service::attach(
        &vm,
        Config {
            max_actors: count + 64,
            ..Default::default()
        },
    )
    .unwrap();

    let mut actors = Vec::with_capacity(count);
    for _ in 0..count {
        actors.push(service.spawn(plan.clone(), image.clone(), 256).unwrap());
    }
    // Pump >=64 cross-thread burst messages with payloads into each actor so inbox/flat caches warm up.
    let payload_text = "x".repeat(512);
    for actor in &actors {
        let mut pending = Vec::with_capacity(msgs_per_actor);
        for m in 0..msgs_per_actor {
            pending.push(
                actor
                    .try_call(1, vec![Value::U64(m as u64), Value::Text(payload_text.clone())])
                    .unwrap(),
            );
        }
        for call in pending {
            let _ = call.receiver().recv().unwrap();
        }
    }
    let rss_before = read_rss_bytes();
    let start = Instant::now();
    let mut cursor = None;
    let mut page_ns = Vec::new();
    let mut sweeps = 0u64;
    loop {
        let p_start = Instant::now();
        let next = service.reclaim_idle_caches(cursor, 64);
        page_ns.push(p_start.elapsed().as_nanos() as u64);
        sweeps += 1;
        match next {
            Some(id) => cursor = Some(id),
            None => break,
        }
        if sweeps as usize > count / 32 + 4 {
            break;
        }
    }
    let elapsed_ms = start.elapsed().as_secs_f64() * 1e3;
    let rss_after = read_rss_bytes();
    let reclaim_ratio = if rss_before > 0 {
        Some((rss_before as f64 - rss_after as f64) / rss_before as f64)
    } else {
        None
    };
    page_ns.sort_unstable();
    drop(actors);
    service.shutdown();
    drop(vm);

    emit_jsonl(
        "actor_idle_reclaim_rss",
        workers,
        count as u64,
        elapsed_ms,
        percentile_ns(&page_ns, 50, 100),
        percentile_ns(&page_ns, 99, 100),
        rss_after,
        None,
        reclaim_ratio,
        Some("signed RSS delta (rss_before - rss_after) / rss_before; no GC"),
    );
}

fn bench_container_ordered_map_cow_slope(quick: bool) {
    let sizes: &[usize] = if quick {
        &[2_048, 4_096, 8_192]
    } else {
        &[2_048, 4_096, 8_192, 16_384]
    };
    let inserts_per_size: usize = 40; // crosses DELTA_CAP=32 to capture materialize inflection in p99
    let mut per_size_ns = Vec::with_capacity(sizes.len());
    let mut all_samples = Vec::new();
    let total_start = Instant::now();

    for &n in sizes {
        let mut base = OrderedMap::default();
        for i in 0..n {
            base.put(Value::U64(i as u64), Value::U64((i * 3) as u64));
        }
        // Keep `base` alive so `cloned` is shared (refcount == 2) and must use O(1) delta COW.
        let mut cloned = base.clone();
        let mut size_samples = Vec::with_capacity(inserts_per_size);
        for j in 0..inserts_per_size {
            let op_start = Instant::now();
            cloned.put(Value::U64((n + j) as u64), Value::U64(j as u64));
            let dt = op_start.elapsed().as_nanos() as u64;
            size_samples.push(dt);
            all_samples.push(dt);
        }
        size_samples.sort_unstable();
        per_size_ns.push(percentile_ns(&size_samples, 50, 100));
        assert_eq!(base.len(), n);
        assert_eq!(cloned.len(), n + inserts_per_size);
    }

    let elapsed_ms = total_start.elapsed().as_secs_f64() * 1e3;
    let first = *per_size_ns.first().unwrap_or(&1) as f64;
    let last = *per_size_ns.last().unwrap_or(&1) as f64;
    let slope = last / first.max(1.0);
    all_samples.sort_unstable();

    emit_jsonl(
        "container_ordered_map_cow_slope",
        1,
        (sizes.len() * inserts_per_size) as u64,
        elapsed_ms,
        percentile_ns(&all_samples, 50, 100),
        percentile_ns(&all_samples, 99, 100),
        read_rss_bytes(),
        Some(slope),
        None,
        Some("persistent OrderedMap O(1) delta COW while base snapshot remains live"),
    );
}

fn bench_table_scale_ext(quick: bool, workers: usize) {
    // 1) CacheTable concurrent byte-scaled eviction with large values
    {
        let ops_per_thread: usize = if quick { 2_000 } else { 10_000 };
        let cache = Arc::new(CacheTable::new(16, 4096, 256 * 1024));
        let start = Instant::now();
        let mut latencies: Vec<u64> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..workers)
                .map(|t| {
                    let cache = Arc::clone(&cache);
                    scope.spawn(move || {
                        let mut local = Vec::with_capacity(ops_per_thread / 16);
                        let small = [0x11u8; 64];
                        let large = [0x22u8; 4096];
                        for i in 0..ops_per_thread {
                            let k = ((t as u64) << 32) | (i as u64);
                            let val: &[u8] = if i % 16 == 0 { &large } else { &small };
                            let t0 = Instant::now();
                            let _ = cache.put(&k.to_be_bytes(), val);
                            if i % 16 == 0 {
                                local.push(t0.elapsed().as_nanos() as u64);
                            }
                        }
                        local
                    })
                })
                .collect();
            handles.into_iter().flat_map(|h| h.join().unwrap()).collect()
        });
        let elapsed_ms = start.elapsed().as_secs_f64() * 1e3;
        latencies.sort_unstable();
        emit_jsonl(
            "table_cache_byte_eviction",
            workers,
            (workers * ops_per_thread) as u64,
            elapsed_ms,
            percentile_ns(&latencies, 50, 100),
            percentile_ns(&latencies, 99, 100),
            read_rss_bytes(),
            None,
            None,
            None,
        );
    }

    // 2) OrderedSetTable 4-table interleaved walks (4-slot WalkCacheSet)
    {
        let rows_per_table: u64 = if quick { 1_000 } else { 4_000 };
        let tables: Arc<Vec<OrderedSetTable>> = Arc::new(
            (0..4)
                .map(|ti| {
                    let tbl = OrderedSetTable::new(rows_per_table as usize * 2, 16 * 1024 * 1024);
                    for i in 0..rows_per_table {
                        let k = (ti as u64 * 100_000 + i).to_be_bytes();
                        tbl.put_bytes(Cow::Borrowed(&k), &k, Condition::Absent).unwrap();
                    }
                    tbl
                })
                .collect(),
        );
        let start = Instant::now();
        let mut latencies: Vec<u64> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..workers)
                .map(|_| {
                    let tables = Arc::clone(&tables);
                    scope.spawn(move || {
                        let mut cursors: [Option<[u8; 8]>; 4] = [None; 4];
                        let mut local = Vec::with_capacity(rows_per_table as usize / 8 + 1);
                        for step in 0..rows_per_table {
                            let t0 = Instant::now();
                            for ti in 0..4 {
                                let next_k = match &cursors[ti] {
                                    None => tables[ti].first().and_then(|(k, _)| k.as_ref().try_into().ok()),
                                    Some(cur) => tables[ti].next(cur).and_then(|(k, _)| k.as_ref().try_into().ok()),
                                };
                                cursors[ti] = next_k;
                            }
                            if step % 8 == 0 {
                                local.push(t0.elapsed().as_nanos() as u64 / 4);
                            }
                        }
                        local
                    })
                })
                .collect();
            handles.into_iter().flat_map(|h| h.join().unwrap()).collect()
        });
        let elapsed_ms = start.elapsed().as_secs_f64() * 1e3;
        latencies.sort_unstable();
        emit_jsonl(
            "table_ordered_set_4slot_walk",
            workers,
            (workers as u64) * rows_per_table * 4,
            elapsed_ms,
            percentile_ns(&latencies, 50, 100),
            percentile_ns(&latencies, 99, 100),
            read_rss_bytes(),
            None,
            None,
            Some("stack [u8; 8] cursor avoids per-step key heap allocation"),
        );
    }

    // 3) DuplicateBag hot-key indexed delete_object
    {
        let n_items: u32 = if quick { 4_000 } else { 20_000 };
        let bag = BagTable::new_duplicate_bag(8, (n_items as usize) + 64, 32 * 1024 * 1024);
        for i in 0..n_items {
            let v = format!("obj-{:05}", i % (n_items / 4));
            bag.insert_bytes(Cow::Borrowed(b"hot_key"), v.as_bytes()).unwrap();
        }
        let distinct = n_items / 4;
        let mut samples = Vec::with_capacity(distinct as usize);
        let start = Instant::now();
        for i in 0..distinct {
            let v = format!("obj-{i:05}");
            let t0 = Instant::now();
            let removed = bag.delete_object(b"hot_key", v.as_bytes());
            assert_eq!(removed, 4);
            samples.push(t0.elapsed().as_nanos() as u64);
        }
        let elapsed_ms = start.elapsed().as_secs_f64() * 1e3;
        samples.sort_unstable();
        emit_jsonl(
            "table_duplicate_bag_hot_delete",
            1,
            distinct as u64,
            elapsed_ms,
            percentile_ns(&samples, 50, 100),
            percentile_ns(&samples, 99, 100),
            read_rss_bytes(),
            None,
            None,
            None,
        );
    }
}

fn bench_regex_sharded_lru_concurrency(quick: bool, workers: usize) {
    let distinct_patterns: usize = if quick { 640 } else { 1_024 };
    let rounds: usize = if quick { 2 } else { 8 };
    let patterns: Arc<Vec<(Value, Value)>> = Arc::new(
        (0..distinct_patterns)
            .map(|i| (
                Value::Text(format!(r"^req_{i}_([0-9]+)$")),
                Value::Text(format!("req_{i}_12345")),
            ))
            .collect(),
    );

    let start = Instant::now();
    let mut latencies: Vec<u64> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|t| {
                let patterns = Arc::clone(&patterns);
                scope.spawn(move || {
                    let mut local = Vec::with_capacity(distinct_patterns * rounds / 8);
                    for r in 0..rounds {
                        for i in 0..distinct_patterns {
                            let idx = (i + t * 97 + r * 13) % distinct_patterns;
                            let (pat, subj) = &patterns[idx];
                            let t0 = Instant::now();
                            let res = codecs::execute_builtin(ValueBuiltin::ReRun, &[subj, pat]).unwrap();
                            assert!(matches!(res, Value::Ok(_)));
                            if i % 8 == 0 {
                                local.push(t0.elapsed().as_nanos() as u64);
                            }
                        }
                    }
                    local
                })
            })
            .collect();
        handles.into_iter().flat_map(|h| h.join().unwrap()).collect()
    });
    let elapsed_ms = start.elapsed().as_secs_f64() * 1e3;
    latencies.sort_unstable();

    emit_jsonl(
        "regex_sharded_lru_concurrency",
        workers,
        (workers * distinct_patterns * rounds) as u64,
        elapsed_ms,
        percentile_ns(&latencies, 50, 100),
        percentile_ns(&latencies, 99, 100),
        read_rss_bytes(),
        None,
        None,
        Some("Cel execute_builtin(ReRun) includes sharded LRU lookup + regex match + Value::Ok(Record) allocation"),
    );
}


fn bench_timer_wheel_long_horizon_and_shrink(quick: bool) {
    let burst = if quick { 20_000usize } else { 100_000usize };
    let mut wheel = cel_timer::wheel::HierarchicalWheel::new();
    let origin = Instant::now();

    let start = Instant::now();
    let mut latencies = Vec::with_capacity(burst / 8 + 16);
    let mut inserted = 0usize;
    for i in 0..burst {
        let delay = match i % 100 {
            0 => Duration::from_secs(72 * 3600),
            1 => Duration::from_secs(24 * 3600),
            2 => Duration::from_secs(6 * 3600),
            _ => Duration::from_millis(10 + (i as u64 % 2_000)),
        };
        let t0 = Instant::now();
        let _ = wheel.insert(origin + delay, i as u64);
        inserted += 1;
        if i % 8 == 0 {
            latencies.push(t0.elapsed().as_nanos() as u64);
        }
    }
    let rss_peak = read_rss_bytes();
    let mut out = Vec::with_capacity(1024);
    let mut fired = 0usize;
    // Phase 1: drain all short timers while 6h/24h/72h timers remain resident (exercises O(reclaimed) sparse shrink).
    let short_horizon = origin + Duration::from_secs(5);
    while let Some(due) = wheel.next_due() {
        if due > short_horizon {
            break;
        }
        out.clear();
        fired += wheel.expire_due(short_horizon, 1024, &mut out);
    }
    // Phase 2: drain remaining long-horizon timers.
    let horizon = origin + Duration::from_secs(73 * 3600);
    while !wheel.is_empty() {
        out.clear();
        fired += wheel.expire_due(horizon, 1024, &mut out);
    }
    assert_eq!(fired, inserted);
    let elapsed_ms = start.elapsed().as_secs_f64() * 1e3;
    let rss_after = read_rss_bytes();
    let reclaim_ratio = if rss_peak > 0 {
        Some((rss_peak as f64 - rss_after as f64) / rss_peak as f64)
    } else {
        None
    };
    latencies.sort_unstable();

    emit_jsonl(
        "timer_wheel_long_horizon_and_shrink",
        1,
        (inserted + fired) as u64,
        elapsed_ms,
        percentile_ns(&latencies, 50, 100),
        percentile_ns(&latencies, 99, 100),
        rss_after,
        None,
        reclaim_ratio,
        Some("ops = actual inserted + fired; signed RSS reclaim ratio"),
    );
}

fn main() {
    let mut quick = false;
    let mut workers = 4usize;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--quick" => quick = true,
            "--workers" => {
                if let Some(v) = args.next() {
                    workers = v.parse().unwrap_or(4).max(1);
                }
            }
            _ => {}
        }
    }

    bench_actor_directory_cumulative_spawn(quick, workers);
    bench_actor_mass_exit_reap(quick, workers);
    bench_actor_idle_reclaim_rss(quick, workers);
    bench_container_ordered_map_cow_slope(quick);
    bench_table_scale_ext(quick, workers);
    bench_regex_sharded_lru_concurrency(quick, workers);
    bench_timer_wheel_long_horizon_and_shrink(quick);
}
