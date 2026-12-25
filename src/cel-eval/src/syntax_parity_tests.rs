//! Multi-backend syntax parity matrix (LC-00 / LC-01):
//! Verifies that fixed syntax forms produce identical results across
//! Sync MIR Interpreter, Bytecode VM, Cranelift JIT, and Resident/Async Actor.
use super::*;
use std::time::{Duration, Instant};
use cel_nested_vm::eval::{Engine, Options as VmOptions, Program as VmProgram};
use celc_mir::sum_layout::Value as V;

fn run_sync_engines(source: &str) -> (Outcome, Outcome, Outcome) {
    let ast = celc_parser::parse(source).expect("parse");
    let ast = prepare_native_program(ast).expect("prepare");
    let mir = celc_mir::nested::lower(&ast).expect("lower nested mir");
    let vm = VmProgram::new(mir).expect("vm program");
    let interp = vm.run_with_engine("main", &[], VmOptions::default(), Engine::Mir);
    assert_eq!(interp.error, None, "interpreter error: {interp:?}");
    let bytecode = vm.run_with_engine("main", &[], VmOptions::default(), Engine::Bytecode);
    assert_eq!(bytecode.error, None, "bytecode error: {bytecode:?}");
    let jit = evaluate(source, Mode::Program, Options::default()).expect("cranelift jit");
    assert_eq!(jit.outcome.error, None, "jit error: {:?}", jit.outcome);
    assert_eq!(jit.outcome.stats.backend, "cranelift-jit");
    (interp, bytecode, jit.outcome)
}

#[test]
fn range_for_evaluates_start_before_end_across_backends() {
    let source = r#"
fn start_bound(): i64 -> print("S"), 1.
fn end_bound(): i64 -> print("E"), 4.
fn main(): i64 ->
    total = 0,
    for i in start_bound()..end_bound() {
        total = total + i
    },
    total.
"#;
    let (interp, bytecode, jit) = run_sync_engines(source);
    assert_eq!(interp.reply, Some(V::I64(6)));
    assert_eq!(interp.output, b"SE");
    assert_eq!(bytecode.reply, interp.reply);
    assert_eq!(bytecode.output, interp.output);
    assert_eq!(jit.reply, interp.reply);
    assert_eq!(jit.output, interp.output);

    // Inclusive range parity too
    let inc_source = r#"
fn start_bound(): i64 -> print("A"), 1.
fn end_bound(): i64 -> print("B"), 3.
fn main(): i64 ->
    total = 0,
    for i in start_bound()..=end_bound() {
        total = total + i
    },
    total.
"#;
    let (i2, b2, j2) = run_sync_engines(inc_source);
    assert_eq!(i2.reply, Some(V::I64(6)));
    assert_eq!(i2.output, b"AB");
    assert_eq!(b2.reply, i2.reply);
    assert_eq!(b2.output, i2.output);
    assert_eq!(j2.reply, i2.reply);
    assert_eq!(j2.output, i2.output);

    // Resident/Async Actor parity
    let actor_source = r#"
fn start_bound(): i64 -> 1.
fn end_bound(): i64 -> 4.
actor RangeActor {
    state { total: i64 = 0 }
    on Run() -> i64 {
        for i in start_bound()..end_bound() {
            state.total += i
        }
        return state.total;
    }
}
"#;
    let mut session = resident::Plan::compile(actor_source, "RangeActor", resident::Config::default())
        .expect("compile actor")
        .start()
        .expect("start actor");
    let res = session
        .request_values(1, vec![], Instant::now() + Duration::from_secs(5))
        .expect("request");
    assert_eq!(res.outcome.error, None);
    assert_eq!(res.outcome.reply, Some(V::I64(6)));
}

#[test]
fn string_interpolation_hex_and_unicode_escapes_match_across_backends() {
    let source = r#"
fn main(): Option<String> ->
    name = "cel",
    Some("\x41-${name}-\u{03BB}-\${raw}").
"#;
    let (interp, bytecode, jit) = run_sync_engines(source);
    let expected = Some(V::Some(Box::new(V::Text("A-cel-λ-${raw}".into()))));
    assert_eq!(interp.reply, expected);
    assert_eq!(bytecode.reply, expected);
    assert_eq!(jit.reply, expected);
}

#[test]
fn multi_clause_late_return_type_and_per_clause_bindings_match_across_backends() {
    let source = r#"
classify(0) : i64 -> 100;
classify(a) : i64 -> a + 1.

fn main(): i64 -> classify(0) + classify(41).
"#;
    let (interp, bytecode, jit) = run_sync_engines(source);
    assert_eq!(interp.reply, Some(V::I64(142)));
    assert_eq!(bytecode.reply, Some(V::I64(142)));
    assert_eq!(jit.reply, Some(V::I64(142)));
}

#[test]
fn discarded_comprehension_omits_container_allocation_and_preserves_effects() {
    let source = r#"
fn emit(x: i64): i64 -> print_i64(x), x.
fn main(): i64 ->
    items = [1, 2, 3, 4],
    [emit(x) || x <- items, x % 2 == 0],
    #{x => emit(x + 10) || x <- items, x == 3},
    0.
"#;
    // Verify MIR contains ZERO VecNew / VecPush / MapNew / MapPut for discarded comprehensions
    let ast = celc_parser::parse(source).expect("parse");
    let ast = prepare_native_program(ast).expect("prepare");
    let mir = celc_mir::nested::lower(&ast).expect("lower");
    let main_fn = mir.iter().find(|f| f.name == "main").expect("main");
    let ops: Vec<_> = main_fn.blocks.iter().flat_map(|b| &b.operations).collect();
    assert!(
        !ops.iter().any(|op| matches!(
            op,
            celc_mir::nested::Op::VecNew { .. }
                | celc_mir::nested::Op::VecPush { .. }
                | celc_mir::nested::Op::MapNew { .. }
                | celc_mir::nested::Op::MapPut { .. }
        )),
        "discarded list/map comprehensions must not emit VecNew/VecPush/MapNew/MapPut"
    );

    let (interp, bytecode, jit) = run_sync_engines(source);
    assert_eq!(interp.reply, Some(V::I64(0)));
    assert_eq!(interp.output, b"2413");
    assert_eq!(bytecode.reply, interp.reply);
    assert_eq!(bytecode.output, interp.output);
    assert_eq!(jit.reply, interp.reply);
    assert_eq!(jit.output, interp.output);
}

