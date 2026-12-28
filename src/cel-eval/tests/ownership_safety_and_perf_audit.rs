//! End-to-end memory-safety, clone-elision, read-only borrowing, and hot-path
//! in-place mutation regression suite across MIR, Bytecode VM, and Cranelift JIT.

use cel_eval::{evaluate, Mode, Options};
use cel_nested_vm::eval::{Engine, Options as VmOptions, Program};
use celc_mir::alias_safety::FunctionAliasFacts;
use celc_mir::nested::{self, BasicBlock, Block, Exit, Function, Op, Reg, Signature};
use celc_mir::sum_layout::{Value, ValueShape};
use celc_mir::vector_liveness::VectorPlan;
use std::collections::HashSet;

fn run_all_three_engines_and_ab_clone_elision(source: &str) -> Value {
    let ast = celc_parser::parse(source).expect("parse .cer");
    let diags = celc_ownership::check(&ast);
    assert!(
        diags.is_empty(),
        "unexpected ownership errors: {diags:?}\nsource:\n{source}"
    );

    // 1. Default lowering (`CEL_CLONE_ELISION=1`) + inter-procedural borrow_shadow check
    let lowered_on = nested::lower(&ast).expect("lower MIR (clone elision on)");
    let shadow = celc_mir::borrow_shadow::check_functions(&lowered_on);
    assert!(
        shadow.diagnostics.is_empty(),
        "borrow_shadow violations: {:?}",
        shadow.diagnostics
    );
    let prog_on = Program::new(lowered_on).expect("Program::new (on)");
    let mir_val = prog_on
        .run_with_engine("main", &[], VmOptions::default(), Engine::Mir)
        .reply
        .expect("MIR reply");
    let bc_val = prog_on
        .run_with_engine("main", &[], VmOptions::default(), Engine::Bytecode)
        .reply
        .expect("Bytecode reply");
    let jit_out = prog_on.run_with_engine("main", &[], VmOptions::default(), Engine::CraneliftJit);
    assert_eq!(jit_out.error, None, "CraneliftJit error: {:?}", jit_out.error);
    let jit_val = jit_out.reply.expect("CraneliftJit reply");
    assert_eq!(mir_val, bc_val, "MIR vs Bytecode mismatch on:\n{source}");
    assert_eq!(mir_val, jit_val, "MIR vs CraneliftJit mismatch on:\n{source}");

    // 2. Full `cel_eval::evaluate` end-to-end execution
    let eval_res = evaluate(source, Mode::Program, Options::default())
        .unwrap_or_else(|e| panic!("cel_eval::evaluate failed: {e:?}"));
    assert_eq!(eval_res.outcome.error, None);
    assert_eq!(eval_res.outcome.reply.as_ref(), Some(&mir_val));

    mir_val
}

