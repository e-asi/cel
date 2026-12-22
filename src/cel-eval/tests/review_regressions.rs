use cel_eval::{evaluate, Mode, Options};
use celc_mir::sum_layout::Value;

fn run_program(source: &str) -> (Option<Value>, String) {
    let execution = evaluate(source, Mode::Program, Options::default())
        .unwrap_or_else(|errors| panic!("compile/eval failed: {errors:?}"));
    assert_eq!(execution.outcome.error, None, "{:?}", execution.outcome);
    (
        execution.outcome.reply,
        String::from_utf8(execution.outcome.output).unwrap(),
    )
}

#[test]
fn p1_sparse_const_table_checks_empty_slot_before_hit() {
    let (reply, _) = run_program(
        r#"
        fn lookup(k: i64) -> i64 {
            return case k of
                1000 -> 1;
                2000 -> 2;
                3000 -> 3;
                4000 -> 4;
                5000 -> 5;
                6000 -> 6;
                7000 -> 7;
                8000 -> 8;
                _ -> -2
            end;
        }
        fn main() -> i64 {
            sentinel: i64 = -2401053088876216594;
            acc: i64 = 0;
            i: i64 = 0;
            while i < 200 {
                acc = acc + lookup(sentinel),
                i = i + 1
            }
            return acc;
        }
        "#,
    );
    assert_eq!(reply, Some(Value::I64(-400)));
}

#[test]
fn p1_actor_ctor_preserves_short_circuit_order() {
    let (reply, _) = run_program(
        r#"
        actor Worker(x: i64) {
            state { v: i64 = x; }
            on Get() -> i64 { return state.v; }
        }
        async fn check(flag: bool) -> bool {
            return flag andalso (begin
                w = await spawn(Worker(1 / 0));
                await call(w, Worker::Get()) == 0
            end);
        }
        async fn main() -> i64 {
            if await check(false) -> begin return 1; end end;
            return 42;
        }
        "#,
    );
    assert_eq!(reply, Some(Value::I64(42)));
}

