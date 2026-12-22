//! 内置所有权专项测试（S0-01 + S1-01~05）：
//! 编译期移动/部分移动/借用/跨挂起、运行时值语义、写时复制（CoW）与白盒零复制、
//! Actor 大消息/已停目标/状态快照/崩溃释放、Owned/Heap 精确回收与容量复用、
//! 以及多 Worker / 并发 / 双后端（Cranelift JIT vs MIR）一致性混合场景。
//!
//! 约定：
//! - 每个 `#[test]` 是一个独立的语义契约，失败时输出源码便于定位；
//! - 涉及 `heap_codec::owned_stats()` 的测试进程级串行（`SLAB` 互斥，且建议 `--test-threads=1`）；
//! - 能双后端运行的同步程序同时对比 Cranelift JIT 与 MIR 解释器结果。

use std::sync::Mutex;

use cel_eval::{evaluate, Mode, Options, Outcome};
use celc_mir::heap_codec;
use celc_mir::ordered_map::OrderedMap;
use celc_mir::sum_layout::{SharedBytes, SharedVec, Value as V};

static SLAB: Mutex<()> = Mutex::new(());

fn slab_guard() -> std::sync::MutexGuard<'static, ()> {
    SLAB.lock().unwrap_or_else(|poison| poison.into_inner())
}

fn run(source: &str) -> Outcome {
    let execution = evaluate(source, Mode::Program, Options::default())
        .unwrap_or_else(|errors| panic!("compile failed: {errors:?}\n{source}"));
    assert_eq!(
        execution.outcome.error, None,
        "runtime error: {:?}\n{source}",
        execution.outcome.error
    );
    execution.outcome
}

fn reply_of(source: &str) -> V {
    run(source)
        .reply
        .unwrap_or_else(|| panic!("program returned no reply\n{source}"))
}

fn assert_ok_u64(source: &str, expected: u64) {
    assert_eq!(
        reply_of(source),
        V::Ok(Box::new(V::U64(expected))),
        "unexpected reply\n{source}"
    );
}

fn ownership_codes(source: &str) -> Vec<&'static str> {
    let ast = celc_parser::parse(source)
        .unwrap_or_else(|error| panic!("parse failed: {error:?}\n{source}"));
    celc_ownership::check(&ast)
        .into_iter()
        .map(|diagnostic| diagnostic.code)
        .collect()
}

fn assert_ownership_error(source: &str, expected: &str) {
    let codes = ownership_codes(source);
    assert!(
        codes.contains(&expected),
        "expected ownership diagnostic {expected}, got {codes:?}\n{source}"
    );
}

fn assert_ownership_clean(source: &str) {
    let codes = ownership_codes(source);
    assert!(
        codes.is_empty(),
        "unexpected ownership diagnostics {codes:?}\n{source}"
    );
}

/// 与 `owned_slab.rs` 相同的双后端驱动：先让 JIT 与 MIR 跑同一程序并断言结果一致，
/// 返回 MIR 结果（MIR 走进程级 Owned 单元表，便于统计回收）。
fn run_both_engines(source: &str) -> Outcome {
    let ast = celc_parser::parse(source).unwrap();
    let ast = celc_async_mir::callables::prepare_synchronous(&ast).unwrap();
    let program =
        cel_nested_vm::eval::Program::new(celc_mir::nested::lower(&ast).unwrap()).unwrap();
    let jit = program.run("main", &[], Options::default());
    let reference = program.run_with_engine(
        "main",
        &[],
        Options::default(),
        cel_nested_vm::eval::Engine::Mir,
    );
    assert_eq!(
        jit.reply, reference.reply,
        "JIT and MIR disagreed on the reply\n{source}"
    );
    assert_eq!(
        jit.error, reference.error,
        "JIT and MIR disagreed on the error\n{source}"
    );
    reference
}

// ===========================================================================
// 一、编译期所有权 / 借用检查（移动、部分移动、借用冲突、跨挂起、容器）
// ===========================================================================

#[test]
fn ownership_rejects_double_move_and_use_after_move() {
    for source in [
        r#"fn consume(value: String) {}
           fn main() { value: String = "v"; consume(value); print(value); }"#,
        r#"fn main() { value: String = "v"; first = value; second = value; }"#,
        r#"fn main() { values: Vec<i64> = vec_from([1, 2]); first = values; second = values; }"#,
        r#"fn main() { m: Map<String, i64> = maps:new(); first = m; second = m; }"#,
        r#"fn main() -> Result<u64, String> {
             h: Owned<Vec<u64>> = own_new(vec_new())?;
             a = own_unbox(h)?;
             b = own_unbox(h)?;
             return Ok(len(a) + len(b));
           }"#,
        r#"fn main() -> Result<u64, String> {
             h: Owned<Map<String, i64>> = own_new(maps:new())?;
             a = own_unbox(h)?;
             b = own_unbox(h)?;
             return Ok(0);
           }"#,
    ] {
        assert_ownership_error(source, "UseAfterMove");
    }
}

#[test]
fn ownership_tracks_loop_backedges_and_branch_reinitialization() {
    assert_ownership_error(
        r#"fn consume(value: String) {}
           fn main() {
             value: String = "hello";
             i: i64 = 0;
             while i < 4 { consume(value); i += 1; }
           }"#,
        "UseAfterMove",
    );
    assert_ownership_clean(
        r#"fn consume(value: String) {}
           fn main(flag: bool) {
             value: String = "old";
             consume(value);
             if flag -> begin value = "yes"; end; _ -> begin value = "no"; end end
             consume(value);
           }"#,
    );
    // 只有部分分支重新初始化时仍视为可能已移动。
    assert_ownership_error(
        r#"fn consume(value: String) {}
           fn main(flag: bool) {
             value: String = "old";
             consume(value);
             if flag -> begin value = "new"; end end
             consume(value);
           }"#,
        "UseAfterMove",
    );
}

#[test]
fn ownership_for_loop_move_vs_borrow_on_vec() {
    assert_ownership_error(
        r#"fn main() {
             values: Vec<i64> = vec_from([1, 2, 3]);
             for x in move values { print(x); }
             print(values);
           }"#,
        "UseAfterMove",
    );
    assert_ownership_clean(
        r#"fn consume(values: Vec<i64>) {}
           fn main() {
             values: Vec<i64> = vec_from([1, 2, 3]);
             for x in &values { print(x); }
             consume(values);
           }"#,
    );
}

#[test]
fn ownership_rejects_partial_move_then_whole_use_but_allows_sibling_field() {
    assert_ownership_clean(
        r#"fn consume(value: String) {}
           struct Pair { left: String, right: String }
           fn main() {
             pair: Pair = Pair { left: "l", right: "r" };
             consume(pair.left);
             consume(pair.right);
           }"#,
    );
    assert_ownership_error(
        r#"fn consume(value: String) {}
           struct Pair { left: String, right: String }
           fn main() {
             pair: Pair = Pair { left: "l", right: "r" };
             consume(pair.left);
             consume(pair);
           }"#,
        "UseAfterMove",
    );
    assert_ownership_error(
        r#"fn consume(value: String) {}
           struct Inner { text: String }
           struct Outer { inner: Inner, other: String }
           fn main() {
             outer: Outer = Outer { inner: Inner { text: "x" }, other: "y" };
             consume(outer.inner.text);
             consume(outer.inner);
           }"#,
        "UseAfterMove",
    );
    // 移动内层字段后兄弟字段仍可用。
    assert_ownership_clean(
        r#"fn consume(value: String) {}
           struct Inner { text: String, tail: String }
           struct Outer { inner: Inner, other: String }
           fn main() {
             outer: Outer = Outer {
               inner: Inner { text: "x", tail: "z" },
               other: "y",
             };
             consume(outer.inner.text);
             consume(outer.inner.tail);
             consume(outer.other);
           }"#,
    );
}

