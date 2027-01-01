use cel_eval::{evaluate, evaluate_with_runtime, Mode, Options, Runtime};
use celc_mir::sum_layout::Value;

#[test]
fn cross_actor_multi_container_term_clone_plan_and_field_try_hoist() {
    // Reproduces the exact multi-container ClonePlan alignment & struct-field `?` hoist
    // scenario uncovered while building e-asi/eCas:
    // - Actor state holds BOTH `Map<String, Map<String, Term>>` and `Vec<String>`
    // - Handler receives `Vec<DirtyUpdateItem>` (2+ rows with `Map<String, Term>`) across turns
    // - Handler clones & mutates `Map<String, Term>` via `maps:put` without `E_INVALID_VALUE`
    // - Struct literal reads disjoint fields `u.key`, `check_row(u.row)?`, `u.dirty_fields`
    let src = r#"
module cross_actor_term_clone_gate.
import std.maps.
import std.term.
import std.vec.

type RowMap = Map<String, Term>.

struct DirtyUpdateItem {
    key: String,
    row: RowMap,
    dirty_mask: u64,
    dirty_fields: Vec<String>
}

struct CheckedItem {
    key: String,
    ok: bool,
    dirty_mask: u64,
    dirty_fields: Vec<String>
}

check_row_nonempty(r: RowMap): Result<bool, String> ->
    if len(r) == 0 -> return Err("empty_row") end,
    Ok(true).

make_row(id: String, gold: i64): RowMap ->
    m: RowMap = maps:new(),
    maps:put(m, "id", term:str(id)),
    maps:put(m, "gold", term:int(gold)),
    m.

actor MemDbActor {
    state {
        tables: Map<String, Map<String, RowMap>> = maps:new(),
        last_updated_fields: Vec<String> = vec:new()
    }

    BatchInsert(table_name: String, rows: Vec<{String, RowMap}>): Result<u64, String> ->
        tabs = clone(state.tables),
        tmap: Map<String, RowMap> = case maps:get(clone(tabs), clone(table_name)) of
            Some(m) -> m;
            None -> maps:new()
        end,
        i: u64 = 0,
        n = len(rows),
        while i < n {
            {k, r} = clone(rows[i]),
            maps:put(tmap, k, r),
            i += 1
        },
        maps:put(tabs, table_name, tmap),
        state.tables = tabs,
        Ok(n).

    BatchUpdate(table_name: String, updates: Vec<DirtyUpdateItem>): Result<u64, String> ->
        nu = len(updates),
        checked: Vec<CheckedItem> = vec:new(),
        ci: u64 = 0,
        while ci < nu {
            u = clone(updates[ci]),
            // Disjoint field projections across a `?` expression inside an Actor handler:
            vec:push(checked, CheckedItem {
                key: u.key,
                ok: check_row_nonempty(u.row)?,
                dirty_mask: u.dirty_mask,
                dirty_fields: u.dirty_fields
            }),
            ci += 1
        },
        tabs = clone(state.tables),
        tmap: Map<String, RowMap> = case maps:get(clone(tabs), clone(table_name)) of
            Some(m) -> m;
            None -> maps:new()
        end,
        i: u64 = 0,
        while i < nu {
            item = clone(updates[i]),
            state.last_updated_fields = clone(item.dirty_fields),
            case maps:get(clone(tmap), clone(item.key)) of
                None -> maps:put(tmap, item.key, item.row);
                Some(existing) -> begin
                    merged = existing,
                    nf = len(clone(item.dirty_fields)),
                    fi: u64 = 0,
                    while fi < nf {
                        col = clone(item.dirty_fields[fi]),
                        case maps:get(clone(item.row), clone(col)) of
                            Some(val) -> maps:put(merged, col, val);
                            None -> {}
                        end,
                        fi += 1
                    },
                    maps:put(tmap, item.key, merged)
                end
            end,
            i += 1
        },
        maps:put(tabs, table_name, tmap),
        state.tables = tabs,
        Ok(len(checked)).

    ReadGold(table_name: String, key: String): i64 ->
        case maps:get(clone(state.tables), table_name) of
            None -> -1;
            Some(tmap) -> begin
                case maps:get(tmap, key) of
                    None -> -1;
                    Some(rm) -> begin
                        case maps:get(rm, "gold") of
                            Some(t) -> term:as_int(t) ?? -1;
                            None -> -1
                        end
                    end
                end
            end
        end.
}

run_gate(): Result<bool, String> ->
    db = spawn(MemDbActor),
    defer { stop(db, MemDbActor) },
    _ = call(clone(db), MemDbActor::BatchInsert("acct", vec:from([
        {"a1", make_row("a1", 1000)},
        {"a2", make_row("a2", 200)}
    ])))?,
    upds = vec:from([
        DirtyUpdateItem { key: "a1", row: make_row("a1", 700), dirty_mask: 2, dirty_fields: vec:from(["gold"]) },
        DirtyUpdateItem { key: "a2", row: make_row("a2", 500), dirty_mask: 2, dirty_fields: vec:from(["gold"]) }
    ]),
    cnt = call(clone(db), MemDbActor::BatchUpdate("acct", upds))?,
    g1 = call(clone(db), MemDbActor::ReadGold("acct", "a1")),
    g2 = call(clone(db), MemDbActor::ReadGold("acct", "a2")),
    Ok(cnt == 2 andalso g1 == 700 andalso g2 == 500).

main(): bool ->
    case run_gate() of
        Ok(v) -> v;
        Err(_) -> false
    end.
"#;

    let exec = evaluate_with_runtime(src, Mode::Program, Options::default(), Runtime::default())
        .unwrap_or_else(|errs| panic!("cross_actor_term_clone_gate failed: {errs:?}"));
    assert_eq!(exec.outcome.error, None, "runtime error: {:?}", exec.outcome);
    assert_eq!(exec.outcome.reply, Some(Value::Bool(true)));
}

