use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use cel_eval::{evaluate, evaluate_project_with_runtime, Mode, Options, Runtime};
use celc_mir::sum_layout::Value;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempProjectDir(PathBuf);

impl TempProjectDir {
    fn new(tag: &str) -> Self {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "cel_try_c1m_gate_{tag}_{}_{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp project dir");
        Self(dir)
    }
}

impl Drop for TempProjectDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run_c1m(tag: &str, main_source: &str, schedulers: usize) -> cel_eval::Outcome {
    let proj = TempProjectDir::new(tag);
    fs::write(proj.0.join("main.cer"), main_source).expect("write main.cer");
    let opts = Options {
        deadline: Some(Instant::now() + Duration::from_secs(30)),
        ..Default::default()
    };
    let rt = Runtime {
        schedulers,
        max_actors: 16_384,
        io: Some(Default::default()),
        ..Default::default()
    };
    evaluate_project_with_runtime(&proj.0, "main", opts, rt)
        .unwrap_or_else(|e| {
            panic!("C1M gate program `{tag}` failed to compile/run: {e:?}\nsrc:\n{main_source}")
        })
        .outcome
}

#[test]
fn stdlib_defer_and_try_catch_after_contracts_pass() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    for rel in [
        "../../tests/stdlib/try_catch_after_test.cer",
        "../../tests/stdlib/defer_contract_test.cer",
    ] {
        let path = manifest_dir.join(rel);
        let src = fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {rel}: {e}"));
        let exec = evaluate(&src, Mode::Program, Options::default())
            .unwrap_or_else(|e| panic!("{rel} failed: {e:?}"));
        assert_eq!(
            exec.outcome.error, None,
            "{rel} runtime error: {:?}",
            exec.outcome
        );
        assert_eq!(
            exec.outcome.reply,
            Some(Value::Ok(Box::new(Value::Bool(true)))),
            "{rel} unexpected reply: {:?}",
            exec.outcome.reply
        );
        eprintln!("[stdlib] {rel} PASSED");
    }
}