#[test]
fn vuln1_struct_field_projection_concat_never_mutates_live_owner() {
    // Binary field projection (reproduced ["5","5"] before fix)
    let bin_src = r#"
        struct BoxBin { b: Binary }
        main(): {u64, u64} ->
            x = BoxBin { b: binary_concat(<<1, 2>>, <<3>>) },
            y = binary_concat(x.b, <<4, 5>>),
            {len(x.b), len(y)}.
    "#;
    assert_eq!(
        run_all_three_engines_and_ab_clone_elision(bin_src),
        Value::Record(vec![Value::U64(3), Value::U64(5)])
    );

    // String field projection + nested struct repeated projection
    let str_src = r#"
        struct Inner { s: String }
        struct Outer { inner: Inner }
        main(): {String, String, String} ->
            o = Outer { inner: Inner { s: str_concat("hel", "lo") } },
            y = str_concat(o.inner.s, "_MUT"),
            z = str_concat(o.inner.s, "_P1"),
            {o.inner.s, y, z}.
    "#;
    assert_eq!(
        run_all_three_engines_and_ab_clone_elision(str_src),
        Value::Record(vec![
            Value::Text("hello".into()),
            Value::Text("hello_MUT".into()),
            Value::Text("hello_P1".into()),
        ])
    );

    // Direct MIR check: duplicate same-field projection `t1 = x.0; t2 = x.0` after `x` dies
    // MUST still recognize `may_share_handle(t1, t2) == true` and forbid `moved = 1` on `t1` while `t2` lives!
    let box_shape = ValueShape::Struct {
        name: "BoxStr".into(),
        fields: vec![("s".into(), ValueShape::HeapText)],
    };
    let dup_proj_fn = Function {
        name: "dup_proj".into(),
        signature: Signature {
            parameters: vec![box_shape.clone(), ValueShape::HeapText],
            result: Some(ValueShape::HeapText),
        },
        parameters: vec![Reg(0), Reg(1)],
        kinds: vec![
            box_shape,
            ValueShape::HeapText,
            ValueShape::HeapText, // Reg(2) = t1 = Field(x, 0)
            ValueShape::HeapText, // Reg(3) = t2 = Field(x, 0)
            ValueShape::HeapText, // Reg(4) = TextConcat(t1, suffix)
            ValueShape::HeapText, // Reg(5) = TextConcat(t2, Reg(4))
        ],
        blocks: vec![BasicBlock {
            operations: vec![
                Op::Field { dest: Reg(2), source: Reg(0), index: 0 },
                Op::Field { dest: Reg(3), source: Reg(0), index: 0 },
                Op::TextConcat { dest: Reg(4), left: Reg(2), right: Reg(1) },
                Op::TextConcat { dest: Reg(5), left: Reg(3), right: Reg(4) },
            ],
            exit: Some(Exit::Return(Reg(5))),
            fault_target: None,
        }],
        captures: Vec::new(),
        recoverable: false,
        file: None,
        locations: Vec::new(),
        const_tables: Vec::new(),
        borrowed_params: vec![false, false],
    };
    let facts = FunctionAliasFacts::analyze(&dup_proj_fn);
    assert!(facts.may_share_handle(Reg(2), Reg(3)));
    let live_with_t2: HashSet<Reg> = [Reg(3), Reg(1)].into_iter().collect();
    assert!(!facts.can_elide_clone(Reg(2), &live_with_t2));
    let vp = VectorPlan::build(&dup_proj_fn, None).unwrap();
    assert!(
        !vp.moves_update_source(0, 2),
        "t1 = x.0 must NOT mutate in-place while sibling same-field projection t2 = x.0 is live!"
    );
}

#[test]
fn vuln2_borrowed_parameter_concat_and_multi_hop_never_corrupt_caller() {
    // Direct, 3-hop chain, and loop over borrowed parameter (reproduced ["hello_MUT","hello_MUT"] before fix)
    let src = r#"
        leaf(s: String): String -> str_concat(s, "_MUT").
        mid(s: String): String -> leaf(s).
        top(s: String): String -> mid(s).
        loop_borrow(s: String, n: i64): String ->
            cur = str_concat(s, "!"),
            i = 1,
            while i < n {
                cur = str_concat(cur, "!"),
                i = i + 1
            },
            cur.
        main(): {String, String, String} ->
            s = str_concat("hel", "lo"),
            r1 = top(s),
            r2 = loop_borrow(s, 3),
            {s, r1, r2}.
    "#;
    assert_eq!(
        run_all_three_engines_and_ab_clone_elision(src),
        Value::Record(vec![
            Value::Text("hello".into()),
            Value::Text("hello_MUT".into()),
            Value::Text("hello!!!".into()),
        ])
    );

    // Soundness check: if `cur = s` can return `s` directly when `n == 0`, `infer_readonly_params`
    // MUST classify `s` as non-readonly (`false`) and reject reusing `s` without `clone(s)`!
    let escaping_zero_iter = r#"
        maybe_identity(s: String, n: i64): String ->
            cur = s,
            i = 0,
            while i < n {
                cur = str_concat(cur, "!"),
                i = i + 1
            },
            cur.
        main(): {String, String} ->
            s = str_concat("hel", "lo"),
            r = maybe_identity(s, 0),
            r2 = str_concat(r, "_CORRUPT"),
            {s, r2}.
    "#;
    let err = evaluate(escaping_zero_iter, Mode::Program, Options::default())
        .err().expect("0-iteration identity return `cur = s; while ...; cur` must NOT be classified readonly!");
    assert!(
        err.iter().any(|d| d.stage == "ownership"),
        "expected ownership diagnostic on escaping_zero_iter, got: {err:?}"
    );
}

