use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use cel_code_lifetime::CodeImage;
use cel_nested_vm::eval::{Engine, Error, Options, Outcome, Program};
use cel_nested_vm::owned_async::{Executable, Frame, Options as AsyncOptions, Poll};
use cel_nested_vm::Fault;
use celc_mir::atom::AtomId;
use celc_mir::nested;
use celc_mir::sum_layout::Value;

fn compile_cer(src: &str) -> Program {
    let parsed = celc_parser::parse(src).unwrap_or_else(|e| panic!("parse failed: {e:?}\nsrc:\n{src}"));
    let mir = nested::lower(&parsed)
        .unwrap_or_else(|e| panic!("mir lower failed: {e:?}\nsrc:\n{src}"));
    Program::new(mir).unwrap_or_else(|e| panic!("Program::new failed: {e:?}"))
}

fn run_all_engines(prog: &Program, entry: &str, args: &[Value], opts: Options) -> Outcome {
    let engines = [
        Engine::Mir,
        Engine::Bytecode,
        Engine::BytecodeStack,
        Engine::Tiered,
        Engine::CraneliftJit,
    ];
    let baseline = prog.run_with_engine(entry, args, opts.clone(), Engine::Mir);
    for &eng in &engines[1..] {
        let got = prog.run_with_engine(entry, args, opts.clone(), eng);
        assert_eq!(
            got.reply, baseline.reply,
            "reply mismatch on {entry} with {eng:?}: got {:?}, mir {:?}",
            got, baseline
        );
        assert_eq!(
            got.output, baseline.output,
            "output mismatch on {entry} with {eng:?}: got {:?}, mir {:?}",
            String::from_utf8_lossy(&got.output),
            String::from_utf8_lossy(&baseline.output)
        );
        assert_eq!(
            got.error, baseline.error,
            "error mismatch on {entry} with {eng:?}: got {:?}, mir {:?}",
            got.error, baseline.error
        );
        if eng == Engine::CraneliftJit && baseline.error.is_none() {
            assert_eq!(
                got.stats.backend, "cranelift-jit",
                "expected native/resumable cranelift-jit backend on {entry}, got {:?}",
                got.stats
            );
        }
    }
    baseline
}