#[test]
fn single_generator_list_comprehension_presizes_capacity_and_matches_backends() {
    let source = r#"
fn main(): i64 ->
    items: Vec<i64> = vec:new(),
    vec:push(items, 10),
    vec:push(items, 20),
    vec:push(items, 30),
    doubled: Vec<i64> = [x * 2 || x <- items],
    doubled[0] + doubled[1] + doubled[2].
"#;
    let ast = celc_parser::parse(source).expect("parse");
    let ast = prepare_native_program(ast).expect("prepare");
    let mir = celc_mir::nested::lower(&ast).expect("lower");
    let main_fn = mir.iter().find(|f| f.name == "main").expect("main");
    let len_dests: Vec<_> = main_fn
        .blocks
        .iter()
        .flat_map(|b| &b.operations)
        .filter_map(|op| match op {
            celc_mir::nested::Op::Len { dest, .. } => Some(*dest),
            _ => None,
        })
        .collect();
    let presized = main_fn
        .blocks
        .iter()
        .flat_map(|b| &b.operations)
        .any(|op| match op {
            celc_mir::nested::Op::VecNew { capacity, .. } => len_dests.contains(capacity),
            _ => false,
        });
    assert!(presized, "single-generator list comprehension from Vec should pre-size VecNew capacity from Op::Len");

    let (interp, bytecode, jit) = run_sync_engines(source);
    assert_eq!(interp.reply, Some(V::I64(120)));
    assert_eq!(bytecode.reply, Some(V::I64(120)));
    assert_eq!(jit.reply, Some(V::I64(120)));
}

#[test]
fn for_comprehension_with_mutated_captured_var_preserves_eager_semantics() {
    let source = r#"
fn main(): i64 ->
    items = [1, 2, 3],
    factor: i64 = 10,
    total: i64 = 0,
    for v in [x * factor || x <- items] {
        factor = factor + 100,
        total = total + v
    },
    total.
"#;
    // Eager comprehension uses factor=10 for all elements: 10 + 20 + 30 = 60.
    // Incorrect fusion would see factor=10, 110, 210 -> 860.
    let (interp, bytecode, jit) = run_sync_engines(source);
    assert_eq!(interp.reply, Some(V::I64(60)));
    assert_eq!(bytecode.reply, Some(V::I64(60)));
    assert_eq!(jit.reply, Some(V::I64(60)));
}

#[test]
fn len_and_for_comprehension_fusion_eliminate_intermediate_vec() {
    let source = r#"
fn main(): i64 ->
    items = [1, 2, 3, 4, 5, 6],
    count = len([x * 2 || x <- items, x % 2 == 0]),
    print_u64(count),
    total: i64 = 0,
    for v in [x || x <- items, x > 3] {
        total = total + v
    },
    total.
"#;
    // Verify MIR contains ZERO VecNew and ZERO VecPush (both len and for fused!)
    let ast = celc_parser::parse(source).expect("parse");
    let ast = prepare_native_program(ast).expect("prepare");
    let mir = celc_mir::nested::lower(&ast).expect("lower");
    let main_fn = mir.iter().find(|f| f.name == "main").expect("main");
    let ops: Vec<_> = main_fn.blocks.iter().flat_map(|b| &b.operations).collect();
    assert!(
        !ops.iter().any(|op| matches!(
            op,
            celc_mir::nested::Op::VecNew { .. } | celc_mir::nested::Op::VecPush { .. }
        )),
        "len([..]) and for v in [..] must fuse without emitting VecNew/VecPush"
    );

    // count = 3 (2,4,6) printed to stdout, total = 4 + 5 + 6 = 15
    let (interp, bytecode, jit) = run_sync_engines(source);
    assert_eq!(interp.reply, Some(V::I64(15)));
    assert_eq!(interp.output, b"3");
    assert_eq!(bytecode.reply, interp.reply);
    assert_eq!(bytecode.output, interp.output);
    assert_eq!(jit.reply, interp.reply);
    assert_eq!(jit.output, interp.output);
}

#[test]
fn lc08_struct_defaults_and_update_syntax_parity() {
    let source = r#"
struct User {
    id: u64,
    name: String = "anon",
    level: u64 = 1,
    online: bool = false
}
fn main() -> u64 {
    u1 = User { id: 10 };
    assert(u1.level == 1 andalso not u1.online andalso len(u1.name) == 4);
    u2 = User { level: u1.level + 5, online: true, ..u1 };
    assert(u2.id == 10 andalso u2.level == 6 andalso u2.online andalso len(u2.name) == 4);
    return u2.id + u2.level;
}
"#;
    let (i, b, j) = run_sync_engines(source);
    assert_eq!(i.reply, Some(V::U64(16)));
    assert_eq!(b.reply, Some(V::U64(16)));
    assert_eq!(j.reply, Some(V::U64(16)));
}

#[test]
fn lc06_maybe_expression_short_circuit_and_else_parity() {
    let source = r#"
fn lookup(id: i64) -> Option<i64> {
    if id > 0 -> Some(id * 10); _ -> None end
}
fn check_limit(v: i64) -> Result<i64, String> {
    if v <= 50 -> Ok(v + 1); _ -> Err("too_large") end
}
fn pipeline(id: i64) -> i64 {
    maybe
        Some(v) ?= lookup(id),
        Ok(final_v) ?= check_limit(v),
        final_v
    else
        None -> -1;
        Err(_) -> -2
    end
}
fn main() -> i64 {
    a = pipeline(3);   // 30 -> 31
    b = pipeline(0);   // None -> -1
    c = pipeline(9);   // 90 -> Err -> -2
    // Verify `maybe` remains usable as a regular local variable name.
    maybe: i64 = 100;
    return a + b + c + maybe;
}
"#;
    let (i, b, j) = run_sync_engines(source);
    assert_eq!(i.reply, Some(V::I64(128)));
    assert_eq!(b.reply, Some(V::I64(128)));
    assert_eq!(j.reply, Some(V::I64(128)));
}

#[test]
fn lc05_arity_overloading_and_multi_param_clauses_parity() {
    let source = r#"
connect(host: i64): i64 -> connect(host, 8080).
connect(host: i64, port: i64): i64 -> connect(host, port, 5).
connect(host: i64, port: i64, timeout: i64): i64 -> host + port + timeout.

damage('physical', atk: i64, def: i64): i64 -> atk - def;
damage('magic', atk: i64, def: i64): i64 -> atk - def / 2;
damage('real', atk: i64, _: i64): i64 -> atk;
damage(_, _, _): i64 -> 0.

factorial(0: i64): i64 -> 1;
factorial(n: i64): i64 when n > 0 -> n * factorial(n - 1);
factorial(_: i64): i64 -> 0.

fn main() -> i64 {
    c1 = connect(1);          // 1 + 8080 + 5 = 8086
    c2 = connect(2, 9000);    // 2 + 9000 + 5 = 9007
    c3 = connect(3, 4000, 10);// 4013
    d1 = damage('physical', 50, 20); // 30
    d2 = damage('magic', 50, 20);    // 40
    d3 = damage('real', 50, 20);     // 50
    f5 = factorial(5);               // 120
    return c1 + c2 + c3 + d1 + d2 + d3 + f5;
}
"#;
    let (i, b, j) = run_sync_engines(source);
    let expected = V::I64(8086 + 9007 + 4013 + 30 + 40 + 50 + 120);
    assert_eq!(i.reply, Some(expected.clone()));
    assert_eq!(b.reply, Some(expected.clone()));
    assert_eq!(j.reply, Some(expected));
}