#[test]
fn async_try_generic_empty_vec_arg_and_nested_vec_from_inference() {
    // Verifies `celc-async-mir` propagates callee parameter types into hoisted `__cel_async_aarg_*`
    // temporaries when bare `vec:new()` or `vec:from([{"SQL", vec:new()}])` is passed directly
    // to an async/Actor `?`-suffixed call.
    let src = r#"
module async_generic_arg_gate.
import std.vec.

enum SqlParam {
    Int(i64),
    Text(String)
}

actor SqlWorker {
    state {
        calls: u64 = 0
    }

    Query(table: String, conds: Vec<String>, limit: u64): Result<u64, String> ->
        state.calls += 1,
        Ok(len(conds) + limit + len(table)).

    ExecTx(stmts: Vec<{String, Vec<SqlParam>}>): Result<u64, String> ->
        state.calls += 1,
        Ok(len(stmts)).
}

run_queries(): Result<bool, String> ->
    w = spawn(SqlWorker),
    defer { stop(w, SqlWorker) },
    r1 = call(clone(w), SqlWorker::Query("players", vec:new(), 10))?,
    r2 = call(clone(w), SqlWorker::ExecTx(vec:from([
        {"UPDATE players SET gold = 0", vec:new()},
        {"DELETE FROM temp", vec:new()}
    ])))?,
    r3 = call(clone(w), SqlWorker::ExecTx(vec:from([
        {"UPDATE players SET gold = 500", vec:new()},
        {"INSERT INTO players VALUES (?)", vec:from([SqlParam::Int(42)])}
    ])))?,
    Ok(r1 == 17 andalso r2 == 2 andalso r3 == 2).

main(): bool ->
    case run_queries() of
        Ok(v) -> v;
        Err(_) -> false
    end.
"#;

    let exec = evaluate_with_runtime(src, Mode::Program, Options::default(), Runtime::default())
        .unwrap_or_else(|errs| panic!("async_generic_arg_gate failed: {errs:?}"));
    assert_eq!(exec.outcome.error, None, "runtime error: {:?}", exec.outcome);
    assert_eq!(exec.outcome.reply, Some(Value::Bool(true)));
}