#[test]
fn ownership_rejects_move_or_replace_while_borrowed() {
    for source in [
        r#"fn main() { value: String = "hello"; r = &value; taken = value; }"#,
        r#"fn main() { value: String = "hello"; r = &value; value = "other"; }"#,
        r#"fn main() { value: String = "hello"; r = &value; value += "other"; }"#,
        r#"fn main() { values: Vec<i64> = vec_from([1, 2]); r = &values[0]; values[0] = 3; }"#,

    ] {
        let codes = ownership_codes(source);
        assert!(
            codes.iter().any(|code| {
                matches!(*code, "MoveWhileBorrowed" | "AssignWhileBorrowed")
            }),
            "expected borrow conflict, got {codes:?}\n{source}"
        );
    }
    assert_ownership_error(
        r#"fn main() { values: Vec<i64> = vec_from([1, 2, 3]); r = &values[..]; taken = values; }"#,
        "BorrowTemporary",
    );
}

#[test]
fn ownership_rejects_dangling_borrow_and_borrow_into_suspend() {
    assert_ownership_error(
        r#"fn main() {
             source: String = "outer";
             r = &source;
             { temporary: String = "short"; r = &temporary; }
             consume(r);
           }"#,
        "EscapingLocalBorrow",
    );
    assert_ownership_error(
        r#"async fn f() {
             text: String = "x";
             await write([&text]);
           }"#,
        "BorrowIntoAwait",
    );
    assert_ownership_error(
        r#"async fn f() {
             values: Vec<i64> = vec_from([1, 2, 3]);
             await write([&values[..]]);
           }"#,
        "BorrowIntoAwait",
    );
    assert_ownership_error(
        r#"async fn f() { await write([state.count]); }"#,
        "ActorStateAcrossSuspend",
    );
}

#[test]
fn ownership_allows_readonly_builtins_and_clone_then_moves() {
    assert_ownership_clean(
        r#"fn main() {
             text: String = "hello";
             print(text);
             n = len(text);
             kind = str_len(text);
             clipped = str_slice(text, 1, 3);
             same = str_eq(text, "hello");
             consume(text);
           }"#,
    );
    assert_ownership_clean(
        r#"fn main() {
             values: Vec<i64> = vec_from([1, 2, 3]);
             copy = clone(values);
             first = values;
             second = copy;
           }"#,
    );
}

#[test]
fn ownership_marks_moved_value_rejected_by_public_evaluate_entry() {
    let source = r#"
        fn consume(value: String) {}
        fn main() -> u64 {
            text: String = "x";
            consume(text);
            return len(text);
        }
    "#;
    let errors = match evaluate(source, Mode::Program, Options::default()) {
        Err(errors) => errors,
        Ok(_) => panic!("use-after-move must be rejected before running"),
    };
    assert!(
        errors.iter().any(|diagnostic| {
            diagnostic.stage == "ownership" || diagnostic.code == "UseAfterMove"
        }),
        "unexpected diagnostics: {errors:?}"
    );
}

// ===========================================================================
// 二、运行时值语义与写时复制（clone 独立、切片视图、大对象、嵌套容器隔离）
// ===========================================================================

#[test]
fn runtime_clone_of_vec_and_map_is_independent_under_mutation() {
    assert_ok_u64(
        r#"
        fn main() -> Result<u64, String> {
            original: Vec<u64> = vec_new();
            vec_push(original, 1);
            vec_push(original, 2);
            copy: Vec<u64> = clone(original);
            vec_push(copy, 3);
            vec_push(original, 4);
            assert(len(original) == 3);
            assert(len(copy) == 3);
            assert(original[0] == 1 andalso original[2] == 4);
            assert(copy[0] == 1 andalso copy[2] == 3);

            m1: Map<String, i64> = maps:new();
            maps:put(m1, "a", 1);
            m2 = clone(m1);
            maps:put(m2, "b", 2);
            m3 = clone(m2);
            _ = maps:remove(m3, "a");
            m4 = clone(m2);
            maps:put(m4, "b", 200);
            assert(maps:size(clone(m1)) == 1);
            assert(maps:get_or(clone(m2), "b", 0) == 2);
            assert(maps:get_or(clone(m3), "a", 99) == 99);
            assert(maps:get_or(clone(m4), "b", 0) == 200);
            assert(maps:get_or(clone(m2), "b", 0) == 2);
            return Ok(1);
        }
        "#,
        1,
    );
}

#[test]
fn runtime_clone_of_nested_struct_and_map_detaches_all_fields() {
    assert_ok_u64(
        r#"
        struct Packet { label: String, items: Vec<u64>, meta: Map<String, i64> }
        fn main() -> Result<u64, String> {
            items: Vec<u64> = vec_new();
            vec_push(items, 7);
            meta: Map<String, i64> = maps:new();
            maps:put(meta, "v", 1);
            original = Packet { label: "first", items: items, meta: meta };
            copy = clone(original);
            vec_push(copy.items, 8);
            maps:put(copy.meta, "v", 99);
            assert(len(original.items) == 1);
            assert(len(copy.items) == 2);
            assert(maps:get_or(clone(original.meta), "v", 0) == 1);
            assert(maps:get_or(clone(copy.meta), "v", 0) == 99);
            assert(str_eq(original.label, "first"));
            assert(str_eq(copy.label, "first"));
            return Ok(1);
        }
        "#,
        1,
    );
}

#[test]
fn runtime_string_clone_concat_and_slice_are_isolated() {
    assert_ok_u64(
        r#"
        fn main() -> Result<u64, String> {
            base: String = "cel-runtime";
            copy: String = clone(base);
            joined = str_concat(copy, "-v2");
            sub = str_slice(base, 0, 3);
            assert(str_eq(base, "cel-runtime"));
            assert(str_eq(joined, "cel-runtime-v2"));
            assert(str_eq(sub, "cel"));
            moved: String = base;
            assert(str_eq(moved, "cel-runtime"));
            return Ok(1);
        }
        "#,
        1,
    );
}

#[test]
fn runtime_vec_slice_view_is_isolated_from_both_sides() {
    let outcome = run(
        r#"
        fn main() -> Result<u64, String> {
            v: Vec<u64> = vec_new();
            vec_push(v, 10);
            vec_push(v, 20);
            vec_push(v, 30);
            vec_push(v, 40);
            window = v[1..3];
            assert(len(window) == 2);
            vec_push(v, 50);
            assert(len(v) == 5 andalso v[4] == 50);
            assert(len(window) == 2 andalso window[0] == 20 andalso window[1] == 30);
            vec_push(window, 99);
            assert(len(window) == 3 andalso window[2] == 99);
            assert(len(v) == 5 andalso v[1] == 20 andalso v[2] == 30);
            return Ok(1);
        }
        "#,
    );
    assert_eq!(outcome.reply, Some(V::Ok(Box::new(V::U64(1)))));
    assert_eq!(
        run_both_engines(
            r#"
            fn main() -> Result<u64, String> {
                v: Vec<u64> = vec_new();
                vec_push(v, 10);
                vec_push(v, 20);
                vec_push(v, 30);
                window = v[1..3];
                vec_push(v, 40);
                vec_push(window, 99);
                return Ok(len(v) * 100 + len(window));
            }
            "#,
        )
        .reply,
        Some(V::Ok(Box::new(V::U64(403))))
    );
}

