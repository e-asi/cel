use super::{evaluate, evaluate_project, Execution, Mode, Options};
use crate::shell::{Config, Session};
use celc_mir::sum_layout::{Value, ValueShape, NarrowInt};

fn run(source: &str) -> Execution {
    evaluate(source, Mode::Program, Options::default()).unwrap()
}

#[test]
fn std_math_handles_signed_minima_and_positive_zero() {
    for (kind, min) in [("i8", "-127 - 1"), ("i16", "-32767 - 1"),
        ("i32", "-2147483647 - 1"), ("i64", "-9223372036854775807 - 1"),
        ("i128", "-170141183460469231731687303715884105727 - 1")] {
        let source = format!("main(): bool -> x: {kind} = {min}, y: {kind} = -1,
            (std_math:gcd(x, 2) == 2) andalso (std_math:gcd(y, x) == 1).");
        assert_eq!(run(&source).outcome.reply, Some(Value::Bool(true)), "{kind}");
    }
    assert_eq!(run("main(): bool ->
        (1.0 / std_math:abs_f32(-0.0) > 0.0) andalso
        (1.0 / std_math:abs_f64(-0.0) > 0.0).").outcome.reply, Some(Value::Bool(true)));
}

#[test]
fn term_access_distinguishes_missing_elements_and_wrong_types() {
    for (ctor, push) in [("empty_list", "push"), ("empty_tuple", "tuple_push")] {
        let source = format!("main(): Result<bool,String> ->
            xs = std_term:{push}(std_term:{ctor}(), std_term:int(42))?,
            count = std_term:size(clone(xs)) ?? 0,
            item = std_term:at(clone(xs), 0)?,
            missing = std_term:at(xs, 1)?,
            found = case item of Some(t) -> std_term:as_int(t) ?? 0; None -> 0 end,
            Ok((count == 1) andalso (found == 42) andalso std_option:is_none(missing)).");
        assert_eq!(run(&source).outcome.reply, Some(Value::Ok(Box::new(Value::Bool(true)))));
    }
    assert_eq!(run("main(): bool -> std_result:is_err(std_term:at(std_term:nil(), 0)).").outcome.reply, Some(Value::Bool(true)));
    assert_eq!(run("main(): Result<bool,String> ->
        m = std_term:put(std_term:empty_map(), 'x', std_term:nil())?,
        count = std_term:size(m) ?? 0,
        Ok((count == 1) andalso std_option:is_none(std_term:size(std_term:int(42))))."
    ).outcome.reply, Some(Value::Ok(Box::new(Value::Bool(true)))));
}

#[test]
fn standalone_config_and_http_modules_wrap_their_builtins() {
    let source = r#"main(): Result<bool,String> ->
        cfg = std_config:parse("port=42")?,
        port = std_config:integer(clone(cfg), "port", 0)?,
        bad = std_config:integer(std_config:set(cfg, "port", "wrong")?, "port", 0),
        req = std_http:parse_request(std_http:build_request("POST", "/api?x=1", "example.test", std_json:parse("{}")?, <<7, 8>>)?)?,
        host = std_http:header(req, "host") ?? "",
        Ok((port == 42) andalso std_result:is_err(bad) andalso string:eq(host, "example.test"))."#;
    assert_eq!(run(source).outcome.reply, Some(Value::Ok(Box::new(Value::Bool(true)))));
    let mut shell = Session::new(Config::default()).unwrap();
    shell.load_module("std.config").unwrap();
    shell.load_module("std.http").unwrap();
    let out = shell.submit(r#"std.http.chunk_size(std::text::encode_utf8("a"))"#).unwrap();
    assert_eq!(out.outcome.reply, Some(Value::Ok(Box::new(Value::U64(10)))));
}

#[test]
fn std_binary_uses_zero_based_offsets_and_checked_slices() {
    let result = run(r#"main(): Result<bool, String> ->
        bytes = std_binary:from_hex("00ff01")?,
        a = std_binary:at(clone(bytes), 1),
        b = std_binary:at(clone(bytes), 3),
        item = std_binary:slice(clone(bytes), 1, 3),
        empty = std_binary:slice(clone(bytes), 3, 3),
        invalid = std_binary:slice(bytes, 2, 1),
        found = case a of Some(255) -> true; _ -> false end,
        sliced = case item of Some(<<255,1>>) -> true; _ -> false end,
        empty_slice = case empty of Some(<<>>) -> true; _ -> false end,
        Ok(found andalso std_option:is_none(b) andalso sliced andalso empty_slice andalso std_option:is_none(invalid))."#);
    assert_eq!(result.outcome.reply, Some(Value::Ok(Box::new(Value::Bool(true)))));
}

#[test]
fn remainder_assignment_uses_remainder_faults_and_keeps_failed_shell_bindings() {
    use cel_nested_vm::{Fault, eval::Error};
    for source in [
        include_str!("../../../examples/native-checks/guards/remainder-assignment-zero.cer"),
        include_str!("../../../examples/native-checks/guards/remainder-assignment-overflow.cer"),
    ] {
        assert_eq!(run(source).outcome.error, Some(Error::Runtime(Fault::Arithmetic)));
    }
    let mut shell = Session::new(Config::default()).unwrap();
    shell.submit("numbers: [u64; 1] = [42];").unwrap();
    assert!(shell.submit("numbers[0] %= false;").is_err());
    let failed = shell.submit("numbers[0] %= 0;").unwrap();
    assert_eq!(failed.outcome.error, Some(Error::Runtime(Fault::Arithmetic)));
    assert_eq!(shell.submit("numbers[0]").unwrap().outcome.reply, Some(Value::U64(42)));
}

#[test]
fn list_patterns_require_bundled_list_and_exhaustive_arms() {
    let mut shell = Session::new(Config::default()).unwrap();
    shell.load_module("std.list").unwrap();
    shell.submit("empty: List<u64> = std.list.new();").unwrap();

    for (source, code) in [
        ("case clone(empty) of [] -> 0 end", "NonExhaustiveMatch"),
        ("case clone(empty) of [] -> 0; [] -> 1; _ -> 2 end", "E_PARSE"),
    ] {
        let diagnostics = shell.submit(source).err().unwrap_or_else(|| panic!("accepted {source}"));
        assert!(diagnostics.iter().any(|diagnostic| diagnostic.code == code), "{diagnostics:?}");
    }

    let result = shell.submit("array: [u64; 0] = []; len(array)").unwrap();
    assert_eq!(result.outcome.reply, Some(Value::U64(0)));
    let result = shell.submit("case clone(empty) of [_ | _] -> 1; _ -> 42 end").unwrap();
    assert_eq!(result.outcome.reply, Some(Value::I64(42)));
}

#[test]
fn list_literals_keep_array_defaults_and_reject_invalid_tails() {
    let mut shell = Session::new(Config::default()).unwrap();
    shell.load_module("std.list").unwrap();
    shell.submit("array = [1, 2];").unwrap();
    for source in [
        "bad: List<u8> = [1, 256];",
        "bad: List<i64> = [1, true];",
        "bad: [i64; 2] = [1 | [2]];",
        "bad = [1 | clone(array)];",
        "bad = [1 | 2];",
    ] {
        assert!(shell.submit(source).is_err(), "accepted {source}");
    }
    let result = shell.submit("array[1]").unwrap();
    assert_eq!(result.outcome.reply, Some(Value::I64(2)));
}

#[test]
fn list_prefix_patterns_cover_all_lengths() {
    let mut shell = Session::new(Config::default()).unwrap();
    shell.load_module("std.list").unwrap();
    for source in [
        "case [1, 2] of [] -> 0; [a, b | _] -> a + b end",
        "case [1, 2] of [a | _] -> a; [b, c] -> b + c; _ -> 0 end",
        "case [1, 2] of [a, b | b] -> a; _ -> 0 end",
    ] {
        assert!(shell.submit(source).is_err(), "accepted {source}");
    }

    let execution = shell.submit("case [1, 2, 3] of [a, b] -> a + b; _ -> 42 end").unwrap();
    assert_eq!(execution.outcome.reply, Some(Value::I64(42)));
}

#[test]
fn list_literal_patterns_use_scalar_pattern_types_and_detect_unreachable_arms() {
    let mut shell = Session::new(Config::default()).unwrap();
    shell.load_module("std.list").unwrap();
    shell.submit("bytes: List<u8> = [1, 2];").unwrap();
    for source in [
        "case clone(bytes) of [-1, _] -> 0; _ -> 1 end",
        "case clone(bytes) of [256, _] -> 0; _ -> 1 end",
        "case clone(bytes) of ['ready' | _] -> 0; _ -> 1 end",
        "case clone(bytes) of [1, a] -> a; [1, b] -> b; _ -> 0 end",
        "case clone(bytes) of [] -> 0; [1 | _] -> 1 end",
    ] {
        assert!(shell.submit(source).is_err(), "accepted {source}");
    }
    let execution = shell.submit(
        "case [18446744073709551615] of [18446744073709551615] -> 42; _ -> 0 end"
    ).unwrap();
    assert_eq!(execution.outcome.reply, Some(Value::I64(42)));
}

#[test]
fn nested_bracket_patterns_follow_types_and_scope_bindings_to_the_selected_branch() {
    let mut shell = Session::new(Config::default()).unwrap();
    shell.load_module("std.list").unwrap();
    shell.submit("arrays: List<[i64; 2]> = [[1, 2]];").unwrap();
    for source in [
        "case [[1, 2]] of [[1, x] | x] -> x; _ -> 0 end",
        "case [[1, 2]] of [[1, x]] -> x; _ -> x end",
        "case [[1, 2]] of [[1, x] | _] -> x; [[1, y] | _] -> y; _ -> 0 end",
        "case [[1, 2]] of [[1, x]] -> x end",
    ] {
        assert!(shell.submit(source).is_err(), "accepted {source}");
    }
    let execution = shell.submit(
        "case [[2], [1, 42]] of [[1, b] | _] -> b; [[2], [1, b]] -> b; _ -> 0 end"
    ).unwrap();
    assert_eq!(execution.outcome.reply, Some(Value::I64(42)));
    let nested = shell.submit("case clone(arrays) of [[1, b] | _] -> b; _ -> 0 end").unwrap();
    assert_eq!(nested.outcome.reply, Some(Value::I64(2)));
}

#[test]
fn bracket_patterns_match_arrays_vecs_and_slices_without_list_modules() {
    let execution = run(r#"
        fn sum(xs: [u64; 2]) -> u64 { case xs of [a, b] -> a + b end }
        fn main() -> u64 {
            []: [u64; 0] = [];
            xs: [u64; 2] = [20, 22];
            [head | rest] = xs;
            assert(rest[0] == 22);
            [from_slice | empty_slice] = rest;
            [] = empty_slice;
            vec: Vec<u64> = vec_from(xs);
            [from_vec | remaining] = clone(vec);
            vec_push(remaining, 1);
            assert(len(remaining) == 2);
            assert(from_vec == head);
            [a, b] = vec;
            assert(a + b == head + from_slice);
            sum(xs)
        }
    "#);
    assert_eq!(execution.outcome.reply, Some(Value::U64(42)), "{:?}", execution.outcome.error);
    let mut shell = Session::new(Config::default()).unwrap();
    for source in [
        "case [10, 32] of [a, b] -> a + b end",
        "case Some([10, 32]) of Some([a, b]) -> a + b; None -> 0 end",
        "case [42] of [0, x] -> x; [x] -> x end",
        "case vec_from([42]) of [] -> 0; [head | _] -> head end",
        "case vec_from([2, 3]) of [a, a] -> 0; [_, _] -> 42; _ -> 0 end",
        "case [1, 2, 42][1..] of [1, x] -> x; [2 | rest] -> rest[0]; _ -> 0 end",
        "case [[1, 20], [2, 22]] of [[1, a], [2, b]] -> a + b; _ -> 0 end",
    ] {
        let result = shell.submit(source).unwrap_or_else(|error| panic!("{source}: {error:?}"));
        assert_eq!(result.outcome.reply, Some(Value::I64(42)), "{source}: {:?}", result.outcome.error);
    }
    shell.submit("owned: Vec<String> = vec_new(); vec_push(owned, \"ready\"); vec_push(owned, \"tail\");").unwrap();
    let result = shell.submit(r#"["ready" | rest] = clone(owned); [word] = clone(rest); word"#).unwrap();
    assert_eq!(result.outcome.reply, Some(Value::Text("tail".into())));
    assert_eq!(shell.bindings().iter().map(|(name, _)| *name).collect::<Vec<_>>(), ["owned", "rest", "word"]);
    let failed = shell.submit("[word, pending] = clone(rest)").unwrap();
    assert!(failed.outcome.error.is_some());
    assert_eq!(shell.bindings().iter().map(|(name, _)| *name).collect::<Vec<_>>(), ["owned", "rest", "word"]);
    for source in [
        "case vec_from([1, 2]) of [a, b] -> a + b end",
        "case Some(vec_from([1, 2])) of Some([a, b]) -> a + b; None -> 0 end",
        "case [1, 2][..] of [a, b] -> a + b end",
        "case [1, 2] of [a] -> a end",
        "case <<42>> of [a] -> a; _ -> 0 end",
    ] {
        assert!(shell.submit(source).is_err(), "accepted {source}");
    }
}

#[test]
fn bracket_patterns_use_typed_sequences_with_std_list_and_after_await() {
    let mut shell = Session::new(Config::default()).unwrap();
    shell.load_module("std.list").unwrap();
    shell.submit("xs: {Option<[i64; 2]>, List<i64>} = {Some([20, 22]), [42]};").unwrap();
    let result = shell.submit("case clone(xs) of {Some([a, b]), [sum]} -> a + b == sum; _ -> false end").unwrap();
    assert_eq!(result.outcome.reply, Some(Value::Bool(true)));
    let result = shell.submit("[first, last]: [i64; 2] = [20, 22]; first + last").unwrap();
    assert_eq!(result.outcome.reply, Some(Value::I64(42)));

    let execution = run(r#"
        async fn input() -> Vec<u64> {
            std::time::sleep_ms(0);
            data: Vec<u64> = vec_from([20, 22]);
            data
        }
        async fn main() -> u64 {
            [head | rest] = await input();
            case rest of [last] -> head + last; _ -> 0 end
        }
    "#);
    assert_eq!(execution.outcome.reply, Some(Value::U64(42)), "{:?}", execution.outcome.error);
}

#[test]
fn list_tail_patterns_normalize_lengths_reachability_and_bindings() {
    let mut shell = Session::new(Config::default()).unwrap();
    shell.load_module("std.list").unwrap();
    for source in [
        "case [1, 2] of [a | [b]] -> a + b; [c, d] -> c + d; _ -> 0 end",
        "case [1, 2] of [a | [1]] -> a; [b, 1] -> b; _ -> 0 end",
        "case [1] of [] -> 0; [a | []] -> a end",
        "case [1, 2] of [a | [b]] -> a + b; _ -> b end",
    ] {
        assert!(shell.submit(source).is_err(), "accepted {source}");
    }
    let execution = shell.submit(
        "case [20, 22] of [] -> 0; [a | []] -> a; [a | [b | _]] -> a + b end"
    ).unwrap();
    assert_eq!(execution.outcome.reply, Some(Value::I64(42)));
}

#[test]
fn repeated_bindings_compare_lists_across_heads_and_tails() {
    let mut shell = Session::new(Config::default()).unwrap();
    shell.load_module("std.list").unwrap();
    shell.submit("struct Point { x: i64, y: i64 }").unwrap();
    for source in [
        "case [42, 42] of [a, a] -> a; _ -> 0 end",
        "case [1, 2] of [a | [a]] -> 0; [_, _] -> 42; _ -> 0 end",
        "case [42, 42] of [a | [a]] -> a; _ -> 0 end",
        "case [[20, 3], [22, 3]] of [[a | t], [b | t]] -> a + b; _ -> 0 end",
        "case [[1, 2], [1, 3]] of [row, row] -> 0; _ -> 42 end",
        "case [[1, 2], [1, 2]] of [row, row] -> 42; _ -> 0 end",
        "case [1, 42, 1] of [_, a, a] -> 0; [a, b, a] -> b; _ -> 0 end",
        "case [Point {x: 1, y: 21}, Point {x: 2, y: 21}] of
            [Point {x: a, y: b}, Point {x: a, y: c}] -> a + b + c;
            [Point {y: a, x: b}, Point {y: a, x: c}] -> a + a;
            _ -> 0 end",
    ] {
        let result = shell.submit(source).unwrap_or_else(|error| panic!("{source}: {error:?}"));
        assert_eq!(result.outcome.reply, Some(Value::I64(42)), "{source}");
    }
    for source in [
        "case [1, 2] of [a | a] -> 1; _ -> 0 end",
        "case [1, 2] of [a, a] -> a; _ -> a end",
        "case [1, 2] of [a, a] -> a; [b, b] -> b; _ -> 0 end",
    ] {
        assert!(shell.submit(source).is_err(), "accepted {source}");
    }
}

#[test]
fn structural_patterns_work_without_standard_modules() {
    let program = run("
        struct Point { x: i64, y: i64 }
        fn main() -> i64 {
            value = {Point { x: 42, y: 0 }, #{'reading' => 42, 'ignored' => 1}};
            case value of
                {Point { x: n }, #{'reading' := n}} -> n;
                _ -> 0
            end
        }
    ");
    assert_eq!(program.outcome.reply, Some(Value::I64(42)));

    let mut shell = Session::new(Config::default()).unwrap();
    shell.submit("struct Point { x: i64, y: i64 }").unwrap();
    shell.submit("struct Other { x: i64, y: i64 }").unwrap();
    for source in [
        "case Point { x: 20, y: 22 } of Point {x, y} -> x + y end",
        "case Point { x: 42, y: 0 } of Point {x: n, y: n} -> 0; Point {x} -> x end",
        "case {1, {20, 22}} of {1, {a, b}} -> a + b; _ -> 0 end",
        "case #{'status' => 1, 'n' => 42} of #{'missing' := _} -> 0; #{'n' := n} -> n; #{} -> 0 end",
        "case #{'n' => 1} of #{'n' := 0} -> 0; #{} -> 42 end",
        "case {#{'a' => 1, 'b' => 2}, #{'b' => 2, 'a' => 1}} of {m, m} -> 42; _ -> 0 end",
        "case {#{'a' => 1, 'b' => 2}, #{'b' => 2, 'c' => 1}} of {m, m} -> 0; _ -> 42 end",
    ] {
        let result = shell.submit(source).unwrap_or_else(|error| panic!("{source}: {error:?}"));
        assert_eq!(result.outcome.reply, Some(Value::I64(42)), "{source}");
    }
    for source in [
        "case {1, 2} of {a} -> a; _ -> 0 end",
        "case {1, true} of {a, a} -> 1; _ -> 0 end",
        "case Point {x: 1, y: 2} of Other {x: _} -> 1; _ -> 0 end",
        "case Point {x: 1, y: 2} of Point {missing: _} -> 1; _ -> 0 end",
        "case #{'n' => 1} of #{1 := _} -> 0; _ -> 1 end",
    ] {
        assert!(shell.submit(source).is_err(), "accepted {source}");
    }
}

#[test]
fn narrow_integer_widths_and_checked_arithmetic() {
    for (kind, low, high) in [
        (NarrowInt::I8, "-128", "127"),
        (NarrowInt::U8, "0", "255"),
        (NarrowInt::I16, "-32768", "32767"),
        (NarrowInt::U16, "0", "65535"),
        (NarrowInt::I32, "-2147483648", "2147483647"),
        (NarrowInt::U32, "0", "4294967295"),
    ] {
        let name = kind.name();
        let limits = run(&format!(
            "fn main() -> {{{name}, {name}}} {{ low: {name} = {low}; {{low, {high}}} }}"
        ));
        let Some(ValueShape::Struct { fields, .. }) = limits.result_type else { panic!("expected tuple") };
        let shape = &fields[0].1;
        assert_eq!(shape, &ValueShape::Narrow(kind));
        assert_eq!(shape.layout().unwrap().size, (kind.bits() / 8) as usize);
        let value = if kind.signed() {
            Value::I64(low.parse().unwrap())
        } else {
            Value::U64(low.parse().unwrap())
        };
        assert_eq!(shape.decode(&shape.encode(&value).unwrap()).unwrap(), value);
        assert!(limits.outcome.error.is_none(), "{name}");

        let result = run(&format!("fn main() -> {name} {{ x: {name} = {high}; x + 1 }}"));
        assert!(result.outcome.error.is_some(), "{name} overflow");
        assert!(evaluate(&format!("fn main() -> {name} {{ 4294967296 }}"),
            Mode::Program, Options::default()).is_err(), "{name} literal range");
    }
    let result = run("fn main()->i8 { x:i8=-128; case x of -128 -> 42; _ -> 0 end }");
    assert_eq!(result.outcome.reply, Some(Value::I64(42)));
}

#[test]
fn erlang_bitwise_operators_run_in_files_and_shell() {
    let result = run(r#"
        const HIGH: u64 = 1 bsl 63;
        mask(n: u64): u64 -> (n bsr 63) bor (42 band 62) bxor 1.
        main(): u64 -> mask(HIGH).
    "#);
    assert_eq!(result.outcome.reply, Some(Value::U64(42)), "{:?}", result.outcome.error);

    let mut shell = Session::new(Config::default()).unwrap();
    shell.submit("flags: u16 = 0b1010;").unwrap();
    for (source, expected) in [
        ("flags band 6", Value::U64(2)),
        ("flags bor 5", Value::U64(15)),
        ("flags bxor 3", Value::U64(9)),
        ("flags bsl 2", Value::U64(40)),
        ("flags bsr 2", Value::U64(2)),
        ("2 + 6 band 3 bsl 2", Value::I64(16)),
        ("x: i8 = 1 bsl 7; x bsr 7", Value::I64(-1)),
        ("y: u8 = 255 bsl 1; y", Value::U64(254)),
        ("case <<1 bsl 3, 10 bxor 3>> of <<8, n>> -> n; _ -> 0 end", Value::U64(9)),
    ] {
        let outcome = shell.submit(source).unwrap().outcome;
        assert_eq!(outcome.reply, Some(expected), "{source}: {:?}", outcome.error);
    }
    for source in ["true band false", "1.5 bsl 2", "band = 1", "1 << 2", "1 ^ 2"] {
        assert!(shell.submit(source).is_err(), "accepted {source}");
    }
    for source in ["flags bsl 16", "1 bsr -1", "1 bsl 64"] {
        let outcome = shell.submit(source).unwrap().outcome;
        assert!(outcome.error.is_some(), "accepted out-of-range shift {source}");
    }
    let wide = run("const TOP: u128 = 1 bsl 127; main(): u128 -> TOP bsr 127.");
    assert_eq!(wide.outcome.reply, Some(Value::Wide(celc_mir::sum_layout::WideValue::U128(1))));
    let suspended = run("main(): i64 -> std::time::sleep_ms(1), (5 bsl 3) bor 2.");
    assert_eq!(suspended.outcome.reply, Some(Value::I64(42)), "{:?}", suspended.outcome.error);
}

#[test]
fn erlang_boolean_operators_short_circuit_in_files_and_shell() {
    let file = run(r#"
        fn hazard() -> bool { print("hazard"); return 1 / 0 == 0; }
        main(): bool ->
            false andalso hazard() orelse (not false orelse hazard()).
    "#);
    assert_eq!(file.outcome.reply, Some(Value::Bool(true)), "{:?}", file.outcome.error);
    assert!(file.outcome.output.is_empty());

    let mut shell = Session::new(Config::default()).unwrap();
    for (source, value) in [
        ("false andalso (1 / 0 == 0)", false),
        ("true orelse (1 / 0 == 0)", true),
        ("true orelse false andalso false", true),
        ("not true andalso false", false),
        ("false orelse not false", true),
        ("[true orelse false][0]", true),
    ] {
        let outcome = shell.submit(source).unwrap().outcome;
        assert_eq!(outcome.reply, Some(Value::Bool(value)), "{source}: {:?}", outcome.error);
    }
    assert_eq!(shell.submit("len([n || n <- [1, 2, 3], n == 1 orelse n == 3])")
        .unwrap().outcome.reply, Some(Value::U64(2)));
    for source in ["true && false", "true || false", "!false", "not 0"] {
        assert!(shell.submit(source).is_err(), "accepted {source}");
    }
}

#[test]
fn direct_tail_recursion_reuses_the_frame_and_keeps_call_argument_order() {
    use cel_nested_vm::eval::Error;
    let source = r#"
        walk(n: u64, left: u64, right: u64): u64 ->
            case n of 0 -> left; _ -> walk(n - 1, right, left) end.
        main(): u64 -> walk(100001, 7, 42).
    "#;
    let options = Options { max_depth: 2, ..Options::default() };
    let execution = evaluate(source, Mode::Program, options.clone()).unwrap();
    assert_eq!(execution.outcome.reply, Some(Value::U64(42)), "{:?}", execution.outcome.error);
    assert_eq!(execution.outcome.stats.max_depth, 2);
    let short = evaluate(&source.replace("100001", "11"), Mode::Program, options.clone()).unwrap();
    assert_eq!(execution.outcome.stats.peak_memory_bytes, short.outcome.stats.peak_memory_bytes);

    let non_tail = evaluate(r#"
        count(n: u64): u64 -> if n == 0 -> 0; _ -> 1 + count(n - 1) end.
        main(): u64 -> count(10).
    "#, Mode::Program, options.clone()).unwrap();
    assert_eq!(non_tail.outcome.error, Some(Error::DepthExceeded));

    let void = evaluate(r#"
        countdown(n: u64) -> if n > 0 -> countdown(n - 1) end.
        main() -> countdown(100000).
    "#, Mode::Program, options.clone()).unwrap();
    assert!(void.outcome.error.is_none(), "{:?}", void.outcome.error);
    assert_eq!(void.outcome.stats.max_depth, 2);

    let mut shell = Session::new(Config { options, ..Config::default() }).unwrap();
    shell.submit("sum(n: u64, total: u64): u64 -> if n == 0 -> total; _ -> sum(n - 1, total + n) end.").unwrap();
    let outcome = shell.submit("sum(100000, 0)").unwrap().outcome;
    assert_eq!(outcome.reply, Some(Value::U64(5_000_050_000)), "{:?}", outcome.error);
    assert_eq!(outcome.stats.max_depth, 2);
}

#[test]
fn mutual_tail_calls_reuse_the_frame_in_vm_and_shell(){
    use cel_nested_vm::eval::Error;
    let source=include_str!("../../../tests/integration/mutual-tail.cer");
    let options=Options{max_depth:2,..Options::default()};
    let result=evaluate(source,Mode::Program,options.clone()).unwrap().outcome;
    assert_eq!(result.reply,Some(Value::U64(42)),"{:?}",result.error);
    assert_eq!(result.output,b"42");
    assert_eq!(result.stats.max_depth,2);
    let other_entry=evaluate(&source.replace("walk(50001, 7, 42)","rotate(50001, 7, 42, true)"),
        Mode::Program,options.clone()).unwrap().outcome;
    assert_eq!(other_entry.reply,Some(Value::U64(42)),"{:?}",other_entry.error);

    let mut shell=Session::new(Config{options:options.clone(),..Config::default()}).unwrap();
    shell.submit(source).unwrap();
    let result=shell.submit("walk(50001, 7, 42)").unwrap().outcome;
    assert_eq!(result.reply,Some(Value::U64(42)),"{:?}",result.error);
    assert_eq!(result.stats.max_depth,2);

    let ordinary=r#"
        first(n: u64): u64 -> if n == 0 -> 0; _ -> second(n - 1) end.
        second(n: u64): u64 -> if n == 0 -> 0; _ -> 1 + first(n - 1) end.
        main(): u64 -> first(1024).
    "#;
    let result=evaluate(ordinary,Mode::Program,options.clone()).unwrap().outcome;
    assert_eq!(result.error,Some(Error::DepthExceeded));
    let mut shell=Session::new(Config{options,..Config::default()}).unwrap();
    shell.submit(ordinary).unwrap();
    assert_eq!(shell.submit("first(1024)").unwrap().outcome.error,Some(Error::DepthExceeded));
}

#[test]
fn bit_not_preserves_integer_width_across_files_and_shell() {
    use celc_mir::sum_layout::WideValue;

    let file = run(r#"
        const MASK: u8 = bnot 1;
        main(): u8 ->
            input: u8 = bnot 0,
            std::time::sleep_ms(1),
            bnot (input bxor MASK).
    "#);
    assert_eq!(file.result_type, Some(ValueShape::Narrow(NarrowInt::U8)));
    assert_eq!(file.outcome.reply, Some(Value::U64(254)), "{:?}", file.outcome.error);

    let mut shell = Session::new(Config::default()).unwrap();
    for (kind, expected) in [
        ("u8", Value::U64(u8::MAX.into())),
        ("u16", Value::U64(u16::MAX.into())),
        ("u32", Value::U64(u32::MAX.into())),
        ("u64", Value::U64(u64::MAX)),
        ("u128", Value::Wide(WideValue::U128(u128::MAX))),
        ("i8", Value::I64(-1)), ("i16", Value::I64(-1)),
        ("i32", Value::I64(-1)), ("i64", Value::I64(-1)),
        ("i128", Value::Wide(WideValue::I128(-1))),
    ] {
        shell.submit(&format!("{kind}zero: {kind} = 0;")).unwrap();
        let outcome = shell.submit(&format!("bnot {kind}zero")).unwrap().outcome;
        assert_eq!(outcome.reply, Some(expected), "{kind}: {:?}", outcome.error);
    }
    for (source, expected) in [
        ("bnot 1 band 7", Value::I64(6)),
        ("bnot bnot -42", Value::I64(-42)),
        ("mask: u64 = bnot (0); mask", Value::U64(u64::MAX)),
        ("signed: i8 = bnot -128; signed", Value::I64(127)),
    ] {
        let outcome = shell.submit(source).unwrap().outcome;
        assert_eq!(outcome.reply, Some(expected), "{source}: {:?}", outcome.error);
    }
    for source in ["bnot true", "bnot 1.5", "bnot 'flag'", "bnot = 1", "const FLAG = bnot true;"] {
        assert!(shell.submit(source).is_err(), "accepted {source}");
    }
}

#[test]
fn constants_and_nested_tuple_bindings_survive_suspension() {
    let result = run(r#"
        const BASE: u16 = 40;
        const ANSWER: u16 = BASE + 2;
        fn packet() -> {u16, {String, bool}} { {ANSWER, {"ready", true}} }
        fn main() -> {u16, String} {
            {answer, {label, _}} = packet();
            std::time::sleep_ms(1);
            {answer, label}
        }
    "#);
    assert_eq!(result.outcome.reply, Some(Value::Record(vec![Value::U64(42), Value::Text("ready".into())])));
    let array = run("const COUNT = 1 + 1; fn main()->i64 {xs: [i64; COUNT] = [21, 42]; xs[1]}");
    assert_eq!(array.outcome.reply, Some(Value::I64(42)));
    for source in [
        "const N = 1 / 0; fn main(){}",
        "const N = std::time::sleep_ms(1); fn main(){}",
        "const N = 1; fn main(){ N = 2; }",
        "fn main(){ {a, b} = {1, 2, 3}; }",
    ] {
        assert!(evaluate(source, Mode::Program, Options::default()).is_err(), "{source}");
    }
}

#[test]
fn assignment_declares_once_and_updates_visible_bindings() {
    let execution = run("
        fn adjust(initial: u64) -> u64 {
            initial = initial + 1;
            n: u64 = initial;
            begin n = n + 10; block_local = 0; end
            if true -> n: u64 = n + 10 end
            for step in [1, 2] { loop_local = step; n += 1; }
            {n, other}: {u64, u64} = {n, 7};
            n
        }
        fn main() -> u64 { adjust(19) }
    ");
    assert_eq!(execution.outcome.reply, Some(Value::U64(42)), "{:?}", execution.outcome.error);
    for source in [
        "fn main() { let n = 0; }",
        "fn main() { n = n + 1; }",
        "fn main() { n += 1; }",
        "fn main() { n: u64 = 0; n: bool = true; }",
        "fn main() -> i64 { begin local = 42; end local }",
        "fn main() -> i64 { if true -> local = 42 end local }",
    ] {
        assert!(evaluate(source, Mode::Program, Options::default()).is_err(), "accepted {source}");
    }

    let mut shell = Session::new(Config::default()).unwrap();
    shell.submit("n: u64 = 40").unwrap();
    shell.submit("n = n + 2").unwrap();
    assert!(shell.submit("let old = 0").is_err());
    assert!(shell.submit("n: bool = true").is_err());
    let failure = shell.submit("n = 1; new_name = 2; assert(false);").unwrap();
    assert!(failure.outcome.error.is_some());
    let result = shell.submit("n").unwrap();
    assert_eq!(result.outcome.reply, Some(Value::U64(42)));
    assert_eq!(shell.bindings().iter().map(|(name, _)| *name).collect::<Vec<_>>(), ["n"]);
}

#[test]
fn string_and_char_literal_patterns_work_in_cases_and_assignments() {
    let program = run(r#"
        fn main() -> i64 {
            "ready\0" = "ready\0";
            c'\n' = c'\n';
            {"ready", c'λ', answer} = {"ready", c'λ', 42};
            case "你好\0" of
                "你好" -> 0;
                "你好\0" -> case c'λ' of c'你' -> 0; c'λ' -> answer; _ -> 0 end;
                _ -> 0
            end
        }
    "#);
    assert_eq!(program.outcome.reply, Some(Value::I64(42)), "{:?}", program.outcome.error);

    let mut shell = Session::new(Config::default()).unwrap();
    shell.load_module("std.list").unwrap();
    shell.submit(r#"{"ready", c'你', value} = {"ready", c'你', 42}"#).unwrap();
    for source in [
        r#"case "你好\0" of "你好" -> 0; "你好\0" -> 42; _ -> 0 end"#,
        "case Some(c'😀') of Some(c'λ') -> 0; Some(c'😀') -> 42; _ -> 0 end",
        r#"case ["wait", "ready"] of ["ready", _] -> 0; ["wait", "ready"] -> 42; _ -> 0 end"#,
        "case #{'letter' => c'你'} of #{'letter' := c'你'} -> 42; _ -> 0 end",
    ] {
        let result = shell.submit(source).unwrap_or_else(|error| panic!("{source}: {error:?}"));
        assert_eq!(result.outcome.reply, Some(Value::I64(42)), "{source}: {:?}", result.outcome.error);
    }
    let failed = shell.submit(r#"{"ready", c'你', value, pending} = {"ready", c'λ', 0, 1}"#).unwrap();
    assert!(failed.outcome.error.is_some());
    assert_eq!(shell.bindings().iter().map(|(name, _)| *name).collect::<Vec<_>>(), ["value"]);
    assert_eq!(shell.submit("value").unwrap().outcome.reply, Some(Value::I64(42)));
    for source in [
        r#"case 'ready' of "ready" -> 1; _ -> 0 end"#,
        "case 42 of c'x' -> 1; _ -> 0 end",
        r#"case "ready" of "ready" -> 1; "ready" -> 2; _ -> 0 end"#,
        "case c'x' of c'x' -> 1 end",
    ] {
        assert!(shell.submit(source).is_err(), "accepted {source}");
    }
}

#[test]
fn binary_patterns_guard_bounds_and_bind_prefixes_and_tails() {
    let program = run(r#"
        fn input() -> Binary {
            print("once");
            <<206, 187, 20, 22>>
        }
        fn main() -> u64 {
            result: u64 = case input() of
                <<"λ", a, a>> -> 0;
                <<"λ", a, b, rest/binary>> -> a + b;
                _ -> 0
            end;
            <<20, last, empty/binary>> = <<20, 22>>;
            <<>> = empty;
            assert(last == 22);
            result
        }
    "#);
    assert_eq!(program.outcome.reply, Some(Value::U64(42)), "{:?}", program.outcome.error);
    assert_eq!(program.outcome.output, b"once");
    let mut shell = Session::new(Config::default()).unwrap();
    for source in [
        "case <<1>> of <<1, 2, _/binary>> -> 0; <<_, _/binary>> -> 42; <<>> -> 0 end",
        "case <<1, 2>> of <<x, x>> -> 0; <<_, _>> -> 42; _ -> 0 end",
        "case <<7, 7, 42>> of <<x, x, value>> -> value; _ -> 0 end",
        "case Some(<<42>>) of Some(<<value, _/binary>>) -> value; Some(<<>>) -> 0; None -> 0 end",
        "case {<<20, 3>>, <<22, 3>>} of {<<x, rest/binary>>, <<y, rest/binary>>} -> x + y; _ -> 0 end",
        "case {<<20, 3>>, <<22, 4>>} of {<<x, rest/binary>>, <<y, rest/binary>>} -> x + y; _ -> 42 end",
        r#"case <<206, 187, 42>> of <<"λ", value>> -> value; _ -> 0 end"#,
        "case <<>> of <<whole/binary>> -> if len(whole) == 0 -> 42; _ -> 0 end end",
    ] {
        let result = shell.submit(source).unwrap_or_else(|error| panic!("{source}: {error:?}"));
        assert!(matches!(result.outcome.reply, Some(Value::I64(42) | Value::U64(42))),
            "{source}: {:?}", result.outcome);
    }
    let binding = shell.submit("<<first, rest/binary>> = <<42, 0, 255>>; {first, clone(rest)}").unwrap();
    assert_eq!(binding.outcome.reply, Some(Value::Record(vec![Value::U64(42), Value::Bytes(vec![0, 255].into())])));
    for source in [
        "<<pending, first, _/binary>> = <<1>>",
        "<<first, 255, pending/binary>> = <<0, 2>>",
        "<<first, first, pending/binary>> = <<0, 2>>",
    ] {
        let failure = shell.submit(source).unwrap();
        assert!(failure.outcome.error.is_some(), "{source}");
    }
    assert_eq!(shell.bindings().iter().map(|(name, _)| *name).collect::<Vec<_>>(), ["first", "rest"]);
    assert_eq!(shell.submit("first").unwrap().outcome.reply, Some(Value::U64(42)));
    for source in [
        "case [1] of <<byte, _/binary>> -> byte; _ -> 0 end",
        "case <<0>> of <<0, _/binary>> -> 1 end",
        "case <<0>> of <<byte, byte/binary>> -> 1; _ -> 0 end",
        "case <<1>> of <<_/binary>> -> 1; <<>> -> 0 end",
        "case <<1>> of <<byte>> -> byte; <<1>> -> 1; _ -> 0 end",
    ] {
        assert!(shell.submit(source).is_err(), "accepted {source}");
    }
}

#[test]
fn binary_patterns_work_in_async_code_and_actor_handlers() {
    let async_result = run(r#"
        async fn input() -> Binary { std::time::sleep_ms(0); <<42, 0, 255>> }
        async fn main() -> u64 {
            packet = await input();
            Some(<<head, body/binary>>) = Some(packet);
            case Some(body) of Some(<<0, 255>>) -> head; Some(_) -> 0; None -> 0 end
        }
    "#);
    assert_eq!(async_result.outcome.reply, Some(Value::U64(42)), "{:?}", async_result.outcome.error);
    let actor_result = run(r#"
        actor Decoder {
            on Read(packet: Binary) -> u64 {
                case packet of <<word, word, value>> -> value; _ -> 0 end
            }
        }
        fn main() -> u64 {
            decoder = spawn(Decoder);
            reference = request(decoder, Decoder::Read(<<7, 7, 42>>));
            case receive(reference, Decoder::Read, 1000) of
                Ok(Some(value)) -> value;
                _ -> 0
            end
        }
    "#);
    assert_eq!(actor_result.outcome.reply, Some(Value::U64(42)), "{:?}", actor_result.outcome.error);
}

#[test]
fn case_guards_use_bindings_and_run_only_after_the_pattern_matches() {
    let execution = run(r#"
        fn input() -> [i64; 2] {
            print("input;");
            [-3, 42]
        }
        fn check(label: String, accepted: bool) -> bool {
            print(label);
            accepted
        }
        fn main() -> i64 {
            case input() of
                [0 | _] when check("literal;", true) -> 0;
                [n, n] when check("repeat;", true) -> 0;
                [head | rest] when check("false;", head > 0) -> rest[0];
                [head | rest] when check("true;", head < 0 andalso len(rest) == 1) -> rest[0];
                [_, n] -> n
            end
        }
    "#);
    assert_eq!(execution.outcome.reply, Some(Value::I64(42)), "{:?}", execution.outcome.error);
    assert_eq!(execution.outcome.output, b"input;false;true;");

    let mut shell = Session::new(Config::default()).unwrap();
    shell.submit("struct Point { x: i64 }").unwrap();
    shell.submit("enum Event { Data({i64, i64}) }").unwrap();
    for source in [
        "case true of true when false -> 0; true -> 42; false -> 0 end",
        "case 1 of 1 when false -> 0; 1 when true -> 42; _ -> 0 end",
        "case 'ready' of _ when false -> 0; 'ready' when true -> 42; _ -> 0 end",
        r#"case "ready" of "ready" when false -> 0; "ready" -> 42; _ -> 0 end"#,
        "case c'λ' of c'λ' when false -> 0; c'λ' -> 42; _ -> 0 end",
        "case {20, 22} of {a, b} when a > b -> 0; {a, b} when a < b -> a + b; _ -> 0 end",
        "case Point {x: 42} of Point {x} when x > 0 -> x; _ -> 0 end",
        "case #{'item' => 42} of #{'item' := value} when value > 0 -> value; _ -> 0 end",
        "case <<0, 42>> of <<a, _/binary>> when a > 0 -> 0; <<_, last>> when last == 42 -> 42; _ -> 0 end",
        "case vec_from([-1, 42]) of [head | rest] when head > 0 -> 0; [_, last] -> last; _ -> 0 end",
        "case Event::Data({20, 22}) of Event::Data({a, b}) when a < b -> a + b; _ -> 0 end",
        "case Some(42) of Some(n) when n < 0 -> 0; None -> 0; _ when true -> 42; _ -> 0 end",
        "case Some(Some(42)) of Some(Some(n)) when n > 0 -> n; Some(Some(_)) -> 0; Some(None) -> 0; None -> 0 end",
        "case Some([20, 22]) of Some([a,b]) when a > b -> 0; Some([a,b]) -> a + b; None -> 0 end",
    ] {
        let result = shell.submit(source).unwrap_or_else(|error| panic!("{source}: {error:?}"));
        assert_eq!(result.outcome.reply, Some(Value::I64(42)), "{source}: {:?}", result.outcome.error);
    }
    shell.load_module("std.list").unwrap();
    let result = shell.submit("case [-1, 42] of [head | rest] when head > 0 -> 0; [_, a] -> a; _ -> 0 end").unwrap();
    assert_eq!(result.outcome.reply, Some(Value::I64(42)));
    for source in [
        "case true of true when false -> 1; false -> 0 end",
        "case 1 of _ when 1 -> 1; _ -> 0 end",
        "case [1, 2] of [a, b] when a < b -> a + b end",
        "case [1, 2] of [a, b] when a < b -> a; _ -> b end",
        "case Some(1) of Some(n) when n > 0 -> n; None -> 0 end",
        "case 1 of 1 -> 1; 1 when true -> 2; _ -> 0 end",
    ] {
        assert!(shell.submit(source).is_err(), "accepted {source}");
    }
}

#[test]
fn case_guards_keep_variant_order_and_can_suspend() {
    let execution = run(r#"
        fn check(label: String, accepted: bool) -> bool {
            print(label);
            std::time::sleep_ms(0);
            accepted
        }
        fn main() -> i64 {
            case Some(42) of
                None when check("wrong-tag;", true) -> 0;
                Some(n) when check("first;", n < 0) -> 0;
                _ when check("wildcard;", false) -> 0;
                Some(n) when check("last;", n > 0) -> n;
                Some(_) -> 0;
                None -> 0
            end
        }
    "#);
    assert_eq!(execution.outcome.reply, Some(Value::I64(42)), "{:?}", execution.outcome.error);
    assert_eq!(execution.outcome.output, b"first;wildcard;last;");
}

#[test]
fn recursive_variant_patterns_keep_branch_order_and_binding_scope() {
    let program = run("
        struct Point { x: i64, y: i64 }
        enum Event { Data(Result<Option<{i64, i64}>, Point>), Empty }
        fn main() -> i64 {
            wrapped: Result<Option<{i64, i64}>, Point> = Ok(Some({20, 22}));
            result = case Event::Data(wrapped) of
                Event::Data(Ok(Some({a, a}))) -> 0;
                Event::Data(Ok(Some({a, b}))) -> a + b;
                Event::Data(Err(Point {x})) -> x;
                Event::Data(_) -> 0;
                Event::Empty -> 0
            end;
            pair = case Some({20, 22}) of Some({a, b}) -> a + b; None -> 0 end;
            assert(pair == result);
            result
        }
    ");
    assert_eq!(program.outcome.reply, Some(Value::I64(42)), "{:?}", program.outcome.error);

    let mut shell = Session::new(Config::default()).unwrap();
    shell.load_module("std.list").unwrap();
    shell.submit("struct Point { x: i64 }").unwrap();
    shell.submit("enum Event { Data(Map<atom, List<i64>>), Empty }").unwrap();
    for source in [
        "case Some({20, 22}) of Some({a, b}) -> a + b; None -> 0 end",
        "case Some(Some({20, 22})) of
            Some(Some({a, a})) -> 0;
            Some(None) -> 0;
            Some(Some({a, b})) -> a + b;
            None -> 0 end",
        "case Some(true) of Some(false) -> 0; Some(true) -> 42; None -> 0 end",
        "result: Result<Point, String> = Ok(Point {x: 42});
         case clone(result) of Ok(Point {x}) -> x; Err(_) -> 0 end",
        "case {Some(42), Some(42)} of {Some(n), Some(n)} -> n; _ -> 0 end",
        "case {Some(1), Some(2)} of {Some(n), Some(n)} -> 0; _ -> 42 end",
        "case [Some(42), Some(42)] of [Some(n), Some(n)] -> n; _ -> 0 end",
        "case Event::Data(#{'items' => [42, 42]}) of
            Event::Data(#{'missing' := [a, a]}) -> 0;
            Event::Data(#{'items' := [a, a]}) -> a;
            _ -> 0 end",
    ] {
        let result = shell.submit(source).unwrap_or_else(|error| panic!("{source}: {error:?}"));
        assert_eq!(result.outcome.reply, Some(Value::I64(42)), "{source}: {:?}", result.outcome.error);
    }
    for source in [
        "case Some({1, 2}) of Some({a, a}) -> a; None -> 0 end",
        "case Some(Some(1)) of Some(Some(n)) -> n; None -> 0 end",
        "case Some({1, 2}) of Some({a, b}) -> a; Some({b, c}) -> b; _ -> 0 end",
        "case Some({1, 2}) of Some({a, b}) -> a; _ -> a end",
        "case Some(1) of Some(Point {x}) -> x; _ -> 0 end",
        "case Event::Empty of Event::Empty(#{}) -> 1; _ -> 0 end",
    ] {
        assert!(shell.submit(source).is_err(), "accepted {source}");
    }
}

#[test]
fn pattern_assignments_join_validation_and_shell_publication() {
    let program = run("
        struct Point { x: i64 }
        fn input() -> Option<{i64, i64, i64}> {
            print(\"once\");
            Some({20, 20, 22})
        }
        fn main() -> i64 {
            x = 0;
            Some({x, x, y}) = input();
            {x, y} = {y, x};
            Ok(Point {x: z}): Result<Point, String> = Ok(Point {x: x + y});
            z
        }
    ");
    assert_eq!(program.outcome.reply, Some(Value::I64(42)), "{:?}", program.outcome.error);
    assert_eq!(program.outcome.output, b"once");
    let fields = ["\"wide\""; 32].join(", ");
    let large_tuple = run(&format!(
        "fn main() -> i64 {{ {{n, _, _, _}} = {{42, {{{fields}}}, {{{fields}}}, {{{fields}}}}}; n }}"
    ));
    assert_eq!(large_tuple.outcome.reply, Some(Value::I64(42)));
    for source in [
        "fn main() { {a, a} = {1, 2}; }",
        "fn main() { value: Option<{i64, i64}> = None(); Some({_, _}) = value; }",
    ] {
        assert!(run(source).outcome.error.is_some(), "{source}");
    }

    let mut shell = Session::new(Config::default()).unwrap();
    shell.load_module("std.list").unwrap();
    shell.submit("Some([n, n]) = Some([42, 42])").unwrap();
    shell.submit("{a, b} = {20, 22};").unwrap();
    for source in [
        "Some({a, b, pending, pending}) = Some({1, 2, 3, 4})",
        "#{ 'missing' := a, 'read' := pending } = #{'read' => 0}",
    ] {
        let failed = shell.submit(source).unwrap();
        assert!(failed.outcome.error.is_some(), "{source}");
    }
    assert_eq!(shell.bindings().iter().map(|(name, _)| *name).collect::<Vec<_>>(), ["n", "a", "b"]);
    let result = shell.submit("{a, b} = {b, a}; {n, a, b}").unwrap();
    assert_eq!(result.outcome.reply, Some(Value::Record(vec![Value::I64(42), Value::I64(22), Value::I64(20)])));
    let result = shell.submit("case true of true -> Some({value, b}) = Some({22, 20}), value + b; false -> 0 end").unwrap();
    assert_eq!(result.outcome.reply, Some(Value::I64(42)));
    assert_eq!(shell.bindings().iter().map(|(name, _)| *name).collect::<Vec<_>>(), ["n", "a", "b"]);
}

#[test]
fn shell_retains_constants_and_user_tuple_bindings() {
    for check_only in [false, true] {
        let mut session = Session::new(Config { check_only, ..Config::default() }).unwrap();
        session.submit("const ANSWER: u8 = 40 + 2;").unwrap();
        session.submit("{value, ok} = {ANSWER, true};").unwrap();
        assert_eq!(session.bindings().iter().map(|(name, _)| *name).collect::<Vec<_>>(), ["value", "ok"]);
        assert_eq!(session.definitions(), ["const ANSWER"]);
        assert!(session.submit("ANSWER = 0;").is_err());
        assert!(session.submit("const ANSWER: u8 = 0;").is_err());
        let answer = session.submit("{value, ok}").unwrap();
        assert!(answer.result_type.unwrap().is_tuple());
        if !check_only {
            assert_eq!(answer.outcome.reply, Some(Value::Record(vec![Value::U64(42), Value::Bool(true)])));
        }
    }
}

#[test]
fn module_can_export_a_constant_and_use_structural_tuple_types() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/basic-values");
    let result = evaluate_project(&root, "main", Options::default()).unwrap();
    assert_eq!(result.outcome.reply, Some(Value::U64(42)));
}

#[test]
fn actor_messages_keep_narrow_integer_and_tuple_shapes() {
    let result = run(r#"
        actor Worker {
            Next(value: u16) -> {u16, bool} { {value + 1, true} }
        }
        fn main() -> {u16, bool} {
            worker = spawn(Worker);
            answer = call(worker, Worker::Next(41));
            stop(worker, Worker);
            answer
        }
    "#);
    assert_eq!(result.outcome.reply, Some(Value::Record(vec![Value::U64(42), Value::Bool(true)])));
    let shape = result.result_type.unwrap();
    let value = result.outcome.reply.unwrap();
    let carrier = celc_actor::nested_contract::encode_typed(&shape, &value).unwrap();
    assert_eq!(celc_actor::nested_contract::decode_typed(&shape, &carrier).unwrap(), value);
}

#[test]
fn ordinary_actor_run_bounds_captured_output() {
    let source = r#"
        actor Worker { on Log() -> u64 { print("123456"); return 1; } }
        fn main() -> u64 {
            worker=spawn(Worker);
            a=call(worker, Worker::Log());
            b=call(worker, Worker::Log());
            return a+b;
        }
    "#;
    let max_output_bytes = 8;
    let result = evaluate(source, Mode::Program, Options { max_output_bytes, ..Default::default() }).unwrap();
    assert_eq!(result.outcome.error, Some(cel_nested_vm::eval::Error::OutputExceeded));
    assert!(result.outcome.output.len() <= max_output_bytes);
}

#[test]
fn ordinary_actor_reports_include_direct_handler_fuel_and_steps() {
    let source = |count| format!(r#"
        actor Worker {{
            state {{ total:u64=0; }}
            on Work(n:u64) {{ i:u64=0; while i<n {{ state.total+=1; i+=1; }} }}
            on Total()->u64 {{ return state.total; }}
        }}
        fn main()->u64 {{
            worker=spawn(Worker);
            send(worker,Worker::Work({count}));
            return call(worker,Worker::Total());
        }}
    "#);
    let low = run(&source(0)).outcome;
    let high = run(&source(10_000)).outcome;
    assert_eq!(low.reply, Some(Value::U64(0)));
    assert_eq!(high.reply, Some(Value::U64(10_000)));
    assert!(
        high.stats.fuel_used >= low.stats.fuel_used + 10_000,
        "low={:?} high={:?}",
        low.stats,
        high.stats
    );
    assert!(high.stats.steps > low.stats.steps);
}

#[test]
fn atomic_u64_points_preserve_values_and_host_errors() {
    let source = r#"
        fn main() -> Result<bool,String> {
            unsigned = std::atomic::new_u64(3)?;
            signed = std::atomic::new_i64(9)?;
            assert(std::atomic::fetch_add_u64(unsigned, 4)? == 3);
            assert(std::atomic::load_u64(unsigned)? == 7);
            assert(std::atomic::store_u64(unsigned, 18446744073709551615)?);
            assert(std_result:is_err(std::atomic::fetch_add_u64(unsigned, 1)));
            assert(std::atomic::load_u64(unsigned)? == 18446744073709551615);
            assert(std_result:is_err(std::atomic::load_u64(signed)));
            assert(std_result:is_err(std::atomic::store_u64(signed, 0)));
            assert(std_result:is_err(std::atomic::fetch_add_u64(signed, 1)));
            assert(std::atomic::load_i64(signed)? == 9);
            assert(std::atomic::close(unsigned)?);
            assert(std_result:is_err(std::atomic::load_u64(unsigned)));
            assert(std_result:is_err(std::atomic::store_u64(unsigned, 0)));
            assert(std_result:is_err(std::atomic::fetch_add_u64(unsigned, 1)));
            assert(std::atomic::close(signed)?);
            return Ok(true);
        }
    "#;
    let outcome = run(source).outcome;
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.reply, Some(Value::Ok(Box::new(Value::Bool(true)))));
}

#[test]
fn atomic_loop_defer_closes_handles_on_success_and_propagated_error() {
    let source = r#"
        fn close_all(handles: Vec<u64>, progress: u64) -> void {
            for handle in handles { _ = std::atomic::close(handle); }
            _ = std::atomic::fetch_add_u64(progress, 1);
        }
        fn write_all(handles: Vec<u64>, progress: u64) -> Result<u64,String> {
            defer { close_all(clone(handles), progress); }
            i: u64 = 0;
            while i < len(handles) {
                _ = std::atomic::store_u64(handles[i], i + 1)?;
                _ = std::atomic::fetch_add_u64(progress, 10);
                i += 1;
            }
            return Ok(i);
        }
        fn read_all(handles: Vec<u64>, progress: u64) -> Result<u64,String> {
            defer { close_all(clone(handles), progress); }
            i: u64 = 0;
            sum: u64 = 0;
            while i < len(handles) {
                sum += std::atomic::load_u64(handles[i])?;
                _ = std::atomic::fetch_add_u64(progress, 10);
                i += 1;
            }
            return Ok(sum);
        }
        fn main() -> Result<bool,String> {
            progress = std::atomic::new_u64(0)?;
            a = std::atomic::new_u64(0)?;
            b = std::atomic::new_u64(0)?;
            good: Vec<u64> = vec_from([a, b]);
            assert(write_all(good, progress)? == 2);
            assert(std::atomic::load_u64(progress)? == 21);
            assert(std_result:is_err(std::atomic::load_u64(a)));
            assert(std_result:is_err(std::atomic::load_u64(b)));

            c = std::atomic::new_u64(0)?;
            closed = std::atomic::new_u64(0)?;
            d = std::atomic::new_u64(0)?;
            assert(std::atomic::close(closed)?);
            bad: Vec<u64> = vec_from([c, closed, d]);
            result = write_all(bad, progress);
            assert(case result of Err(message) -> len(message) > 0; Ok(_) -> false end);
            assert(std::atomic::load_u64(progress)? == 32);
            assert(std_result:is_err(std::atomic::load_u64(c)));
            assert(std_result:is_err(std::atomic::load_u64(d)));

            e = std::atomic::new_u64(1)?;
            f = std::atomic::new_u64(2)?;
            bad_read: Vec<u64> = vec_from([e, closed, f]);
            read = read_all(bad_read, progress);
            assert(case read of Err(message) -> len(message) > 0; Ok(_) -> false end);
            assert(std::atomic::load_u64(progress)? == 43);
            assert(std_result:is_err(std::atomic::load_u64(e)));
            assert(std_result:is_err(std::atomic::load_u64(f)));
            return Ok(true);
        }
    "#;
    let outcome = run(source).outcome;
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.reply, Some(Value::Ok(Box::new(Value::Bool(true)))));
}

#[test]
fn t33_bounded_native_helper_enforces_exact_fuel_and_competing_actor_progress() {
    // Competing fast Actor must make progress alongside a heavy looping Actor (bounded timeslice yield).
    let competing_source = r#"
        fn spin(n: u64) -> u64 {
            i: u64 = 0;
            acc: u64 = 0;
            while i < n { acc += (i % 8); i += 1; }
            return acc;
        }
        actor Heavy {
            state { done: u64 = 0; }
            on Run(n: u64) { state.done = spin(n); }
            on Done() -> u64 { return state.done; }
        }
        actor Fast {
            on Ping(x: u64) -> u64 { return x + 1; }
        }
        fn main() -> u64 {
            h = spawn(Heavy);
            f = spawn(Fast);
            send(h, Heavy::Run(20000));
            p1 = call(f, Fast::Ping(10));
            p2 = call(f, Fast::Ping(p1));
            d = call(h, Heavy::Done());
            return p2 + (d % 2);
        }
    "#;
    let res = evaluate(
        competing_source,
        Mode::Program,
        Options::default(),
    )
    .unwrap();
    assert_eq!(res.outcome.error, None);
    assert_eq!(res.outcome.reply, Some(Value::U64(12)));
    assert!(res.outcome.stats.fuel_used >= 20_000);
}

#[test]
fn atoms_keep_their_type_in_constants_tuples_and_case() {
    let execution = run(r#"
        const READY: atom = 'ready';
        const DIFFERENT = READY != 'busy';
        fn main() -> {atom, i64, bool} {
            ready = 42;
            packet: {atom, i64} = {READY, ready};
            {tag, value} = packet;
            answer = case tag of 'ready' -> value; 'busy' -> 0; _ -> -1 end;
            {tag, answer, tag == 'ready' andalso tag != 'busy' andalso DIFFERENT}
        }
    "#);
    assert_eq!(execution.outcome.reply, Some(Value::Record(vec![
        Value::Atom("ready".into()), Value::I64(42), Value::Bool(true),
    ])));
    let execution = run("fn main() -> atom { case 'unknown' of 'ready' -> 'ready'; _ -> 'fallback' end }");
    assert_eq!(execution.outcome.reply, Some(Value::Atom("fallback".into())));
    for source in [
        r#"fn main() -> String { 'ready' }"#,
        r#"fn main() -> bool { 'ready' == "ready" }"#,
        "fn main() -> bool { 'a' < 'b' }",
        "fn main() -> i64 { case 1 of 'ready' -> 1; _ -> 0 end }",
        "fn main() -> i64 { case 'ready' of 'ready' -> 1; 'ready' -> 2; _ -> 0 end }",
        "fn main() -> i64 { case 'ready' of 'ready' -> 1 end }",
        "fn main() -> atom { 'unterminated }",
    ] {
        assert!(evaluate(source, Mode::Program, Options::default()).is_err(), "{source}");
    }
}

#[test]
fn shell_retains_atom_bindings_and_compares_literal_patterns() {
    for check_only in [false, true] {
        let mut session = Session::new(Config { check_only, ..Config::default() }).unwrap();
        session.submit("ready = 42;").unwrap();
        session.submit("{tag, value} = {'ready', ready};").unwrap();
        session.submit("fn same(tag: atom) -> bool { tag == 'ready' }").unwrap();
        let tag = session.submit("tag").unwrap();
        assert_eq!(tag.result_type, Some(ValueShape::Atom));
        let matched = session.submit("case tag of 'ready' -> value; _ -> -1 end").unwrap();
        let same = session.submit("same(tag)").unwrap();
        if !check_only {
            assert_eq!(tag.outcome.reply, Some(Value::Atom("ready".into())));
            assert_eq!(matched.outcome.reply, Some(Value::I64(42)));
            assert_eq!(same.outcome.reply, Some(Value::Bool(true)));
        }
    }
}

#[test]
fn actor_request_reply_keeps_atom_names_and_wire_types() {
    let execution = run(include_str!("../../../examples/basic-values/actor-atom.cer"));
    let value = Value::Record(vec![Value::Atom("状态".into()), Value::I64(42)]);
    assert_eq!(execution.outcome.reply, Some(value.clone()), "{:?}", execution.outcome.error);
    let shape = execution.result_type.unwrap();
    let carrier = celc_actor::nested_contract::encode_typed(&shape, &value).unwrap();
    assert_eq!(celc_actor::nested_contract::decode_typed(&shape, &carrier).unwrap(), value);
    let text_tuple = ValueShape::tuple([ValueShape::HeapText, ValueShape::I64]);
    assert!(celc_actor::nested_contract::decode_typed(&text_tuple, &carrier).is_err());
}

#[test]
fn erlang_tier2_stdlib_modules_run_on_cranelift_jit() {
    let source = r##"main(): Result<bool, String> ->
        raw = std_string:to_bytes("hello erlang zip and zlib! hello erlang zip and zlib!"),
        // zlib
        z = zlib:compress(clone(raw))?,
        uz = zlib:uncompress(z)?,
        gz = zlib:gzip(clone(raw))?,
        ugz = zlib:gunzip(gz)?,
        crc_ok = zlib:crc32(clone(raw)) == zlib:crc32(uz) andalso zlib:adler32(clone(raw)) == zlib:adler32(ugz),
        // zip
        files: Vec<{String, Binary}> = vec:new(),
        vec:push(files, {"docs/readme.txt", clone(raw)}),
        vec:push(files, {"empty.bin", <<>>}),
        archive = zip:create(files)?,
        dir = zip:list_dir(clone(archive))?,
        got = zip:extract_file(clone(archive), "docs/readme.txt")?,
        zip_ok = len(dir) == 2 andalso case got of Some(b) -> len(b) == len(raw); None -> false end,
        // base64
        b64 = base64:encode(clone(raw)),
        b64_back = base64:decode(b64)?,
        b64_ok = len(b64_back) == len(raw),
        // crypto
        digest = crypto:sha256(std_string:to_bytes("abc"))?,
        mac = crypto:hmac_sha256(std_string:to_bytes("key"), std_string:to_bytes("msg"))?,
        crypto_ok = string:eq(std_binary:to_hex(clone(digest)), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
            andalso crypto:hash_equals(clone(mac), mac),
        // re
        matched = re:is_match("order-2026-ok", "^order-[0-9]+-[a-z]+$")?,
        replaced = re:replace_all("a1b22c333", "[0-9]+", "#")?,
        parts = re:split("one,two,three", ",")?,
        re_ok = matched andalso string:eq(replaced, "a#b#c#") andalso len(parts) == 3,
        // json & binary short aliases
        j = json:parse("{\"k\":7}")?,
        alias_ok = (json:as_i64(json:get(j, "k") ?? json:null()) ?? 0) == 7
            andalso binary:starts_with(raw, std_string:to_bytes("hello")),
        Ok(crc_ok andalso zip_ok andalso b64_ok andalso crypto_ok andalso re_ok andalso alias_ok)."##;
    let exec = run(source);
    assert_eq!(exec.outcome.stats.backend, "cranelift-jit", "Tier-2 modules must stay on Cranelift JIT");
    assert_eq!(exec.outcome.reply, Some(Value::Ok(Box::new(Value::Bool(true)))), "{:?}", exec.outcome.error);
}

#[test]
fn erlang_tier1_collections_run_on_cranelift_jit() {
    let source = r#"
check_lists(): bool ->
    seq = lists:seq(1, 5),
    rev = lists:reverse(clone(seq)),
    lists:sum(clone(seq)) == 15
        andalso (lists:nth(clone(rev), 1) ?? 0) == 5
        andalso len(lists:usort(vec_from([3, 1, 2, 1, 3]))) == 3
        andalso lists:member(seq, 4).

check_maps_and_proplists(): bool ->
    m2: Map<String, i64> = maps:new(),
    maps:put(m2, "a", 1),
    maps:put(m2, "b", 2),
    maps_ok = maps:size(clone(m2)) == 2
        andalso maps:get_or(clone(m2), "b", 0) == 2
        andalso maps:get_or(clone(m2), "z", 99) == 99
        andalso len(maps:keys(m2)) == 2,
    pl: Vec<{String, i64}> = vec:new(),
    vec:push(pl, {"port", 8080}),
    vec:push(pl, {"port", 9090}),
    vec:push(pl, {"tls", 1}),
    pl_ok = proplists:get_value(clone(pl), "port", 0) == 8080
        andalso len(proplists:get_all_values(clone(pl), "port")) == 2
        andalso proplists:is_defined(clone(pl), "tls")
        andalso len(proplists:delete(pl, "port")) == 1,
    maps_ok andalso pl_ok.

check_sets_and_queue(): bool ->
    s1 = sets:from_list(vec_from([1, 2, 3])),
    s2 = sets:from_list(vec_from([3, 4])),
    sets_ok = sets:size(sets:union(clone(s1), clone(s2))) == 4
        andalso sets:size(sets:intersection(clone(s1), clone(s2))) == 1
        andalso sets:size(sets:subtract(s1, s2)) == 2,
    o1 = ordsets:from_list(vec_from([5, 1, 3, 1])),
    o2 = ordsets:from_list(vec_from([3, 4, 5])),
    ordsets_ok = ordsets:size(clone(o1)) == 3
        andalso ordsets:is_element(clone(o1), 3)
        andalso ordsets:size(ordsets:intersection(clone(o1), clone(o2))) == 2
        andalso ordsets:size(ordsets:subtract(o1, o2)) == 1,
    q: queue::Queue<i64> = queue:new(),
    q = queue:push(q, 10),
    q = queue:push(q, 20),
    {_, first_q} = queue:pop(q),
    sets_ok andalso ordsets_ok andalso (first_q ?? 0) == 10.

main(): bool ->
    check_lists() andalso check_maps_and_proplists() andalso check_sets_and_queue().
"#;
    let exec = run(source);
    assert_eq!(exec.outcome.stats.backend, "cranelift-jit", "Tier-1 collection modules must stay on Cranelift JIT");
    assert_eq!(exec.outcome.reply, Some(Value::Bool(true)), "{:?}", exec.outcome.error);
}

#[test]
fn erlang_tier1_filename_calendar_uri_run_on_cranelift_jit() {
    let source = r#"
check_filename(): bool ->
    joined = filename:join("/usr/local", "bin/cel.cer"),
    string:eq(filename:basename(clone(joined)), "cel.cer")
        andalso string:eq(filename:dirname(clone(joined)), "/usr/local/bin")
        andalso string:eq(filename:extension(clone(joined)), ".cer")
        andalso string:eq(filename:rootname(clone(joined)), "/usr/local/bin/cel")
        andalso string:eq(filename:pathtype(joined), "absolute").

check_calendar(): bool ->
    calendar:is_leap_year(2024)
        andalso (not calendar:is_leap_year(2023))
        andalso calendar:date_to_gregorian_days(1970, 1, 1) == 719528
        andalso calendar:day_of_the_week(1970, 1, 1) == 4
        andalso calendar:datetime_to_unix_seconds(1970, 1, 1, 0, 0, 0) == 0.

check_uri(): Result<bool, String> ->
    parsed = uri_string:parse("https://user@example.com:8443/a/b?x=1#top"),
    rebuilt = uri_string:recompose(clone(parsed)),
    enc = uri_string:percent_encode("hello world/中文"),
    dec = uri_string:percent_decode(enc)?,
    qp: Vec<{String, String}> = vec:new(),
    vec:push(qp, {"k", "a b"}),
    vec:push(qp, {"n", "1"}),
    qs = uri_string:compose_query(qp),
    qback = uri_string:dissect_query(clone(qs))?,
    Ok(string:eq(rebuilt, "https://user@example.com:8443/a/b?x=1#top")
        andalso string:eq(dec, "hello world/中文")
        andalso len(qback) == 2).

main(): Result<bool, String> ->
    uri_ok = check_uri()?,
    Ok(check_filename() andalso check_calendar() andalso uri_ok).
"#;
    let exec = run(source);
    assert_eq!(exec.outcome.stats.backend, "cranelift-jit", "Tier-1 utility modules must stay on Cranelift JIT");
    assert_eq!(exec.outcome.reply, Some(Value::Ok(Box::new(Value::Bool(true)))), "{:?}", exec.outcome.error);
}

#[test]
fn erlang_extended_crypto_binary_zip_queue_lists_calendar_run_on_cranelift_jit() {
    let source = r#"
check_aead(): Result<bool, String> ->
    key = crypto:pbkdf2_hmac("sha256", std_string:to_bytes("pw"), std_string:to_bytes("salt"), 10, 32)?,
    iv = std_string:to_bytes("123456789012"),
    aad = std_string:to_bytes("meta"),
    msg = std_string:to_bytes("hello-erlang-world"),
    {ct, tag} = crypto:aes_256_gcm_encrypt(clone(key), clone(iv), clone(msg), clone(aad))?,
    plain = crypto:aes_256_gcm_decrypt(clone(key), clone(iv), clone(ct), clone(aad), clone(tag))?,
    bad = crypto:aes_256_gcm_decrypt(key, iv, ct, std_string:to_bytes("tampered"), tag),
    Ok(len(plain) == len(msg) andalso std_result:is_err(bad)).

check_binary_ext(): Result<bool, String> ->
    msg = std_string:to_bytes("hello-erlang-world"),
    ms = binary:matches(clone(msg), std_string:to_bytes("-")),
    sp = binary:split_all(clone(msg), std_string:to_bytes("-")),
    rp = binary:replace_all(clone(msg), std_string:to_bytes("-"), std_string:to_bytes("_"))?,
    cp = binary:copy(std_string:to_bytes("xy"), 3)?,
    lcp = binary:longest_common_prefix(std_string:to_bytes("abcdef"), std_string:to_bytes("abcxyz")),
    lcs = binary:longest_common_suffix(std_string:to_bytes("hello.cer"), std_string:to_bytes("world.cer")),
    Ok(len(ms) == 2 andalso len(sp) == 3 andalso len(rp) == len(msg) andalso len(cp) == 6
        andalso lcp == 3 andalso lcs == 4).

check_zip_and_queue(): Result<bool, String> ->
    files: Vec<{String, Binary}> = vec:new(),
    vec:push(files, {"hello.txt", std_string:to_bytes("hi zip")}),
    arc = zip:create(files)?,
    has_it = zip:contains(clone(arc), "hello.txt")?,
    names = zip:entry_names(clone(arc))?,
    txt = zip:extract_text(arc, "hello.txt")?,
    zip_ok = has_it andalso len(names) == 1 andalso string:eq(txt ?? "", "hi zip"),
    q0: queue::Queue<i64> = queue:new(),
    q1 = queue:in_back(queue:in_back(q0, 1), 2),
    q2 = queue:in_r(q1, 0),
    {head_v, q3} = queue:out(q2),
    {tail_v, q4} = queue:out_r(q3),
    q_ok = (head_v ?? -1) == 0 andalso (tail_v ?? -1) == 2 andalso (queue:peek(clone(q4)) ?? -1) == 1
        andalso queue:member(q4, 1),
    Ok(zip_ok andalso q_ok).

check_lists_and_calendar(): bool ->
    {l, r} = lists:split(vec_from([10, 20, 30, 40]), 2),
    kvs: Vec<{String, i64}> = vec:new(),
    vec:push(kvs, {"a", 1}),
    vec:push(kvs, {"b", 2}),
    kvs2 = lists:keyreplace(kvs, "b", {"b", 99}),
    lists_ok = len(l) == 2 andalso len(r) == 2
        andalso lists:prefix(vec_from([10, 20, 30]), vec_from([10, 20]))
        andalso lists:suffix(vec_from([10, 20, 30]), vec_from([20, 30]))
        andalso lists:keymember(kvs2, "b"),
    rfc = calendar:unix_seconds_to_rfc3339(0),
    lists_ok andalso string:eq(rfc, "1970-01-01T00:00:00Z").

main(): Result<bool, String> ->
    a = check_aead()?,
    b = check_binary_ext()?,
    c = check_zip_and_queue()?,
    Ok(a andalso b andalso c andalso check_lists_and_calendar()).
"#;
    let exec = run(source);
    assert_eq!(exec.outcome.stats.backend, "cranelift-jit", "Extended Erlang modules must stay on Cranelift JIT");
    assert_eq!(exec.outcome.reply, Some(Value::Ok(Box::new(Value::Bool(true)))), "{:?}", exec.outcome.error);
}

#[test]
fn generic_owned_example_preserves_numeric_bool_stdout() {
    let source = include_str!("../../../examples/generic-owned/main.cer");
    let execution = run(source);
    assert_eq!(execution.outcome.error, None);
    assert_eq!(execution.outcome.reply, Some(Value::U64(10)));
    assert_eq!(execution.outcome.output, b"owned generics\n1");
}

#[test]
fn w3_stdlib_collections_and_large_list_stay_on_native_stack() {
    let source = r#"
import std.queue;
import std.ordsets;

fn main() -> Result<u64, String> {
    xs: std_list::List<u64> = std_list:new();
    i: u64 = 0;
    while i < 2048 {
        xs = std_list:cons(i, xs)?;
        i += 1;
    }
    sum: u64 = 0;
    while true {
        case xs of
            [] -> begin break; end;
            [h | t] -> begin sum += h; xs = t; end
        end
    }
    q: queue::Queue<u64> = queue:new();
    j: u64 = 0;
    while j < 512 {
        q = queue:in_back(q, j);
        j += 1;
    }
    s = ordsets:from_list(vec_from([5, 1, 3, 1, 9, 7]));
    return Ok(sum + queue:size(q) + ordsets:size(s));
}
"#;
    let exec = run(source);
    assert_eq!(exec.outcome.error, None);
    assert_eq!(
        exec.outcome.stats.jit_frames,
        "native-stack",
        "W3.3 regression gate: large std/list + queue + ordsets must stay on native-stack"
    );
    assert_eq!(
        exec.outcome.reply,
        Some(Value::Ok(Box::new(Value::U64(2048 * 2047 / 2 + 512 + 5))))
    );
}

#[test]
fn actor_constructor_parameters_initialize_state_before_first_message() {
    let source = r#"
actor Counter(base: i64, label: String) {
    state {
        total: i64 = base;
        name: String = label;
    }
    on Add(delta: i64) -> i64 {
        state.total = state.total + delta;
        return state.total;
    }
    on Name() -> String {
        return clone(state.name);
    }
}
fn main() -> i64 {
    c = spawn(Counter(40, "worker"));
    got = call(c, Counter::Add(2));
    nm = call(c, Counter::Name());
    assert(str_eq(nm, "worker"));
    stop(c, Counter);
    return got;
}
"#;
    let exec = run(source);
    assert_eq!(exec.outcome.error, None, "{:?}", exec.outcome);
    assert_eq!(exec.outcome.reply, Some(Value::I64(42)));
}

#[test]
fn typed_std_table_helpers_roundtrip_scalars_and_strings() {
    let source = r#"
import std.table;
fn main() -> Result<i64, String> {
    t = std_table:new()?;
    assert(std_table:put_str(t, "greeting", "hello")?);
    assert(std_table:put_u64(t, "port", 8080)?);
    assert(std_table:put_i64(t, "delta", -12)?);
    assert(std_table:put_bool(t, "enabled", true)?);
    assert(std_table:put_u64_by_u64(t, 7, 54)?);
    assert(std_table:put_str_by_u64(t, 9, "nine")?);
    case std_table:get_str(t, "greeting")? of
        Some(s) -> begin assert(str_eq(s, "hello")); end;
        None -> begin assert(false); end
    end
    case std_table:get_u64(t, "port")? of
        Some(p) -> begin assert(p == 8080); end;
        None -> begin assert(false); end
    end
    d: i64 = case std_table:get_i64(t, "delta")? of
        Some(v) -> v;
        None -> 0
    end;
    case std_table:get_bool(t, "enabled")? of
        Some(b) -> begin assert(b); end;
        None -> begin assert(false); end
    end
    u: u64 = case std_table:get_u64_by_u64(t, 7)? of
        Some(v) -> v;
        None -> 0
    end;
    case std_table:get_str_by_u64(t, 9)? of
        Some(s) -> begin assert(str_eq(s, "nine")); end;
        None -> begin assert(false); end
    end
    assert(std_table:remove_str(t, "greeting")?);
    assert(std_table:remove_u64(t, 7)?);
    assert(std_table:close(t)?);
    assert(u == 54);
    return Ok(54 + d);
}
"#;
    let exec = run(source);
    assert_eq!(exec.outcome.error, None, "{:?}", exec.outcome);
    assert_eq!(exec.outcome.reply, Some(Value::Ok(Box::new(Value::I64(42)))));
}

#[test]
fn map_pattern_supports_dynamic_parenthesized_expression_keys() {
    let source = r#"
fn lookup(m: Map<String, i64>, k: String) -> i64 {
    case m of
        #{k := v} -> v;
        _ -> 0
    end
}
fn main() -> i64 {
    m: Map<String, i64> = #{"alpha" => 20, "beta" => 22};
    k1: String = "alpha";
    k2: String = "beta";
    k3: String = "missing";
    a = lookup(clone(m), k1);
    b = case m of
        #{k3 := v} -> v;
        #{k2 := v} -> v;
        _ -> 0
    end;
    k_ab = str_concat("a", "b");
    c = case #{"ab" => 7} of
        #{k_ab := v} -> v;
        _ -> 0
    end;
    assert(c == 7);
    return a + b;
}
"#;
    let exec = run(source);
    assert_eq!(exec.outcome.error, None, "{:?}", exec.outcome);
    assert_eq!(exec.outcome.reply, Some(Value::I64(42)));
}

#[test]
fn first_class_function_values_work_in_vec_and_map_dispatch_tables() {
    let source = r#"
fn add(a: i64, b: i64) -> i64 { return a + b; }
fn sub(a: i64, b: i64) -> i64 { return a - b; }
fn main() -> i64 {
    offset: i64 = 10;
    table: Vec<Fn<i64, i64, i64>> = vec_new();
    vec_push(table, fn_ref(add));
    vec_push(table, fn_ref(sub));
    r1 = table[0](10, 12);
    r2 = table[1](30, 10);

    routes = #{
        'add' => fn_ref(add),
        'sub' => fn_ref(sub),
        'bump' => fn [offset: i64](a: i64, b: i64) -> i64 { return a + b + offset; }
    };
    r3 = case map_get(routes, 'bump') of
        Some(f) -> f(5, 5);
        None -> 0
    end;
    assert(r1 == 22);
    assert(r2 == 20);
    assert(r3 == 20);
    return r1 + r2;
}
"#;
    let exec = run(source);
    assert_eq!(exec.outcome.error, None, "{:?}", exec.outcome);
    assert_eq!(exec.outcome.reply, Some(Value::I64(42)));
}

#[test]
fn trait_methods_support_independent_generic_parameters() {
    let source = r#"
struct Boxed { base: i64 }
trait PassThrough {
    fn pass<U>(self: Self, x: U) -> U;
}
impl PassThrough for Boxed {
    fn pass<U>(self: Self, x: U) -> U { return x; }
}
fn main() -> i64 {
    b = Boxed { base: 10 };
    n = PassThrough::pass(b, 42);
    s = PassThrough::pass(b, "ok");
    assert(str_eq(s, "ok"));
    return n;
}
"#;
    let exec = run(source);
    assert_eq!(exec.outcome.error, None, "{:?}", exec.outcome);
    assert_eq!(exec.outcome.reply, Some(Value::I64(42)));
}

#[test]
fn const_bounds_work_in_range_and_case_patterns() {
    let source = r#"
const LOW = 10;
const HIGH = 20;
const SPECIAL = 42;

fn classify(n: i64) -> i64 {
    return case n of
        SPECIAL -> 3;
        LOW..=HIGH -> 2;
        0..LOW -> 1;
        _ -> 0
    end;
}

fn main() -> i64 {
    assert(classify(5) == 1);
    assert(classify(10) == 2);
    assert(classify(20) == 2);
    assert(classify(42) == 3);
    assert(classify(99) == 0);
    return 42;
}
"#;
    let exec = run(source);
    assert_eq!(exec.outcome.error, None, "{:?}", exec.outcome);
    assert_eq!(exec.outcome.reply, Some(Value::I64(42)));
}

#[test]
fn anonymous_functions_auto_capture_enclosing_locals() {
    let source = r#"
fn apply(f: Fn<i64, i64>, x: i64) -> i64 {
    return f(x);
}

fn main() -> i64 {
    offset = 10;
    factor = 3;
    add_offset = fn (x: i64) -> i64 { return x + offset; };
    scale: Fn<i64, i64> = fn (x) -> x * factor end;
    mixed = fn [a: i64 = 2](x: i64) -> i64 { return x + a + offset; };
    handlers: Vec<Fn<i64, i64>> = vec_from([add_offset, scale, mixed]);
    r1 = apply(handlers[0], 5);
    r2 = apply(handlers[1], 4);
    r3 = apply(handlers[2], 3);
    assert(r1 == 15);
    assert(r2 == 12);
    assert(r3 == 15);
    return r1 + r2 + r3;
}
"#;
    let exec = run(source);
    assert_eq!(exec.outcome.error, None, "{:?}", exec.outcome);
    assert_eq!(exec.outcome.reply, Some(Value::I64(42)));
}

#[test]
fn await_expressions_lift_in_arguments_conditions_and_short_circuit() {
    let source = r#"
async fn fetch(v: i64) -> i64 { return v; }
async fn check(flag: bool) -> bool { return flag; }
fn sum2(a: i64, b: i64) -> i64 { return a + b; }

async fn main() -> i64 {
    total = sum2(await fetch(20), await fetch(12));
    if await check(true) andalso await check(true) -> begin
        total = total + await fetch(10);
    end end;
    if await check(false) andalso await check(true) -> begin
        total = 0;
    end end;
    return total;
}
"#;
    let exec = run(source);
    assert_eq!(exec.outcome.error, None, "{:?}", exec.outcome);
    assert_eq!(exec.outcome.reply, Some(Value::I64(42)));
}

#[test]
fn turbofish_generic_calls_and_fn_ref_specialize_explicitly() {
    let source = r#"
fn id<T>(x: T) -> T { return x; }
fn make_none<T>() -> Option<T> { return None; }

fn main() -> i64 {
    a = id::<i64>(20);
    f = fn_ref(id::<i64>);
    b = f(22);
    none_val = make_none::<i64>();
    c = case none_val of
        Some(v) -> v;
        None -> 0
    end;
    return a + b + c;
}
"#;
    let exec = run(source);
    assert_eq!(exec.outcome.error, None, "{:?}", exec.outcome);
    assert_eq!(exec.outcome.reply, Some(Value::I64(42)));
}

#[test]
fn zero_field_structs_work_in_values_and_patterns() {
    let source = r#"
struct Marker {}
fn inspect(m: Marker) -> i64 {
    return case m of
        Marker {} -> 42
    end;
}
fn main() -> i64 {
    m = Marker {};
    return inspect(m);
}
"#;
    let exec = run(source);
    assert_eq!(exec.outcome.error, None, "{:?}", exec.outcome);
    assert_eq!(exec.outcome.reply, Some(Value::I64(42)));
}

#[test]
fn trait_generic_methods_support_independent_where_clauses() {
    let source = r#"
struct Runner { seed: i64 }
trait Score {
    fn score(self: Self) -> i64;
}
impl Score for i64 {
    fn score(self: Self) -> i64 { return self; }
}
trait Combine {
    fn combine<U>(self: Self, item: U) -> i64 where U: Score;
}
impl Combine for Runner {
    fn combine<U>(self: Self, item: U) -> i64 where U: Score {
        return self.seed + Score::score(item);
    }
}
fn main() -> i64 {
    r = Runner { seed: 10 };
    return Combine::combine(r, 32);
}
"#;
    let exec = run(source);
    assert_eq!(exec.outcome.error, None, "{:?}", exec.outcome);
    assert_eq!(exec.outcome.reply, Some(Value::I64(42)));
}

#[test]
fn struct_disjoint_field_moves_do_not_require_clone() {
    let source = r#"
struct Pair { left: String, right: String }
fn take(s: String) -> String { return s; }
fn main() -> i64 {
    p = Pair { left: "hello ", right: "world" };
    a = take(p.left);
    b = take(p.right);
    assert(str_eq(str_concat(a, b), "hello world"));
    return 42;
}
"#;
    let exec = run(source);
    assert_eq!(exec.outcome.error, None, "{:?}", exec.outcome);
    assert_eq!(exec.outcome.reply, Some(Value::I64(42)));
}

#[test]
fn owned_async_frame_supports_more_than_64_carried_values_beyond_256_bytes() {
    let mut lets = String::new();
    let mut adds = String::new();
    for i in 0..70 {
        lets.push_str(&format!("    v{i}: i64 = 1;\n"));
        adds.push_str(&format!("    total = total + v{i};\n"));
    }
    let source = format!(
        "async fn ping() -> i64 {{ return 2; }}\nasync fn main() -> i64 {{\n{lets}    total = await ping();\n{adds}    return total;\n}}\n"
    );
    let exec = run(&source);
    assert_eq!(exec.outcome.error, None, "{:?}", exec.outcome);
    assert_eq!(exec.outcome.reply, Some(Value::I64(72)));
}