#[test]
fn wide_zero_padding_bit_syntax_and_direct_vec_index_assignment() {
    let src = r#"
module wide_zero_and_vec_set_gate.
import std.vec.

main(): bool ->
    // 1. Wide zero-padding bit-syntax segments (> 64 bits, e.g. MySQL HandshakeV10 10B & 23B zero blocks)
    pkt = <<10:8, 0:80, 45:8, 0:184, 255:8>>,
    if len(pkt) != 36 -> return false end,
    if pkt[0] != 10 orelse pkt[11] != 45 orelse pkt[35] != 255 -> return false end,
    zi: u64 = 1,
    while zi <= 10 {
        if pkt[zi] != 0 -> return false end,
        zi += 1
    },
    zj: u64 = 12,
    while zj <= 34 {
        if pkt[zj] != 0 -> return false end,
        zj += 1
    },

    // 2. Direct in-place Vec index assignment `arr[j] = prev` (insertion sort)
    arr: Vec<u64> = vec:from([42, 7, 19, 3, 25]),
    n = len(arr),
    si: u64 = 1,
    while si < n {
        cur = arr[si],
        sj = si,
        shifting = true,
        while sj > 0 andalso shifting {
            prev = arr[sj - 1],
            if prev > cur ->
                arr[sj] = prev,
                sj -= 1;
            _ ->
                shifting = false
            end
        },
        arr[sj] = cur,
        si += 1
    },
    arr[0] == 3 andalso arr[1] == 7 andalso arr[2] == 19 andalso arr[3] == 25 andalso arr[4] == 42.
"#;

    let exec = evaluate(src, Mode::Program, Options::default())
        .unwrap_or_else(|errs| panic!("wide_zero_and_vec_set_gate failed: {errs:?}"));
    assert_eq!(exec.outcome.error, None, "runtime error: {:?}", exec.outcome);
    assert_eq!(exec.outcome.reply, Some(Value::Bool(true)));

    // Non-zero integer segments > 64 bits must still be rejected cleanly
    let bad_nonzero = "module bad_wide. main(): Binary -> <<1:80>>.";
    let err = evaluate(bad_nonzero, Mode::Program, Options::default())
        .err().expect("non-zero >64-bit integer segment must fail");
    assert!(
        err.iter().any(|d| d.message.contains("1..=64 bits")),
        "unexpected error diagnostics: {err:?}"
    );
}

#[test]
fn slim_state_actor_retains_uncloned_string_message_in_state_vec() {
    // Regression gate for `SlimState` / `run_flat_batch` borrowed text lifetime & vec length sync:
    // Pushing a `String` message parameter directly (`vec:push(v, sql)` without `clone(sql)`)
    // into an Actor state `Vec<String>` across `send` and `call` turns must materialize owned
    // strings and preserve every message across turns.
    let src = r#"
module slim_state_string_vec_gate.
import std.vec.

actor SqlRecorder {
    state {
        sqls: Vec<String> = vec:new()
    }

    PushSend(sql: String) ->
        v = clone(state.sqls),
        vec:push(v, sql),
        state.sqls = v.

    PushCall(sql: String): bool ->
        v = clone(state.sqls),
        vec:push(v, sql),
        state.sqls = v,
        true.

    All(): Vec<String> ->
        clone(state.sqls).
}

main(): bool ->
    rec = spawn(SqlRecorder),
    defer { stop(rec, SqlRecorder) },
    send(clone(rec), SqlRecorder::PushSend("SELECT id FROM bag")),
    _ = call(clone(rec), SqlRecorder::PushCall("UPDATE bag SET gold = $1 WHERE id = $2")),
    _ = call(clone(rec), SqlRecorder::PushCall("INSERT INTO bag VALUES ($1, $2)")),
    all = call(clone(rec), SqlRecorder::All()),
    if len(clone(all)) != 3 -> return false end,
    clone(all[0]) == "SELECT id FROM bag"
        andalso clone(all[1]) == "UPDATE bag SET gold = $1 WHERE id = $2"
        andalso clone(all[2]) == "INSERT INTO bag VALUES ($1, $2)".
"#;

    let exec = evaluate_with_runtime(src, Mode::Program, Options::default(), Runtime::default())
        .unwrap_or_else(|errs| panic!("slim_state_string_vec_gate failed: {errs:?}"));
    assert_eq!(exec.outcome.error, None, "runtime error: {:?}", exec.outcome);
    assert_eq!(exec.outcome.reply, Some(Value::Bool(true)));
}