#[test]
fn vuln3_std_filename_join_requires_move_or_clone_and_isolates_return_handle() {
    // Previously READONLY_STD_PREFIXES blindly exempted `filename:*`, allowing `filename:join("", s)`
    // without moving `s` and returning `s`'s exact u64 handle so mutating `r` corrupted `s`.
    let uncloned = r#"
        import filename.
        main(): {String, String} ->
            s = str_concat("hel", "lo"),
            r = filename:join("", s),
            r2 = str_concat(r, "_CORRUPTED"),
            {s, r2}.
    "#;
    let err = evaluate(uncloned, Mode::Program, Options::default())
        .err().expect("filename:join(\"\", s) returns an aliasable String and must consume `s` unless cloned");
    assert!(
        err.iter().any(|d| d.stage == "ownership"),
        "expected ownership diagnostic on uncloned filename:join, got: {err:?}"
    );

    let cloned = r#"
        import filename.
        main(): {String, String} ->
            s = str_concat("hel", "lo"),
            r = filename:join("", clone(s)),
            r2 = str_concat(r, "_SAFE"),
            {s, r2}.
    "#;
    let res = evaluate(cloned, Mode::Program, Options::default()).expect("cloned filename:join");
    assert_eq!(
        res.outcome.reply,
        Some(Value::Record(vec![
            Value::Text("hello".into()),
            Value::Text("hello_SAFE".into()),
        ]))
    );
}

#[test]
fn vuln4_and_vuln7_cranelift_binary_slice_never_truncates_borrowed_or_wrapped_binary() {
    // Vuln #4: borrowed Binary parameter in-place slice (reproduced [2, 2] instead of [4, 2])
    // Vuln #7: Binary wrapped in live struct/option before slice
    let src = r#"
        struct BoxBin { b: Binary }
        sub(b: Binary): Binary -> binary_slice(b, 1, 3).
        wrap_then_slice(): {u64, u64} ->
            raw = binary_concat(<<10, 20>>, <<30, 40>>),
            cloned = clone(raw),
            boxed = BoxBin { b: raw },
            part = binary_slice(cloned, 1, 3),
            {len(boxed.b), len(part)}.
        main(): {u64, u64, u64, u64} ->
            b = binary_concat(<<10, 20>>, <<30, 40>>),
            s = sub(b),
            {w_full, w_part} = wrap_then_slice(),
            {len(b), len(s), w_full, w_part}.
    "#;
    assert_eq!(
        run_all_three_engines_and_ab_clone_elision(src),
        Value::Record(vec![
            Value::U64(4),
            Value::U64(2),
            Value::U64(4),
            Value::U64(2),
        ])
    );
}