#[test]
fn lc11_borrow_and_move_traversal_sugar_parity() {
    let source = r#"
fn main() -> i64 {
    xs = [10, 20, 30];
    sum_borrow = 0;
    for x in &xs {
        sum_borrow = sum_borrow + x
    }
    doubled = [x * 2 || x <- &xs];
    // `xs` must remain usable after `&xs` borrow traversals.
    assert(len(xs) == 3 andalso len(doubled) == 3);
    sum_move = 0;
    for x in move xs {
        sum_move = sum_move + x
    }
    ys = [1, 2, 3];
    bumped = [y + 10 || y <- move ys];
    sum_bumped = 0;
    for z in &bumped {
        sum_bumped = sum_bumped + z
    }
    assert(len(bumped) == 3);
    return sum_borrow + sum_move + sum_bumped;
}
"#;
    let (i, b, j) = run_sync_engines(source);
    let expected = V::I64(60 + 60 + 36);
    assert_eq!(i.reply, Some(expected.clone()));
    assert_eq!(b.reply, Some(expected.clone()));
    assert_eq!(j.reply, Some(expected));

    // Ownership checker must accept `&xs` followed by post-loop use,
    // and reject use-after-move for `for x in move xs`.
    let ast_ok = celc_parser::parse(source).expect("parse ok");
    let diags_ok = celc_ownership::check(&ast_ok);
    assert!(diags_ok.is_empty(), "unexpected ownership diags: {diags_ok:?}");

    let use_after_move = r#"
fn main() -> i64 {
    xs: Vec<i64> = [1, 2, 3];
    total = 0;
    for x in move xs {
        total = total + x
    }
    return total + len(xs);
}
"#;
    let ast_bad = celc_parser::parse(use_after_move).expect("parse bad");
    let diags_bad = celc_ownership::check(&ast_bad);
    assert!(
        !diags_bad.is_empty(),
        "expected ownership diagnostic for use-after-move on `for x in move xs`"
    );
}

#[test]
fn lc13_actor_call_sugar_send_call_request() {
    let source = r#"
actor Counter {
    state {
        count: i64 = 0;
    }
    on Inc(delta: i64) {
        state.count = state.count + delta;
    }
    on Get() -> i64 {
        return state.count;
    }
}

fn bump_and_read(target: ActorRef<Counter>, delta: i64) -> i64 {
    send target.Inc(delta);
    return call target.Get();
}

fn main() -> i64 {
    c = spawn(Counter);
    send c.Inc(10);
    v1 = call c.Get();
    v2 = bump_and_read(c, 5);
    req = request c.Get();
    v3 = case receive(req, Counter::Get, 2000) of
        Ok(Some(v)) -> v;
        _ -> -1
    end;
    stop(c, Counter);
    return v1 + v2 + v3;
}
"#;
    let run = evaluate(source, Mode::Program, Options::default()).expect("actor sugar run");
    assert_eq!(run.outcome.error, None, "actor error: {:?}", run.outcome);
    assert_eq!(run.outcome.reply, Some(V::I64(10 + 15 + 15)));
}

#[test]
fn lc07_optional_chain_and_checked_cast_parity() {
    let source = r#"
struct Address {
    zip: i64,
}
struct Profile {
    addr: Option<Address>,
}
fn main() -> i64 {
    p1: Option<Profile> = Some(Profile { addr: Some(Address { zip: 90210 }) });
    p2: Option<Profile> = None;
    z1 = p1?.addr?.zip ?? -1;
    z2 = p2?.addr?.zip ?? -1;
    b_ok: Option<u8> = 200 as? u8;
    b_bad: Option<u8> = 300 as? u8;
    u16_neg: Option<u16> = -5 as? u16;
    s_i8: Option<i8> = -120 as? i8;
    b_val: u8 = b_ok ?? 0;
    c_ok = (b_val as? i64) ?? -1;
    c_bad = case b_bad of Some(_) -> 999; None -> -1 end;
    c_neg = case u16_neg of Some(_) -> 999; None -> -1 end;
    c_i8 = ((s_i8 ?? 0) as? i64) ?? 0;
    c_u8_to_i8_oob = case b_val as? i8 of Some(_) -> 999; None -> -1 end;
    big_u: u64 = 500;
    c_u64_to_i64 = (big_u as? i64) ?? -1;
    c_neg_to_u64 = case (-1 as? u64) of Some(_) -> 999; None -> -1 end;
    return z1 + z2 + c_ok + c_bad + c_neg + c_i8 + c_u8_to_i8_oob + c_u64_to_i64 + c_neg_to_u64;
}
"#;
    let (i, b, j) = run_sync_engines(source);
    let expected = V::I64(90210 - 1 + 200 - 1 - 1 - 120 - 1 + 500 - 1);
    assert_eq!(i.reply, Some(expected.clone()));
    assert_eq!(b.reply, Some(expected.clone()));
    assert_eq!(j.reply, Some(expected));
}

#[test]
fn lc08_named_and_default_function_params_parity() {
    let source = r#"
fn configure(host: i64, port: i64 = 8080, timeout: i64 = 5) -> i64 {
    return host * 100000 + port * 10 + timeout;
}
fn mark_a(v: i64) -> i64 { print("A"); return v; }
fn mark_b(v: i64) -> i64 { print("B"); return v; }
fn mark_c(v: i64) -> i64 { print("C"); return v; }
fn main() -> i64 {
    r1 = configure(1);
    r2 = configure(2, timeout => 9);
    r3 = configure(timeout => mark_a(7), port => mark_b(9000), host => mark_c(3));
    return r1 + r2 + r3;
}
"#;
    let (i, b, j) = run_sync_engines(source);
    let expected = V::I64(
        (100000 + 80800 + 5)
            + (200000 + 80800 + 9)
            + (300000 + 90000 + 7),
    );
    assert_eq!(i.reply, Some(expected.clone()));
    assert_eq!(i.output, b"ABC");
    assert_eq!(b.reply, Some(expected.clone()));
    assert_eq!(b.output, b"ABC");
    assert_eq!(j.reply, Some(expected));
    assert_eq!(j.output, b"ABC");
}

