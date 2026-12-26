use cel_eval::{evaluate, prepare_native_program, Mode, Options};
use cel_nested_vm::eval::{Engine, Options as VmOptions, Program as VmProgram};
use celc_mir::nested::Op;
use celc_mir::sum_layout::Value;

fn run_all_three_engines(source: &str) -> (cel_eval::Outcome, cel_eval::Outcome, cel_eval::Outcome) {
    let ast = celc_parser::parse(source).unwrap_or_else(|e| panic!("parse failed: {e:?}\n{source}"));
    let linked = celc_project::link_standard_imports(ast).unwrap_or_else(|e| panic!("link_standard_imports failed: {e:?}\n{source}"));
    let prepared = prepare_native_program(linked)
        .unwrap_or_else(|e| panic!("prepare_native_program failed: {e:?}\n{source}"));
    let mir = celc_mir::nested::lower(&prepared)
        .unwrap_or_else(|e| panic!("mir lower failed: {e:?}\n{source}"));
    let vm = VmProgram::new(mir).expect("VmProgram::new");
    let interp = vm.run_with_engine("main", &[], VmOptions::default(), Engine::Mir);
    let bc = vm.run_with_engine("main", &[], VmOptions::default(), Engine::Bytecode);
    let jit = evaluate(source, Mode::Program, Options::default())
        .unwrap_or_else(|e| panic!("jit evaluate failed: {e:?}\n{source}"))
        .outcome;
    assert_eq!(interp.error, None, "MIR error: {interp:?}");
    assert_eq!(bc.error, None, "Bytecode error: {bc:?}");
    assert_eq!(jit.error, None, "JIT error: {jit:?}");
    assert_eq!(interp.reply, bc.reply, "MIR vs Bytecode mismatch");
    assert_eq!(interp.reply, jit.reply, "MIR vs JIT mismatch");
    assert_eq!(interp.output, bc.output, "MIR vs Bytecode output mismatch");
    assert_eq!(interp.output, jit.output, "MIR vs JIT output mismatch");
    (interp, bc, jit)
}

#[test]
fn pure_erlang_punctuation_accepts_canonical_forms_and_rejects_legacy_styles() {
    let canonical = r#"
module demo.
import lists.
export [main/0, bump/1].
const LIMIT: i64 = 10.
type Count = i64.

trait Step {
    type Out.
    step(v: Self): Self::Out.
}

struct Boxed { n: Count }

impl Step for Boxed {
    type Out = Count.
    step(v: Self): Self::Out -> v.n + LIMIT.
}

bump(0: i64): i64 -> 1;
bump(x: i64): i64 ->
    inc = |v: i64| {
        y = v + 1,
        z = y * 2,
        z
    },
    blk = {
        a = inc(x),
        b = a + 3,
        b
    },
    seq = (p = blk, q = p + 1, q),
    beg = begin
        u = seq,
        u + Step::step(Boxed { n: 2 })
    end,
    return beg
.

main(): i64 ->
    xs = lists:seq(1, 3),
    s = lists:sum(xs),
    return bump(s)
.
"#;
    let (interp, _, _) = run_all_three_engines(canonical);
    // s = 6 -> inc(6) = (6+1)*2 = 14 -> blk = 17 -> seq = 18 -> beg = 18 + (2+10) = 30
    assert_eq!(interp.reply, Some(Value::I64(30)));

    // Legacy styles and `;` as sequential separators must be rejected cleanly.
    let rejected = [
        // Legacy fn / pub / brace function declaration
        "fn main() -> i64 { return 1; }",
        "pub main(): i64 -> 1.",
        // Top-level declarations terminated with `;` instead of `.`
        "module m; main(): i64 -> 1.",
        "import lists; main(): i64 -> 1.",
        "export [main/0]; main(): i64 -> 1.",
        "const LIMIT: i64 = 10; main(): i64 -> LIMIT.",
        "type Id = u64; main(): u64 -> 1u64.",
        "trait T { type Item; } main(): i64 -> 0.",
        "trait T { f(x: Self): i64; } main(): i64 -> 0.",
        // `;` inside short closure `{ ... }`, standalone `{ ... }`, `->` body, `while`, `for`, `begin`
        "main(): i64 -> f = |x: i64| { y = x + 1; y }, f(1).",
        "main(): i64 -> { a = 1; a + 2 }.",
        "main(): i64 -> a = 1; a + 2.",
        "main(): i64 -> begin a = 1; a + 2 end.",
        "main(): i64 -> i = 0, while i < 3 { print_i64(i); i += 1 }, i.",
        "main(): i64 -> s = 0, for i in 0..3 { s += i; print_i64(s) }, s.",
        // Legacy actor `on` / `fn` handler prefixes or `;` in `state`
        "actor A { state { a: i64 = 0; b: i64 = 1 } Get(): i64 -> state.a. } main(): i64 -> 0.",
        "actor A { on Get(): i64 -> 1. } main(): i64 -> 0.",
        // Legacy brace closure `fn(x) { ... }`
        "main(): i64 -> f = fn(x: i64) -> i64 { return x; }, f(1).",
    ];
    for bad in rejected {
        assert!(
            celc_parser::parse(bad).is_err(),
            "expected legacy/non-canonical syntax to be rejected:\n{bad}"
        );
    }
}