#[test]
fn vuln5_and_vuln6_clone_elision_preserves_explicit_clones_on_live_roots_and_borrowed_params() {
    // Vuln #5: `c = clone(x.s), Pair { b: x, c: c }` (reproduced ["hello_MUT","hello_MUT"] when CEL_CLONE_ELISION=1)
    // Vuln #6: `copy_it(s: String): String -> clone(s)` (reproduced ["hello_MUT","hello_MUT"] when CEL_CLONE_ELISION=1)
    let src = r#"
        struct BoxStr { s: String }
        struct Pair { b: BoxStr, c: String }
        dup_field(x: BoxStr): Pair ->
            c = clone(x.s),
            Pair { b: x, c: c }.
        copy_it(s: String): String -> clone(s).
        main(): {String, String, String, String} ->
            p = dup_field(BoxStr { s: str_concat("hel", "lo") }),
            mut_c = str_concat(p.c, "_MUT"),
            orig = str_concat("wor", "ld"),
            cp = copy_it(orig),
            mut_cp = str_concat(cp, "_CP"),
            {p.b.s, mut_c, orig, mut_cp}.
    "#;
    assert_eq!(
        run_all_three_engines_and_ab_clone_elision(src),
        Value::Record(vec![
            Value::Text("hello".into()),
            Value::Text("hello_MUT".into()),
            Value::Text("world".into()),
            Value::Text("world_CP".into()),
        ])
    );
}