#[test]
fn lc14_defer_lifo_all_exit_paths_parity() {
    let source = r#"
fn early_return(flag: bool) -> i64 {
    defer print("1");
    if flag -> begin
        defer print("2");
        return 42;
    end end
    defer print("3");
    return 7;
}
fn main() -> i64 {
    a = early_return(true);
    print("|");
    b = early_return(false);
    print("|");
    // Loop break & continue defers
    acc = 0;
    for i in 0..4 {
        defer print("L"),
        if i == 1 -> continue end,
        if i == 2 -> break end,
        acc = acc + i + 10
    }
    return a + b + acc;
}
"#;
    let (i, b, j) = run_sync_engines(source);
    let expected = V::I64(42 + 7 + 10);
    // early_return(true): LIFO "21"
    // early_return(false): LIFO "31"
    // loop: i=0 -> "L", i=1 continue -> "L", i=2 break -> "L" => "LLL"
    assert_eq!(i.reply, Some(expected.clone()));
    assert_eq!(i.output, b"21|31|LLL");
    assert_eq!(b.reply, Some(expected.clone()));
    assert_eq!(b.output, b"21|31|LLL");
    assert_eq!(j.reply, Some(expected));
    assert_eq!(j.output, b"21|31|LLL");
}

#[test]
fn lc13_structured_call_error_and_receive_call() {
    let source = r#"
actor Worker {
    state {
        val: i64 = 10;
    }
    on Read() -> i64 {
        return state.val;
    }
}

fn main() -> i64 {
    w = spawn(Worker);
    req = request w.Read();
    v = case receive_call(req, Worker::Read, 2000) of
        Ok(x) -> x;
        Err(CallError::Timeout) -> -1;
        Err(CallError::Stopped) -> -2;
        Err(CallError::Closed) -> -3;
        Err(CallError::Full) -> -4;
        Err(CallError::Failed(_)) -> -5
    end;
    mapped = case call_error("timeout") of
        CallError::Timeout -> 100;
        _ -> 0
    end;
    stop(w, Worker);
    return v + mapped;
}
"#;
    let run = evaluate(source, Mode::Program, Options::default()).expect("call_error run");
    assert_eq!(run.outcome.error, None, "actor error: {:?}", run.outcome);
    assert_eq!(run.outcome.reply, Some(V::I64(110)));
}

#[test]
fn lc14_defer_runs_on_try_propagation_and_case_return_parity() {
    let source = r#"
fn fail_res(ok: bool) -> Result<i64, i64> {
    if ok -> begin return Ok(10); end; _ -> begin return Err(99); end end
}
fn fail_opt(ok: bool) -> Option<i64> {
    if ok -> begin return Some(20); end; _ -> begin return None(); end end
}
fn with_res_try(ok: bool) -> Result<i64, i64> {
    defer print("R1");
    v = fail_res(ok)?;
    defer print("R2");
    return Ok(v + 1);
}
fn with_opt_try(ok: bool) -> Option<i64> {
    defer print("O1");
    v = fail_opt(ok)?;
    return Some(v + 2);
}
fn with_case_return(x: i64) -> i64 {
    defer print("C1");
    v = case x of
        1 -> begin
            defer print("C2");
            return 77;
        end;
        _ -> 88
    end;
    return v;
}
fn main() -> i64 {
    r_err = case with_res_try(false) of Ok(v) -> v; Err(e) -> e end;
    print("|");
    r_ok = case with_res_try(true) of Ok(v) -> v; Err(e) -> e end;
    print("|");
    o_none = with_opt_try(false) ?? 5;
    print("|");
    c_ret = with_case_return(1);
    return r_err + r_ok + o_none + c_ret;
}
"#;
    let (i, b, j) = run_sync_engines(source);
    let expected = V::I64(99 + 11 + 5 + 77);
    assert_eq!(i.reply, Some(expected.clone()));
    assert_eq!(i.output, b"R1|R2R1|O1|C2C1");
    assert_eq!(b.reply, Some(expected.clone()));
    assert_eq!(b.output, b"R1|R2R1|O1|C2C1");
    assert_eq!(j.reply, Some(expected));
    assert_eq!(j.output, b"R1|R2R1|O1|C2C1");
}

#[test]
fn aud10_multi_clause_pattern_in_non_first_parameter_parity() {
    let source = r#"
scale(x: i64, 0: i64): i64 -> 0;
scale(x: i64, 1: i64): i64 -> x;
scale(x: i64, k: i64): i64 when k > 1 -> x * k;
scale(_: i64, _: i64): i64 -> -1.

fn main() -> i64 {
    return scale(7, 0) + scale(7, 1) + scale(7, 3) + scale(7, -2);
}
"#;
    let (i, b, j) = run_sync_engines(source);
    let expected = V::I64(7 + 21 - 1);
    assert_eq!(i.reply, Some(expected.clone()));
    assert_eq!(b.reply, Some(expected.clone()));
    assert_eq!(j.reply, Some(expected));
}

#[test]
fn aud18_checked_cast_128bit_and_boundary_matrix_parity() {
    let source = r#"
fn main() -> i64 {
    w_neg: i128 = -1000;
    w_pos: i128 = 255;
    u_big: u128 = 70000;
    a = case (w_neg as? u128) of Some(_) -> 999; None -> 1 end;
    b: u8 = (w_pos as? u8) ?? 0;
    c = (b as? i64) ?? -1;
    d = case (u_big as? u16) of Some(_) -> 999; None -> 2 end;
    e = (u_big as? i64) ?? -1;
    f_w: Option<i128> = (-42 as? i128);
    f = case f_w of Some(v) -> (v as? i64) ?? 0; None -> 0 end;
    return a + c + d + e + f;
}
"#;
    let (i, b, j) = run_sync_engines(source);
    let expected = V::I64(1 + 255 + 2 + 70000 - 42);
    assert_eq!(i.reply, Some(expected.clone()));
    assert_eq!(b.reply, Some(expected.clone()));
    assert_eq!(j.reply, Some(expected));
}


// Regression: concrete formals and fields retain literal typing when reordered.
#[test]
fn syn_contextual_named_and_record_update() {
    let source = r#"
struct Config { port: u16, mode: u8 }
fn configure(port: u16, mode: u8) -> u16 { return port; }
fn main() -> i64 {
    c = Config { port: 42, mode: 1 };
    d = Config { mode: 2, ..c };
    v = configure(mode => d.mode, port => 8080);
    return (v as? i64) ?? -1;
}
"#;
    let (i,b,j)=run_sync_engines(source);
    for outcome in [i,b,j] { assert_eq!(outcome.reply,Some(V::I64(8080))); }
}