#[test]
fn gate1_gate2_gate5_c1m_exit_self_vs_kill_cow_isolation_and_zero_fallbacks() {
    // Gate 5 static struct-size budgets are enforced at compile time in:
    // - `cel-proc/src/pcb.rs` (`size_of::<ProcessSlot>() == 320`)
    // - `cel-nested-vm/src/cranelift_jit/proc_stackless.rs` (`SlimActorHeap == 120`, `SavedCkptFrame == 128`)
    let out = run_c1m(
        "gate1_gate2_gate5",
        r#"
module main.
export_all.

load_u(c: u64): u64 ->
    case std::atomic::load_u64(c) of Ok(v) -> v; Err(_) -> 0 end.

add_u(c: u64, d: u64): void ->
    _ = std::atomic::fetch_add_u64(c, d).

map_hp_eq(m: Map<String, i64>, expected: i64): bool ->
    case map_get(m, "hp") of
        Some(v) -> v == expected;
        None -> false
    end.

worker_self_kill_caught(me: Pid, log_c: u64): bool ->
    defer add_u(log_c, 100),
    tag: atom = try
        process:exit_self('kill'),
        'bad'
    catch
        'exit':'kill' -> 'caught_self_kill'
    after
        add_u(log_c, 10)
    end,
    me ! tag,
    true.

worker_uncaught_shutdown(log_c: u64): bool ->
    defer add_u(log_c, 7),
    try
        process:exit_self('shutdown'),
        true
    after
        add_u(log_c, 30)
    end.

worker_two_arg_kill_uncatchable(log_c: u64): bool ->
    defer add_u(log_c, 999),
    try
        me3 = self(),
        _ = process:exit(me3, 'kill'),
        true
    catch
        _:_ -> add_u(log_c, 888), false
    after
        add_u(log_c, 777)
    end.

main(): Result<bool, String> ->
    me = self(),
    log_catch_self_kill = std::atomic::new_u64(0)?,
    log_uncaught_exit = std::atomic::new_u64(0)?,
    log_two_arg_kill = std::atomic::new_u64(0)?,

    // 1a. 1-arg `process:exit_self('kill')` IS catchable (`'exit':'kill'`) and runs `after`/`defer`!
    p1 = spawn(fn[me: Pid, log_catch_self_kill: u64]() ->
        _ = worker_self_kill_caught(me, log_catch_self_kill)
    end),
    _ = p1,
    p1_tag: atom = receive
        t: atom -> t
    after 3000 ->
        'timeout'
    end,
    assert(p1_tag == 'caught_self_kill'),
    timer:sleep(5),
    assert(load_u(log_catch_self_kill) == 110),

    // 1b. Uncaught 1-arg `process:exit_self('shutdown')` runs `after`/`defer` AND broadcasts `'shutdown'`!
    {p2, m2} = spawn_monitor(fn[log_uncaught_exit: u64]() ->
        _ = worker_uncaught_shutdown(log_uncaught_exit)
    end),
    r2: atom = receive
        {'DOWN', ^m2, ^p2, rsn} -> rsn
    after 3000 ->
        'timeout'
    end,
    assert(r2 == 'shutdown'),
    assert(load_u(log_uncaught_exit) == 37),

    // 1c. 2-arg `process:exit(self(), 'kill')` is UNCATCHABLE: skips `catch`, `after`, and `defer`!
    {p3, m3} = spawn_monitor(fn[log_two_arg_kill: u64]() ->
        _ = worker_two_arg_kill_uncatchable(log_two_arg_kill)
    end),
    r3: atom = receive
        {'DOWN', ^m3, ^p3, rsn} -> rsn
    after 3000 ->
        'timeout'
    end,
    assert(r3 == 'killed'),
    assert(load_u(log_two_arg_kill) == 0),

    // 2. Gate 2: CoW container zero-write-through across mid-`try` fault inside C1M `proc_stackless`
    p4 = spawn(fn[me: Pid]() ->
        zero: i64 = receive z: i64 -> z after 2000 -> 1 end,
        v0 = vec_from([11, 22, 33]),
        m0 = #{"hp" => 500},
        s0 = "hero",
        b0 = <<9, 8, 7>>,
        ok: bool = try
            vw = clone(v0),
            vec_push(vw, 44),
            vw[0] = 0,
            mw = clone(m0),
            map_put(mw, "hp", 0),
            sw = clone(s0),
            str_push(sw, "_dead"),
            bw = clone(b0),
            binary_push(bw, 0),
            _ = 100 / zero,
            false
        catch
            'error':'badarith' ->
                len(v0) == 3 andalso v0[0] == 11
                    andalso map_hp_eq(clone(m0), 500)
                    andalso str_eq(s0, "hero")
                    andalso len(b0) == 3 andalso b0[0] == 9
        after
            assert(len(v0) == 3 andalso map_hp_eq(clone(m0), 500))
        end,
        me ! ok
    end),
    zero_arg: i64 = 0,
    p4 ! zero_arg,
    cow_ok: bool = receive
        v: bool -> v
    after 3000 ->
        false
    end,
    assert(cow_ok),
    Ok(true).
"#,
        2,
    );
    assert_eq!(out.error, None, "{out:?}");
    assert_eq!(out.reply, Some(Value::Ok(Box::new(Value::Bool(true)))));
    assert_eq!(
        cel_nested_vm::proc_engine::last_c1m_fallback_counts(),
        (0, 0),
        "Gate 1 & Gate 2 C1M processes must run with (0, 0) fallbacks"
    );
}

