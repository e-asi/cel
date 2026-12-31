//! Differential and managed-control tests for the Tier 1 Cranelift JIT.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use celc_mir::nested;
use celc_mir::sum_layout::{FloatValue, Value, WideValue};

use crate::eval::{Engine, Error, Options, Program};
use crate::Fault;

fn build_program(source: &str) -> Program {
    let ast = celc_parser::parse(source).expect("parse source");
    let mir = nested::lower(&ast).expect("lower MIR");
    Program::new(mir).expect("prepare Program")
}

fn assert_matches_mir(program: &Program, entry: &str, args: &[Value]) {
    if !program.supports_cranelift_jit(entry) {
        panic!("{entry} should be Cranelift JIT eligible");
    }
    let mir = program.run_with_engine(entry, args, Options::default(), Engine::Mir);
    let jit = program.run_with_engine(entry, args, Options::default(), Engine::CraneliftJit);
    assert_eq!(jit.stats.backend, "cranelift-jit");
    assert!(!jit.stats.jit_unaccounted);
    assert_eq!(jit.error, mir.error, "{entry}({args:?}) error mismatch");
    assert_eq!(jit.reply, mir.reply, "{entry}({args:?}) reply mismatch");
    assert!(jit.stats.fuel_used > 0, "{entry}({args:?}) reported zero fuel");
}