#[test]
fn erlang_12_try_of_catch_after_and_defer_differential_across_all_engines() {
    let prog = compile_cer(
        r#"
        enum Choice { A(i64), B(i64) }
        struct ExcPair { cls: atom, rsn: atom }
        struct ExcTri { cls: atom, rsn: atom, ok: bool }
        struct VecCheck { len: u64, head: i64 }

        div_helper(a: i64, b: i64): i64 ->
            a / b.

        throw_helper(v: i64): i64 ->
            if v == 0 -> throw('zero_val') end,
            if v < 0 -> raise('exit', 'neg_exit') end,
            v * 10.

        // 1. Basic try..catch badarith, bounds, assert, badmatch, try_clause, throw, raise
        case_1_faults(kind: i64, x: i64): ExcPair ->
            try
                case kind of
                    0 -> begin _tmp = div_helper(100, x), ExcPair { cls: 'ok', rsn: 'none' } end;
                    1 -> begin arr = [10, 20, 30], _tmp = arr[x], ExcPair { cls: 'ok', rsn: 'none' } end;
                    2 -> begin assert(x > 0), ExcPair { cls: 'ok', rsn: 'none' } end;
                    3 -> begin
                        c = if x == 0 -> Choice::B(7); _ -> Choice::A(x) end,
                        Choice::A(y) = c,
                        if y > 0 -> ExcPair { cls: 'ok', rsn: 'a' }; _ -> ExcPair { cls: 'ok', rsn: 'z' } end
                    end;
                    4 -> begin _tmp = throw_helper(x), ExcPair { cls: 'ok', rsn: 'none' } end;
                    5 -> try
                        x
                    of
                        1 -> ExcPair { cls: 'ok', rsn: 'pos' }
                    after
                        print("")
                    end;
                    _ -> ExcPair { cls: 'ok', rsn: 'other' }
                end
            catch
                cls:rsn -> ExcPair { cls: cls, rsn: rsn }
            end.

        // 2. Erlang `try E of Pat -> Body catch ... after ...`:
        // `of` mismatch raises `'error':'try_clause'` and SKIPS sibling `catch`,
        // while STILL executing sibling `after`!
        case_2_of_skips_sibling_catch(x: i64): i64 ->
            try
                try
                    div_helper(20, x)
                of
                    10 -> begin print("of10,"), 100 end;
                    4 -> begin print("of4_boom,"), div_helper(1, 0) end
                catch
                    'error':'badarith' -> begin print("inner_badarith,"), -1 end;
                    _:_ -> begin print("BUG_caught_of_fault,"), -999 end
                after
                    print("inner_after,")
                end
            catch
                'error':'try_clause' -> begin print("outer_try_clause"), 777 end;
                'error':'badarith' -> begin print("outer_of_body_badarith"), 888 end
            end.

        // 3. Fault inside `catch` handler skips remaining sibling `catch` clauses, runs `after`,
        // and propagates to outer `try`.
        case_3_catch_fault_skips_siblings(z: i64): ExcPair ->
            try
                try
                    div_helper(10, z)
                catch
                    'error':'badarith' -> begin
                        print("c1,"),
                        raise('throw', 'from_catch')
                    end;
                    'throw':'from_catch' -> begin
                        print("BUG_sibling_catch,"),
                        0
                    end
                after
                    print("after_c1,")
                end,
                ExcPair { cls: 'ok', rsn: 'done' }
            catch
                cls:rsn -> begin print("outer"), ExcPair { cls: cls, rsn: rsn } end
            end.

        // 4. Fault E2 inside `after` replaces pending exception E1 (and normal return).
        case_4_after_fault_replaces_pending(mode: i64): ExcPair ->
            try
                try
                    if mode == 0 -> throw('e1_throw'); _ -> 42 end
                after
                    print("in_after,"),
                    case mode <= 1 of
                        true -> raise('error', 'e2_from_after');
                        false -> print("ok_after,")
                    end
                end,
                ExcPair { cls: 'ok', rsn: 'normal' }
            catch
                cls:rsn -> ExcPair { cls: cls, rsn: rsn }
            end.

        // 5. Outer variable SSA snapshot isolation across mid-block fault + catch/after mutation:
        // mutations BEFORE the faulting op survive; mutations AFTER the faulting op do not run.
        case_5_ssa_snapshot(div_by: i64): i64 ->
            acc = 1,
            acc = acc + 10,
            res = try
                acc = acc + 100,
                q = div_helper(1000, div_by),
                acc = acc + 1000,
                q
            catch
                'error':'badarith' -> acc + 5
            after
                print_i64(acc)
            end,
            res * 10 + acc.

        // 6. 3-part stacktrace capture + unmatched-catch automatic rethrow & explicit raise(cls, rsn)
        case_6_stacktrace_and_rethrow(x: i64): ExcTri ->
            try
                try
                    try
                        div_helper(50, x)
                    catch
                        'throw':_ -> 0
                    after
                        print("auto_rethrow,")
                    end
                catch
                    'error':rsn:st -> begin
                        assert(str_len(st) > 0),
                        print("rethrowing,"),
                        raise('error', rsn)
                    end
                after
                    print("inner_done,")
                end,
                ExcTri { cls: 'ok', rsn: 'ok', ok: false }
            catch
                c:r:st2 -> ExcTri { cls: c, rsn: r, ok: str_len(st2) > 0 }
            end.

        // 7. Uncaught top-level `throw('ball')` converts to `'error':'nocatch'`!
        case_7_uncaught_throw(x: i64): i64 ->
            if x == 0 -> throw('ball') end,
            x.

        // 8. LIFO `defer` across normal return, early `return`, `?`, loop `break`/`continue`, and exception!
        helper_result_q(flag: i64): Result<i64, String> ->
            defer print("d1,"),
            case flag < 0 of
                true -> begin
                    defer print("d_neg,"),
                    return Err("neg")
                end;
                false -> print("")
            end,
            defer print("d2,"),
            step: Result<i64, String> = if flag == 0 -> Err("zero"); _ -> Ok(flag * 2) end,
            v = step?,
            Ok(v + 1).

        case_8_defer_lifo(n: i64): i64 ->
            defer print("fn_end"),
            i = 0,
            sum = 0,
            while i < n {
                i = i + 1,
                defer print_i64(i),
                case i == 2 of true -> continue; false -> print("") end,
                case i == 4 of true -> break; false -> print("") end,
                sum = sum + i
            },
            print("|"),
            r1 = helper_result_q(0),
            r2 = helper_result_q(3),
            case r1 of
                Err(_) -> case r2 of Ok(v) -> sum + v; _ -> -1 end;
                _ -> -1
            end.

        // 9. CoW container isolation across fault: mutating a local Vec inside `try` before faulting
        // must NEVER corrupt an aliased outer Vec snapshot!
        case_9_cow_vec_isolation(boom: i64): VecCheck ->
            orig = vec_from([10, 20, 30]),
            snap = orig,
            out = try
                work = orig,
                vec_push(work, 40),
                work[0] = 999,
                _tmp = div_helper(100, boom),
                work[0]
            catch
                'error':'badarith' -> snap[0]
            end,
            VecCheck { len: len(snap), head: out }.

        // 10. Recursion depth limit: catchable `'error':'system_limit'` after popping >= 1 frame!
        deep_rec(n: i64): i64 ->
            if n <= 0 -> 0; _ -> 1 + deep_rec(n - 1) end.

        case_10_catch_depth(n: i64): ExcPair ->
            try
                _tmp = deep_rec(n),
                ExcPair { cls: 'ok', rsn: 'done' }
            catch
                cls:rsn -> ExcPair { cls: cls, rsn: rsn }
            end.
        "#,
    );

    // 1. All local fault classifications
    assert_eq!(
        run_all_engines(&prog, "case_1_faults", &[Value::I64(0), Value::I64(0)], Options::default()).reply,
        Some(Value::Record(vec![Value::Atom(AtomId::from("error")), Value::Atom(AtomId::from("badarith"))]))
    );
    assert_eq!(
        run_all_engines(&prog, "case_1_faults", &[Value::I64(1), Value::I64(9)], Options::default()).reply,
        Some(Value::Record(vec![Value::Atom(AtomId::from("error")), Value::Atom(AtomId::from("bounds"))]))
    );
    assert_eq!(
        run_all_engines(&prog, "case_1_faults", &[Value::I64(1), Value::I64(-1)], Options::default()).reply,
        Some(Value::Record(vec![Value::Atom(AtomId::from("error")), Value::Atom(AtomId::from("bounds"))]))
    );
    assert_eq!(
        run_all_engines(&prog, "case_1_faults", &[Value::I64(2), Value::I64(0)], Options::default()).reply,
        Some(Value::Record(vec![Value::Atom(AtomId::from("error")), Value::Atom(AtomId::from("assert"))]))
    );
    assert_eq!(
        run_all_engines(&prog, "case_1_faults", &[Value::I64(3), Value::I64(0)], Options::default()).reply,
        Some(Value::Record(vec![Value::Atom(AtomId::from("error")), Value::Atom(AtomId::from("badmatch"))]))
    );
    assert_eq!(
        run_all_engines(&prog, "case_1_faults", &[Value::I64(5), Value::I64(0)], Options::default()).reply,
        Some(Value::Record(vec![Value::Atom(AtomId::from("error")), Value::Atom(AtomId::from("try_clause"))]))
    );
    assert_eq!(
        run_all_engines(&prog, "case_1_faults", &[Value::I64(4), Value::I64(0)], Options::default()).reply,
        Some(Value::Record(vec![Value::Atom(AtomId::from("throw")), Value::Atom(AtomId::from("zero_val"))]))
    );
    assert_eq!(
        run_all_engines(&prog, "case_1_faults", &[Value::I64(4), Value::I64(-5)], Options::default()).reply,
        Some(Value::Record(vec![Value::Atom(AtomId::from("exit")), Value::Atom(AtomId::from("neg_exit"))]))
    );

    // 2. `of` clause match vs `try_clause` skipping sibling catch + running sibling after
    let c2_ok = run_all_engines(&prog, "case_2_of_skips_sibling_catch", &[Value::I64(2)], Options::default());
    assert_eq!(c2_ok.reply, Some(Value::I64(100)));
    assert_eq!(String::from_utf8_lossy(&c2_ok.output), "of10,inner_after,");

    let c2_mismatch = run_all_engines(&prog, "case_2_of_skips_sibling_catch", &[Value::I64(4)], Options::default());
    assert_eq!(c2_mismatch.reply, Some(Value::I64(777)));
    assert_eq!(String::from_utf8_lossy(&c2_mismatch.output), "inner_after,outer_try_clause");

    let c2_body_fault = run_all_engines(&prog, "case_2_of_skips_sibling_catch", &[Value::I64(5)], Options::default());
    assert_eq!(c2_body_fault.reply, Some(Value::I64(888)));
    assert_eq!(String::from_utf8_lossy(&c2_body_fault.output), "of4_boom,inner_after,outer_of_body_badarith");

    // 3. Catch handler fault skips remaining sibling catch arms
    let c3 = run_all_engines(&prog, "case_3_catch_fault_skips_siblings", &[Value::I64(0)], Options::default());
    assert_eq!(
        c3.reply,
        Some(Value::Record(vec![Value::Atom(AtomId::from("throw")), Value::Atom(AtomId::from("from_catch"))]))
    );
    assert_eq!(String::from_utf8_lossy(&c3.output), "c1,after_c1,outer");

    // 4. `after` fault E2 replaces pending fault E1 and normal completion
    assert_eq!(
        run_all_engines(&prog, "case_4_after_fault_replaces_pending", &[Value::I64(0)], Options::default()).reply,
        Some(Value::Record(vec![Value::Atom(AtomId::from("error")), Value::Atom(AtomId::from("e2_from_after"))]))
    );
    assert_eq!(
        run_all_engines(&prog, "case_4_after_fault_replaces_pending", &[Value::I64(1)], Options::default()).reply,
        Some(Value::Record(vec![Value::Atom(AtomId::from("error")), Value::Atom(AtomId::from("e2_from_after"))]))
    );
    assert_eq!(
        run_all_engines(&prog, "case_4_after_fault_replaces_pending", &[Value::I64(2)], Options::default()).reply,
        Some(Value::Record(vec![Value::Atom(AtomId::from("ok")), Value::Atom(AtomId::from("normal"))]))
    );

    // 5. Outer variable SSA snapshot across mid-block fault (`acc` updated to 111 before div-by-0, not 1111)
    let c5 = run_all_engines(&prog, "case_5_ssa_snapshot", &[Value::I64(0)], Options::default());
    assert_eq!(c5.reply, Some(Value::I64(116 * 10 + 111)));
    assert_eq!(String::from_utf8_lossy(&c5.output), "111");

    // 6. 3-tuple stacktrace + rethrow
    let c6 = run_all_engines(&prog, "case_6_stacktrace_and_rethrow", &[Value::I64(0)], Options::default());
    assert_eq!(
        c6.reply,
        Some(Value::Record(vec![
            Value::Atom(AtomId::from("error")),
            Value::Atom(AtomId::from("badarith")),
            Value::Bool(true),
        ]))
    );
    assert_eq!(String::from_utf8_lossy(&c6.output), "auto_rethrow,rethrowing,inner_done,");

    // 7. Uncaught top-level `throw` normalizes to `'error':'nocatch'`!
    let c7 = run_all_engines(&prog, "case_7_uncaught_throw", &[Value::I64(0)], Options::default());
    assert_eq!(
        c7.error,
        Some(Error::Runtime(Fault::Exception {
            class: "error".into(),
            reason: "nocatch".into(),
        }))
    );

    // 8. LIFO `defer` across loop continue/break, `?`, and function exit
    let c8 = run_all_engines(&prog, "case_8_defer_lifo", &[Value::I64(5)], Options::default());
    assert_eq!(c8.reply, Some(Value::I64(11)));
    assert_eq!(String::from_utf8_lossy(&c8.output), "1234|d2,d1,d2,d1,fn_end");

    // 9. CoW container isolation across fault
    let c9 = run_all_engines(&prog, "case_9_cow_vec_isolation", &[Value::I64(0)], Options::default());
    assert_eq!(c9.reply, Some(Value::Record(vec![Value::U64(3), Value::I64(10)])));

    // 10. Depth limit: caught after popping >= 1 frame, uncaught when max_depth == 0
    let c10 = run_all_engines(
        &prog,
        "case_10_catch_depth",
        &[Value::I64(50)],
        Options { max_depth: 8, ..Options::default() },
    );
    assert_eq!(
        c10.reply,
        Some(Value::Record(vec![
            Value::Atom(AtomId::from("error")),
            Value::Atom(AtomId::from("system_limit")),
        ]))
    );
    let c10_root = run_all_engines(
        &prog,
        "case_10_catch_depth",
        &[Value::I64(50)],
        Options { max_depth: 0, ..Options::default() },
    );
    assert_eq!(c10_root.error, Some(Error::DepthExceeded));
}