#[test]
fn readonly_gfp_and_nll_case_views_allow_ergonomic_reads_and_block_mutations_or_escapes() {
    let valid = r#"
        import string.
        import vec.

        recursive_total_len(xs: Vec<String>, idx: u64): u64 ->
            if idx >= len(xs) -> 0;
            true -> str_len(xs[idx]) + recursive_total_len(xs, idx + 1)
            end.

        inspect_opt(opt: Option<String>): u64 ->
            case opt of
                Some(s) -> string:len(s);
                None -> 0
            end.

        main(): {u64, u64, u64, bool, u64} ->
            xs: Vec<String> = vec:new(),
            vec:push(xs, str_concat("al", "pha")),
            vec:push(xs, str_concat("be", "ta")),
            head_len = case xs of
                [h | _] -> str_len(h);
                [] -> 0
            end,
            vec:push(xs, str_concat("gam", "ma")),
            tot = recursive_total_len(xs, 0),
            opt: Option<String> = Some(str_concat("keep", "_me")),
            olen = inspect_opt(opt),
            still_some = case opt of Some(v) -> v == "keep_me"; None -> false end,
            pair: {String, u64} = {str_concat("tu", "ple"), 10},
            {p_str, p_num} = pair,
            pair_score = str_len(p_str) + p_num,
            {p_str2, _} = pair,
            {head_len, tot, olen, still_some, pair_score + str_len(p_str2)}.
    "#;
    let res = evaluate(valid, Mode::Program, Options::default())
        .unwrap_or_else(|e| panic!("valid readonly + NLL case failed: {e:?}"));
    assert_eq!(
        res.outcome.reply,
        Some(Value::Record(vec![
            Value::U64(5),
            Value::U64(14),
            Value::U64(7),
            Value::Bool(true),
            Value::U64(20),
        ]))
    );

    // Negative checks: mutating frozen root while view is still live, escaping view, or
    // consuming a destructured binding while reusing the root without clone MUST fail ownership check.
    for bad in [
        // 1. Mutate frozen Vec root `xs` inside `case xs` before reading view `h`
        r#"
            import vec.
            main(): u64 ->
                xs: Vec<String> = vec:new(),
                vec:push(xs, str_concat("al", "pha")),
                n = case xs of
                    [h | _] ->
                        vec:push(xs, str_concat("be", "ta")),
                        str_len(h);
                    [] -> 0
                end,
                n.
        "#,
        // 2. Reassign root `opt` inside `Some(s)` before reading `s`, AND read `opt` after `case`
        r#"
            main(): {u64, bool} ->
                opt: Option<String> = Some(str_concat("h", "i")),
                n = case opt of
                    Some(s) ->
                        opt = None,
                        str_len(s);
                    None -> 0
                end,
                still = case opt of Some(_) -> true; None -> false end,
                {n, still}.
        "#,
        // 3. Escape borrowed view `s` via `case` result while also reading `opt` afterwards
        r#"
            main(): {String, bool} ->
                opt: Option<String> = Some(str_concat("a", "b")),
                extracted = case opt of
                    Some(s) -> s;
                    None -> ""
                end,
                still = case opt of Some(_) -> true; None -> false end,
                {extracted, still}.
        "#,
        // 4. Destructure owned tuple `{a, _} = pair`, pass `a` to consuming sink, AND reuse `pair`
        r#"
            sink(x: String): Vec<String> ->
                v: Vec<String> = vec_new(),
                vec_push(v, x),
                v.
            main(): {u64, String} ->
                pair: {String, u64} = {str_concat("hel", "lo"), 1},
                {a, _} = pair,
                v = sink(a),
                {orig, _} = pair,
                {len(v), orig}.
        "#,
    ] {
        let err = evaluate(bad, Mode::Program, Options::default())
            .err()
            .unwrap_or_else(|| panic!("expected ownership error for unsafe case:\n{bad}"));
        assert!(
            err.iter().any(|d| d.stage == "ownership"),
            "expected stage == ownership for unsafe case, got: {err:?}\nsource:\n{bad}"
        );
    }
}
#[test]
fn hot_path_in_place_mutation_retains_moved_1_on_accumulators_and_struct_fields() {
    let src = r#"
        struct Inner { items: Vec<i64> }
        struct State { inner: Inner, env: Map<String, i64> }

        // Owned consuming parameter (`readonly = false`) mutated in loop
        build_vec(n: i64, acc: Vec<i64>): Vec<i64> ->
            i = 0,
            while i < n {
                vec_push(acc, i),
                i = i + 1
            },
            acc.

        // Candidate read-only parameter (`str_concat` non-moving at AST level), refined to
        // `borrowed_params = [false, ...]` because every caller consumes `s`!
        append_bang(s: String): String -> str_concat(s, "!").

        // Struct & nested struct `Field -> Mutate -> WithField` overwrite chain
        push_state(st: State, k: String, v: i64): State ->
            vec_push(st.inner.items, v),
            map_put(st.env, k, v),
            st.

        main(): u64 ->
            v = build_vec(8, vec_new()),
            s = str_concat("a", "b"),
            s = append_bang(s),
            s = append_bang(s),
            st = State { inner: Inner { items: v }, env: map_new() },
            st = push_state(st, "k", 99),
            len(st.inner.items) + str_len(s).
    "#;

    let ast = celc_parser::parse(src).expect("parse hot-path cer");
    assert!(celc_ownership::check(&ast).is_empty());
    let funcs = nested::lower(&ast).expect("lower hot-path MIR");
    let _ = Block(0);

    let assert_all_updates_in_place = |fn_name: &str, pred: fn(&Op) -> bool| {
        let f = funcs
            .iter()
            .find(|f| f.name == fn_name)
            .unwrap_or_else(|| panic!("missing function {fn_name} (may have been inlined)"));
        let plan = VectorPlan::build(f, None).expect("VectorPlan::build");
        let mut matched = 0usize;
        for (bi, blk) in f.blocks.iter().enumerate() {
            for (oi, op) in blk.operations.iter().enumerate() {
                if pred(op) {
                    matched += 1;
                    assert!(
                        plan.moves_update_source(bi, oi),
                        "hot-path regression: {fn_name} block {bi} op {oi} ({op:?}) lost moved=1!"
                    );
                }
            }
        }
        assert!(matched > 0, "expected matching mutation ops in {fn_name}");
    };

    // 1. Owned accumulator loop `build_vec` keeps `moved = 1`
    assert_all_updates_in_place("build_vec", |op| matches!(op, Op::VecPush { .. }));

    // 2. `push_state` nested `st.inner.items` VecPush, `st.env` MapPut, and both WithFields keep `moved = 1`
    assert_all_updates_in_place("push_state", |op| {
        matches!(
            op,
            Op::VecPush { .. } | Op::MapPut { .. } | Op::WithField { .. }
        )
    });

    // 3. `append_bang` TextConcats run with `moved = 1`
    let main_fn = funcs.iter().find(|f| f.name == "main").unwrap();
    let main_plan = VectorPlan::build(main_fn, None).unwrap();
    let mut concat_moves = Vec::new();
    for (bi, b) in main_fn.blocks.iter().enumerate() {
        for (oi, op) in b.operations.iter().enumerate() {
            if matches!(op, Op::TextConcat { .. }) {
                concat_moves.push(main_plan.moves_update_source(bi, oi));
            }
        }
    }
    assert!(
        concat_moves.iter().skip(1).all(|&m| m),
        "expected subsequent append_bang TextConcats to run with moved=1, got {concat_moves:?}"
    );

    assert_eq!(run_all_three_engines_and_ab_clone_elision(src), Value::U64(13));
}

