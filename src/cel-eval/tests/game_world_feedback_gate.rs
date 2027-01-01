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