#[test]
fn syn_defer_preserves_implicit_return() {
    let source=r#"
fn main() -> i64 {
    defer print("cleanup");
    42
}
"#;
    let (i,b,j)=run_sync_engines(source);
    for outcome in [i,b,j] {
        assert_eq!(outcome.reply,Some(V::I64(42)));
        assert_eq!(outcome.output,b"cleanup");
    }
}

#[test]
fn syn_checked_comprehension_keeps_eager_overflow() {
    let source=r#"
fn main() -> i64 {
    items = [1, 9223372036854775807];
    for v in [x * 2 || x <- items] {
        print_i64(v),
        break
    }
    return 0;
}
"#;
    let ast=prepare_native_program(celc_parser::parse(source).expect("parse")).expect("prepare");
    let mir=celc_mir::nested::lower(&ast).expect("lower");
    let vm=VmProgram::new(mir).expect("vm");
    for engine in [Engine::Mir,Engine::Bytecode] {
        let outcome=vm.run_with_engine("main",&[],VmOptions::default(),engine);
        assert!(outcome.error.is_some());
        assert!(outcome.output.is_empty());
    }
    let jit=evaluate(source,Mode::Program,Options::default()).expect("jit");
    assert!(jit.outcome.error.is_some());
    assert!(jit.outcome.output.is_empty());
}

#[test]
fn syn_scalar_loop_keeps_invariants_without_header_phis() {
    let source=r#"
fn main() -> i64 {
    invariant: i64 = 7;
    i: i64 = 0;
    total: i64 = 0;
    while i < 3 {
        total += invariant,
        i += 1
    }
    return total + invariant;
}
"#;
    let ast=prepare_native_program(celc_parser::parse(source).expect("parse")).expect("prepare");
    let mir=celc_mir::nested::lower(&ast).expect("lower");
    let main=mir.iter().find(|f|f.name=="main").expect("main");
    let phis=main.blocks.iter().flat_map(|b|&b.operations)
        .filter(|op|matches!(op,celc_mir::nested::Op::Phi{..})).count();
    assert_eq!(phis,2);
    let (i,b,j)=run_sync_engines(source);
    for outcome in [i,b,j]{assert_eq!(outcome.reply,Some(V::I64(28)));}
}


#[test]
fn syn_named_arrow_and_overloaded_defaults() {
    let source=r#"
fn default_timeout() -> i64 { print("D"); 5 }
fn configure(port: i64) -> i64 { return port; }
fn configure(port: i64, timeout: i64 = default_timeout()) -> i64 {
    return port + timeout;
}
fn main() -> i64 {
    a = configure(10);
    b = configure(timeout => 7, port => 20);
    c = configure(port => 30);
    return a + b + c;
}
"#;
    // Exact arity wins for a and c. The reordered two-argument call is unambiguous.
    let (i,b,j)=run_sync_engines(source);
    for outcome in [i,b,j]{
        assert_eq!(outcome.reply,Some(V::I64(67)));
        assert!(outcome.output.is_empty());
    }
}

#[test]
fn syn_default_expression_uses_declaration_scope() {
    let source=r#"
fn default_timeout() -> i64 { print("D"); 5 }
fn configure(port: i64, timeout: i64 = default_timeout()) -> i64 {
    return port + timeout;
}
fn main() -> i64 {
    return configure(30);
}
"#;
    let (i,b,j)=run_sync_engines(source);
    for outcome in [i,b,j]{assert_eq!(outcome.reply,Some(V::I64(35)));assert_eq!(outcome.output,b"D");}
}

#[test]
fn syn_arrow_defer_and_named_diagnostic() {
    let source=r#"fn main(): i64 -> defer print("D"), 7."#;
    let (i,b,j)=run_sync_engines(source);
    for outcome in [i,b,j]{assert_eq!(outcome.reply,Some(V::I64(7)));assert_eq!(outcome.output,b"D");}
    let bad="fn f(x:i64)->i64{x} fn main()->i64{f(bad => 1)}";
    let errors=celc_parser::parse(bad).expect_err("unknown named parameter must fail");
    assert!(errors.iter().any(|d|d.message.contains("unknown named argument")&&d.span.start>0&&d.span.end>d.span.start));
}

#[test]
fn syn_partitioned_guarded_clauses_preserve_order_and_fallback() {
    let mut source=String::new();
    for n in 0..10 {
        source.push_str(&format!("choose({n}: i64, x: i64): i64 when x > 0 -> x + {n};\n"));
        source.push_str(&format!("choose({n}: i64, 0: i64): i64 -> {n};\n"));
    }
    source.push_str("choose(_: i64, _: i64): i64 -> -1.\nfn main() -> i64 { return choose(7,3)*100 + choose(7,0)*10 + choose(9,-1); }");
    let ast=celc_parser::parse(&source).expect("parse");
    let choose=ast.items.iter().find_map(|item|match item{
        celc_parser::Item::Function(f) if f.name=="choose"=>Some(f),
        _=>None,
    }).expect("choose");
    assert!(matches!(choose.body.first(),Some(celc_parser::Statement::Match{arms,..}) if arms.len()==11));
    let (i,b,j)=run_sync_engines(&source);
    for outcome in [i,b,j]{assert_eq!(outcome.reply,Some(V::I64(1069)));}
}

#[test]
fn syn_generic_positional_defaults_specialize_in_declaring_scope(){
    let source=r#"
fn choose<T>(x: T, y: Option<T> = None) -> T {
    case y of Some(v) -> v; None -> x end
}
fn main() -> i64 { return choose(42); }
"#;
    let (i,b,j)=run_sync_engines(source);
    for outcome in [i,b,j]{assert_eq!(outcome.reply,Some(V::I64(42)));}
}

#[test]
fn syn_complex_function_heads_share_case_patterns(){
    let source=r#"
struct Point { x: i64, y: i64 }
choose(Point {x: 0, y: v}:Point):i64 -> v;
choose(_:Point):i64 -> -1.
equal(x:i64,x:i64):i64 -> 1;
equal(_:i64,_:i64):i64 -> 0.
message("ready":String):i64 -> 7;
message(_:String):i64 -> 0.
fn main()->i64{
    a=choose(Point{x:0,y:32});
    b=equal(9,9);
    c=equal(9,8);
    return a+b+c+message("ready");
}
"#;
    let (i,b,j)=run_sync_engines(source);
    for outcome in [i,b,j]{assert_eq!(outcome.reply,Some(V::I64(40)));}
}