#[test]
fn c1m_tco_and_fused_receive_preserve_borrowed_params_and_isolation() {
    // Exercises upstream C1M `eliminate_self_tail_recursion` (`__cel_tco_p0 = tmp`),
    // `spawn_oneshot_jit`, and fused single-arm `receive` (`PROC_RECV_WAIT_TAKE` & `PROC_RECV_WAIT_TAKE_OPT`).
    // If post-TCO `infer_readonly_params` desynchronized from pre-TCO `celc_ownership::check` on
    // `__cel_tco_p0 = str_concat(__cel_tco_p0, "!")`, iteration 0 in JIT would mutate caller's `orig`
    // in-place from `"hello"` to `"hello!!!"`!
    let src = r#"
        grow_and_measure_tco(s: String, n: i64): u64 ->
            if n <= 0 -> str_len(s);
            true -> grow_and_measure_tco(str_concat(s, "!"), n - 1)
            end.

        main(): {String, u64, u64, String} ->
            orig = str_concat("hel", "lo"),
            measured = grow_and_measure_tco(orig, 3),
            pair: {u64, String} = {7, str_concat("across", "_recv")},
            {tag, payload} = pair,
            me = self(),
            _ = spawn(fn[me: Pid, tag: u64]() ->
                me ! (tag + 10),
                me ! (tag + 20)
            end),
            r1 = receive
                v1: u64 -> v1
            end,
            r2 = receive
                v2: u64 -> v2
            after 2000 ->
                0
            end,
            {orig, measured, r1 + r2, payload}.
    "#;
    let res = evaluate(src, Mode::Program, Options::default())
        .unwrap_or_else(|e| panic!("C1M TCO + fused receive test failed: {e:?}"));
    assert_eq!(res.outcome.error, None);
    assert_eq!(
        res.outcome.reply,
        Some(Value::Record(vec![
            Value::Text("hello".into()),
            Value::U64(8),
            Value::U64(44),
            Value::Text("across_recv".into()),
        ]))
    );
}

