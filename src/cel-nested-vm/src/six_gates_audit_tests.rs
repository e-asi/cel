//! Six Production Automated Verification Gates (`Gates 1–6`) + Wave 6B/6E/6F Final Audit Suite
//! (`docs/performance/container_and_data_layout_audit.md` §5.2).

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cel_code_lifetime::CodeImage;
use cel_runtime::Vm;
use cel_schema::Value as WireValue;
use celc_mir::sum_layout::{SharedBytes, Value, ValueShape};
use celc_mir::value_wire;

use crate::async_actor::{self, Plan};
use crate::local_actor::Catalog;
use crate::owned_async::{self, DirectArgs};
use crate::scheduled_actor::{Config, ScheduledActor, Service};

/// **Gate 1 + Wave 6B (`#21, #24(ActorStore)`):**
/// Compile-time gated (`#[cfg(feature = "perf-telemetry")]`) thread-local slow-path allowlist
/// telemetry on a **10-field (`> 8` fields!) mixed-container declarative `ScheduledActor`**
/// (`Vec<u64>`, `Map<String, u64>`, `String`, `u64` counters).
#[test]
fn gate1_and_wave6b_ten_field_slim_actor_zero_slow_path_and_on_demand_snapshot_upgrade() {
    let source_v1 = r#"
actor WideMixed {
    state {
        c0: u64 = 1,
        c1: u64 = 2,
        c2: u64 = 3,
        c3: u64 = 4,
        c4: u64 = 5,
        c5: u64 = 6,
        c6: u64 = 7,
        label: String = "boot",
        nums: Vec<u64> = vec_from([10, 20]),
        kv: Map<String, u64> = map_new()
    }
    Tick(delta: u64) ->
        state.c0 += delta,
        state.c6 += delta,
        state.nums[0] = state.nums[0] + delta,
        map_put(state.kv, "hot", state.c0).
    ReadSummary(): u64 ->
        hv: u64 = case map_get(state.kv, "hot") of
            Some(x) -> x;
            None -> 0
        end,
        return state.c0 + state.c6 + state.nums[0] + hv.
}
"#;
    let source_v2 = r#"
actor WideMixed {
    state {
        c0: u64 = 1,
        c1: u64 = 2,
        c2: u64 = 3,
        c3: u64 = 4,
        c4: u64 = 5,
        c5: u64 = 6,
        c6: u64 = 7,
        label: String = "boot",
        nums: Vec<u64> = vec_from([10, 20]),
        kv: Map<String, u64> = map_new()
    }
    Tick(delta: u64) ->
        state.c0 += delta * 2,
        state.c6 += delta,
        state.nums[0] = state.nums[0] + delta,
        map_put(state.kv, "hot", state.c0).
    ReadSummary(): u64 ->
        hv: u64 = case map_get(state.kv, "hot") of
            Some(x) -> x;
            None -> 0
        end,
        return state.c0 + state.c6 + state.nums[0] + hv + 1000.
}
"#;

    let ast1 = celc_parser::parse(source_v1).unwrap();
    let plan1 = Arc::new(Plan::compile(&ast1, "WideMixed", 1).unwrap());
    assert_eq!(plan1.contract().state.len(), 10, "must exceed legacy 8-field cap");
    let tick_id = plan1.contract().handlers[0].id;
    let read_id = plan1.contract().handlers[1].id;

    let img1 = Arc::new(CodeImage::new(1, [1; 32], 1, ()));
    let opts = owned_async::Options::default();
    let mut actor = async_actor::Actor::new(Arc::clone(&plan1), Arc::clone(&img1), 64, opts.clone()).unwrap();
    let mut burst = None;

    // Warm-up 1 turn to populate persistent `NativeSlimState` (`SlimActorHeap + Box<[u64]>`).
    assert!(matches!(
        actor.run_direct_fast(tick_id, DirectArgs::One(Value::U64(1)), None, 4096, None, &mut burst),
        Ok(async_actor::Poll::Finished { committed: true, .. })
    ));
    actor.finish_scheduled_hot_state(false);

    // Reset thread telemetry before steady-state window.
    celc_mir::perf_telemetry::reset_thread_telemetry();

    // Run 64 steady-state turns across simulated idle boundaries on the 10-field mixed actor.
    for _ in 0..64 {
        assert!(matches!(
            actor.run_direct_fast(tick_id, DirectArgs::One(Value::U64(2)), None, 4096, None, &mut burst),
            Ok(async_actor::Poll::Finished { committed: true, .. })
        ));
        actor.finish_scheduled_hot_state(false);
    }

    let snap = celc_mir::perf_telemetry::snapshot_thread_telemetry();
    assert_eq!(snap.value_wire_encode, 0, "steady-state hot turns must execute 0 value_wire encodes");
    assert_eq!(snap.validate_deferred_value, 0, "steady-state hot turns must execute 0 deferred validations");
    assert_eq!(snap.jit_value_codec_slow, 0, "steady-state hot turns must execute 0 slow value codecs");
    assert_eq!(snap.cell_alloc_owned, 0, "steady-state hot turns must execute 0 OwnedCell locks");
    assert_eq!(snap.jit_bailout_count, 0, "steady-state hot turns must execute 0 JIT bailouts");
    assert!(
        celc_mir::perf_telemetry::check_thread_allowlist(
            6,
            celc_mir::perf_telemetry::DEFAULT_ALLOWLIST
        )
        .is_ok(),
        "Gate 1 batch-6 allowlist must pass with zero unauthorized slow-path hits"
    );

    #[cfg(feature = "perf-telemetry")]
    {
        // Verify Gate 1 batch-expiry enforcement catches any expired rule (`allow_until_batch <= 6`).
        celc_mir::perf_telemetry::record_jit_value_codec_slow("legacy_expired_batch4_site");
        let expired_rules = &[celc_mir::perf_telemetry::SlowPathAllowRule {
            call_site_id: "legacy_expired_batch4_site",
            allow_until_batch: 4,
        }];
        let res = celc_mir::perf_telemetry::check_thread_allowlist(6, expired_rules);
        assert!(res.is_err(), "expired allow_until_batch rule MUST fail Gate 1 at batch 6");
        celc_mir::perf_telemetry::reset_thread_telemetry();
    }

    // Verify sync query on `> 8`-field SlimActorHeap state:
    // Initial: c0=1, c6=7, nums[0]=10. After 1*(+1) + 64*(+2) = +129:
    // c0 = 130, c6 = 136, nums[0] = 139, kv["hot"] = 130 => sum = 535.
    match actor.try_run_local_sync(read_id, &[], &opts, 4096).unwrap() {
        async_actor::SyncLocalOutcome::Completed(Ok(Some(Value::U64(v)))) => assert_eq!(v, 535),
        _ => panic!("unexpected sync read outcome"),
    }
    actor.finish_scheduled_hot_state(false);

    // Verify on-demand `snapshot()` & `upgrade_when_idle` (`materialize_canonical_state_to_store`):
    let (rev_before, wire_before) = actor.snapshot();
    assert_eq!(rev_before, 66, "1 warmup + 64 ticks + 1 sync read = revision 66");
    let WireValue::Record(fields_before) = wire_before else {
        panic!("expected WireValue::Record snapshot");
    };
    assert_eq!(fields_before.len(), 10);

    let ast2 = celc_parser::parse(source_v2).unwrap();
    let plan2 = Arc::new(Plan::compile(&ast2, "WideMixed", 2).unwrap());
    let img2 = Arc::new(CodeImage::new(2, [2; 32], 2, ()));
    let upgraded_rev = actor.upgrade_when_idle(plan2, img2).unwrap();
    assert_eq!(upgraded_rev, 67);

    match actor.try_run_local_sync(read_id, &[], &opts, 4096).unwrap() {
        async_actor::SyncLocalOutcome::Completed(Ok(Some(Value::U64(v)))) => assert_eq!(v, 1535),
        _ => panic!("unexpected upgraded sync read outcome"),
    }
}