#[test]
fn runtime_binary_clone_slices_and_large_append_do_not_alias() {
    assert_ok_u64(
        r#"
        fn main() -> Result<u64, String> {
            orig = <<10, 20, 30, 40>>;
            copy = clone(orig);
            binary:push(copy, 50);
            sub = binary_slice(clone(orig), 1, 3);
            binary:push(sub, 99);
            assert(len(orig) == 4 andalso orig[3] == 40);
            assert(len(copy) == 5 andalso copy[4] == 50);
            assert(len(sub) == 3 andalso sub[0] == 20 andalso sub[2] == 99);

            // 64 KiB 大 Binary clone 后双向分块追加隔离（16384 * 4 = 65536 bytes）
            big = <<>>;
            i: u64 = 0;
            while i < 16384 {
                binary:push(big, 65);
                binary:push(big, 66);
                binary:push(big, 67);
                binary:push(big, 68);
                i += 1;
            }
            assert(len(big) == 65536);
            big_copy = clone(big);
            binary:push(big, 1);
            binary:push(big_copy, 2);
            assert(len(big) == 65537 andalso big[65536] == 1);
            assert(len(big_copy) == 65537 andalso big_copy[65536] == 2);
            return Ok(1);
        }
        "#,
        1,
    );
}

#[test]
fn runtime_readonly_borrows_of_strings_and_vecs_do_not_move() {
    assert_ok_u64(
        r#"
        fn main() -> Result<u64, String> {
            text: String = "hello";
            a = len(text);
            b = str_len(text);
            piece = str_slice(text, 1, 4);
            same = str_eq(text, "hello");
            moved: String = text;
            assert(a == 5 andalso b == 5 andalso str_eq(piece, "ell") andalso same andalso str_eq(moved, "hello"));

            xs: Vec<u64> = vec_new();
            vec_push(xs, 1);
            vec_push(xs, 2);
            n = len(xs);
            m = len(xs);
            vec_push(xs, 3);
            assert(n == 2 andalso m == 2 andalso len(xs) == 3);
            return Ok(1);
        }
        "#,
        1,
    );
}

#[test]
fn owned_snapshot_of_vec_and_map_remains_readable_after_original_unbox() {
    assert_ok_u64(
        r#"
        fn main() -> Result<u64, String> {
            v: Vec<u64> = vec_new();
            vec_push(v, 7);
            handle: Owned<Vec<u64>> = own_new(v)?;
            copy: Owned<Vec<u64>> = clone(handle);
            first: Vec<u64> = own_unbox(handle)?;
            vec_push(first, 8);
            second: Vec<u64> = own_unbox(copy)?;
            assert(len(first) == 2 andalso len(second) == 1);
            assert(second[0] == 7);

            m: Map<String, i64> = maps:new();
            maps:put(m, "k", 42);
            mh: Owned<Map<String, i64>> = own_new(m)?;
            mc: Owned<Map<String, i64>> = clone(mh);
            m1: Map<String, i64> = own_unbox(mh)?;
            maps:put(m1, "k", 99);
            m2: Map<String, i64> = own_unbox(mc)?;
            assert(maps:get_or(clone(m1), "k", 0) == 99);
            assert(maps:get_or(clone(m2), "k", 0) == 42);
            return Ok(1);
        }
        "#,
        1,
    );
}

#[test]
fn owned_nested_chain_unboxes_independently() {
    assert_ok_u64(
        r#"
        fn main() -> Result<u64, String> {
            inner: Owned<u64> = own_new(123)?;
            outer: Owned<Owned<u64>> = own_new(inner)?;
            snap: Owned<Owned<u64>> = clone(outer);
            a: Owned<u64> = own_unbox(outer)?;
            b: Owned<u64> = own_unbox(snap)?;
            va = own_unbox(a)?;
            vb = own_unbox(b)?;
            assert(va == 123 andalso vb == 123);
            return Ok(va + vb);
        }
        "#,
        246,
    );
}

#[test]
fn owned_handle_cannot_be_reused_after_unbox_move() {
    let source = r#"
        fn main() -> Result<u64, String> {
            handle: Owned<u64> = own_new(7)?;
            first = own_unbox(handle)?;
            second = own_unbox(handle)?;
            return Ok(first + second);
        }
    "#;
    assert_ownership_error(source, "UseAfterMove");
}

// ===========================================================================
// 三、消息传递：移动、大消息、已停 Actor、克隆快照、状态隔离、崩溃释放
// ===========================================================================

#[test]
fn actor_message_move_keeps_sender_clone_independent() {
    let source = r#"
        actor Echo {
            on Mutate(items: Vec<u64>) -> Result<u64, String> {
                vec_push(items, 99);
                return Ok(len(items));
            }
        }
        actor Root {
            on Start() -> Result<u64, String> {
                w = spawn(Echo);
                payload: Vec<u64> = vec_new();
                vec_push(payload, 1);
                vec_push(payload, 2);
                snapshot: Vec<u64> = clone(payload);
                n = call(w, Echo::Mutate(payload))?;
                vec_push(snapshot, 7);
                stop(w, Echo);
                assert(n == 3);
                assert(len(snapshot) == 3 andalso snapshot[2] == 7);
                return Ok(n * 100 + len(snapshot));
            }
        }
    "#;
    let mut session = cel_eval::resident::Plan::compile(source, "Root", Default::default())
        .unwrap()
        .start()
        .unwrap();
    let outcome = session.request("Start()").unwrap().outcome;
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.reply, Some(V::Ok(Box::new(V::U64(303)))));
    session.shutdown();
}

#[test]
fn actor_large_message_crossing_flat_msg_limits_preserves_fidelity_and_isolation() {
    // 构造远超 flat_msg 24 words / 4 texts 阈值的复合消息（含 40 个元素 Vec + 6 个 Text + Binary）
    let source = r#"
        struct Envelope {
            t1: String, t2: String, t3: String, t4: String, t5: String, t6: String,
            nums: Vec<u64>,
            raw: Binary,
        }
        actor Consumer {
            on Inspect(env: Envelope) -> Result<u64, String> {
                vec_push(env.nums, 999);
                binary:push(env.raw, 255);
                assert(str_eq(env.t1, "alpha") andalso str_eq(env.t6, "zeta"));
                return Ok(len(env.nums) * 100 + len(env.raw));
            }
        }
        actor Root {
            on Start() -> Result<u64, String> {
                c = spawn(Consumer);
                nums: Vec<u64> = vec_new();
                i: u64 = 0;
                while i < 40 {
                    vec_push(nums, i);
                    i += 1;
                }
                env = Envelope {
                    t1: "alpha", t2: "beta", t3: "gamma", t4: "delta", t5: "epsilon", t6: "zeta",
                    nums: nums,
                    raw: <<1, 2, 3, 4, 5, 6, 7, 8>>,
                };
                snap = clone(env);
                res = call(c, Consumer::Inspect(env))?;
                stop(c, Consumer);
                assert(res == 4109);
                assert(len(snap.nums) == 40 andalso len(snap.raw) == 8);
                assert(str_eq(snap.t6, "zeta"));
                return Ok(res);
            }
        }
    "#;
    let mut session = cel_eval::resident::Plan::compile(source, "Root", Default::default())
        .unwrap()
        .start()
        .unwrap();
    let outcome = session.request("Start()").unwrap().outcome;
    assert_eq!(outcome.error, None, "large msg failed: {:?}", outcome.error);
    assert_eq!(outcome.reply, Some(V::Ok(Box::new(V::U64(4109)))));
    session.shutdown();
}