#[test]
fn same_call_readonly_plus_move_overlap_is_rejected_while_disjoint_fields_and_clones_pass() {
    // 1. Passing the SAME owned variable to `(readonly, owned_mut)` in one call without cloning
    //    must be rejected at compile time (otherwise in-place JIT mutation of param 1 corrupts param 0!).
    let bad_same_var = r#"
        mutate_and_read(ro: Vec<u64>, rw: Vec<u64>): u64 ->
            m = rw,
            m[0] = 999,
            ro[0].
        main(): u64 ->
            v: Vec<u64> = vec_new(),
            vec_push(v, 42),
            mutate_and_read(v, v).
    "#;
    let err1 = evaluate(bad_same_var, Mode::Program, Options::default())
        .err()
        .expect("mutate_and_read(v, v) must be rejected with MoveWhileBorrowed");
    assert!(
        format!("{err1:?}").contains("MoveWhileBorrowed"),
        "expected MoveWhileBorrowed, got {err1:?}"
    );

    // 2. Passing overlapping struct root & field `(h, h.bag)` or `(h.bag, h)`
    //    to `(readonly, owned_mut)` must also be rejected!
    let bad_parent_then_field = r#"
        struct Holder { name: String, bag: Vec<u64> }
        read_holder_mutate_bag(h: Holder, b: Vec<u64>): u64 ->
            m = b,
            m[0] = 999,
            m[0] + h.bag[0].
        main(): u64 ->
            v: Vec<u64> = vec_new(),
            vec_push(v, 42),
            h = Holder { name: "hero", bag: v },
            read_holder_mutate_bag(h, h.bag).
    "#;
    let err2 = evaluate(bad_parent_then_field, Mode::Program, Options::default())
        .err()
        .expect("read_holder_mutate_bag(h, h.bag) must be rejected");
    assert!(
        format!("{err2:?}").contains("MoveWhileBorrowed"),
        "expected MoveWhileBorrowed on (h, h.bag), got {err2:?}"
    );

    let bad_field_then_parent = r#"
        struct Holder { name: String, bag: Vec<u64> }
        read_bag_mutate_holder(ro: Vec<u64>, h: Holder): u64 ->
            m = h.bag,
            m[0] = 999,
            ro[0].
        main(): u64 ->
            v: Vec<u64> = vec_new(),
            vec_push(v, 42),
            h = Holder { name: "hero", bag: v },
            read_bag_mutate_holder(h.bag, h).
    "#;
    let err3 = evaluate(bad_field_then_parent, Mode::Program, Options::default())
        .err()
        .expect("read_bag_mutate_holder(h.bag, h) must be rejected");
    assert!(
        format!("{err3:?}").contains("MoveWhileBorrowed"),
        "expected MoveWhileBorrowed on (h.bag, h), got {err3:?}"
    );

    // 3. Valid patterns MUST compile and agree across MIR interpreter, Bytecode VM, and Cranelift JIT:
    //    - `mutate_and_read(clone(v), v)` -> 7 (snapshot isolated!)
    //    - `dot_same(v, v)` where both params are read-only -> 0 clones!
    //    - `take_with_len(len(v), v)` where arg 0 returns Copy -> 0 clones!
    //    - `read_name_mutate_bag(h.name, h.bag)` on DISJOINT fields of `h` -> 0 clones!
    let valid_src = r#"
        struct Holder { name: String, bag: Vec<u64> }

        mutate_and_read(ro: Vec<u64>, rw: Vec<u64>): u64 ->
            m = rw,
            m[0] = 999,
            ro[0].

        dot_same(a: Vec<u64>, b: Vec<u64>): u64 ->
            a[0] * b[0].

        take_with_len(n: u64, xs: Vec<u64>): u64 ->
            m = xs,
            vec_push(m, n),
            len(m).

        read_name_mutate_bag(label: String, bag: Vec<u64>): u64 ->
            m = bag,
            vec_push(m, str_len(label)),
            m[0] + m[1].

        main(): u64 ->
            v: Vec<u64> = vec_new(),
            vec_push(v, 7),
            sq = dot_same(v, v),
            snap = mutate_and_read(clone(v), v),
            v2: Vec<u64> = vec_new(),
            vec_push(v2, 10),
            l2 = take_with_len(len(v2), v2),
            vb: Vec<u64> = vec_new(),
            vec_push(vb, 30),
            h = Holder { name: "abcd", bag: vb },
            disj = read_name_mutate_bag(h.name, h.bag),
            sq + snap + l2 + disj.
    "#;
    // sq = 49, snap = 7, l2 = 2, disj = 34 -> 92
    assert_eq!(run_all_three_engines_and_ab_clone_elision(valid_src), Value::U64(92));
}