#[test]
fn binary_inline_write_cap_fusion_and_readonly_const_hoist_parity() {
    // End-to-end correctness & CoW isolation gate for:
    // 1. Read-only `Op::Const(Bytes)` static view projection & prologue handle hoisting inside loops;
    // 2. `CowBinary::Inline` (`binary_caps = 38`) inline Cranelift `istore` appends, clone/elided-clone
    //    CoW isolation, `Vec<Binary>` clone + `vec:remove` CoW isolation, slice isolation, and >38B spill;
    // 3. Fused `PendingBinary + const_bytes` (`jit_binary_from_u64_concat_const`) both in ephemeral
    //    loop-scratch mode and when escaping into a `Vec<Binary>` without aliasing!
    let src = r#"
module binary_jit_hotpath_gate.
import std.binary.
import std.vec.

check_cow_and_spill(seed: u64): bool ->
    // 1. Fused PendingBinary(4B) + const(15B) = 19B Inline, cloned before trailing append
    base = <<seed:32/little, 0:120>>,
    snap = clone(base),
    ext = <<base/binary, 250:8, (seed + 1):32/little>>,
    if len(snap) != 19 orelse len(ext) != 24 -> return false end,
    if snap[0] != (seed band 255) orelse snap[18] != 0 -> return false end,
    if ext[19] != 250 orelse ext[20] != ((seed + 1) band 255) -> return false end,

    // 2. Spill across INLINE_BIN_CAP (38B): 35B -> 43B
    b35 = <<seed:32/little, 0:248>>,
    b35_copy = clone(b35),
    b43 = <<b35/binary, (seed + 9):64/big>>,
    if len(b35_copy) != 35 orelse len(b43) != 43 -> return false end,
    if b43[42] != ((seed + 9) band 255) -> return false end,

    // 3. Vec<Binary> clone + vec:remove + trailing append CoW isolation
    vb: Vec<Binary> = vec:new(),
    vec:push(vb, <<seed:32/little, 7:8>>),
    vb_snap = clone(vb),
    removed = vec:remove(vb, 0),
    mutated = <<removed/binary, 99:8, 100:8>>,
    orig_item = clone(vb_snap[0]),
    if len(clone(orig_item)) != 5 orelse len(mutated) != 7 -> return false end,
    if mutated[5] != 99 orelse mutated[6] != 100 -> return false end,
    true.

main(): bool ->
    if not check_cow_and_spill(77) -> return false end,

    // 4. Read-only Const(Bytes) Len/Index elision + prologue-hoisted Concat/StartsWith handle inside loop
    i: u64 = 0,
    acc_ro: u64 = 0,
    while i < 500 {
        c1 = <<10:8, 0:80, 45:8, 0:184>>,
        c2 = <<9:8, 0:72, 88:8>>,
        acc_ro += len(c1) + c1[0] + c1[11],
        if binary:starts_with(clone(c2), <<9:8, 0:72>>) ->
            joined = <<i:16/big, c2/binary>>,
            acc_ro += len(joined) + joined[12]
        end,
        i += 1
    },
    // Per iter: (35 + 10 + 45) + (13 + 88) = 90 + 101 = 191 -> * 500 = 95500
    if acc_ro != 95500 -> return false end,

    // 5. Ephemeral scratch binary loop vs escaping Vec<Binary> loop
    j: u64 = 0,
    acc_eph: u64 = 0,
    saved: Vec<Binary> = vec:new(),
    while j < 64 {
        eph = <<j:32/little, 0:184, (j + 3):32/little>>,
        acc_eph += len(eph) + eph[0] + eph[27],
        esc = <<j:32/little, 0:184, (j + 100):32/little>>,
        vec:push(saved, esc),
        j += 1
    },
    if len(clone(saved)) != 64 -> return false end,
    k: u64 = 0,
    while k < 64 {
        item = clone(saved[k]),
        if len(clone(item)) != 31 orelse item[0] != k orelse item[27] != (k + 100) ->
            return false
        end,
        k += 1
    },
    acc_eph == 6208.
"#;

    let exec = evaluate_with_runtime(src, Mode::Program, Options::default(), Runtime::default())
        .unwrap_or_else(|errs| panic!("binary_jit_hotpath_gate failed: {errs:?}"));
    assert_eq!(exec.outcome.error, None, "runtime error: {:?}", exec.outcome);
    assert_eq!(exec.outcome.reply, Some(Value::Bool(true)));
}