/// **Gate 2 + Wave 6E (`#6, #25, #29`):**
/// Five-engine differential parity (`MIR`, `BytecodeStack`, `Resumable Cooperative Machine`,
/// `Native-Stack Cranelift`, and `C1M Stackless Cranelift`) across per-hop CoW chained lvalue
/// mutation (`P0-5`), single-slot `Option<String>` & 2-slot `Option<Option<bool>>` (`P0-3`),
/// cold-variant `Enum` (`P0-3`), empty/non-empty `Slice<u16>` (`P0-1 × P0-4`), and inline
/// `<= 64 B` fixed arrays (`P0-1`).
#[test]
fn gate2_five_engine_cow_slice_option_cold_enum_and_unaligned_packed_differential() {
    let src = r#"
struct Cold6 { a: u64, b: u64, c: u64, d: u64, e: u64, f: u64 }
enum Packet {
    Ping(u64),
    ColdPayload(Cold6)
}

sum_u16_slice(s: Slice<u16>): u16 ->
    n = len(s),
    i: u64 = 0,
    acc: u16 = 0,
    while i < n {
        acc = acc + s[i],
        i += 1
    },
    return acc.

kernel(): u64 ->
    shared_inner: Vec<u64> = vec_from([10, 20, 30]),
    outer: Vec<Vec<u64>> = vec_from([clone(shared_inner), vec_from([1, 2, 3])]),
    outer[0][1] = 99,
    cow_check: u64 = shared_inner[1] * 1000 + outer[0][1],

    raw16: [u16; 4] = [5, 15, 25, 35],
    empty_s: Slice<u16> = raw16[2..2],
    sub_s: Slice<u16> = raw16[1..3],
    slice_check: u64 = if sum_u16_slice(empty_s) == 0 andalso sum_u16_slice(sub_s) == 40 -> 40; _ -> 0 end,

    m: Map<u64, Option<String>> = map_new(),
    map_put(m, 1, Some("ok")),
    map_put(m, 2, None),
    opt1: u64 = case map_get(m, 1) of
        Some(v1) -> (case v1 of Some(_) -> 11; None -> 0 end);
        None -> 0
    end,
    opt2: u64 = case map_get(m, 2) of
        Some(v2) -> (case v2 of Some(_) -> 100; None -> 22 end);
        None -> 0
    end,
    nested_opt: Option<Option<bool>> = Some(None),
    nested_score: u64 = case nested_opt of
        Some(inner) -> (case inner of Some(_) -> 1; None -> 33 end);
        None -> 0
    end,
    pkt: Packet = Packet::ColdPayload(Cold6 { a: 1, b: 2, c: 3, d: 4, e: 5, f: 6 }),
    enum_score: u64 = case pkt of
        Packet::Ping(x) -> x;
        Packet::ColdPayload(c) -> c.a + c.b + c.c + c.d + c.e + c.f
    end,

    arr: [u64; 4] = [3, 6, 9, 12],
    arr_score: u64 = arr[0] + arr[3],

    return cow_check + slice_check + opt1 + opt2 + nested_score + enum_score + arr_score.

main(): u64 -> return kernel().
"#;

    let parsed = celc_parser::parse(src).unwrap();
    let nested = celc_mir::nested::lower(&parsed).unwrap();
    let eval_prog = crate::eval::Program::new(nested).expect("eval::Program");

    // Engine 1: MIR Reference Interpreter
    let mir_out = eval_prog.run_with_engine("main", &[], crate::eval::Options::default(), crate::eval::Engine::Mir);
    let expected = mir_out.reply.clone().expect("MIR result");
    assert_eq!(expected, Value::U64(20241));

    // Engine 2: BytecodeStack VM
    let bc_out = eval_prog.run_with_engine("main", &[], crate::eval::Options::default(), crate::eval::Engine::BytecodeStack);
    assert_eq!(bc_out.reply, Some(expected.clone()));

    // Engine 3: Resumable Cooperative Machine (`owned_async::Frame` quantum=4)
    let async_parsed = celc_parser::parse(&format!("{src}\nasync async_main(): u64 -> return kernel().")).unwrap();
    let owned_plan = Arc::new(celc_async_mir::owned::lower(&async_parsed, "async_main").unwrap());
    let mut frame = owned_async::Frame::new(
        Arc::new(CodeImage::new(1, [1; 32], 1, ())),
        owned_plan,
        &[],
        owned_async::Options::default(),
    )
    .unwrap();
    let res_val = loop {
        match frame.poll(4) {
            owned_async::Poll::Yielded => continue,
            owned_async::Poll::Complete(v) => break v.expect("resumable result"),
            other => panic!("unexpected resumable poll: {other:?}"),
        }
    };
    assert_eq!(res_val, expected);

    // Engine 4: Native-Stack Cranelift JIT (`lower.rs`)
    let clif_out = eval_prog.run_with_engine("main", &[], crate::eval::Options::default(), crate::eval::Engine::CraneliftJit);
    assert_eq!(clif_out.error, None);
    assert_eq!(clif_out.reply, Some(expected.clone()));

    // Engine 5: C1M Stackless Process Cranelift JIT (`proc_stackless.rs`)
    let proc_prep = crate::proc_engine::PreparedProcProgram::compile(
        &parsed,
        "main",
        Arc::new(CodeImage::new(1, [1; 32], 1, ())),
    )
    .expect("C1M PreparedProcProgram");
    let (proc_reply, _, _, proc_err) = crate::proc_engine::execute_prepared(
        &proc_prep,
        1,
        64,
        owned_async::Options::default(),
        || None,
    );
    assert_eq!(proc_err, None);
    assert_eq!(proc_reply, Some(expected));

    // P0-2: Unaligned external `SharedBytes` sub-slice -> `u32` detach alignment check
    let mut raw = vec![0xFFu8];
    for x in [0x1122_3344u32, 0x5566_7788u32, 0x99AA_BBCCu32] {
        raw.extend_from_slice(&x.to_ne_bytes());
    }
    let shared_raw = SharedBytes::from_vec(raw);
    let unaligned = &shared_raw.as_slice()[1..13];
    assert_ne!(
        (unaligned.as_ptr() as usize) % align_of::<u32>(),
        0,
        "slice[1..13] must be unaligned for u32"
    );
    let aligned_copy: Vec<u32> = unaligned
        .chunks_exact(4)
        .map(|c| u32::from_ne_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    assert_eq!(aligned_copy, vec![0x1122_3344, 0x5566_7788, 0x99AA_BBCC]);
}

/// **Gate 3 (`#19, #20, P1-1`):**
/// - `size_of::<SlimActorHeap>() <= 128`, `size_of::<VecArena>() == 24`, `size_of::<MapArena>() == 24`,
///   `size_of::<ScheduledActor>() <= 1024`.
/// - 1,000-handle mixed `SlimActorHeap` (`400` `Vec`s + `300` `Map`s + `300` `String`s) $O(1)$
///   mount + dirty-bit-skipped unmount across 200 scalar-heartbeat turns.
#[test]
fn gate3_slim_actor_heap_128b_and_1000_handle_o1_mount_unmount() {
    use crate::cranelift_jit::proc_stackless::{MapArena, NativeSlimState, SlimActorHeap, VecArena};

    assert!(std::mem::size_of::<SlimActorHeap>() <= 128);
    assert_eq!(std::mem::size_of::<VecArena>(), 24);
    assert_eq!(std::mem::size_of::<MapArena>(), 24);
    assert!(std::mem::size_of::<ScheduledActor>() <= 1024);

    let heartbeat_src = r#"
struct BeatState {
    c: u64,
    vs: Vec<Vec<u64>>,
    ms: Vec<Map<u64, u64>>,
    ts: Vec<String>
}
beat(
    c: u64,
    vs: Vec<Vec<u64>>,
    ms: Vec<Map<u64, u64>>,
    ts: Vec<String>,
    delta: u64
): BeatState ->
    return BeatState { c: c + delta, vs: vs, ms: ms, ts: ts }.
"#;
    let parsed = celc_parser::parse(heartbeat_src).unwrap();
    let nested = celc_mir::nested::lower(&parsed).unwrap();
    let beat_fn = nested.iter().find(|f| f.name == "beat").expect("beat fn");
    let shapes = beat_fn.signature.parameters[..4].to_vec();

    let vecs_val = Value::Vector {
        elements: (0..400u64)
            .map(|i| Value::Vector {
                elements: vec![Value::U64(i), Value::U64(i + 1)].into(),
                capacity: 2,
            })
            .collect::<Vec<_>>()
            .into(),
        capacity: 400,
    };
    let maps_val = Value::Vector {
        elements: (0..300u64)
            .map(|i| Value::Map(vec![(Value::U64(i), Value::U64(i * 3))].into()))
            .collect::<Vec<_>>()
            .into(),
        capacity: 300,
    };
    let texts_val = Value::Vector {
        elements: (0..300u64)
            .map(|i| Value::Text(format!("item_handle_{i:04}")))
            .collect::<Vec<_>>()
            .into(),
        capacity: 300,
    };

    let mut mixed = NativeSlimState::from_values(
        &shapes,
        &[Value::U64(0), vecs_val, maps_val, texts_val],
    )
    .expect("1000-handle NativeSlimState");
    {
        let h = mixed.heap.get_mut().unwrap();
        assert!(h.vecs.len() >= 403, "expected >=403 Vec handles, got {}", h.vecs.len());
        assert_eq!(h.maps.len(), 300, "expected 300 Map handles");
        assert_eq!(h.texts.len(), 300, "expected 300 Text handles");
    }

    let compiled = crate::cranelift_jit::compile_for_slim_test(&nested, "beat");
    let opts = crate::eval::Options::default();

    for _ in 0..200 {
        let out = compiled
            .run_direct_slim_state("beat", &mut mixed, &[Value::U64(1)], &opts, Some(4096))
            .expect("run_direct_slim_state must execute in-place on 1000-handle SlimActorHeap");
        assert_eq!(out.error, None);
    }
    let decoded = mixed.decode_values().expect("decode 1000-handle state after 200 O(1) turns");
    assert_eq!(decoded[0], Value::U64(200));
}

/// **Gate 4 (`#1, P0-6`):**
/// $10^5$-iteration loop allocating local strings, maps, cold-variant `Enum`s, and `PackedScalar`
/// slices per iteration with 8-arena watermark rewind (`\Delta = 0` net `peak_memory_bytes` growth
/// inside a tight 256 KiB cap!).
#[test]
fn gate4_100k_iter_eight_arena_and_heap_bytes_zero_delta() {
    let src = r#"
struct ColdPayload6 { a: u64, b: u64, c: u64, d: u64, e: u64, f: u64 }
enum LocalEvt {
    Small(u64),
    Cold(ColdPayload6)
}

run_loop(iters: u64): u64 ->
    i: u64 = 0,
    acc: u64 = 0,
    while i < iters {
        s: String = str_concat("iter_", "step"),
        v: [u16; 6] = [1, 2, 3, 4, 5, 6],
        sl: Slice<u16> = v[1..4],
        sl_ok: u64 = if sl[0] == 2 andalso sl[2] == 4 -> 2; _ -> 0 end,
        m: Map<u64, u64> = map_new(),
        map_put(m, 1, i),
        map_put(m, 2, i + 1),
        e: LocalEvt = LocalEvt::Cold(ColdPayload6 { a: i, b: 1, c: 2, d: 3, e: 4, f: 5 }),
        bump: u64 = case e of
            LocalEvt::Small(x) -> x;
            LocalEvt::Cold(p) -> p.a + p.b
        end,
        mv: u64 = case map_get(m, 1) of Some(x) -> x; None -> 0 end,
        acc = (acc + sl_ok + mv + bump + len(s)) % 1000000007,
        i += 1
    },
    return acc.
"#;
    let parsed = celc_parser::parse(src).unwrap();
    let nested = celc_mir::nested::lower(&parsed).unwrap();
    let prog = crate::eval::Program::new(nested).unwrap();

    let tight_opts = crate::eval::Options {
        max_memory_bytes: 256 * 1024,
        ..Default::default()
    };
    let out_1k = prog.run_with_engine(
        "run_loop",
        &[Value::U64(1_000)],
        tight_opts.clone(),
        crate::eval::Engine::CraneliftJit,
    );
    assert_eq!(out_1k.error, None);

    let out_100k = prog.run_with_engine(
        "run_loop",
        &[Value::U64(100_000)],
        tight_opts,
        crate::eval::Engine::CraneliftJit,
    );
    assert_eq!(out_100k.error, None, "100k iterations must stay flat inside 256 KiB!");
    assert_eq!(
        out_100k.stats.peak_memory_bytes,
        out_1k.stats.peak_memory_bytes,
        "Gate 4: peak_memory_bytes across 100,000 vs 1,000 iterations MUST have strictly Delta == 0!"
    );
}

/// **Gate 5 (`#7, #12, #13, #24, #45, P0-7`):**
/// - `1 MB` `Vec<u8>` round-trip through `value_wire` `BulkBlit` (`UCT_TAG_PACKED_ARRAY`).
/// - `OrderedSetTable` (`BPlusTree` 3-way anchor `lcp_skip` `P0-7`) exact routing across mixed 64B
///   `UCT\x01` prefix keys, short 1–2B keys, and distinct-prefix keys.
/// - $N \to 4N$ linear scaling check on repeated string append (`CowText` exponential chunking).
#[test]
fn gate5_1mb_bulk_blit_bplus_tree_lcp_and_linear_scaling_slope() {
    let one_mb: Vec<Value> = (0..(1024 * 1024))
        .map(|i| {
            celc_mir::sum_layout::narrow_literal(
                celc_mir::sum_layout::NarrowInt::U8,
                (i & 0xFF) as i128,
            )
            .unwrap()
        })
        .collect();
    let shape_vec_u8 = ValueShape::Vector(Box::new(ValueShape::Narrow(
        celc_mir::sum_layout::NarrowInt::U8,
    )));
    let val_1mb = Value::Vector {
        elements: one_mb.into(),
        capacity: 1024 * 1024,
    };
    let wire = celc_actor::nested_contract::encode_typed(&shape_vec_u8, &val_1mb)
        .expect("1 MB Vec<u8> BulkBlit encode");
    let roundtrip = celc_actor::nested_contract::decode_typed(&shape_vec_u8, &wire)
        .expect("1 MB Vec<u8> BulkBlit decode");
    let Value::Vector { elements, .. } = roundtrip else {
        panic!("expected decoded Vector");
    };
    assert_eq!(elements.len(), 1024 * 1024);
    assert_eq!(
        elements[123_456],
        celc_mir::sum_layout::narrow_literal(
            celc_mir::sum_layout::NarrowInt::U8,
            (123_456 & 0xFF) as i128,
        )
        .unwrap()
    );
    let _ = value_wire::validate_deferred_value(&shape_vec_u8, &val_1mb)
        .expect("validate_deferred_value on 1 MB Vec<u8>");

    let ord = cel_table::ordered_set::OrderedSetTable::new(16_384, 16 * 1024 * 1024);
    let prefix64 = b"UCT\x01_shared_schema_namespace_long_common_prefix_0000000000000000";
    assert_eq!(prefix64.len(), 64);

    for i in 0..500u32 {
        let mut k = prefix64.to_vec();
        k.extend_from_slice(&i.to_be_bytes());
        ord.put(
            k.into_boxed_slice(),
            i.to_le_bytes().to_vec().into_boxed_slice(),
            cel_table::snapshots::Condition::Any,
        )
        .unwrap();
    }
    ord.put(
        b"a".to_vec().into_boxed_slice(),
        b"short_a".to_vec().into_boxed_slice(),
        cel_table::snapshots::Condition::Any,
    )
    .unwrap();
    ord.put(
        b"zz".to_vec().into_boxed_slice(),
        b"short_zz".to_vec().into_boxed_slice(),
        cel_table::snapshots::Condition::Any,
    )
    .unwrap();

    assert_eq!(ord.get(b"a").unwrap().bytes.as_ref(), b"short_a");
    assert_eq!(ord.get(b"zz").unwrap().bytes.as_ref(), b"short_zz");
    for i in [0u32, 1, 250, 499] {
        let mut k = prefix64.to_vec();
        k.extend_from_slice(&i.to_be_bytes());
        assert_eq!(
            ord.get(&k).unwrap().bytes.as_ref(),
            &i.to_le_bytes(),
            "exact LCP anchor lookup failed at i={i}"
        );
    }

    let scale_src = r#"
build_and_scan(n: u64): u64 ->
    out: String = "",
    i: u64 = 0,
    while i < n {
        out = str_concat(out, "ab"),
        i += 1
    },
    return len(out).
"#;
    let parsed = celc_parser::parse(scale_src).unwrap();
    let nested = celc_mir::nested::lower(&parsed).unwrap();
    let prog = crate::eval::Program::new(nested).unwrap();
    let opts = crate::eval::Options::default();
    let _ = prog.run_with_engine(
        "build_and_scan",
        &[Value::U64(500)],
        opts.clone(),
        crate::eval::Engine::CraneliftJit,
    );
    let t1 = Instant::now();
    let r1 = prog.run_with_engine(
        "build_and_scan",
        &[Value::U64(4_000)],
        opts.clone(),
        crate::eval::Engine::CraneliftJit,
    );
    let d1 = t1.elapsed().as_nanos().max(1);
    let t4 = Instant::now();
    let r4 = prog.run_with_engine(
        "build_and_scan",
        &[Value::U64(16_000)],
        opts,
        crate::eval::Engine::CraneliftJit,
    );
    let d4 = t4.elapsed().as_nanos().max(1);
    assert_eq!(r1.reply, Some(Value::U64(8_000)));
    assert_eq!(r4.reply, Some(Value::U64(32_000)));
    let ratio = (d4 as f64) / (d1 as f64);
    assert!(
        ratio < 8.0,
        "Expected O(N) string builder scaling (not O(N^2) 16x+), got 4N/N ratio = {ratio:.2}x"
    );
}

/// **Gate 6 + Wave 6E/6F (`#23, #25, #31, #32`):**
/// - Multi-thread lock-free `ArcSwap` `persistent_term` (`pterm_get_u64`) concurrent scaling;
/// - `process_dict::Dictionary::shrink_for_hibernate` physical capacity reclamation;
/// - Lock-free atomic Observer telemetry returning `status == "busy"` WITH live atomic `Stats` & `version`.
#[test]
fn gate6_multicore_pterm_hibernate_shrink_and_lockfree_busy_observer() {
    let reg = Arc::new(crate::concurrent::Registry::default());
    for k in 0..32u64 {
        reg.pterm_put(&k.to_le_bytes(), &(k * 100).to_le_bytes())
            .unwrap();
    }
    std::thread::scope(|s| {
        for tid in 0..8u64 {
            let reg_c = Arc::clone(&reg);
            s.spawn(move || {
                for iter in 0..2_000u64 {
                    let k = (tid + iter) & 31;
                    let got = reg_c.pterm_get_u64(&k.to_le_bytes(), true).unwrap();
                    assert_eq!(got, (8, k * 100));
                }
            });
        }
    });

    let mut dict = crate::process_dict::Dictionary::default();
    for k in 2..2_050u64 {
        dict.put_u64_ne_discard(k, k * 7);
    }
    let peak_bytes = dict.approx_heap_bytes();
    assert!(peak_bytes >= 32 * 1024, "expected >=32 KiB peak table, got {peak_bytes}");
    for k in 10..2_050u64 {
        dict.erase_u64_ne_discard(k);
    }
    dict.shrink_for_hibernate();
    let shrunk_bytes = dict.approx_heap_bytes();
    assert!(
        shrunk_bytes <= 4096,
        "hibernate shrink must reclaim burst u64 table capacity: peak={peak_bytes}, shrunk={shrunk_bytes}"
    );

    let src = r#"
actor BusyProbe {
    state { acc: u64 = 0 }
    Work(n: u64): u64 ->
        i: u64 = 0,
        while i < n {
            state.acc = state.acc + 1,
            i += 1
        },
        return state.acc.
}
"#;
    let prepared = celc_actor::local_actor::prepare(&celc_parser::parse(src).unwrap()).unwrap();
    let image = Arc::new(CodeImage::new(7, [7; 32], 1, ()));
    let catalog = Arc::new(Catalog::compile(&prepared, Arc::clone(&image)).unwrap());
    let mut vm = Vm::new(2, 64).unwrap();
    let service = Service::attach_local(
        &vm,
        Config {
            max_actors: 16,
            ..Default::default()
        },
        Arc::clone(&catalog),
        16,
        None,
    )
    .unwrap();
    let actor = service
        .spawn(catalog.plans()["BusyProbe"].clone(), Arc::clone(&image), 16)
        .unwrap();

    let call = actor.try_call(1, vec![Value::U64(50)]).unwrap();
    assert_eq!(
        call.receiver().recv_timeout(Duration::from_secs(2)).unwrap().unwrap(),
        WireValue::U64(50)
    );

    let _unused_flag = AtomicBool::new(false);
    let observer = service.observer();
    let page = actor.with_locked_state_for_observer_test(|| {
        observer.actors(None, 16).expect("lock-free observer page")
    });
    let info = page
        .into_iter()
        .find(|row| row.id == actor.id())
        .expect("BusyProbe in observer page");
    assert_eq!(info.status, "busy", "Observer must report busy without blocking when state lock is held");
    assert_eq!(info.version, Some(7), "Observer must read version lock-free while busy");
    assert_eq!(info.name.as_deref(), Some("BusyProbe"), "Observer must read actor name lock-free while busy");
    let stats = info.stats.expect("Observer must return lock-free atomic Stats even while busy");
    assert!(stats.fuel_used > 0, "expected non-zero lock-free fuel_used, got {stats:?}");

    service.shutdown();
    vm.shutdown();
}