#[test]
fn gate3_5frame_cross_suspend_unwind_after_async_rpc_and_watermark_gc() {
    // Gate 3: 5-frame deep stackless call chain (`f1 -> f2 -> f3 -> f4 -> f5`)
    // suspending on `receive` inside `f5`, faulting with `'error':'bounds'`,
    // unwinding through `f4` & `f3` into `f2`'s `after` block which performs an async
    // RPC call + `process:hibernate()` (`compact_ctx_from_frame_roots` watermark GC
    // while holding live heap roots & pending exception), then re-raising into `f1`'s `catch`!
    let out = run_c1m(
        "gate3_5frame_unwind",
        r#"
module main.
export_all.

audit_loop(count: u64): bool ->
    receive
        msg: {atom, Pid, u64} ->
            {tag, caller, delta} = msg,
            case tag == 'audit' of
                true ->
                    next: u64 = count + delta,
                    caller ! next,
                    audit_loop(next);
                false ->
                    caller ! count,
                    true
            end
    end.

f5_park_and_fault(bad_idx: i64): i64 ->
    step: i64 = receive v: i64 -> v after 5000 -> 0 end,
    arr = [10, 20, 30],
    arr[bad_idx] + step.

f4(idx: i64): i64 -> f5_park_and_fault(idx) + 1.
f3(idx: i64): i64 -> f4(idx) + 1.

f2_with_async_after(auditor: Pid, idx: i64, tag: String): i64 ->
    keep_alive = str_concat(tag, "_root"),
    try
        f3(idx)
    after
        one: u64 = 1,
        auditor ! {'audit', self(), one},
        _ack: u64 = receive n: u64 -> n after 5000 -> 0 end,
        process:hibernate(),
        assert(str_len(keep_alive) > 5)
    end.

f1_catch(auditor: Pid, idx: i64, round: u64): bool ->
    bag = vec_from([round, round + 1]),
    res: bool = try
        _ = f2_with_async_after(auditor, idx, "proc_tag"),
        false
    catch
        'error':'bounds':st ->
            str_len(st) > 0 andalso len(bag) == 2 andalso bag[0] == round
    end,
    res.

worker_run(parent: Pid, auditor: Pid, rounds: u64, i: u64): bool ->
    case i >= rounds of
        true ->
            done_mark: u64 = 1,
            parent ! done_mark,
            true;
        false ->
            ok = f1_catch(auditor, 99, i),
            assert(ok),
            worker_run(parent, auditor, rounds, i + 1)
    end.

main(): Result<u64, String> ->
    me = self(),
    auditor = spawn(fn() -> _ = audit_loop(0) end),
    n_workers: u64 = 20,
    rounds_per_worker: u64 = 250,
    pids: Vec<Pid> = vec_new(),
    w: u64 = 0,
    while w < n_workers {
        p = spawn(fn[me: Pid, auditor: Pid, rounds_per_worker: u64]() ->
            _ = worker_run(me, auditor, rounds_per_worker, 0)
        end),
        vec_push(pids, p),
        w = w + 1
    },
    // Drive all 20 * 250 = 5,000 cross-suspension 5-frame unwind + watermark-GC cycles
    r: u64 = 0,
    seven: i64 = 7,
    while r < rounds_per_worker {
        wi: u64 = 0,
        while wi < n_workers {
            pids[wi] ! seven,
            wi = wi + 1
        },
        r = r + 1
    },
    done: u64 = 0,
    while done < n_workers {
        _d: u64 = receive d: u64 -> d after 15000 -> 0 end,
        done = done + 1
    },
    zero_u: u64 = 0,
    auditor ! {'stop', me, zero_u},
    total: u64 = receive c: u64 -> c after 5000 -> 0 end,
    Ok(total).
"#,
        4,
    );
    assert_eq!(out.error, None, "{out:?}");
    assert_eq!(out.reply, Some(Value::Ok(Box::new(Value::U64(5_000)))));
    assert_eq!(
        cel_nested_vm::proc_engine::last_c1m_fallback_counts(),
        (0, 0),
        "Gate 3 5-frame cross-suspension unwind must run with (0, 0) fallbacks"
    );
}