#[test]
fn actor_send_to_stopped_actor_preserves_sender_clone_and_reclaims_owned() {
    let _slab = slab_guard();
    let source = r#"
        actor Sink {
            on Take(items: Vec<u64>, cell: Owned<u64>) -> Result<u64, String> {
                return Ok(len(items) + own_unbox(cell)?);
            }
        }
        actor Root {
            on Start() -> Result<u64, String> {
                w = spawn(Sink);
                stop(w, Sink);
                payload: Vec<u64> = vec_new();
                vec_push(payload, 11);
                vec_push(payload, 22);
                snap = clone(payload);
                cell: Owned<u64> = own_new(77)?;
                send(w, Sink::Take(payload, cell));
                assert(len(snap) == 2 andalso snap[0] == 11 andalso snap[1] == 22);
                return Ok(len(snap));
            }
        }
    "#;
    let before = heap_codec::owned_stats();
    let mut session = cel_eval::resident::Plan::compile(source, "Root", Default::default())
        .unwrap()
        .start()
        .unwrap();
    let outcome = session.request("Start()").unwrap().outcome;
    // 向已停 Actor 发送触发契约错误（stale ActorRef），同时发送端持有的 Owned 必须无泄漏回收。
    assert!(
        outcome.error.is_some() || matches!(outcome.reply, Some(V::Err(_))),
        "expected stale ActorRef error, got {:?}",
        outcome
    );
    session.shutdown();
    drop(session);
    let after = heap_codec::owned_stats();
    assert_eq!(
        after.live, before.live,
        "sending Owned to stopped actor leaked cell: before={before:?}, after={after:?}"
    );
}

#[test]
fn actor_state_snapshot_reply_is_independent_after_caller_mutation() {
    let source = r#"
        actor Store {
            state { items: Vec<u64> = vec_new(); }
            on Seed() -> bool {
                vec_push(state.items, 1);
                vec_push(state.items, 2);
                return true;
            }
            on Snapshot() -> Vec<u64> {
                return clone(state.items);
            }
            on Append(x: u64) -> Result<Vec<u64>, String> {
                vec_push(state.items, x);
                return Ok(clone(state.items));
            }
        }
        actor Root {
            on Start() -> Result<u64, String> {
                w = spawn(Store);
                assert(call(w, Store::Seed()));
                first: Vec<u64> = call(w, Store::Snapshot());
                vec_push(first, 999);
                assert(len(first) == 3);
                second: Vec<u64> = call(w, Store::Append(5))?;
                assert(len(second) == 3 andalso second[2] == 5);
                third: Vec<u64> = call(w, Store::Snapshot());
                assert(len(third) == 3 andalso third[2] == 5);
                stop(w, Store);
                return Ok(1);
            }
        }
    "#;
    let mut session = cel_eval::resident::Plan::compile(source, "Root", Default::default())
        .unwrap()
        .start()
        .unwrap();
    let outcome = session.request("Start()").unwrap().outcome;
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.reply, Some(V::Ok(Box::new(V::U64(1)))));
    session.shutdown();
}

#[test]
fn actor_message_rejects_reusing_a_moved_payload() {
    let source = r#"
        actor Sink { on Take(items: Vec<u64>) -> bool { return len(items) > 0; } }
        fn main() -> bool {
            w = spawn(Sink);
            payload: Vec<u64> = vec_from([1, 2]);
            a = send(w, Sink::Take(payload));
            b = send(w, Sink::Take(payload));
            stop(w, Sink);
            return a andalso b;
        }
    "#;
    assert_ownership_error(source, "UseAfterMove");
}

#[test]
fn actor_crash_releases_state_owned_handles_without_leaking() {
    let _slab = slab_guard();
    let source = r#"
        actor Holder {
            state { saved: Option<Owned<u64>> = None; }
            on Put(v: u64) -> Result<u64, String> {
                state.saved = Some(own_new(v)?);
                return Ok(v);
            }
            on Boom() -> Result<u64, String> {
                assert(false);
                return Ok(0);
            }
        }
        actor Root {
            on Start() -> Result<u64, String> {
                w = spawn(Holder);
                a = call(w, Holder::Put(1))?;
                b = call(w, Holder::Put(2))?;
                assert(a == 1 andalso b == 2);
                c = call(w, Holder::Boom());
                assert(case c of Err(_) -> true; _ -> false end);
                stop(w, Holder);
                return Ok(1);
            }
        }
    "#;
    let before = heap_codec::owned_stats();
    let mut session = cel_eval::resident::Plan::compile(source, "Root", Default::default())
        .unwrap()
        .start()
        .unwrap();
    let outcome = session.request("Start()").unwrap().outcome;
    assert!(
        outcome.error.is_some() || matches!(outcome.reply, Some(V::Err(_))),
        "expected propagated trap, got {:?}",
        outcome.reply
    );
    session.shutdown();
    drop(session);
    let after = heap_codec::owned_stats();
    assert_eq!(
        after.live, before.live,
        "actor crash leaked Owned cells: before={before:?}, after={after:?}"
    );
    assert!(
        after.reclaimed >= before.reclaimed + 2,
        "expected both stored cells to be reclaimed: before={before:?}, after={after:?}"
    );
}

// ===========================================================================
// 四、Owned / Heap 槽位回收（精确 delta、容量复用、错误/中断路径）
// ===========================================================================

#[test]
fn owned_clone_unbox_loop_reclaims_every_cell_and_reuses_capacity() {
    let _slab = slab_guard();
    let source = r#"
        fn round(value: u64) -> Result<u64, String> {
            handle: Owned<u64> = own_new(value)?;
            copy: Owned<u64> = clone(handle);
            a = own_unbox(handle)?;
            b = own_unbox(copy)?;
            return Ok(a + b);
        }
        fn main() -> Result<u64, String> {
            total: u64 = 0;
            i: u64 = 0;
            while i < 200 {
                total += round(i)?;
                i += 1;
            }
            return Ok(total);
        }
    "#;
    let before = heap_codec::owned_stats();
    let outcome = run_both_engines(source);
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.reply, Some(V::Ok(Box::new(V::U64(39800)))));
    let after = heap_codec::owned_stats();
    assert_eq!(
        after.live, before.live,
        "Owned cells leaked after loop: before={before:?}, after={after:?}"
    );
    assert_eq!(
        after.allocated - before.allocated,
        after.reclaimed - before.reclaimed,
        "exact allocated/reclaimed delta mismatch: before={before:?}, after={after:?}"
    );
    assert!(after.reclaimed >= before.reclaimed + 200);
    assert!(
        after.capacity <= before.capacity + 64,
        "slab capacity grew instead of reusing slots: before={before:?}, after={after:?}"
    );
}

#[test]
fn owned_cells_reclaim_on_error_trap_and_early_return_paths() {
    let _slab = slab_guard();
    let programs = [
        r#"
        fn main() -> Result<u64, String> {
            a: Owned<u64> = own_new(11)?;
            b: Owned<u64> = own_new(22)?;
            copy: Owned<u64> = clone(a);
            assert(false);
            return Ok(own_unbox(a)? + own_unbox(b)? + own_unbox(copy)?);
        }
        "#,
        r#"
        fn fail() -> Result<u64, String> {
            a: Owned<u64> = own_new(11)?;
            copy: Owned<u64> = clone(a);
            if 1 == 0 -> begin return Ok(own_unbox(a)?); end end
            return Err("boom");
        }
        fn main() -> Result<u64, String> {
            outer: Owned<u64> = own_new(7)?;
            r = fail();
            assert(case r of Err(_) -> true; _ -> false end);
            return Err("stop");
        }
        "#,
        r#"
        fn main() -> Result<u64, String> {
            cell: Owned<u64> = own_new(5)?;
            return Ok(10 / (own_unbox(cell)? - 5));
        }
        "#,
    ];
    for source in programs {
        let before = heap_codec::owned_stats();
        let outcome = run_both_engines(source);
        assert!(
            outcome.error.is_some() || matches!(outcome.reply, Some(V::Err(_))),
            "expected failure path\n{source}"
        );
        let after = heap_codec::owned_stats();
        assert_eq!(
            after.live, before.live,
            "error/trap path leaked cells\n{source}\nbefore={before:?}, after={after:?}"
        );
        assert_eq!(
            after.allocated - before.allocated,
            after.reclaimed - before.reclaimed,
            "exact delta mismatch on failure path\n{source}"
        );
        assert!(after.reclaimed > before.reclaimed, "nothing reclaimed\n{source}");
    }
}