#[test]
fn uncatchable_resource_and_cancellation_limits_skip_catch_and_after() {
    let prog = compile_cer(
        r#"
        oom_in_try(n: u64): u64 ->
            try
                v: Vec<u64> = vec_with_capacity(n),
                len(v)
            catch
                _:_ -> begin print("BUG_caught_oom"), 999 end
            after
                print("BUG_after_oom")
            end.

        out_limit_in_try(): i64 ->
            try
                print("0123456789abcdef"),
                1
            catch
                _:_ -> 2
            after
                print("X")
            end.

        spin_in_try(n: i64): i64 ->
            try
                i = 0,
                while i < n { i = i + 1 },
                i
            catch
                _:_ -> -1
            after
                print("BUG_after_cancel")
            end.
        "#,
    );

    let oom = run_all_engines(
        &prog,
        "oom_in_try",
        &[Value::U64(100_000)],
        Options { max_memory_bytes: 4096, ..Options::default() },
    );
    assert_eq!(oom.error, Some(Error::MemoryExceeded));
    assert!(oom.output.is_empty());

    let out_lim = run_all_engines(
        &prog,
        "out_limit_in_try",
        &[],
        Options { max_output_bytes: 4, ..Options::default() },
    );
    assert_eq!(out_lim.error, Some(Error::OutputExceeded));
    assert!(out_lim.output.is_empty());

    let cancel = Arc::new(AtomicBool::new(true));
    cancel.store(true, Ordering::Release);
    let cancelled = run_all_engines(
        &prog,
        "spin_in_try",
        &[Value::I64(1_000_000)],
        Options { cancel: Some(cancel), ..Options::default() },
    );
    assert_eq!(cancelled.error, Some(Error::Cancelled));
    assert!(cancelled.output.is_empty());
}