#[test]
fn gate4_and_gate6_external_kill_sla_tcp_cleanup_and_guarded_rtt() {
    // Gate 4: External `process:exit(pid, 'kill')` on `try while true {} catch _:_ -> ... after ... end`
    // holding a live TCP socket (`owned_resources`): latency check & immediate socket closure!
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral tcp listener");
    let port = listener.local_addr().unwrap().port();
    let accept_handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept victim tcp connection");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set read timeout");
        let mut buf = [0u8; 16];
        use std::io::Read;
        // Must observe clean EOF (0 bytes) once the victim process is force-killed!
        stream.read(&mut buf).expect("peer read after force kill")
    });

    let iters: u64 = if cfg!(debug_assertions) { 2_000 } else { 40_000 };
    let src = format!(
        r#"
module main.
import time.
import tcp.
export_all.

spin_forever(x: u64): u64 ->
    i = x,
    while i > 0 {{
        i = i + 1
    }},
    i.

bare_echo(n: u64): bool ->
    receive
        msg: {{Pid, u64}} ->
            {{from, seq}} = msg,
            next: u64 = seq + 1,
            from ! next,
            case n > 1 of
                true -> bare_echo(n - 1);
                false -> true
            end
    end.

guarded_echo(n: u64): bool ->
    receive
        msg: {{Pid, u64}} ->
            {{from, seq}} = msg,
            ok: bool = try
                next: u64 = seq + 1,
                from ! next,
                true
            catch
                _:_ -> false
            after
                _ = seq
            end,
            case ok andalso n > 1 of
                true -> guarded_echo(n - 1);
                false -> true
            end
    end.

ping_bare_loop(echo: Pid, left: u64, seq: u64): u64 ->
    case left == 0 of
        true -> seq;
        false ->
            echo ! {{self(), seq}},
            got: u64 = receive n: u64 -> n after 3000 -> 0 end,
            ping_bare_loop(echo, left - 1, got)
    end.

ping_guarded_loop(echo: Pid, left: u64, seq: u64): u64 ->
    case left == 0 of
        true -> seq;
        false ->
            echo ! {{self(), seq}},
            got: u64 = receive n: u64 -> n after 3000 -> 0 end,
            ping_guarded_loop(echo, left - 1, got)
    end.

main(): Result<{{u64, u64, u64}}, String> ->
    me = self(),
    after_ran = std::atomic::new_u64(0)?,
    {{victim, mref}} = spawn_monitor(fn[me: Pid, after_ran: u64]() ->
        sock: u64 = case tcp:connect("127.0.0.1:{port}") of
            Ok(h) -> h;
            Err(_) -> 0
        end,
        me ! sock,
        try
            _ = spin_forever(1)
        catch
            _:_ -> _ = std::atomic::store_u64(after_ran, 1)
        after
            _ = std::atomic::store_u64(after_ran, 2)
        end
    end),
    sock_h: u64 = receive h: u64 -> h after 3000 -> 0 end,
    assert(sock_h > 0),
    timer:sleep(2),
    _ = process:exit(victim, 'kill'),
    down_rsn: atom = receive
        {{'DOWN', ^mref, ^victim, r}} -> r
    after 3000 ->
        'timeout'
    end,
    assert(down_rsn == 'killed'),
    assert(case std::atomic::load_u64(after_ran) of Ok(v) -> v == 0; Err(_) -> false end),

    // Measure pure warmed external `'kill'` preemption SLA (`<= 50 us` in release)
    {{v2, mref2}} = spawn_monitor(fn[me: Pid, after_ran: u64]() ->
        me ! 'spinning',
        try
            _ = spin_forever(1)
        catch
            _:_ -> _ = std::atomic::store_u64(after_ran, 3)
        after
            _ = std::atomic::store_u64(after_ran, 4)
        end
    end),
    ready_sig: atom = receive 'spinning' -> 'ok' after 3000 -> 'timeout' end,
    assert(ready_sig == 'ok'),
    t0 = time:monotonic_us(),
    _ = process:exit(v2, 'kill'),
    down_rsn2: atom = receive
        {{'DOWN', ^mref2, ^v2, r2}} -> r2
    after 3000 ->
        'timeout'
    end,
    kill_us = time:monotonic_us() - t0,
    assert(down_rsn2 == 'killed'),
    assert(case std::atomic::load_u64(after_ran) of Ok(v) -> v == 0; Err(_) -> false end),

    // Gate 6: Bare vs. `try ... catch ... after`-guarded C1M message loop RTT comparison
    iters: u64 = {iters},
    bare = spawn(fn[iters: u64]() -> _ = bare_echo(iters) end),
    echo = spawn(fn[iters: u64]() -> _ = guarded_echo(iters) end),

    bt0 = time:monotonic_ns(),
    b_done = ping_bare_loop(bare, iters, 0),
    bare_ns = time:monotonic_ns() - bt0,
    assert(b_done == iters),

    rt0 = time:monotonic_ns(),
    g_done = ping_guarded_loop(echo, iters, 0),
    guarded_ns = time:monotonic_ns() - rt0,
    assert(g_done == iters),

    Ok({{kill_us, bare_ns, guarded_ns}}).
"#
    );

    let out = run_c1m("gate4_gate6", &src, 2);
    assert_eq!(out.error, None, "{out:?}");
    let eof_bytes = accept_handle.join().expect("join tcp peer thread");
    assert_eq!(
        eof_bytes, 0,
        "victim TCP socket must be closed automatically on 'kill'"
    );
    assert_eq!(
        cel_nested_vm::proc_engine::last_c1m_fallback_counts(),
        (0, 0),
        "Gate 4 & Gate 6 processes must run with (0, 0) fallbacks"
    );
    let Some(Value::Ok(inner)) = out.reply else {
        panic!("unexpected reply: {:?}", out.reply);
    };
    let Value::Record(fields) = *inner else {
        panic!("expected tuple record");
    };
    let (Value::U64(kill_us), Value::U64(bare_total_ns), Value::U64(guarded_total_ns)) =
        (&fields[0], &fields[1], &fields[2])
    else {
        panic!("expected u64 triple");
    };
    let bare_rtt_ns = (*bare_total_ns as f64) / (iters as f64);
    let guarded_rtt_ns = (*guarded_total_ns as f64) / (iters as f64);
    let delta_pct = if bare_rtt_ns > 0.0 {
        ((guarded_rtt_ns - bare_rtt_ns) / bare_rtt_ns) * 100.0
    } else {
        0.0
    };
    eprintln!(
        "[Gate 4 & Gate 6] external 'kill' DOWN latency = {kill_us} us, bare RTT = {bare_rtt_ns:.1} ns, guarded RTT = {guarded_rtt_ns:.1} ns (delta = {delta_pct:+.2}%)"
    );
    let kill_bound_us = if cfg!(debug_assertions) { 2500 } else { 50 };
    assert!(
        *kill_us <= kill_bound_us,
        "external 'kill' latency {kill_us} us exceeded bound ({kill_bound_us} us)"
    );
    if !cfg!(debug_assertions) {
        assert!(
            delta_pct <= 1.5,
            "guarded try RTT regression {delta_pct:+.2}% exceeded +1.5% bound (bare={bare_rtt_ns:.1}ns, guarded={guarded_rtt_ns:.1}ns)"
        );
    }
}