#[test]
fn logical_memory_tracks_heterogeneous_and_recursive_active_frames() {
    let parsed = celc_parser::parse(r#"
        leaf(x:u64):u64 -> return (x+1)*2+3 .
        middle(x:u64):u64 -> if x<1 -> begin return 0 end end, return leaf(x) .
        entry():u64 -> first:u64=middle(2),second:u64=middle(first), print_bool(true), return second .
        recurse(n:u64):u64 -> if n<1 -> begin return n end end, return recurse(n-1)+1 .
        writer() -> print("must not run") .
        unit() -> writer() .
    "#).unwrap();
    let functions=nested::lower(&parsed).unwrap();
    let size=|name:&str| super::logical_frame_bytes(functions.iter().find(|f|f.name==name).unwrap());
    let expected=size("entry")+size("middle")+size("leaf");
    let recursion=size("recurse")*5;
    let unit=size("unit")+size("writer");
    let program=Program::new(functions).unwrap();
    let run=|entry:&str,params:&[Value],limit| program.run_with_engine(entry,params,
        Options{max_memory_bytes:limit,max_depth:16,..Options::default()}, Engine::CraneliftJit);
    let ok=run("entry",&[],expected);
    assert_eq!(ok.reply,Some(Value::U64(23)));
    assert_eq!(ok.stats.max_depth,3);
    assert_eq!(ok.stats.peak_memory_bytes,expected);
    let fail=run("entry",&[],expected-1);
    assert_eq!(fail.error,Some(Error::MemoryExceeded));
    assert!(fail.output.is_empty());
    let ok=run("recurse",&[Value::U64(4)],recursion);
    assert_eq!(ok.reply,Some(Value::U64(4)));
    assert_eq!(ok.stats.max_depth,5);
    assert_eq!(ok.stats.peak_memory_bytes,recursion);
    assert_eq!(run("recurse",&[Value::U64(4)],recursion-1).error,Some(Error::MemoryExceeded));
    let fail=run("unit",&[],unit-1);
    assert_eq!(fail.error,Some(Error::MemoryExceeded));
    assert!(fail.output.is_empty());
    let fail=run("unit",&[],unit+2);
    assert_eq!(fail.error,Some(Error::MemoryExceeded));
    assert!(fail.output.is_empty());
}

#[test]
fn allocations_inside_a_callee_share_its_active_frame_budget() {
    let program=build_program(r#"
        stash():u64 -> values:Vec<u64>=vec_with_capacity(256),vec_push(values,7),return len(values) .
        entry():u64 -> n:u64=stash(),print_bool(true),return n .
    "#);
    let run=|limit|program.run("entry",&[],Options{max_memory_bytes:limit,max_depth:16,..Options::default()});
    let ok=run(1<<20);
    assert_eq!(ok.reply,Some(Value::U64(1)));
    let peak=ok.stats.peak_memory_bytes;
    assert_eq!(run(peak).reply,ok.reply);
    let below=run(peak-1);
    assert_eq!(below.error,Some(Error::MemoryExceeded));
    assert!(below.output.is_empty());
}

#[test]
fn scalar_recursion_after_allocation_accounts_for_the_live_caller() {
    let program = build_program(r#"
        fib(n:u64):u64 ->
            if n<2 -> begin return n end end, return fib(n-1)+fib(n-2)
        .
        entry(n:u64):u64 ->
            first:u64=fib(n), values:Vec<u64>=vec_with_capacity(128),
            vec_push(values,first), return values[0]+fib(n)
        .
    "#);
    let run = |limit| program.run_with_engine("entry", &[Value::U64(7)], Options {
        max_memory_bytes: limit, ..Options::default()
    }, Engine::CraneliftJit);
    let ok = run(1 << 20);
    assert_eq!(ok.reply, Some(Value::U64(26)));
    assert_eq!(ok.stats.max_depth, 8);
    assert_eq!(run(ok.stats.peak_memory_bytes).reply, ok.reply);
    assert_eq!(run(ok.stats.peak_memory_bytes - 1).error, Some(Error::MemoryExceeded));
}

#[test]
fn host_word_vectors_preserve_capacity_tags_and_export_limits() {
    let program = build_program(r#"
        ints(v:Vec<i64>):Vec<i64> -> return v .
        bools(v:Vec<bool>):Vec<bool> -> return v .
        uints(v:Vec<u64>):Vec<u64> -> return v .
    "#);
    for (name, elements) in [
        ("ints", vec![Value::I64(-1),Value::I64(i64::MIN)]),
        ("bools", vec![Value::Bool(false),Value::Bool(true)]),
        ("uints", vec![Value::U64(0),Value::U64(u64::MAX)]),
        ("uints", vec![]),
    ] {
        let args = [Value::Vector { elements: elements.into(), capacity: 32 }];
        let run = |opts| program.run_with_engine(name, &args, opts, Engine::CraneliftJit);
        let ok = run(Options::default());
        assert_eq!(ok.reply.as_ref(), Some(&args[0]));
        assert_eq!(ok.stats.backend, "cranelift-jit");
        assert_eq!(run(Options { max_memory_bytes: ok.stats.peak_memory_bytes - 1,
            ..Options::default() }).error, Some(Error::MemoryExceeded));
    }
    let wrong = [Value::Vector { elements: vec![Value::Bool(true)].into(), capacity: 1 }];
    assert!(matches!(program.run_with_engine("uints", &wrong, Options::default(), Engine::CraneliftJit).error,
        Some(Error::InvalidValue(_))));
}

#[test]
fn ordered_map_traversal_preserves_sparse_order_and_detaches_mutable_values() {
    let program = build_program(r#"
        append_tail(v: Vec<i64>): u64 -> vec_push(v,99), return len(v) .
        read(): u64 ->
            first = vec_from([10,11]),
            second = vec_from([20,21]),
            third = vec_from([30,31]),
            table: Map<String,Vec<i64>> = map_new(),
            map_put(table,"a",first), map_put(table,"b",second), map_put(table,"c",third),
            map_remove(table,"b"),
            keys: Vec<String> = [key || key := value <- table],
            lengths: Vec<u64> = [append_tail(value) || key := value <- table],
            assert(str_eq(keys[0],"a")), assert(str_eq(keys[1],"c")),
            assert(lengths[0] == 3), assert(lengths[1] == 3),
            return case map_get(table,"c") of Some(original) -> len(original); None -> 0 end
        .
    "#);
    assert_matches_mir(&program,"read",&[]);
    assert_eq!(program.run_with_engine("read",&[],Options::default(),Engine::CraneliftJit).reply,
        Some(Value::U64(2)));
}

#[test]
fn final_map_index_checks_the_fuel_used_by_ordinal_lookup() {
    use nested::{BasicBlock, Exit, Function, Op, Reg, Signature};
    use celc_mir::sum_layout::ValueShape;

    let entry = ValueShape::Struct {
        name: "__cel_map_entry".into(),
        fields: vec![("key".into(), ValueShape::U64), ("value".into(), ValueShape::U64)],
    };
    let map = ValueShape::Map(Box::new(entry.clone()));
    let program = Program::new(vec![Function {
        name: "last_entry".into(),
        file: None,
        locations: vec![],const_tables:Vec::new(),borrowed_params:Vec::new(),
        signature: Signature {
            parameters: vec![map.clone(), ValueShape::U64],
            result: Some(entry.clone()),
        },
        parameters: vec![Reg(0), Reg(1)],
        kinds: vec![map, ValueShape::U64, entry],
        blocks: vec![BasicBlock {
            operations: vec![Op::Index { dest: Reg(2), source: Reg(0), index: Reg(1) }],
            exit: Some(Exit::Return(Reg(2))),
            fault_target: None,
        }],
        captures: vec![],
        recoverable: false,
    }]).unwrap();
    let args = [
        Value::Map((0..16).map(|index| (Value::U64(index), Value::U64(index))).collect()),
        Value::U64(15),
    ];
    let complete = program.run_with_engine("last_entry", &args, Options::default(), Engine::CraneliftJit);
    assert_eq!(complete.error, None);
    assert_eq!(complete.stats.backend, "cranelift-jit");
    assert!(complete.stats.fuel_used > 0);
}

#[test]
fn private_batch_reuse_preserves_capacity_snapshots_and_aliases() {
    let program = build_program(r#"
        struct Pair { x:u64, y:u64 }
        batch(n:u64):u64 ->
            v:Vec<Pair> = vec_new(), count:u64 = 0, i:u64 = 0,
            while i<n {
                vec_push(v,Pair{x:i,y:1}),
                if len(v)==16 -> begin
                    for p in v { count += p.y },
                    v=vec_new(), count += vec_capacity(v)
                end end,
                i+=1
            },
            return count+len(v)
        .
        alias():u64 ->
            v:Vec<u64> = vec_new(), vec_push(v,41), saved=v,
            v=vec_new(), vec_push(v,1), return saved[0]+v[0]
        .
        snapshot():u64 ->
            v:Vec<u64> = vec_new(), vec_push(v,2), vec_push(v,3), total:u64=0,
            for x in v { v[1]=7, total+=x },
            return total+v[1]
        .
        bytes(b:Binary,i:i64):u64 ->
            binary_push(b,255), return len(b)+b[i]
        .
        empty_binaries(n:u64):u64 ->
            i:u64=0, b:Binary=<<>>,
            while i<n { b=<<>>, i+=1 },
            return len(b)
        .
    "#);
    for (name,expected) in [("alias",42),("snapshot",12)] {
        let out=program.run_with_engine(name,&[],Options::default(),Engine::CraneliftJit);
        assert_eq!(out.reply,Some(Value::U64(expected)));
        assert_eq!(out.stats.backend,"cranelift-jit");
    }
    for i in [0,3] {
        assert_matches_mir(&program,"bytes",&[Value::Bytes(vec![1,2,3].into()),Value::I64(i)]);
    }
    for i in [-1,4] {
        let out=program.run_with_engine("bytes",&[Value::Bytes(vec![1,2,3].into()),Value::I64(i)],Options::default(),Engine::CraneliftJit);
        assert!(matches!(out.error,Some(Error::InvalidValue(_))));
    }
    let out=program.run_with_engine("batch",&[Value::U64(16_384)],
        Options { max_memory_bytes: 32*1024, ..Options::default() },Engine::CraneliftJit);
    assert_eq!(out.error,None);
    assert_eq!(out.reply,Some(Value::U64(16_384)));
    assert_eq!(out.stats.backend,"cranelift-jit");
    let limited=program.run_with_engine("empty_binaries",&[Value::U64(16_384)],
        Options { max_memory_bytes: 32*1024, ..Options::default() },Engine::CraneliftJit);
    assert_eq!(limited.error,Some(Error::MemoryExceeded));
    assert_eq!(limited.stats.backend,"cranelift-jit");
}

#[test]
fn mixed_width_heap_cells_keep_stable_payloads_as_the_arena_grows() {
    let p = build_program(r#"
        struct Wide { a:u64, b:u64, c:u64, d:u64, e:u64, f:u64 }
        boxes(n:u64):Result<u64,String> ->
            first:Heap<Wide>=heap_new(Wide{a:11,b:12,c:13,d:14,e:15,f:16})?,
            small:Heap<u64>=heap_new(7)?,
            i:u64=0, total:u64=0,
            while i<n {
                other:Owned<Wide>=own_new(Wide{a:i,b:2,c:3,d:4,e:5,f:i})?,
                value:Wide=own_unbox(other)?,
                total+=value.f, i+=1
            },
            x:Wide=heap_unbox(first)?, y:Wide=heap_unbox(first)?,
            return Ok(total+x.a+y.f+heap_unbox(small)?)
        .
    "#);
    // The first two shared cells stay live across successive arena reallocations.
    for n in [0, 1, 128, 254, 255, 511] {
        assert_matches_mir(&p, "boxes", &[Value::U64(n)]);
    }
    let limited = p.run_with_engine("boxes", &[Value::U64(8192)],
        Options { max_memory_bytes: 32*1024, ..Options::default() }, Engine::CraneliftJit);
    assert_eq!(limited.error, Some(Error::MemoryExceeded));
}

#[test]
fn wide_records_cross_host_and_internal_calls_and_collection_scratch() {
    let fields = (0..20).map(|i| format!("f{i}:u64")).collect::<Vec<_>>().join(",");
    let source = format!("struct Row {{ {fields} }}
        combine(a:Row,b:Row):Row ->
            table:Map<u64,Row>=map_new(), map_put(table,7,b),
            items:Vec<Row>=vec_new(), vec_push(items,a),
            hit=map_get(table,7),
            row=case hit of Some(found)->found; None->a end,
            row.f19=row.f19+items[0].f18, return row.
        outer(a:Row,b:Row):Row -> return combine(a,b).");
    let funcs = nested::lower(&celc_parser::parse(&source).unwrap()).unwrap();
    let entry = funcs.iter().find(|f| f.name == "outer").unwrap();
    let image = super::CompiledProgram::compile(entry, |name| funcs.iter().find(|f| f.name == name)).unwrap();
    let row = |n: u64| Value::Record((0..20).map(|i| Value::U64(n+i)).collect());
    let args = [row(0), row(100)];
    let mut expected = row(100);
    let Value::Record(values) = &mut expected else { unreachable!() };
    values[19] = Value::U64(137);
    let run = |args: &[Value], options| image.run("outer", args, &options,
        || panic!("test platform provides stack bounds")).unwrap();
    assert_eq!(run(&args, Options::default()).reply, Some(expected));
    assert!(matches!(run(&args[..1], Options::default()).error, Some(Error::InvalidValue(_))));
    assert!(matches!(run(&[Value::Bool(false), row(100)], Options::default()).error, Some(Error::InvalidValue(_))));
    let small = Options { max_memory_bytes: 256, ..Options::default() };
    assert_eq!(run(&args, small).error, Some(Error::MemoryExceeded));
    assert_matches_mir(&Program::new(funcs).unwrap(), "outer", &args);
}

#[test]
fn exporting_a_vec_checks_the_host_result_memory_budget() {
    let program = build_program("build():Vec<u64> ->
        v:Vec<u64>=vec_new(), i:u64=0,
        while i<512 {vec_push(v,i), i+=1},
        print_bool(true), return v
    .");
    let run = |opts| program.run_with_engine("build", &[], opts, Engine::CraneliftJit);
    let ok = run(Options::default());
    assert_eq!(ok.error, None);
    let over = run(Options { max_memory_bytes: ok.stats.peak_memory_bytes - 1, ..Options::default() });
    assert_eq!(over.stats.backend, "cranelift-jit");
    assert_eq!(over.error, Some(Error::MemoryExceeded));
    assert_eq!(over.output, b"1");
}

#[test]
fn heap_snapshots_preserve_more_than_255_flattened_slots() {
    let fields = (0..32).map(|i| format!("b{i}:bool")).collect::<Vec<_>>().join(",");
    let groups = (0..9).map(|i| format!("g{i}:Flags")).collect::<Vec<_>>().join(",");
    let source = format!("struct Flags {{ {fields} }} struct Wide {{ {groups} }}
        inner(w:Wide):Result<bool,String> ->
            h:Heap<Wide>=heap_new(w)?, value:Wide=heap_unbox(h)?, return Ok(value.g8.b31).");
    let program = build_program(&source);
    let group = |last| Value::Record((0..32).map(|i| Value::Bool(last && i==31)).collect());
    let args = [Value::Record((0..9).map(|i| group(i == 8)).collect())];
    assert_matches_mir(&program, "inner", &args);
    let out = program.run_with_engine("inner", &args, Options::default(), Engine::CraneliftJit);
    assert_eq!(out.reply, Some(Value::Ok(Box::new(Value::Bool(true)))));
}

#[test]
fn wide_mutual_recursion_with_a_large_depth_budget_preserves_the_native_abi() {
    let fields = (0..20).map(|i| format!("f{i}:u64")).collect::<Vec<_>>().join(",");
    let source = format!("struct Row {{ {fields} }}
        first(row:Row,n:u64):u64 ->
            print_u64(n),
            if n==0 -> begin return row.f19 end end,
            return second(row,n-1)+row.f18.
        second(row:Row,n:u64):u64 ->
            if n==0 -> begin return row.f1 end end,
            return first(row,n-1)+row.f2.");
    let funcs = nested::lower(&celc_parser::parse(&source).unwrap()).unwrap();
    let program = Program::new(funcs).unwrap();
    program.prepare_jit("first").unwrap();
    let row = Value::Record((0..20).map(Value::U64).collect());
    let args = [row, Value::U64(4)];
    let options = Options { max_depth: usize::MAX, ..Options::default() };
    let out = program.run_with_engine("first", &args, options, Engine::CraneliftJit);
    assert_eq!(out.stats.backend, "cranelift-jit");
    assert_eq!(out.stats.jit_frames, "native-stack");
    assert_eq!(out.error, None);
    assert_eq!(out.reply, Some(Value::U64(59)));
    assert_eq!(out.output, b"420");
}

#[test]
fn real_stack_growth_preserves_outputs_budgets_and_tagged_returns() {
    let program = build_program(r#"
        walk(n:u64):Result<u64,u64> ->
            if n==0 -> begin print_u64(7), return Err(9) end end,
            r:Result<u64,u64>=walk(n-1),
            return case r of Ok(x)->Ok(x); Err(x)->Err(x+1) end
        ."#);
    program.prepare_jit("walk").unwrap();
    let args = [Value::U64(12_000)];
    let options = Options { max_depth: usize::MAX, ..Options::default() };
    let reference = program.run("walk", &args, options.clone());
    assert_eq!(reference.reply, Some(Value::Err(Box::new(Value::U64(12_009)))));
    assert_eq!(reference.output, b"7");
    std::thread::Builder::new().stack_size(512 * 1024).spawn(move || {
        let run = |opts| program.run("walk", &args, opts);
        let out = run(options.clone());
        assert_eq!(out, reference);
        assert_eq!(out.stats.max_depth, 12_001);
        assert!(out.stats.fuel_used > 0);
        assert_eq!(run(Options { max_depth: 12_000, ..options.clone() }).error, Some(Error::DepthExceeded));
        let tight = run(Options { max_memory_bytes: out.stats.peak_memory_bytes/2, ..options });
        assert_eq!(tight.error, Some(Error::MemoryExceeded));
        assert!(tight.output.is_empty());
    }).unwrap().join().unwrap();
}

#[test]
fn recursive_result_returns_keep_guest_tags_separate_from_vm_faults() {
    let program = build_program(r#"
        descend(n:u64, value:u64, reject:bool):Result<u64,u64> ->
            if n == 0 -> begin
                if reject -> begin return Err(value) end end,
                return Ok(value + 1)
            end end,
            previous:u64 = descend(n - 1, value, reject)?,
            return Ok(previous + 1)
        .
        inspect(n:u64, value:u64, reject:bool):u64 ->
            return case descend(n,value,reject) of Ok(x)->x; Err(_)->37 end
        .
        enum Mode { Empty, Small(u64), Large(u64) }
        choose(x:u64):Mode ->
            print_bool(true),
            return Mode::Large(x)
        .
        untag(x:u64):u64 ->
            return case choose(x) of Mode::Empty->0; Mode::Small(_)->1; Mode::Large(v)->v end
        .
    "#);
    for (value, reject) in [(40, false), (u64::MAX, true), (u64::MAX, false)] {
        let args = [Value::U64(4), Value::U64(value), Value::Bool(reject)];
        for entry in ["descend", "inspect"] {
            assert_matches_mir(&program, entry, &args);
            let run = |options| program.run_with_engine(entry, &args, options, Engine::CraneliftJit);
            assert_eq!(run(Options { max_depth: 2, ..Options::default() }).error, Some(Error::DepthExceeded));
        }
    }
    for entry in ["choose", "untag"] {
        assert_matches_mir(&program, entry, &[Value::U64(u64::MAX)]);
    }
}

#[test]
fn packed_push_length_survives_growth_clear_and_a_live_alias() {
    let program = build_program(r#"
        struct Pair { a:u64, b:u64 }
        collect(n:u64):u64 ->
            v:Vec<Pair>=vec_new(), i:u64=0, total:u64=0,
            while i<n {
                vec_push(v,Pair{a:i,b:7}),
                total+=len(v),
                if len(v)==9 -> begin v=vec_new() end end,
                i+=1
            },
            snapshot=v,
            vec_push(v,Pair{a:1,b:2}),
            return total + len(v)*1000 + len(snapshot)
        .
        grow(n:u64):u64 ->
            v:Vec<Pair>=vec_new(), i:u64=0,
            while i<n { vec_push(v,Pair{a:i,b:1}), i=len(v) },
            return i
        .
    "#);
    for n in [0, 1, 8, 9, 10, 31] {
        let args = [Value::U64(n)];
        assert_matches_mir(&program, "collect", &args);
    }
    let run = |options| program.run_with_engine("grow", &[Value::U64(129)], options, Engine::CraneliftJit);
    let ok = run(Options::default());
    assert_eq!(ok.reply, Some(Value::U64(129)));
    let peak = ok.stats.peak_memory_bytes;
    assert_eq!(run(Options { max_memory_bytes: peak, ..Options::default() }).reply, ok.reply);
    let tight = run(Options { max_memory_bytes: peak - 1, ..Options::default() });
    assert_eq!(tight.reply, ok.reply);
    assert!(tight.stats.peak_memory_bytes < peak);
    let insufficient = run(Options { max_memory_bytes: 129 * 2 * 8 - 1, ..Options::default() });
    assert_eq!(insufficient.error, Some(Error::MemoryExceeded));
}

#[test]
fn scalar_leaf_calls_preserve_depth_fuel_and_arithmetic_faults() {
    let program=build_program("inc(x:u64):u64 -> return x+1. twice(x:u64):u64 -> return inc(inc(x)).");
    let run=|x,opts|program.run_with_engine("twice",&[Value::U64(x)],opts,Engine::CraneliftJit);
    let ok=run(40,Options::default());
    assert_eq!(ok.reply,Some(Value::U64(42)));
    assert_eq!(ok.stats.max_depth,2);
    assert_eq!(run(40,Options{max_depth:1,..Options::default()}).error,Some(Error::DepthExceeded));
    assert_matches_mir(&program,"twice",&[Value::U64(u64::MAX-1)]);
}

#[test]
fn inlined_record_branches_preserve_errors_depth_and_fuel() {
    let program = build_program(r#"
        struct Row { value:u64, enabled:bool }
        score(row:Row):Result<u64,u64> ->
            if row.enabled -> begin return Ok(row.value+1) end end,
            return Err(row.value)
        .
        entry(x:u64, enabled:bool):u64 ->
            row:Row=Row{value:x,enabled:enabled},
            return case score(row) of Ok(v)->v; Err(_)->0 end
        .
    "#);
    for (x, enabled) in [(40, true), (40, false), (u64::MAX, true), (u64::MAX, false)] {
        assert_matches_mir(&program, "entry", &[Value::U64(x), Value::Bool(enabled)]);
    }
    let run = |options| program.run_with_engine("entry", &[Value::U64(40), Value::Bool(true)],
        options, Engine::CraneliftJit);
    let ok = run(Options::default());
    let peak = ok.stats.peak_memory_bytes;
    assert_eq!(run(Options { max_memory_bytes: peak, ..Options::default() }).reply, ok.reply);
    assert_eq!(run(Options { max_memory_bytes: peak - 1, ..Options::default() }).error,
        Some(Error::MemoryExceeded));
    assert_eq!(ok.stats.max_depth, 2);
    assert_eq!(run(Options { max_depth: 1, ..Options::default() }).error, Some(Error::DepthExceeded));
}

#[test]
fn inlined_result_loop_admits_frames_only_when_called() {
    let ast = celc_parser::parse(r#"
        struct Row { value:u64, enabled:bool }
        bump(x:u64):u64 -> return x+1 .
        score(row:Row):Result<u64,u64> ->
            if row.enabled -> begin return Ok(row.value*3+1) end end,
            return Err(row.value)
        .
        entry(n:u64, value:u64, enabled:bool):u64 ->
            total=value,
            i:u64=0,
            while i<n {
                if i<2 -> begin total=bump(total) end;
                _ -> begin
                    row=Row{value:total,enabled:enabled},
                    total=case score(row) of Ok(v)->v; Err(v)->v+2 end
                end end,
                i+=1
            },
            return total
        .
    "#).unwrap();
    let functions = nested::lower(&ast).unwrap();
    let bytes = |name| super::logical_frame_bytes(functions.iter().find(|f| f.name == name).unwrap());
    let entry_bytes = bytes("entry");
    let small_peak = entry_bytes + bytes("bump");
    let large_peak = entry_bytes + bytes("score");
    assert!(small_peak < large_peak);
    let program = Program::new(functions).unwrap();
    let run = |n, value, enabled, options| program.run_with_engine("entry",
        &[Value::U64(n), Value::U64(value), Value::Bool(enabled)], options, Engine::CraneliftJit);

    // Host arguments are also checked against the quota before the guest
    // starts. This limit admits the arguments but not the smallest callee.
    let zero = run(0, 4, true, Options { max_depth: 1, max_memory_bytes: small_peak - 1,
        ..Options::default() });
    assert_eq!(zero.reply, Some(Value::U64(4)), "{:?}", zero.error);
    assert_eq!(zero.stats.max_depth, 1);
    assert_eq!(zero.stats.peak_memory_bytes, entry_bytes);
    let small = run(2, 4, true, Options { max_memory_bytes: small_peak, ..Options::default() });
    assert_eq!(small.reply, Some(Value::U64(6)));
    assert_eq!(small.stats.peak_memory_bytes, small_peak);
    assert_eq!(run(1, 4, true, Options { max_depth: 1, ..Options::default() }).error,
        Some(Error::DepthExceeded));
    let too_small = run(3, 4, true, Options { max_memory_bytes: small_peak, ..Options::default() });
    assert_eq!(too_small.error, Some(Error::MemoryExceeded));
    assert_eq!(too_small.stats.peak_memory_bytes, small_peak);

    for enabled in [true, false] {
        let ok = run(5, 4, enabled, Options { max_memory_bytes: large_peak, ..Options::default() });
        assert_eq!(ok.stats.backend, "cranelift-jit");
        assert_eq!(ok.reply, Some(Value::U64(if enabled { 175 } else { 12 })));
        assert_eq!(ok.stats.max_depth, 2);
        assert_eq!(ok.stats.peak_memory_bytes, large_peak);
        assert!(ok.stats.fuel_used > 0);
    }

    let long = run(32_768, 4, false, Options::default());
    assert_eq!(long.reply, Some(Value::U64(65_538)));
    assert!(long.stats.fuel_used > super::FUEL_SLICE as u64);

    let seed = u64::MAX / 3;
    let arithmetic = run(3, seed, true, Options::default());
    assert_eq!(arithmetic.error, Some(Error::Runtime(crate::Fault::Arithmetic)));
    assert_matches_mir(&program, "entry", &[Value::U64(3), Value::U64(seed), Value::Bool(false)]);
}

#[test]
fn conditional_increment_and_recursive_base_preserve_faults() {
    let p=build_program(r#"
        choose(x:u64,flag:bool):u64 ->
            lo:u64=0, hi=x,
            if flag -> begin lo=x+1, hi=lo end; _ -> begin lo=x end end,
            return hi-lo
        .
        fib(n:u64):u64 ->
            if n<2 -> begin return n end end,
            return fib(n-1)+fib(n-2)
        .
    "#);
    for flag in [false,true] {
        assert_matches_mir(&p,"choose",&[Value::U64(u64::MAX),Value::Bool(flag)]);
    }
    let run=|opts|p.run_with_engine("fib",&[Value::U64(3)],opts,Engine::CraneliftJit);
    let ok=run(Options::default());
    assert_eq!(ok.reply,Some(Value::U64(2)));
    assert_eq!(ok.stats.max_depth,3);
    assert_eq!(run(Options{max_depth:2,..Options::default()}).error,Some(Error::DepthExceeded));
}

#[test]
fn consecutive_inline_calls_check_the_largest_active_leaf_and_charge_each_call() {
    let ast = celc_parser::parse(r#"
        small(x:u64):u64 -> return x+1 .
        large(x:u64):u64 -> return (x+2)*3+4 .
        entry(x:u64):u64 -> return small(large(small(x))) .
    "#).unwrap();
    let functions = nested::lower(&ast).unwrap();
    let bytes = |name| super::logical_frame_bytes(functions.iter().find(|f| f.name == name).unwrap());
    assert!(bytes("small") < bytes("large"));
    let peak = bytes("entry") + bytes("large");
    let program = Program::new(functions).unwrap();
    let run = |options| program.run_with_engine("entry", &[Value::U64(1)], options, Engine::CraneliftJit);
    let ok = run(Options { max_memory_bytes: peak, ..Options::default() });
    assert_eq!(ok.reply, Some(Value::U64(17)));
    assert_eq!(ok.stats.peak_memory_bytes, peak);
    assert_eq!(ok.stats.max_depth, 2);
    assert_eq!(run(Options { max_memory_bytes: peak - 1, ..Options::default() }).error, Some(Error::MemoryExceeded));
}

#[test]
fn codecs_match_mir_for_valid_inputs_errors_and_limits() {
    let program = build_program(r#"
        encode(s: String): Binary -> return std::text::encode_utf8(s) .
        decode(b: Binary): Result<String,String> -> return std::text::decode_utf8(b) .
        hex(b: Binary): String -> return std::binary::hex_encode(b) .
        unhex(s: String): Result<Binary,String> -> return std::binary::hex_decode(s) .
        parse(s: String): Result<Json,String> -> return std::json::parse(s) .
    "#);
    for (name, arg) in [
        ("encode", Value::Text("中文🌍".into())),
        ("decode", Value::Bytes("中文🌍".as_bytes().to_vec().into())),
        ("decode", Value::Bytes(vec![0xff].into())),
        ("hex", Value::Bytes(vec![0, 0xab, 0xff].into())),
        ("unhex", Value::Text("00aBff".into())),
        ("unhex", Value::Text("fg".into())),
        ("parse", Value::Text(r#"{"list":[1,true]}"#.into())),
        ("parse", Value::Text("{".into())),
    ] {
        assert_matches_mir(&program, name, &[arg]);
    }
    for text in ["+a", "00+a"] {
        for engine in [Engine::Mir, Engine::CraneliftJit] {
            let out = program.run_with_engine("unhex", &[Value::Text(text.into())], Options::default(), engine);
            assert_eq!(out.error, None);
            assert_eq!(out.reply, Some(Value::Err(Box::new(Value::Text("invalid hex".into())))));
            if engine == Engine::CraneliftJit { assert_eq!(out.stats.backend, "cranelift-jit"); }
        }
    }
    let input = [Value::Bytes(vec![42; 1024].into())];
    for engine in [Engine::Mir, Engine::CraneliftJit] {
        let out = program.run_with_engine("hex", &input, Options { max_memory_bytes: 8192, ..Options::default() }, engine);
        assert_eq!(out.error, Some(Error::MemoryExceeded));
    }
    // Hex encoding crosses the former 512KiB cap consistently across MIR and Cranelift JIT.
    let large = [Value::Bytes(vec![0; celc_mir::codecs::MAX_BYTES / 2 + 1].into())];
    for engine in [Engine::Mir, Engine::CraneliftJit] {
        let options = Options { max_memory_bytes: 64 << 20, ..Options::default() };
        let out = program.run_with_engine("hex", &large, options, engine);
        assert_eq!(out.error, None);
    }
}

#[test]
fn every_standard_value_primitive_runs_on_cranelift() {
    use celc_parser::value_builtins::{signature, NAMES};

    fn type_name(ty: &celc_parser::Type) -> String {
        if ty.arguments.is_empty() {
            return ty.name.clone();
        }
        let parameters: Vec<_> = ty.arguments.iter().map(type_name).collect();
        if ty.name == celc_parser::TUPLE_TYPE { return format!("{{{}}}", parameters.join(", ")); }
        format!("{}<{}>", ty.name, parameters.join(", "))
    }
    fn json(text: &str) -> Value {
        Value::Record(vec![Value::Text(text.into())])
    }
    fn arguments(name: &str, types: &[celc_parser::Type]) -> Vec<Value> {
        types.iter().enumerate().map(|(i, ty)| match ty.name.as_str() {
            "u64" if name == "std::http::build_response" => Value::U64(200),
            "u64" => Value::U64(match (name, i) {
                ("std::http::decode_chunked", _) => 32,
                ("std::binary::read_i64", 2) => 8,
                ("std::binary::encode_float", 1) => 64,
                ("std::binary::read_f64", 2) => 32,
                ("std::binary::encode_utf8_char" | "std::binary::encode_utf16_char" | "std::binary::encode_utf32_char", 0) => 65,
                _ => 0,
            }),
            "atom" => Value::Atom(match name {
                "std::text::split" | "std::text::replace" | "std::string::split" | "std::string::replace" => "all",
                "std::calendar::parse_rfc3339" | "std::calendar::format_rfc3339" | "std::time::convert" => "second",
                _ => "big",
            }.into()),
            "f64" => Value::Float(FloatValue::F64(1.25f64.to_bits())),
            "i64" => Value::I64(-5),
            "bool" => Value::Bool(true),
            "String" => Value::Text(match (name, i) {
                ("std::binary::base64_decode", _) => "+/8=",
                ("std::binary::base64url_decode", _) => "-_8",
                ("std::binary::hex_decode", _) => "00ff",
                ("std::json::parse", _) => r#"{"x":1}"#,
                ("std::config::parse", _) => "x=1",
                ("std::http::build_request", 0) => "POST",
                ("std::http::build_request", 1) => "/echo",
                ("std::http::build_request", 2) => "localhost",
                ("std::http::header", _) => "Host",
                _ => "x",
            }.into()),
            "Binary" => Value::Bytes(match name {
                "std::http::parse_head" | "std::http::parse_request" =>
                    b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n".as_slice(),
                "std::http::parse_response_head" | "std::http::parse_response" =>
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".as_slice(),
                "std::http::chunk_size" => b"2",
                "std::http::decode_chunked" => b"2\r\nok\r\n0\r\n\r\n",
                "std::binary::read_f64" | "std::binary::unpack_u64" => b"12345678",
                _ => b"ok",
            }.to_vec().into()),
            "Json" => json(match name {
                "std::http::build_request" | "std::http::build_response" => "{}",
                "std::http::header" => r#"{"headers":{"host":"localhost"}}"#,
                "std::json::at" => "[42]",
                "std::json::as_string" => r#""x""#,
                "std::json::as_i64" | "std::json::as_u64" => "42",
                "std::json::as_f64" => "1.25",
                "std::json::as_bool" => "true",
                "std::json::is_null" => "null",
                "std::config::boolean" => r#"{"x":"yes"}"#,
                _ => r#"{"x":"1"}"#,
            }),
            "Vec" => {
                let value = if matches!(name,"std::term::encode_tokens" | "std::term::iolist_size" | "std::term::iolist_to_binary") {
                    return Value::Vector { capacity: 1, elements: vec![Value::Ok(Box::new(Value::Record(vec![
                        Value::U64(8), Value::U64(0), Value::I64(0), Value::Float(FloatValue::F64(0)),
                        Value::Atom("nil".into()), Value::Text(String::new()), Value::Bytes(vec![].into()),
                    ])))].into() };
                } else if ty.arguments[0].name=="String" {
                    Value::Text("x".into())
                } else if name == "std::term::decode_tokens" {
                    Value::Atom("ok".into())
                } else if name == "std::binary::concat_parts" {
                    Value::Bytes(vec![0, 255].into())
                } else if name == "std::zip::create" {
                    Value::Record(vec![Value::Text("a.txt".into()), Value::Bytes(vec![1, 2].into())])
                } else if name == "std::uri::compose_query" {
                    Value::Record(vec![Value::Text("a".into()), Value::Text("1&2".into())])
                } else {
                    json(r#"{"k":1}"#)
                };
                Value::Vector { elements: vec![value.clone(), value].into(), capacity: 2 }
            }
            "Map" => Value::Map(vec![(Value::Text("x".into()), json("42"))].into()),
            _ => panic!("uncovered input type {ty:?} for {name}"),
        }).collect()
    }

    for &name in NAMES {
        let (inputs, output) = signature(name).unwrap();
        let args = arguments(name, &inputs);
        let vars: Vec<_> = (0..inputs.len()).map(|i| format!("p{i}")).collect();
        let params: Vec<_> = vars.iter().zip(&inputs)
            .map(|(var, ty)| format!("{var}: {}", type_name(ty))).collect();
        let source = format!(
            "entry({}): {} -> return {name}({}).",
            params.join(", "), type_name(&output), vars.join(", "),
        );
        let program = build_program(&source);
        assert!(program.supports_cranelift_jit("entry"), "{name}");
        let mir = program.run_with_engine("entry", &args, Options::default(), Engine::Mir);
        let jit = program.run_with_engine("entry", &args, Options::default(), Engine::CraneliftJit);
        assert_eq!(mir.error, None, "{name}");
        assert!(mir.reply.is_some(), "{name}");
        assert_eq!(jit.stats.backend, "cranelift-jit", "{name}");
        assert_eq!(jit.error, None, "{name}");
        assert_eq!(jit.reply, mir.reply, "{name}");
    }
}

#[test]
fn binary_concat_codec_preserves_arguments_and_limits_on_cranelift() {
    let program = build_program(r#"
        concat(a: Binary, b: Binary): Result<Binary,String> ->
            return std::binary::concat(a, b)
        .
        aliases(value: Binary): Result<Binary,String> ->
            return std::binary::concat(value, value)
        .
    "#);
    assert_matches_mir(&program, "aliases", &[Value::Bytes(vec![0, 255].into())]);
    let half = celc_mir::codecs::MAX_BYTES / 2;
    let at_limit = [Value::Bytes(vec![0; half].into()), Value::Bytes(vec![1; half].into())];
    assert_matches_mir(&program, "concat", &at_limit);
    let beyond_old_cap = [Value::Bytes(vec![0; half].into()), Value::Bytes(vec![1; half + 1].into())];
    let mir = program.run_with_engine("concat", &beyond_old_cap, Options::default(), Engine::Mir);
    let jit = program.run_with_engine("concat", &beyond_old_cap, Options::default(), Engine::CraneliftJit);
    assert_eq!(mir.error, None);
    assert_eq!(jit.error, mir.error);
    assert_eq!(jit.reply, mir.reply);
    assert_eq!(jit.stats.backend, "cranelift-jit");
    let inputs = [Value::Bytes(vec![0; 1024].into()), Value::Bytes(vec![1; 1024].into())];
    let jit = program.run_with_engine("concat", &inputs, Options { max_memory_bytes: 8192, ..Options::default() }, Engine::CraneliftJit);
    assert_eq!(jit.error, Some(Error::MemoryExceeded));
    assert_eq!(jit.stats.backend, "cranelift-jit");
}

#[test]
fn aggregate_codec_preflights_repeated_buffer_handles() {
    let program = build_program(r#"
        join(bytes: Binary): Result<Binary,String> ->
            parts: Vec<Binary> = vec_new(),
            vec_push(parts, bytes),
            vec_push(parts, bytes),
            return std::binary::concat_parts(parts)
        .
    "#);
    let inputs = [Value::Bytes(vec![9; 1024].into())];
    assert_matches_mir(&program, "join", &inputs);
    let options = Options { max_memory_bytes: 32 * 1024, ..Options::default() };
    let jit = program.run_with_engine("join", &inputs, options, Engine::CraneliftJit);
    assert_eq!(jit.stats.backend, "cranelift-jit");
    assert_eq!(jit.error, Some(Error::MemoryExceeded));
}

#[test]
fn tcp_wait_resumes_into_a_cranelift_codec_segment() {
    use crate::owned_async::{Executable, Frame, Options as AsyncOptions, Poll};
    use cel_code_lifetime::CodeImage;

    let ast = celc_parser::parse(r#"
        async join(socket: u64, left: Binary): Result<Binary,String> ->
            right = (await std::net::tcp_read(socket, 32))?,
            return std::binary::concat(left, right)
        .
    "#).unwrap();
    let plan = Arc::new(celc_async_mir::owned::lower_program(&ast, "join").unwrap());
    let executable = Executable::prepare(plan).unwrap();
    let image = Arc::new(CodeImage::new(1, [8; 32], 1, ()));
    let mut frame = Frame::with_executable(
        image,
        Arc::clone(&executable),
        &[Value::U64(1), Value::Bytes(vec![1, 2].into())],
        AsyncOptions::default(),
    ).unwrap();
    // Even a single scheduling tick runs native code before the socket wait.
    assert_eq!(frame.poll(1), Poll::Yielded);
    assert_eq!(frame.statistics().backend, "cranelift-jit");
    let Poll::Awaiting(ticket) = frame.poll(64) else { panic!("expected socket wait") };
    let request = frame.take_request().unwrap();
    assert_eq!(request.callee, "std::net::tcp_read");
    assert_eq!(request.arguments, [Value::U64(1), Value::U64(32)]);
    assert!(executable.is_jit_compiled("join"));
    frame.resume(ticket, Some(Value::Ok(Box::new(Value::Bytes(vec![3].into()))))).unwrap();
    let finished = (0..16).map(|_| frame.poll(4096)).find(|poll| *poll != Poll::Yielded);
    assert_eq!(finished, Some(Poll::Complete(Some(Value::Ok(Box::new(Value::Bytes(vec![1, 2, 3].into())))))));
    assert_eq!(frame.statistics().backend, "cranelift-jit");
}

#[test]
fn loops_recursion_and_mutual_recursion_match_mir() {
    let program = build_program(
        r#"
        loop_sum(n: u64, seed: u64): u64 ->
            i: u64 = 0,
            total: u64 = seed,
            while i < n {
                total += i,
                i += 1
            },
            return total
        .
        fib(n: u64): u64 ->
            if n <= 1 -> begin return n end end,
            return fib(n - 1) + fib(n - 2)
        .
        is_even(n: u64): bool ->
            if n == 0 -> begin return true end end,
            return is_odd(n - 1)
        .
        is_odd(n: u64): bool ->
            if n == 0 -> begin return false end end,
            return is_even(n - 1)
        .
        "#,
    );
    assert_matches_mir(&program, "loop_sum", &[Value::U64(1000), Value::U64(7)]);
    assert_matches_mir(&program, "fib", &[Value::U64(14)]);
    assert_matches_mir(&program, "is_even", &[Value::U64(10)]);
    assert_matches_mir(&program, "is_even", &[Value::U64(11)]);
}

#[test]
fn checked_integer_arithmetic_and_bitwise_match_mir() {
    let program = build_program(
        r#"
        add_i(a: i64, b: i64): i64 -> return a + b .
        sub_u(a: u64, b: u64): u64 -> return a - b .
        mul_i(a: i64, b: i64): i64 -> return a * b .
        div_i(a: i64, b: i64): i64 -> return a / b .
        rem_i(a: i64, b: i64): i64 -> return a % b .
        neg_i(a: i64): i64 -> return -a .
        shl_i(a: i64, b: i64): i64 -> return a bsl b .
        shr_i(a: i64, b: i64): i64 -> return a bsr b .
        bits_u(a: u64, b: u64): u64 -> return ((a band b) bor (a bxor b)) bxor (bnot a) .
        "#,
    );
    assert_matches_mir(&program, "add_i", &[Value::I64(10), Value::I64(-3)]);
    assert_matches_mir(&program, "add_i", &[Value::I64(i64::MAX), Value::I64(1)]);
    assert_matches_mir(&program, "sub_u", &[Value::U64(3), Value::U64(5)]);
    assert_matches_mir(&program, "mul_i", &[Value::I64(i64::MAX), Value::I64(2)]);
    assert_matches_mir(&program, "div_i", &[Value::I64(10), Value::I64(0)]);
    assert_matches_mir(&program, "div_i", &[Value::I64(i64::MIN), Value::I64(-1)]);
    assert_matches_mir(&program, "rem_i", &[Value::I64(i64::MIN), Value::I64(-1)]);
    assert_matches_mir(&program, "rem_i", &[Value::I64(-17), Value::I64(5)]);
    assert_matches_mir(&program, "neg_i", &[Value::I64(i64::MIN)]);
    assert_matches_mir(&program, "neg_i", &[Value::I64(42)]);
    assert_matches_mir(&program, "shl_i", &[Value::I64(1), Value::I64(63)]);
    assert_matches_mir(&program, "shl_i", &[Value::I64(1), Value::I64(64)]);
    assert_matches_mir(&program, "shl_i", &[Value::I64(1), Value::I64(-1)]);
    assert_matches_mir(&program, "shr_i", &[Value::I64(-16), Value::I64(2)]);
    assert_matches_mir(&program, "shr_i", &[Value::I64(16), Value::I64(64)]);
    assert_matches_mir(&program, "bits_u", &[Value::U64(0xF0F0_1234), Value::U64(0x0FF0_5678)]);
}

#[test]
fn floats_structs_and_sums_match_mir() {
    let program = build_program(
        r#"
        struct Point { x: i64, y: i64 }
        enum Choice { Empty, Pair(Point), Flag(bool) }

        float_ops(a: f64, b: f64): f64 ->
            c: f64 = (a + b) * (a - b) / b,
            return c % 3.5
        .
        float_eq(a: f64, b: f64): bool -> return a == b .
        move_point(p: Point, dx: i64): Point ->
            q: Point = p,
            q.x = q.x + dx,
            return q
        .
        eval_choice(c: Choice): Option<i64> ->
            return case c of
                Choice::Empty -> None;
                Choice::Pair(p) -> Some(p.x + p.y);
                Choice::Flag(b) -> case b of true -> Some(1); false -> Some(0) end
            end
        .
        trap_if_zero(x: u64): u64 ->
            assert(x != 0),
            return x
        .
        "#,
    );
    assert_matches_mir(
        &program,
        "float_ops",
        &[
            Value::Float(FloatValue::F64(7.25f64.to_bits())),
            Value::Float(FloatValue::F64(2.5f64.to_bits())),
        ],
    );
    assert_matches_mir(
        &program,
        "float_eq",
        &[
            Value::Float(FloatValue::F64(f64::NAN.to_bits())),
            Value::Float(FloatValue::F64(f64::NAN.to_bits())),
        ],
    );
    let pt = Value::Record(vec![Value::I64(10), Value::I64(-4)]);
    assert_matches_mir(&program, "move_point", &[pt.clone(), Value::I64(5)]);
    assert_matches_mir(
        &program,
        "eval_choice",
        &[Value::Variant { tag: 0, payload: None }],
    );
    assert_matches_mir(
        &program,
        "eval_choice",
        &[Value::Variant { tag: 1, payload: Some(Box::new(pt)) }],
    );
    assert_matches_mir(
        &program,
        "eval_choice",
        &[Value::Variant { tag: 2, payload: Some(Box::new(Value::Bool(true))) }],
    );
    assert_matches_mir(&program, "trap_if_zero", &[Value::U64(0)]);
    let trapped = program.run_with_engine("trap_if_zero", &[Value::U64(0)], Options::default(), Engine::CraneliftJit);
    assert_eq!(trapped.error, Some(Error::Runtime(Fault::ExplicitTrap)));
}

#[test]
fn managed_controls_fuel_depth_cancel_and_deadline_enforced() {
    let program = build_program(
        r#"
        spin(n: u64): u64 ->
            i: u64 = 0,
            acc: u64 = 0,
            while i < n {
                acc += i,
                i += 1
            },
            return acc
        .
        recurse(n: u64): u64 ->
            if n == 0 -> begin return 0 end end,
            return 1 + recurse(n - 1)
        .
        "#,
    );

    // 1. Call depth limit
    let depth_out = program.run_with_engine(
        "recurse",
        &[Value::U64(20)],
        Options { max_depth: 5, ..Options::default() },
        Engine::CraneliftJit,
    );
    assert_eq!(depth_out.error, Some(Error::DepthExceeded));
    assert_eq!(depth_out.stats.max_depth, 5);

    // 3. Cancellation mid-loop
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&cancel);
    let handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(5));
        flag.store(true, Ordering::Release);
    });
    let cancel_out = program.run_with_engine(
        "spin",
        &[Value::U64(500_000_000)],
        Options {
            cancel: Some(cancel),
            ..Options::default()
        },
        Engine::CraneliftJit,
    );
    handle.join().unwrap();
    assert_eq!(cancel_out.error, Some(Error::Cancelled));

    // 4. Deadline mid-loop
    let deadline_out = program.run_with_engine(
        "spin",
        &[Value::U64(500_000_000)],
        Options {
            deadline: Some(Instant::now() + Duration::from_millis(10)),
            ..Options::default()
        },
        Engine::CraneliftJit,
    );
    assert_eq!(deadline_out.error, Some(Error::DeadlineExceeded));
}

#[test]
fn print_calls_run_on_the_requested_jit() {
    let program = build_program(
        r#"
        emit(x: u64): u64 ->
            print_u64(x),
            return x
        .
        "#,
    );
    let out = program.run_with_engine(
        "emit",
        &[Value::U64(42)],
        Options::default(),
        Engine::CraneliftJit,
    );
    assert_eq!(out.error, None);
    assert_eq!(out.reply, Some(Value::U64(42)));
    assert_eq!(out.output, b"42");
    assert_eq!(out.stats.backend, "cranelift-jit");
}

#[test]
fn narrow_integers_match_mir() {
    let program = build_program(
        r#"
        add_i8(a: i8, b: i8): i8 -> return a + b .
        sub_u8(a: u8, b: u8): u8 -> return a - b .
        mul_i16(a: i16, b: i16): i16 -> return a * b .
        div_i8(a: i8, b: i8): i8 -> return a / b .
        rem_i8(a: i8, b: i8): i8 -> return a % b .
        neg_i8(a: i8): i8 -> return -a .
        bnot_u8(a: u8): u8 -> return bnot a .
        shl_i8(a: i8, b: i8): i8 -> return a bsl b .
        shr_i8(a: i8, b: i8): i8 -> return a bsr b .
        shl_u16(a: u16, b: u16): u16 -> return a bsl b .
        add_u32(a: u32, b: u32): u32 -> return a + b .
        "#,
    );
    assert_matches_mir(&program, "add_i8", &[Value::I64(100), Value::I64(27)]);
    assert_matches_mir(&program, "add_i8", &[Value::I64(100), Value::I64(28)]);
    assert_matches_mir(&program, "sub_u8", &[Value::U64(5), Value::U64(5)]);
    assert_matches_mir(&program, "sub_u8", &[Value::U64(5), Value::U64(6)]);
    assert_matches_mir(&program, "mul_i16", &[Value::I64(200), Value::I64(160)]);
    assert_matches_mir(&program, "mul_i16", &[Value::I64(200), Value::I64(200)]);
    assert_matches_mir(&program, "div_i8", &[Value::I64(-128), Value::I64(-1)]);
    assert_matches_mir(&program, "rem_i8", &[Value::I64(-128), Value::I64(-1)]);
    assert_matches_mir(&program, "rem_i8", &[Value::I64(-17), Value::I64(5)]);
    assert_matches_mir(&program, "neg_i8", &[Value::I64(-128)]);
    assert_matches_mir(&program, "neg_i8", &[Value::I64(42)]);
    assert_matches_mir(&program, "bnot_u8", &[Value::U64(0x0F)]);
    assert_matches_mir(&program, "shl_i8", &[Value::I64(1), Value::I64(7)]);
    assert_matches_mir(&program, "shl_i8", &[Value::I64(1), Value::I64(8)]);
    assert_matches_mir(&program, "shr_i8", &[Value::I64(-64), Value::I64(2)]);
    assert_matches_mir(&program, "shl_u16", &[Value::U64(0x1234), Value::U64(4)]);
    assert_matches_mir(&program, "add_u32", &[Value::U64(u64::from(u32::MAX)), Value::U64(1)]);
}

#[test]
fn wide_integers_match_mir() {
    let program = build_program(
        r#"
        add_i128(a: i128, b: i128): i128 -> return a + b .
        mul_u128(a: u128, b: u128): u128 -> return a * b .
        div_i128(a: i128, b: i128): i128 -> return a / b .
        neg_i128(a: i128): i128 -> return -a .
        bits_u128(a: u128, b: u128): u128 -> return ((a band b) bor (a bxor b)) bxor (bnot a) .
        shl_u128(a: u128, b: u128): u128 -> return a bsl b .
        lt_i128(a: i128, b: i128): bool -> return a < b .
        eq_u128(a: u128, b: u128): bool -> return a == b .
        "#,
    );
    let big_a: u128 = 1u128 << 80;
    let big_b: u128 = (1u128 << 40) + 7;
    assert_matches_mir(
        &program,
        "add_i128",
        &[Value::Wide(WideValue::I128(i128::MAX - 5)), Value::Wide(WideValue::I128(3))],
    );
    assert_matches_mir(
        &program,
        "add_i128",
        &[Value::Wide(WideValue::I128(i128::MAX)), Value::Wide(WideValue::I128(1))],
    );
    assert_matches_mir(
        &program,
        "mul_u128",
        &[Value::Wide(WideValue::U128(big_a)), Value::Wide(WideValue::U128(big_b))],
    );
    assert_matches_mir(
        &program,
        "mul_u128",
        &[Value::Wide(WideValue::U128(u128::MAX)), Value::Wide(WideValue::U128(2))],
    );
    assert_matches_mir(
        &program,
        "div_i128",
        &[Value::Wide(WideValue::I128(i128::MIN)), Value::Wide(WideValue::I128(-1))],
    );
    assert_matches_mir(
        &program,
        "neg_i128",
        &[Value::Wide(WideValue::I128(i128::MIN))],
    );
    assert_matches_mir(
        &program,
        "bits_u128",
        &[Value::Wide(WideValue::U128(big_a)), Value::Wide(WideValue::U128(big_b))],
    );
    assert_matches_mir(
        &program,
        "shl_u128",
        &[Value::Wide(WideValue::U128(1)), Value::Wide(WideValue::U128(127))],
    );
    assert_matches_mir(
        &program,
        "shl_u128",
        &[Value::Wide(WideValue::U128(1)), Value::Wide(WideValue::U128(128))],
    );
    assert_matches_mir(
        &program,
        "lt_i128",
        &[Value::Wide(WideValue::I128(-1)), Value::Wide(WideValue::I128(1))],
    );
    assert_matches_mir(
        &program,
        "eq_u128",
        &[Value::Wide(WideValue::U128(big_a)), Value::Wide(WideValue::U128(big_a))],
    );
}

#[test]
fn cold_default_entry_uses_metered_machine_code_even_when_promotion_is_disabled() {
    let program = build_program("inc(x:u64):u64 -> return x+1 .");
    program.set_jit_promotion_threshold(0);
    assert!(!program.is_jit_compiled());
    let first = program.run("inc", &[Value::U64(5)], Options::default());
    assert_eq!(first.reply, Some(Value::U64(6)));
    assert_eq!(first.stats.backend, "cranelift-jit");
    assert_eq!(first.stats.jit_frames, "native-stack");
    assert!(first.stats.fuel_used > 0);
    assert!(program.is_jit_compiled());
    let invalid = program.run("inc", &[Value::Bool(true)], Options::default());
    assert_eq!(invalid.stats.backend, "cranelift-jit");
    assert!(matches!(invalid.error, Some(Error::InvalidValue(_))));
    assert!(program.prepare_jit("missing").is_err());
}

#[test]
fn tiered_hot_call_and_fuel_promotion_works() {
    let program = build_program(
        r#"
        add_one(x: u64): u64 -> return x + 1 .
        heavy_loop(n: u64): u64 ->
            i: u64 = 0,
            acc: u64 = 0,
            while i < n {
                acc += i,
                i += 1
            },
            return acc
        .
        "#,
    );
    program.set_jit_promotion_threshold(4);
    assert!(!program.is_jit_compiled());

    // Calls 1..=3 stay on Tier 0 with zero JIT compilation.
    for i in 1..4u64 {
        let out = program.run_tiered("add_one", &[Value::U64(i)], Options::default());
        assert_eq!(out.error, None);
        assert_eq!(out.reply, Some(Value::U64(i + 1)));
        assert_eq!(out.stats.backend, "bytecode-stack");
        assert!(!program.is_jit_compiled(), "JIT compiled prematurely on call {i}");
    }

    // Call 4 hits threshold -> compiles and promotes to Tier 1 cranelift-jit.
    let promoted = program.run_tiered("add_one", &[Value::U64(4)], Options::default());
    assert_eq!(promoted.error, None);
    assert_eq!(promoted.reply, Some(Value::U64(5)));
    assert_eq!(promoted.stats.backend, "cranelift-jit");
    assert!(!promoted.stats.jit_unaccounted);
    assert!(program.is_jit_compiled());

    // Heavy loop promotes on call 2 via accumulated fuel even with high call threshold.
    let program2 = build_program(
        r#"
        heavy_loop(n: u64): u64 ->
            i: u64 = 0,
            acc: u64 = 0,
            while i < n {
                acc += i,
                i += 1
            },
            return acc
        .
        "#,
    );
    program2.set_jit_promotion_threshold(64);
    let first = program2.run_tiered("heavy_loop", &[Value::U64(25_000)], Options::default());
    assert_eq!(first.stats.backend, "bytecode-stack");
    assert!(!program2.is_jit_compiled());

    let second = program2.run_tiered("heavy_loop", &[Value::U64(25_000)], Options::default());
    assert_eq!(second.reply, first.reply);
    assert_eq!(second.stats.backend, "cranelift-jit");
    assert!(program2.is_jit_compiled());

    // Threshold 0 disables promotion entirely.
    let program3 = build_program("inc(x: u64): u64 -> return x + 1 .");
    program3.set_jit_promotion_threshold(0);
    for _ in 0..10 {
        let out = program3.run_tiered("inc", &[Value::U64(1)], Options::default());
        assert_eq!(out.stats.backend, "bytecode-stack");
    }
    assert!(!program3.is_jit_compiled());
}

#[test]
fn binary_operations_and_bitmix_match_mir() {
    let program = build_program(
        r#"
        mix(total: u64, value: u64): u64 ->
            return (total * 33 + value) % 1000000007
        .
        bitmix_sample(n: u64, seed: u64): u64 ->
            h: u64 = 2166136261,
            data: Binary = <<>>,
            i: u64 = 0,
            while i < n {
                v = (i * 2654435761 + seed * 40503) % 65536,
                binary_push(data, v bsr 8),
                binary_push(data, v band 255),
                h = (h bxor v) * 16777619,
                h = h band 4294967295,
                h = (h bsl 7) bor (h bsr 25),
                h = h band 4294967295,
                i += 1
            },
            total: u64 = mix(len(data), h),
            i = 0,
            while i < len(data) {
                total = mix(total, data[i] * 31 + (total bsr 3)),
                i += 1
            },
            return total
        .
        oob_read(): u64 ->
            data: Binary = <<>>,
            binary_push(data, 7),
            return data[1]
        .
        bad_byte(): u64 ->
            data: Binary = <<>>,
            binary_push(data, 256),
            return len(data)
        .
        "#,
    );
    assert_matches_mir(&program, "bitmix_sample", &[Value::U64(256), Value::U64(37)]);
    let oob = program.run_with_engine("oob_read", &[], Options::default(), Engine::CraneliftJit);
    assert!(matches!(oob.error, Some(Error::InvalidValue(_))));
    let bad = program.run_with_engine("bad_byte", &[], Options::default(), Engine::CraneliftJit);
    assert!(matches!(bad.error, Some(Error::InvalidValue(_))));
}

#[test]
fn midpoint_arithmetic_requires_the_range_guard_and_keeps_index_faults() {
    let ast = celc_parser::parse(r#"
        search(n:u64, bound:u64, needle:u64):u64 ->
            values:Vec<u64>=vec_new(),
            i:u64=0,
            while i<n { vec_push(values,i*2), i+=1 },
            rounds:u64=0,
            result:u64=0,
            while rounds<n {
                lo:u64=0,
                hi=bound,
                while lo<hi {
                    mid=lo+(hi-lo)/2,
                    if values[mid]<needle -> begin lo=mid+1 end;
                    _ -> begin hi=mid end end
                },
                result+=lo,
                rounds+=1
            },
            return result
        .
        unguarded(lo:u64,hi:u64):u64 -> return lo+(hi-lo)/2 .
    "#).unwrap();
    let functions = nested::lower(&ast).unwrap();
    let search = functions.iter().find(|f| f.name == "search").unwrap();
    let mut predecessors = vec![0; search.blocks.len()];
    for block in &search.blocks {
        match block.exit {
            Some(nested::Exit::Jump(target)) => predecessors[target.0] += 1,
            Some(nested::Exit::Branch { yes, no, .. }) => {
                predecessors[yes.0] += 1;
                predecessors[no.0] += 1;
            }
            _ => {}
        }
    }
    assert_eq!(super::branches::checked_midpoint_ops(search, &predecessors).len(), 3);

    let program = Program::new(functions).unwrap();
    for (n, bound, needle) in [(0, 0, 0), (1, 1, 1), (8, 8, 7), (128, 99, 200)] {
        let args = [Value::U64(n), Value::U64(bound), Value::U64(needle)];
        assert_matches_mir(&program, "search", &args);
    }
    let args = [Value::U64(2), Value::U64(8), Value::U64(1)];
    let invalid = program.run_with_engine("search", &args, Options::default(), Engine::CraneliftJit);
    assert!(matches!(invalid.error, Some(Error::InvalidValue(_))));
    assert_matches_mir(&program, "unguarded", &[Value::U64(1), Value::U64(0)]);
}

#[test]
fn sequence_views_and_paired_appends_preserve_snapshots_and_first_fault() {
    let program = build_program(r#"
        grow(n:u64):u64 ->
            a:Vec<u64>=vec_new(), vec_push(a,3),
            old=clone(a), bound=len(a), i:u64=0,
            while i<n { vec_push(a,i), i+=1 },
            return a[bound]+old[0]+a[n]
        .
        bytes(a:u64,b:u64):Binary ->
            data:Binary=<<>>, binary_push(data,a), binary_push(data,b), return data
        .
        snapshot():u64 ->
            data:Binary=<<>>, binary_push(data,1), old=clone(data),
            binary_push(data,2), binary_push(data,3), return len(old)*10+data[2]
        .
        fault_order(a:u64,z:u64):u64 ->
            data:Binary=<<>>, binary_push(data,a), x=1/z, binary_push(data,x), return len(data)
        .
        words(n:u64):String ->
            text:String="", i:u64=0,
            while i<n {
                text=str_concat(text,"中"), text=str_concat(text,""),
                text=str_concat(text,"abcdefgh"), text=str_concat(text,"é"), i+=1
            },
            copy=clone(text), text=str_concat(text,"!"),
            return str_concat(text,copy)
        .
        stale_bound(i:u64):u64 ->
            a:Vec<u64>=vec_new(), vec_push(a,7), n=len(a),
            a=vec_new(),
            if i<n -> begin return a[i] end end,
            return 1
        .
        other_buffer(i:u64):u64 ->
            a:Binary=<<>>, b:Binary=<<>>, binary_push(a,1),
            if i<len(a) -> begin return b[i] end end,
            return 1
        .
    "#);
    assert_matches_mir(&program, "grow", &[Value::U64(300)]);
    assert_matches_mir(&program, "bytes", &[Value::U64(0),Value::U64(255)]);
    assert_matches_mir(&program, "snapshot", &[]);
    assert_matches_mir(&program, "words", &[Value::U64(20)]);
    for name in ["stale_bound","other_buffer"] {
        let run=program.run_with_engine(name,&[Value::U64(0)],Options::default(),Engine::CraneliftJit);
        assert!(matches!(run.error,Some(Error::InvalidValue(_))),"{name}: {:?}",run.error);
    }
    for (name,a,b) in [("bytes",256,1),("bytes",1,256),("fault_order",256,0)] {
        let run=program.run_with_engine(name,&[Value::U64(a),Value::U64(b)],Options::default(),Engine::CraneliftJit);
        assert!(matches!(run.error,Some(Error::InvalidValue(_))),"{name}: {:?}",run.error);
    }
}

#[test]
fn vec_scalar_and_struct_operations_match_mir() {
    let program = build_program(
        r#"
        struct Row { x: u64, y: u64, enabled: bool }
        sort_and_update(n: u64, seed: u64): u64 ->
            v: Vec<u64> = vec_new(),
            i: u64 = 0,
            while i < n {
                val = (i * 73 + seed) % 97,
                pos = len(v),
                while pos > 0 andalso v[pos - 1] > val { pos -= 1 },
                vec_insert(v, pos, val),
                i += 1
            },
            v[0] = v[0] + 10,
            total: u64 = 0,
            for x in v { total = total * 33 + x },
            return total
        .
        vec_of_records(n: u64): u64 ->
            rows: Vec<Row> = vec_new(),
            i: u64 = 0,
            while i < n {
                vec_push(rows, Row { x: i * 3, y: i + 1, enabled: i % 2 == 0 }),
                i += 1
            },
            total: u64 = 0,
            for r in rows {
                if r.enabled -> begin total += r.x + r.y end; _ -> begin total += r.y end end
            },
            return total
        .
        vec_oob(): u64 ->
            v: Vec<u64> = vec_new(),
            vec_push(v, 1),
            return v[2]
        .
        "#,
    );
    assert_matches_mir(&program, "sort_and_update", &[Value::U64(32), Value::U64(11)]);
    assert_matches_mir(&program, "vec_of_records", &[Value::U64(50)]);
    let oob = program.run_with_engine("vec_oob", &[], Options::default(), Engine::CraneliftJit);
    assert!(matches!(oob.error, Some(Error::InvalidValue(_))));
}

#[test]
fn atom_array_slice_and_full_vec_methods_match_mir() {
    let program = build_program(
        r#"
        check_atom(a: atom): u64 ->
            if a == 'ok' -> begin return 1 end;
               a != 'err' -> begin return 2 end;
               _ -> begin return 3 end end
        .
        vec_methods_demo(): u64 ->
            arr: [u64; 4] = [10, 20, 30, 40],
            v: Vec<u64> = vec_from(arr),
            vec_reserve(v, 8),
            vec_swap(v, 0, 3),
            vec_reverse(v),
            removed = vec_remove(v, 1),
            last = case vec_pop(v) of Some(x) -> x; None -> 0 end,
            arr2: [u64; 2] = [100, 200],
            extra: Vec<u64> = vec_from(arr2),
            vec_extend(v, extra),
            vec_truncate(v, 3),
            sub = v[1..3],
            total: u64 = removed + last + len(sub) + sub[0] + sub[1],
            vec_clear(v),
            return total + len(v)
        .
        "#,
    );
    assert_matches_mir(&program, "check_atom", &[Value::Atom("ok".into())]);
    assert_matches_mir(&program, "check_atom", &[Value::Atom("err".into())]);
    assert_matches_mir(&program, "check_atom", &[Value::Atom("other".into())]);
    assert_matches_mir(&program, "vec_methods_demo", &[]);
}

#[test]
fn vec_remove_front_and_back_on_shared_view_matches_mir() {
    let program = build_program(
        r#"
        shared_scalar_remove(): u64 ->
            arr: [u64; 5] = [10, 20, 30, 40, 50],
            v: Vec<u64> = vec_from(arr),
            s = v[0..5],
            first = vec_remove(s, 0),
            last = vec_remove(s, len(s) - 1),
            return first + last + len(s) + s[0] + s[len(s) - 1] + v[0] + v[4]
        .
        shared_string_remove(): u64 ->
            v: Vec<String> = vec_new(),
            vec_push(v, "alpha"),
            vec_push(v, "beta"),
            vec_push(v, "gamma"),
            vec_push(v, "delta"),
            s = v[0..4],
            first = vec_remove(s, 0),
            last = vec_remove(s, len(s) - 1),
            return len(first) + len(last) + len(s) + len(s[0]) + len(v[0]) + len(v[3])
        .
        "#,
    );
    assert_matches_mir(&program, "shared_scalar_remove", &[]);
    assert_matches_mir(&program, "shared_string_remove", &[]);
}

#[test]
fn map_scalar_and_struct_operations_match_mir() {
    let program = build_program(
        r#"
        struct Pair { a: u64, b: u64 }
        map_demo(n: u64, seed: u64): u64 ->
            m: Map<u64, u64> = #{},
            i: u64 = 0,
            while i < n {
                map_put(m, i, i * 3 + seed),
                i += 1
            },
            removed = case map_remove(m, 2) of Some(v) -> v; None -> 0 end,
            got = case map_get(m, 3) of Some(v) -> v; None -> 0 end,
            miss = case map_get(m, 2) of Some(v) -> v; None -> 99 end,
            return len(m) + removed + got + miss
        .
        map_struct_demo(): u64 ->
            m: Map<atom, Pair> = #{},
            map_put(m, 'k1', Pair { a: 10, b: 20 }),
            return case map_get(m, 'k1') of
                Some(p) -> p.a + p.b;
                None -> 0
            end
        .
        "#,
    );
    assert_matches_mir(&program, "map_demo", &[Value::U64(16), Value::U64(7)]);
    assert_matches_mir(&program, "map_struct_demo", &[]);
}

#[test]
fn string_operations_match_mir() {
    let program = build_program(
        r#"
        text_demo(n: u64): u64 ->
            text: String = "",
            i: u64 = 0,
            while i < n {
                if i % 3 == 0 -> begin text = str_concat(text, "xyz:tag!") end;
                   _ -> begin text = str_concat(text, "abc|def,") end end,
                i += 1
            },
            at: u64 = case str_find(text, "tag!") of Some(idx) -> idx + 1; None -> 0 end,
            has: bool = str_contains(text, "xyz"),
            sw: bool = str_starts_with(text, "xyz"),
            ew: bool = str_ends_with(text, ","),
            sub: String = str_slice(text, 0, 7),
            str_replace_range(sub, 3, 4, "-"),
            str_truncate(sub, 5),
            bonus: u64 = if has andalso sw -> 10; _ -> 0 end,
            bonus2: u64 = if ew andalso sub == "xyz-t" andalso sub != "nope" -> 5; _ -> 0 end,
            return len(text) + at + bonus + bonus2
        .
        "#,
    );
    assert_matches_mir(&program, "text_demo", &[Value::U64(8)]);
}

#[test]
fn print_builtins_and_entry_collection_codecs_match_mir() {
    let program = build_program(
        r#"
        greet(name: String): String ->
            print("hi:"),
            print(name),
            return str_concat("hello ", name)
        .
        double_vec(v: Vec<u64>): Vec<u64> ->
            out: Vec<u64> = vec_new(),
            for x in v { vec_push(out, x * 2) },
            return out
        .
        print_and_trap(x: u64): u64 ->
            print_u64(x),
            assert(false),
            return x
        .
        "#,
    );
    assert!(program.supports_cranelift_jit("greet"));
    let mir = program.run_with_engine("greet", &[Value::Text("cel".into())], Options::default(), Engine::Mir);
    let jit = program.run_with_engine("greet", &[Value::Text("cel".into())], Options::default(), Engine::CraneliftJit);
    assert_eq!(jit.stats.backend, "cranelift-jit");
    assert_eq!(jit.reply, mir.reply);
    assert_eq!(jit.output, mir.output);
    assert_eq!(jit.output, b"hi:cel");

    let v_arg = Value::Vector {
        elements: vec![Value::U64(3), Value::U64(5), Value::U64(7)].into(),
        capacity: 3,
    };
    assert_matches_mir(&program, "double_vec", &[v_arg]);

    // Output before fault is preserved.
    let trapped = program.run_with_engine(
        "print_and_trap",
        &[Value::U64(99)],
        Options::default(),
        Engine::CraneliftJit,
    );
    assert_eq!(trapped.error, Some(Error::Runtime(Fault::ExplicitTrap)));
    assert_eq!(trapped.output, b"99");

    // max_output_bytes limit enforced.
    let over = program.run_with_engine(
        "greet",
        &[Value::Text("cel".into())],
        Options { max_output_bytes: 4, ..Options::default() },
        Engine::CraneliftJit,
    );
    assert_eq!(over.error, Some(Error::OutputExceeded));
    assert_eq!(over.output, b"hi:");
}

#[test]
fn heap_and_owned_recursion_cross_host_entries_without_exposing_arena_ids() {
    let program = build_program(
        r#"
        struct Node { value: u64, next: Heap<Chain> }
        enum Chain { End, Link(Node) }
        chain_build(n: u64): Result<Chain, String> ->
            if n == 0 -> begin return Ok(Chain::End) end end,
            tail: Chain = chain_build(n - 1)?,
            saved: Heap<Chain> = heap_new(tail)?,
            return Ok(Chain::Link(Node { value: n * 3, next: saved }))
        .
        chain_sum(c: Chain): Result<u64, String> ->
            case c of
                Chain::End -> Ok(0);
                Chain::Link(node) -> begin
                    tail: Chain = heap_unbox(node.next)?,
                    rest: u64 = chain_sum(tail)?,
                    return Ok(node.value + rest)
                end
            end
        .
        run_heap(n: u64): u64 ->
            c = case chain_build(n) of Ok(v) -> v; Err(_) -> Chain::End end,
            return case chain_sum(c) of Ok(s) -> s; Err(_) -> 0 end
        .

        struct ONode { value: u64, next: Owned<OChain> }
        enum OChain { End, Link(ONode) }
        ochain_build(n: u64): Result<OChain, String> ->
            if n == 0 -> begin return Ok(OChain::End) end end,
            tail: OChain = ochain_build(n - 1)?,
            saved: Owned<OChain> = own_new(tail)?,
            return Ok(OChain::Link(ONode { value: n * 5, next: saved }))
        .
        ochain_sum(c: OChain): Result<u64, String> ->
            case c of
                OChain::End -> Ok(0);
                OChain::Link(node) -> begin
                    tail: OChain = own_unbox(node.next)?,
                    rest: u64 = ochain_sum(tail)?,
                    return Ok(node.value + rest)
                end
            end
        .
        run_owned(n: u64): u64 ->
            c = case ochain_build(n) of Ok(v) -> v; Err(_) -> OChain::End end,
            return case ochain_sum(c) of Ok(s) -> s; Err(_) -> 0 end
        .
        "#,
    );
    assert_matches_mir(&program, "run_heap", &[Value::U64(32)]);
    assert_matches_mir(&program, "run_owned", &[Value::U64(32)]);
    for (build, sum, factor) in [("chain_build", "chain_sum", 3), ("ochain_build", "ochain_sum", 5)] {
        for producer in [Engine::Mir, Engine::CraneliftJit] {
            let built = program.run_with_engine(build, &[Value::U64(32)], Options::default(), producer);
            if producer == Engine::CraneliftJit { assert_eq!(built.stats.backend, "cranelift-jit"); }
            let Some(Value::Ok(chain)) = built.reply else { panic!("{built:?}"); };
            for consumer in [Engine::CraneliftJit, Engine::Mir] {
                let out = program.run_with_engine(sum, std::slice::from_ref(&chain), Options::default(), consumer);
                assert_eq!(out.reply, Some(Value::Ok(Box::new(Value::U64(528 * factor)))), "{out:?}");
                if consumer == Engine::CraneliftJit { assert_eq!(out.stats.backend, "cranelift-jit"); }
            }
        }
    }
}

#[test]
fn host_heap_validates_portable_nodes_and_meters_resident_payloads() {
    use celc_mir::{heap_codec, sum_layout::ValueShape};

    let program = build_program(r#"
        boxed(data: Binary): Result<Heap<Binary>, String> -> return heap_new(data) .
        size(boxed: Heap<Binary>): Result<u64, String> ->
            data: Binary = heap_unbox(boxed)?,
            return Ok(len(data))
        .
        mixed(data: u64): Result<Heap<Owned<u64>>, String> ->
            inner: Owned<u64> = own_new(data)?,
            return heap_new(inner)
        .
        from_mixed(boxed: Heap<Owned<u64>>): Result<u64, String> ->
            inner: Owned<u64> = heap_unbox(boxed)?,
            return own_unbox(inner)
        .
        keep(node: Owned<u64>): Owned<u64> -> return node .
    "#);
    let jit = |entry, args: &[Value], options| {
        let out = program.run_with_engine(entry, args, options, Engine::CraneliftJit);
        assert_eq!(out.stats.backend, "cranelift-jit");
        out
    };
    let data = Value::Bytes(vec![42; 8192].into());
    let name = heap_codec::name(&ValueShape::Binary, false).unwrap();
    let Value::Ok(wire) = heap_codec::execute(&name, &[&data]).unwrap() else { panic!() };
    let portable = Value::Record(vec![*wire]);
    let native = jit("boxed", &[data], Options::default());
    let Some(Value::Ok(resident)) = native.reply else { panic!("{native:?}") };
    for arg in [portable, *resident] {
        let args = &[arg];
        let ok = jit("size", args, Options::default());
        assert_eq!(ok.reply, Some(Value::Ok(Box::new(Value::U64(8192)))));
        let low_memory = Options { max_memory_bytes: 4096, ..Options::default() };
        assert_eq!(jit("size", args, low_memory).error, Some(Error::MemoryExceeded));
    }
    let malformed = Value::Record(vec![Value::Bytes(vec![1, 2].into())]);
    assert_matches_mir(&program, "size", &[malformed]);
    for invalid in [vec![], vec![Value::Bool(false)]] {
        let expected = program.run_with_engine("size", &invalid, Options::default(), Engine::Mir);
        assert!(matches!(expected.error, Some(Error::InvalidValue(_))));
        assert_eq!(jit("size", &invalid, Options::default()).error, expected.error);
    }
    let mixed = jit("mixed", &[Value::U64(42)], Options::default());
    let Some(Value::Ok(node)) = mixed.reply else { panic!("{mixed:?}") };
    assert_matches_mir(&program, "from_mixed", &[*node]);
    let make = heap_codec::owned_name(&ValueShape::U64, false).unwrap();
    let read = heap_codec::owned_name(&ValueShape::U64, true).unwrap();
    let Value::Ok(field) = heap_codec::execute(&make, &[&Value::U64(73)]).unwrap() else { panic!() };
    let Value::Owned(owner) = *field else { panic!() };
    let legacy = Value::Record(vec![Value::U64(owner.raw())]);
    let kept = jit("keep", &[legacy], Options::default());
    drop(owner);
    let Some(Value::Record(fields)) = kept.reply else { panic!("{kept:?}") };
    assert!(matches!(fields.as_slice(), [Value::Owned(_)]));
    assert_eq!(heap_codec::execute(&read, &[&fields[0]]).unwrap(), Value::Ok(Box::new(Value::U64(73))));
}

#[test]
fn owned_async_first_quantum_resumes_without_replay_and_preserves_fault_output() {
    use cel_code_lifetime::CodeImage;
    use crate::owned_async::{Executable, Frame, Options as AsyncOptions, Poll};

    let ast = celc_parser::parse(
        r#"
        async compute(n: u64): u64 ->
            i: u64 = 0,
            acc: u64 = 0,
            while i < n {
                acc += i,
                i += 1
            },
            if n == 0 -> begin
                print("zero"),
                assert(false)
            end end,
            return acc
        .
        "#,
    )
    .expect("parse async");
    let program = Arc::new(
        celc_async_mir::owned::lower_program(&ast, "compute").expect("lower owned async"),
    );
    let executable = Executable::prepare(program).expect("prepare executable");
    let image = Arc::new(CodeImage::new(1, [7; 32], 1, ()));

    let mut first = Frame::with_executable(
        Arc::clone(&image), Arc::clone(&executable),
        &[Value::U64(10)], AsyncOptions::default(),
    ).expect("frame");
    assert_eq!(first.poll(0), Poll::Yielded);
    assert_eq!(first.poll(1), Poll::Yielded);
    assert_eq!(first.statistics().backend, "cranelift-jit");
    assert!(executable.is_jit_compiled("compute"));
    let mut yields = 1;
    while yields < 1000 {
        match first.poll(1) {
            Poll::Yielded => yields += 1,
            Poll::Complete(value) => { assert_eq!(value, Some(Value::U64(45))); break; }
            other => panic!("unexpected result {other:?}"),
        }
    }
    assert!((10..1000).contains(&yields));
    assert_eq!(first.statistics().steps, yields+1);

    // Fault on JIT path preserves pre-fault output and fails cleanly.
    let mut failing = Frame::with_executable(
        Arc::clone(&image),
        Arc::clone(&executable),
        &[Value::U64(0)],
        AsyncOptions::default(),
    )
    .expect("frame");
    assert!(matches!(
        failing.poll(4096),
        Poll::Failed(crate::owned_async::Error::Machine(Fault::ExplicitTrap))
    ));
    assert_eq!(failing.output(), b"zero");
}

#[test]
#[ignore]
fn bench_owned_async_compiled_quantum_throughput() {
    use cel_code_lifetime::CodeImage;
    use crate::owned_async::{Executable, Frame, Options as AsyncOptions, Poll};

    let ast = celc_parser::parse(
        r#"
        async handler(n: u64, seed: u64): u64 ->
            i: u64 = 0,
            acc: u64 = seed,
            while i < n {
                acc = (acc * 33 + (i % 19)) % 1000000007,
                i += 1
            },
            return acc
        .
        "#,
    )
    .expect("parse");
    let program = Arc::new(celc_async_mir::owned::lower_program(&ast, "handler").expect("lower"));
    let image = Arc::new(CodeImage::new(1, [9; 32], 1, ()));
    let calls = 2000u64;
    let n = 512u64;

    let run_bench = |quantum: u32| -> (f64, f64, u64) {
        let exe = Executable::prepare(Arc::clone(&program)).expect("prepare");

        // Warmup 100 calls
        for i in 0..100u64 {
            let mut f = Frame::with_executable(
                Arc::clone(&image),
                Arc::clone(&exe),
                &[Value::U64(n), Value::U64(i)],
                AsyncOptions::default(),
            )
            .unwrap();
            while matches!(f.poll(quantum), Poll::Yielded) {}
        }
        let mut digest = 0u64;
        let start = Instant::now();
        for i in 0..calls {
            let mut f = Frame::with_executable(
                Arc::clone(&image),
                Arc::clone(&exe),
                &[Value::U64(n), Value::U64(i % 23)],
                AsyncOptions::default(),
            )
            .unwrap();
            let v = loop { match f.poll(quantum) {
                Poll::Yielded => continue,
                Poll::Complete(Some(Value::U64(v))) => break v,
                other => panic!("unexpected result {other:?}"),
            }};
            digest = (digest * 33 + v) % 1_000_000_007;
        }
        let secs = start.elapsed().as_secs_f64();
        (calls as f64 / secs, (secs * 1e6) / calls as f64, digest)
    };

    let (t0_rps, t0_us, t0_d) = run_bench(16);
    let (t1_rps, t1_us, t1_d) = run_bench(16384);
    assert_eq!(t0_d, t1_d);
    let reference = (0..calls).fold(0, |digest, call| {
        let value = (0..n).fold(call % 23, |acc, i| (acc * 33 + i % 19) % 1_000_000_007);
        (digest * 33 + value) % 1_000_000_007
    });
    assert_eq!(t0_d, reference);
    println!(
        "owned_async handler(n={n}, calls={calls}, digest={reference}): quantum=16: {t0_rps:.0} req/s ({t0_us:.2} us/req) vs quantum=16384: {t1_rps:.0} req/s ({t1_us:.2} us/req) -> {:.2}x",
        t1_rps / t0_rps
    );
}

#[test]
fn m1_m2_erlang_syntax_matches_mir_and_cranelift_jit() {
    let program = build_program(
        r#"
        module demo.
        export [calc/1, greet/1, strict_checks/1, or_and_at_patterns/3].

        struct Pair { x: i64, y: i64 }

        calc(n: i64): i64 ->
            arr: [i64; 4] = [7; 4],
            sum = 0,
            for i in 0..n begin
                if i == 2 -> continue end,
                sum += i
            end,
            inc = 0,
            for j in 1..=3 begin
                inc += j
            end,
            x = arr[0] + sum,
            y = inc,
            p = Pair { x, y },
            v: Vec<i64> = vec:new(),
            vec:push(v, p.x),
            vec:push(v, p.y),
            picked = ?CASE(p.x > 0, v[0] + v[1], 0),
            opt: Option<i64> = Some(5),
            bonus = ?CASE(opt, Some(val), val, _, 0),
            ok = ?IF(n > 0, picked > 0),
            ?CASE(ok, picked + bonus, 0).

        greet(name: String): String ->
            "hi ${name}!".

        strict_checks(n: i64): bool ->
            same = n =:= 42,
            diff_type_eq = n =:= "42",
            diff_type_ne = n =/= "42",
            same andalso (not diff_type_eq) andalso diff_type_ne.

        or_and_at_patterns(tag: atom, x: i64, y: i64): i64 ->
            code = case tag of
                'init' | 'pending' | 'timeout' -> 10;
                'ok' -> 1;
                _ -> 0
            end,
            whole = case Pair { x, y } of
                p @ Pair { x: px, .. } when px > 0 -> p.x + p.y;
                _ -> 0
            end,
            code + whole.
        "#,
    );
    assert_matches_mir(&program, "calc", &[Value::I64(5)]);
    assert_matches_mir(&program, "greet", &[Value::Text("cel".into())]);
    assert_matches_mir(&program, "strict_checks", &[Value::I64(42)]);
    assert_matches_mir(&program, "strict_checks", &[Value::I64(7)]);
    assert_matches_mir(&program, "or_and_at_patterns", &[Value::Atom("pending".into()), Value::I64(20), Value::I64(12)]);
    assert_matches_mir(&program, "or_and_at_patterns", &[Value::Atom("ok".into()), Value::I64(-1), Value::I64(5)]);
}

#[test]
fn containers_holding_term_hit_cranelift_jit_and_match_mir() {
    let program = build_program(
        r#"
        enum Term {
            Nil,
            Bool(bool),
            Int(i64),
            Str(String),
            List(Vec<Heap<Term>>),
            Map(Map<atom, Heap<Term>>)
        }
        struct Boxed { label: String, item: Term }

        exercise_term(n: i64): Result<i64, String> ->
            // Tuple holding Term
            pair: {String, Term} = {"ok", Term::Int(n)},
            {_, first_term} = pair,
            // Struct holding Term
            b = Boxed { label: "cfg", item: Term::Int(n + 1) },
            // Vec<Heap<Term>> (List)
            xs: Vec<Heap<Term>> = vec:new(),
            h1: Heap<Term> = heap_new(first_term)?,
            h2: Heap<Term> = heap_new(b.item)?,
            vec:push(xs, h1),
            vec:push(xs, h2),
            // Map<atom, Heap<Term>>
            m: Map<atom, Heap<Term>> = maps:new(),
            hl: Heap<Term> = heap_new(Term::List(xs))?,
            maps:put(m, 'list', hl),
            got: Term = case maps:get(m, 'list') of
                Some(h) -> heap_unbox(clone(h))?;
                None -> Term::Nil
            end,
            case got of
                Term::List(elems) ->
                    t0: Term = heap_unbox(clone(elems[0]))?,
                    t1: Term = heap_unbox(clone(elems[1]))?,
                    v0 = case t0 of Term::Int(x) -> x; _ -> 0 end,
                    v1 = case t1 of Term::Int(x) -> x; _ -> 0 end,
                    Ok(v0 + v1);
                _ -> Err("bad")
            end.
        "#,
    );
    let r0 = program.run_with_engine("exercise_term", &[Value::I64(20)], Options::default(), Engine::Mir);
    let r1 = program.run_with_engine("exercise_term", &[Value::I64(20)], Options::default(), Engine::CraneliftJit);
    assert!(r0.error.is_none(), "mir err: {:?}", r0.error);
    assert!(r1.error.is_none(), "jit err: {:?}", r1.error);
    assert_eq!(r0.reply, r1.reply);
    assert_eq!(r1.stats.backend, "cranelift-jit");
}

#[test]
fn composite_and_nested_clone_isolation_matches_mir() {
    let program = build_program(
        r#"
        struct Queue { inbox: Vec<u64>, outbox: Vec<u64> }
        enum Term {
            Nil,
            Int(i64),
            Map(Map<atom, Heap<Term>>)
        }

        queue_clone_isolation(): {u64, u64} ->
            inb: Vec<u64> = vec_new(),
            vec_push(inb, 10),
            outb: Vec<u64> = vec_new(),
            q1 = Queue { inbox: inb, outbox: outb },
            q2 = clone(q1),
            in2 = q2.inbox,
            vec_push(in2, 20),
            q2_updated = Queue { inbox: in2, outbox: q2.outbox },
            {len(q1.inbox), len(q2_updated.inbox)}.

        term_map_clone_isolation(): Result<{i64, i64}, String> ->
            m: Map<atom, Heap<Term>> = map_new(),
            v9: Heap<Term> = heap_new(Term::Int(9))?,
            map_put(m, 'k', v9),
            t1 = Term::Map(m),
            t2 = clone(t1),
            t2_updated = case t2 of
                Term::Map(m2) ->
                    v4: Heap<Term> = heap_new(Term::Int(4))?,
                    map_put(m2, 'k', v4),
                    Term::Map(m2);
                _ -> Term::Nil
            end,
            orig = case t1 of
                Term::Map(m1) ->
                    case map_get(m1, 'k') of
                        Some(h) ->
                            unpacked: Term = heap_unbox(clone(h))?,
                            case unpacked of Term::Int(x) -> x; _ -> -1 end;
                        None -> -2
                    end;
                _ -> -3
            end,
            copy = case t2_updated of
                Term::Map(m2) ->
                    case map_get(m2, 'k') of
                        Some(h) ->
                            unpacked: Term = heap_unbox(clone(h))?,
                            case unpacked of Term::Int(x) -> x; _ -> -1 end;
                        None -> -2
                    end;
                _ -> -3
            end,
            Ok({orig, copy}).

        nested_vec_clone_isolation(): {u64, u64} ->
            inner: Vec<u64> = vec_new(),
            vec_push(inner, 1),
            outer1: Vec<Vec<u64>> = vec_new(),
            vec_push(outer1, inner),
            outer2 = clone(outer1),
            sub = outer2[0],
            vec_push(sub, 2),
            outer2[0] = sub,
            {len(outer1[0]), len(outer2[0])}.

        heap_unpack_isolation(): Result<{i64, i64}, String> ->
            m: Map<atom, Heap<Term>> = map_new(),
            v9: Heap<Term> = heap_new(Term::Int(9))?,
            map_put(m, 'k', v9),
            boxed: Heap<Term> = heap_new(Term::Map(m))?,
            u1: Term = heap_unbox(clone(boxed))?,
            mutated = case u1 of
                Term::Map(m1) ->
                    v4: Heap<Term> = heap_new(Term::Int(4))?,
                    map_put(m1, 'k', v4),
                    Term::Map(m1);
                _ -> Term::Nil
            end,
            u2: Term = heap_unbox(boxed)?,
            first = case mutated of
                Term::Map(mm) ->
                    case map_get(mm, 'k') of
                        Some(h) ->
                            t: Term = heap_unbox(clone(h))?,
                            case t of Term::Int(x) -> x; _ -> -1 end;
                        None -> -2
                    end;
                _ -> -3
            end,
            second = case u2 of
                Term::Map(mm) ->
                    case map_get(mm, 'k') of
                        Some(h) ->
                            t: Term = heap_unbox(clone(h))?,
                            case t of Term::Int(x) -> x; _ -> -1 end;
                        None -> -2
                    end;
                _ -> -3
            end,
            Ok({first, second}).
        "#,
    );
    assert_matches_mir(&program, "queue_clone_isolation", &[]);
    assert_matches_mir(&program, "term_map_clone_isolation", &[]);
    assert_matches_mir(&program, "nested_vec_clone_isolation", &[]);
    assert_matches_mir(&program, "heap_unpack_isolation", &[]);
}

#[test]
fn extending_and_slicing_vectors_copy_nested_values() {
    let program = build_program(r#"
        snapshots(): {u64, u64, u64} ->
            item: Vec<u64> = vec_new(),
            vec_push(item, 1),
            original: Vec<Vec<u64>> = vec_new(),
            vec_push(original, item),
            extended: Vec<Vec<u64>> = vec_new(),
            vec_extend(extended, original),
            sliced = original[0..1],
            from_extend = vec_remove(extended, 0),
            vec_push(from_extend, 2),
            from_slice = vec_remove(sliced, 0),
            vec_push(from_slice, 3),
            {len(original[0]), len(from_extend), len(from_slice)}.
    "#);
    assert_matches_mir(&program, "snapshots", &[]);
}

#[test]
fn nested_map_entry_arguments_round_trip() {
    let program = build_program(r#"
        echo(m: Map<u64, Map<u64, u64>>): Map<u64, Map<u64, u64>> -> m.
        echo_pair(m: Map<u64, {u64, Map<u64,u64>}>): Map<u64, {u64, Map<u64,u64>}> -> m.
    "#);
    let inner = Value::Map(vec![(Value::U64(7), Value::U64(42))].into());
    for (name, value) in [("echo", inner.clone()), ("echo_pair", Value::Record(vec![Value::U64(9), inner]))] {
        let outer = Value::Map(vec![(Value::U64(3), value.clone()), (Value::U64(5), value)].into());
        assert_matches_mir(&program, name, &[outer]);
    }
}

#[test]
fn string_map_keys_use_content_across_arguments_updates_and_clones() {
    let program = build_program(r#"
        edit(m: Map<String,{u64,u64}>, suffix: String): Map<String,{u64,u64}> ->
            copied = clone(m),
            dynamic = str_concat("po", suffix),
            old = map_get(copied, dynamic) ?? {0,0},
            {a,b} = old,
            map_put(copied, "port", {a + 1,b + 1}),
            _ = map_remove(copied, dynamic),
            map_put(copied, dynamic, {a,b}),
            copied.
        lookup(): u64 ->
            m: Map<String,u64> = #{"ab" => 42},
            map_get(m,str_concat("a","b")) ?? 0.
    "#);
    let pair = Value::Record(vec![Value::U64(1), Value::U64(2)]);
    let map = Value::Map(vec![(Value::Text("port".into()), pair.clone()), (Value::Text("other".into()), pair)].into());
    assert_matches_mir(&program, "edit", &[map, Value::Text("rt".into())]);
    assert_matches_mir(&program, "lookup", &[]);
}

#[test]
fn interned_keys_survive_table_growth_and_round_trip_in_both_map_layouts() {
    let p = build_program(r#"
        echo(note:String, a:Map<String,String>, b:Map<String,{u64,String}>):
            {String,Map<String,String>,Map<String,{u64,String}>} -> {note,a,b}.
    "#);
    let mut scalar = Vec::new();
    let mut wide = Vec::new();
    for i in 0..256u64 {
        let key = Value::Text(format!("shared-key-{i}"));
        let value = Value::Text(format!("ordinary-value-{i}"));
        scalar.push((key.clone(), value.clone()));
        wide.push((key, Value::Record(vec![Value::U64(i), value])));
    }
    wide.reverse();
    let args = [Value::Text("ordinary text handle zero".into()), Value::Map(scalar.into()), Value::Map(wide.into())];
    let out = p.run_with_engine("echo", &args, Options::default(), Engine::CraneliftJit);
    assert_eq!(out.stats.backend, "cranelift-jit");
    assert_eq!(out.error, None);
    assert_eq!(out.reply, Some(Value::Record(args.to_vec())));
}

#[test]
fn inserting_a_string_key_obeys_the_jit_memory_budget() {
    let p = build_program(r#"
        count(key:String): u64 -> m:Map<String,u64>=map_new(), map_put(m,key,1), len(m).
    "#);
    let args = [Value::Text("k".repeat(4096))];
    let run = |options| p.run_with_engine("count", &args, options, Engine::CraneliftJit);
    let measured = run(Options::default());
    assert_eq!(measured.reply, Some(Value::U64(1)));
    let limit = measured.stats.peak_memory_bytes;
    let at_limit = run(Options { max_memory_bytes: limit, ..Options::default() });
    assert_eq!(at_limit.stats.backend, "cranelift-jit");
    assert_eq!(at_limit.reply, Some(Value::U64(1)));
    // A smaller budget trades spare table capacity for an exact reservation.
    let tight = run(Options { max_memory_bytes: limit - 1, ..Options::default() });
    assert_eq!(tight.reply, Some(Value::U64(1)));
    assert!(tight.stats.peak_memory_bytes < limit);
    let minimum = tight.stats.peak_memory_bytes;
    assert_eq!(run(Options { max_memory_bytes: minimum, ..Options::default() }).reply, tight.reply);
    let below = run(Options { max_memory_bytes: minimum - 1, ..Options::default() });
    assert_eq!(below.stats.backend, "cranelift-jit");
    assert_eq!(below.error, Some(Error::MemoryExceeded));
}

#[test]
fn enum_clone_handles_low_high_managed_and_absent_tags() {
    let variants = (0..64).map(|i| if i == 33 { format!("V{i}(String)") }
        else { format!("V{i}(u64)") }).collect::<Vec<_>>().join(",");
    let p = build_program(&format!("enum Item {{ {variants} }}
        copy(x:Item):Item -> return clone(x) .
        read(m:Map<u64,Item>,k:u64):Option<Item> -> return map_get(m,k) ."));
    for tag in [0, 1, 33, 63] {
        let payload = if tag == 33 { Value::Text("active".into()) } else { Value::U64(7) };
        let item = Value::Variant { tag, payload: Some(Box::new(payload)) };
        assert_matches_mir(&p, "copy", std::slice::from_ref(&item));
        let map = Value::Map(vec![(Value::U64(1), item)].into());
        for key in [0,1] {
            assert_matches_mir(&p, "read", &[map.clone(), Value::U64(key)]);
        }
    }
}

#[test]
fn cached_string_key_tracks_moved_concats_and_later_insertions() {
    let p = build_program(r#"
        update(key: String): {u64,u64,u64,u64} ->
            m: Map<String,u64> = #{"a" => 11, "ab" => 22},
            first = map_get(m,key) ?? 0,
            key = str_concat(key, "b"),
            second = map_get(m,key) ?? 0,
            key = str_concat(key, "c"),
            missing = map_get(m,key) ?? 0,
            map_put(m,"abc",33),
            {first,second,missing,map_get(m,key) ?? 0}.
    "#);
    let args = [Value::Text("a".into())];
    assert_matches_mir(&p, "update", &args);
    let result = p.run_with_engine("update", &args, Options::default(), Engine::CraneliftJit);
    assert_eq!(result.reply, Some(Value::Record([11,22,0,33].map(Value::U64).into())));
}

#[test]
fn map_insertion_order_preserved_across_jit_boundary() {
    let program = build_program(
        r#"
        struct Pair { a: u64, b: u64 }

        scalar_map_order(): Map<u64, u64> ->
            m: Map<u64, u64> = maps:new(),
            maps:put(m, 8, 80),
            maps:put(m, 5, 50),
            maps:put(m, 4, 40),
            maps:put(m, 2, 20),
            m.

        scalar_map_update_and_remove(): Map<u64, u64> ->
            m: Map<u64, u64> = maps:new(),
            maps:put(m, 8, 80),
            maps:put(m, 5, 50),
            maps:put(m, 4, 40),
            maps:put(m, 2, 20),
            maps:put(m, 5, 55),
            _ = maps:remove(m, 4),
            maps:put(m, 9, 90),
            m.

        multi_map_order(): Map<u64, Pair> ->
            m: Map<u64, Pair> = maps:new(),
            maps:put(m, 8, Pair { a: 8, b: 80 }),
            maps:put(m, 5, Pair { a: 5, b: 50 }),
            maps:put(m, 4, Pair { a: 4, b: 40 }),
            maps:put(m, 2, Pair { a: 2, b: 20 }),
            m.
        "#,
    );
    assert_matches_mir(&program, "scalar_map_order", &[]);
    assert_matches_mir(&program, "scalar_map_update_and_remove", &[]);
    assert_matches_mir(&program, "multi_map_order", &[]);
}

#[test]
fn vec_logical_capacity_matches_mir() {
    let program = build_program(
        r#"
        struct Pair { a: u64, b: u64 }

        reserved_clone_cap(): {u64, u64} ->
            v: Vec<u64> = vec_new(),
            vec_reserve(v, 32),
            vec_push(v, 7),
            v2 = clone(v),
            {vec_capacity(v), vec_capacity(v2)}.

        multi_slot_first_push_cap(): {u64, u64, u64} ->
            v: Vec<Pair> = vec_new(),
            vec_push(v, Pair { a: 1, b: 2 }),
            c1 = vec_capacity(v),
            vec_clear(v),
            c2 = vec_capacity(v),
            vec_reserve(v, 10),
            c3 = vec_capacity(v),
            {c1, c2, c3}.
        "#,
    );
    assert_matches_mir(&program, "reserved_clone_cap", &[]);
    assert_matches_mir(&program, "multi_slot_first_push_cap", &[]);
}

#[test]
#[ignore]
fn bench_std_term_vs_typed_map() {
    use std::time::Instant;
    let program = build_program(
        r#"
        enum Val { Int(i64), Str(String), Flag(bool) }
        enum Term {
            Nil,
            Bool(bool),
            Int(i64),
            Str(String),
            List(Vec<Heap<Term>>),
            Map(Map<atom, Heap<Term>>)
        }

        typed_map_loop(n: i64): i64 ->
            m: Map<atom, i64> = maps:new(),
            maps:put(m, 'a', 1),
            maps:put(m, 'b', 2),
            sum = 0,
            for i in 0..n begin
                maps:put(m, 'x', i),
                sum += maps:get(m, 'x') ?? 0
            end,
            sum.

        flat_enum_map_loop(n: i64): i64 ->
            m: Map<atom, Val> = maps:new(),
            maps:put(m, 'a', Val::Int(1)),
            maps:put(m, 'b', Val::Str("hi")),
            sum = 0,
            for i in 0..n begin
                maps:put(m, 'x', Val::Int(i)),
                sum += case maps:get(m, 'x') of
                    Some(Val::Int(v)) -> v;
                    _ -> 0
                end
            end,
            sum.

        term_map_loop(n: i64): Result<i64, String> ->
            m: Map<atom, Heap<Term>> = maps:new(),
            b1: Heap<Term> = heap_new(Term::Int(1))?,
            b2: Heap<Term> = heap_new(Term::Str("hi"))?,
            maps:put(m, 'a', b1),
            maps:put(m, 'b', b2),
            sum = 0,
            for i in 0..n begin
                bx: Heap<Term> = heap_new(Term::Int(i))?,
                maps:put(m, 'x', bx),
                sum += case maps:get(m, 'x') of
                    Some(h) ->
                        t: Term = heap_unbox(clone(h))?,
                        case t of
                            Term::Int(v) -> v;
                            _ -> 0
                        end;
                    None -> 0
                end
            end,
            Ok(sum).
        "#,
    );

    let n = 256i64;
    let iters = 400usize;
    let opts = Options::default();
    for entry in ["typed_map_loop", "flat_enum_map_loop", "term_map_loop"] {
        // Warmup & verify both engines produce identical results.
        let r0 = program.run_with_engine(entry, &[Value::I64(n)], opts.clone(), Engine::Mir);
        let r1 = program.run_with_engine(entry, &[Value::I64(n)], opts.clone(), Engine::CraneliftJit);
        assert!(r0.error.is_none(), "mir error on {entry}: {:?}", r0.error);
        assert!(r1.error.is_none(), "jit error on {entry}: {:?}", r1.error);
        assert_eq!(r0.reply, r1.reply, "mismatch on {entry}");

        let t0_start = Instant::now();
        for _ in 0..iters {
            let _ = program.run_with_engine(entry, &[Value::I64(n)], opts.clone(), Engine::Mir);
        }
        let t0_us = t0_start.elapsed().as_secs_f64() * 1e6 / iters as f64;

        let t1_start = Instant::now();
        for _ in 0..iters {
            let _ = program.run_with_engine(entry, &[Value::I64(n)], opts.clone(), Engine::CraneliftJit);
        }
        let t1_us = t1_start.elapsed().as_secs_f64() * 1e6 / iters as f64;

        println!(
            "{entry} (n={n}, iters={iters}): Tier0({})={t0_us:.2} us | Tier1({})={t1_us:.2} us | speedup={:.2}x | fuel={}",
            r0.stats.backend,
            r1.stats.backend,
            t0_us / t1_us,
            r1.stats.fuel_used,
        );
    }
}

#[test]
fn phi_copy_edge_isolates_vec_handle_in_cranelift_jit() {
    use celc_mir::nested::{BasicBlock, Binary, Block, Exit, Function, Op, Reg, Signature};
    use celc_mir::sum_layout::ValueShape;

    let vec_u64 = ValueShape::Vector(Box::new(ValueShape::U64));
    // Direct MIR:
    // bb0(r0: bool): r1 = 0, r2 = 1, r3 = 2, r4 = vec_new(r1), r5 = vec_push(r4, r2), br r0 ? bb1 : bb2
    // bb1: jump bb3
    // bb2: r6 = vec_new(r1), jump bb3
    // bb3: r7 = phi((bb1, r5), (bb2, r6)), r8 = vec_push(r7, r3), r9 = len(r5), r10 = len(r8), r11 = r9 + r10, ret r11
    let func = Function {
        name: "phi_vec_copy".into(),
        file: None,
        locations: vec![],const_tables:Vec::new(),borrowed_params:Vec::new(),
        signature: Signature {
            parameters: vec![ValueShape::Bool],
            result: Some(ValueShape::U64),
        },
        parameters: vec![Reg(0)],
        kinds: vec![
            ValueShape::Bool, // r0: flag
            ValueShape::U64,  // r1: 0
            ValueShape::U64,  // r2: 1
            ValueShape::U64,  // r3: 2
            vec_u64.clone(),  // r4: empty
            vec_u64.clone(),  // r5: original [1]
            vec_u64.clone(),  // r6: fresh []
            vec_u64.clone(),  // r7: phi
            vec_u64,          // r8: pushed
            ValueShape::U64,  // r9: len(r5)
            ValueShape::U64,  // r10: len(r8)
            ValueShape::U64,  // r11: r9 + r10
        ],
        blocks: vec![
            BasicBlock {
                operations: vec![
                    Op::Const { dest: Reg(1), value: Value::U64(0) },
                    Op::Const { dest: Reg(2), value: Value::U64(1) },
                    Op::Const { dest: Reg(3), value: Value::U64(2) },
                    Op::VecNew { dest: Reg(4), capacity: Reg(1) },
                    Op::VecPush { dest: Reg(5), source: Reg(4), value: Reg(2) },
                ],
                exit: Some(Exit::Branch { condition: Reg(0), yes: Block(1), no: Block(2) }),
                fault_target: None,
            },
            BasicBlock {
                operations: vec![],
                exit: Some(Exit::Jump(Block(3))),
                fault_target: None,
            },
            BasicBlock {
                operations: vec![Op::VecNew { dest: Reg(6), capacity: Reg(1) }],
                exit: Some(Exit::Jump(Block(3))),
                fault_target: None,
            },
            BasicBlock {
                operations: vec![
                    Op::Phi {
                        dest: Reg(7),
                        sources: vec![(Block(1), Reg(5)), (Block(2), Reg(6))],
                    },
                    Op::VecPush { dest: Reg(8), source: Reg(7), value: Reg(3) },
                    Op::Len { dest: Reg(9), source: Reg(5) },
                    Op::Len { dest: Reg(10), source: Reg(8) },
                    Op::Binary { dest: Reg(11), op: Binary::Add, left: Reg(9), right: Reg(10) },
                ],
                exit: Some(Exit::Return(Reg(11))),
                fault_target: None,
            },
        ],
        captures: vec![],
        recoverable: false,
    };
    let program = Program::new(vec![func]).expect("prepare direct MIR program");
    for (flag, expected) in [(true, 3u64), (false, 2u64)] {
        let mir = program.run_with_engine("phi_vec_copy", &[Value::Bool(flag)], Options::default(), Engine::Mir);
        let jit = program.run_with_engine("phi_vec_copy", &[Value::Bool(flag)], Options::default(), Engine::CraneliftJit);
        assert_eq!(mir.error, None);
        assert_eq!(jit.error, None);
        assert_eq!(jit.stats.backend, "cranelift-jit");
        assert_eq!(mir.reply, Some(Value::U64(expected)));
        assert_eq!(jit.reply, Some(Value::U64(expected)));
    }
}

#[test]
fn phi_copy_keeps_a_read_only_vec_snapshot_when_the_source_changes() {
    // build_program feeds lowered MIR directly to Program::new. MIR can keep
    // both registers live even when the source ownership checker requires clone.
    let program = build_program(r#"
        grow(v: Vec<u64>): u64 -> vec_push(v, 2), return len(v) .
        snapshot(flag: bool): u64 ->
            original: Vec<u64> = vec_with_capacity(4),
            vec_push(original, 1),
            chosen: Vec<u64> = if flag -> original; _ -> vec_new() end,
            vec_push(original, 2),
            return len(original) + len(chosen)
        .
        through_call(flag: bool): u64 ->
            original: Vec<u64> = vec_with_capacity(4),
            vec_push(original, 1),
            chosen: Vec<u64> = if flag -> original; _ -> vec_new() end,
            size = grow(original),
            return size + len(chosen)
        .
        later(flag: bool, write: bool): u64 ->
            original: Vec<u64> = vec_with_capacity(4),
            vec_push(original, 1),
            chosen: Vec<u64> = if flag -> original; _ -> vec_new() end,
            if write -> begin vec_push(original, 2) end end,
            return len(original) + len(chosen)
        .
    "#);
    for name in ["snapshot", "through_call"] {
        for flag in [true, false] {
            assert_matches_mir(&program, name, &[Value::Bool(flag)]);
        }
    }
    for flag in [true, false] {
        for write in [true, false] {
            assert_matches_mir(&program, "later", &[Value::Bool(flag), Value::Bool(write)]);
        }
    }
}

#[test]
fn phi_copy_read_only_vec_loop_uses_bounded_memory() {
    let program = build_program(r#"
        count(flag: bool): u64 ->
            a: Vec<u64> = vec_new(), vec_push(a, 1),
            b: Vec<u64> = vec_new(),
            total: u64 = 0,
            i: u64 = 0,
            while i < 16384 {
                choice: Vec<u64> = if flag -> a; _ -> b end,
                total += len(choice) + len(a) + len(b),
                i += 1
            },
            return total
        .
    "#);
    for (flag, expected) in [(true, 32768), (false, 16384)] {
        let out = program.run_with_engine(
            "count",
            &[Value::Bool(flag)],
            Options { max_memory_bytes: 32 * 1024, ..Options::default() },
            Engine::CraneliftJit,
        );
        assert_eq!(out.stats.backend, "cranelift-jit");
        assert_eq!(out.error, None);
        assert_eq!(out.reply, Some(Value::U64(expected)));
    }
}

#[test]
fn phi_copy_arrays_share_reads_and_detach_on_element_updates() {
    let program = build_program(r#"
        first(a: [u64; 4]): u64 -> return a[0] .
        change(a: [u64; 4]): u64 -> a[0] = 99, return a[0] .
        loop_read(flag: bool, n: u64): u64 ->
            a: [u64; 4] = [1, 2, 3, 4],
            b: [u64; 4] = [5, 6, 7, 8],
            total: u64 = 0,
            i: u64 = 0,
            while i < n {
                choice: [u64; 4] = if flag -> a; _ -> b end,
                total += first(choice),
                i += 1
            },
            return total
        .
        write(flag: bool): u64 ->
            a: [u64; 4] = [1, 2, 3, 4],
            b: [u64; 4] = [5, 6, 7, 8],
            choice: [u64; 4] = if flag -> a; _ -> b end,
            updated = change(choice),
            return updated + choice[0] + a[0] + b[0]
        .
    "#);
    for (flag, first) in [(true, 1), (false, 5)] {
        assert_matches_mir(&program, "write", &[Value::Bool(flag)]);
        let rounds = 8192;
        let out = program.run_with_engine(
            "loop_read",
            &[Value::Bool(flag), Value::U64(rounds)],
            Options { max_memory_bytes: 64 * 1024, ..Options::default() },
            Engine::CraneliftJit,
        );
        assert_eq!(out.stats.backend, "cranelift-jit");
        assert_eq!(out.error, None);
        assert_eq!(out.reply, Some(Value::U64(first * rounds)));
    }
}

#[test]
fn erlang_tier2_value_builtins_run_on_cranelift_jit_and_enforce_fuel_and_memory() {
    let program = build_program(r#"
        zlib_roundtrip(data: Binary): Result<bool, String> ->
            c = std::zlib::compress(clone(data))?,
            u = std::zlib::uncompress(c)?,
            g = std::zlib::gzip(clone(data))?,
            ug = std::zlib::gunzip(g)?,
            r = std::zlib::zip(clone(data))?,
            ur = std::zlib::unzip(r)?,
            ok_crc = std::zlib::crc32(clone(data)) == std::zlib::crc32(u),
            ok_adler = std::zlib::adler32(clone(data)) == std::zlib::adler32(ug),
            ok_len = len(ur) == len(data),
            return Ok(ok_crc andalso ok_adler andalso ok_len)
        .
        zip_roundtrip(data: Binary): Result<u64, String> ->
            files: Vec<{String, Binary}> = vec_new(),
            vec_push(files, {"hello.txt", data}),
            archive = std::zip::create(files)?,
            listing = std::zip::list_dir(clone(archive))?,
            extracted = std::zip::extract(archive)?,
            return Ok(len(listing) + len(extracted))
        .
        crypto_and_re(data: Binary, text: String): Result<bool, String> ->
            h = std::crypto::hash("sha256", clone(data))?,
            m = std::crypto::mac("sha256", std::text::encode_utf8("secret"), data)?,
            eq_same = std::crypto::hash_equals(clone(h), h),
            eq_diff = std::crypto::hash_equals(m, std::text::encode_utf8("wrong")),
            found = std::re::run(clone(text), "[0-9]+")?,
            all = std::re::find_all(clone(text), "[0-9]+")?,
            replaced = std::re::replace(clone(text), "[0-9]+", "X", true)?,
            parts = std::re::split(text, ",")?,
            has_match = case found of Some(_) -> true; None -> false end,
            return Ok(eq_same andalso (not eq_diff) andalso has_match andalso len(all) == 2 andalso str_eq(replaced, "aX,bX") andalso len(parts) == 2)
        .
    "#);

    let payload = Value::Bytes(b"erlang-jit-codec-payload-".repeat(16).into());
    assert_matches_mir(&program, "zlib_roundtrip", std::slice::from_ref(&payload));
    assert_matches_mir(&program, "zip_roundtrip", std::slice::from_ref(&payload));
    assert_matches_mir(&program, "crypto_and_re", &[payload.clone(), Value::Text("a12,b34".into())]);

    // Verify byte-scaled fuel and memory limits on Cranelift JIT
    let small = Value::Bytes(b"x".repeat(64).into());
    let large = Value::Bytes(b"x".repeat(8192).into());
    let small_out = program.run_with_engine("zlib_roundtrip", &[small], Options::default(), Engine::CraneliftJit);
    let large_out = program.run_with_engine("zlib_roundtrip", std::slice::from_ref(&large), Options::default(), Engine::CraneliftJit);
    assert_eq!(small_out.stats.backend, "cranelift-jit");
    assert_eq!(large_out.stats.backend, "cranelift-jit");
    assert!(large_out.stats.fuel_used > small_out.stats.fuel_used,
        "expected fuel to scale with input bytes: large={} small={}",
        large_out.stats.fuel_used, small_out.stats.fuel_used);

    let mem_fail = program.run_with_engine(
        "zip_roundtrip",
        &[large],
        Options { max_memory_bytes: 1024, ..Options::default() },
        Engine::CraneliftJit,
    );
    assert_eq!(mem_fail.error, Some(Error::MemoryExceeded));

    // Also gate AEAD, PBKDF2, and high-frequency binary builtins on Cranelift JIT
    let ext = build_program(r#"
        aead_and_binary(data: Binary): Result<bool, String> ->
            key = std::crypto::pbkdf2("sha256", std::text::encode_utf8("pw"), std::text::encode_utf8("salt"), 10, 32)?,
            iv = std::text::encode_utf8("0123456789ab"),
            aad = std::text::encode_utf8("aad"),
            {ct, tag} = std::crypto::aead_encrypt("aes_256_gcm", clone(key), clone(iv), clone(data), clone(aad))?,
            plain = std::crypto::aead_decrypt("aes_256_gcm", key, iv, ct, aad, tag)?,
            ms = std::binary::matches(clone(plain), std::text::encode_utf8("-")),
            parts = std::binary::split(clone(plain), std::text::encode_utf8("-"), true),
            rep = std::binary::replace(clone(plain), std::text::encode_utf8("-"), std::text::encode_utf8("_"), true)?,
            dup = std::binary::copy(std::text::encode_utf8("ab"), 3)?,
            return Ok(len(plain) == len(data) andalso len(ms) > 0 andalso len(parts) == len(ms) + 1 andalso len(rep) == len(data) andalso len(dup) == 6)
        .
    "#);
    assert_matches_mir(&ext, "aead_and_binary", &[payload]);
}

#[test]
fn large_config_as_code_table_uses_log_n_bst_and_runs_fast_on_cranelift_jit() {
    // Erlang-style config-as-code: item_cfg:get(1) -> Some(Item{...}); ...; get(10000) -> ...; get(_) -> None.
    let count: i64 = 10_000;
    let mut src = String::with_capacity(count as usize * 80);
    src.push_str("struct Item { id: i64, atk: i64, price: i64 }\n");
    src.push_str("get(id: i64): Option<Item> ->\n  case id of\n");
    for i in 1..=count {
        use std::fmt::Write;
        let _ = writeln!(
            src,
            "    {i} -> Some(Item {{ id: {i}, atk: {}, price: {} }});",
            i * 3,
            i * 10
        );
    }
    src.push_str("    _ -> None\n  end.\n");
    src.push_str("lookup_atk(id: i64): i64 -> case get(id) of Some(it) -> it.atk; None -> -1 end.\n");

    let t0 = Instant::now();
    let program = build_program(&src);
    let compile_ms = t0.elapsed().as_millis();

    let t1 = Instant::now();
    let hit_last = program.run_with_engine(
        "lookup_atk",
        &[Value::I64(10_000)],
        Options::default(),
        Engine::CraneliftJit,
    );
    let jit_first_ms = t1.elapsed().as_millis();
    assert_eq!(hit_last.stats.backend, "cranelift-jit");
    assert_eq!(hit_last.error, None);
    assert_eq!(hit_last.reply, Some(Value::I64(30_000)));
    // With O(log2 10000) ~= 14 comparisons, fuel must be tiny (< 200), not ~10,000+!
    assert!(
        hit_last.stats.fuel_used < 200,
        "expected O(log N) fuel for 10,000-arm config table, got {} (compile={}ms, jit={}ms)",
        hit_last.stats.fuel_used,
        compile_ms,
        jit_first_ms
    );

    let miss = program.run_with_engine(
        "lookup_atk",
        &[Value::I64(99_999)],
        Options::default(),
        Engine::CraneliftJit,
    );
    assert_eq!(miss.reply, Some(Value::I64(-1)));
    assert!(miss.stats.fuel_used < 200);

    let hit_first = program.run_with_engine(
        "lookup_atk",
        &[Value::I64(1)],
        Options::default(),
        Engine::CraneliftJit,
    );
    assert_eq!(hit_first.reply, Some(Value::I64(3)));
    eprintln!(
        "10,000-entry item_cfg: compile={}ms, first_jit+run={}ms, fuel(id=10000)={}",
        compile_ms, jit_first_ms, hit_last.stats.fuel_used
    );
}

#[test]
fn erlang_multi_clause_100k_sparse_config_table_compiles_to_one_block_and_runs_o1() {
    // Erlang multi-clause syntax with 100,000 sparse keys: 1, 100, 200, ... 10_000_000!
    // Must compile to 1 basic block (Tier A ConstTable) and run in O(1) on Cranelift JIT.
    let count: i64 = 100_000;
    let mut src = String::with_capacity(count as usize * 64);
    src.push_str("struct Item { id: i64, atk: i64, price: i64 }\n");
    for i in 1..=count {
        use std::fmt::Write;
        let key = if i == 1 { 1 } else { i * 100 };
        if i == 1 {
            let _ = writeln!(
                src,
                "get({key}): Option<Item> -> Some(Item {{ id: {key}, atk: {}, price: {} }});",
                key * 3,
                key * 10
            );
        } else {
            let _ = writeln!(
                src,
                "get({key}) -> Some(Item {{ id: {key}, atk: {}, price: {} }});",
                key * 3,
                key * 10
            );
        }
    }
    src.push_str("get(_) -> None.\n");
    src.push_str("lookup_atk(id: i64): i64 -> case get(id) of Some(it) -> it.atk; None -> -1 end.\n");

    let t0 = Instant::now();
    let ast = celc_parser::parse(&src).expect("parse 100k multi-clause");
    let parse_ms = t0.elapsed().as_millis();
    let t1 = Instant::now();
    let mir = nested::lower(&ast).expect("lower 100k MIR");
    let lower_ms = t1.elapsed().as_millis();
    let get_blocks = mir.iter().find(|f| f.name == "get").expect("get fn").blocks.len();
    assert_eq!(
        get_blocks,
        1,
        "100,000-clause constant config table must fold to 1 basic block, got {}",
        get_blocks
    );

    let program = Program::new(mir).expect("prepare Program");
    let t2 = Instant::now();
    let first = program.run_with_engine("lookup_atk", &[Value::I64(1)], Options::default(), Engine::CraneliftJit);
    let jit_ms = t2.elapsed().as_millis();
    let last_key = count * 100;
    let last = program.run_with_engine("lookup_atk", &[Value::I64(last_key)], Options::default(), Engine::CraneliftJit);
    let miss = program.run_with_engine("lookup_atk", &[Value::I64(777)], Options::default(), Engine::CraneliftJit);

    assert_eq!(first.stats.backend, "cranelift-jit");
    assert_eq!(last.stats.backend, "cranelift-jit");
    assert_eq!(first.reply, Some(Value::I64(3)));
    assert_eq!(last.reply, Some(Value::I64(last_key * 3)));
    assert_eq!(miss.reply, Some(Value::I64(-1)));
    // Identical O(1) fuel regardless of key=1 vs key=10,000,000!
    assert_eq!(first.stats.fuel_used, last.stats.fuel_used);
    assert_matches_mir(&program, "lookup_atk", &[Value::I64(last_key)]);
    eprintln!(
        "100,000-clause sparse Erlang multi-clause: parse={}ms, mir={}ms, jit+first_run={}ms, blocks={}, fuel(1)={}, fuel(10M)={}",
        parse_ms, lower_ms, jit_ms, get_blocks, first.stats.fuel_used, last.stats.fuel_used
    );
}

#[test]
fn benchmark_static_const_table_and_dynamic_bst_latency_ns() {
    // 1. 100,000-clause sparse static ConstTable (key = 1, 100, 200, ... 10_000_000)
    let count: i64 = 100_000;
    let mut src = String::with_capacity(count as usize * 64 + 512);
    src.push_str("struct Item { id: i64, atk: i64, price: i64 }\n");
    for i in 1..=count {
        use std::fmt::Write;
        let key = if i == 1 { 1 } else { i * 100 };
        if i == 1 {
            let _ = writeln!(src, "get({key}): Option<Item> -> Some(Item {{ id: {key}, atk: {}, price: {} }});", key * 3, key * 10);
        } else {
            let _ = writeln!(src, "get({key}) -> Some(Item {{ id: {key}, atk: {}, price: {} }});", key * 3, key * 10);
        }
    }
    src.push_str("get(_) -> None.\n");
    src.push_str(
        "bench(key: i64, n: i64): i64 ->\n  acc: i64 = 0, i: i64 = 0,\n  while i < n begin\n    v = case get(key) of Some(it) -> it.atk; None -> 0 end,\n    acc += v, i += 1\n  end,\n  acc.\n",
    );
    let program = build_program(&src);
    let opts = Options::default();
    // Warmup JIT
    let _ = program.run_with_engine("bench", &[Value::I64(1), Value::I64(10)], opts.clone(), Engine::CraneliftJit);
    let iters: i64 = 1_000_000;
    let t1 = Instant::now();
    let r1 = program.run_with_engine("bench", &[Value::I64(1), Value::I64(iters)], opts.clone(), Engine::CraneliftJit);
    let ns1 = t1.elapsed().as_nanos() as f64 / iters as f64;
    let last_key = count * 100;
    let t2 = Instant::now();
    let r2 = program.run_with_engine("bench", &[Value::I64(last_key), Value::I64(iters)], opts.clone(), Engine::CraneliftJit);
    let ns2 = t2.elapsed().as_nanos() as f64 / iters as f64;
    assert_eq!(r1.stats.backend, "cranelift-jit");
    assert_eq!(r1.reply, Some(Value::I64(3 * iters)));
    assert_eq!(r2.reply, Some(Value::I64(last_key * 3 * iters)));
    eprintln!("STATIC 100k ConstTable (1M calls): key(1)={ns1:.1} ns/op, key(10M)={ns2:.1} ns/op");

    // 2. 1,000-clause sparse DYNAMIC branches (Tier B: O(log2 N) BST + tail return, NOT ConstTable)
    let dyn_count: i64 = 1_000;
    let mut dsrc = String::with_capacity(dyn_count as usize * 64 + 512);
    dsrc.push_str("calc(x: i64, k: i64): i64 -> x * 3 + k.\n");
    dsrc.push_str("dyn_get(key: i64, x: i64): i64 ->\n  case key of\n");
    for i in 1..=dyn_count {
        use std::fmt::Write;
        let key = if i == 1 { 1 } else { i * 100 };
        let _ = writeln!(dsrc, "    {key} -> calc(x, {i});");
    }
    dsrc.push_str("    _ -> 0\n  end.\n");
    dsrc.push_str(
        "bench_dyn(key: i64, n: i64): i64 ->\n  acc: i64 = 0, i: i64 = 0,\n  while i < n begin\n    acc += dyn_get(key, i),\n    i += 1\n  end,\n  acc.\n",
    );
    let td0 = Instant::now();
    let dast = celc_parser::parse(&dsrc).expect("parse 1k dynamic");
    let dmir = nested::lower(&dast).expect("lower 1k dynamic");
    let dblocks = dmir.iter().find(|f| f.name == "dyn_get").unwrap().blocks.len();
    assert!(dblocks > 1, "dynamic branches must use Tier B BST, not ConstTable");
    let dprog = Program::new(dmir).expect("prepare 1k dynamic");
    let dcompile_ms = td0.elapsed().as_millis();
    let _ = dprog.run_with_engine("bench_dyn", &[Value::I64(1), Value::I64(10)], opts.clone(), Engine::CraneliftJit);
    let td1 = Instant::now();
    let dr1 = dprog.run_with_engine("bench_dyn", &[Value::I64(1), Value::I64(iters)], opts.clone(), Engine::CraneliftJit);
    let dns1 = td1.elapsed().as_nanos() as f64 / iters as f64;
    let dlast_key = dyn_count * 100;
    let td2 = Instant::now();
    let dr2 = dprog.run_with_engine("bench_dyn", &[Value::I64(dlast_key), Value::I64(iters)], opts, Engine::CraneliftJit);
    let dns2 = td2.elapsed().as_nanos() as f64 / iters as f64;
    assert_eq!(dr1.stats.backend, "cranelift-jit");
    assert_eq!(dr2.stats.backend, "cranelift-jit");
    assert_eq!(dr1.error, None);
    assert_eq!(dr2.error, None);
    eprintln!(
        "DYNAMIC 1k BST+TailRet (1M calls): compile={dcompile_ms}ms, blocks={dblocks}, key(1)={dns1:.1} ns/op, key(100k)={dns2:.1} ns/op"
    );
}

#[test]
fn review_regressions_single_binary_budget_and_byte_range() {
    // #1: <<42/binary>> must fail typechecking/lowering rather than returning integer 42
    let bad = celc_parser::parse("main(): i64 -> <<42/binary>>.").expect("parse");
    assert!(
        nested::lower(&bad).is_err(),
        "<<42/binary>> must be rejected rather than returning i64"
    );

    // #7: bare default byte 300 must be rejected even next to an explicit segment,
    // while explicit 300:8 truncates to 44.
    let bad_byte = build_program("main(): Binary -> <<300, 0:8>>.");
    let bad_byte_res = bad_byte.run_with_engine("main", &[], Options::default(), Engine::CraneliftJit);
    assert!(
        bad_byte_res.error.is_some(),
        "<<300, 0:8>> must reject bare out-of-range byte 300"
    );

    let trunc = build_program("main(): u64 -> b = <<300:8, 0:8>>, b[0].");
    let trunc_res = trunc.run_with_engine("main", &[], Options::default(), Engine::CraneliftJit);
    assert_eq!(trunc_res.error, None);
    assert_eq!(trunc_res.reply, Some(Value::U64(44)));

    // #5: 1-byte slice from a 4 KiB Binary must decode UTF-8 under a 64 KiB memory quota
    let slice_prog = build_program(r#"
        decode_one(big: Binary): Result<String, String> ->
            sub = binary_slice(big, 0, 1),
            std::text::decode_utf8(sub).
    "#);
    let opts = Options { max_memory_bytes: 64 * 1024, ..Options::default() };
    let big = Value::Bytes(vec![b'A'; 4096].into());
    let res = slice_prog.run_with_engine("decode_one", std::slice::from_ref(&big), opts.clone(), Engine::CraneliftJit);
    assert_eq!(res.error, None, "1-byte CowBinary slice should not be charged 4 KiB codec budget");
    assert_eq!(res.reply, Some(Value::Ok(Box::new(Value::Text("A".into())))));

    // #6 (review 2) & #3 (review 3): matching a single signed byte on a 4 KiB Binary under 64 KiB quota
    // must succeed on BOTH Cranelift JIT and MIR interpreter without billing 44x the entire buffer.
    let signed_prog = build_program(r#"
        head_signed(big: Binary): i64 ->
            case big of
                <<x:8/signed, _/binary>> -> x;
                _ -> 0
            end.
    "#);
    let signed_jit = signed_prog.run_with_engine("head_signed", std::slice::from_ref(&big), opts.clone(), Engine::CraneliftJit);
    assert_eq!(signed_jit.error, None, "JIT fixed-width signed read should not bill entire 4 KiB binary");
    assert_eq!(signed_jit.reply, Some(Value::I64(b'A' as i64)));
    let signed_mir = signed_prog.run_with_engine("head_signed", std::slice::from_ref(&big), opts, Engine::Mir);
    assert_eq!(signed_mir.error, None, "MIR fixed-width signed read should not bill entire 4 KiB binary");
    assert_eq!(signed_mir.reply, Some(Value::I64(b'A' as i64)));

    // #4 (review 2 & 3): <<_:8, _/binary>> covers all non-empty binaries, so both <<1>> and <<_/utf8>> after it are unreachable
    assert!(
        celc_parser::parse("f(b: Binary): i64 -> case b of <<_:8, _/binary>> -> 1; <<1>> -> 2; <<>> -> 0 end.").is_err(),
        "<<1>> after <<_:8, _/binary>> must be rejected as unreachable"
    );
    assert!(
        celc_parser::parse("f(b: Binary): i64 -> case b of <<_:8, _/binary>> -> 1; <<_/utf8>> -> 2; <<>> -> 0 end.").is_err(),
        "<<_/utf8>> after <<_:8, _/binary>> must be rejected as unreachable"
    );
    // #2 (review 3): overflowing float literals must be rejected in both /float patterns and constructors
    assert!(
        celc_parser::parse("f(b: Binary): bool -> case b of <<1e400:64/float>> -> true; _ -> false end.").is_err(),
        "overflowing float literal 1e400 must be rejected in /float pattern"
    );
    assert!(
        celc_parser::parse("f(): Binary -> <<1e40:32/float>>.").is_err(),
        "overflowing f32 literal 1e40 must be rejected in 32-bit /float constructor"
    );
}

#[test]
fn print_bool_numeric_abi_matches_mir_and_jit_with_exact_output_budget() {
    let program = build_program(
        "emit(flag:bool):bool -> print_bool(flag), print_bool(not flag), return flag .",
    );
    assert!(program.supports_cranelift_jit("emit"));
    for (flag, expected) in [(true, b"10"), (false, b"01")] {
        let args = [Value::Bool(flag)];
        for engine in [Engine::Mir, Engine::CraneliftJit] {
            let out = program.run_with_engine(
                "emit", &args, Options { max_output_bytes: 2, ..Options::default() }, engine,
            );
            if engine == Engine::CraneliftJit {
                assert_eq!(out.stats.backend, "cranelift-jit");
            }
            assert_eq!(out.error, None);
            assert_eq!(out.reply, Some(Value::Bool(flag)));
            assert_eq!(&out.output, expected);
            let limited = program.run_with_engine(
                "emit", &args, Options { max_output_bytes: 1, ..Options::default() }, engine,
            );
            assert_eq!(limited.error, Some(Error::OutputExceeded));
            assert_eq!(limited.output.as_slice(), &expected[..1]);
        }
    }
}

#[test]
fn atom_ids_are_shared_between_mir_jit_and_atom_table_keys(){
    let input=Value::atom("ready").unwrap();
    let shape=celc_mir::sum_layout::ValueShape::Atom;
    let Value::Atom(id)=input else{unreachable!()};
    let mut slots=Vec::new();
    super::encode_value(&shape,&Value::Atom(id),&mut slots).unwrap();
    assert_eq!(slots,vec![id.raw()]);
    assert_eq!(super::decode_value(&shape,&slots),Some((Value::Atom(id),1)));
    assert!(super::decode_value(&shape,&[u64::MAX]).is_none());
    assert!(super::decode_value(&shape,&[0]).is_none());
}

#[test]
#[ignore = "F-7 real Cranelift IR microbenchmark; run in --release with --ignored --nocapture"]
fn f7_cranelift_ir_vec_and_map_crud_bench() {
    let source = r#"
        vec_crud_once(size: u64): u64 ->
            v: Vec<u64> = vec_new(),
            i: u64 = 0,
            while i < size { vec_push(v, i + 1), i += 1 },

            reading = clone(v),
            i = 0,
            read_sum: u64 = 0,
            while i < size { read_sum += reading[i], i += 1 },

            i = 0,
            while i < size { v[i] = i + 2, i += 1 },

            walking = clone(v),
            walk_sum: u64 = 0,
            for x in walking { walk_sum += x },

            while len(v) > 0 { _ = vec_pop(v) },
            return read_sum + walk_sum
        .

        map_crud_once(size: u64): u64 ->
            m: Map<u64, u64> = map_new(),
            i: u64 = 1,
            while i <= size { map_put(m, i, i), i += 1 },

            reading = clone(m),
            i = 1,
            read_sum: u64 = 0,
            while i <= size {
                case map_get(reading, i) of
                    Some(v) -> read_sum += v;
                    None -> begin end
                end,
                i += 1
            },

            i = 1,
            while i <= size { map_put(m, i, i + 1), i += 1 },

            walking = clone(m),
            walk_sum: u64 = 0,
            for v in [val || _ := val <- walking] { walk_sum += v },

            i = 1,
            while i <= size { map_remove(m, i), i += 1 },
            return read_sum + walk_sum + len(m)
        .

        vec_bench(size: u64, reps: u64): u64 ->
            acc: u64 = 0,
            r: u64 = 0,
            while r < reps {
                acc += vec_crud_once(size),
                r += 1
            },
            return acc
        .

        map_bench(size: u64, reps: u64): u64 ->
            acc: u64 = 0,
            r: u64 = 0,
            while r < reps {
                acc += map_crud_once(size),
                r += 1
            },
            return acc
        .
    "#;
    let program = build_program(source);
    let size = 256u64;
    let expected_once = (size * (size + 1)) + size;
    let opts = Options::default();

    for entry in ["vec_bench", "map_bench"] {
        assert!(
            program.supports_cranelift_jit(entry),
            "{entry} should compile natively in cranelift_jit without falling back to resumable"
        );
        // Warmup JIT compilation and single repetition checksum check
        let warm = program.run_with_engine(
            entry,
            &[Value::U64(size), Value::U64(1)],
            opts.clone(),
            Engine::CraneliftJit,
        );
        assert_eq!(warm.error, None, "{entry} warmup error");
        assert_eq!(warm.stats.backend, "cranelift-jit");
        assert_eq!(warm.stats.jit_frames, "native-stack");
        assert_eq!(warm.reply, Some(Value::U64(expected_once)));

        let reps = 200u64;
        let t0 = Instant::now();
        let res = program.run_with_engine(
            entry,
            &[Value::U64(size), Value::U64(reps)],
            opts.clone(),
            Engine::CraneliftJit,
        );
        let elapsed_ns = t0.elapsed().as_nanos() as f64;
        assert_eq!(res.error, None, "{entry} bench error");
        assert_eq!(res.stats.backend, "cranelift-jit");
        assert_eq!(res.stats.jit_frames, "native-stack");
        assert_eq!(res.reply, Some(Value::U64(expected_once * reps)));
        let ns_per_item = elapsed_ns / ((size * reps) as f64);
        eprintln!(
            "F7_REAL_CRANELIFT_IR entry={entry} size={size} reps={reps} total_ms={:.3} ns_per_item={:.2} fuel={}",
            elapsed_ns / 1_000_000.0,
            ns_per_item,
            res.stats.fuel_used
        );
    }
}

#[test]
fn json_fast_paths_preflight_budget_before_work() {
    let program = build_program(r#"
        j_stringify(j: Json): String -> return std::json::stringify(j) .
        j_get(j: Json, k: String): Option<Json> -> return std::json::get(j, k) .
        j_as_str(j: Json): Option<String> -> return std::json::as_string(j) .
    "#);
    let payload = format!(r#"{{"k":"{}"}}"#, "a".repeat(2048));
    let j = Value::Record(vec![Value::Text(payload)]);
    let str_json = Value::Record(vec![Value::Text(format!(r#""{}""#, "b".repeat(2048)))]);

    // Normal execution matches MIR
    assert_matches_mir(&program, "j_stringify", std::slice::from_ref(&j));
    assert_matches_mir(&program, "j_get", &[j.clone(), Value::Text("k".into())]);
    assert_matches_mir(&program, "j_as_str", std::slice::from_ref(&str_json));

    // Tight memory limits must fail on preflight for all JSON fast paths
    for (entry, args) in [
        ("j_stringify", vec![j.clone()]),
        ("j_get", vec![j.clone(), Value::Text("k".into())]),
        ("j_as_str", vec![str_json.clone()]),
    ] {
        let low_mem = Options { max_memory_bytes: 1024, ..Options::default() };
        let jit_mem = program.run_with_engine(entry, &args, low_mem, Engine::CraneliftJit);
        assert_eq!(jit_mem.error, Some(Error::MemoryExceeded), "{entry} mem");
        assert_eq!(jit_mem.stats.backend, "cranelift-jit", "{entry} mem");
    }
}

#[test]
fn vec_cow_detach_deep_clones_nested_handles_across_mutators() {
    use celc_mir::nested::{BasicBlock, Binary, Exit, Function, Op, Reg, Signature};
    use celc_mir::sum_layout::{SumVariant, ValueShape};

    let inner_ty = ValueShape::Vector(Box::new(ValueShape::U64));
    let outer_ty = ValueShape::Vector(Box::new(inner_ty.clone()));
    let opt_inner_ty = ValueShape::Option(Box::new(inner_ty.clone()));

    let make_case = |name: &str, mode: u64| -> Function {
        let mut kinds = vec![
            ValueShape::U64,  // r0 = 0
            ValueShape::U64,  // r1 = 1
            ValueShape::U64,  // r2 = 10
            ValueShape::U64,  // r3 = 20
            ValueShape::U64,  // r4 = 99
            inner_ty.clone(), // r5
            inner_ty.clone(), // r6 = [10]
            inner_ty.clone(), // r7
            inner_ty.clone(), // r8 = [20]
            outer_ty.clone(), // r9
            outer_ty.clone(), // r10
            outer_ty.clone(), // r11 = v0
            inner_ty.clone(), // r12
            inner_ty.clone(), // r13 = [99]
        ];
        let mut ops = vec![
            Op::Const { dest: Reg(0), value: Value::U64(0) },
            Op::Const { dest: Reg(1), value: Value::U64(1) },
            Op::Const { dest: Reg(2), value: Value::U64(10) },
            Op::Const { dest: Reg(3), value: Value::U64(20) },
            Op::Const { dest: Reg(4), value: Value::U64(99) },
            Op::VecNew { dest: Reg(5), capacity: Reg(0) },
            Op::VecPush { dest: Reg(6), source: Reg(5), value: Reg(2) },
            Op::VecNew { dest: Reg(7), capacity: Reg(0) },
            Op::VecPush { dest: Reg(8), source: Reg(7), value: Reg(3) },
            Op::VecNew { dest: Reg(9), capacity: Reg(0) },
            Op::VecPush { dest: Reg(10), source: Reg(9), value: Reg(6) },
            Op::VecPush { dest: Reg(11), source: Reg(10), value: Reg(8) },
            Op::VecNew { dest: Reg(12), capacity: Reg(0) },
            Op::VecPush { dest: Reg(13), source: Reg(12), value: Reg(4) },
        ];
        kinds.push(outer_ty.clone()); // r14 = v1
        
        let popped_idx: usize = match mode {
            0 => {
                ops.push(Op::VecPush { dest: Reg(14), source: Reg(11), value: Reg(13) });
                0
            }
            1 => {
                ops.push(Op::WithIndex { dest: Reg(14), source: Reg(11), index: Reg(1), value: Reg(13) });
                0
            }
            2 => {
                ops.push(Op::VecInsert { dest: Reg(14), source: Reg(11), index: Reg(1), value: Reg(13) });
                0
            }
            3 => {
                ops.push(Op::VecReserve { dest: Reg(14), source: Reg(11), additional: Reg(1) });
                0
            }
            4 => {
                ops.push(Op::VecTruncate { dest: Reg(14), source: Reg(11), length: Reg(1) });
                0
            }
            5 => {
                ops.push(Op::VecReverse { dest: Reg(14), source: Reg(11) });
                0
            }
            6 => {
                ops.push(Op::VecSwap { dest: Reg(14), source: Reg(11), left: Reg(0), right: Reg(1) });
                0
            }
            7 => {
                kinds.push(opt_inner_ty.clone()); // r15 = Option<inner>
                ops.push(Op::VecPop { dest: Reg(15), updated: Reg(14), source: Reg(11) });
                15
            }
            8 => {
                kinds.push(inner_ty.clone()); // r15 = removed inner
                ops.push(Op::VecRemove { dest: Reg(15), updated: Reg(14), source: Reg(11), index: Reg(0) });
                15
            }
            _ => unreachable!(),
        };

        // Pop from v1 (moved==1 since v1 dies here) and mutate the popped inner Vec<u64> in-place.
        let r_v1_after = Reg(kinds.len()); kinds.push(outer_ty.clone());
        let r_v1_opt = Reg(kinds.len()); kinds.push(opt_inner_ty.clone());
        let r_v1_inner = Reg(kinds.len()); kinds.push(inner_ty.clone());
        let r_v1_mut = Reg(kinds.len()); kinds.push(inner_ty.clone());
        ops.push(Op::VecPop { dest: r_v1_opt, updated: r_v1_after, source: Reg(14) });
        ops.push(Op::Extract { dest: r_v1_inner, source: r_v1_opt, variant: SumVariant::Some });
        ops.push(Op::VecPush { dest: r_v1_mut, source: r_v1_inner, value: Reg(4) });

        // Also mutate the popped/removed element from mode 7 / 8!
        let r_extra_len = if mode == 7 {
            let r_unw = Reg(kinds.len()); kinds.push(inner_ty.clone());
            let r_mut = Reg(kinds.len()); kinds.push(inner_ty.clone());
            let r_len = Reg(kinds.len()); kinds.push(ValueShape::U64);
            ops.push(Op::Extract { dest: r_unw, source: Reg(popped_idx), variant: SumVariant::Some });
            ops.push(Op::VecPush { dest: r_mut, source: r_unw, value: Reg(4) });
            ops.push(Op::Len { dest: r_len, source: r_mut });
            Some(r_len)
        } else if mode == 8 {
            let r_mut = Reg(kinds.len()); kinds.push(inner_ty.clone());
            let r_len = Reg(kinds.len()); kinds.push(ValueShape::U64);
            ops.push(Op::VecPush { dest: r_mut, source: Reg(popped_idx), value: Reg(4) });
            ops.push(Op::Len { dest: r_len, source: r_mut });
            Some(r_len)
        } else {
            None
        };

        let r_orig0 = Reg(kinds.len()); kinds.push(inner_ty.clone());
        let r_orig1 = Reg(kinds.len()); kinds.push(inner_ty.clone());
        let r_l0 = Reg(kinds.len()); kinds.push(ValueShape::U64);
        let r_l1 = Reg(kinds.len()); kinds.push(ValueShape::U64);
        let r_lm = Reg(kinds.len()); kinds.push(ValueShape::U64);
        let r_100 = Reg(kinds.len()); kinds.push(ValueShape::U64);
        let r_10 = Reg(kinds.len()); kinds.push(ValueShape::U64);
        let r_t0 = Reg(kinds.len()); kinds.push(ValueShape::U64);
        let r_t1 = Reg(kinds.len()); kinds.push(ValueShape::U64);
        let r_s0 = Reg(kinds.len()); kinds.push(ValueShape::U64);
        let r_s1 = Reg(kinds.len()); kinds.push(ValueShape::U64);
        ops.extend([
            Op::Index { dest: r_orig0, source: Reg(11), index: Reg(0) },
            Op::Index { dest: r_orig1, source: Reg(11), index: Reg(1) },
            Op::Len { dest: r_l0, source: r_orig0 },
            Op::Len { dest: r_l1, source: r_orig1 },
            Op::Len { dest: r_lm, source: r_v1_mut },
            Op::Const { dest: r_100, value: Value::U64(100) },
            Op::Const { dest: r_10, value: Value::U64(10) },
            Op::Binary { dest: r_t0, op: Binary::Multiply, left: r_l0, right: r_100 },
            Op::Binary { dest: r_t1, op: Binary::Multiply, left: r_l1, right: r_10 },
            Op::Binary { dest: r_s0, op: Binary::Add, left: r_t0, right: r_t1 },
            Op::Binary { dest: r_s1, op: Binary::Add, left: r_s0, right: r_lm },
        ]);
        let ret_reg = if let Some(re) = r_extra_len {
            let r_final = Reg(kinds.len()); kinds.push(ValueShape::U64);
            ops.push(Op::Binary { dest: r_final, op: Binary::Add, left: r_s1, right: re });
            r_final
        } else {
            r_s1
        };

        Function {
            name: name.into(),
            file: None,
            locations: vec![],
            const_tables: Vec::new(), borrowed_params: Vec::new(),
            signature: Signature { parameters: vec![], result: Some(ValueShape::U64) },
            parameters: vec![],
            kinds,
            blocks: vec![BasicBlock { operations: ops, exit: Some(Exit::Return(ret_reg)), fault_target: None }],
            captures: vec![],
            recoverable: false,
        }
    };

    let names = [
        ("cow_push", 0u64, 112u64),
        ("cow_set", 1, 112),
        ("cow_insert", 2, 112),
        ("cow_reserve", 3, 112),
        ("cow_truncate", 4, 112),
        ("cow_reverse", 5, 112),
        ("cow_swap", 6, 112),
        ("cow_pop", 7, 114),
        ("cow_remove", 8, 114),
    ];
    let funcs: Vec<Function> = names.iter().map(|(n, m, _)| make_case(n, *m)).collect();
    let program = Program::new(funcs).expect("prepare vec cow isolation program");
    for (name, _, expected) in names {
        let mir = program.run_with_engine(name, &[], Options::default(), Engine::Mir);
        let jit = program.run_with_engine(name, &[], Options::default(), Engine::CraneliftJit);
        assert_eq!(mir.error, None, "{name} mir");
        assert_eq!(jit.error, None, "{name} jit");
        assert_eq!(jit.stats.backend, "cranelift-jit", "{name}");
        assert_eq!(mir.reply, Some(Value::U64(expected)), "{name} mir reply");
        assert_eq!(jit.reply, Some(Value::U64(expected)), "{name} jit reply");
    }
}

#[test]
fn map_cow_detach_deep_clones_nested_values() {
    use celc_mir::nested::{BasicBlock, Binary, Exit, Function, Op, Reg, Signature};
    use celc_mir::sum_layout::{SumVariant, ValueShape};

    let make_map_shape = |k: ValueShape, v: ValueShape| {
        ValueShape::Map(Box::new(ValueShape::Struct {
            name: "__cel_map_entry".into(),
            fields: vec![("key".into(), k), ("value".into(), v)],
        }))
    };

    let inner_ty = ValueShape::Vector(Box::new(ValueShape::U64));
    let opt_inner_ty = ValueShape::Option(Box::new(inner_ty.clone()));
    let scalar_map_ty = make_map_shape(ValueShape::U64, inner_ty.clone());

    let scalar_fn = Function {
        name: "map_scalar_cow".into(),
        file: None,
        locations: vec![],
        const_tables: Vec::new(), borrowed_params: Vec::new(),
        signature: Signature { parameters: vec![], result: Some(ValueShape::U64) },
        parameters: vec![],
        kinds: vec![
            ValueShape::U64,       // r0 = 0
            ValueShape::U64,       // r1 = 1
            ValueShape::U64,       // r2 = 2
            ValueShape::U64,       // r3 = 3
            ValueShape::U64,       // r4 = 10
            ValueShape::U64,       // r5 = 20
            ValueShape::U64,       // r6 = 30
            inner_ty.clone(),      // r7
            inner_ty.clone(),      // r8 = [10]
            inner_ty.clone(),      // r9
            inner_ty.clone(),      // r10 = [20]
            inner_ty.clone(),      // r11
            inner_ty.clone(),      // r12 = [30]
            scalar_map_ty.clone(), // r13 = {}
            scalar_map_ty.clone(), // r14 = {1: [10]}
            scalar_map_ty.clone(), // r15 = m0 = {1: [10], 2: [20]}
            scalar_map_ty.clone(), // r16 = m1 = put(m0, 3, [30]) (moved==0)
            scalar_map_ty.clone(), // r17 = m2
            opt_inner_ty.clone(),  // r18 = removed Option<[10]>
            inner_ty.clone(),      // r19 = unwrapped [10]
            inner_ty.clone(),      // r20 = mutated [10, 30]
            opt_inner_ty.clone(),  // r21 = map_get(m0, 1)
            inner_ty.clone(),      // r22 = orig [10]
            ValueShape::U64,       // r23 = len(orig)
            ValueShape::U64,       // r24 = len(mutated)
            ValueShape::U64,       // r25 = 10
            ValueShape::U64,       // r26 = r23 * 10
            ValueShape::U64,       // r27 = r26 + r24 (expected 12)
        ],
        blocks: vec![BasicBlock {
            operations: vec![
                Op::Const { dest: Reg(0), value: Value::U64(0) },
                Op::Const { dest: Reg(1), value: Value::U64(1) },
                Op::Const { dest: Reg(2), value: Value::U64(2) },
                Op::Const { dest: Reg(3), value: Value::U64(3) },
                Op::Const { dest: Reg(4), value: Value::U64(10) },
                Op::Const { dest: Reg(5), value: Value::U64(20) },
                Op::Const { dest: Reg(6), value: Value::U64(30) },
                Op::VecNew { dest: Reg(7), capacity: Reg(0) },
                Op::VecPush { dest: Reg(8), source: Reg(7), value: Reg(4) },
                Op::VecNew { dest: Reg(9), capacity: Reg(0) },
                Op::VecPush { dest: Reg(10), source: Reg(9), value: Reg(5) },
                Op::VecNew { dest: Reg(11), capacity: Reg(0) },
                Op::VecPush { dest: Reg(12), source: Reg(11), value: Reg(6) },
                Op::MapNew { dest: Reg(13) },
                Op::MapPut { dest: Reg(14), source: Reg(13), key: Reg(1), value: Reg(8) },
                Op::MapPut { dest: Reg(15), source: Reg(14), key: Reg(2), value: Reg(10) },
                Op::MapPut { dest: Reg(16), source: Reg(15), key: Reg(3), value: Reg(12) },
                Op::MapRemove { dest: Reg(18), updated: Reg(17), source: Reg(16), key: Reg(1) },
                Op::Extract { dest: Reg(19), source: Reg(18), variant: SumVariant::Some },
                Op::VecPush { dest: Reg(20), source: Reg(19), value: Reg(6) },
                Op::MapGet { dest: Reg(21), source: Reg(15), key: Reg(1) },
                Op::Extract { dest: Reg(22), source: Reg(21), variant: SumVariant::Some },
                Op::Len { dest: Reg(23), source: Reg(22) },
                Op::Len { dest: Reg(24), source: Reg(20) },
                Op::Const { dest: Reg(25), value: Value::U64(10) },
                Op::Binary { dest: Reg(26), op: Binary::Multiply, left: Reg(23), right: Reg(25) },
                Op::Binary { dest: Reg(27), op: Binary::Add, left: Reg(26), right: Reg(24) },
            ],
            exit: Some(Exit::Return(Reg(27))),
            fault_target: None,
        }],
        captures: vec![],
        recoverable: false,
    };

    let rec_ty = ValueShape::Struct {
        name: "Boxed".into(),
        fields: vec![
            ("tag".into(), ValueShape::U64),
            ("items".into(), inner_ty.clone()),
        ],
    };
    let opt_rec_ty = ValueShape::Option(Box::new(rec_ty.clone()));
    let multi_map_ty = make_map_shape(ValueShape::U64, rec_ty.clone());

    let multi_fn = Function {
        name: "map_multi_cow".into(),
        file: None,
        locations: vec![],
        const_tables: Vec::new(), borrowed_params: Vec::new(),
        signature: Signature { parameters: vec![], result: Some(ValueShape::U64) },
        parameters: vec![],
        kinds: vec![
            ValueShape::U64,      // r0 = 0
            ValueShape::U64,      // r1 = 1
            ValueShape::U64,      // r2 = 2
            ValueShape::U64,      // r3 = 10
            ValueShape::U64,      // r4 = 20
            inner_ty.clone(),     // r5
            inner_ty.clone(),     // r6 = [10]
            inner_ty.clone(),     // r7
            inner_ty.clone(),     // r8 = [20]
            rec_ty.clone(),       // r9 = Boxed(1, [10])
            rec_ty.clone(),       // r10 = Boxed(2, [20])
            multi_map_ty.clone(), // r11 = {}
            multi_map_ty.clone(), // r12 = m0 = {1: Boxed(1, [10])}
            multi_map_ty.clone(), // r13 = m1 = put(m0, 2, Boxed(2, [20])) (moved==0)
            multi_map_ty.clone(), // r14 = m2
            opt_rec_ty.clone(),   // r15 = removed Option<Boxed>
            rec_ty.clone(),       // r16 = unwrapped Boxed
            inner_ty.clone(),     // r17 = items [10]
            inner_ty.clone(),     // r18 = mutated [10, 20]
            opt_rec_ty.clone(),   // r19 = map_get(m0, 1)
            rec_ty.clone(),       // r20 = orig Boxed
            inner_ty.clone(),     // r21 = orig items [10]
            ValueShape::U64,      // r22 = len(orig)
            ValueShape::U64,      // r23 = len(mutated)
            ValueShape::U64,      // r24 = 10
            ValueShape::U64,      // r25 = r22 * 10
            ValueShape::U64,      // r26 = r25 + r23 (expected 12)
        ],
        blocks: vec![BasicBlock {
            operations: vec![
                Op::Const { dest: Reg(0), value: Value::U64(0) },
                Op::Const { dest: Reg(1), value: Value::U64(1) },
                Op::Const { dest: Reg(2), value: Value::U64(2) },
                Op::Const { dest: Reg(3), value: Value::U64(10) },
                Op::Const { dest: Reg(4), value: Value::U64(20) },
                Op::VecNew { dest: Reg(5), capacity: Reg(0) },
                Op::VecPush { dest: Reg(6), source: Reg(5), value: Reg(3) },
                Op::VecNew { dest: Reg(7), capacity: Reg(0) },
                Op::VecPush { dest: Reg(8), source: Reg(7), value: Reg(4) },
                Op::Record { dest: Reg(9), fields: vec![Reg(1), Reg(6)] },
                Op::Record { dest: Reg(10), fields: vec![Reg(2), Reg(8)] },
                Op::MapNew { dest: Reg(11) },
                Op::MapPut { dest: Reg(12), source: Reg(11), key: Reg(1), value: Reg(9) },
                Op::MapPut { dest: Reg(13), source: Reg(12), key: Reg(2), value: Reg(10) },
                Op::MapRemove { dest: Reg(15), updated: Reg(14), source: Reg(13), key: Reg(1) },
                Op::Extract { dest: Reg(16), source: Reg(15), variant: SumVariant::Some },
                Op::Field { dest: Reg(17), source: Reg(16), index: 1 },
                Op::VecPush { dest: Reg(18), source: Reg(17), value: Reg(4) },
                Op::MapGet { dest: Reg(19), source: Reg(12), key: Reg(1) },
                Op::Extract { dest: Reg(20), source: Reg(19), variant: SumVariant::Some },
                Op::Field { dest: Reg(21), source: Reg(20), index: 1 },
                Op::Len { dest: Reg(22), source: Reg(21) },
                Op::Len { dest: Reg(23), source: Reg(18) },
                Op::Const { dest: Reg(24), value: Value::U64(10) },
                Op::Binary { dest: Reg(25), op: Binary::Multiply, left: Reg(22), right: Reg(24) },
                Op::Binary { dest: Reg(26), op: Binary::Add, left: Reg(25), right: Reg(23) },
            ],
            exit: Some(Exit::Return(Reg(26))),
            fault_target: None,
        }],
        captures: vec![],
        recoverable: false,
    };

    let program = Program::new(vec![scalar_fn, multi_fn]).expect("prepare map cow isolation program");
    for name in ["map_scalar_cow", "map_multi_cow"] {
        let mir = program.run_with_engine(name, &[], Options::default(), Engine::Mir);
        let jit = program.run_with_engine(name, &[], Options::default(), Engine::CraneliftJit);
        assert_eq!(mir.error, None, "{name} mir");
        assert_eq!(jit.error, None, "{name} jit");
        assert_eq!(jit.stats.backend, "cranelift-jit", "{name}");
        assert_eq!(mir.reply, Some(Value::U64(12)), "{name} mir reply");
        assert_eq!(jit.reply, Some(Value::U64(12)), "{name} jit reply");
    }
}

#[test]
fn diff_nested_struct_enum_vec_map_roundtrip_and_text_eq_matches_mir() {
    use celc_mir::nested::{BasicBlock, Exit, Function, Op, Reg, Signature};
    use celc_mir::sum_layout::{SumVariant, ValueShape};

    let vec_u64 = ValueShape::Vector(Box::new(ValueShape::U64));
    let map_u64 = ValueShape::Map(Box::new(ValueShape::Struct {
        name: "__cel_map_entry".into(),
        fields: vec![("key".into(), ValueShape::U64), ("value".into(), ValueShape::U64)],
    }));
    let rec_ty = ValueShape::Struct {
        name: "Pair".into(),
        fields: vec![("v".into(), vec_u64.clone()), ("m".into(), map_u64.clone())],
    };
    let enum_ty = ValueShape::Enum {
        name: "Payload".into(),
        variants: vec![
            ("Empty".into(), None),
            ("WithVec".into(), Some(vec_u64.clone())),
            ("WithMap".into(), Some(map_u64.clone())),
        ],
    };
    let out_ty = ValueShape::Struct {
        name: "EqOut".into(),
        fields: vec![
            ("pair".into(), rec_ty.clone()),
            ("e_vec".into(), enum_ty.clone()),
            ("e_map".into(), enum_ty.clone()),
            ("e_empty".into(), enum_ty.clone()),
            ("t_eq".into(), ValueShape::Bool),
            ("t_ne".into(), ValueShape::Bool),
        ],
    };

    let func = Function {
        name: "nested_agg".into(),
        file: None,
        locations: vec![],
        const_tables: Vec::new(), borrowed_params: Vec::new(),
        signature: Signature { parameters: vec![], result: Some(out_ty.clone()) },
        parameters: vec![],
        kinds: vec![
            ValueShape::U64,   // r0 = 0
            ValueShape::U64,   // r1 = 1
            ValueShape::U64,   // r2 = 7
            ValueShape::U64,   // r3 = 9
            vec_u64.clone(),   // r4
            vec_u64.clone(),   // r5 = [7]
            map_u64.clone(),   // r6
            map_u64.clone(),   // r7 = {1: 9}
            rec_ty.clone(),    // r8 = Pair([7], {1: 9})
            enum_ty.clone(),   // r9 = WithVec([7])
            enum_ty.clone(),   // r10 = WithMap({1: 9})
            enum_ty.clone(),   // r11 = Empty
            ValueShape::Text,  // r12 = "hello"
            ValueShape::Text,  // r13 = "hello"
            ValueShape::Text,  // r14 = "world"
            ValueShape::Bool,  // r15 = (r12 == r13) -> true
            ValueShape::Bool,  // r16 = (r12 == r14) -> false
            out_ty,            // r17
        ],
        blocks: vec![BasicBlock {
            operations: vec![
                Op::Const { dest: Reg(0), value: Value::U64(0) },
                Op::Const { dest: Reg(1), value: Value::U64(1) },
                Op::Const { dest: Reg(2), value: Value::U64(7) },
                Op::Const { dest: Reg(3), value: Value::U64(9) },
                Op::VecNew { dest: Reg(4), capacity: Reg(0) },
                Op::VecPush { dest: Reg(5), source: Reg(4), value: Reg(2) },
                Op::MapNew { dest: Reg(6) },
                Op::MapPut { dest: Reg(7), source: Reg(6), key: Reg(1), value: Reg(3) },
                Op::Record { dest: Reg(8), fields: vec![Reg(5), Reg(7)] },
                Op::Make { dest: Reg(9), variant: SumVariant::Named(1), payload: Some(Reg(5)) },
                Op::Make { dest: Reg(10), variant: SumVariant::Named(2), payload: Some(Reg(7)) },
                Op::Make { dest: Reg(11), variant: SumVariant::Named(0), payload: None },
                Op::Const { dest: Reg(12), value: Value::Text("hello".into()) },
                Op::Const { dest: Reg(13), value: Value::Text("hello".into()) },
                Op::Const { dest: Reg(14), value: Value::Text("world".into()) },
                Op::Equal { dest: Reg(15), left: Reg(12), right: Reg(13) },
                Op::Equal { dest: Reg(16), left: Reg(12), right: Reg(14) },
                Op::Record {
                    dest: Reg(17),
                    fields: vec![Reg(8), Reg(9), Reg(10), Reg(11), Reg(15), Reg(16)],
                },
            ],
            exit: Some(Exit::Return(Reg(17))),
            fault_target: None,
        }],
        captures: vec![],
        recoverable: false,
    };

    let program = Program::new(vec![func]).expect("prepare nested_agg");
    let mir = program.run_with_engine("nested_agg", &[], Options::default(), Engine::Mir);
    let jit = program.run_with_engine("nested_agg", &[], Options::default(), Engine::CraneliftJit);
    assert_eq!(mir.error, None);
    assert_eq!(jit.error, None);
    assert_eq!(jit.stats.backend, "cranelift-jit");
    assert_eq!(jit.reply, mir.reply);
}

#[test]
fn diff_random_mir_programs_vec_map_cow_phi_matches_mir() {
    use celc_mir::nested::{BasicBlock, Binary, Block, Exit, Function, Op, Reg, Signature};
    use celc_mir::sum_layout::ValueShape;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
        fn range(&mut self, n: usize) -> usize {
            (self.next() as usize) % n
        }
    }

    let vec_u64 = ValueShape::Vector(Box::new(ValueShape::U64));
    let nested_vec = ValueShape::Vector(Box::new(vec_u64.clone()));
    let map_nested = ValueShape::Map(Box::new(ValueShape::Struct {
        name: "__cel_map_entry".into(),
        fields: vec![("key".into(), ValueShape::U64), ("value".into(), vec_u64.clone())],
    }));
    let summary_ty = ValueShape::Struct {
        name: "Summary".into(),
        fields: vec![
            ("orig_ov".into(), nested_vec.clone()),
            ("phi_ov".into(), nested_vec.clone()),
            ("post_ov".into(), nested_vec.clone()),
            ("orig_m".into(), map_nested.clone()),
            ("phi_m".into(), map_nested.clone()),
            ("post_m".into(), map_nested.clone()),
            ("sum".into(), ValueShape::U64),
        ],
    };

    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);

    // 200 deterministic random MIR programs (400 executions across flag=true/false) covering:
    // - nested Vec<Vec<u64>> and Map<u64, Vec<u64>> mutations
    // - live aliases (moved == 0) + CoW detach isolation
    // - diamond branch + Phi merges
    // - full deep-value structural equality of returned nested containers between MIR and CraneliftJit
    // - tight memory budgets (must fault cleanly, never panic)
    for seed_idx in 0..200usize {
        let mut kinds: Vec<ValueShape> = Vec::new();
        let mut add_reg = |shape: ValueShape| -> Reg {
            let r = Reg(kinds.len());
            kinds.push(shape);
            r
        };

        let flag = add_reg(ValueShape::Bool);
        let mut bb0_ops = Vec::new();
        let mut consts = Vec::new();
        for c in 0u64..8 {
            let r = add_reg(ValueShape::U64);
            bb0_ops.push(Op::Const { dest: r, value: Value::U64(c) });
            consts.push(r);
        }

        let mut inner_vecs = Vec::new();
        for _ in 0..3 {
            let v0 = add_reg(vec_u64.clone());
            bb0_ops.push(Op::VecNew { dest: v0, capacity: consts[0] });
            let mut cur = v0;
            let init_len = 1 + rng.range(3);
            for _ in 0..init_len {
                let next = add_reg(vec_u64.clone());
                let val = consts[rng.range(consts.len())];
                bb0_ops.push(Op::VecPush { dest: next, source: cur, value: val });
                cur = next;
            }
            inner_vecs.push(cur);
        }

        let mut outer_vecs = Vec::new();
        let ov0 = add_reg(nested_vec.clone());
        bb0_ops.push(Op::VecNew { dest: ov0, capacity: consts[0] });
        let mut cur_ov = ov0;
        for _ in 0..2 {
            let next = add_reg(nested_vec.clone());
            let iv = inner_vecs[rng.range(inner_vecs.len())];
            bb0_ops.push(Op::VecPush { dest: next, source: cur_ov, value: iv });
            cur_ov = next;
        }
        outer_vecs.push(cur_ov);

        let mut maps = Vec::new();
        let m0 = add_reg(map_nested.clone());
        bb0_ops.push(Op::MapNew { dest: m0 });
        let mut cur_m = m0;
        for _ in 0..3 {
            let next = add_reg(map_nested.clone());
            let k = consts[rng.range(4)];
            let iv = inner_vecs[rng.range(inner_vecs.len())];
            bb0_ops.push(Op::MapPut { dest: next, source: cur_m, key: k, value: iv });
            cur_m = next;
            maps.push(cur_m);
        }

        let steps = 4 + rng.range(6);
        for _ in 0..steps {
            match rng.range(5) {
                0 => {
                    let src = inner_vecs[rng.range(inner_vecs.len())];
                    let dst = add_reg(vec_u64.clone());
                    let val = consts[rng.range(consts.len())];
                    bb0_ops.push(Op::VecPush { dest: dst, source: src, value: val });
                    inner_vecs.push(dst);
                }
                1 => {
                    let src = outer_vecs[rng.range(outer_vecs.len())];
                    let dst = add_reg(nested_vec.clone());
                    let iv = inner_vecs[rng.range(inner_vecs.len())];
                    bb0_ops.push(Op::VecPush { dest: dst, source: src, value: iv });
                    outer_vecs.push(dst);
                }
                2 => {
                    let src = outer_vecs[rng.range(outer_vecs.len())];
                    let dst = add_reg(nested_vec.clone());
                    bb0_ops.push(Op::VecReverse { dest: dst, source: src });
                    outer_vecs.push(dst);
                }
                3 => {
                    let src = maps[rng.range(maps.len())];
                    let dst = add_reg(map_nested.clone());
                    let k = consts[rng.range(5)];
                    let iv = inner_vecs[rng.range(inner_vecs.len())];
                    bb0_ops.push(Op::MapPut { dest: dst, source: src, key: k, value: iv });
                    maps.push(dst);
                }
                _ => {
                    let src = inner_vecs[rng.range(inner_vecs.len())];
                    let dst = add_reg(vec_u64.clone());
                    let length = consts[rng.range(3)];
                    bb0_ops.push(Op::VecTruncate { dest: dst, source: src, length });
                    inner_vecs.push(dst);
                }
            }
        }

        let mut bb1_ops = Vec::new();
        let ov_yes_src = outer_vecs[rng.range(outer_vecs.len())];
        let ov_yes = add_reg(nested_vec.clone());
        let iv_yes = inner_vecs[rng.range(inner_vecs.len())];
        bb1_ops.push(Op::VecPush { dest: ov_yes, source: ov_yes_src, value: iv_yes });
        let m_yes_src = maps[rng.range(maps.len())];
        let m_yes = add_reg(map_nested.clone());
        bb1_ops.push(Op::MapPut { dest: m_yes, source: m_yes_src, key: consts[6], value: iv_yes });

        let mut bb2_ops = Vec::new();
        let ov_no_src = outer_vecs[rng.range(outer_vecs.len())];
        let ov_no = add_reg(nested_vec.clone());
        bb2_ops.push(Op::VecReverse { dest: ov_no, source: ov_no_src });
        let m_no_src = maps[rng.range(maps.len())];
        let m_no = add_reg(map_nested.clone());
        let iv_no = inner_vecs[rng.range(inner_vecs.len())];
        bb2_ops.push(Op::MapPut { dest: m_no, source: m_no_src, key: consts[7], value: iv_no });

        let mut bb3_ops = Vec::new();
        let ov_phi = add_reg(nested_vec.clone());
        bb3_ops.push(Op::Phi { dest: ov_phi, sources: vec![(Block(1), ov_yes), (Block(2), ov_no)] });
        let m_phi = add_reg(map_nested.clone());
        bb3_ops.push(Op::Phi { dest: m_phi, sources: vec![(Block(1), m_yes), (Block(2), m_no)] });

        let ov_post = add_reg(nested_vec.clone());
        bb3_ops.push(Op::VecPush { dest: ov_post, source: ov_phi, value: inner_vecs[0] });
        let m_post = add_reg(map_nested.clone());
        bb3_ops.push(Op::MapPut { dest: m_post, source: m_phi, key: consts[5], value: inner_vecs[0] });

        let mut acc = add_reg(ValueShape::U64);
        bb3_ops.push(Op::Len { dest: acc, source: outer_vecs[0] });
        for &iv in &inner_vecs {
            let l = add_reg(ValueShape::U64);
            bb3_ops.push(Op::Len { dest: l, source: iv });
            let next = add_reg(ValueShape::U64);
            bb3_ops.push(Op::Binary { dest: next, op: Binary::Add, left: acc, right: l });
            acc = next;
        }
        let out = add_reg(summary_ty.clone());
        bb3_ops.push(Op::Record {
            dest: out,
            fields: vec![outer_vecs[0], ov_phi, ov_post, maps[0], m_phi, m_post, acc],
        });

        let func = Function {
            name: format!("diff_prog_{seed_idx}"),
            file: None,
            locations: vec![],
            const_tables: Vec::new(), borrowed_params: Vec::new(),
            signature: Signature { parameters: vec![ValueShape::Bool], result: Some(summary_ty.clone()) },
            parameters: vec![flag],
            kinds,
            blocks: vec![
                BasicBlock { operations: bb0_ops, exit: Some(Exit::Branch { condition: flag, yes: Block(1), no: Block(2) }), fault_target: None },
                BasicBlock { operations: bb1_ops, exit: Some(Exit::Jump(Block(3))), fault_target: None },
                BasicBlock { operations: bb2_ops, exit: Some(Exit::Jump(Block(3))), fault_target: None },
                BasicBlock { operations: bb3_ops, exit: Some(Exit::Return(out)), fault_target: None },
            ],
            captures: vec![],
            recoverable: false,
        };

        let fname = func.name.clone();
        let program = Program::new(vec![func]).expect("valid generated MIR program");
        for b in [true, false] {
            let mir = program.run_with_engine(&fname, &[Value::Bool(b)], Options::default(), Engine::Mir);
            let jit = program.run_with_engine(&fname, &[Value::Bool(b)], Options::default(), Engine::CraneliftJit);
            assert_eq!(mir.error, None, "seed={seed_idx} flag={b} mir error");
            assert_eq!(jit.error, None, "seed={seed_idx} flag={b} jit error");
            assert_eq!(jit.stats.backend, "cranelift-jit", "seed={seed_idx} flag={b}");
            assert_eq!(
                jit.reply, mir.reply,
                "MIR vs CraneliftJit mismatch on seed={seed_idx} flag={b}"
            );
        }

        // Every 20th program: also stress tight memory budget (must fault cleanly, never panic)
        if seed_idx % 20 == 0 {
            let tight_mem = Options { max_memory_bytes: 256, ..Options::default() };
            let jit_mem = program.run_with_engine(&fname, &[Value::Bool(true)], tight_mem, Engine::CraneliftJit);
            assert!(jit_mem.error.is_some(), "seed={seed_idx} expected memory limit fault");
        }
    }
}

#[test]
fn mir_vs_cranelift_jit_differential_wide_ints_binary_text_and_fuel() {
    use celc_mir::nested::{BasicBlock, Binary, Exit, Function, Op, Reg, Signature};
    use celc_mir::sum_layout::{ValueShape, WideInt, WideValue};

    let mut seed: u64 = 0x517c_c1b7_2722_0a95;
    let mut next_u64 = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };

    let i128_ty = ValueShape::Wide(WideInt::I128);
    let u128_ty = ValueShape::Wide(WideInt::U128);

    for case_idx in 0..48 {
        let mut kinds = Vec::new();
        let mut add_reg = |ty: ValueShape| {
            let r = Reg(kinds.len());
            kinds.push(ty);
            r
        };
        let a_reg = add_reg(i128_ty.clone());
        let b_reg = add_reg(i128_ty.clone());
        let u_reg = add_reg(u128_ty.clone());
        let s_reg = add_reg(ValueShape::HeapText);
        let bin_reg = add_reg(ValueShape::Binary);

        let mut ops = Vec::new();
        let sum_i = add_reg(i128_ty.clone());
        ops.push(Op::Binary { dest: sum_i, op: Binary::Add, left: a_reg, right: b_reg });
        let diff_i = add_reg(i128_ty.clone());
        ops.push(Op::Binary { dest: diff_i, op: Binary::Subtract, left: a_reg, right: b_reg });
        let cmp_i = add_reg(ValueShape::Bool);
        ops.push(Op::Binary { dest: cmp_i, op: Binary::Less, left: diff_i, right: sum_i });
        let doubled_u = add_reg(u128_ty.clone());
        ops.push(Op::Binary { dest: doubled_u, op: Binary::Add, left: u_reg, right: u_reg });

        let slen = add_reg(ValueShape::U64);
        ops.push(Op::Len { dest: slen, source: s_reg });
        let blen = add_reg(ValueShape::U64);
        ops.push(Op::Len { dest: blen, source: bin_reg });
        let total_len = add_reg(ValueShape::U64);
        ops.push(Op::Binary { dest: total_len, op: Binary::Add, left: slen, right: blen });

        let out_ty = ValueShape::tuple(vec![
            i128_ty.clone(),
            i128_ty.clone(),
            ValueShape::Bool,
            u128_ty.clone(),
            ValueShape::U64,
        ]);
        let out = add_reg(out_ty.clone());
        ops.push(Op::Record { dest: out, fields: vec![sum_i, diff_i, cmp_i, doubled_u, total_len] });

        let func = Function {
            name: format!("diff_wide_{case_idx}"),
            file: None,
            locations: vec![],
            const_tables: Vec::new(), borrowed_params: Vec::new(),
            signature: Signature {
                parameters: vec![
                    i128_ty.clone(),
                    i128_ty.clone(),
                    u128_ty.clone(),
                    ValueShape::HeapText,
                    ValueShape::Binary,
                ],
                result: Some(out_ty),
            },
            parameters: vec![a_reg, b_reg, u_reg, s_reg, bin_reg],
            kinds,
            blocks: vec![BasicBlock { operations: ops, exit: Some(Exit::Return(out)), fault_target: None }],
            captures: vec![],
            recoverable: false,
        };

        let fname = func.name.clone();
        let program = Program::new(vec![func]).expect("valid wide diff program");
        let a_val = ((next_u64() as i128) << 60) ^ (next_u64() as i128);
        let b_val = ((next_u64() as i128) << 48) ^ (next_u64() as i128);
        let u_val = ((next_u64() as u128) << 60) | (next_u64() as u128);
        let text_val = Value::Text(format!("diff_{case_idx}_{}", next_u64() & 0xffff));
        let bin_val = Value::bytes((next_u64()).to_le_bytes().to_vec());
        let args = [
            Value::Wide(WideValue::I128(a_val >> 2)),
            Value::Wide(WideValue::I128(b_val >> 2)),
            Value::Wide(WideValue::U128(u_val >> 2)),
            text_val,
            bin_val,
        ];
        let mir = program.run_with_engine(&fname, &args, Options::default(), Engine::Mir);
        let jit = program.run_with_engine(&fname, &args, Options::default(), Engine::CraneliftJit);
        assert_eq!(mir.error, None, "case={case_idx} mir err");
        assert_eq!(jit.error, None, "case={case_idx} jit err");
        assert_eq!(jit.reply, mir.reply, "wide/bin/text mismatch on case={case_idx}");

        if case_idx % 12 == 0 {
            let tight_mem = Options { max_memory_bytes: 64, ..Options::default() };
            let jit_mem = program.run_with_engine(&fname, &args, tight_mem, Engine::CraneliftJit);
            assert!(jit_mem.error.is_some(), "case={case_idx} expected memory limit fault");
        }
    }
}

#[test]
fn text_fast_armed_clone_and_same_source_concat_match_mir() {
    let program = build_program(r#"
        armed_clone_both_mutate(): String ->
            s: String = "",
            i: u64 = 0,
            while i < 8 {
                s = str_concat(s, "abcd"),
                i += 1
            },
            c = clone(s),
            s = str_concat(s, "_ORIG"),
            c = str_concat(c, "_COPY"),
            return str_concat(s, str_concat("|", c))
        .

        same_source_cow_concat(): String ->
            t1: String = str_concat("a", "bc"),
            t2 = clone(t1),
            t1 = str_concat(t1, t2),
            return str_concat(t1, str_concat(":", t2))
        .

        four_way_fanout_mutate_last(): String ->
            base: String = str_concat("payload_", "0123456789"),
            a = clone(base),
            b = clone(base),
            c = clone(base),
            c = str_concat(c, "_v4"),
            return str_concat(str_concat(base, "|"), str_concat(str_concat(a, "|"), str_concat(b, str_concat("|", c))))
        .
    "#);
    assert_matches_mir(&program, "armed_clone_both_mutate", &[]);
    assert_matches_mir(&program, "same_source_cow_concat", &[]);
    assert_matches_mir(&program, "four_way_fanout_mutate_last", &[]);
}

#[test]
fn vec_slice_head_tail_and_cow_isolation_match_mir() {
    let program = build_program(r#"
        sum_list_match(xs: Vec<u64>): u64 ->
            cur = xs,
            acc: u64 = 0,
            while len(cur) > 0 {
                case cur of
                    [h | t] -> begin
                        acc += h,
                        cur = t
                    end;
                    _ -> begin
                        break
                    end
                end
            },
            return acc
        .

        sum_10k_head_tail(): u64 ->
            xs: Vec<u64> = vec_new(),
            i: u64 = 1,
            while i <= 10000 {
                vec_push(xs, i),
                i += 1
            },
            return sum_list_match(xs)
        .

        slice_cow_bidirectional_scalars(): Vec<u64> ->
            arr: [u64; 6] = [10, 20, 30, 40, 50, 60],
            orig: Vec<u64> = vec_from(arr),
            sub = orig[1..5],
            // Mutate slice via WithIndex and push
            sub[0] = 999,
            vec_push(sub, 777),
            // Mutate original via WithIndex and pop
            orig[2] = 888,
            popped = case vec_pop(orig) of Some(v) -> v; None -> 0 end,
            // Pop, reverse, swap, remove, truncate on fresh Shared slice views
            sub2 = orig[0..4],
            sub2_popped = case vec_pop(sub2) of Some(v) -> v; None -> 0 end,
            sub3 = orig[0..4],
            vec_reverse(sub3),
            vec_swap(sub3, 0, 2),
            removed = vec_remove(sub3, 1),
            sub4 = orig[1..4],
            vec_truncate(sub4, 2),
            out: Vec<u64> = vec_new(),
            vec_push(out, orig[0]),
            vec_push(out, orig[1]),
            vec_push(out, orig[2]),
            vec_push(out, len(orig)),
            vec_push(out, sub[0]),
            vec_push(out, sub[1]),
            vec_push(out, sub[4]),
            vec_push(out, len(sub)),
            vec_push(out, popped),
            vec_push(out, sub2_popped),
            vec_push(out, len(sub2)),
            vec_push(out, removed),
            vec_push(out, sub3[0]),
            vec_push(out, len(sub4)),
            vec_push(out, sub4[1]),
            return out
        .

        slice_cow_nested_strings(): String ->
            orig: Vec<String> = vec_new(),
            vec_push(orig, "alpha"),
            vec_push(orig, "beta"),
            vec_push(orig, "gamma"),
            vec_push(orig, "delta"),
            sub = orig[1..3],
            sub[0] = str_concat(sub[0], "_sub"),
            orig[1] = str_concat(orig[1], "_orig"),
            return str_concat(orig[1], str_concat("|", sub[0]))
        .

        slice_cow_nested_vecs(): Vec<u64> ->
            a: Vec<u64> = vec_new(),
            vec_push(a, 1),
            vec_push(a, 2),
            b: Vec<u64> = vec_new(),
            vec_push(b, 10),
            vec_push(b, 20),
            c: Vec<u64> = vec_new(),
            vec_push(c, 100),
            vec_push(c, 200),
            outer: Vec<Vec<u64>> = vec_new(),
            vec_push(outer, a),
            vec_push(outer, b),
            vec_push(outer, c),
            sub = outer[1..3],
            // Mutate sub[0] (replaces element 0 of sub with a fresh vec)
            replacement: Vec<u64> = vec_new(),
            vec_push(replacement, 999),
            sub[0] = replacement,
            // Pop from sub2 (Shared Vec<Vec<u64>>) to test deep-clone on Shared pop
            sub2 = outer[0..2],
            popped_vec = case vec_pop(sub2) of Some(v) -> v; None -> vec_new() end,
            vec_push(popped_vec, 777),
            out: Vec<u64> = vec_new(),
            vec_push(out, len(outer[1])),
            vec_push(out, outer[1][0]),
            vec_push(out, sub[0][0]),
            vec_push(out, len(popped_vec)),
            vec_push(out, popped_vec[2]),
            return out
        .

        slice_cow_tight_memory(): u64 ->
            xs: Vec<u64> = vec_new(),
            i: u64 = 0,
            while i < 256 {
                vec_push(xs, i),
                i += 1
            },
            sub = xs[0..256],
            // Detaching sub requires 256 * 8 = 2048 B
            sub[0] = 42,
            return sub[0] + xs[0]
        .
    "#);
    assert_matches_mir(&program, "slice_cow_bidirectional_scalars", &[]);
    assert_matches_mir(&program, "slice_cow_nested_strings", &[]);
    assert_matches_mir(&program, "slice_cow_nested_vecs", &[]);

    // Tight memory budget: slicing succeeds, CoW detach must fault cleanly with MemoryExceeded
    let tight = Options { max_memory_bytes: 3000, ..Options::default() };
    let faulted = program.run_with_engine("slice_cow_tight_memory", &[], tight, Engine::CraneliftJit);
    assert!(matches!(faulted.error, Some(Error::MemoryExceeded)), "expected MemoryExceeded, got {:?}", faulted.error);

    // 10k [h | t] loop on Cranelift JIT: O(n) completes in milliseconds with exact sum n*(n+1)/2
    let opts = Options { max_memory_bytes: 64 * 1024 * 1024, ..Options::default() };
    let t0 = std::time::Instant::now();
    let jit = program.run_with_engine("sum_10k_head_tail", &[], opts, Engine::CraneliftJit);
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(jit.error, None, "sum_10k_head_tail failed: {:?}", jit.error);
    assert_eq!(jit.reply, Some(Value::U64(50_005_000)));
    eprintln!("[bench] sum_10k_head_tail (10,000 [h|t] steps): {elapsed_ms:.2} ms");
}

#[test]
fn unrolled_loop_cloned_invariant_overflow_and_vec_capacity_validation() {
    let program = build_program(r#"
        cloned_inv_overflow(n: u64, inv: u64): u64 ->
            i: u64 = 0,
            acc: u64 = 0,
            while i < n {
                x = clone(inv),
                z = x + x,
                acc = (acc + (z band 255)) band 65535,
                i += 1
            },
            return acc
        .

        sum_vec(xs: Vec<u64>): u64 ->
            total: u64 = 0,
            for x in xs {
                total = (total + (x band 255)) band 65535
            },
            return total
        .
    "#);

    // #1: Small invariant runs fast and matches MIR; large invariant (>= 2^24, 2^63) MUST trap overflow!
    assert_matches_mir(&program, "cloned_inv_overflow", &[Value::U64(16), Value::U64(7)]);
    let huge = 1u64 << 63;
    let mir_ovf = program.run_with_engine("cloned_inv_overflow", &[Value::U64(16), Value::U64(huge)], Options::default(), Engine::Mir);
    let jit_ovf = program.run_with_engine("cloned_inv_overflow", &[Value::U64(16), Value::U64(huge)], Options::default(), Engine::CraneliftJit);
    assert!(mir_ovf.error.is_some(), "expected MIR overflow fault");
    assert_eq!(jit_ovf.error, mir_ovf.error, "JIT must preserve overflow trap for cloned invariant >= 2^24");

    // #2: Primitive Vec with illegal capacity < len must be rejected with InvalidValue (matching MIR)
    let bad_vec = Value::Vector {
        elements: vec![Value::U64(1), Value::U64(2), Value::U64(3)].into(),
        capacity: 1,
    };
    let mir_bad = program.run_with_engine("sum_vec", std::slice::from_ref(&bad_vec), Options::default(), Engine::Mir);
    let jit_bad = program.run_with_engine("sum_vec", std::slice::from_ref(&bad_vec), Options::default(), Engine::CraneliftJit);
    assert!(matches!(mir_bad.error, Some(Error::InvalidValue(_))), "expected MIR InvalidValue, got {:?}", mir_bad.error);
    assert_eq!(jit_bad.error, mir_bad.error, "JIT must reject primitive Vec with capacity < len");
}

#[test]
fn unrolled_loop_self_review_guards_div_inline_call_and_binary_push() {
    let program = build_program(r#"
        guarded_div_loop(n: u64, d: u64): u64 ->
            i: u64 = 0,
            acc: u64 = 0,
            while i < n {
                q: u64 = if d != 0 -> (i + 10) / d; _ -> 0 end,
                acc = (acc + (q band 255)) band 65535,
                i += 1
            },
            return acc
        .

        double_u64(x: u64): u64 ->
            return x + x
        .

        inline_call_inv_overflow(n: u64, inv: u64): u64 ->
            i: u64 = 0,
            acc: u64 = 0,
            while i < n {
                z = double_u64(inv),
                acc = (acc + (z band 255)) band 65535,
                i += 1
            },
            return acc
        .

        push_div_inv(n: u64, inv: u64): Binary ->
            buf: Binary = <<>>,
            i: u64 = 0,
            while i < n {
                b = inv / 100000,
                binary_push(buf, b),
                i += 1
            },
            return buf
        .
    "#);

    // #1: Select2 must not speculatively execute guarded division when d == 0.
    assert_matches_mir(&program, "guarded_div_loop", &[Value::U64(16), Value::U64(3)]);
    assert_matches_mir(&program, "guarded_div_loop", &[Value::U64(16), Value::U64(0)]);

    // #2: InlineScalarCall using SMALL_GUARD range proof must still trap when inv >= 2^24 overflows.
    assert_matches_mir(&program, "inline_call_inv_overflow", &[Value::U64(16), Value::U64(7)]);
    let huge = 1u64 << 63;
    let mir_ovf = program.run_with_engine("inline_call_inv_overflow", &[Value::U64(16), Value::U64(huge)], Options::default(), Engine::Mir);
    let jit_ovf = program.run_with_engine("inline_call_inv_overflow", &[Value::U64(16), Value::U64(huge)], Options::default(), Engine::CraneliftJit);
    assert!(mir_ovf.error.is_some(), "expected MIR overflow fault in inline_call_inv_overflow");
    assert_eq!(jit_ovf.error, mir_ovf.error, "JIT must preserve overflow trap in InlineScalarCall");

    // #3: BinaryPushLoop bytes_proven_u8 via Divide must still trap when inv / 100000 > 255.
    assert_matches_mir(&program, "push_div_inv", &[Value::U64(16), Value::U64(500_000)]);
    let big_inv = 1u64 << 40;
    let mir_oob = program.run_with_engine("push_div_inv", &[Value::U64(16), Value::U64(big_inv)], Options::default(), Engine::Mir);
    let jit_oob = program.run_with_engine("push_div_inv", &[Value::U64(16), Value::U64(big_inv)], Options::default(), Engine::CraneliftJit);
    assert!(mir_oob.error.is_some(), "expected MIR byte range fault in push_div_inv");
    assert!(matches!(jit_oob.error, Some(Error::InvalidValue(_))), "JIT must preserve u8 range trap in BinaryPushLoop, got {:?}", jit_oob.error);
}

#[test]
fn diff_random_unrolled_loops_select2_inline_push_scan_text_matches_mir() {
    let program = build_program(r#"
        mix_leaf(a: u64, b: u64): u64 ->
            return ((a * 3 + b) band 65535) bxor (a bsr 1)
        .

        unroll_select2_and_call(n: u64, inv: u64, d: u64, mask: u64): u64 ->
            i: u64 = 0,
            acc: u64 = 17,
            while i < n {
                c = clone(inv),
                t = mix_leaf(c, i),
                v: u64 = if (i band mask) == 0 andalso d != 0 -> (t + i) / d; _ -> t + 1 end,
                w: u64 = if (i band 1) == 0 orelse (v band 3) == 0 -> v + 5; _ -> v band 1023 end,
                acc = ((acc * 5 + w) band 1048575),
                i += 1
            },
            return acc
        .

        unroll_binary_push_and_read(n: u64, seed: u64): u64 ->
            buf: Binary = <<>>,
            i: u64 = 0,
            while i < n {
                b = ((i * 7 + seed) band 255),
                binary_push(buf, b),
                i += 1
            },
            j: u64 = 0,
            total: u64 = 0,
            while j < len(buf) {
                total = (total + buf[j] * (j + 1)) band 1048575,
                j += 1
            },
            return total
        .

        backward_scan_vec(xs: Vec<u64>, key: u64): u64 ->
            pos: u64 = len(xs),
            while pos > 0 andalso xs[pos - 1] > key {
                pos -= 1
            },
            return pos
        .

        branchless_text_concat(n: u64, mask: u64): String ->
            out: String = "",
            i: u64 = 0,
            while i < n {
                out = if (i band mask) == 0 -> str_concat(out, "abcd"); _ -> str_concat(out, "WXYZ") end,
                i += 1
            },
            return out
        .
    "#);

    let mut rng: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next = || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };

    // 40 randomized combinations covering tail lengths (0..3), exact multiples of 4, large loops,
    // d == 0 vs d > 0, and inv < 2^24 vs inv >= 2^24.
    for case in 0..40usize {
        let n = match case % 8 {
            0 => 0,
            1 => 1,
            2 => 3,
            3 => 4,
            4 => 7,
            5 => 8,
            6 => 17,
            _ => 35,
        };
        let inv = if case % 5 == 0 { (1u64 << 25) + (next() & 0xffff) } else { next() & 0xfff };
        let d = if case % 4 == 0 { 0 } else { (next() % 13) + 1 };
        let mask = [1u64, 3, 7, 15][case % 4];

        assert_matches_mir(
            &program,
            "unroll_select2_and_call",
            &[Value::U64(n), Value::U64(inv), Value::U64(d), Value::U64(mask)],
        );
        assert_matches_mir(
            &program,
            "unroll_binary_push_and_read",
            &[Value::U64(n), Value::U64(inv)],
        );
        assert_matches_mir(
            &program,
            "branchless_text_concat",
            &[Value::U64(n), Value::U64(mask)],
        );

        // BackwardScanLoop across empty, sorted, reverse, and random Vec<u64>.
        let vlen = (next() % 24) as usize;
        let elems: Vec<Value> = (0..vlen).map(|k| Value::U64((k as u64) * 3 + (next() % 5))).collect();
        let vec_val = Value::Vector { elements: elems.into(), capacity: vlen };
        let key = Value::U64(next() % 64);
        assert_matches_mir(&program, "backward_scan_vec", &[vec_val, key]);
    }
}

#[test]
fn unrolled_f64_affine_vec_loop_matches_mir_and_traps() {
    let program = build_program(r#"
        dot_affine(a: Vec<f64>, b: Vec<f64>, n: u64, row: u64, col: u64): f64 ->
            sum: f64 = 0.0,
            k: u64 = 0,
            while k < n {
                sum = sum + a[row * n + k] * b[k * n + col],
                k += 1
            },
            return sum
        .
    "#);

    let vals_a: Vec<Value> = (0..64)
        .map(|i| Value::Float(celc_mir::sum_layout::FloatValue::F64(((i as f64) * 0.25 + 0.5).to_bits())))
        .collect();
    let vals_b: Vec<Value> = (0..64)
        .map(|i| Value::Float(celc_mir::sum_layout::FloatValue::F64(((i as f64) * 0.125 - 1.0).to_bits())))
        .collect();
    let va = Value::Vector { elements: vals_a.into(), capacity: 64 };
    let vb = Value::Vector { elements: vals_b.into(), capacity: 64 };

    // Normal in-bounds unrolled path (n = 8, 2x 4-wide unroll iterations)
    assert_matches_mir(&program, "dot_affine", &[va.clone(), vb.clone(), Value::U64(8), Value::U64(3), Value::U64(5)]);
    // Non-multiple-of-4 tail path (n = 7)
    assert_matches_mir(&program, "dot_affine", &[va.clone(), vb.clone(), Value::U64(7), Value::U64(2), Value::U64(1)]);
    // Zero iterations (n = 0)
    assert_matches_mir(&program, "dot_affine", &[va.clone(), vb.clone(), Value::U64(0), Value::U64(0), Value::U64(0)]);

    // Out-of-bounds index must fall back to tail and trap identically to MIR.
    let mir_oob = program.run_with_engine("dot_affine", &[va.clone(), vb.clone(), Value::U64(8), Value::U64(8), Value::U64(0)], Options::default(), Engine::Mir);
    let jit_oob = program.run_with_engine("dot_affine", &[va.clone(), vb.clone(), Value::U64(8), Value::U64(8), Value::U64(0)], Options::default(), Engine::CraneliftJit);
    assert!(mir_oob.error.is_some(), "expected MIR out-of-bounds fault");
    assert!(matches!(jit_oob.error, Some(Error::InvalidValue(_))), "JIT must preserve OOB trap in unrolled f64 loop, got {:?}", jit_oob.error);

    // Invariant >= 2^24 causing row * n overflow must fall back and trap Arithmetic identically to MIR.
    let huge = 1u64 << 62;
    let mir_ovf = program.run_with_engine("dot_affine", &[va.clone(), vb.clone(), Value::U64(8), Value::U64(huge), Value::U64(0)], Options::default(), Engine::Mir);
    let jit_ovf = program.run_with_engine("dot_affine", &[va, vb, Value::U64(8), Value::U64(huge), Value::U64(0)], Options::default(), Engine::CraneliftJit);
    assert!(mir_ovf.error.is_some(), "expected MIR overflow fault");
    assert_eq!(jit_ovf.error, mir_ovf.error, "JIT must preserve Arithmetic overflow trap in unrolled f64 loop");
}

#[test]
fn loop_arena_rewind_bounds_memory_for_temporary_binaries_and_texts() {
    let program = build_program(r#"
        churn_loop(n: u64): u64 ->
            prefix: Binary = <<"0123456789abcdef0123456789abcdef">>,
            base: String = "abcdefghijklmnopqrstuvwxyz0123456789",
            i: u64 = 0,
            acc: u64 = 0,
            while i < n {
                b = <<prefix/binary, prefix/binary, prefix/binary>>,
                s = str_concat(clone(base), clone(base)),
                acc += len(b) + len(s),
                i += 1
            },
            return acc
        .
    "#);
    let tight_opts = Options {
        max_memory_bytes: 64 * 1024,
        ..Options::default()
    };
    let out = program.run_with_engine("churn_loop", &[Value::U64(1000)], tight_opts, Engine::CraneliftJit);
    assert_eq!(out.error, None, "loop arena rewind must prevent MemoryExceeded, got {:?}", out.error);
    assert_eq!(out.reply, Some(Value::U64(1000 * (96 + 72))));
}

#[test]
fn batch4_fused_concat_map_get_matches_mir_across_const_dyn_and_large_keys() {
    let program = build_program(r#"
        struct PairVal { a: u64, b: u64 }

        lookup_loop(p1: String, p2: String, n: u64): i64 ->
            m: Map<String, i64> = #{"alpha" => 10, "beta" => 20, "gamma" => 30, "delta" => 40},
            acc: i64 = 0,
            i: u64 = 0,
            while i < n {
                c1 = str_concat("gam", "ma"),
                d1 = str_concat(clone(p1), clone(p2)),
                v1 = case map_get(m, c1) of Some(v) -> v; None -> 0 end,
                v2 = case map_get(m, d1) of Some(v) -> v; None -> -1 end,
                acc = acc + v1 + v2,
                i += 1
            },
            return acc
        .

        lookup_multi_slot_and_long(prefix: String, suffix: String): u64 ->
            long_k = str_concat(clone(prefix), clone(suffix)),
            m: Map<String, PairVal> = #{
                long_k => PairVal { a: 7, b: 11 },
                "short_key" => PairVal { a: 3, b: 5 }
            },
            k1 = str_concat(clone(prefix), clone(suffix)),
            k2 = str_concat("short_", "key"),
            k3 = str_concat("missing_", "key"),
            s1 = case map_get(m, k1) of Some(p) -> p.a + p.b; None -> 0 end,
            s2 = case map_get(m, k2) of Some(p) -> p.a * p.b; None -> 0 end,
            s3 = case map_get(m, k3) of Some(p) -> p.a; None -> 100 end,
            return s1 + s2 + s3
        .
    "#);

    assert_matches_mir(
        &program,
        "lookup_loop",
        &[Value::Text("alp".into()), Value::Text("ha".into()), Value::U64(64)],
    );
    assert_matches_mir(
        &program,
        "lookup_loop",
        &[Value::Text("no".into()), Value::Text("pe".into()), Value::U64(25)],
    );
    let long_a = "a".repeat(180);
    let long_b = "b".repeat(160);
    assert_matches_mir(
        &program,
        "lookup_multi_slot_and_long",
        &[Value::Text(long_a), Value::Text(long_b)],
    );
}

#[test]
fn batch4_unrolled_speculative_overflow_struct_sroa_float_select_and_vec_update_match_mir() {
    let program = build_program(r#"
        struct Row3 { id: u64, val: u64, gen: u64 }

        row_digest(r: Row3): u64 ->
            return r.id + 3 * r.val + 11 * r.gen
        .

        build_and_process_rows(n: u64, bump: u64): u64 ->
            rows: Vec<Row3> = vec_with_capacity(n),
            k: u64 = 1,
            while k <= n {
                vec_push(rows, Row3 { id: k, val: 2 * k, gen: 0 }),
                k += 1
            },
            // VectorUpdateLoop with WithField (leaves `id` untouched!)
            i: u64 = 0,
            while i < len(rows) {
                r = rows[i],
                r.val = r.val + bump,
                r.gen = r.gen + 1,
                rows[i] = r,
                i += 1
            },
            // UnrolledScalarLoop with header Op::Len, flat Struct SROA, InlineScalarCall, and TreeReduction!
            total: u64 = 0,
            j: u64 = 0,
            while j < len(rows) {
                total += row_digest(rows[j]),
                j += 1
            },
            return total
        .

        float_one_sided_select_kernel(n: u64, seed: u64): u64 ->
            x: f64 = 0.0,
            total: u64 = 0,
            i: u64 = 0,
            while i < n {
                x += 0.25,
                if x == 8.0 -> begin x = 0.0 end end,
                y: f64 = case (i + seed) band 1 of 0 -> 0.5; _ -> 2.0 end,
                total += case (x + y) > 2.5 of true -> 1; false -> 0 end,
                i += 1
            },
            return total
        .

        sum_with_step(n: u64, step: u64): u64 ->
            total: u64 = 0,
            i: u64 = 0,
            while i < n {
                total += step,
                i += 1
            },
            return total
        .
    "#);

    for &n in &[0u64, 1, 3, 4, 7, 16, 53] {
        assert_matches_mir(&program, "build_and_process_rows", &[Value::U64(n), Value::U64(5)]);
        assert_matches_mir(&program, "float_one_sided_select_kernel", &[Value::U64(n), Value::U64(17)]);
    }

    // Overflow mid-batch inside 4x unrolled VectorUpdateLoop (`r.val + bump` overflows at index 5 inside batch 4..8)
    let mir_vu_ovf = program.run_with_engine(
        "build_and_process_rows",
        &[Value::U64(12), Value::U64(u64::MAX - 9)],
        Options::default(),
        Engine::Mir,
    );
    let jit_vu_ovf = program.run_with_engine(
        "build_and_process_rows",
        &[Value::U64(12), Value::U64(u64::MAX - 9)],
        Options::default(),
        Engine::CraneliftJit,
    );
    assert!(mir_vu_ovf.error.is_some());
    assert_eq!(jit_vu_ovf.error, mir_vu_ovf.error);

    // Overflow mid-batch inside 4x unrolled TreeReduction (`total += step` overflows on iteration 14 inside batch 12..16)
    let step = u64::MAX / 13;
    let mir_tr_ovf = program.run_with_engine(
        "sum_with_step",
        &[Value::U64(20), Value::U64(step)],
        Options::default(),
        Engine::Mir,
    );
    let jit_tr_ovf = program.run_with_engine(
        "sum_with_step",
        &[Value::U64(20), Value::U64(step)],
        Options::default(),
        Engine::CraneliftJit,
    );
    assert!(mir_tr_ovf.error.is_some());
    assert_eq!(jit_tr_ovf.error, mir_tr_ovf.error);
}

#[test]
fn batch4_binary_match_call_select_diamond_and_large_packet_match_mir() {
    let program = build_program(r#"
        make_pkt7(word: u64): Binary ->
            tag = word band 255,
            body: Binary = <<tag, 201, 17>>,
            return <<202, 3, word:16/little, body/binary>>
        .

        decode_pkt(data: Binary): u64 ->
            return case data of
                <<202, length, word:16/little, body:length/binary>> when length == 3 ->
                    word + body[0] * 3 + body[1] * 5 + body[2] * 7;
                _ -> 0
            end
        .

        run_packed_select(n: u64, seed: u64): u64 ->
            first = make_pkt7(seed),
            second = make_pkt7(seed + 1),
            bad_tag: Binary = <<203, 3, 0, 0, 1, 201, 17>>,
            bad_len: Binary = <<202, 4, 0, 0, 1, 201, 17>>,
            i: u64 = 0,
            total: u64 = 0,
            while i < n {
                v = case (i + seed) band 3 of
                    0 -> decode_pkt(first);
                    1 -> decode_pkt(bad_tag);
                    2 -> decode_pkt(second);
                    _ -> decode_pkt(bad_len)
                end,
                total += v,
                i += 1
            },
            return total
        .

        decode_large_pkt(data: Binary): u64 ->
            return case data of
                <<170, length, seq:16/little, body:length/binary, _rest/binary>> when length == 4 ->
                    seq + body[0] + body[1] * 2 + body[2] * 3 + body[3] * 4;
                _ -> 999
            end
        .

        run_heap_select(n: u64): u64 ->
            p_ok: Binary = <<170, 4, 500:16/little, 10, 20, 30, 40, 1, 2, 3, 4, 5, 6>>,
            p_bad: Binary = <<170, 5, 500:16/little, 10, 20, 30, 40, 50, 1, 2, 3>>,
            i: u64 = 0,
            acc: u64 = 0,
            while i < n {
                acc += case i band 1 of
                    0 -> decode_large_pkt(p_ok);
                    _ -> decode_large_pkt(p_bad)
                end,
                i += 1
            },
            return acc
        .
    "#);

    assert_matches_mir(&program, "run_packed_select", &[Value::U64(67), Value::U64(12345)]);
    assert_matches_mir(&program, "run_heap_select", &[Value::U64(35)]);
}

#[test]
fn batch4_multi_handle_atomic_cache_1024_handles_close_and_reuse_safety() {
    use std::sync::{atomic::AtomicBool, OnceLock};
    static TEST_REG: OnceLock<crate::concurrent::Registry> = OnceLock::new();
    let reg: &'static crate::concurrent::Registry =
        TEST_REG.get_or_init(crate::concurrent::Registry::default);
    let scope = Arc::new(AtomicBool::new(true));
    let weak = Arc::downgrade(&scope);

    super::with_test_ctx(|ctx| {
        ctx.table_registry = Some((1, reg));
        for round in 0..4u64 {
            let mut handles = Vec::with_capacity(1024);
            let mut owns = false;
            for _ in 0..1024 {
                let crate::concurrent::Action::Reply(Value::U64(id)) = reg
                    .execute(1, &weak, "atomic", "new_u64", &mut [Value::U64(0)], &mut owns)
                    .expect("new_u64")
                else {
                    panic!("expected atomic u64 handle");
                };
                handles.push(id);
            }
            let raw_ctx = ctx as *mut super::JitContext<'_>;
            for (i, &id) in handles.iter().enumerate() {
                let st = super::host_call::jit_atomic_u64(raw_ctx, 1, id, (i as u64) + round + 1);
                assert_eq!(st, 0);
                assert_eq!(ctx.ret_slots[0], 0);
            }
            assert!(ctx.atomic_cache_slots.len() >= 1024);
            assert_eq!(ctx.atomic_cache_populated, 1024);

            let mask = ctx.atomic_cache_mask as usize;
            for (i, &id) in handles.iter().enumerate() {
                let slot = unsafe { *ctx.atomic_cache_ptr.add((id as usize) & mask) };
                assert_eq!(slot.id, id, "handle {i} must hit direct-mapped cache without collision");
                assert_eq!(unsafe { *slot.closed_ptr }, 0);
                let cur = unsafe { &*(slot.val_ptr as *const std::sync::atomic::AtomicU64) }
                    .load(std::sync::atomic::Ordering::SeqCst);
                assert_eq!(cur, (i as u64) + round + 1);
                let st = super::host_call::jit_atomic_u64(raw_ctx, 2, id, 2);
                assert_eq!(st, 0);
                assert_eq!(ctx.ret_slots[0], 0);
                assert_eq!(ctx.ret_slots[1], (i as u64) + round + 1);
            }

            let stale = handles[513];
            for id in handles {
                ctx.invalidate_atomic_cache_id(id);
                let closed = reg
                    .execute(1, &weak, "atomic", "close", &mut [Value::U64(id)], &mut owns)
                    .expect("close");
                assert!(matches!(closed, crate::concurrent::Action::Reply(Value::Bool(true))));
            }
            assert_eq!(ctx.atomic_cache_populated, 0);
            let st_stale = super::host_call::jit_atomic_u64(raw_ctx, 0, stale, 0);
            assert_eq!(st_stale, 0);
            assert_eq!(ctx.ret_slots[0], 1, "closed handle must return Err");
            assert_eq!(reg.memory_attribution().atomic_count, 0);
        }
        ctx.clear_atomic_cache();
        ctx.table_registry = None;
    });
}


#[test]
fn wave4_json_tape_anti_pinning_compaction_and_subnode_export() {
    use super::json_tape::{JsonArena, JsonNodeKind, JsonTapeDoc, pack_json_handle, unpack_json_handle};
    let big_pad = "x".repeat(6000);
    let src = format!(r#"{{"small":[10,20,30],"huge":"{big_pad}","key":"hello\nworld"}}"#);
    let doc = JsonTapeDoc::parse_canonical(&src).expect("canonical parse");
    let mut arena = JsonArena::new();
    let root = arena.push_handle(doc, 0).expect("push_handle");
    assert_ne!(root, u64::MAX);
    let (doc0, root_node) = arena.get_node(root).unwrap();
    assert_eq!(root_node.kind, JsonNodeKind::Object);
    let entries = &doc0.obj_entries[root_node.children_off as usize..(root_node.children_off + root_node.count) as usize];
    let pos = entries.binary_search_by(|e| e.key.as_ref().cmp("small")).unwrap();
    let arr_node = &doc0.nodes[entries[pos].val_node as usize];
    let elem1_nidx = doc0.arr_children[arr_node.children_off as usize + 1];
    let elem1 = pack_json_handle(0, elem1_nidx);
    let (d_ref, n_ref) = arena.get_node(elem1).unwrap();
    assert_eq!(&d_ref.raw[n_ref.start as usize..n_ref.end as usize], "20");
    let (d_old, n_old) = unpack_json_handle(elem1);
    let (remap, live_bytes) = arena.compact_from_live_handles(&[(d_old as u32, n_old as u32)], true);
    let remapped = remap[&(d_old as u32, n_old as u32)];
    let (d_after, n_after) = arena.get_node(remapped).unwrap();
    assert_eq!(&d_after.raw[n_after.start as usize..n_after.end as usize], "20");
    assert!(live_bytes < 512, "anti-pinning failed to drop 6 KiB parent doc: live_bytes={live_bytes}");
}


#[test]
fn wave5a_p0_5_chained_lvalue_per_hop_uniqueness_and_lazy_map_cow() {
    let program = build_program(r#"
        struct Item { name: String, tags: Vec<u64> }

        // Scenario 1: Exclusive outer Vec holds a SHARED inner `tags` Vec!
        // Chained write `items[0].tags[2] = 999` must detach `tags` without touching `shared_tags`!
        exclusive_parent_shared_child(): {u64, u64} ->
            t0: Vec<u64> = vec_from([10, 20, 30, 40, 50, 60]),
            shared_tags = clone(t0),
            items: Vec<Item> = vec_new(),
            vec_push(items, Item { name: "alpha", tags: t0 }),
            items[0].tags[2] = 999,
            return {shared_tags[2], items[0].tags[2]}
        .

        // Scenario 2: SHARED outer Vec holds an inner `tags` Vec that was exclusive before outer clone!
        // Chained write `items2[0].tags[1] = 777` must detach `items2` first and never write through to `items1`!
        shared_parent_exclusive_child(): {u64, u64} ->
            t0: Vec<u64> = vec_from([1, 2, 3, 4, 5, 6]),
            items1: Vec<Item> = vec_new(),
            vec_push(items1, Item { name: "beta", tags: t0 }),
            vec_push(items1, Item { name: "gamma", tags: vec_from([7, 8, 9, 10, 11]) }),
            items2 = clone(items1),
            items2[0].tags[1] = 777,
            return {items1[0].tags[1], items2[0].tags[1]}
        .

        // Scenario 3: Lazy Map<u64, Item> CoW + Demote-on-Extract isolation
        lazy_map_cow_isolation(): {u64, u64} ->
            m1: Map<u64, Item> = map_new(),
            map_put(m1, 1, Item { name: "first_long_string_payload_12345", tags: vec_from([100, 200, 300, 400, 500]) }),
            m2 = clone(m1),
            extracted = case map_get(m2, 1) of Some(it) -> it; None -> Item { name: "", tags: vec_new() } end,
            t_mut = extracted.tags,
            t_mut[0] = 888,
            orig = case map_get(m1, 1) of Some(it) -> it.tags[0]; None -> 0 end,
            return {orig, t_mut[0]}
        .
    "#);
    assert_matches_mir(&program, "exclusive_parent_shared_child", &[]);
    assert_matches_mir(&program, "shared_parent_exclusive_child", &[]);
    assert_matches_mir(&program, "lazy_map_cow_isolation", &[]);
}

#[test]
fn wave5b_p0_6_hundred_thousand_iter_eight_arena_rewind_zero_delta() {
    // Runs 100,000 iterations WITH live outer `Map` and `Vec` while churning all 8 arenas:
    // binaries, texts, vecs, maps, dynamic map_strings keys, term_nodes, JSON documents, and heap cells
    // inside a strict 96 KiB memory ceiling! Without 8-arena + heap_bytes rewind, this OOMs around iter ~60!
    let program = build_program(r#"
        struct ConsNode { v: u64, next: Heap<MyList> }
        enum MyList { Nil, Cons(ConsNode) }

        eight_arena_loop(n: u64, json_src: String): Result<u64, String> ->
            outer_map: Map<String, u64> = #{"seed" => 7, "base" => 11},
            outer_vec: Vec<u64> = vec_from([1, 2, 3, 4, 5]),
            i: u64 = 0,
            acc: u64 = 0,
            while i < n {
                s_dyn = str_concat("dyn_key_prefix_long_enough_for_heap_", "suffix_payload"),
                b_seed: Binary = <<"0123456789abcdef0123456789abcdef">>,
                b_tmp = <<b_seed/binary, b_seed/binary>>,
                v_tmp: Vec<u64> = vec_from([i, i + 1, i + 2, i + 3, i + 4, i + 5]),
                m_tmp: Map<String, u64> = map_new(),
                map_put(m_tmp, s_dyn, v_tmp[2]),
                t_ok: u64 = 1,
                j_res = std::json::parse(clone(json_src)),
                j_v = case j_res of
                    Ok(doc) -> case std::json::get(doc, "a") of
                        Some(arr) -> case std::json::at(arr, 1) of
                            Some(n_node) -> std::json::as_u64(n_node) ?? 0;
                            None -> 0
                        end;
                        None -> 0
                    end;
                    Err(_) -> 0
                end,
                lst = MyList::Cons(ConsNode { v: j_v, next: heap_new(MyList::Nil)? }),
                l_val = case lst of
                    MyList::Cons(node) -> node.v;
                    MyList::Nil -> 0
                end,
                hit_outer = map_get(outer_map, "seed") ?? 0,
                acc += len(b_tmp) + hit_outer + outer_vec[0] + l_val + len(m_tmp) + t_ok,
                i += 1
            },
            return Ok(acc)
        .
    "#);
    let tight = Options {
        max_memory_bytes: 96 * 1024,
        ..Options::default()
    };
    let out = program.run_with_engine("eight_arena_loop", &[Value::U64(100_000), Value::Text(r#"{"a":[10,20,30]}"#.into())], tight, Engine::CraneliftJit);
    assert_eq!(out.stats.backend, "cranelift-jit");
    assert_eq!(out.error, None, "10^5 8-arena loop must run in bounded memory without OOM: {:?}", out.error);
    // Each iter adds: 64 (b_tmp) + 7 (seed) + 1 (outer_vec[0]) + 20 (j_v) + 1 (len(m_tmp)) + 1 (t_ok) = 94
    assert_eq!(out.reply, Some(Value::Ok(Box::new(Value::U64(100_000 * 94)))));

    // Direct 8-arena watermark + rewind verification including `term_nodes` and `host_cells`: exact Delta == 0!
    super::with_test_ctx(|ctx| {
        let raw_ctx = ctx as *mut super::JitContext<'_>;
        let pre_term = super::term_arena::push_term_node(ctx, 0, [2, 42, 0]).unwrap();
        ctx.heap_bytes += 32;
        let pre_bytes = ctx.heap_bytes;
        let pre_term_len = ctx.term_nodes.len();
        let pre_host_len = ctx.host_cells.len();
        let mut mark = std::mem::MaybeUninit::<super::binary::LoopArenaMark8>::zeroed();
        for iter in 0..10_000u64 {
            super::binary::jit_loop_arena_mark8(raw_ctx, mark.as_mut_ptr());
            let _ = super::term_arena::push_term_node(ctx, 0, [2, pre_term ^ iter, 0]).unwrap();
            ctx.heap_bytes += 32;
            let _ = super::host_heap::store_local_term(ctx, 0, [2, iter, 0]);
            super::binary::jit_loop_arena_rewind8(raw_ctx, mark.as_mut_ptr());
        }
        assert_eq!(ctx.term_nodes.len(), pre_term_len);
        assert_eq!(ctx.host_cells.len(), pre_host_len);
        assert_eq!(ctx.heap_bytes, pre_bytes, "8-arena rewind must preserve exact heap_bytes (Delta == 0)");
    });
}

#[test]
fn wave5c_captured_closures_recoverable_actor_captures_and_binary_push_wide_float() {
    // 1. First-class captured closures (capturing both scalar threshold and shared Vec<u64> handle)
    //    defunctionalized via `callables::prepare_synchronous` compile 100% into Cranelift JIT and enforce P0-9!
    let closure_ast = celc_parser::parse(r#"
        above_with_weights(weights: Vec<u64>, min_score: u64, idx: u64): bool ->
            return weights[idx] >= min_score
        .

        apply_filter(pred: Fn<u64, bool>, n: u64): u64 ->
            hits: u64 = 0,
            i: u64 = 0,
            while i < n {
                if pred(i) -> begin hits += 1 end end,
                i += 1
            },
            return hits
        .

        closure_entry(min_score: u64): {u64, u64} ->
            w: Vec<u64> = vec_from([10, 25, 40, 5, 60, 80]),
            pred: Fn<u64, bool> = fn_ref(above_with_weights, clone(w), min_score),
            // Mutate original `w` after capture: P0-9 write-cap zeroing must isolate captured snapshot!
            w[0] = 999,
            count = apply_filter(pred, 6),
            return {count, w[0]}
        .
    "#).expect("parse closure source");
    let prepped = celc_async_mir::callables::prepare_synchronous(&closure_ast).expect("prepare callables");
    let closure_prog = Program::new(nested::lower(&prepped).expect("lower closure MIR")).expect("closure Program");
    assert!(closure_prog.supports_cranelift_jit("closure_entry"), "captured closure must compile to Cranelift JIT");
    assert_matches_mir(&closure_prog, "closure_entry", &[Value::U64(30)]);

    // 2. Recoverable Actor handler with 10 captured state fields (> 8!) including Map & Vec:
    //    compiles directly to Cranelift JIT and preserves transactional state on arithmetic fault!
    let actor_ast = celc_parser::parse(r#"
        step_actor(
            s0: u64, s1: u64, s2: u64, s3: u64, s4: u64,
            s5: u64, s6: u64, s7: u64,
            items: Vec<u64>,
            kv: Map<String, u64>,
            delta: u64
        ): u64 ->
            s0 = s0 + delta,
            s7 = s7 + 1,
            vec_push(items, s0),
            map_put(kv, "latest", s0),
            return s0 + s7 + len(items)
        .
    "#).expect("parse actor source");
    let cap_map = std::collections::HashMap::from([(
        "step_actor".to_owned(),
        vec![
            "s0".into(), "s1".into(), "s2".into(), "s3".into(), "s4".into(),
            "s5".into(), "s6".into(), "s7".into(), "items".into(), "kv".into(),
        ],
    )]);
    let actor_fns = nested::lower_with_captures(&actor_ast, &cap_map).expect("lower_with_captures");
    assert!(actor_fns[0].recoverable && actor_fns[0].captures.len() == 10);
    let compiled = super::CompiledProgram::compile(&actor_fns[0], |name| {
        actor_fns.iter().find(|f| f.name == name)
    }).expect("compile recoverable actor handler on Cranelift JIT");
    let mut state = vec![
        Value::U64(100), Value::U64(1), Value::U64(2), Value::U64(3), Value::U64(4),
        Value::U64(5), Value::U64(6), Value::U64(7),
        Value::Vector { elements: vec![Value::U64(10)].into(), capacity: 1 },
        Value::Map(vec![(Value::Text("init".into()), Value::U64(1))].into()),
    ];
    let out_ok = compiled
        .run_captured("step_actor", &mut state, &[Value::U64(25)], &Options::default(), None, true, None, || unreachable!())
        .expect("run_captured ok");
    assert_eq!(out_ok.error, None);
    assert_eq!(out_ok.reply, Some(Value::U64(125 + 8 + 2)));
    assert_eq!(state[0], Value::U64(125));
    assert_eq!(state[7], Value::U64(8));

    // Overflow fault must leave `state` completely untouched (transactional Actor state)!
    let snapshot_before_fault = state.clone();
    let out_ovf = compiled
        .run_captured("step_actor", &mut state, &[Value::U64(u64::MAX)], &Options::default(), None, true, None, || unreachable!())
        .expect("run_captured fault");
    assert_eq!(out_ovf.error, Some(Error::Runtime(Fault::Arithmetic)));
    assert_eq!(state, snapshot_before_fault, "faulting recoverable handler must not publish partial state");

    // 3. Bitstring float/utf8 encoding fast paths & wide integer binary_push on Cranelift JIT!
    let bit_prog = build_program(r#"
        pack_float_utf_and_wide(x: f64, cp: u64, w_byte: u128): Binary ->
            b: Binary = <<x:64/float, x:32/float-little, cp/utf8>>,
            return b
        .
    "#);
    assert_matches_mir(
        &bit_prog,
        "pack_float_utf_and_wide",
        &[
            Value::Float(FloatValue::F64(3.25f64.to_bits())),
            Value::U64(0x03BB),
            Value::Wide(WideValue::U128(200)),
        ],
    );
}

#[test]
fn wave5d_inline_array_64b_packed_scalar_p0_2_and_stride_vec_swap() {
    use super::{CompiledProgram, FloatKind, ValueShape};
    use celc_parser::narrow::NarrowInt;

    // 1. Inline Array (`<= 64B` / `<= 8` slots) uses 0 `ctx.vecs` allocations (`uses_vecs == false`)
    //    and matches reference MIR across dynamic Index, WithIndex, Equal, VecFrom, Slice, and OOB trap.
    let arr4 = ValueShape::Array(Box::new(ValueShape::U64), 4);
    let arr2x4 = ValueShape::Array(
        Box::new(ValueShape::Array(Box::new(ValueShape::U64), 2)),
        4,
    );
    let arr9 = ValueShape::Array(Box::new(ValueShape::U64), 9);
    assert!(super::is_inline_array(&ValueShape::U64, 4));
    assert_eq!(super::slot_count(&arr4), Some(4));
    assert_eq!(super::slot_count(&arr2x4), Some(8));
    assert!(!super::is_inline_array(&ValueShape::U64, 9));
    assert_eq!(super::slot_count(&arr9), Some(1));

    let inline_src = r#"
        inline_array_ops(i: u64, v: u64): u64 ->
            a: [u64; 4] = [10, 20, 30, 40],
            b: [u64; 4] = a,
            b[i] = v,
            c: [u64; 4] = b,
            c[1] = 99,
            same: bool = a[2] == b[2],
            extra: u64 = if same -> 1000; _ -> 0 end,
            return c[i] + c[1] + a[i] + len(c) + extra
        .
    "#;
    let inline_fns = nested::lower(&celc_parser::parse(inline_src).unwrap()).unwrap();
    let inline_prog = Program::new(inline_fns.clone()).unwrap();
    let compiled_inline = CompiledProgram::compile(&inline_fns[0], |n| inline_fns.iter().find(|f| f.name == n))
        .expect("compile inline_array_ops");
    let entry_info = compiled_inline.get_entry("inline_array_ops").expect("entry info");
    assert!(
        !entry_info.uses_vecs,
        "pure <=64B inline [u64; 4] function must allocate zero VecArena handles"
    );
    assert_matches_mir(&inline_prog, "inline_array_ops", &[Value::U64(2), Value::U64(77)]);
    assert_matches_mir(&inline_prog, "inline_array_ops", &[Value::U64(2), Value::U64(30)]);
    // Dynamic OOB index must trap cleanly with InvalidValue (no SIGSEGV or silent clobber).
    let oob_out = inline_prog.run_with_engine(
        "inline_array_ops",
        &[Value::U64(4), Value::U64(77)],
        Options::default(),
        Engine::CraneliftJit,
    );
    assert!(matches!(oob_out.error, Some(Error::InvalidValue(_))));

    // 2. PackedScalar (`Vec<i8>`, `Vec<u16>`, `Vec<i32>`, `Vec<f32>`, `Vec<char>`) 1/2/4B stride:
    //    push, signed negative index load, WithIndex, VecPop, VecSwap, Slice CoW, and 4x memory savings!
    assert_eq!(super::packed_stride_info(&ValueShape::Narrow(NarrowInt::I8)), Some((1, true)));
    assert_eq!(super::packed_stride_info(&ValueShape::Narrow(NarrowInt::U16)), Some((2, false)));
    assert_eq!(super::packed_stride_info(&ValueShape::Float(FloatKind::F32)), Some((4, false)));
    assert_eq!(super::packed_stride_info(&ValueShape::Char), Some((4, false)));

    let packed_prog = build_program(r#"
        packed_signed_and_swap(): i8 ->
            v: Vec<i8> = vec_with_capacity(8),
            vec_push(v, -100),
            vec_push(v, -5),
            vec_push(v, 42),
            vec_push(v, 127),
            vec_swap(v, 0, 3),
            s = v[1..3],
            v[1] = -20,
            p: i8 = case vec_pop(v) of Some(x) -> x; None -> 0 end,
            return v[0] + v[1] + s[0] + p
        .
    "#);
    assert_matches_mir(&packed_prog, "packed_signed_and_swap", &[]);

    // 4x physical density check: 1,024 elements of Vec<u16> fit inside a tight 5,120B memory cap
    // (1,024 * 2B = 2,048B packed vs 8,192B if 8B-unpacked!).
    let density_prog = build_program(r#"
        fill_u16_1024(): u16 ->
            v: Vec<u16> = vec_with_capacity(1024),
            i: u64 = 0,
            while i < 1024 {
                vec_push(v, 7),
                i += 1
            },
            return v[0] + v[1023]
        .
    "#);
    let tight_opts = Options {
        max_memory_bytes: 5120,
        ..Options::default()
    };
    let out_density = density_prog
        .run_with_engine("fill_u16_1024", &[], tight_opts, Engine::CraneliftJit);
    assert_eq!(out_density.error, None, "1024 x u16 (2048B packed) must fit inside 5120B cap");
    assert_eq!(out_density.reply, Some(Value::U64(14)));

    // 3. P0-2 (1) External byte-slice alignment check: misaligned stride=4 view falls back to 8B-aligned copy!
    let mut raw_buf = [0u64; 4];
    let raw_bytes: &mut [u8] = unsafe {
        std::slice::from_raw_parts_mut(raw_buf.as_mut_ptr() as *mut u8, 32)
    };
    for (idx, val) in [0x1122_3344u32, 0x5566_7788u32, 0x99AA_BBCCu32].iter().enumerate() {
        raw_bytes[1 + idx * 4..1 + (idx + 1) * 4].copy_from_slice(&val.to_ne_bytes());
    }
    let misaligned_slice = &raw_bytes[1..13];
    assert_ne!((misaligned_slice.as_ptr() as usize) % 4, 0);

    super::with_test_ctx(|ctx| {
        let (was_aligned, h_mis) =
            super::vec::import_packed_from_external_bytes(ctx, misaligned_slice, 4, false, 16)
                .expect("import misaligned external bytes");
        assert!(!was_aligned, "misaligned stride=4 slice must copy into 8B-aligned PackedOwned");
        assert_eq!((ctx.vec_headers[h_mis as usize].ptr as usize) % 8, 0);
        assert_eq!(ctx.vecs[h_mis as usize].data.read_packed_elem(0), Some(0x1122_3344));
        assert_eq!(ctx.vecs[h_mis as usize].data.read_packed_elem(2), Some(0x99AA_BBCC));

        let aligned_slice = &raw_bytes[0..12];
        assert_eq!((aligned_slice.as_ptr() as usize) % 4, 0);
        let (was_aligned_ok, _h_ok) =
            super::vec::import_packed_from_external_bytes(ctx, aligned_slice, 4, false, 16)
                .expect("import aligned external bytes");
        assert!(was_aligned_ok);
    });
}
#[test]
fn wave5e_single_slot_option_cold_enum_p0_3_and_dual_word_slice_p0_4() {
    use celc_mir::sum_layout::ValueShape;
    // 1. Slot layout invariants:
    //    - Option<handle> and Option<bool> occupy 1 slot;
    //    - Option<Option<handle>> and Option<Option<bool>> remain strictly non-recursive (2 slots),
    //      distinguishing Some(None) from None;
    //    - Asymmetric Enum with a 6-slot cold variant occupies 2 slots (1 tag + 1 VecArena handle, P0-3);
    //    - Slice<T> occupies 2 slots (base_vec_handle, (start << 32) | len).
    assert_eq!(super::slot_count(&ValueShape::Option(Box::new(ValueShape::HeapText))), Some(1));
    assert_eq!(super::slot_count(&ValueShape::Option(Box::new(ValueShape::Binary))), Some(1));
    assert_eq!(
        super::slot_count(&ValueShape::Option(Box::new(ValueShape::Vector(Box::new(ValueShape::U64))))),
        Some(1)
    );
    assert_eq!(super::slot_count(&ValueShape::Option(Box::new(ValueShape::Bool))), Some(1));
    assert_eq!(
        super::slot_count(&ValueShape::Option(Box::new(ValueShape::Option(Box::new(
            ValueShape::HeapText
        ))))),
        Some(2)
    );
    assert_eq!(
        super::slot_count(&ValueShape::Option(Box::new(ValueShape::Option(Box::new(
            ValueShape::Bool
        ))))),
        Some(2)
    );
    assert_eq!(
        super::slot_count(&ValueShape::Slice(Box::new(ValueShape::U64))),
        Some(2)
    );

    let cold_payload = ValueShape::Struct {
        name: "Big6".into(),
        fields: (0..6).map(|i| (format!("f{i}"), ValueShape::U64)).collect(),
    };
    let asym_enum = ValueShape::Enum {
        name: "Asym".into(),
        variants: vec![
            ("Hot".into(), Some(ValueShape::U64)),
            ("Cold".into(), Some(cold_payload.clone())),
        ],
    };
    assert_eq!(super::slot_count(&asym_enum), Some(2));

    // 2. Non-recursive Option<Option<String>> / Option<Option<bool>> + cold Enum P0-3 round-trip vs MIR!
    let opt_enum_prog = build_program(r#"
        struct Big6 { a: u64, b: u64, c: u64, d: u64, e: u64, s: String }
        enum Packet {
            Fast(u64),
            Heavy(Big6),
            Empty
        }

        classify_nested_opts(mode: u64): u64 ->
            os: Option<Option<String>> = if mode == 0 -> None; mode == 1 -> Some(None); _ -> Some(Some("hello")) end,
            ob: Option<Option<bool>> = if mode == 0 -> None; mode == 1 -> Some(None); _ -> Some(Some(false)) end,
            a: u64 = case os of
                None -> 10;
                Some(inner) -> case inner of
                    None -> 20;
                    Some(txt) -> 30 + len(txt)
                end
            end,
            b: u64 = case ob of
                None -> 1;
                Some(ib) -> case ib of
                    None -> 2;
                    Some(flag) -> if flag -> 4; _ -> 3 end
                end
            end,
            return a * 10 + b
        .

        cold_enum_roundtrip(x: u64): u64 ->
            p1: Packet = Packet::Heavy(Big6 { a: x, b: x + 1, c: x + 2, d: x + 3, e: x + 4, s: "payload" }),
            p2: Packet = p1,
            val1: u64 = case p1 of
                Packet::Fast(v) -> v;
                Packet::Heavy(b) -> b.a + b.e;
                Packet::Empty -> 0
            end,
            val2: u64 = case p2 of
                Packet::Fast(v) -> v;
                Packet::Heavy(b) -> b.a + b.b + b.c + b.d + b.e + len(b.s);
                Packet::Empty -> 0
            end,
            return val1 * 100 + val2
        .
    "#);
    for m in 0..3 {
        assert_matches_mir(&opt_enum_prog, "classify_nested_opts", &[Value::U64(m)]);
    }
    assert_matches_mir(&opt_enum_prog, "cold_enum_roundtrip", &[Value::U64(10)]);

    // 3. P0-1 x P0-4 Dual-word Slice<T> empty-slice Cranelift IR guardrails:
    //    - Passing an empty Slice<u64> `(u64::MAX, 0)` to a readonly `entry_vec_hdrs` function and
    //      4x unrolled loop when `ctx.vec_headers` is completely empty MUST NOT dereference
    //      `vec_headers[u64::MAX]` (`0x8 - 16` -> SIGSEGV);
    //    - Unhoisted OOB `s[0]` on an empty Slice<u64> MUST trap cleanly before touching `vec_headers`;
    //    - Chained sub-slicing `s[1..5][1..3]`, empty sub-slice `s[2..2]`, VecFrom(Slice), and
    //      source Vec mutation isolation all match MIR!
    let slice_prog = build_program(r#"
        sum_readonly_slice(s: Slice<u64>): u64 ->
            total: u64 = 0,
            i: u64 = 0,
            n = len(s),
            while i < n {
                total += s[i],
                i += 1
            },
            return total
        .

        oob_empty_slice(s: Slice<u64>): u64 ->
            return s[0]
        .

        chained_slice_ops(): u64 ->
            arr: [u64; 6] = [10, 20, 30, 40, 50, 60],
            s1: Slice<u64> = arr[1..5],
            s2: Slice<u64> = s1[1..3],
            s_empty: Slice<u64> = s2[1..1],
            v: Vec<u64> = vec_from(s2),
            vec_push(v, 99),
            s_from_v = v[0..2],
            v[0] = 777,
            eq0: bool = s_from_v[0] == s2[0],
            eq1: bool = s_from_v[1] == s2[1],
            is_sub_eq: bool = if eq0 -> eq1; _ -> false end,
            same_sub: u64 = if is_sub_eq -> 10000; _ -> 0 end,
            s_mut: Slice<u64> = s2,
            s_mut[0] = 555,
            s_alias: Slice<u64> = s_mut,
            s_mut[1] = 666,
            return sum_readonly_slice(s2) + sum_readonly_slice(s_empty) + sum_readonly_slice(s_mut) + sum_readonly_slice(s_alias) + v[0] + v[2] + same_sub
        .
    "#);
    assert_matches_mir(&slice_prog, "sum_readonly_slice", &[Value::Slice(vec![])]);
    assert_matches_mir(
        &slice_prog,
        "sum_readonly_slice",
        &[Value::Slice((1..=9).map(Value::U64).collect())],
    );
    let oob_slice_out = slice_prog.run_with_engine(
        "oob_empty_slice",
        &[Value::Slice(vec![])],
        Options::default(),
        Engine::CraneliftJit,
    );
    assert!(matches!(oob_slice_out.error, Some(Error::InvalidValue(_))));
    assert_matches_mir(&slice_prog, "chained_slice_ops", &[]);

    // Direct MIR Op::Equal test on 2-word Slice<u64> and cold Enum (>4-slot variant)!
    {
        use celc_mir::nested::{BasicBlock, Exit, Function, Op, Reg, Signature};
        let slice_ty = ValueShape::Slice(Box::new(ValueShape::U64));
        let eq_fn = Function {
            name: "mir_slice_and_cold_enum_eq".into(),
            file: None,
            locations: Vec::new(),
            const_tables: Vec::new(),
            borrowed_params: Vec::new(),
            signature: Signature {
                parameters: vec![slice_ty.clone(), slice_ty.clone(), asym_enum.clone(), asym_enum.clone()],
                result: Some(ValueShape::Bool),
            },
            parameters: vec![Reg(0), Reg(1), Reg(2), Reg(3)],
            kinds: vec![slice_ty.clone(), slice_ty, asym_enum.clone(), asym_enum.clone(), ValueShape::Bool, ValueShape::Bool, ValueShape::Bool],
            blocks: vec![BasicBlock {
                operations: vec![
                    Op::Equal { dest: Reg(4), left: Reg(0), right: Reg(1) },
                    Op::Equal { dest: Reg(5), left: Reg(2), right: Reg(3) },
                    Op::Equal { dest: Reg(6), left: Reg(4), right: Reg(5) },
                ],
                exit: Some(Exit::Return(Reg(6))),
                fault_target: None,
            }],
            captures: Vec::new(),
            recoverable: false,
        };
        let compiled_eq = super::CompiledProgram::compile(&eq_fn, |_| None)
            .expect("compile mir_slice_and_cold_enum_eq");
        let cold_val = Value::Variant {
            tag: 1,
            payload: Some(Box::new(Value::Record((1..=6).map(Value::U64).collect()))),
        };
        let out_true = compiled_eq
            .run(
                "mir_slice_and_cold_enum_eq",
                &[
                    Value::Slice(vec![Value::U64(10), Value::U64(20)]),
                    Value::Slice(vec![Value::U64(10), Value::U64(20)]),
                    cold_val.clone(),
                    cold_val,
                ],
                &Options::default(),
                || panic!("unexpected stackless fallback"),
            )
            .expect("run compiled_eq true");
        assert_eq!(out_true.error, None);
        assert_eq!(out_true.reply, Some(Value::Bool(true)));

        let out_false = compiled_eq
            .run(
                "mir_slice_and_cold_enum_eq",
                &[
                    Value::Slice(vec![]),
                    Value::Slice(vec![]),
                    Value::Variant { tag: 0, payload: Some(Box::new(Value::U64(7))) },
                    Value::Variant { tag: 0, payload: Some(Box::new(Value::U64(8))) },
                ],
                &Options::default(),
                || panic!("unexpected stackless fallback"),
            )
            .expect("run compiled_eq false");
        assert_eq!(out_false.error, None);
        assert_eq!(out_false.reply, Some(Value::Bool(false)));

        // Regression test: a function allocating temporary Binary data and returning a >4-slot
        // cold-payload Enum (whose payload fields are pure scalars/texts) must NOT rewind `ctx.vecs`
        // via `jit_binary_rewind` before `host_heap::check_result` / `decode_entry_value` decodes the
        // indirect `ctx.vecs` payload handle.
        let cold_ret_fn = Function {
            name: "mir_cold_enum_after_temp_binary".into(),
            file: None,
            locations: Vec::new(),
            const_tables: Vec::new(),
            borrowed_params: Vec::new(),
            signature: Signature {
                parameters: vec![ValueShape::U64],
                result: Some(asym_enum.clone()),
            },
            parameters: vec![Reg(0)],
            kinds: vec![
                ValueShape::U64,
                ValueShape::Binary,
                ValueShape::U64,
                cold_payload,
                asym_enum,
            ],
            blocks: vec![BasicBlock {
                operations: vec![
                    Op::Const {
                        dest: Reg(1),
                        value: Value::Bytes(vec![1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10].into()),
                    },
                    Op::Len {
                        dest: Reg(2),
                        source: Reg(1),
                    },
                    Op::Record {
                        dest: Reg(3),
                        fields: vec![Reg(0), Reg(2), Reg(0), Reg(2), Reg(0), Reg(2)],
                    },
                    Op::Make {
                        dest: Reg(4),
                        variant: celc_mir::sum_layout::SumVariant::Named(1),
                        payload: Some(Reg(3)),
                    },
                ],
                exit: Some(Exit::Return(Reg(4))),
                fault_target: None,
            }],
            captures: Vec::new(),
            recoverable: false,
        };
        let compiled_cold_ret = super::CompiledProgram::compile(&cold_ret_fn, |_| None)
            .expect("compile mir_cold_enum_after_temp_binary");
        let out_cold = compiled_cold_ret
            .run(
                "mir_cold_enum_after_temp_binary",
                &[Value::U64(42)],
                &Options::default(),
                || panic!("unexpected stackless fallback"),
            )
            .expect("run mir_cold_enum_after_temp_binary");
        assert_eq!(out_cold.error, None);
        assert_eq!(
            out_cold.reply,
            Some(Value::Variant {
                tag: 1,
                payload: Some(Box::new(Value::Record(vec![
                    Value::U64(42),
                    Value::U64(10),
                    Value::U64(42),
                    Value::U64(10),
                    Value::U64(42),
                    Value::U64(10),
                ]))),
            })
        );
    }
}

#[test]
fn cold_enum_x_arena_rewinds_and_inline_leaves_orthogonality() {
    // Orthogonal matrix covering Wave 1C (>4-slot cold Enum out-of-line `ctx.vecs` boxing)
    // combined with:
    // 1. Function-exit `jit_binary_rewind`, `jit_text_rewind`, and `jit_heap_rewind` (pure-scalar
    //    >4-slot cold Enum returned after allocating temporary non-escaping Binary, String, and List cells);
    // 2. 8-arena natural-loop back-edge rewind (`jit_loop_arena_rewind8`) constructing/extracting
    //    cold Enum variants inside a loop alongside temporary Binary/String allocations, then
    //    returning a cold Enum on loop exit;
    // 3. Candidate inline copy/match leaves (`is_pure_copy_leaf`, `inline_match_leaf`,
    //    `cached_inline_frame`) constructing, cloning, matching, and returning pure-scalar >4-slot
    //    cold Enum values inside a tight loop.
    let prog = build_program(
        r#"
        struct Pure6 { a: u64, b: u64, c: u64, d: u64, e: u64, f: u64 }
        enum ColdRes {
            Small(u64),
            Big(Pure6)
        }

        enum PairList {
            Nil,
            Cons({u64, Heap<PairList>})
        }

        make_cold_leaf(x: u64, big: bool): ColdRes ->
            if big ->
                r = ColdRes::Big(Pure6 { a: x, b: x + 1, c: x + 2, d: x + 3, e: x + 4, f: x + 5 }),
                return clone(r)
            ; _ ->
                return ColdRes::Small(x)
            end
        .

        score_cold_leaf(v: ColdRes): u64 ->
            case v of
                ColdRes::Small(n) -> n;
                ColdRes::Big(p) -> p.a + p.b + p.c + p.d + p.e + p.f
            end
        .

        cold_after_temp_bin_text_and_heap(x: u64, take_big: bool): ColdRes ->
            // Non-escaping temporary Binary -> triggers `can_rewind_binaries` candidate check
            b1 = binary_new(),
            binary_push(b1, (x % 200) + 1),
            binary_push(b1, 10),
            b2 = binary_concat(b1, <<7, 8, 9>>),
            blen = len(b2),

            // Non-escaping temporary String concat -> triggers `can_rewind_texts` candidate check
            s1 = str_concat("pre_", "suf"),
            slen = len(s1),

            // Non-escaping temporary Heap cell -> triggers `can_rewind_heap_cells` candidate check
            hlen: u64 = case heap_new(PairList::Nil) of
                Ok(tail_h) ->
                    case PairList::Cons({x + blen, tail_h}) of
                        PairList::Nil -> 0;
                        PairList::Cons({v, _}) -> v
                    end;
                Err(_) -> 0
            end,

            if take_big ->
                return ColdRes::Big(Pure6 {
                    a: x,
                    b: blen,
                    c: slen,
                    d: hlen,
                    e: x * 2,
                    f: blen + slen + hlen
                })
            ; _ ->
                return ColdRes::Small(blen + slen + hlen)
            end
        .

        cold_inside_and_after_arena8_loop(iters: u64): ColdRes ->
            acc: u64 = 0,
            i: u64 = 0,
            while i < iters {
                tb = binary_concat(<<1, 2>>, <<3, 4, 5>>),
                ts = str_concat("k", "v"),
                ce = make_cold_leaf(i + len(tb) + len(ts), (i % 2) == 0),
                c2 = clone(ce),
                acc += score_cold_leaf(ce) + score_cold_leaf(c2),
                i += 1
            },
            return ColdRes::Big(Pure6 {
                a: acc,
                b: iters,
                c: acc + 1,
                d: acc + 2,
                e: acc + 3,
                f: acc + 4
            })
        .
        "#,
    );

    assert_matches_mir(&prog, "cold_after_temp_bin_text_and_heap", &[Value::U64(17), Value::Bool(true)]);
    assert_matches_mir(&prog, "cold_after_temp_bin_text_and_heap", &[Value::U64(17), Value::Bool(false)]);
    assert_matches_mir(&prog, "cold_inside_and_after_arena8_loop", &[Value::U64(0)]);
    assert_matches_mir(&prog, "cold_inside_and_after_arena8_loop", &[Value::U64(64)]);
}
#[test]
fn p0_func_exit_arena_rewind_with_exc_wide_heap_readonly_params_and_err_preservation() {
    // Covers P0 function-exit arena truncation rewind:
    // 1. Wide >4-slot `Heap<WideNode>` (`heap_cell_words` non-empty) mixed with owned-handle
    //    `Heap<TaggedEntry>` (`heap_pure_cap == 0`), `assert(...)` (`__cel_exc_raise`),
    //    read-only composite `Dataset` parameter, and `Result<ScalarSample, String>` return;
    // 2. `OnResultOk` conditional rewind: `Ok(ScalarSample)` rewinds temporary arenas so 2,000
    //    trials run inside a strict 256 KiB memory cap (even when the caller mutates an outer
    //    `results: Vec<u64>`, disabling loop-level back-edge rewind so ONLY function-exit rewind
    //    can reclaim trial memory), whereas `Err(String)` skips rewind and preserves the dynamic
    //    error string intact;
    // 3. Soundness negative check: mutating a caller-owned `Vec<String>` parameter (directly or
    //    projected out of a wrapper struct) must NOT rewind strings stored into that `Vec`.
    let prog = build_program(
        r#"
        struct WidePayload { a: u64, b: u64, c: u64, d: u64, e: u64, f: u64 }
        enum WideList {
            Nil,
            Cons({WidePayload, Heap<WideList>})
        }
        enum KvList {
            Nil,
            Cons({String, Binary, Heap<KvList>})
        }
        struct Dataset {
            keys: Vec<String>,
            blobs: Vec<Binary>
        }
        struct ScalarSample {
            hits: u64,
            wide_sum: u64
        }

        recursive_wide_build_and_sum(rem: u64, acc: Heap<WideList>): Result<u64, String> ->
            assert(rem <= 64),
            if rem == 0 ->
                cur = acc,
                total: u64 = 0,
                while true {
                    node: WideList = heap_unbox(cur)?,
                    case node of
                        WideList::Nil -> break;
                        WideList::Cons({w, next}) -> begin
                            total += w.a + w.f,
                            cur = next
                        end
                    end
                },
                return Ok(total)
            ; _ ->
                wp = WidePayload {
                    a: rem,
                    b: rem + 1,
                    c: rem + 2,
                    d: rem + 3,
                    e: rem + 4,
                    f: rem * 2
                },
                next_h = heap_new(WideList::Cons({wp, acc}))?,
                return recursive_wide_build_and_sum(rem - 1, next_h)
            end
        .

        kv_find_hit(head: Heap<KvList>, needle: String): Result<bool, String> ->
            assert(len(needle) > 0),
            cur = head,
            while true {
                node: KvList = heap_unbox(cur)?,
                case node of
                    KvList::Nil -> return Ok(false);
                    KvList::Cons({k, b, tail}) -> begin
                        tmp = str_concat(clone(k), "_probe"),
                        matched = if len(tmp) + len(b) > 0 -> k == clone(needle); _ -> false end,
                        if matched ->
                            return Ok(true)
                        ; _ ->
                            cur = tail
                        end
                    end
                end
            },
            return Ok(false)
        .

        kv_rebuild_with_local_scratch(
            head: Heap<KvList>,
            scratch: Vec<{String, Binary}>,
            extra_k: String,
            extra_b: Binary
        ): Result<{Heap<KvList>, Vec<{String, Binary}>}, String> ->
            vec_clear(scratch),
            cur = head,
            while true {
                node: KvList = heap_unbox(cur)?,
                case node of
                    KvList::Nil -> break;
                    KvList::Cons({k, b, tail}) -> begin
                        vec_push(scratch, {k, b}),
                        cur = tail
                    end
                end
            },
            out = heap_new(KvList::Cons({extra_k, extra_b, heap_new(KvList::Nil)?}))?,
            idx = len(scratch),
            while idx > 0 {
                idx -= 1,
                pair: {String, Binary} = clone(scratch[idx]),
                {sk, sb} = pair,
                out = heap_new(KvList::Cons({sk, sb, out}))?
            },
            return Ok({out, scratch})
        .

        run_one_trial(d: Dataset, n: u64, fail_at_end: bool): Result<ScalarSample, String> ->
            assert(n <= len(d.keys)),
            // Seed a wide cell first so `heap_cell_words` is non-empty and `heap_pure_cap == 0`
            nil_wide = heap_new(WideList::Nil)?,
            wide_sum = recursive_wide_build_and_sum(8, nil_wide)?,

            kv = heap_new(KvList::Nil)?,
            i: u64 = 0,
            while i < n {
                dk = str_concat(clone(d.keys[i]), "_dyn_trial_key"),
                db = binary_concat(clone(d.blobs[i]), <<1, 2, 3, 4, 5, 6, 7, 8, 9>>),
                bs = binary_slice(d.blobs[i], 0, 4),
                assert(len(bs) == 4),
                kv = heap_new(KvList::Cons({dk, db, kv}))?,
                i += 1
            },

            scratch: Vec<{String, Binary}> = vec_new(),
            rebuilt: {Heap<KvList>, Vec<{String, Binary}>} = kv_rebuild_with_local_scratch(
                kv,
                scratch,
                str_concat(clone(d.keys[0]), "_extra"),
                clone(d.blobs[0])
            )?,
            {kv2, scratch2} = rebuilt,
            _ = len(scratch2),

            hits: u64 = 0,
            j: u64 = 0,
            while j < n {
                probe = str_concat(clone(d.keys[j]), "_dyn_trial_key"),
                if kv_find_hit(clone(kv2), probe)? -> begin hits += 1 end end,
                j += 1
            },
            assert(hits == n),

            if fail_at_end ->
                msg = str_concat("deliberate_trial_error_for_", clone(d.keys[0])),
                return Err(msg)
            ; _ ->
                return Ok(ScalarSample { hits: hits, wide_sum: wide_sum })
            end
        .

        drive_trials(trials: u64, trigger_err: bool): Result<u64, String> ->
            keys: Vec<String> = vec_from([
                str_concat("alpha_key_", "0000"),
                str_concat("beta_key__", "0001"),
                str_concat("gamma_key_", "0002"),
                str_concat("delta_key_", "0003")
            ]),
            blobs: Vec<Binary> = vec_from([
                <<"0123456789abcdef0123">>,
                <<"fedcba9876543210fedc">>,
                <<"11223344556677889900">>,
                <<"aabbccddeeff00112233">>
            ]),
            ds = Dataset { keys: keys, blobs: blobs },
            // Mutate `history` in every iteration so outer loop back-edge rewind CANNOT fire;
            // bounded memory relies strictly on function-exit rewind of `run_one_trial`!
            history: Vec<u64> = vec_new(),
            t: u64 = 0,
            acc: u64 = 0,
            while t < trials {
                fail_now = if trigger_err -> t + 1 == trials; _ -> false end,
                sample = run_one_trial(clone(ds), 4, fail_now)?,
                vec_push(history, sample.hits),
                if len(history) > 8 -> begin vec_clear(history) end end,
                acc += sample.hits + sample.wide_sum,
                t += 1
            },
            return Ok(acc + len(ds.keys) + len(ds.blobs[0]))
        .

        struct MutWrapper {
            sink: Vec<String>
        }

        mutate_wrapped_vec(w: MutWrapper): Result<u64, String> ->
            s = w.sink,
            fresh = str_concat("persisted_item_payload_", "alive"),
            vec_push(s, fresh),
            return Ok(len(s))
        .

        verify_mutated_param_not_rewound(n: u64): Result<u64, String> ->
            sink: Vec<String> = vec_new(),
            w = MutWrapper { sink: sink },
            i: u64 = 0,
            while i < n {
                _ = mutate_wrapped_vec(w)?,
                i += 1
            },
            total_bytes: u64 = 0,
            j: u64 = 0,
            while j < len(w.sink) {
                total_bytes += len(w.sink[j]),
                j += 1
            },
            return Ok(total_bytes)
        .
        "#,
    );

    // 1. 1,500 trials inside a strict 256 KiB memory cap: without function-exit rewind,
    //    this allocates several MiB across wide heap cells, texts, binaries, and vecs and OOMs!
    let tight = Options {
        max_memory_bytes: 256 * 1024,
        ..Options::default()
    };
    assert_matches_mir(&prog, "drive_trials", &[Value::U64(8), Value::Bool(false)]);
    let out_16 = prog.run_with_engine(
        "drive_trials",
        &[Value::U64(16), Value::Bool(false)],
        tight.clone(),
        Engine::CraneliftJit,
    );
    assert_eq!(out_16.error, None);
    let ok_out = prog.run_with_engine(
        "drive_trials",
        &[Value::U64(1_500), Value::Bool(false)],
        tight.clone(),
        Engine::CraneliftJit,
    );
    assert_eq!(ok_out.stats.backend, "cranelift-jit");
    assert_eq!(
        ok_out.error, None,
        "1,500 trials must run within 256 KiB via function-exit arena rewind: {:?}",
        ok_out.error
    );
    // wide_sum for rem=8..1: sum(rem + 2*rem) = 3 * 36 = 108; hits = 4 => 112 per trial + 4 + 20 = 24
    assert_eq!(
        ok_out.reply,
        Some(Value::Ok(Box::new(Value::U64(1_500 * 112 + 24))))
    );
    assert_eq!(
        ok_out.stats.peak_memory_bytes, out_16.stats.peak_memory_bytes,
        "peak memory must remain strictly O(1) from 16 to 1,500 trials"
    );

    // 2. `Err(String)` return from `run_one_trial` must skip rewind and preserve the dynamic error text!
    let err_out = prog.run_with_engine(
        "drive_trials",
        &[Value::U64(16), Value::Bool(true)],
        tight,
        Engine::CraneliftJit,
    );
    assert_eq!(err_out.stats.backend, "cranelift-jit");
    assert_eq!(err_out.error, None);
    assert_eq!(
        err_out.reply,
        Some(Value::Err(Box::new(Value::Text(
            "deliberate_trial_error_for_alpha_key_0000".into()
        ))))
    );

    // 3. Negative soundness check: mutating a caller-owned `Vec<String>` projected from a struct parameter
    //    must NOT rewind `ctx.texts`, matching the MIR interpreter bit-for-bit.
    let mut_out = prog.run_with_engine(
        "verify_mutated_param_not_rewound",
        &[Value::U64(32)],
        Options::default(),
        Engine::CraneliftJit,
    );
    assert_eq!(mut_out.stats.backend, "cranelift-jit");
    assert_eq!(mut_out.error, None);
    assert_eq!(
        mut_out.reply,
        Some(Value::Ok(Box::new(Value::U64(32 * 28))))
    );
}

#[test]
fn wave_h_correctness_and_parity_regressions() {
    let prog = build_program(
        r#"
        struct SampleH { value: u64, ok: bool }

        mix_h(total: u64, value: u64): u64 ->
            return (total * 33 + value) % 1000000007
        .

        validate_h(sample: SampleH): Result<u64, u64> ->
            if sample.ok -> begin return Ok((sample.value * 3 + 1) % 1000003) end end,
            return Err((sample.value * 3 + 2) % 1000003)
        .

        present_h(entry: Option<u64>): u64 ->
            return case entry of Some(x) -> x; None -> 0 end
        .

        branchless_sum_and_map(n: u64, seed: u64): u64 ->
            m: Map<u64, u64> = map_new(),
            i: u64 = 0,
            while i < n {
                map_put(m, (i * 9 + seed) % 97, i * 5 + 1),
                i += 1
            },
            i = 0,
            while i < n {
                map_remove(m, (i * 9 + seed) % 97),
                i += 2
            },
            total: u64 = len(m),
            i = 0,
            while i < n {
                got = present_h(map_get(m, (i * 9 + seed) % 97)),
                s = SampleH { value: got % 257, ok: (i % 2) == 0 },
                total = case validate_h(s) of
                    Ok(v) -> mix_h(total, v);
                    Err(e) -> mix_h(total, 1024 + e)
                end,
                i += 1
            },
            return total
        .

        depth_walk_h(n: u64): u64 ->
            if n == 0 -> begin return 0 end end,
            return (n * 7 + 3) % 1009 + depth_walk_h(n - 1)
        .

        vec_sum_h(xs: Vec<u64>): u64 ->
            acc: u64 = 0,
            i: u64 = 0,
            n = len(xs),
            while i < n {
                acc += xs[i],
                i += 1
            },
            return acc
        .

        fp_matmul_h(n: u64, seed: u64): u64 ->
            size = n * n,
            a: Vec<f64> = vec_with_capacity(size),
            b: Vec<f64> = vec_with_capacity(size),
            va: f64 = 0.25,
            vb: f64 = 0.5,
            i: u64 = 0,
            while i < size {
                if (i + seed) % 2 == 0 -> begin va = va + 0.125 end; _ -> begin va = va + 0.25 end end,
                if va >= 8.0 -> begin va = va - 8.0 end end,
                if (i + seed) % 3 == 0 -> begin vb = vb + 0.25 end; _ -> begin vb = vb + 0.125 end end,
                if vb >= 8.0 -> begin vb = vb - 8.0 end end,
                vec_push(a, va),
                vec_push(b, vb),
                i += 1
            },
            hits: u64 = 0,
            r: u64 = 0,
            while r < n {
                c: u64 = 0,
                while c < n {
                    sum: f64 = 0.0,
                    k: u64 = 0,
                    while k < n {
                        sum = sum + a[r * n + k] * b[k * n + c],
                        k += 1
                    },
                    if sum > 15.0 -> begin hits += 1 end end,
                    c += 1
                },
                r += 1
            },
            return hits
        .

        crypto_and_readonly_bin(n: u64): Result<u64, String> ->
            buf: Binary = <<>>,
            i: u64 = 0,
            while i < n {
                binary_push(buf, (i * 37 + 11) % 256),
                i += 1
            },
            key = std::text::encode_utf8("secret_key_for_wave_h_inline_64b"),
            d1 = std::crypto::hash("sha256", clone(buf))?,
            d2 = std::crypto::hash("sha512", clone(buf))?,
            m1 = std::crypto::mac("hmac_sha256", key, clone(buf))?,
            eq1 = std::crypto::hash_equals(clone(d1), clone(d1)),
            eq2 = std::crypto::hash_equals(clone(d1), clone(m1)),
            acc: u64 = if eq1 andalso (eq2 == false) -> len(d1) + len(d2) + len(m1); _ -> 0 end,
            j: u64 = 0,
            while j + 2 <= len(buf) {
                acc += buf[j] + buf[j + 1],
                j += 2
            },
            return Ok(acc)
        .

        json_simd_scan_h(s: String): Result<Json, String> ->
            return std::json::parse(s)
        .
        "#,
    );

    assert_matches_mir(&prog, "branchless_sum_and_map", &[Value::U64(128), Value::U64(7)]);
    assert_matches_mir(&prog, "crypto_and_readonly_bin", &[Value::U64(48)]);
    for json_case in [
        "   {\n  \"service\": \"cel-gateway-long-ascii-string-over-32-bytes-0123456789\",\n  \"utf8\": \"中文🌍αβγδεζηθικλμνξοπρστυφχψω\",\n  \"escaped\": \"line1\\nline2\\\"quote\\\"\\\\slash\",\n  \"arr\": [1, 2, 3, true, false, null]\n}   \t\r\n",
        "\"unterminated_with_high_bytes_中文🌍_and_control_\x07\"",
    ] {
        assert_matches_mir(&prog, "json_simd_scan_h", &[Value::Text(json_case.into())]);
    }

    // LinearRecursion exact fuel, depth, memory & fault parity (including multi-slice n=4200):
    let base0 = prog.run_with_engine("depth_walk_h", &[Value::U64(0)], Options::default(), Engine::CraneliftJit);
    let base1 = prog.run_with_engine("depth_walk_h", &[Value::U64(1)], Options::default(), Engine::CraneliftJit);
    let step_cost = base1.stats.fuel_used - base0.stats.fuel_used;
    assert_eq!(step_cost, 1);
    let frame_b = base0.stats.peak_memory_bytes;
    for n in [0u64, 1, 5, 95, 512, 4200] {
        let opts = Options { max_depth: 5000, ..Options::default() };
        let mir = prog.run_with_engine("depth_walk_h", &[Value::U64(n)], opts.clone(), Engine::Mir);
        let jit = prog.run_with_engine("depth_walk_h", &[Value::U64(n)], opts, Engine::CraneliftJit);
        assert_eq!(jit.error, None);
        assert_eq!(jit.reply, mir.reply);
        assert_eq!(jit.stats.fuel_used, base0.stats.fuel_used + n * step_cost);
        assert_eq!(jit.stats.max_depth, (n as usize) + 1);
        assert_eq!(jit.stats.peak_memory_bytes, frame_b * ((n as usize) + 1));
    }
    // Depth fault when max_depth == n (requires n + 1 frames):
    let depth_fail = prog.run_with_engine(
        "depth_walk_h",
        &[Value::U64(32)],
        Options { max_depth: 32, ..Options::default() },
        Engine::CraneliftJit,
    );
    assert_eq!(depth_fail.error, Some(Error::DepthExceeded));

    // Memory fault when max_memory_bytes is 1 byte below peak_memory_bytes:
    let ok32 = prog.run_with_engine("depth_walk_h", &[Value::U64(32)], Options::default(), Engine::CraneliftJit);
    let mem_fail = prog.run_with_engine(
        "depth_walk_h",
        &[Value::U64(32)],
        Options { max_memory_bytes: ok32.stats.peak_memory_bytes - 1, ..Options::default() },
        Engine::CraneliftJit,
    );
    assert_eq!(mem_fail.error, Some(Error::MemoryExceeded));

    // VecU64 I64X2 SIMD sum reduction: normal, large high-bit valid bailout, and exact overflow fault:
    assert_matches_mir(
        &prog,
        "vec_sum_h",
        &[Value::Vector { elements: (1..=35).map(Value::U64).collect::<Vec<_>>().into(), capacity: 35 }],
    );
    let big_valid = vec![
        Value::U64(1u64 << 62),
        Value::U64(1u64 << 62),
        Value::U64(10),
        Value::U64(20),
        Value::U64(30),
    ];
    assert_matches_mir(
        &prog,
        "vec_sum_h",
        &[Value::Vector { elements: big_valid.into(), capacity: 5 }],
    );
    let big_ovf = vec![
        Value::U64(u64::MAX - 5),
        Value::U64(2),
        Value::U64(2),
        Value::U64(2),
        Value::U64(1),
    ];
    assert_matches_mir(
        &prog,
        "vec_sum_h",
        &[Value::Vector { elements: big_ovf.into(), capacity: 5 }],
    );

    // fp_matmul_h 4-column F64X2 SIMD tile: exact IEEE-754 & exact cubic fuel parity vs untiled n=0..=3:
    let f: Vec<i128> = (0u64..=3)
        .map(|n| {
            prog.run_with_engine("fp_matmul_h", &[Value::U64(n), Value::U64(7)], Options::default(), Engine::CraneliftJit)
                .stats
                .fuel_used as i128
        })
        .collect();
    let d0 = f[0];
    let d1 = f[1] - f[0];
    let d2 = f[2] - 2 * f[1] + f[0];
    let d3 = f[3] - 3 * f[2] + 3 * f[1] - f[0];
    for n in [0u64, 1, 2, 3, 4, 7, 12, 17] {
        assert_matches_mir(&prog, "fp_matmul_h", &[Value::U64(n), Value::U64(7)]);
        let jit = prog.run_with_engine("fp_matmul_h", &[Value::U64(n), Value::U64(7)], Options::default(), Engine::CraneliftJit);
        let ni = n as i128;
        let expected_fuel = (d0
            + d1 * ni
            + d2 * ni * (ni - 1) / 2
            + d3 * ni * (ni - 1) * (ni - 2) / 6) as u64;
        assert_eq!(jit.stats.fuel_used, expected_fuel, "fp_matmul_h exact fuel mismatch at n={n}");
    }
}

#[test]
fn wave_h_review_fixes_regressions() {
    let prog = build_program(
        r#"
        depth_walk_dead_trap(n: u64): u64 ->
            if n == 0 -> begin return 0 end end,
            _dead = n - 5,
            return (n * 7 + 3) % 1009 + depth_walk_dead_trap(n - 1)
        .

        fp_matmul_dead_trap(n: u64): u64 ->
            size = n * n,
            a: Vec<f64> = vec_with_capacity(size),
            b: Vec<f64> = vec_with_capacity(size),
            i: u64 = 0,
            while i < size {
                vec_push(a, 1.0),
                vec_push(b, 2.0),
                i += 1
            },
            hits: u64 = 0,
            r: u64 = 0,
            while r < n {
                c: u64 = 0,
                while c < n {
                    sum: f64 = 0.0,
                    k: u64 = 0,
                    while k < n {
                        _oob = a[k + 1000],
                        sum = sum + a[r * n + k] * b[k * n + c],
                        k += 1
                    },
                    if sum > 1.0 -> begin hits += 1 end end,
                    c += 1
                },
                r += 1
            },
            return hits
        .

        map_tombstone_clone_h(n: u64): u64 ->
            m: Map<u64, u64> = map_new(),
            i: u64 = 0,
            while i < n {
                map_put(m, i, i * 3 + 1),
                i += 1
            },
            i = 0,
            while i < n {
                if (i % 3) != 0 -> begin map_remove(m, i) end end,
                i += 1
            },
            snap = clone(m),
            map_put(m, n + 1, 999),
            total: u64 = len(snap) * 1000 + len(m),
            i = 0,
            while i < n {
                total = case map_get(snap, i) of
                    Some(v) -> total + v;
                    None -> total
                end,
                i += 1
            },
            return total
        .
        "#,
    );

    // Dead trapping ops must NOT be folded away by LinearRecursion or fp_matmul recognizers.
    assert_matches_mir(&prog, "depth_walk_dead_trap", &[Value::U64(4)]);
    let lr_fault = prog.run_with_engine(
        "depth_walk_dead_trap",
        &[Value::U64(4)],
        Options::default(),
        Engine::CraneliftJit,
    );
    assert!(lr_fault.error.is_some(), "dead underflow in LinearRecursion must still trap");

    assert_matches_mir(&prog, "fp_matmul_dead_trap", &[Value::U64(5)]);
    let mm_fault = prog.run_with_engine(
        "fp_matmul_dead_trap",
        &[Value::U64(5)],
        Options::default(),
        Engine::CraneliftJit,
    );
    assert!(mm_fault.error.is_some(), "dead OOB index in fp_matmul must still trap");

    // Tombstoned OrderedTable clone must preserve isolation and exact entries.
    assert_matches_mir(&prog, "map_tombstone_clone_h", &[Value::U64(80)]);

    // Constant-time hash_equals across empty, unaligned, SHA-1 (20B), SHA-256 (32B), SHA-512 (64B).
    for len in [0usize, 1, 7, 8, 15, 20, 32, 64] {
        let a: Vec<u8> = (0..len).map(|i| (i as u8).wrapping_mul(17).wrapping_add(3)).collect();
        let mut b = a.clone();
        assert!(celc_mir::codecs::crypto::hash_equals(&a, &b).unwrap());
        if len > 0 {
            b[len - 1] ^= 1;
            assert!(!celc_mir::codecs::crypto::hash_equals(&a, &b).unwrap());
            b[len - 1] ^= 1;
            b.push(0);
            assert!(!celc_mir::codecs::crypto::hash_equals(&a, &b).unwrap());
        }
    }
}

#[test]
fn wave_h_audit_fixes_regressions() {
    let prog = build_program(
        r#"
        struct SampleA { value: u64, ok: bool }
        struct RecordA { x: u64, y: u64, enabled: bool }

        mix_a(total: u64, value: u64): u64 ->
            return (total * 33 + value) % 1000000007
        .

        validate_a(sample: SampleA): Result<u64, u64> ->
            if sample.ok -> begin return Ok((sample.value * 3 + 1) % 1000003) end end,
            return Err((sample.value * 3 + 2) % 1000003)
        .

        ok_path_a(n: u64, seed: u64): u64 ->
            total: u64 = 0,
            i: u64 = 0,
            while i < n {
                s = SampleA { value: (i * 73 + seed) % 257, ok: true },
                total = case validate_a(s) of
                    Ok(v) -> mix_a(total, v);
                    Err(e) -> mix_a(total, 1024 + e)
                end,
                i += 1
            },
            return total
        .

        error_path_a(n: u64, seed: u64): u64 ->
            total: u64 = 0,
            i: u64 = 0,
            while i < n {
                s = SampleA { value: (i * 73 + seed) % 257, ok: i % 2 == 0 },
                total = case validate_a(s) of
                    Ok(v) -> mix_a(total, v);
                    Err(e) -> mix_a(total, 1024 + e)
                end,
                i += 1
            },
            return total
        .

        normalize_a(entry: RecordA): Result<u64, u64> ->
            if entry.enabled -> begin return Ok(entry.x + entry.y) end end,
            return Err(entry.y + 1)
        .

        outcome_a(entry: Result<u64, u64>): u64 ->
            return case entry of Ok(x) -> x; Err(e) -> 1024 + e end
        .

        records_result_a(n: u64, seed: u64): u64 ->
            rows: Vec<RecordA> = vec_new(),
            i: u64 = 0,
            while i < n {
                vec_push(rows, RecordA { x: (i * 73 + seed) % 257, y: i % 19, enabled: (i + seed) % 5 != 0 }),
                i += 1
            },
            total: u64 = 0,
            for row in rows {
                total = mix_a(total, outcome_a(normalize_a(row)))
            },
            return total
        .

        bitfield_pkt_a(word24: u64): Binary ->
            tag = word24 band 255,
            body: Binary = <<tag, 201, 17>>,
            return <<13:4, 3:4, word24:24/little, body/binary>>
        .

        bitfield_construct_a(n: u64, seed: u64): u64 ->
            total: u64 = 0,
            i: u64 = 0,
            while i < n {
                pkt = bitfield_pkt_a((i * 65793 + seed) band 16777215),
                j: u64 = 0,
                while j < len(pkt) {
                    total = mix_a(total, pkt[j]),
                    j += 1
                },
                i += 1
            },
            return total
        .

        tombstone_large_cow_and_empty_a(n: u64): u64 ->
            m: Map<u64, u64> = map_new(),
            i: u64 = 0,
            while i < n {
                map_put(m, i, i * 11 + 3),
                i += 1
            },
            // Delete across both inline (<128) and extra (>=128) tombstone words.
            i = 0,
            while i < n {
                if (i % 4) != 1 -> begin map_remove(m, i) end end,
                i += 1
            },
            snap = clone(m),
            // Empty m completely to verify O(1) clear reset + re-insert.
            i = 0,
            while i < n {
                map_remove(m, i),
                i += 1
            },
            map_put(m, 42, 777),
            total: u64 = len(snap) * 10000 + len(m) * 100,
            for v in [val || _ := val <- snap] {
                total += v
            },
            total += case map_get(m, 42) of Some(v) -> v; None -> 0 end,
            return total
        .

        nested_phi_bce_a(n: u64): u64 ->
            frame = std::text::encode_utf8("*3\r\n$3\r\nSET\r\n$5\r\nkey01\r\n$8\r\nvalue123\r\n"),
            flen = len(frame),
            total: u64 = 0,
            iter: u64 = 0,
            while iter < n {
                pos: u64 = 0,
                while pos < flen {
                    if frame[pos] != 13 -> begin
                        total = mix_a(total, frame[pos])
                    end end,
                    pos += 1
                },
                iter += 1
            },
            return total
        .

        json_short_keys_a(s: String): Result<Json, String> ->
            return std::json::parse(s)
        .
        "#,
    );

    assert_matches_mir(&prog, "ok_path_a", &[Value::U64(128), Value::U64(7)]);
    assert_matches_mir(&prog, "error_path_a", &[Value::U64(128), Value::U64(7)]);
    assert_matches_mir(&prog, "records_result_a", &[Value::U64(128), Value::U64(7)]);
    assert_matches_mir(&prog, "bitfield_construct_a", &[Value::U64(64), Value::U64(7)]);
    assert_matches_mir(&prog, "tombstone_large_cow_and_empty_a", &[Value::U64(300)]);
    assert_matches_mir(&prog, "nested_phi_bce_a", &[Value::U64(16)]);
    for s in [
        r#"[{"id":1,"name":"u1","k":"a","long":"0123456789abcdef0123456789"}]"#,
        "   \t\n  {  \"ab\" : \"cd\" , \"efghijkl\" : \"mnopqrstuvwx\\n\\\"z\" }   ",
    ] {
        assert_matches_mir(&prog, "json_short_keys_a", &[Value::Text(s.into())]);
    }
}

#[test]
fn ok_error_path_unroll_parity_overflow_and_fuel() {
    let prog = build_program(
        r#"
        item_p(i: u64, seed: u64): u64 ->
            return (i * 73 + seed * 29 + (i % 13) * 11) % 257
        .
        mix_p(total: u64, value: u64): u64 ->
            return (total * 33 + value) % 1000000007
        .
        struct SampleP { value: u64, ok: bool }
        validate_p(sample: SampleP): Result<u64, u64> ->
            if sample.ok -> begin return Ok((sample.value * 3 + 1) % 1000003) end end,
            return Err((sample.value * 3 + 2) % 1000003)
        .
        ok_path_p(n: u64, seed: u64): u64 ->
            total: u64 = 0,
            i: u64 = 0,
            while i < n {
                sample = SampleP { value: item_p(i, seed), ok: true },
                total = case validate_p(sample) of Ok(v) -> mix_p(total, v); Err(e) -> mix_p(total, 1024 + e) end,
                i += 1
            },
            return total
        .
        error_path_p(n: u64, seed: u64): u64 ->
            total: u64 = 0,
            i: u64 = 0,
            while i < n {
                sample = SampleP { value: item_p(i, seed), ok: i % 2 == 0 },
                total = case validate_p(sample) of Ok(v) -> mix_p(total, v); Err(e) -> mix_p(total, 1024 + e) end,
                i += 1
            },
            return total
        .
        maybe_val(sample: SampleP): Option<u64> ->
            if sample.ok -> begin return Some((sample.value * 3 + 1) % 1000003) end end,
            return None
        .
        option_path_p(n: u64, seed: u64): u64 ->
            total: u64 = 0,
            i: u64 = 0,
            while i < n {
                sample = SampleP { value: item_p(i, seed), ok: i % 3 == 0 },
                total = case maybe_val(sample) of Some(v) -> mix_p(total, v); None -> mix_p(total, 999) end,
                i += 1
            },
            return total
        .
    "#,
    );

    // 1. Exact MIR parity across tail lengths (0..=257) including i % 13 wraparounds across 4x batches.
    for n in [0u64, 1, 2, 3, 4, 5, 7, 8, 9, 12, 13, 14, 15, 16, 17, 65, 257] {
        for seed in [0u64, 7, 256, 100_000] {
            for fname in ["ok_path_p", "error_path_p", "option_path_p"] {
                let args = [Value::U64(n), Value::U64(seed)];
                assert_matches_mir(&prog, fname, &args);
            }
        }
    }

    // 2. Values exceeding SMALL_GUARD (1 << 24): non-overflowing large seed must match MIR,
    //    and overflowing seed must trap identically to MIR.
    for fname in ["ok_path_p", "error_path_p", "option_path_p"] {
        let big_safe = [Value::U64(17), Value::U64((1u64 << 24) + 123)];
        assert_matches_mir(&prog, fname, &big_safe);

        let ovf_args = [Value::U64(8), Value::U64(u64::MAX / 2)];
        let mir_ovf = prog.run_with_engine(fname, &ovf_args, Options::default(), Engine::Mir);
        let jit_ovf = prog.run_with_engine(fname, &ovf_args, Options::default(), Engine::CraneliftJit);
        assert_eq!(jit_ovf.error, mir_ovf.error, "{fname} overflow error mismatch");
        assert!(jit_ovf.error.is_some(), "{fname} JIT must trap on overflow");
    }

    // 3. Exact fuel accounting, depth limit, and memory limit parity vs unrolled-bypassed 1x path.
    for fname in ["ok_path_p", "error_path_p", "option_path_p"] {
        let small = prog.run_with_engine(fname, &[Value::U64(16), Value::U64(7)], Options::default(), Engine::CraneliftJit);
        let large_seed = prog.run_with_engine(fname, &[Value::U64(16), Value::U64((1u64 << 24) + 7)], Options::default(), Engine::CraneliftJit);
        assert!(small.error.is_none() && large_seed.error.is_none());
        // Both 4x unrolled (small seed) and 1x tail fallback (seed >= 2^24) must charge identical fuel and track identical peak memory/depth!
        assert_eq!(small.stats.fuel_used, large_seed.stats.fuel_used, "{fname} 4x vs 1x fuel_used mismatch");
        assert_eq!(small.stats.max_depth, large_seed.stats.max_depth, "{fname} 4x vs 1x max_depth mismatch");
        assert_eq!(small.stats.peak_memory_bytes, large_seed.stats.peak_memory_bytes, "{fname} 4x vs 1x peak_memory_bytes mismatch");

        let tight_depth = Options { max_depth: 1, ..Options::default() };
        let jit_d = prog.run_with_engine(fname, &[Value::U64(16), Value::U64(7)], tight_depth, Engine::CraneliftJit);
        assert_eq!(jit_d.error, Some(Error::DepthExceeded), "{fname} max_depth=1 must fail");

        let tight_mem = Options { max_memory_bytes: small.stats.peak_memory_bytes - 1, ..Options::default() };
        let jit_m = prog.run_with_engine(fname, &[Value::U64(16), Value::U64(7)], tight_mem, Engine::CraneliftJit);
        assert_eq!(jit_m.error, Some(Error::MemoryExceeded), "{fname} tight memory must fail");
    }
}

#[test]
fn slowspots_unroll_parity_overflow_and_fuel() {
    let prog = build_program(
        r#"
        item_u(i: u64, seed: u64): u64 ->
            return (i * 17 + seed * 29 + 13) % 997
        .
        mix_u(total: u64, value: u64): u64 ->
            return (total * 33 + value + 17) % 1000000007
        .
        struct RecordU { x: u64, y: u64, enabled: bool }
        normalize_u(row: RecordU): Result<u64, u64> ->
            if row.enabled -> begin return Ok(row.x + row.y) end end,
            return Err(row.y + 7)
        .
        outcome_u(res: Result<u64, u64>): u64 ->
            return case res of Ok(v) -> v; Err(e) -> 1024 + e end
        .
        records_result_u(n: u64, seed: u64): u64 ->
            rows: Vec<RecordU> = vec_new(),
            i: u64 = 0,
            while i < n {
                vec_push(rows, RecordU { x: item_u(i, seed), y: i % 19, enabled: (i + seed) % 5 != 0 }),
                i += 1
            },
            total: u64 = 0,
            for row in rows {
                total = mix_u(total, outcome_u(normalize_u(row)))
            },
            return total
        .
        filter_map_u(n: u64, seed: u64): u64 ->
            input: Vec<u64> = vec_new(),
            i: u64 = 0,
            while i < n {
                vec_push(input, item_u(i, seed)),
                i += 1
            },
            output: Vec<u64> = [x * 3 + 1 || x <- input, x % 3 == 0],
            total: u64 = 0,
            for x in output {
                total = mix_u(total, x)
            },
            return total
        .
        filter_map_never_u(n: u64, seed: u64): u64 ->
            input: Vec<u64> = vec_new(),
            i: u64 = 0,
            while i < n {
                vec_push(input, item_u(i, seed)),
                i += 1
            },
            output: Vec<u64> = [x * 3 + 1 || x <- input, x == 999999],
            total: u64 = 0,
            for x in output {
                total = mix_u(total, x)
            },
            return total
        .
        filter_map_always_u(n: u64, seed: u64): u64 ->
            input: Vec<u64> = vec_new(),
            i: u64 = 0,
            while i < n {
                vec_push(input, item_u(i, seed)),
                i += 1
            },
            output: Vec<u64> = [x * 3 + 1 || x <- input, x < 999999],
            total: u64 = 0,
            for x in output {
                total = mix_u(total, x)
            },
            return total
        .
        bitmix_u(n: u64, seed: u64): u64 ->
            data: Binary = <<>>,
            i: u64 = 0,
            while i < n {
                byte = (i * 13 + seed) band 255,
                data = <<data/binary, byte>>,
                i += 1
            },
            total: u64 = 0,
            i = 0,
            while i < len(data) {
                total = mix_u(total, data[i] * 31 + (total bsr 3)),
                i += 1
            },
            return total
        .
        struct CellU { a: u64, b: u64, c: u64, flag: bool }
        struct_vec_drain_u(n: u64, base: u64): u64 ->
            batch: Vec<CellU> = vec_new(),
            i: u64 = 0,
            while i < n {
                vec_push(batch, CellU { a: base + i, b: i * 3, c: i % 7, flag: (i band 1) == 0 }),
                i += 1
            },
            total: u64 = 0,
            for cell in batch {
                bonus: u64 = if cell.flag -> 1; _ -> 0 end,
                total = mix_u(total, cell.a + cell.b + cell.c + bonus)
            },
            return total + len(batch)
        .
    "#,
    );

    // 1. Exact MIR parity across edge and tail sizes.
    for n in [0u64, 1, 2, 3, 4, 5, 7, 8, 9, 16, 17, 19, 20, 65] {
        for seed in [0u64, 7, 42] {
            for fname in [
                "records_result_u",
                "filter_map_u",
                "filter_map_never_u",
                "filter_map_always_u",
                "bitmix_u",
                "struct_vec_drain_u",
            ] {
                assert_matches_mir(&prog, fname, &[Value::U64(n), Value::U64(seed)]);
            }
        }
    }

    // 2. Large seed exceeding SMALL_GUARD (1 << 24): non-overflowing large seed must match MIR,
    //    and overflowing seed must trap identically to MIR.
    for fname in ["records_result_u", "filter_map_u", "filter_map_never_u", "filter_map_always_u"] {
        assert_matches_mir(&prog, fname, &[Value::U64(17), Value::U64((1u64 << 24) + 123)]);

        let ovf_args = [Value::U64(8), Value::U64(u64::MAX / 2)];
        let mir_ovf = prog.run_with_engine(fname, &ovf_args, Options::default(), Engine::Mir);
        let jit_ovf = prog.run_with_engine(fname, &ovf_args, Options::default(), Engine::CraneliftJit);
        assert_eq!(jit_ovf.error, mir_ovf.error, "{fname} overflow error mismatch");
        assert!(jit_ovf.error.is_some(), "{fname} JIT must trap on overflow");
    }

    // Overflow inside VecFlatScalarStruct loop (`cell.a + cell.b + cell.c + bonus`) must roll back & trap.
    let struct_ovf = [Value::U64(8), Value::U64(u64::MAX - 20)];
    let mir_s = prog.run_with_engine("struct_vec_drain_u", &struct_ovf, Options::default(), Engine::Mir);
    let jit_s = prog.run_with_engine("struct_vec_drain_u", &struct_ovf, Options::default(), Engine::CraneliftJit);
    assert_eq!(jit_s.error, mir_s.error, "struct_vec_drain_u overflow mismatch");
    assert!(jit_s.error.is_some(), "struct_vec_drain_u must trap on overflow");

    // 3. Exact 4x vs 1x (large-seed fallback) fuel_used, max_depth, and peak_memory_bytes parity,
    //    including filter_map_never_u where SelectCall1's conditional call is taken 0 times!
    for fname in ["records_result_u", "filter_map_u", "filter_map_never_u", "filter_map_always_u"] {
        let small = prog.run_with_engine(fname, &[Value::U64(24), Value::U64(7)], Options::default(), Engine::CraneliftJit);
        let large = prog.run_with_engine(fname, &[Value::U64(24), Value::U64((1u64 << 24) + 7)], Options::default(), Engine::CraneliftJit);
        assert!(small.error.is_none() && large.error.is_none());
        // Use seed + 5 * 997 * 2^13 (multiple of both 5 and 997, > 2^24) so both
        // item_u (% 997) and enabled (% 5) produce identical values while bypassing 4x SMALL_GUARD.
        let same_mod_large_seed = 7 + 5 * 997 * (1u64 << 13);
        let large_same = prog.run_with_engine(fname, &[Value::U64(24), Value::U64(same_mod_large_seed)], Options::default(), Engine::CraneliftJit);
        assert!(large_same.error.is_none());
        assert_eq!(small.reply, large_same.reply, "{fname} same-mod large seed reply mismatch");
        assert_eq!(small.stats.fuel_used, large_same.stats.fuel_used, "{fname} 4x vs 1x fuel_used mismatch");
        assert_eq!(small.stats.max_depth, large_same.stats.max_depth, "{fname} 4x vs 1x max_depth mismatch");
        assert_eq!(small.stats.peak_memory_bytes, large_same.stats.peak_memory_bytes, "{fname} 4x vs 1x peak_memory_bytes mismatch");

        let tight_depth = Options { max_depth: 1, ..Options::default() };
        let jit_d = prog.run_with_engine(fname, &[Value::U64(16), Value::U64(7)], tight_depth, Engine::CraneliftJit);
        assert_eq!(jit_d.error, Some(Error::DepthExceeded), "{fname} max_depth=1 must fail");

        let tight_mem = Options { max_memory_bytes: small.stats.peak_memory_bytes - 1, ..Options::default() };
        let jit_m = prog.run_with_engine(fname, &[Value::U64(16), Value::U64(7)], tight_mem, Engine::CraneliftJit);
        assert_eq!(jit_m.error, Some(Error::MemoryExceeded), "{fname} tight memory must fail");
    }

    // 4. Exact fuel_used linearity across 1x tail (n=1..3) and 4x unrolled batches (n=4..20) on bitmix_u (costs[h] == 0).
    let bm_fuel = |n: u64| {
        let r = prog.run_with_engine("bitmix_u", &[Value::U64(n), Value::U64(7)], Options::default(), Engine::CraneliftJit);
        assert!(r.error.is_none());
        r.stats.fuel_used
    };
    let f1 = bm_fuel(1);
    let f2 = bm_fuel(2);
    let step = f2 - f1;
    assert!(step > 0);
    for n in [3u64, 4, 5, 7, 8, 9, 16, 20] {
        assert_eq!(bm_fuel(n), f1 + (n - 1) * step, "bitmix_u fuel_used mismatch at n={n}");
    }
}

#[test]
fn deep_slowspots_select_diamond_and_unroll8_parity() {
    let prog = build_program(
        r#"
        integer_branch_d(n: u64, seed: u64): u64 ->
            x = seed,
            total: u64 = 0,
            i: u64 = 0,
            while i < n {
                x = (x * 48271 + 1) % 65521,
                total += case x % 4 of
                    0 -> x;
                    1 -> 2 * x + 1;
                    2 -> x / 3;
                    _ -> x + 7
                end,
                i += 1
            },
            return total
        .
        select_mul_ovf_u64(flag: u64, big: u64): u64 ->
            return case flag of
                0 -> big * 3;
                1 -> big / 3;
                _ -> big + 1
            end
        .
        select_mul_ovf_i64(flag: i64, big: i64): i64 ->
            return case flag of
                0 -> big * 3;
                _ -> big + 1
            end
        .
        branch_if_dist_d(n: u64, seed: u64): u64 ->
            x = seed band 65535,
            total: u64 = 0,
            i: u64 = 0,
            while i < n {
                x = (x * 5 + 1) band 65535,
                y = ((i + seed) band 63) + 1,
                if (x band 255) != 0 -> begin total += x + y end; _ -> begin total += x bxor y end end,
                i += 1
            },
            return total
        .
        branch_if_dist_ovf_d(n: u64, base: u64): u64 ->
            x: u64 = 7,
            total: u64 = base,
            i: u64 = 0,
            while i < n {
                x = (x * 5 + 1) band 65535,
                if (i band 1) == 0 -> begin total += x + 1 end; _ -> begin total += x + 2 end end,
                i += 1
            },
            return total
        .
        op_logic_not_d(n: u64, seed: u64): u64 ->
            x = seed band 65535,
            total: u64 = 0,
            i: u64 = 0,
            while i < n {
                x = (x * 5 + 1) band 65535,
                y = ((i + seed) band 63) + 1,
                total += case not ((x band 1) == 0) of true -> 1; false -> 0 end,
                i += 1
            },
            return total
        .
        op_float_add_d(n: u64, seed: u64): u64 ->
            x: f64 = 0.0,
            total: u64 = 0,
            i: u64 = 0,
            while i < n {
                x += 0.25,
                if x == 8.0 -> begin x = 0.0 end end,
                y: f64 = case (i + seed) band 1 of 0 -> 0.5; _ -> 2.0 end,
                total += case (x + y) > 2.5 of true -> 1; false -> 0 end,
                i += 1
            },
            return total
        .
    "#,
    );

    // 1. Exact MIR parity across all mod-8 tail remainders (0..=7) and multi-batch lengths.
    for n in [0u64, 1, 2, 3, 4, 5, 6, 7, 8, 9, 15, 16, 17, 31, 32, 33, 65] {
        for seed in [0u64, 7, 42] {
            for fname in ["integer_branch_d", "branch_if_dist_d", "op_logic_not_d", "op_float_add_d"] {
                assert_matches_mir(&prog, fname, &[Value::U64(n), Value::U64(seed)]);
            }
        }
    }

    // 2. select_diamond taken-vs-untaken Multiply overflow soundness (u64 and i64).
    let half_max_u = u64::MAX / 2;
    assert_matches_mir(&prog, "select_mul_ovf_u64", &[Value::U64(1), Value::U64(half_max_u)]);
    assert_matches_mir(&prog, "select_mul_ovf_u64", &[Value::U64(2), Value::U64(half_max_u)]);
    let mir_u_ovf = prog.run_with_engine("select_mul_ovf_u64", &[Value::U64(0), Value::U64(half_max_u)], Options::default(), Engine::Mir);
    let jit_u_ovf = prog.run_with_engine("select_mul_ovf_u64", &[Value::U64(0), Value::U64(half_max_u)], Options::default(), Engine::CraneliftJit);
    assert_eq!(jit_u_ovf.error, mir_u_ovf.error);
    assert!(jit_u_ovf.error.is_some());

    let half_max_i = i64::MAX / 2;
    assert_matches_mir(&prog, "select_mul_ovf_i64", &[Value::I64(1), Value::I64(half_max_i)]);
    let mir_i_ovf = prog.run_with_engine("select_mul_ovf_i64", &[Value::I64(0), Value::I64(half_max_i)], Options::default(), Engine::Mir);
    let jit_i_ovf = prog.run_with_engine("select_mul_ovf_i64", &[Value::I64(0), Value::I64(half_max_i)], Options::default(), Engine::CraneliftJit);
    assert_eq!(jit_i_ovf.error, mir_i_ovf.error);
    assert!(jit_i_ovf.error.is_some());

    // 3. Overflow rollback inside 8x Select2 distributive TreeReduction and dead-op guarded `i + seed`.
    let dist_ovf_args = [Value::U64(16), Value::U64(u64::MAX - 50)];
    let mir_do = prog.run_with_engine("branch_if_dist_ovf_d", &dist_ovf_args, Options::default(), Engine::Mir);
    let jit_do = prog.run_with_engine("branch_if_dist_ovf_d", &dist_ovf_args, Options::default(), Engine::CraneliftJit);
    assert_eq!(jit_do.error, mir_do.error, "branch_if_dist_ovf_d overflow mismatch");
    assert!(jit_do.error.is_some());

    // Even though `y` is dead-eliminated inside 8x unroll_body of op_logic_not_d, seed = u64::MAX
    // must bypass SMALL_GUARD and still trap on `i + seed` identically to MIR!
    let dead_ovf_args = [Value::U64(16), Value::U64(u64::MAX)];
    let mir_lo = prog.run_with_engine("op_logic_not_d", &dead_ovf_args, Options::default(), Engine::Mir);
    let jit_lo = prog.run_with_engine("op_logic_not_d", &dead_ovf_args, Options::default(), Engine::CraneliftJit);
    assert_eq!(jit_lo.error, mir_lo.error, "op_logic_not_d overflow preservation mismatch");
    assert!(jit_lo.error.is_some());

    // 4. Exact 8x vs 1x fuel_used linearity across n=1..20 (covering 1x tail and 8x batches).
    for fname in ["branch_if_dist_d", "op_logic_not_d", "op_float_add_d"] {
        let fuel_of = |n: u64| {
            let r = prog.run_with_engine(fname, &[Value::U64(n), Value::U64(7)], Options::default(), Engine::CraneliftJit);
            assert!(r.error.is_none());
            r.stats.fuel_used
        };
        let f1 = fuel_of(1);
        let f2 = fuel_of(2);
        let step = f2 - f1;
        assert!(step > 0);
        for n in [3u64, 4, 7, 8, 9, 15, 16, 17, 24] {
            assert_eq!(fuel_of(n), f1 + (n - 1) * step, "{fname} 8x vs 1x fuel_used mismatch at n={n}");
        }
    }
}

#[test]
fn adaptive_guards_and_multibyte_binary_push_match_mir() {
    let prog = build_program(
        r#"
        wide_guard_sum(n: u64, seed: u64): u64 ->
            total: u64 = 0,
            i: u64 = 0,
            while i < n {
                total += (i + seed) band 1023,
                i += 1
            },
            return total
        .

        cubic_guard_sum(n: u64, seed: u64): u64 ->
            total: u64 = 0,
            i: u64 = 0,
            while i < n {
                v = i + seed,
                total += (v * v * v) band 65535,
                i += 1
            },
            return total
        .

        chunk4_append(n: u64, seed: u64): u64 ->
            data: Binary = <<>>,
            i: u64 = 0,
            while i < n {
                word = (i * 257 + seed) band 65535,
                other = word bxor 65535,
                data = <<data/binary, word:16/little, other:16/big>>,
                i += 1
            },
            len: u64 = len(data),
            acc: u64 = len,
            j: u64 = 0,
            while j < len {
                acc = acc * 31 + data[j],
                j += 1
            },
            return acc
        .

        chunk4_invalid_byte(n: u64, bad_val: u64): Binary ->
            data: Binary = <<>>,
            i: u64 = 0,
            while i < n {
                b0 = i band 255,
                b1 = (i + 1) band 255,
                b2 = bad_val,
                b3 = (i + 3) band 255,
                data = <<data/binary, b0, b1, b2, b3>>,
                i += 1
            },
            return data
        .

        lin_rec_multi_op(n: u64): u64 ->
            case n == 0 of
                true -> 7;
                false -> ((n * 3 + 5) bxor (n + 1)) + lin_rec_multi_op(n - 1)
            end
        .
    "#,
    );

    // 1. Wide 1<<30 guard tier: invariant `seed = 20_000_000` (> 1<<24) stays exact and traps on overflow.
    for n in [0u64, 1, 4, 7, 8, 9, 32, 65] {
        assert_matches_mir(&prog, "wide_guard_sum", &[Value::U64(n), Value::U64(20_000_000)]);
    }
    let mir_ovf = prog.run_with_engine("wide_guard_sum", &[Value::U64(16), Value::U64(u64::MAX)], Options::default(), Engine::Mir);
    let jit_ovf = prog.run_with_engine("wide_guard_sum", &[Value::U64(16), Value::U64(u64::MAX)], Options::default(), Engine::CraneliftJit);
    assert_eq!(jit_ovf.error, mir_ovf.error);
    assert!(jit_ovf.error.is_some());

    // 2. Cubic 1<<20 guard tier: matches MIR and preserves overflow traps.
    for n in [0u64, 1, 4, 5, 16, 25] {
        assert_matches_mir(&prog, "cubic_guard_sum", &[Value::U64(n), Value::U64(3)]);
    }
    let mir_covf = prog.run_with_engine("cubic_guard_sum", &[Value::U64(8), Value::U64(1u64 << 22)], Options::default(), Engine::Mir);
    let jit_covf = prog.run_with_engine("cubic_guard_sum", &[Value::U64(8), Value::U64(1u64 << 22)], Options::default(), Engine::CraneliftJit);
    assert_eq!(jit_covf.error, mir_covf.error);
    assert!(jit_covf.error.is_some());

    // 3. Multi-byte BinaryPushLoop (4 bytes/iter across multiple realloc boundaries + >255 fault).
    for n in [0u64, 1, 3, 4, 5, 15, 16, 17, 64, 100] {
        assert_matches_mir(&prog, "chunk4_append", &[Value::U64(n), Value::U64(20_000_000)]);
    }
    assert_matches_mir(&prog, "chunk4_invalid_byte", &[Value::U64(10), Value::U64(42)]);
    let mir_bad = prog.run_with_engine("chunk4_invalid_byte", &[Value::U64(10), Value::U64(256)], Options::default(), Engine::Mir);
    let jit_bad = prog.run_with_engine("chunk4_invalid_byte", &[Value::U64(10), Value::U64(256)], Options::default(), Engine::CraneliftJit);
    assert!(matches!(mir_bad.error, Some(Error::InvalidValue(_))), "{:?}", mir_bad.error);
    assert!(matches!(jit_bad.error, Some(Error::InvalidValue(_))), "{:?}", jit_bad.error);

    // 4. Dynamic linear_recursion max_fast_n with multi-op term (cost0 > 1).
    for n in [0u64, 1, 2, 4, 5, 15, 16, 33] {
        assert_matches_mir(&prog, "lin_rec_multi_op", &[Value::U64(n)]);
    }
}

#[test]
fn packed_call_select_and_text_concat_loop_unroll_parity() {
    let prog = build_program(
        r#"
        make_pkt(word: u64): Binary ->
            tag = word band 255,
            body: Binary = <<tag, 201, 17>>,
            return <<202, 3, word:16/little, body/binary>>
        .

        dec_pkt(data: Binary): u64 ->
            return case data of
                <<202, length, word:16/little, body:length/binary>> when length == 3 ->
                    word + body[0] * 3 + body[1] * 5 + body[2] * 7;
                _ -> 0
            end
        .

        bin_match_u(n: u64, seed: u64): u64 ->
            first = make_pkt(seed),
            second = make_pkt(seed + 1),
            bad_tag: Binary = <<203, 3, 0, 0, 1, 201, 17>>,
            bad_length: Binary = <<202, 4, 0, 0, 1, 201, 17>>,
            i: u64 = 0,
            total: u64 = 0,
            while i < n {
                value = case (i + seed) band 3 of
                    0 -> dec_pkt(first);
                    1 -> dec_pkt(bad_tag);
                    2 -> dec_pkt(second);
                    _ -> dec_pkt(bad_length)
                end,
                total += value,
                i += 1
            },
            return total
        .

        make_bf_pkt(word24: u64): Binary ->
            tag = word24 band 255,
            body: Binary = <<tag, 201, 17>>,
            return <<13:4, 3:4, word24:24/little, body/binary>>
        .

        dec_bf_pkt(data: Binary): u64 ->
            return case data of
                <<13:4, length:4, word24:24/little, body:length/binary>> when length == 3 ->
                    word24 + body[0] * 3 + body[1] * 5 + body[2] * 7;
                _ -> 0
            end
        .

        bf_match_u(n: u64, seed: u64): u64 ->
            first = make_bf_pkt((seed * 257) band 16777215),
            second = make_bf_pkt(((seed + 1) * 257) band 16777215),
            bad_tag: Binary = <<227, 0, 0, 0, 1, 201, 17>>,
            bad_length: Binary = <<212, 0, 0, 0, 1, 201, 17>>,
            i: u64 = 0,
            total: u64 = 0,
            while i < n {
                value = case (i + seed) band 3 of
                    0 -> dec_bf_pkt(first);
                    1 -> dec_bf_pkt(bad_tag);
                    2 -> dec_bf_pkt(second);
                    _ -> dec_bf_pkt(bad_length)
                end,
                total += value,
                i += 1
            },
            return total
        .

        text_search_u(n: u64, seed: u64): u64 ->
            text: String = "",
            i: u64 = 0,
            while i < n {
                if (i + seed) % 7 == 0 -> begin text = string:concat(text, "xyz:tag!") end;
                    _ -> begin text = string:concat(text, "abc|def,") end end,
                i += 1
            },
            at: u64 = case string:find(text, "tag!") of Some(index) -> index + 1; None -> 0 end,
            missing: bool = string:contains(text, "missing"),
            miss: u64 = if missing -> 1000000; _ -> 0 end,
            return len(text) * 131 + at + miss
        .

        text_short_lit_u(n: u64, seed: u64): u64 ->
            text: String = "",
            i: u64 = 0,
            while i < n {
                if (i + seed) % 5 == 0 -> begin text = string:concat(text, "hi!12") end;
                    _ -> begin text = string:concat(text, "ab_cd") end end,
                i += 1
            },
            at: u64 = case string:find(text, "hi!12") of Some(index) -> index + 1; None -> 0 end,
            return len(text) * 17 + at
        .

        text_const_lit_u(n: u64): u64 ->
            text: String = "",
            i: u64 = 0,
            while i < n {
                text = string:concat(text, "cel!"),
                i += 1
            },
            return len(text)
        .

        text_cow_alias_u(n: u64, seed: u64): u64 ->
            text: String = string:concat("pre_", "fix!"),
            saved: String = text,
            i: u64 = 0,
            while i < n {
                if (i + seed) % 6 != 0 -> begin text = string:concat(text, "12345678") end;
                    _ -> begin text = string:concat(text, "abcdefgh") end end,
                i += 1
            },
            at: u64 = case string:find(text, "abcdefgh") of Some(index) -> index + 1; None -> 0 end,
            return len(saved) * 10000 + len(text) * 13 + at
        .

        text_mutable_oom_u(n: u64): u64 ->
            text: String = string:concat("start_", "buf"),
            i: u64 = 0,
            while i < n {
                text = string:concat(text, "12345678"),
                i += 1
            },
            return len(text)
        .

        bad_slice_leaf(data: Binary): u64 ->
            if len(data) < 4 -> begin return 0 end end,
            k: u64 = data[0],
            sub: Binary = binary_slice(data, 4, 4 + k),
            return len(sub)
        .

        bad_slice_u(n: u64, seed: u64): u64 ->
            ok_pkt: Binary = <<2, 0, 0, 0, 1, 2, 3>>,
            bad_pkt: Binary = <<10, 0, 0, 0, 1, 2, 3>>,
            i: u64 = 0,
            total: u64 = 0,
            while i < n {
                v = case (i + seed) band 1 of
                    0 -> bad_slice_leaf(ok_pkt);
                    _ -> bad_slice_leaf(bad_pkt)
                end,
                total += v,
                i += 1
            },
            return total
        .
    "#,
    );

    // 1. PackedCallSelect 4x unroll parity + fuel linearity + overflow trap preservation.
    for n in [0u64, 1, 2, 3, 4, 5, 7, 8, 9, 16, 33, 65] {
        for seed in [0u64, 7, 42] {
            assert_matches_mir(&prog, "bin_match_u", &[Value::U64(n), Value::U64(seed)]);
            assert_matches_mir(&prog, "bf_match_u", &[Value::U64(n), Value::U64(seed)]);
        }
    }
    for fname in ["bin_match_u", "bf_match_u"] {
        let fuel_of = |n: u64| {
            let r = prog.run_with_engine(fname, &[Value::U64(n), Value::U64(7)], Options::default(), Engine::CraneliftJit);
            assert!(r.error.is_none());
            r.stats.fuel_used
        };
        let f1 = fuel_of(1);
        let step = fuel_of(2) - f1;
        assert!(step > 0);
        for n in [3u64, 4, 5, 8, 9, 16, 17] {
            assert_eq!(fuel_of(n), f1 + (n - 1) * step, "{fname} 4x vs 1x fuel_used mismatch at n={n}");
        }
    }
    let mir_bo = prog.run_with_engine("bin_match_u", &[Value::U64(16), Value::U64(u64::MAX)], Options::default(), Engine::Mir);
    let jit_bo = prog.run_with_engine("bin_match_u", &[Value::U64(16), Value::U64(u64::MAX)], Options::default(), Engine::CraneliftJit);
    assert_eq!(jit_bo.error, mir_bo.error);
    assert!(jit_bo.error.is_some());

    // Unguarded dynamic Op::Slice in a packed leaf must trap identically to MIR.
    let mir_bs = prog.run_with_engine("bad_slice_u", &[Value::U64(8), Value::U64(0)], Options::default(), Engine::Mir);
    let jit_bs = prog.run_with_engine("bad_slice_u", &[Value::U64(8), Value::U64(0)], Options::default(), Engine::CraneliftJit);
    assert!(matches!(mir_bs.error, Some(Error::InvalidValue(_))), "expected MIR InvalidValue, got {:?}", mir_bs.error);
    assert!(matches!(jit_bs.error, Some(Error::InvalidValue(_))), "expected JIT InvalidValue, got {:?}", jit_bs.error);

    // 2. TextConcatLoop 4x unroll parity across reallocs, short (<8B) literals, CoW aliasing, even divisors, fuel linearity, OOM & overflow.
    for n in [0u64, 1, 2, 3, 4, 5, 7, 8, 9, 16, 33, 65, 130] {
        for seed in [0u64, 7] {
            assert_matches_mir(&prog, "text_search_u", &[Value::U64(n), Value::U64(seed)]);
            assert_matches_mir(&prog, "text_short_lit_u", &[Value::U64(n), Value::U64(seed)]);
            assert_matches_mir(&prog, "text_cow_alias_u", &[Value::U64(n), Value::U64(seed)]);
        }
        assert_matches_mir(&prog, "text_const_lit_u", &[Value::U64(n)]);
    }
    let fuel_ts = |n: u64| {
        let r = prog.run_with_engine("text_search_u", &[Value::U64(n), Value::U64(7)], Options::default(), Engine::CraneliftJit);
        assert!(r.error.is_none());
        r.stats.fuel_used
    };
    let tf1 = fuel_ts(1);
    let tstep = fuel_ts(2) - tf1;
    assert!(tstep > 0);
    for n in [3u64, 4, 5, 8, 9, 16, 33] {
        assert_eq!(fuel_ts(n), tf1 + (n - 1) * tstep, "text_search_u fuel_used mismatch at n={n}");
    }
    let tight_mem = Options { max_memory_bytes: 512, ..Options::default() };
    let jit_oom = prog.run_with_engine("text_search_u", &[Value::U64(200), Value::U64(7)], tight_mem.clone(), Engine::CraneliftJit);
    assert_eq!(jit_oom.error, Some(Error::MemoryExceeded));
    // Mutable heap text entering TextConcatLoop under explicit memory limit must succeed when under budget and OOM cleanly when over.
    let jit_mut_ok = prog.run_with_engine("text_mutable_oom_u", &[Value::U64(8)], Options { max_memory_bytes: 4096, ..Options::default() }, Engine::CraneliftJit);
    let mir_mut_ok = prog.run_with_engine("text_mutable_oom_u", &[Value::U64(8)], Options::default(), Engine::Mir);
    assert!(jit_mut_ok.error.is_none());
    assert_eq!(jit_mut_ok.reply, mir_mut_ok.reply);
    let jit_mut_oom = prog.run_with_engine("text_mutable_oom_u", &[Value::U64(200)], tight_mem, Engine::CraneliftJit);
    assert_eq!(jit_mut_oom.error, Some(Error::MemoryExceeded));
    let mir_to = prog.run_with_engine("text_search_u", &[Value::U64(16), Value::U64(u64::MAX)], Options::default(), Engine::Mir);
    let jit_to = prog.run_with_engine("text_search_u", &[Value::U64(16), Value::U64(u64::MAX)], Options::default(), Engine::CraneliftJit);
    assert_eq!(jit_to.error, mir_to.error);
    assert!(jit_to.error.is_some());
}