#[test]
fn owned_cells_across_actor_await_and_state_replacement_reclaim() {
    let _slab = slab_guard();
    let source = r#"
        actor Holder {
            state { saved: Option<Owned<u64>> = None; }
            on Slow(v: u64) -> Result<u64, String> {
                cell: Owned<u64> = own_new(v)?;
                copy: Owned<u64> = clone(cell);
                std::time::sleep_ms(5);
                a = own_unbox(cell)?;
                b = own_unbox(copy)?;
                return Ok(a + b);
            }
            on Hold(v: u64) -> Result<u64, String> {
                state.saved = Some(own_new(v)?);
                std::time::sleep_ms(1);
                return Ok(v);
            }
            on Clear() -> bool { state.saved = None; return true; }
            on Expire() -> Result<u64, String> {
                temp: Owned<u64> = own_new(99)?;
                std::time::sleep_ms(1000);
                return own_unbox(temp);
            }
        }
    "#;
    let before = heap_codec::owned_stats();
    let mut session = cel_eval::resident::Plan::compile(
        source,
        "Holder",
        cel_eval::resident::Config {
            request_timeout: std::time::Duration::from_millis(80),
            ..Default::default()
        },
    )
    .unwrap()
    .start()
    .unwrap();
    let slow = session.request("Slow(21)").unwrap().outcome;
    assert_eq!(slow.error, None);
    assert_eq!(slow.reply, Some(V::Ok(Box::new(V::U64(42)))));
    for v in 1..=20u64 {
        let r = session.request(&format!("Hold({v})")).unwrap().outcome;
        assert_eq!(r.error, None);
    }
    let expired = session.request("Expire()").unwrap().outcome;
    assert!(
        expired.error.is_some() || matches!(expired.reply, Some(V::Err(_))),
        "expected deadline/error for suspended handler: {:?}",
        expired.error
    );
    assert_eq!(
        session.request("Clear()").unwrap().outcome.reply,
        Some(V::Bool(true))
    );
    session.shutdown();
    drop(session);
    let after = heap_codec::owned_stats();
    assert_eq!(
        after.live, before.live,
        "resident actor leaked Owned cells: before={before:?}, after={after:?}"
    );
    assert!(
        after.reclaimed > before.reclaimed + 2 + 20,
        "expected all actor Owned cells reclaimed: before={before:?}, after={after:?}"
    );
}

// ===========================================================================
// 五、共享存储（SharedVec / SharedBytes / OrderedMap）白盒零隐式复制断言
// ===========================================================================

#[test]
fn shared_vec_clone_shares_backing_and_detaches_on_write() {
    let mut original = SharedVec::with_capacity(8);
    original.push(V::U64(1));
    original.push(V::U64(2));
    let mut snapshot = original.clone();
    assert!(!original.is_unique());
    assert!(!snapshot.is_unique());
    assert_eq!(original.as_slice().as_ptr(), snapshot.as_slice().as_ptr());
    assert_eq!(original, snapshot);
    snapshot.push(V::U64(3));
    assert_eq!(snapshot.len(), 3);
    assert_eq!(original.len(), 2);
    assert!(original.is_unique());
    assert!(snapshot.is_unique());
    let pointer = original.as_slice().as_ptr();
    original.push(V::U64(4));
    assert_eq!(original.as_slice().as_ptr(), pointer);
}

#[test]
fn shared_bytes_clone_shares_backing_and_detaches_on_write() {
    let mut original = SharedBytes::from_vec(vec![1u8, 2, 3, 4]);
    let snapshot = original.clone();
    assert!(std::sync::Arc::ptr_eq(original.as_arc(), snapshot.as_arc()));
    assert_eq!(original.as_slice(), snapshot.as_slice());
    original.push(5);
    assert_eq!(original.as_slice(), &[1, 2, 3, 4, 5]);
    assert_eq!(snapshot.as_slice(), &[1, 2, 3, 4]);
    assert!(!std::sync::Arc::ptr_eq(original.as_arc(), snapshot.as_arc()));
}

#[test]
fn ordered_map_whitebox_clone_and_persistent_overlay_do_not_duplicate_base() {
    let mut base = OrderedMap::default();
    for i in 0..512i64 {
        base.put(V::Text(format!("k{i}")), V::I64(i));
    }
    assert!(base.is_unique());
    let base_bytes = base.storage_bytes();

    let mut derived = base.clone();
    assert!(!base.is_unique());
    assert!(!derived.is_unique());
    // 只读 clone 不应复制底层表存储
    assert_eq!(derived.storage_bytes(), base_bytes);

    // 跨过 DELTA_CAP=32 持续插入新键 + 墓碑删除，base 快照保持完全独立且无整表克隆
    for i in 0..64i64 {
        derived.put(V::Text(format!("new_{i}")), V::I64(1000 + i));
    }
    for i in 0..16i64 {
        let removed = derived.remove(&V::Text(format!("k{i}")));
        assert_eq!(removed, Some(V::I64(i)));
    }
    assert_eq!(base.len(), 512);
    assert_eq!(derived.len(), 512 + 64 - 16);
    assert_eq!(base.get(&V::Text("k0".into())), Some(&V::I64(0)));
    assert_eq!(derived.get(&V::Text("k0".into())), None);
    assert_eq!(derived.get(&V::Text("new_63".into())), Some(&V::I64(1063)));
    // base 仍被 derived 的持久化 Overlay 共享引用（未触发整表克隆分离）
    assert!(!base.is_unique());
}

// ===========================================================================
// 六、混合场景：Actor 管道、多 Worker、并发调用、双后端一致、异步 Handler
// ===========================================================================

#[test]
fn mixed_actor_pipeline_keeps_snapshots_independent_and_reclaims_cells() {
    let _slab = slab_guard();
    let source = r#"
        actor Sink {
            state { received: Vec<u64> = vec_new(); held: Option<Owned<u64>> = None; }
            on Submit(items: Vec<u64>, cell: Owned<u64>) -> Result<u64, String> {
                i: u64 = 0;
                while i < len(items) {
                    vec_push(state.received, items[i]);
                    i += 1;
                }
                state.held = Some(cell);
                return Ok(len(state.received));
            }
            on Drain() -> Result<Vec<u64>, String> {
                vec_push(state.received, 100);
                return Ok(clone(state.received));
            }
            on ReplaceCell(v: u64) -> Result<u64, String> {
                state.held = Some(own_new(v)?);
                return Ok(v);
            }
        }
        actor Root {
            on Run() -> Result<u64, String> {
                sink = spawn(Sink);
                payload: Vec<u64> = vec_new();
                vec_push(payload, 1);
                vec_push(payload, 2);
                snapshot: Vec<u64> = clone(payload);
                cell: Owned<u64> = own_new(40)?;
                n1 = call(sink, Sink::Submit(payload, cell))?;
                vec_push(snapshot, 3);
                cell2: Owned<u64> = own_new(50)?;
                n2 = call(sink, Sink::Submit(clone(snapshot), cell2))?;
                assert(n1 == 2 andalso n2 == 5);
                first: Vec<u64> = call(sink, Sink::Drain())?;
                vec_push(first, 999);
                assert(len(first) == 7 andalso first[5] == 100);
                second: Vec<u64> = call(sink, Sink::Drain())?;
                assert(len(second) == 7 andalso second[6] == 100);
                assert(call(sink, Sink::ReplaceCell(60))? == 60);
                stop(sink, Sink);
                return Ok(n1 * 1000 + n2);
            }
        }
    "#;
    let before = heap_codec::owned_stats();
    let mut session = cel_eval::resident::Plan::compile(source, "Root", Default::default())
        .unwrap()
        .start()
        .unwrap();
    let outcome = session.request("Run()").unwrap().outcome;
    assert_eq!(outcome.error, None, "mixed pipeline failed: {:?}", outcome.error);
    assert_eq!(outcome.reply, Some(V::Ok(Box::new(V::U64(2005)))));
    session.shutdown();
    drop(session);
    let after = heap_codec::owned_stats();
    assert_eq!(
        after.live, before.live,
        "mixed actor pipeline leaked Owned cells: before={before:?}, after={after:?}"
    );
    assert!(after.reclaimed >= before.reclaimed + 3);
}