#[test]
fn integer_literal_suffixes_and_bidirectional_loop_inference_emit_zero_casts() {
    let source = r#"
import vec.

const MAX_U8: u8 = 0xff_u8.
const MIN_I8: i8 = -128i8.
const MIN_I64: i64 = -9223372036854775808i64.
const STEP_U32: u32 = 1_000_u32.

classify(0u64: u64): i64 -> 10;
classify(42u64: u64): i64 -> 20;
classify(_: u64): i64 -> 30.

sum_loops(items: Vec<i64>): i64 ->
    total = 0i64,
    // 1. `for i in 0..items.len()` (method `.len()` returning u64)
    for i in 0..items.len() {
        total += items[i]
    },
    // 2. `for i in 0..len(items)` (builtin `len(...)` returning u64)
    for i in 0..len(items) {
        total += items[i]
    },
    // 3. Inclusive range `0..=items.len() - 1`
    if items.len() > 0 ->
        for i in 0..=items.len() - 1 {
            total += items[i]
        }
    end,
    // 4. Unannotated `idx = 0, while idx < items.len()`
    idx = 0,
    while idx < items.len() {
        total += items[idx],
        idx += 1
    },
    return total
.

main(): i64 ->
    a = MAX_U8,
    b = MIN_I8,
    c = STEP_U32,
    ok_min = MIN_I64 + 9223372036854775807i64 == -1i64,
    v = [1, 2, 3, 4],
    v.push(5),
    s = sum_loops(v),
    tag = classify(0u64) + classify(42u64),
    if ok_min andalso a == 255u8 andalso b == -128i8 andalso c == 1000u32 ->
        return s + tag;
    _ ->
        return -1
    end
.
"#;
    let (interp, _, _) = run_all_three_engines(source);
    // sum([1,2,3,4,5]) = 15, summed 4 times = 60, + 10 + 20 = 90
    assert_eq!(interp.reply, Some(Value::I64(90)));

    // Wide i128 / u128 suffixes including exact i128::MIN and u128::MAX
    let wide_src = r#"
check_wide(): {i128, u128} ->
    lo = -170141183460469231731687303715884105728i128,
    hi = 340282366920938463463374607431768211455u128,
    return {lo + 1i128, hi - 5u128}
.
main(): bool ->
    {a, b} = check_wide(),
    return a == -170141183460469231731687303715884105727i128
        andalso b == 340282366920938463463374607431768211450u128
.
"#;
    let (wide_out, _, _) = run_all_three_engines(wide_src);
    assert_eq!(wide_out.reply, Some(Value::Bool(true)));

    // Verify `sum_loops` lowered MIR contains ZERO runtime integer cast instructions!
    let linked = celc_project::link_standard_imports(celc_parser::parse(source).unwrap()).unwrap();
    let prepared = prepare_native_program(linked).unwrap();
    let mir = celc_mir::nested::lower(&prepared).unwrap();
    let sum_fn = mir
        .iter()
        .find(|f| f.name.ends_with("sum_loops") || f.name == "sum_loops")
        .expect("sum_loops MIR function");
    for block in &sum_fn.blocks {
        for op in &block.operations {
            if let Op::Call { name, .. } = op {
                assert!(
                    !name.contains("cast"),
                    "unexpected runtime cast op `{name}` in sum_loops MIR"
                );
            }
        }
    }

    // Out-of-range suffixed literals must fail at compile time.
    for out_of_range in [
        "main(): u8 -> 256u8.",
        "main(): i8 -> 128i8.",
        "main(): i8 -> -129i8.",
        "main(): u64 -> -1u64.",
        "main(): i64 -> 9223372036854775808i64.",
    ] {
        assert!(
            evaluate(out_of_range, Mode::Program, Options::default()).is_err(),
            "expected out-of-range literal to fail:\n{out_of_range}"
        );
    }
}