#[test]
fn gate7_async_defer_tuple_destructure_and_nested_host_map_loop_rewind() {
    // Regression gate for:
    // 1. `celc-async-mir` async `defer` (`Expr::Try` with `after_body`) containing tuple-destructuring `?`
    //    across synchronous fallible calls and async actor `call(...)`s (`{a, b} = call(...)?`).
    // 2. `cranelift_jit` `jit_loop_arena_mark8` transitive `JitMap::Host` materialization when an outer
    //    `Map<String, Definition>` holds nested non-empty `Map<String, String>` (`AppSpec.env`) that is
    //    cloned inside an 8-arena-rewound `while` loop before an `owned_async` indirect-call segment boundary.
    let out = run_c1m(
        "gate7_async_defer_and_nested_host_map",
        r#"
module main.
import std.application.
export_all.

actor PairEcho {
    state { count: u64 = 0 }
    Split(tag: String, n: u64): Result<{String, u64}, String> ->
        state.count += 1,
        Ok({tag, n + state.count}).
}

sync_pair(x: u64): Result<{String, u64}, String> ->
    Ok({"k", x * 10}).

main(): Result<u64, String> ->
    ticks = std::atomic::new_u64(0)?,
    defer { _ = std::atomic::fetch_add_u64(ticks, 100) },

    {sk, sv} = sync_pair(3)?,
    srv = spawn(PairEcho),
    {ak, av} = call(srv, PairEcho::Split(sk, sv))?,
    assert(str_eq(ak, "k")),

    core_spec = application:with_env(application:spec("core_mod", "0.1.0"), "schema", "v1"),
    top_spec = application:with_env(application:spec("top_mod", "0.1.0"), "workers", "4"),
    _ = application:load(application::Definition {
        app: core_spec,
        dependencies: vec:new(),
        launch: fn() -> Ok(true) end,
        shutdown: fn() -> Ok(true) end
    })?,
    _ = application:load(application::Definition {
        app: top_spec,
        dependencies: vec_from(["core_mod"]),
        launch: fn() -> Ok(true) end,
        shutdown: fn() -> Ok(true) end
    })?,
    _ = application:ensure_all_started("top_mod")?,
    stopped_top = application:stop_application("top_mod")?,
    stopped_core = application:stop_application("core_mod")?,
    assert(stopped_top andalso stopped_core),
    Ok(av).
"#,
        2,
    );
    assert_eq!(out.error, None, "{out:?}");
    assert_eq!(out.reply, Some(Value::Ok(Box::new(Value::U64(31)))));
}