#[test]
fn syn_range_proven_arithmetic_keeps_comprehension_fusion(){
    let source=r#"
fn main()->i64{
    items=[1,2,3,4];
    sum=0;
    for v in [x/2 || x<-items, x>0]{sum+=v}
    return sum;
}
"#;
    let ast=prepare_native_program(celc_parser::parse(source).expect("parse")).expect("prepare");
    let mir=celc_mir::nested::lower(&ast).expect("lower");
    let f=mir.iter().find(|f|f.name=="main").expect("main");
    assert!(!f.blocks.iter().flat_map(|b|&b.operations)
        .any(|op|matches!(op,celc_mir::nested::Op::VecNew{..}|celc_mir::nested::Op::VecPush{..})));
    let (i,b,j)=run_sync_engines(source);
    for outcome in [i,b,j]{assert_eq!(outcome.reply,Some(V::I64(4)));}
}

#[test]
fn syn_defer_terminal_cleanup_is_shared(){
    let source=r#"
fn work(flag:bool)->i64{
    defer print("A");
    defer print("B");
    if flag -> return 1 end
    return 2;
}
fn main()->i64{a=work(true);b=work(false);return a+b;}
"#;
    let ast=prepare_native_program(celc_parser::parse(source).expect("parse")).expect("prepare");
    let mir=celc_mir::nested::lower(&ast).expect("lower");
    let work=mir.iter().find(|f|f.name=="work").expect("work");
    let calls=work.blocks.iter().flat_map(|b|&b.operations)
        .filter(|op|matches!(op,celc_mir::nested::Op::CallUnit{name,..}if name=="print")).count();
    assert_eq!(calls,2,"shared cleanup should contain two print operations");
    let (i,b,j)=run_sync_engines(source);
    for outcome in [i,b,j]{assert_eq!(outcome.reply,Some(V::I64(3)));assert_eq!(outcome.output,b"BABA");}
}

#[test]
fn review_defer_after_alias_resolution_and_terminal_match(){
    let source=r#"
type Reply = Option<i64>;
fn read()->Reply { return None; }
fn work()->Reply{
    defer print("A");
    value=read()?;
    return Some(value);
}
fn terminal(flag:bool)->i64{
    defer print("B");
    case flag of true->1; false->2 end
}
fn main()->i64{
    _ = work();
    return terminal(true)+terminal(false);
}
"#;
    let (i,b,j)=run_sync_engines(source);
    for outcome in [i,b,j]{
        assert_eq!(outcome.reply,Some(V::I64(3)));
        assert_eq!(outcome.output,b"ABB");
    }
}

#[test]
fn review_generic_named_defaults_keep_declaration_scope_and_types(){
    let source=r#"
const FALLBACK=17;
fn choose<T>(x:T,y:i64=FALLBACK)->i64{ return y; }
fn first<T>(a:T,b:T)->T{return a;}
fn main()->u64{
    value:u64=first(b=>1,a=>42);
    result=choose(x=>true);
    assert(result==17);
    return value;
}
"#;
    let (i,b,j)=run_sync_engines(source);
    for outcome in [i,b,j]{assert_eq!(outcome.reply,Some(V::U64(42)));}
}

#[test]
fn audit_const_table_tail_case_and_enum_local_shadowing_parity(){
    let source=r#"
enum Mode { a, b }

fn tail_lookup(n: i64, k: i64) -> i64 {
    if n <= 0 ->
        return case k of
            0 -> 10; 1 -> 11; 2 -> 12; 3 -> 13;
            4 -> 14; 5 -> 15; 6 -> 16; 7 -> 17;
            _ -> 99
        end;
    _ ->
        return tail_lookup(n - 1, k)
    end;
}

fn pick_mode(k: i64, a: Mode) -> Mode {
    return case k of
        0 -> Mode::a; 1 -> Mode::a; 2 -> Mode::a; 3 -> Mode::a;
        4 -> Mode::a; 5 -> Mode::a; 6 -> Mode::a; 7 -> Mode::a;
        _ -> a
    end;
}

fn main() -> i64 {
    t = tail_lookup(3, 5);
    m = pick_mode(99, Mode::b);
    mv = case m of Mode::a -> 100; Mode::b -> 200 end;
    return t + mv;
}
"#;
    let (i,b,j)=run_sync_engines(source);
    for outcome in [i,b,j]{assert_eq!(outcome.reply,Some(V::I64(215)));}
}

#[test]
fn audit_maybe_owned_subject_alias_and_unmatched_value_parity(){
 let source=r#"
 fn preserve(input: Option<String>) -> Option<String> {
    maybe Some(s) ?= input, Some(s) end
 }
 fn aliased(input: Result<i64,String>) -> String {
    maybe Ok(n) ?= input, "ok"
    else whole @ Err(_) -> case whole of Err(message) -> message; Ok(_) -> "bad" end
    end
 }
 fn main() -> i64 {
    a: Option<String> = Some("yes");
    b: Option<String> = None;
    x = case preserve(a) of Some(s) -> str_eq(s,"yes"); None -> false end;
    y = case preserve(b) of Some(_) -> false; None -> true end;
    r: Result<i64,String> = Err("owned");
    if x andalso y andalso str_eq(aliased(r),"owned") -> 42; _ -> 0 end
 }
 "#;
 let (i,b,j)=run_sync_engines(source);
 for result in [i,b,j]{assert_eq!(result.reply,Some(V::I64(42)));}
}

#[test]
fn atom_id_equality_map_and_constant_dispatch_across_engines(){
 let source=r#"
 pick(a: atom): atom ->
    case a of
        'zero' -> 'a'; 'one' -> 'b'; 'two' -> 'c';
        'three' -> 'd'; 'four' -> 'e'; 'five' -> 'f';
        'six' -> 'g'; 'seven' -> 'ready';
        _ -> 'unknown'
    end.
 main(): i64 ->
    status = pick('seven'),
    table: Map<atom, i64> = #{'ready' => 41, 'unknown' => 0},
    result = case maps:get(table, status) of Some(n) -> n; None -> 0 end,
    if status == 'ready' andalso pick('other') == 'unknown' -> result + 1;
       _ -> 0
    end.
 "#;
 let(i,b,j)=run_sync_engines(source);
 for result in [i,b,j]{assert_eq!(result.reply,Some(V::I64(42)));}
}

#[test]
fn larger_struct_tuple_and_fixed_array_have_backend_parity(){
 let fields=(0..128).map(|i|format!("f{i}:i64")).collect::<Vec<_>>().join(",");
 let values=(0..128).map(|i|format!("f{i}:{i}")).collect::<Vec<_>>().join(",");
 let tuple=(0..96).map(|i|i.to_string()).collect::<Vec<_>>().join(",");
 let names=(0..96).map(|i|if i==95{"last"}else{"_"}).collect::<Vec<_>>().join(",");
 let source=format!("struct Large{{{fields}}} fn main()->i64{{ r=Large{{{values}}}; r.f127=12; a:[i64;1024]=[7;1024]; a[1023]=5; t=({{{tuple}}}); {{{names}}}=t; return r.f127+a[1023]+last; }}");
 let(i,b,j)=run_sync_engines(&source);
 for result in [i,b,j]{assert_eq!(result.reply,Some(V::I64(112)));}
}