#[test]
fn smart_bracket_vec_inference_preserves_copy_arrays_and_reports_fixed_array_mutation_location() {
    let source = r#"
import vec.

sum_vec(xs: Vec<u64>): u64 ->
    acc = 0u64,
    for x in xs { acc += x },
    return acc
.

main(): i64 ->
    // 1. Unannotated `[1, 2, 3]` followed by `.push(4)` auto-types to `Vec<i64>`
    xs = [1, 2, 3],
    xs.push(4),

    // 2. Empty `[]` followed by `.push(...)` infers `Vec<i64>` from subsequent push
    ys = [],
    ys.push(10),
    ys.push(32),

    // 3. Non-Copy elements `["alice", "bob"]` auto-type to `Vec<String>` without `.push()`
    names = ["alice", "bob"],
    n_names = names.len(),

    // 4. Contextual `Vec<u64>` argument typing on both non-empty and empty literals
    ctx_sum = sum_vec([10, 20, 30]) + sum_vec([]),

    // 5. Unannotated Copy `[10, 20, 12]` with NO Vec methods stays stack `[i64; 3]`
    arr = [10, 20, 12],
    rep = [1; 8],
    stack_sum = arr[0] + arr[1] + arr[2] + rep[7],

    if n_names == 2u64 andalso ctx_sum == 60u64 andalso xs.len() == 4u64 ->
        return xs[3] + ys[0] + ys[1] + stack_sum;
    _ ->
        return -1
    end
.
"#;
    let (interp, _, _) = run_all_three_engines(source);
    // xs[3]=4, ys[0]+ys[1]=42, stack_sum=42+1=43 -> 4 + 42 + 43 = 89
    assert_eq!(interp.reply, Some(Value::I64(89)));

    // Explicitly annotated fixed-size array `xs: [i64; 3] = [1, 2, 3], xs.push(4)`
    // must report `FixedArrayMutation` with actionable advice and exact line/column.
    let fixed_err_src = "main(): i64 ->\n    xs: [i64; 3] = [1, 2, 3],\n    xs.push(4),\n    return 0\n.\n";
    let errs = evaluate(fixed_err_src, Mode::Program, Options::default())
        .err().expect("mutating [i64; 3] via .push() must fail");
    let diag = errs
        .iter()
        .find(|d| d.code == "FixedArrayMutation")
        .unwrap_or_else(|| panic!("expected FixedArrayMutation diagnostic, got: {errs:?}"));
    assert!(
        diag.message.contains("[i64; 3]") && diag.message.contains("fixed-size array"),
        "unexpected message: {}",
        diag.message
    );
    let loc = diag.location.as_ref().expect("FixedArrayMutation must carry line:column");
    assert_eq!(loc.line, 3, "expected line 3 for `xs.push(4)`, got {loc:?}");
    assert!(loc.column >= 5, "expected column >= 5 for `xs.push(4)`, got {loc:?}");

    // Also verify Actor without any `import` supports `[1, 2, 3]`, `.push(4)`, and `for i in 0..xs.len()`!
    let actor_src = r#"
actor Collector {
    Run(): i64 ->
        xs = [1, 2, 3],
        xs.push(4),
        ys = [],
        ys.push(10),
        s = 0,
        for i in 0..xs.len() {
            s += xs[i]
        },
        return s + ys[0]
    .
}
main(): i64 ->
    c = spawn(Collector),
    return call(c, Collector::Run())
.
"#;
    let actor_out = evaluate(actor_src, Mode::Program, Options::default())
        .expect("actor vec/loop evaluate")
        .outcome;
    assert_eq!(actor_out.error, None);
    assert_eq!(actor_out.reply, Some(Value::I64(20)));
}

