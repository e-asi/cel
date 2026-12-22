//! Randomized differential fuzz tests comparing `scalar::Kernel` against the
//! generic resumable JIT across mixed MIR patterns, slice quanta, and limits.
use super::*;
use crate::resumable_jit::scalar_test_counters as hits;

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed ^ 0x9e37_79b9_7f4a_7c15)
    }
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn range(&mut self, bound: usize) -> usize {
        (self.next_u64() as usize) % bound
    }
    fn chance(&mut self, num: usize, den: usize) -> bool {
        self.range(den) < num
    }
}

fn generate_program(seed: u64, allow_faults: bool) -> String {
    let mut rng = Rng::new(seed);
    let mut out = String::from(
        "struct Row { a: u64, b: u64, flag: bool }\n\
         fn mix(x: u64, y: u64) -> u64 { return (x * 31 + y * 13 + 7) % 1000003; }\n\
         fn classify(r: Row) -> Result<u64, u64> {\n\
             if r.flag -> begin return Ok(r.a + r.b); end end\n\
             return Err(r.a + 1);\n\
         }\n\
         fn unwrap_res(r: Result<u64, u64>) -> u64 {\n\
             return case r of Ok(x) -> x; Err(e) -> e + 3 end;\n\
         }\n\
         fn opt_or(o: Option<u64>) -> u64 {\n\
             return case o of Some(x) -> x; None -> 5 end;\n\
         }\n\
         fn slow_bump(k: u64) -> u64 {\n\
             j: u64 = 0; t: u64 = 1;\n\
             while j < k { t += j + 1, j += 1 }\n\
             return t;\n\
         }\n\
         async fn entry(n: u64, seed: u64) -> u64 {\n",
    );

    let tight_cap = rng.chance(1, 3);
    let vec_cap = if tight_cap { "2" } else { "n + 8" };
    let row_cap = if tight_cap { "2" } else { "n + 8" };
    out.push_str(&format!(
        "  v: Vec<u64> = vec_with_capacity({vec_cap});\n\
           rows: Vec<Row> = vec_with_capacity({row_cap});\n\
           m: Map<u64, u64> = #{{}};\n\
           acc: u64 = seed + 1;\n\
           si: i64 = 3;\n\
           i: u64 = 0;\n"
    ));

    // Seed initial elements so reads/indexing/projections hit valid data early.
    let init_items = 2 + rng.range(4);
    out.push_str(&format!(
        "  while i < {init_items} {{\n\
             vec_push(v, i * 3 + 1),\n\
             vec_push(rows, Row {{ a: i + 1, b: i * 2 + 1, flag: i % 2 == 0 }}),\n\
             map_put(m, i, i * 5 + 2),\n\
             i += 1\n\
           }}\n\
           i = 0;\n\
           while i < n {{\n"
    ));

    let stmt_count = 3 + rng.range(6);
    let mut loop_stmts: Vec<String> = Vec::new();
    for _ in 0..stmt_count {
        let emit_stmt = |rng: &mut Rng, buf: &mut Vec<String>| {
            let key_mod = 3 + rng.range(13);
            match rng.range(13) {
                // 0: Scalar arithmetic + signed i64 + inline scalar leaf
                0 => {
                    buf.push("    si = si + 2 - (si % 3)".to_string());
                    buf.push("    acc = (acc + mix(acc, i)) % 1000000007".to_string());
                }
                // 1: Vec<u64> push + index on updated vec
                1 => {
                    buf.push("    vec_push(v, (i + acc) % 97)".to_string());
                    if rng.chance(1, 2) {
                        buf.push("    acc = (acc + v[len(v) - 1]) % 1000000007".to_string());
                    }
                }
                // 2: Vec<u64> insert (at front, middle, or end) + read back
                2 => {
                    let pos = match rng.range(3) {
                        0 => "0",
                        1 => "len(v)",
                        _ => "i % len(v)",
                    };
                    buf.push(format!("    vec_insert(v, {pos}, (i * 7 + 1) % 89)"));
                    if rng.chance(2, 3) {
                        buf.push("    acc = (acc + v[i % len(v)]) % 1000000007".to_string());
                    }
                }
                // 3: Vec<u64> WithIndex + capacity/len read
                3 => {
                    buf.push("    v[i % len(v)] = (acc + i) % 101".to_string());
                    buf.push("    acc = (acc + v[0] + len(v) + vec_capacity(v)) % 1000000007".to_string());
                }
                // 4: Flat Row construction + Vec<Row> push
                4 => {
                    buf.push("    built = Row { a: (i + 1) % 53, b: (acc % 41) + 1, flag: (i + acc) % 2 == 0 }".to_string());
                    buf.push("    vec_push(rows, built)".to_string());
                    if rng.chance(1, 2) {
                        buf.push("    acc = (acc + unwrap_res(classify(built))) % 1000000007".to_string());
                    }
                }
                // 5: Vec<Row> row projection + field reads + aggregate leaf
                5 => {
                    buf.push("    row = rows[i % len(rows)]".to_string());
                    if rng.chance(1, 2) {
                        buf.push("    acc = (acc + row.a + row.b + unwrap_res(classify(row))) % 1000000007".to_string());
                    } else {
                        buf.push("    acc = (acc + case classify(row) of Ok(x) -> x; Err(e) -> e + 2 end) % 1000000007".to_string());
                    }
                }
                // 6: MapPut + Len(m)
                6 => {
                    buf.push(format!("    map_put(m, (i + seed) % {key_mod}, (acc + i) % 251)"));
                    buf.push("    acc = (acc + len(m)) % 1000000007".to_string());
                }
                // 7: MapGet consumed by inline Option leaf
                7 => {
                    buf.push(format!("    acc = (acc + opt_or(map_get(m, (i + 1) % {key_mod}))) % 1000000007"));
                }
                // 8: MapGet consumed by direct case
                8 => {
                    buf.push(format!("    acc = (acc + case map_get(m, i % {key_mod}) of Some(x) -> x; None -> 11 end) % 1000000007"));
                }
                // 9: MapRemove consumed by direct case + Len(m)
                9 => {
                    buf.push(format!("    acc = (acc + case map_remove(m, (i + 2) % {key_mod}) of Some(x) -> x; None -> 13 end + len(m)) % 1000000007"));
                }
                // 10: Managed non-inline helper call (tests ViewCache preservation across calls)
                10 => {
                    buf.push("    acc = (acc + slow_bump(i % 4)) % 1000000007".to_string());
                }
                // 11: Row projection pushed into rows (tests RecordTarget managed push guard)
                11 => {
                    buf.push("    proj = rows[i % len(rows)]".to_string());
                    buf.push("    vec_push(rows, proj)".to_string());
                    buf.push("    acc = (acc + proj.a) % 1000000007".to_string());
                }
                // 12: Optional fault injection (division by zero or OOB)
                _ => {
                    if allow_faults && rng.chance(1, 2) {
                        if rng.chance(1, 2) {
                            let trigger = 4 + rng.range(12);
                            buf.push(format!("    acc = (acc + 100 / ({trigger} - i)) % 1000000007"));
                        } else {
                            buf.push("    if i == 7 -> acc += v[len(v) + 5] end".to_string());
                        }
                    } else {
                        buf.push("    acc = (acc + mix(len(v), len(m))) % 1000000007".to_string());
                    }
                }
            }
        };

        if rng.chance(1, 3) {
            let m = 2 + rng.range(4);
            let mut then_stmts = Vec::new();
            emit_stmt(&mut rng, &mut then_stmts);
            let then_body = then_stmts.join(",\n");
            if rng.chance(1, 2) {
                let mut else_stmts = Vec::new();
                emit_stmt(&mut rng, &mut else_stmts);
                let else_body = else_stmts.join(",\n");
                loop_stmts.push(format!("    if (i + acc) % {m} == 0 ->\n{then_body};\n    _ ->\n{else_body}\n    end"));
            } else {
                loop_stmts.push(format!("    if (i + acc) % {m} == 0 ->\n{then_body}\n    end"));
            }
        } else {
            emit_stmt(&mut rng, &mut loop_stmts);
        }
    }

    loop_stmts.push("    i += 1".to_string());
    out.push_str(&loop_stmts.join(",\n"));
    out.push_str("\n  }\n");

    // Optional post-loop read-only phase to exercise live_reads transition and cached views.
    if rng.chance(2, 3) {
        out.push_str(
            "  i = 0;\n\
             while i < n {\n\
               acc = (acc + v[i % len(v)] + rows[i % len(rows)].a + len(m)) % 1000000007,\n\
               i += 1\n\
             }\n",
        );
    }

    out.push_str("  return acc;\n}\n");
    out
}