#[test]
fn owned_async_try_catch_after_and_defer_across_await_segments() {
    let ast = celc_parser::parse(
        r#"
        boom_div(a: u64, b: u64): u64 ->
            a / b.

        async worker(div_by: u64): u64 ->
            defer print("defer_root"),
            acc: u64 = 10,
            res = try
                t1 = await std::time::monotonic_ms(),
                acc = acc + t1,
                q = boom_div(100, div_by),
                t2 = await std::time::monotonic_ms(),
                acc + q + t2
            catch
                'error':'badarith' -> begin
                    t3 = await std::time::monotonic_ms(),
                    acc + t3
                end
            after
                t4 = await std::time::monotonic_ms(),
                print_u64(t4),
                print(",")
            end,
            return res
        .
        "#,
    )
    .expect("parse async try/after");

    let program = Arc::new(
        celc_async_mir::owned::lower_program(&ast, "worker").expect("lower owned async"),
    );
    let executable = Executable::prepare(program).expect("prepare executable");
    let image = Arc::new(CodeImage::new(1, [9; 32], 1, ()));

    // Run fault path: t1=20 (acc becomes 30), div_by=0 faults -> catch awaits t3=7 -> returns 37,
    // after awaits t4=500 -> prints "500,", defer prints "defer_root".
    let mut frame = Frame::with_executable(
        Arc::clone(&image),
        Arc::clone(&executable),
        &[Value::U64(0)],
        AsyncOptions::default(),
    )
    .expect("frame");

    let clock_replies = [20u64, 7u64, 500u64];
    let mut idx = 0;
    let final_val = loop {
        match frame.poll(64) {
            Poll::Yielded => continue,
            Poll::Awaiting(ticket) => {
                let _req = frame.take_request().expect("await request");
                let reply = clock_replies[idx];
                idx += 1;
                frame.resume(ticket, Some(Value::U64(reply))).expect("resume");
            }
            Poll::Complete(v) => break v,
            Poll::Failed(e) => panic!("unexpected async failure: {e:?}"),
        }
    };
    assert_eq!(idx, 3);
    assert_eq!(final_val, Some(Value::U64(37)));
    assert_eq!(String::from_utf8_lossy(frame.output()), "500,defer_root");
}