#[test]
fn always_on_dead_construction_elimination_strips_allocations_preserves_effects_and_gates_warn_unused() {
    let source = r#"
struct Pair { a: i64, b: i64 }
enum Msg { Payload(String) }

bump(tag: String, v: i64): i64 ->
    print(tag),
    return v
.

main(): i64 ->
    // Pure dead constructions: must be 100% stripped at compile time (zero MIR ops / zero heap bytes)
    dead_vec = [1, 2, 3, 4, 5, 6, 7, 8],
    dead_strs = ["alpha", "beta", "gamma"],
    dead_map = #{"k1" => 100, "k2" => 200},
    dead_pair = Pair { a: 10, b: 20 },
    dead_opt: Option<String> = Some("never_allocated_payload"),
    dead_enum = Msg::Payload("never_enum_payload"),
    dead_tup = {1, "unused_tuple_str", [9, 8, 7]},
    dead_fn = |x: i64| x + 1,

    // Dead wrapper around effectful sub-expressions: outer Pair construction stripped,
    // left-to-right side effects ("A" then "B") preserved!
    dead_eff = Pair { a: bump("A", 10), b: bump("B", 20) },

    live = 42,
    return live
.
"#;
    // 1. Inspect lowered MIR of `main`: zero Vector/Map/String/Pair/Option constructions!
    let ast = celc_parser::parse(source).unwrap();
    let prepared = prepare_native_program(ast.clone()).unwrap();
    let mir = celc_mir::nested::lower(&prepared).unwrap();
    let main_mir = mir.iter().find(|f| f.name == "main").expect("main MIR");
    for block in &main_mir.blocks {
        for op in &block.operations {
            match op {
                Op::VecNew { .. } | Op::VecPush { .. } | Op::MapNew { .. } | Op::MapPut { .. } => {
                    panic!("dead container construction leaked into MIR: {op:?}");
                }
                _ => {
                    let dbg = format!("{op:?}");
                    for dead_str in ["alpha", "beta", "gamma", "k1", "k2", "never_allocated_payload", "never_enum_payload", "unused_tuple_str"] {
                        assert!(!dbg.contains(dead_str), "dead string `{dead_str}` leaked into MIR op: {dbg}");
                    }
                }
            }
        }
    }

    // 2. Run across all 3 engines and verify side-effect order "AB" and result 42.
    let (interp, _, _) = run_all_three_engines(source);
    assert_eq!(interp.reply, Some(Value::I64(42)));
    assert_eq!(interp.output, b"AB");

    // 3. Checked division-by-zero inside an unread binding must NOT be silently erased!
    let trap_src = r#"
zero(): i64 -> 0.
main(): i64 ->
    z = zero(),
    dead_trap = 100 / z,
    return 1
.
"#;
    let trap_res = evaluate(trap_src, Mode::Program, Options::default()).unwrap();
    assert!(
        trap_res.outcome.error.is_some(),
        "division by zero in unread binding must still trap at runtime"
    );

    // 4. Opt-in `W_UNUSED_VAR` warning & edit-distance-1 outer-variable typo detection:
    let typo_src = r#"
main(): i64 ->
    count = 0,
    i = 0,
    while i < 3 {
        conut = count + 1,
        _intentional = i * 2,
        i += 1
    },
    return count
.
"#;
    let typo_ast = celc_parser::parse(typo_src).unwrap();
    let warnings = celc_parser::dead_bindings::collect_unused_warnings(&typo_ast);
    assert_eq!(
        warnings.len(),
        1,
        "only non-underscore unread binding `conut` should warn, got: {warnings:?}"
    );
    assert_eq!(warnings[0].name, "conut");
    assert_eq!(warnings[0].outer_typo_hint.as_deref(), Some("count"));
    assert!(warnings[0].message().contains("did you mean outer variable `count`?"));
}