#[test]
fn mixed_many_worker_lifecycles_do_not_leak_or_alias_payloads() {
    let _slab = slab_guard();
    let source = r#"
        actor Worker {
            state { data: Vec<u64> = vec_new(); cell: Option<Owned<u64>> = None; }
            on Put(items: Vec<u64>, cell: Owned<u64>) -> Result<u64, String> {
                state.data = items;
                state.cell = Some(cell);
                return Ok(len(state.data));
            }
            on Total() -> Result<u64, String> {
                total: u64 = 0;
                i: u64 = 0;
                while i < len(state.data) {
                    total += state.data[i];
                    i += 1;
                }
                return Ok(total);
            }
        }
        actor Root {
            on Fanout() -> Result<u64, String> {
                base: Vec<u64> = vec_new();
                vec_push(base, 3);
                vec_push(base, 4);
                total: u64 = 0;
                i: u64 = 0;
                while i < 16 {
                    w = spawn(Worker);
                    cell: Owned<u64> = own_new(i)?;
                    n = call(w, Worker::Put(clone(base), cell))?;
                    s = call(w, Worker::Total())?;
                    assert(n == 2 andalso s == 7);
                    stop(w, Worker);
                    total += s;
                    i += 1;
                }
                vec_push(base, 99);
                assert(len(base) == 3 andalso base[2] == 99);
                return Ok(total);
            }
        }
    "#;
    let before = heap_codec::owned_stats();
    let mut session = cel_eval::resident::Plan::compile(source, "Root", Default::default())
        .unwrap()
        .start()
        .unwrap();
    let outcome = session.request("Fanout()").unwrap().outcome;
    assert_eq!(outcome.error, None, "fanout failed: {:?}", outcome.error);
    assert_eq!(outcome.reply, Some(V::Ok(Box::new(V::U64(16 * 7)))));
    session.shutdown();
    drop(session);
    let after = heap_codec::owned_stats();
    assert_eq!(
        after.live, before.live,
        "worker fanout leaked Owned cells: before={before:?}, after={after:?}"
    );
    assert!(
        after.reclaimed >= before.reclaimed + 16,
        "expected 16 worker cells reclaimed: before={before:?}, after={after:?}"
    );
    assert!(
        after.capacity <= before.capacity + 32,
        "worker fanout grew Owned slab instead of reusing: before={before:?}, after={after:?}"
    );
}

#[test]
fn mixed_jit_and_mir_agree_on_ownership_semantics() {
    let source = r#"
        struct Boxed { label: String, values: Vec<u64> }
        fn transform(input: Vec<u64>) -> Result<Vec<u64>, String> {
            snapshot: Vec<u64> = clone(input);
            vec_push(snapshot, 100);
            vec_push(input, 200);
            assert(len(input) == 3 andalso len(snapshot) == 3);
            assert(input[2] == 200 andalso snapshot[2] == 100);
            return Ok(snapshot);
        }
        fn main() -> Result<u64, String> {
            original: Vec<u64> = vec_new();
            vec_push(original, 1);
            vec_push(original, 2);
            out: Vec<u64> = transform(original)?;
            assert(len(out) == 3 andalso out[2] == 100);
            boxed = Boxed { label: "b", values: out };
            copy = clone(boxed);
            vec_push(copy.values, 7);
            assert(len(boxed.values) == 3 andalso len(copy.values) == 4);
            assert(str_eq(boxed.label, "b") andalso str_eq(copy.label, "b"));
            return Ok(len(boxed.values) * 10 + len(copy.values));
        }
    "#;
    let outcome = run_both_engines(source);
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.reply, Some(V::Ok(Box::new(V::U64(34)))));
}

#[test]
fn mixed_async_handler_with_await_preserves_ownership_and_results() {
    let source = r#"
        actor AsyncSink {
            state { stored: Vec<u64> = vec_new(); }
            on Work(data: Vec<u64>) -> Result<u64, String> {
                copy: Vec<u64> = clone(data);
                std::time::sleep_ms(5);
                i: u64 = 0;
                while i < len(copy) {
                    vec_push(state.stored, copy[i]);
                    i += 1;
                }
                vec_push(data, 77);
                assert(len(data) == 3 andalso len(copy) == 2);
                assert(len(state.stored) == 2);
                return Ok(len(state.stored) + len(data));
            }
            on Count() -> Result<u64, String> {
                return Ok(len(state.stored));
            }
        }
        actor Root {
            on Run() -> Result<u64, String> {
                w = spawn(AsyncSink);
                v: Vec<u64> = vec_new();
                vec_push(v, 8);
                vec_push(v, 9);
                n = call(w, AsyncSink::Work(v))?;
                c = call(w, AsyncSink::Count())?;
                stop(w, AsyncSink);
                assert(n == 5 andalso c == 2);
                return Ok(n * 10 + c);
            }
        }
    "#;
    let mut session = cel_eval::resident::Plan::compile(source, "Root", Default::default())
        .unwrap()
        .start()
        .unwrap();
    let outcome = session.request("Run()").unwrap().outcome;
    assert_eq!(outcome.error, None, "async handler failed: {:?}", outcome.error);
    assert_eq!(outcome.reply, Some(V::Ok(Box::new(V::U64(52)))));
    session.shutdown();
}

// ===========================================================================
// 七、S1 补强：for Map 移动/借用、嵌套 Option/Result 部分移动、Heap<T> 生命周期、
//    Owned<Vec/Map> 跨 Actor + Wire 编解码、多线程精确 delta
// ===========================================================================

#[test]
fn ownership_for_loop_move_and_borrow_on_map() {
    // 消费 Map 的 for 循环后继续使用 Map 必须报 UseAfterMove
    assert_ownership_error(
        r#"
        fn main() -> u64 {
            m: Map<String, i64> = maps:new();
            maps:put(m, "a", 1);
            total: u64 = 0;
            for entry in move m {
                total += 1;
            }
            return len(m);
        }
        "#,
        "UseAfterMove",
    );
    // 借用 &m 的 for 循环后仍可继续移动 Map
    assert_ownership_clean(
        r#"
        fn consume(x: Map<String, i64>) -> u64 { return len(x); }
        fn main() -> u64 {
            m: Map<String, i64> = maps:new();
            maps:put(m, "a", 1);
            total: u64 = 0;
            for entry in &m {
                total += 1;
            }
            return total + consume(m);
        }
        "#,
    );
}