#[test]
fn scalar_kernel_differential_fuzz_matches_generic_jit() {
    let cases: usize = std::env::var("CEL_FUZZ_CASES")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(32);
    let image = Arc::new(CodeImage::new(1, [0; 32], 1, ()));
    let deadline = Instant::now() + std::time::Duration::from_secs(300);

    let mut total_leaves = 0u64;
    let mut total_rows = 0u64;
    let mut total_records = 0u64;
    let mut total_lookups = 0u64;
    let mut total_map_writes = 0u64;
    let mut total_updates = 0u64;
    let mut fault_cases = 0usize;

    for idx in 0..cases {
        let seed = 0x5ca1_a400_u64 + idx as u64;
        let allow_faults = idx % 5 == 4;
        let source = generate_program(seed, allow_faults);
        let ast = celc_parser::parse(&source)
            .unwrap_or_else(|e| panic!("seed {seed} parse error: {e:?}\n{source}"));
        let program = celc_async_mir::owned::lower_program(&ast, "entry")
            .unwrap_or_else(|e| panic!("seed {seed} lower error: {e:?}\n{source}"));
        let exe = Executable::prepare(Arc::new(program))
            .unwrap_or_else(|e| panic!("seed {seed} prepare error: {e:?}\n{source}"));

        let n = 16 + (idx as u64 % 17);
        let args = [Value::U64(n), Value::U64(seed % 97)];
        let run_case = |memory: usize, with_deadline: bool, with_shared: bool, slice: u32| {
            let build = || {
                let options = Options {
                    max_memory_bytes: memory,
                    deadline: with_deadline.then_some(deadline),
                    shared: with_shared.then(|| Arc::new(SharedBudget::new(0))),
                    ..Options::default()
                };
                Frame::with_executable(image.clone(), exe.clone(), &args, options)
            };
            hits::reset();
            match (build(), build()) {
                (Ok(fast), Ok(reference)) => {
                    let (outcome, fuel) = compare_frames_metered(fast, reference, slice);
                    (outcome, fuel)
                }
                (Err(a), Err(b)) => {
                    assert_eq!(a, b, "seed {seed} admission error diverged\n{source}");
                    (Poll::Failed(a), 0)
                }
                (a, b) => panic!(
                    "seed {seed} admission ok/err diverged: {:?} vs {:?}\n{source}",
                    a.err(),
                    b.err()
                ),
            }
        };

        // 1. Differential check across fine-grained and full-slice quanta.
        let mut baseline_outcome = None;
        let mut baseline_fuel = 0;
        for slice in [1, 2, 7, 4096] {
            let (outcome, fuel) = run_case(64 << 20, false, false, slice);
            if let Some(prev) = &baseline_outcome {
                assert_eq!(
                    &outcome, prev,
                    "seed {seed} slice {slice} diverged from slice 1\n{source}"
                );
                assert_eq!(
                    fuel, baseline_fuel,
                    "seed {seed} slice {slice} fuel diverged\n{source}"
                );
            } else {
                baseline_outcome = Some(outcome);
                baseline_fuel = fuel;
            }
            if slice == 4096 {
                total_leaves += hits::LEAVES.get()
                    + hits::RESULT_PRODUCERS.get()
                    + hits::RESULT_CONSUMERS.get()
                    + hits::OPTION_LEAVES.get();
                total_rows += hits::ROWS.get();
                total_records += hits::RECORD_BUILDS.get();
                total_lookups += hits::LOOKUPS.get();
                total_map_writes += hits::MAP_INSERTS.get()
                    + hits::MAP_OVERWRITES.get()
                    + hits::MAP_REMOVES.get();
                total_updates += hits::UPDATES.get();
            }
        }
        if matches!(baseline_outcome, Some(Poll::Failed(_))) {
            fault_cases += 1;
        }

        // 2. Controlled path (SharedBudget + deadline).
        for use_shared in [false, true] {
            let _ = run_case(64 << 20, true, use_shared, 7);
        }

        // 3. Tight memory limit on every 4th seed to exercise memory-boundary side exits.
        if idx % 4 == 0 {
            let _ = run_case(16_384, false, false, 7);
        }
    }

    eprintln!(
        "scalar fuzz ok: cases={cases} leaves={total_leaves} rows={total_rows} records={total_records} lookups={total_lookups} map_writes={total_map_writes} updates={total_updates} faults={fault_cases}"
    );

    assert!(total_leaves > 0, "fuzz corpus never hit inline leaves");
    assert!(total_rows > 0, "fuzz corpus never hit row projections");
    assert!(total_records > 0, "fuzz corpus never hit flat record builds");
    assert!(total_lookups > 0, "fuzz corpus never hit native map lookups");
    assert!(total_map_writes > 0, "fuzz corpus never hit native map writes");
    assert!(total_updates > 0, "fuzz corpus never hit native vector updates");
    assert!(fault_cases > 0, "fuzz corpus never exercised fault replay");
}