#[test]
fn large_vec_elements_and_map_entries_have_backend_parity(){
 let source=r#"struct Large{data:[i64;64]} fn main()->i64{r=Large{data:[7;64]};v:Vec<Large>=vec_new();vec_push(v,r);m:Map<u64,Large>=map_new();map_put(m,1,r);a=v[0];b=case map_get(m,1) of Some(x) -> x.data[63]; None -> 0 end;return a.data[0]+b;}"#;
 let(i,b,j)=run_sync_engines(source);
 for result in [i,b,j]{assert_eq!(result.reply,Some(V::I64(14)));}
}

#[test]
fn large_enum_over_256_variants_has_backend_parity(){
 let variants=(0..300).map(|i|if i==299{format!("V{i}(i64)")}else{format!("V{i}")}).collect::<Vec<_>>().join(",");
 let source=format!("enum Big{{{variants}}} fn main()->i64{{ x=Big::V299(42); return case x of Big::V0 -> 1; Big::V299(n) -> n; _ -> 0 end; }}");
 let(i,b,j)=run_sync_engines(&source);
 for result in [i,b,j]{assert_eq!(result.reply,Some(V::I64(42)));}
}

#[test]
fn large_slice_over_32_items_and_256_bytes_has_backend_parity(){
 let source=r#"struct Large{data:[i64;64]} fn main()->i64{a:[i64;128]=[7;128];a[99]=42;s=a[10..110];b:[Large;4]=[Large{data:[3;64]};4];t=b[1..3];return s[89]+t[0].data[63];}"#;
 let(i,b,j)=run_sync_engines(source);
 for result in [i,b,j]{assert_eq!(result.reply,Some(V::I64(45)));}
}

#[test]
fn deep_type_nesting_over_16_levels_has_backend_parity(){
 let mut decls=String::from("struct L0{v:i64}");
 for i in 1..=24{decls.push_str(&format!(" struct L{i}{{inner:L{}}}",i-1));}
 let mut expr=String::from("L0{v:42}");
 for i in 1..=24{expr=format!("L{i}{{inner:{expr}}}");}
 let mut access=String::from("x");
 for _ in 0..24{access.push_str(".inner");}
 access.push_str(".v");
 let source=format!("{decls} fn main()->i64{{ x={expr}; return {access}; }}");
 let(i,b,j)=run_sync_engines(&source);
 for result in [i,b,j]{assert_eq!(result.reply,Some(V::I64(42)));}
}

#[test]
fn jit_vec_with_huge_capacity_rejects_before_allocation_under_small_memory_budget(){
 let source="fn main()->u64{ v:Vec<u64>=vec_with_capacity(100000000); return len(v); }";
 let opts=Options{max_memory_bytes:64*1024,..Options::default()};
 let jit=evaluate(source,Mode::Program,opts).expect("jit compile");
 assert_eq!(jit.outcome.error,Some(cel_nested_vm::eval::Error::MemoryExceeded));
}

#[test]
fn scheme_a_arbitrary_bitfields_utf16_utf32_and_comprehensions_have_backend_parity() {
    let source = r#"
fn main(): i64 ->
    // 1. Sub-byte WebSocket/IPv4-style bitfields + signed bitfields + 24/40/48/56-bit integers
    fin: u64 = 1,
    rsv: i64 = -3,
    opcode: u64 = 2,
    s12: i64 = -1234,
    u24: u64 = 0xABCDEF,
    s24: i64 = -654321,
    s48: i64 = -123456789012,
    u56: u64 = 0x01020304050607,
    pkt = <<fin:1, rsv:3/signed, opcode:4, -5:4/signed, s12:12/little-signed, u24:24/big, s24:24/little-signed, s48:48/big-signed, u56:56/little>>,
    <<o_fin:1, o_rsv:3/signed, o_op:4, -5:4/signed, o_s12:12/little-signed, o_u24:24/big, o_s24:24/little-signed, o_s48:48/big-signed, o_u56:56/little>> = pkt,

    // 2. 72-bit unaligned 64-bit signed field + narrow integer construction
    n_i8: i8 = -3,
    n_u16: u16 = 0xBEEF,
    min64: i64 = -9223372036854775807 - 1,
    wide_grp = <<n_i8:4/signed, min64:64/big-signed, n_u16:12/big>>,
    <<g_i8:4/signed, g_min:64/big-signed, g_u12:12/big>> = wide_grp,

    // 3. Bitfield dynamic binary length + nonlinear duplicate matching
    tlv = <<5:4, 3:12/big, "xyz"/utf8, 5:4, 3:12/big>>,
    tlv_ok = case tlv of
        <<tag:4, blen:12/big, body:blen/binary, tag:4, blen:12/big>> ->
            tag == 5 andalso blen == 3 andalso body[0] == 120 andalso body[2] == 122;
        _ -> false
    end,

    // 4. UTF-16 & UTF-32 (BE & LE, BMP & astral surrogate pairs, invalid surrogate rejection)
    rocket: u64 = 128640,
    han: u64 = 20013,
    ubuf = <<"A🚀"/utf16-little, han/utf16-big, "B🚀"/utf32-big, rocket/utf32-little>>,
    <<65/utf16-little, u16_r/utf16-little, u16_h/utf16-big, 66/utf32-big, u32_r1/utf32-big, u32_r2/utf32-little>> = ubuf,
    bad_u16_hi = <<0xD8, 0x00, 0x00, 0x41>>,
    bad_u16_lo = <<0xDC, 0x00>>,
    bad_u32_sur = <<0x00, 0x00, 0xD8, 0x00>>,
    bad_u32_oob = <<0x00, 0x11, 0x00, 0x00>>,
    surrogates_rejected =
        (case bad_u16_hi of <<_/utf16-big, _/binary>> -> false; _ -> true end)
        andalso (case bad_u16_lo of <<_/utf16-big, _/binary>> -> false; _ -> true end)
        andalso (case bad_u32_sur of <<_/utf32-big, _/binary>> -> false; _ -> true end)
        andalso (case bad_u32_oob of <<_/utf32-big, _/binary>> -> false; _ -> true end),

    // 5. Segmented binary, list, and map comprehensions
    nib_swapped = <<lo:4, hi:4 || <<hi:4, lo:4>> <= <<0x12, 0xAB>>>>,
    words24 = <<x:24/little || <<x:24/big>> <= <<0, 0, 1, 0, 1, 2, 0, 0, 0>>, x > 0>>,
    sums = [hi + lo || <<hi:4, lo:4>> <= <<0x12, 0x34>>, hi > 0],

    ok = o_fin == 1
        andalso o_rsv == -3
        andalso o_op == 2
        andalso o_s12 == -1234
        andalso o_u24 == 0xABCDEF
        andalso o_s24 == -654321
        andalso o_s48 == -123456789012
        andalso o_u56 == 0x01020304050607
        andalso g_i8 == -3
        andalso g_min == min64
        andalso g_u12 == 0xEEF
        andalso tlv_ok
        andalso u16_r == 128640
        andalso u16_h == 20013
        andalso u32_r1 == 128640
        andalso u32_r2 == 128640
        andalso surrogates_rejected
        andalso (case nib_swapped of <<0x21, 0xBA>> -> true; _ -> false end)
        andalso (case words24 of <<1, 0, 0, 2, 1, 0>> -> true; _ -> false end)
        andalso len(sums) == 2 andalso sums[0] == 3 andalso sums[1] == 7,
    if ok -> 1; _ -> 0 end.
"#;
    let (i, b, j) = run_sync_engines(source);
    for result in [i, b, j] {
        assert_eq!(result.reply, Some(V::I64(1)));
    }
}