#[test]
fn gate8_c1m_cow_clone_elision_and_async_tail_compound_await_fault_guards() {
    // Regression gate for:
    // 1. C1M `proc_stackless` (`lower::find_elided_clones` with `fault_target`) preserving explicit
    //    read-only `clone(m)` / `clone(v)` / `clone(b)` snapshots across direct in-place mutation of
    //    the source containers inside `try` before a fault, with `(0, 0)` C1M fallbacks.
    // 2. `celc-async-mir` `desugar_try_stmt` / `guard_sync_stmts` guarding tail `await`, `_ = try ...`,
    //    compound `10 + await callee(...)`, `case` arm `await`, fallible `while` conditions, and
    //    single-execution `after` on early `return` across async `TablePoint` & timer boundaries.
    let out = run_c1m(
        "gate8_c1m_cow_and_async_await_try",
        r#"
module main.
import std.maps.
import std.process_dict.
export_all.

fill_bin(b: Binary, byte_val: u64, n: u64): Binary ->
    case n == 0 of
        true -> b;
        false ->
            binary_push(b, byte_val),
            fill_bin(b, byte_val, n - 1)
    end.

c1m_snapshot_worker(parent: Pid, zero: i64): bool ->
    m = #{"hp" => 500},
    m_snap = clone(m),
    v = vec_from([10, 20, 30]),
    v_snap = clone(v),
    b = fill_bin(binary_new(), 65, 16),
    b_snap = clone(b),
    sub = binary_slice(b_snap, 0, 4),
    ok: bool = try
        map_put(m, "hp", 0),
        vec_push(v, 999),
        v[0] = -1,
        b = fill_bin(b, 90, 256),
        _ = len(b),
        _ = 100 / zero,
        false
    catch
        'error':'badarith' ->
            hp_ok = case maps:get(m_snap, "hp") of
                Some(h) -> h == 500;
                None -> false
            end,
            hp_ok andalso len(v_snap) == 3 andalso v_snap[0] == 10
                andalso len(b_snap) == 16 andalso sub[0] == 65
    after
        assert(len(v_snap) == 3 andalso sub[0] == 65)
    end,
    parent ! ok,
    true.

async_sleep_boom(zero: i64): i64 ->
    timer:sleep(1),
    100 / zero.

async_cond_boom(zero: i64): bool ->
    timer:sleep(1),
    (100 / zero) > 0.

async_ret_faulting_after(one: i64, zero: i64): i64 ->
    try
        _ = 100 / one,
        return 42
    after
        prev = case process_dict:get(<<"after_cnt">>) of
            Ok(Some(b)) -> len(b);
            _ -> 0
        end,
        next_b = case prev == 0 of
            true -> <<"A">>;
            false -> <<"AA">>
        end,
        _ = process_dict:put(<<"after_cnt">>, next_b),
        _ = 100 / zero
    end.

main(): Result<bool, String> ->
    me = self(),
    zero: i64 = 0,
    _w = spawn(fn[me: Pid, zero: i64]() -> _ = c1m_snapshot_worker(me, zero) end),
    snap_ok: bool = receive ok: bool -> ok after 3000 -> false end,
    assert(snap_ok),

    a = try
        async_sleep_boom(zero)
    catch
        'error':'badarith' -> 71
    end,
    assert(a == 71),

    b = try
        10 + async_sleep_boom(zero)
    catch
        'error':'badarith' -> 72
    end,
    assert(b == 72),

    c = try
        acc: i64 = 0,
        while async_cond_boom(zero) {
            acc = acc + 1
        },
        acc
    catch
        'error':'badarith' -> 73
    end,
    assert(c == 73),

    d = try
        case zero == 0 of
            true -> async_sleep_boom(zero);
            false -> 0
        end
    catch
        'error':'badarith' -> 74
    end,
    assert(d == 74),

    _ = try
        async_ret_faulting_after(1, zero)
    catch
        'error':'badarith' -> -1
    end,
    after_runs: u64 = case process_dict:get(<<"after_cnt">>) of
        Ok(Some(b)) -> len(b);
        _ -> 999
    end,
    assert(after_runs == 1),
    Ok(true).
"#,
        2,
    );
    assert_eq!(out.error, None, "{out:?}");
    assert_eq!(out.reply, Some(Value::Ok(Box::new(Value::Bool(true)))));
    assert_eq!(
        cel_nested_vm::proc_engine::last_c1m_fallback_counts(),
        (0, 0),
        "Gate 8 C1M processes must run with (0, 0) fallbacks"
    );
}