#[test]
fn p2_map_dynamic_key_expression_rejected() {
    let dynamic_case = r#"
        fn key() -> i64 { return 1; }
        fn main() -> i64 {
            m: Map<i64, i64> = #{1 => 77};
            return case m of
                #{(key()) := v} -> v;
                _ -> 0
            end;
        }
    "#;
    assert!(
        celc_parser::parse(dynamic_case).is_err(),
        "dynamic call expression in Map case pattern key must be rejected"
    );
    let dynamic_multi_col = r#"
        key(): i64 -> 1.
        choose(#{(key()) := v}: Map<i64, i64>, true: bool): i64 -> v;
        choose(_: Map<i64, i64>, _: bool): i64 -> 0.
        main(): i64 -> choose(#{1 => 42}, true).
    "#;
    assert!(
        celc_parser::parse(dynamic_multi_col).is_err(),
        "dynamic call expression in multi-column Map pattern key must be rejected"
    );
    // Bound variable and literal keys remain supported in both case and multi-column heads.
    let (reply, _) = run_program(
        r#"
        const KEY: i64 = 1;
        choose(#{KEY := v}: Map<i64, i64>, true: bool): i64 -> v;
        choose(_: Map<i64, i64>, _: bool): i64 -> 0.
        fn main() -> i64 {
            k: i64 = 1;
            m: Map<i64, i64> = #{1 => 77};
            r1 = case m of
                #{k := v} -> v;
                _ -> 0
            end;
            r2 = choose(m, true);
            return r1 + r2;
        }
        "#,
    );
    assert_eq!(reply, Some(Value::I64(154)));
}

#[test]
fn p2_exhaustive_fixed_array_64_and_70_elements() {
    let (reply, _) = run_program(
        r#"
        fn check64(a: Array<i64, 64>) -> i64 {
            return case a of
                [x | _] -> x
            end;
        }
        fn check70(a: Array<i64, 70>) -> i64 {
            return case a of
                [x | _] -> x
            end;
        }
        fn main() -> i64 {
            a64: Array<i64, 64> = [10; 64];
            a70: Array<i64, 70> = [20; 70];
            return check64(a64) + check70(a70);
        }
        "#,
    );
    assert_eq!(reply, Some(Value::I64(30)));
}

#[test]
fn lifted_generic_function_over_eight_type_params() {
    let (reply, _) = run_program(
        r#"
        fn pick_last<A, B, C, D, E, F, G, H, I, J>(
            a: A, b: B, c: C, d: D, e: E, f: F, g: G, h: H, i: I, j: J
        ) -> J {
            return j;
        }
        fn main() -> i64 {
            return pick_last(1, 2, 3, 4, 5, 6, 7, 8, 9, 100);
        }
        "#,
    );
    assert_eq!(reply, Some(Value::I64(100)));
}

#[test]
fn p1_multi_col_variant_payload_head() {
    let (reply, _) = run_program(
        r#"
        choose(Some(n): Option<i64>, true: bool): i64 -> n;
        choose(Some(_): Option<i64>, false: bool): i64 -> -1;
        choose(_: Option<i64>, _: bool): i64 -> 0.
        main(): i64 -> choose(Some(42), true) + choose(None, true) + choose(Some(5), false) + 1.
        "#,
    );
    assert_eq!(reply, Some(Value::I64(42)));
}

#[test]
fn p2_const_bool_short_circuit_and_generic_array_33() {
    let (reply, _) = run_program(
        r#"
        const A: bool = false andalso (1 / 0 == 0);
        const B: bool = true orelse (1 / 0 == 0);
        fn first<T>(xs: Array<T, 33>) -> T {
            return xs[0];
        }
        fn main() -> i64 {
            v = first([42; 33]);
            if (not A) andalso B -> return v end
            return 0;
        }
        "#,
    );
    assert_eq!(reply, Some(Value::I64(42)));
    // RHS type error must still be rejected even when LHS short-circuits.
    assert!(
        celc_parser::parse("const BAD: bool = false andalso 123; fn main() -> i64 { return 0; }").is_err(),
        "const short-circuit must still reject non-bool RHS"
    );
}

#[test]
fn p2_fn_ref_overload_resolution_by_expected_type() {
    let (reply, _) = run_program(
        r#"
        f(x: i64): i64 -> x + 1.
        f(x: i64, y: i64): i64 -> x + y.
        apply2(cb: Fn<i64, i64, i64>, a: i64, b: i64): i64 -> cb(a, b).
        main(): i64 ->
            g: Fn<i64, i64, i64> = fn_ref(f),
            h: Fn<i64, i64> = fn_ref(f),
            c: Fn<i64, i64> = fn_ref(f, 10),
            g(3, 4) * 100000 + h(10) * 1000 + c(5) * 10 + apply2(fn_ref(f), 3, 4).
        "#,
    );
    assert_eq!(reply, Some(Value::I64(711157)));

    // Ambiguous overloaded fn_ref without expected Fn<...> type must fail clearly.
    let parsed = celc_parser::parse(
        r#"
        f(x: i64): i64 -> x + 1.
        f(x: i64, y: i64): i64 -> x + y.
        main(): i64 -> g = fn_ref(f), g(3, 4).
        "#,
    )
    .expect("ambiguous fn_ref program parses");
    let err = celc_async_mir::callables::prepare_synchronous(&parsed)
        .expect_err("ambiguous overloaded fn_ref must be rejected");
    assert!(
        err.0.to_lowercase().contains("ambiguous"),
        "expected ambiguity diagnostic, got: {}",
        err.0
    );
}

#[test]
fn p2_or_pattern_binding_unification_and_single_guard() {
    // Same-typed or-pattern bindings succeed.
    let (reply, _) = run_program(
        r#"
        main(): i64 ->
            r: Result<i64, i64> = Err(42),
            case r of
                Ok(v) | Err(v) -> v
            end.
        "#,
    );
    assert_eq!(reply, Some(Value::I64(42)));

    // Overlapping or-pattern ranges with side-effecting guard execute the guard at most once.
    let (reply, stdout) = run_program(
        r#"
        tick(): bool -> print("t"), false.
        main(): i64 ->
            case 2 of
                1..=3 | 2..=4 when tick() -> 1;
                _ -> 2
            end.
        "#,
    );
    assert_eq!(reply, Some(Value::I64(2)));
    assert_eq!(stdout, "t");

    // Mismatched binding types across or-pattern alternatives must be rejected at type-check time.
    let parsed = celc_parser::parse(
        r#"
        main(): bool ->
            r: Result<i64, bool> = Err(false),
            case r of
                Ok(v) | Err(v) -> v =:= v
            end.
        "#,
    )
    .expect("mismatched or-pattern parses");
    let hir_err = celc_hir::check(&parsed);
    assert!(
        !hir_err.is_empty(),
        "mismatched binding types in or-pattern must fail HIR type checking"
    );
}