#[test]
fn ownership_nested_option_and_result_partial_move() {
    // 移出结构体中的 Option<String> 字段后，整值使用被拒，但兄弟字段仍可用
    assert_ownership_error(
        r#"
        struct Envelope { header: Option<String>, body: String }
        fn take_opt(x: Option<String>) {}
        fn take_env(e: Envelope) {}
        fn main() {
            e = Envelope { header: Some("h"), body: "b" };
            take_opt(e.header);
            take_env(e);
        }
        "#,
        "UseAfterMove",
    );
    assert_ownership_clean(
        r#"
        struct Envelope { header: Option<String>, body: String }
        fn take_opt(x: Option<String>) {}
        fn take_str(s: String) {}
        fn main() {
            e = Envelope { header: Some("h"), body: "b" };
            take_opt(e.header);
            take_str(e.body);
        }
        "#,
    );
    // case 解构移出 Result<String, String> 的 payload 后，原 Result 不可再使用
    assert_ownership_error(
        r#"
        fn consume_str(s: String) {}
        fn consume_res(r: Result<String, String>) {}
        fn main() {
            r: Result<String, String> = Ok("ok");
            case r of
                Ok(s) -> begin consume_str(s); end;
                Err(e) -> begin consume_str(e); end
            end
            consume_res(r);
        }
        "#,
        "UseAfterMove",
    );
    // case 解构仅移出 Ok 分支 payload 时，各自独立分支可正常消费 payload
    assert_ownership_clean(
        r#"
        fn consume_str(s: String) {}
        fn main() {
            r: Result<String, String> = Ok("ok");
            case r of
                Ok(s) -> begin consume_str(s); end;
                Err(e) -> begin consume_str(e); end
            end
        }
        "#,
    );
    // Option<String> case 解构移出 payload 后原 Option 不可再使用
    assert_ownership_error(
        r#"
        fn consume_str(s: String) {}
        fn consume_opt(o: Option<String>) {}
        fn main() {
            o: Option<String> = Some("hello");
            case o of
                Some(s) -> begin consume_str(s); end;
                None -> begin end
            end
            consume_opt(o);
        }
        "#,
        "UseAfterMove",
    );
}

#[test]
fn heap_cells_reclaim_on_error_trap_and_actor_crash() {
    let _slab = slab_guard();
    let programs = [
        // 1. 递归惰性 Heap<Chain> 在早返回 Err 路径自动回收
        r#"
        enum Chain { End, Link(ChainNode) }
        struct ChainNode { value: u64, next: Heap<Chain> }
        fn main() -> Result<u64, String> {
            tail: Heap<Chain> = heap_new(Chain::End)?;
            n1: Heap<Chain> = heap_new(Chain::Link(ChainNode { value: 11, next: tail }))?;
            n2: Heap<Chain> = heap_new(Chain::Link(ChainNode { value: 22, next: n1 }))?;
            return Err("early_heap_err");
        }
        "#,
        // 2. 递归惰性 Heap<Chain> 在除零 trap 路径自动回收
        r#"
        enum Chain { End, Link(ChainNode) }
        struct ChainNode { value: u64, next: Heap<Chain> }
        fn main() -> Result<u64, String> {
            tail: Heap<Chain> = heap_new(Chain::End)?;
            n1: Heap<Chain> = heap_new(Chain::Link(ChainNode { value: 5, next: tail }))?;
            c: Chain = heap_unbox(n1)?;
            return Ok(10 / 0);
        }
        "#,
    ];
    for source in programs {
        let before = heap_codec::owned_stats();
        let outcome = run_both_engines(source);
        assert!(
            outcome.error.is_some() || matches!(outcome.reply, Some(V::Err(_))),
            "expected failure path\n{source}"
        );
        let after = heap_codec::owned_stats();
        assert_eq!(
            after.lazy_live, before.lazy_live,
            "Heap<T> error/trap path leaked cells: before={before:?}, after={after:?}\n{source}"
        );
        assert!(after.lazy_reclaimed > before.lazy_reclaimed, "expected lazy_reclaimed to grow: before={before:?}, after={after:?}");
    }

    // 3. Actor 持 Heap<u64> 状态后崩溃（除零），重启/停止后单元全回收
    let crash_source = r#"
        enum Chain { End, Link(ChainNode) }
        struct ChainNode { value: u64, next: Heap<Chain> }
        actor Fragile {
            state { boxed: Option<Heap<Chain>> = None; }
            on Arm(v: u64) -> Result<u64, String> {
                tail: Heap<Chain> = heap_new(Chain::End)?;
                state.boxed = Some(heap_new(Chain::Link(ChainNode { value: v, next: tail }))?);
                return Ok(v);
            }
            on Boom() -> Result<u64, String> {
                tmp: Heap<Chain> = heap_new(Chain::End)?;
                return Ok(100 / 0);
            }
        }
    "#;
    let before = heap_codec::owned_stats();
    let mut session = cel_eval::resident::Plan::compile(crash_source, "Fragile", Default::default())
        .unwrap()
        .start()
        .unwrap();
    assert_eq!(
        session.request("Arm(123)").unwrap().outcome.reply,
        Some(V::Ok(Box::new(V::U64(123))))
    );
    let boom = session.request("Boom()").unwrap().outcome;
    assert!(boom.error.is_some(), "expected divide-by-zero crash");
    session.shutdown();
    drop(session);
    let after = heap_codec::owned_stats();
    assert_eq!(
        after.lazy_live, before.lazy_live,
        "crashed actor leaked Heap<T> cells: before={before:?}, after={after:?}"
    );
    assert!(after.lazy_reclaimed >= before.lazy_reclaimed + 2, "expected crashed actor lazy_reclaimed >= +2: before={before:?}, after={after:?}");
}

#[test]
fn heap_containing_owned_cross_actor_transfer_reclaims_all_cells() {
    let _slab = slab_guard();
    let source = r#"
        struct Cargo { cell: Owned<u64>, tag: u64 }
        actor Consumer {
            on Unpack(pkg: Heap<Cargo>) -> Result<u64, String> {
                c: Cargo = heap_unbox(pkg)?;
                v: u64 = own_unbox(c.cell)?;
                return Ok(v + c.tag);
            }
        }
        actor Root {
            on Run() -> Result<u64, String> {
                worker = spawn(Consumer);
                inner: Owned<u64> = own_new(400)?;
                pkg: Heap<Cargo> = heap_new(Cargo { cell: inner, tag: 23 })?;
                res: u64 = call(worker, Consumer::Unpack(pkg))?;
                stop(worker, Consumer);
                return Ok(res);
            }
        }
    "#;
    let before = heap_codec::owned_stats();
    let mut session = cel_eval::resident::Plan::compile(source, "Root", Default::default())
        .unwrap()
        .start()
        .unwrap();
    let outcome = session.request("Run()").unwrap().outcome;
    assert_eq!(outcome.error, None, "heap+owned cross-actor failed: {:?}", outcome.error);
    assert_eq!(outcome.reply, Some(V::Ok(Box::new(V::U64(423)))));
    session.shutdown();
    drop(session);
    let after = heap_codec::owned_stats();
    assert_eq!(
        after.live, before.live,
        "Heap<Cargo{{Owned}}> leaked Owned cells: before={before:?}, after={after:?}"
    );
    assert!(
        after.reclaimed >= before.reclaimed + 2,
        "expected Owned+Heap<Cargo> reclaimed >= +2: before={before:?}, after={after:?}"
    );
    assert_eq!(
        after.lazy_live, before.lazy_live,
        "Heap<Cargo{{Owned}}> leaked lazy cells: before={before:?}, after={after:?}"
    );
    assert_eq!(
        after.lazy_reclaimed - before.lazy_reclaimed,
        after.lazy_allocated - before.lazy_allocated,
        "every lazy allocation must be reclaimed: before={before:?}, after={after:?}"
    );
}