#[test]
fn fault_edge_binary_slice_uaf_cow_clone_elision_and_block_split_differential() {
    let prog = compile_cer(
        r#"
        struct SnapCheck { hp: i64, vlen: u64, v0: i64, blen: u64, b0: u64 }

        fill_bytes(b: Binary, byte_val: u64, n: u64): Binary ->
            case n == 0 of
                true -> b;
                false ->
                    binary_push(b, byte_val),
                    fill_bytes(b, byte_val, n - 1)
            end.

        spray_bins(k: u64): u64 ->
            case k == 0 of
                true -> 0;
                false ->
                    tmp = fill_bytes(binary_new(), 90, 32),
                    len(tmp) + spray_bins(k - 1)
            end.

        // P0-1: Multi-block ephemeral binary slice across `fault_target` where `catch`
        // reallocates the source `Binary` buffer and sprays freed heap chunks.
        p0_1_multi_block_slice_across_catch_realloc(zero: i64): u64 ->
            case zero == 999 of
                true -> 0;
                false ->
                    buf = fill_bytes(binary_new(), 65, 32),
                    snap = clone(buf),
                    sub = binary_slice(snap, 0, 8),
                    case zero == 998 of
                        true -> 0;
                        false ->
                            _ = try
                                100 / zero
                            catch
                                'error':'badarith' ->
                                    buf = fill_bytes(buf, 90, 512),
                                    _ = spray_bins(64),
                                    _ = len(buf),
                                    0
                            end,
                            sub[0]
                    end
            end.

        // P0-2 & P0-3B: Explicit read-only `clone(m)` / `clone(v)` / `clone(b)` snapshots
        // defined in the unsplit pre-`try` entry block and read only in `catch`/`after` + post-`try`.
        p0_2_and_3b_cow_snapshots_and_entry_ssa(zero: i64): SnapCheck ->
            m = #{"hp" => 500},
            m_snap = clone(m),
            v = vec_from([10, 20, 30]),
            v_snap = clone(v),
            b = fill_bytes(binary_new(), 77, 4),
            b_snap = clone(b),
            caught_hp = try
                map_put(m, "hp", 0),
                vec_push(v, 999),
                v[0] = -1,
                binary_push(b, 88),
                _ = 100 / zero,
                -99
            catch
                'error':'badarith' ->
                    case map_get(m_snap, "hp") of
                        Some(h) -> h;
                        None -> -1
                    end
            after
                print_u64(len(v_snap)),
                print(","),
                print_u64(len(b_snap))
            end,
            SnapCheck {
                hp: caught_hp,
                vlen: len(v_snap),
                v0: v_snap[0],
                blen: len(b_snap),
                b0: b_snap[0]
            }.

        // P0-3A: Fault BEFORE top-level `try` or `defer` must NOT be retroactively caught or run cleanup.
        p0_3a_pre_try_fault_uncaught(zero: i64): i64 ->
            _pre = 100 / zero,
            defer print("BUG_post_fault_defer"),
            try
                zero + 1
            catch
                'error':'badarith' -> begin print("BUG_retro_catch"), 777 end
            end.

        // P0-3C: `run_cleanups_slice` on early `return` when top-level `after` faults must run `after` ONCE.
        inner_early_return_faulting_after(one: i64, zero: i64): i64 ->
            try
                _ = 100 / one,
                return 42
            after
                print("AFTER_ONCE,"),
                _ = 100 / zero
            end.

        p0_3c_early_return_after_faults_once(one: i64, zero: i64): i64 ->
            try
                inner_early_return_faulting_after(one, zero)
            catch
                'error':'badarith' -> 77
            end.

        // P0-3D: Consecutive non-catchable container allocations reassigning an outer variable
        // inside `try` before a catchable fault must dominate `local_fb -> catch_bb` in Cranelift SSA.
        p0_3d_consecutive_in_try_container_reassign_ssa(zero: i64): u64 ->
            x = vec_from([1]),
            try
                x = vec_from([10, 20]),
                x = vec_from([40, 50, 60, 70]),
                _ = 100 / zero,
                len(x)
            catch
                'error':'badarith' -> len(x)
            end.
        "#,
    );

    let r1 = run_all_engines(
        &prog,
        "p0_1_multi_block_slice_across_catch_realloc",
        &[Value::I64(0)],
        Options::default(),
    );
    assert_eq!(r1.error, None);
    assert_eq!(r1.reply, Some(Value::U64(65)));

    let r2 = run_all_engines(
        &prog,
        "p0_2_and_3b_cow_snapshots_and_entry_ssa",
        &[Value::I64(0)],
        Options::default(),
    );
    assert_eq!(r2.error, None);
    assert_eq!(
        r2.reply,
        Some(Value::Record(vec![
            Value::I64(500),
            Value::U64(3),
            Value::I64(10),
            Value::U64(4),
            Value::U64(77),
        ]))
    );
    assert_eq!(String::from_utf8_lossy(&r2.output), "3,4");

    let r3 = run_all_engines(
        &prog,
        "p0_3a_pre_try_fault_uncaught",
        &[Value::I64(0)],
        Options::default(),
    );
    assert_eq!(r3.error, Some(Error::Runtime(Fault::Arithmetic)));
    assert!(r3.output.is_empty(), "retroactive defer/catch ran: {:?}", String::from_utf8_lossy(&r3.output));

    let r4 = run_all_engines(
        &prog,
        "p0_3c_early_return_after_faults_once",
        &[Value::I64(1), Value::I64(0)],
        Options::default(),
    );
    assert_eq!(r4.error, None);
    assert_eq!(r4.reply, Some(Value::I64(77)));
    assert_eq!(String::from_utf8_lossy(&r4.output), "AFTER_ONCE,");

    let r5 = run_all_engines(
        &prog,
        "p0_3d_consecutive_in_try_container_reassign_ssa",
        &[Value::I64(0)],
        Options::default(),
    );
    assert_eq!(r5.error, None);
    assert_eq!(r5.reply, Some(Value::U64(4)));
}