#[test]
fn p0_1_sibling_scope_type_collision_blocks_silent_corruption_and_cloned_call_is_isolated() {
    let exploit = r#"
        enum MyOpt { Val(String), Empty }
        leak(p: MyOpt, flag: bool): String ->
            _ = case flag of
                true -> x: i64 = 0, x;
                false -> 0
            end,
            case p of
                MyOpt::Val(x) -> x;
                MyOpt::Empty -> ""
            end.
        main(): {String, String} ->
            s = "hello" + "_world",
            opt = MyOpt::Val(s),
            r = leak(opt, true),
            r2 = str_concat(r, "_CORRUPTED"),
            orig = case opt of
                MyOpt::Val(inner) -> clone(inner);
                MyOpt::Empty -> "none"
            end,
            {orig, r2}.
    "#;
    let err = evaluate(exploit, Mode::Program, Options::default())
        .err()
        .expect("sibling-scope Copy->Owned collision must be rejected by ownership checker");
    assert!(
        err.iter().any(|d| d.stage == "ownership"),
        "expected ownership rejection on P0-1 exploit, got: {err:?}"
    );

    let safe_cloned = r#"
        enum MyOpt { Val(String), Empty }
        leak(p: MyOpt, flag: bool): String ->
            _ = case flag of
                true -> x: i64 = 0, x;
                false -> 0
            end,
            case p of
                MyOpt::Val(x) -> x;
                MyOpt::Empty -> ""
            end.
        main(): {String, String} ->
            s = "hello" + "_world",
            opt = MyOpt::Val(s),
            r = leak(clone(opt), true),
            r2 = str_concat(r, "_SAFE"),
            orig = case opt of
                MyOpt::Val(inner) -> clone(inner);
                MyOpt::Empty -> "none"
            end,
            {orig, r2}.
    "#;
    assert_eq!(
        run_all_three_engines_and_ab_clone_elision(safe_cloned),
        Value::Record(vec![
            Value::Text("hello_world".into()),
            Value::Text("hello_world_SAFE".into()),
        ])
    );
}

#[test]
fn loop_carried_inplace_mutation_with_loop_temporaries_preserves_zero_clone() {
    let source = r#"
        main(): u64 ->
            v: Vec<u64> = vec:new(),
            k: u64 = 0,
            while k < 16 {
                vec:push(v, k),
                k = k + 1
            },
            m: Map<String, u64> = #{"a" => 1, "b" => 2, "c" => 3},
            acc: u64 = 0,
            i: u64 = 0,
            while i < 64 {
                idx = i % 16,
                prev = v[idx],
                cur = case maps:get(m, "b") of Some(x) -> x; None -> 0 end,
                tmp = "loop_temp_string",
                acc = acc + prev + cur + len(tmp),
                vec:pop(v),
                vec:push(v, prev + 1),
                maps:put(m, "b", cur + 1),
                i = i + 1
            },
            return acc
        .
    "#;

    let got = run_all_three_engines_and_ab_clone_elision(source);
    assert!(
        matches!(got, Value::U64(v) if v > 0),
        "expected positive U64 result, got {got:?}"
    );

    // Verify MIR clone-elision leaves zero Op::Clone AND preserves moved=1 on loop-carried Vec/Map ops.
    let parsed = celc_parser::parse(source).expect("parse");
    let linked = celc_project::link_standard_imports(parsed).expect("link");
    let lowered = nested::lower(&linked).expect("lower");
    let main_fn = lowered
        .iter()
        .find(|f| f.name == "main")
        .expect("main function in MIR");
    let plan = VectorPlan::build(main_fn, None).expect("VectorPlan::build");
    let mut clone_count = 0usize;
    let mut checked_mut_ops = 0usize;
    for (bi, block) in main_fn.blocks.iter().enumerate() {
        for (oi, op) in block.operations.iter().enumerate() {
            if matches!(op, Op::Clone { .. }) {
                clone_count += 1;
            }
            if matches!(op, Op::VecPush { .. } | Op::MapPut { .. }) {
                checked_mut_ops += 1;
                assert!(
                    plan.moves_update_source(bi, oi),
                    "loop-carried mutation regression: main block {bi} op {oi} ({op:?}) lost moved=1!"
                );
            }
        }
    }
    assert!(checked_mut_ops >= 2, "expected VecPush and MapPut ops in main");
    assert_eq!(
        clone_count, 0,
        "loop-carried Vec/Map in-place mutation should elide all clones, found {clone_count}"
    );
}