#[test]
fn scheme_a_all_64_bit_widths_signed_unsigned_big_little_parity() {
    // Exhaustively test every single width W in 1..=64 (unsigned & signed, big & little)
    // in 8-width batches so each CFG stays compact in unoptimized debug builds.
    for chunk_start in (1usize..=64).step_by(8) {
        let chunk_end = (chunk_start + 7).min(64);
        let mut fns = Vec::new();
        let mut calls = Vec::new();
        for w in chunk_start..=chunk_end {
            let pad = (8 - (w % 8)) % 8;
            let min_s: i64 = if w == 64 { i64::MIN } else { -(1i64 << (w - 1)) };
            let max_s: i64 = if w == 64 { i64::MAX } else { (1i64 << (w - 1)) - 1 };
            let min_expr = if min_s == i64::MIN {
                "(-9223372036854775807 - 1)".to_string()
            } else {
                format!("({min_s})")
            };
            for (endian, suf) in [("big", "be"), ("little", "le")] {
                let fname = format!("chk_{w}_{suf}");
                calls.push(format!("    r_{w}_{suf} = {fname}(sample_{w}, {min_expr}, ({max_s})),\n    if r_{w}_{suf} != 0 -> return r_{w}_{suf}; _ -> 0 end,"));
                if pad == 0 {
                    fns.push(format!(
                        "fn {fname}(su: u64, smin: i64, smax: i64): i64 ->\n    \
                         <<u:{w}/{endian}>> = <<su:{w}/{endian}>>,\n    \
                         <<mn:{w}/{endian}-signed, mx:{w}/{endian}-signed, n1:{w}/{endian}-signed>> = <<smin:{w}/{endian}-signed, smax:{w}/{endian}-signed, (-1):{w}/{endian}-signed>>,\n    \
                         if u != sample_{w} orelse mn != smin orelse mx != smax orelse n1 != -1 -> {w}; _ -> 0 end.",
                    ).replace(&format!("sample_{w}"), "su"));
                } else {
                    let pad_val = (w as u64) & ((1u64 << pad) - 1);
                    let rem_bits = (3 * w) % 8;
                    let pad3_rem = (8 - rem_bits) % 8;
                    let signed_pack = if pad3_rem == 0 {
                        format!(
                            "<<mn:{w}/{endian}-signed, mx:{w}/{endian}-signed, n1:{w}/{endian}-signed>> = <<smin:{w}/{endian}-signed, smax:{w}/{endian}-signed, (-1):{w}/{endian}-signed>>,"
                        )
                    } else {
                        format!(
                            "<<mn:{w}/{endian}-signed, mx:{w}/{endian}-signed, n1:{w}/{endian}-signed, p2:{pad3_rem}>> = <<smin:{w}/{endian}-signed, smax:{w}/{endian}-signed, (-1):{w}/{endian}-signed, 0:{pad3_rem}>>,"
                        )
                    };
                    fns.push(format!(
                        "fn {fname}(su: u64, smin: i64, smax: i64): i64 ->\n    \
                         <<u:{w}/{endian}, p1:{pad}>> = <<su:{w}/{endian}, {pad_val}:{pad}>>,\n    \
                         {signed_pack}\n    \
                         if u != su orelse p1 != {pad_val} orelse mn != smin orelse mx != smax orelse n1 != -1 -> {w}; _ -> 0 end."
                    ));
                }
            }
        }
        let sample_lets: Vec<String> = (chunk_start..=chunk_end)
            .map(|w| {
                let mask_u: u64 = if w == 64 { u64::MAX } else { (1u64 << w) - 1 };
                let sample_u: u64 = 0xD35A_9C7E_4B1F_862Du64 & mask_u;
                format!("    sample_{w}: u64 = {sample_u},")
            })
            .collect();
        let source = format!(
            "{}\nfn main(): i64 ->\n{}\n{}\n    0.\n",
            fns.join("\n\n"),
            sample_lets.join("\n"),
            calls.join("\n"),
        );
        let (i, b, j) = run_sync_engines(&source);
        for result in [i, b, j] {
            assert_eq!(result.reply, Some(V::I64(0)), "failed in batch {chunk_start}..={chunk_end}");
        }
    }
}

#[test]
fn scheme_a_async_post_dynamic_and_exhaustiveness_parity() {
    let async_src = r#"
async fn transcode_and_check(stream: Binary) -> i64 {
    swapped = <<lo:4, hi:4 || <<hi:4, lo:4>> <= stream>>;
    exhaust = case swapped of
        <<a:4, b:4, rest/binary>> -> a * 10 + b + len(rest);
        <<>> -> 0
    end;
    pkt = <<"🚀"/utf16-little, 3:4, 2:12/big, "ok"/utf8, -5:4/signed, 0xABC:12/big, -42:24/little-signed>>;
    post_dyn = case pkt of
        <<cp/utf16-little, t1:4, n1:12/big, b1:n1/binary, -5:4/signed, tag2:12/big, s24:24/little-signed>> ->
            if cp == 128640 andalso t1 == 3 andalso len(b1) == 2 andalso tag2 == 0xABC andalso s24 == -42 -> 100;
            _ -> -1
            end;
        _ -> -2
    end;
    return ((exhaust as? i64) ?? 0) + post_dyn;
}

async fn main() -> i64 {
    return await transcode_and_check(<<0x12, 0x34>>);
}
"#;
    let res = evaluate(async_src, Mode::Program, Options::default()).expect("async evaluate");
    assert_eq!(res.outcome.error, None, "async outcome: {:?}", res.outcome);
    assert_eq!(res.outcome.reply, Some(V::I64(122)));
}