#[test]
fn cross_actor_owned_vec_and_map_transfer_and_wire_rejects_corrupt_bytes() {
    let _slab = slab_guard();
    let source = r#"
        actor Receiver {
            on Process(ov: Owned<Vec<u64>>, om: Owned<Map<String, i64>>) -> Result<u64, String> {
                v: Vec<u64> = own_unbox(ov)?;
                m: Map<String, i64> = own_unbox(om)?;
                sum: u64 = v[0] + v[1] + v[2];
                return Ok(sum + len(m));
            }
        }
        actor Sender {
            on Run() -> Result<u64, String> {
                r = spawn(Receiver);
                v: Vec<u64> = vec_new();
                vec_push(v, 10);
                vec_push(v, 20);
                vec_push(v, 30);
                m: Map<String, i64> = maps:new();
                maps:put(m, "k1", 1);
                maps:put(m, "k2", 2);
                ov: Owned<Vec<u64>> = own_new(v)?;
                om: Owned<Map<String, i64>> = own_new(m)?;
                res: u64 = call(r, Receiver::Process(ov, om))?;
                stop(r, Receiver);
                return Ok(res);
            }
        }
    "#;
    let before = heap_codec::owned_stats();
    let mut session = cel_eval::resident::Plan::compile(source, "Sender", Default::default())
        .unwrap()
        .start()
        .unwrap();
    let outcome = session.request("Run()").unwrap().outcome;
    assert_eq!(outcome.error, None, "Owned<Vec/Map> transfer failed: {:?}", outcome.error);
    assert_eq!(outcome.reply, Some(V::Ok(Box::new(V::U64(62)))));
    session.shutdown();
    drop(session);
    let after = heap_codec::owned_stats();
    assert_eq!(after.live, before.live);
    assert!(after.reclaimed >= before.reclaimed + 2);

    // Real Owned<Vec<u64>> and Owned<Map<String, i64>> wire freeze/thaw round-trip via nested_contract
    // plus rejection of raw legacy 8-byte handles and truncated payloads.
    let receiver_plan = cel_eval::resident::Plan::compile(source, "Receiver", Default::default()).unwrap();
    let proc_handler = &receiver_plan.contract().handlers[0];
    let owned_vec_shape = &proc_handler.arguments[0].shape;
    let owned_map_shape = &proc_handler.arguments[1].shape;

    let wire_before = heap_codec::owned_stats();
    let ov_val = run(r#"
        fn main() -> Result<Owned<Vec<u64>>, String> {
            v: Vec<u64> = vec_new();
            vec_push(v, 10);
            vec_push(v, 20);
            vec_push(v, 30);
            return own_new(v);
        }
    "#).reply.unwrap();
    let ov_inner = match ov_val { V::Ok(inner) => *inner, other => panic!("expected Ok(Owned), got {other:?}") };
    let encoded_ov = celc_actor::nested_contract::encode_typed(owned_vec_shape, &ov_inner).unwrap();
    drop(ov_inner);
    let decoded_ov = celc_actor::nested_contract::decode_typed(owned_vec_shape, &encoded_ov).unwrap();
    assert!(
        matches!(&decoded_ov, V::Record(fields) if matches!(fields.as_slice(), [V::Owned(_)])),
        "expected thawed Owned<Vec<u64>> handle record, got {decoded_ov:?}"
    );
    drop(decoded_ov);

    let om_val = run(r#"
        fn main() -> Result<Owned<Map<String, i64>>, String> {
            m: Map<String, i64> = maps:new();
            maps:put(m, "k1", 1);
            maps:put(m, "k2", 2);
            return own_new(m);
        }
    "#).reply.unwrap();
    let om_inner = match om_val { V::Ok(inner) => *inner, other => panic!("expected Ok(Owned), got {other:?}") };
    let encoded_om = celc_actor::nested_contract::encode_typed(owned_map_shape, &om_inner).unwrap();
    drop(om_inner);
    let decoded_om = celc_actor::nested_contract::decode_typed(owned_map_shape, &encoded_om).unwrap();
    assert!(
        matches!(&decoded_om, V::Record(fields) if matches!(fields.as_slice(), [V::Owned(_)])),
        "expected thawed Owned<Map<String, i64>> handle record, got {decoded_om:?}"
    );
    drop(decoded_om);

    let wire_after = heap_codec::owned_stats();
    assert_eq!(wire_after.live, wire_before.live, "wire freeze/thaw leaked Owned cells");

    // Raw legacy bare handle (U64 or 8-byte payload) and truncated wire bytes must be rejected.
    use cel_schema::Value as WireValue;
    assert!(celc_actor::nested_contract::decode_typed(owned_vec_shape, &WireValue::U64(42)).is_err());
    assert!(celc_actor::nested_contract::decode_typed(owned_map_shape, &WireValue::U64(99)).is_err());
    assert!(celc_actor::nested_contract::decode_typed(owned_vec_shape, &WireValue::Bytes(42u64.to_le_bytes().to_vec())).is_err());
    assert!(celc_actor::nested_contract::decode_typed(owned_map_shape, &WireValue::Bytes(99u64.to_le_bytes().to_vec())).is_err());
    if let WireValue::Bytes(raw) = &encoded_ov {
        assert!(celc_actor::nested_contract::decode_typed(owned_vec_shape, &WireValue::Bytes(raw[..raw.len() / 2].to_vec())).is_err());
    }
    if let WireValue::Bytes(raw) = &encoded_om {
        assert!(celc_actor::nested_contract::decode_typed(owned_map_shape, &WireValue::Bytes(raw[..raw.len() / 2].to_vec())).is_err());
    }
}

#[test]
fn concurrent_multithread_owned_alloc_reclaim_exact_delta() {
    let _slab = slab_guard();
    let source = r#"
        fn main() -> Result<u64, String> {
            total: u64 = 0;
            i: u64 = 0;
            while i < 16 {
                c: Owned<u64> = own_new(i + 1)?;
                d: Owned<u64> = clone(c);
                total += own_unbox(c)? + own_unbox(d)?;
                i += 1;
            }
            return Ok(total);
        }
    "#;
    let ast = celc_parser::parse(source).unwrap();
    let ast = celc_async_mir::callables::prepare_synchronous(&ast).unwrap();
    let program = std::sync::Arc::new(
        cel_nested_vm::eval::Program::new(celc_mir::nested::lower(&ast).unwrap()).unwrap(),
    );

    let before = heap_codec::owned_stats();
    let threads: Vec<_> = (0..4)
        .map(|_| {
            let prog = std::sync::Arc::clone(&program);
            std::thread::spawn(move || {
                for _ in 0..8 {
                    let out = prog.run_with_engine(
                        "main",
                        &[],
                        Options::default(),
                        cel_nested_vm::eval::Engine::Mir,
                    );
                    assert_eq!(out.error, None);
                    assert_eq!(out.reply, Some(V::Ok(Box::new(V::U64(272)))));
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    let after = heap_codec::owned_stats();
    assert_eq!(
        after.live, before.live,
        "multithread owned alloc/reclaim leaked cells: before={before:?}, after={after:?}"
    );
    assert_eq!(
        after.allocated - before.allocated,
        after.reclaimed - before.reclaimed,
        "multithread exact allocated/reclaimed delta mismatch: before={before:?}, after={after:?}"
    );
    assert!(after.reclaimed >= before.reclaimed + 4 * 8 * 16);
}
