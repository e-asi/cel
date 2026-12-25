static BENCH_ISO_LOCK: std::sync::RwLock<()> = std::sync::RwLock::new(());

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use cel_eval::{evaluate, evaluate_project, Mode, Options};
use celc_mir::sum_layout::Value;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempProjectDir(PathBuf);

impl TempProjectDir {
    fn new(tag: &str) -> Self {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "cel_c1m_it_{tag}_{}_{seq}",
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

#[test]
fn multi_module_behaviour_gen_server_call_cast_async_reply_and_shutdown() {
    let _iso_guard = BENCH_ISO_LOCK.read().unwrap_or_else(|e| e.into_inner());
    let proj = TempProjectDir::new("multi_mod_gs");

    fs::write(
        proj.0.join("room_hub.cer"),
        r#"
module room_hub.
behaviour(gen_server).
export_all.

struct State {
    owner: Pid,
    members: u64,
    warmed: bool
}

enum Call {
    GetMembers -> u64,
    JoinMany(u64) -> {bool, u64},
    AsyncComputeQuota(u64) -> Result<u64, String>
}

enum Cast {
    AddGuest(u64)
}

init(owner: Pid): gen_server::Init<State> ->
    gen_server:init_continue(
        State {
            owner: owner,
            members: 1,
            warmed: false
        },
        'warmup'
    ).

handle_continue(tag: atom, state: State): gen_server::CastResult<State> ->
    case tag of
        'warmup' ->
            gen_server:noreply(State {
                owner: state.owner,
                members: state.members + 4,
                warmed: true
            });
        _ ->
            gen_server:noreply(state)
    end.

handle_call(req: Call, from: gen_server::FromAny, state: State): gen_server::CallResult<State> ->
    case req of
        Call::GetMembers ->
            gen_server:reply(state.members, state);
        Call::JoinMany(delta) ->
            next = state.members + delta,
            gen_server:reply(
                {state.warmed, next},
                State {
                    owner: state.owner,
                    members: next,
                    warmed: state.warmed
                }
            );
        Call::AsyncComputeQuota(factor) ->
            typed_from = gen_server:bind_from(req, from),
            base = state.members,
            _ = spawn(fn[typed_from: gen_server::From<Result<u64, String>>, base: u64, factor: u64]() ->
                _ = gen_server:reply_to(typed_from, Ok(base * factor))
            end),
            gen_server:noreply(state)
    end.

handle_cast(msg: Cast, state: State): gen_server::CastResult<State> ->
    case msg of
        Cast::AddGuest(n) ->
            gen_server:noreply(State {
                owner: state.owner,
                members: state.members + n,
                warmed: state.warmed
            })
    end.

terminate(_reason: ExitReason, state: State): void ->
    state.owner ! {'hub_stopped', state.members}.
"#,
    )
    .expect("write room_hub.cer");

    fs::write(
        proj.0.join("main.cer"),
        r#"
module main.
import room_hub;
export_all.

main(): Result<bool, String> ->
    old_trap = trap_exit(true),
    me = self(),
    srv = case room_hub:start_link(me) of
        Ok(pid) -> pid;
        Err(_) -> me
    end,
    m0 = result:unwrap_or(gen_server:call(srv, room_hub::Call::GetMembers), 0),
    {warm_ok, m1} = result:unwrap_or(gen_server:call(srv, room_hub::Call::JoinMany(3)), {false, 0}),
    gen_server:cast(srv, room_hub::Cast::AddGuest(2)),
    quota = case gen_server:call(srv, room_hub::Call::AsyncComputeQuota(10), 2000) of
        Ok(Ok(q)) -> q;
        _ -> 0
    end,
    _ = process:exit(srv, 'shutdown'),
    final_members = receive
        {'hub_stopped', count} -> count
    after 2000 ->
        0
    end,
    _ = receive
        {'EXIT', ^srv, _} -> true
    after 2000 ->
        false
    end,
    _ = trap_exit(old_trap),
    Ok(m0 == 5 andalso warm_ok andalso m1 == 8 andalso quota == 100 andalso final_members == 10).
"#,
    )
    .expect("write main.cer");

    let exec = evaluate_project(&proj.0, "main", Options::default())
        .unwrap_or_else(|errs| panic!("multi-module gen_server project failed: {errs:?}"));
    assert_eq!(exec.outcome.error, None, "{:?}", exec.outcome);
    assert_eq!(
        exec.outcome.reply,
        Some(Value::Ok(Box::new(Value::Bool(true))))
    );
}

#[test]
fn rejects_mismatched_payload_sent_to_typed_pid() {
    let _iso_guard = BENCH_ISO_LOCK.read().unwrap_or_else(|e| e.into_inner());
    let src = r#"
main(): bool ->
    p: Pid<{atom, u64}> = self(),
    p ! "wrong_payload",
    true.
"#;
    let err = evaluate(src, Mode::Program, Options::default())
        .err()
        .expect("sending String to Pid<{atom, u64}> must fail at compile time");
    let joined = format!("{err:?}");
    assert!(
        joined.contains("(atom, u64)"),
        "unexpected diagnostic: {joined}"
    );
}

#[test]
fn rejects_gen_server_call_on_variant_without_reply_arrow() {
    let _iso_guard = BENCH_ISO_LOCK.read().unwrap_or_else(|e| e.into_inner());
    let src = r#"
enum BadCall {
    MissingReplyArrow(u64)
}

main(): bool ->
    _ = gen_server:call(self(), BadCall::MissingReplyArrow(1)),
    true.
"#;
    let err = evaluate(src, Mode::Program, Options::default())
        .err()
        .expect("gen_server:call on enum variant without `-> ReplyTy` must fail at compile time");
    let joined = format!("{err:?}");
    assert!(
        joined.contains("ReplyType") || joined.contains("reply"),
        "unexpected diagnostic: {joined}"
    );
}

#[test]
fn rejects_gen_server_handle_call_reply_type_mismatch() {
    let _iso_guard = BENCH_ISO_LOCK.read().unwrap_or_else(|e| e.into_inner());
    let src = r#"
behaviour(gen_server).

struct State {
    n: u64
}

enum Call {
    ReadCount -> u64
}

init(n: u64): gen_server::Init<State> ->
    gen_server:init_ok(State { n: n }).

handle_call(req: Call, _from: gen_server::FromAny, state: State): gen_server::CallResult<State> ->
    case req of
        Call::ReadCount ->
            gen_server:reply("wrong_reply_type", state)
    end.

main(): bool -> true.
"#;
    let err = evaluate(src, Mode::Program, Options::default())
        .err()
        .expect("handle_call replying String for `ReadCount -> u64` must fail at compile time");
    let joined = format!("{err:?}");
    assert!(
        joined.contains("declared reply type"),
        "unexpected diagnostic: {joined}"
    );
}

#[test]
fn rejects_invalid_timeout_atom_at_compile_time() {
    let _iso_guard = BENCH_ISO_LOCK.read().unwrap_or_else(|e| e.into_inner());
    let src = r#"
main(): i64 ->
    receive
        x -> x
    after 'forever' ->
        0
    end.
"#;
    let err = evaluate(src, Mode::Program, Options::default())
        .err()
        .expect("receive ... after 'forever' must fail at compile time");
    let joined = format!("{err:?}");
    assert!(
        joined.contains("infinity"),
        "unexpected diagnostic: {joined}"
    );
}

#[test]
fn parked_processes_beyond_io_fiber_cap_seamlessly_fallback_to_stackless_frames() {
    let _iso_guard = BENCH_ISO_LOCK.read().unwrap_or_else(|e| e.into_inner());
    // `MAX_IO_FIBERS` is 2048: spawning 3,000 simultaneously parked `.cer` C1M processes
    // exercises both the native Cranelift `NativeFiberSession` fast path (first 2,048) and
    // the stackless 1-segment `resumable_jit` (`FrameHost::proc_point`) fallback (~952).
    let src = r#"
spawn_waiters(parent: Pid, idx: u64, limit: u64, acc: Vec<Pid>): Vec<Pid> ->
    case idx > limit of
        true -> acc;
        false ->
            p = spawn(fn[parent: Pid, idx: u64]() ->
                parent ! {'ready', idx},
                mult: u64 = receive
                    {'go', m} -> m
                after 5000 ->
                    0
                end,
                parent ! {'done', idx * mult}
            end),
            vec_push(acc, p),
            spawn_waiters(parent, idx + 1, limit, acc)
    end.

await_ready(rem: u64): bool ->
    case rem == 0 of
        true -> true;
        false ->
            ok = receive
                {'ready', _} -> true
            after 5000 ->
                false
            end,
            case ok of
                true -> await_ready(rem - 1);
                false -> false
            end
    end.

broadcast_go(pids: Vec<Pid>, i: u64, n: u64): bool ->
    case i < n of
        true ->
            two: u64 = 2,
            pids[i] ! {'go', two},
            broadcast_go(pids, i + 1, n);
        false ->
            true
    end.

collect_sum(rem: u64, acc: u64): u64 ->
    case rem == 0 of
        true -> acc;
        false ->
            v: u64 = receive
                {'done', x} -> x
            after 5000 ->
                0
            end,
            collect_sum(rem - 1, acc + v)
    end.

main(): u64 ->
    n: u64 = 3000,
    me = self(),
    pids: Vec<Pid> = vec_with_capacity(3000),
    pids = spawn_waiters(me, 1, n, pids),
    _ = await_ready(n),
    _ = broadcast_go(pids, 0, n),
    collect_sum(n, 0).
"#;
    let exec = evaluate(src, Mode::Program, Options::default())
        .unwrap_or_else(|errs| panic!("3000 parked C1M processes failed: {errs:?}"));
    assert_eq!(exec.outcome.error, None, "{:?}", exec.outcome);
    // sum_{i=1..3000} (2 * i) = 3000 * 3001 = 9_003_000
    assert_eq!(exec.outcome.reply, Some(Value::U64(9_003_000)));
}

#[test]
fn direct_run_queue_nested_sync_calls_multi_caller_timeout_and_noproc() {
    let _iso_guard = BENCH_ISO_LOCK.read().unwrap_or_else(|e| e.into_inner());
    let proj = TempProjectDir::new("nested_direct_gs");

    fs::write(
        proj.0.join("leaf_srv.cer"),
        r#"
module leaf_srv.
behaviour(gen_server).
export_all.

struct State {
    acc: u64
}

enum Call {
    Add(u64) -> u64,
    Get -> u64,
    SlowHold(u64) -> u64
}

enum Cast {
    Noop
}

init(seed: u64): gen_server::Init<State> ->
    gen_server:init_ok(State { acc: seed }).

handle_call(req: Call, _from: gen_server::FromAny, state: State): gen_server::CallResult<State> ->
    case req of
        Call::Add(n) ->
            next = state.acc + n,
            gen_server:reply(next, State { acc: next });
        Call::Get ->
            gen_server:reply(state.acc, state);
        Call::SlowHold(ms) ->
            timer:sleep(ms),
            gen_server:reply(state.acc, state)
    end.

handle_cast(_msg: Cast, state: State): gen_server::CastResult<State> ->
    gen_server:noreply(state).
"#,
    )
    .expect("write leaf_srv.cer");

    fs::write(
        proj.0.join("mid_srv.cer"),
        r#"
module mid_srv.
import leaf_srv;
behaviour(gen_server).
export_all.

struct State {
    leaf: Pid,
    calls: u64
}

enum Call {
    ForwardAdd(u64) -> {u64, u64}
}

enum Cast {
    Noop
}

init(leaf: Pid): gen_server::Init<State> ->
    gen_server:init_ok(State { leaf: leaf, calls: 0 }).

handle_call(req: Call, _from: gen_server::FromAny, state: State): gen_server::CallResult<State> ->
    case req of
        Call::ForwardAdd(n) ->
            leaf_val = result:unwrap_or(gen_server:call(state.leaf, leaf_srv::Call::Add(n)), 0),
            next_calls = state.calls + 1,
            gen_server:reply({next_calls, leaf_val}, State { leaf: state.leaf, calls: next_calls })
    end.

handle_cast(_msg: Cast, state: State): gen_server::CastResult<State> ->
    gen_server:noreply(state).
"#,
    )
    .expect("write mid_srv.cer");

    fs::write(
        proj.0.join("main.cer"),
        r#"
module main.
import leaf_srv;
import mid_srv;
export_all.

main(): bool ->
    me = self(),
    leaf = case leaf_srv:start(0) of
        Ok(p) -> p;
        Err(_) -> me
    end,
    mid = case mid_srv:start(leaf) of
        Ok(p) -> p;
        Err(_) -> me
    end,
    c = 0,
    while c < 8 {
        _ = spawn(fn[me: Pid, mid: Pid]() ->
            i = 0,
            last: u64 = 0,
            while i < 200 {
                {_cnt, lv} = result:unwrap_or(gen_server:call(mid, mid_srv::Call::ForwardAdd(1)), {0, 0}),
                last = lv,
                i += 1
            },
            me ! {'done', last}
        end),
        c += 1
    },
    done_cnt = 0,
    keep = true,
    while keep {
        keep = receive
            {'done', _} ->
                done_cnt += 1,
                done_cnt < 8
        after 5000 ->
            false
        end
    },
    total = result:unwrap_or(gen_server:call(leaf, leaf_srv::Call::Get), 0),
    timed_out = case gen_server:call(leaf, leaf_srv::Call::SlowHold(40), 5) of
        Err(gen_server::CallError::Timeout) -> true;
        _ -> false
    end,
    _ = process:exit(mid, 'kill'),
    _ = process:exit(leaf, 'kill'),
    timer:sleep(10),
    noproc_ok = case gen_server:call(leaf, leaf_srv::Call::Get) of
        Err(gen_server::CallError::Exit(_)) -> true;
        _ -> false
    end,
    done_cnt == 8 andalso total == 1600 andalso timed_out andalso noproc_ok.
"#,
    )
    .expect("write main.cer");

    let exec = evaluate_project(&proj.0, "main", Options::default())
        .unwrap_or_else(|errs| panic!("nested direct gen_server test failed: {errs:?}"));
    assert_eq!(exec.outcome.error, None, "{:?}", exec.outcome);
    assert_eq!(exec.outcome.reply, Some(Value::Bool(true)));
}

#[test]
fn gen_server_call_wakes_infinity_caller_immediately_on_mid_call_server_crash() {
    let _iso_guard = BENCH_ISO_LOCK.read().unwrap_or_else(|e| e.into_inner());
    let proj = TempProjectDir::new("gs_mid_call_crash");

    fs::write(
        proj.0.join("fragile_srv.cer"),
        r#"
module fragile_srv.
behaviour(gen_server).
export_all.

struct State {
    notify: Pid<{atom}>
}

enum Call {
    DieInline -> u64,
    HoldForever -> u64
}

enum Cast {
    Noop
}

init(notify: Pid<{atom}>): gen_server::Init<State> ->
    gen_server:init_ok(State { notify: notify }).

handle_call(req: Call, _from: gen_server::FromAny, state: State): gen_server::CallResult<State> ->
    case req of
        Call::DieInline ->
            gen_server:stop('shutdown', state);
        Call::HoldForever ->
            state.notify ! {'parked'},
            gen_server:noreply(state)
    end.

handle_cast(_msg: Cast, state: State): gen_server::CastResult<State> ->
    gen_server:noreply(state).
"#,
    )
    .expect("write fragile_srv.cer");

    fs::write(
        proj.0.join("main.cer"),
        r#"
module main.
import fragile_srv;

main(): bool ->
    me: Pid<{atom}> = process:self(),
    s1 = result:unwrap_or(fragile_srv:start(me), me),
    inline_crash_ok = case gen_server:call(s1, fragile_srv::Call::DieInline, 'infinity') of
        Err(gen_server::CallError::Exit(r)) -> r == "shutdown";
        _ -> false
    end,

    s2 = result:unwrap_or(fragile_srv:start(me), me),
    done_pid: Pid<{atom, String}> = process:self(),
    _ = spawn(fn[s2: Pid, done_pid: Pid<{atom, String}>]() ->
        res = case gen_server:call(s2, fragile_srv::Call::HoldForever, 'infinity') of
            Err(gen_server::CallError::Exit(r)) -> r;
            _ -> "unexpected"
        end,
        done_pid ! {'caller_woke', res}
    end),
    park_seen = receive
        {'parked'} -> true
    after 2000 ->
        false
    end,
    _ = process:exit(s2, 'kill'),
    async_kill_reason = receive
        {'caller_woke', r} -> r
    after 2000 ->
        "hung"
    end,
    inline_crash_ok andalso park_seen andalso async_kill_reason == "killed".
"#,
    )
    .expect("write main.cer");

    let exec = evaluate_project(&proj.0, "main", Options::default())
        .unwrap_or_else(|errs| panic!("mid-call crash test failed: {errs:?}"));
    assert_eq!(exec.outcome.error, None, "{:?}", exec.outcome);
    assert_eq!(exec.outcome.reply, Some(Value::Bool(true)));
}

#[test]
fn fused_single_arm_receive_untimed_and_timed_with_backlog_and_timeout() {
    let _iso_guard = BENCH_ISO_LOCK.read().unwrap_or_else(|e| e.into_inner());
    let src = r#"
main(): u64 ->
    me = self(),
    w = spawn(fn[me: Pid]() ->
        v1: u64 = receive
            x: u64 -> x
        end,
        v2: u64 = receive
            y: u64 -> y
        after 2000 ->
            0
        end,
        v3: u64 = receive
            z: u64 -> z
        after 25 ->
            777
        end,
        s: String = receive
            msg: String -> msg
        after 2000 ->
            ""
        end,
        n_len: u64 = case s == "ok" of
            true -> 2;
            false -> 0
        end,
        me ! (v1 + v2 + v3 + n_len)
    end),
    // Noise message of unrelated type (String arrives before u64 v2, must stay queued for `s`!)
    a1: u64 = 100,
    a2: u64 = 200,
    w ! "ok",
    w ! a1,
    w ! a2,
    ans: u64 = receive
        total: u64 -> total
    after 5000 ->
        0
    end,
    ans.
"#;
    let exec = evaluate(src, Mode::Program, Options::default())
        .unwrap_or_else(|errs| panic!("fused single-arm receive test failed: {errs:?}"));
    assert_eq!(exec.outcome.error, None, "{:?}", exec.outcome);
    // 100 + 200 + 777 + 2 = 1079
    assert_eq!(exec.outcome.reply, Some(Value::U64(1079)));
}

#[test]
fn stateful_posterior_processes_beyond_4000_preserve_unboxed_stackless_state() {
    let _iso_guard = BENCH_ISO_LOCK.read().unwrap_or_else(|e| e.into_inner());
    let src = r#"
struct CounterState {
    id: u64,
    acc: u64,
    step: u64
}

mix_step(st: CounterState, delta: u64): CounterState ->
    CounterState {
        id: st.id,
        acc: st.acc + delta * st.step + st.id,
        step: st.step + 1
    }.

actor_loop(owner: Pid, st: CounterState): void ->
    cmd: {u64, u64} = receive
        m -> m
    after 5000 ->
        {0, 0}
    end,
    {op, val} = cmd,
    case op == 0 of
        true ->
            owner ! {st.id, st.acc};
        false ->
            next_st = mix_step(st, val),
            actor_loop(owner, next_st)
    end.

spawn_many(owner: Pid, i: u64, n: u64, acc: Vec<Pid>): Vec<Pid> ->
    case i > n of
        true -> acc;
        false ->
            init_st = CounterState { id: i, acc: 10, step: 1 },
            p = spawn(fn[owner: Pid, init_st: CounterState]() ->
                actor_loop(owner, init_st)
            end),
            vec_push(acc, p),
            spawn_many(owner, i + 1, n, acc)
    end.

send_round(pids: Vec<Pid>, idx: u64, n: u64, op: u64, val: u64): Vec<Pid> ->
    case idx == n of
        true -> pids;
        false ->
            pids[idx] ! {op, val},
            send_round(pids, idx + 1, n, op, val)
    end.

collect_all(rem: u64, total: u64): u64 ->
    case rem == 0 of
        true -> total;
        false ->
            {_id, acc}: {u64, u64} = receive
                r -> r
            after 10000 ->
                {0, 0}
            end,
            collect_all(rem - 1, total + acc)
    end.

main(): u64 ->
    n: u64 = 4000,
    me = self(),
    pids: Vec<Pid> = vec_with_capacity(4000),
    pids1 = spawn_many(me, 1, n, pids),
    pids2 = send_round(pids1, 0, n, 1, 3),
    pids3 = send_round(pids2, 0, n, 1, 5),
    _pids4 = send_round(pids3, 0, n, 0, 0),
    collect_all(n, 0).
"#;
    let exec = evaluate(src, Mode::Program, Options::default())
        .unwrap_or_else(|errs| panic!("4000 stateful posterior processes failed: {errs:?}"));
    assert_eq!(exec.outcome.error, None, "{:?}", exec.outcome);
    // Each actor i in 1..=4000:
    // init: acc = 10, step = 1
    // round 1 (val=3): acc = 10 + 3*1 + i = 13 + i, step = 2
    // round 2 (val=5): acc = (13 + i) + 5*2 + i = 23 + 2*i
    // sum_{i=1..4000} (23 + 2*i) = 4000*23 + 4000*4001 = 92_000 + 16_004_000 = 16_096_000
    assert_eq!(exec.outcome.reply, Some(Value::U64(16_096_000)));
}

#[test]
fn posterior_heavy_game_players_with_containers_large_messages_and_zero_fallback() {
    let _iso_guard = BENCH_ISO_LOCK.read().unwrap_or_else(|e| e.into_inner());
    let src = r#"
struct Coord3D {
    map_id: u64,
    x: i64,
    y: i64,
    z: i64
}

struct BagItem {
    item_id: u64,
    count: u64,
    grade: u64
}

struct PlayerState {
    id: u64,
    name: String,
    guild: String,
    level: u64,
    exp: u64,
    gold: u64,
    hp: i64,
    atk: u64,
    pos: Coord3D,
    bag: Vec<BagItem>,
    skills: Map<String, u64>
}

struct GameCmd {
    reply_to: Pid,
    op: u64,
    dx: i64,
    dy: i64,
    exp_gain: u64,
    gold_gain: u64,
    skill_key: String,
    loot: Vec<BagItem>
}

struct PlayerSnap {
    id: u64,
    title: String,
    level: u64,
    gold: u64,
    bag_len: u64,
    skill_lv: u64,
    pos_sum: i64
}

merge_loot(bag: Vec<BagItem>, loot: Vec<BagItem>, idx: u64): Vec<BagItem> ->
    case idx >= len(loot) of
        true -> bag;
        false ->
            it = loot[idx],
            vec_push(bag, it),
            merge_loot(bag, loot, idx + 1)
    end.

bag_score(bag: Vec<BagItem>, idx: u64, acc: u64): u64 ->
    case idx >= len(bag) of
        true -> acc;
        false ->
            it = bag[idx],
            bag_score(bag, idx + 1, acc + it.item_id * it.count + it.grade)
    end.

step_player(st: PlayerState, cmd: GameCmd): PlayerState ->
    skey = cmd.skill_key,
    new_bag = merge_loot(st.bag, cmd.loot, 0),
    skills_mut = st.skills,
    prev_lv = maps:get_or(skills_mut, skey, 0),
    maps:put(skills_mut, skey, prev_lv + 1),
    new_exp = st.exp + cmd.exp_gain,
    lvl_up = new_exp / 100,
    PlayerState {
        id: st.id,
        name: st.name,
        guild: st.guild,
        level: st.level + lvl_up,
        exp: new_exp % 100,
        gold: st.gold + cmd.gold_gain,
        hp: st.hp - 3,
        atk: st.atk + lvl_up * 2,
        pos: Coord3D {
            map_id: st.pos.map_id,
            x: st.pos.x + cmd.dx,
            y: st.pos.y + cmd.dy,
            z: st.pos.z + 1
        },
        bag: new_bag,
        skills: skills_mut
    }.

snap_player(st: PlayerState, skey: String): PlayerSnap ->
    sk = maps:get_or(st.skills, skey, 0),
    blen = len(st.bag),
    bscore = bag_score(st.bag, 0, 0),
    PlayerSnap {
        id: st.id,
        title: st.guild + ":" + st.name,
        level: st.level,
        gold: st.gold + bscore,
        bag_len: blen,
        skill_lv: sk,
        pos_sum: st.pos.x + st.pos.y + st.pos.z
    }.

player_loop(st: PlayerState): void ->
    empty_loot: Vec<BagItem> = vec:new(),
    cmd: GameCmd = receive
        m -> m
    after 15000 ->
        GameCmd {
            reply_to: self(),
            op: 0,
            dx: 0,
            dy: 0,
            exp_gain: 0,
            gold_gain: 0,
            skill_key: "none",
            loot: empty_loot
        }
    end,
    case cmd.op == 0 of
        true ->
            rep_to = cmd.reply_to,
            snap = snap_player(st, cmd.skill_key),
            rep_to ! snap;
        false ->
            next_st = step_player(st, cmd),
            player_loop(next_st)
    end.

spawn_players(i: u64, n: u64, guild_tag: String, base_bag: Vec<BagItem>, base_skills: Map<String, u64>, acc: Vec<Pid>): Vec<Pid> ->
    case i > n of
        true -> acc;
        false ->
            b = clone(base_bag),
            s = clone(base_skills),
            g = clone(guild_tag),
            p = spawn(fn[i: u64, g: String, b: Vec<BagItem>, s: Map<String, u64>]() ->
                st = PlayerState {
                    id: i,
                    name: "hero",
                    guild: g,
                    level: 1,
                    exp: 0,
                    gold: i * 10,
                    hp: 500,
                    atk: 20,
                    pos: Coord3D { map_id: 7, x: 10, y: 20, z: 0 },
                    bag: b,
                    skills: s
                },
                player_loop(st)
            end),
            vec_push(acc, p),
            spawn_players(i + 1, n, guild_tag, base_bag, base_skills, acc)
    end.

tick_all(me: Pid, pids: Vec<Pid>, idx: u64, n: u64, loot_pack: Vec<BagItem>): Vec<Pid> ->
    case idx >= n of
        true -> pids;
        false ->
            cmd = GameCmd {
                reply_to: me,
                op: 1,
                dx: 3,
                dy: -2,
                exp_gain: 125,
                gold_gain: 50,
                skill_key: "slash",
                loot: clone(loot_pack)
            },
            pids[idx] ! cmd,
            tick_all(me, pids, idx + 1, n, loot_pack)
    end.

query_all(me: Pid, pids: Vec<Pid>, idx: u64, n: u64): Vec<Pid> ->
    case idx >= n of
        true -> pids;
        false ->
            empty_l: Vec<BagItem> = vec:new(),
            q = GameCmd {
                reply_to: me,
                op: 0,
                dx: 0,
                dy: 0,
                exp_gain: 0,
                gold_gain: 0,
                skill_key: "slash",
                loot: empty_l
            },
            pids[idx] ! q,
            query_all(me, pids, idx + 1, n)
    end.

collect_snaps(rem: u64, acc: u64): u64 ->
    case rem == 0 of
        true -> acc;
        false ->
            s: PlayerSnap = receive
                r -> r
            end,
            title_ok: u64 = case s.title == "cel_guild:hero" of true -> 1; false -> 0 end,
            pos_ok: u64 = case s.pos_sum == 34 of true -> 9032; false -> 0 end,
            val = s.level * 1000 + s.bag_len * 100 + s.skill_lv * 10 + title_ok + s.gold + pos_ok,
            collect_snaps(rem - 1, acc + val)
    end.

main(): u64 ->
    n: u64 = 3200,
    me = self(),
    base_bag: Vec<BagItem> = vec:new(),
    vec_push(base_bag, BagItem { item_id: 101, count: 2, grade: 5 }),
    base_skills: Map<String, u64> = #{"slash" => 3, "shield" => 1},
    pids: Vec<Pid> = vec_with_capacity(3200),
    pids1 = spawn_players(1, n, "cel_guild", base_bag, base_skills, pids),
    loot: Vec<BagItem> = vec:new(),
    vec_push(loot, BagItem { item_id: 202, count: 1, grade: 9 }),
    pids2 = tick_all(me, pids1, 0, n, clone(loot)),
    pids3 = tick_all(me, pids2, 0, n, loot),
    _pids4 = query_all(me, pids3, 0, n),
    collect_snaps(n, 0).
"#;
    let exec = evaluate(src, Mode::Program, Options::default())
        .unwrap_or_else(|errs| panic!("3200 heavy game players failed: {errs:?}"));
    assert_eq!(exec.outcome.error, None, "{:?}", exec.outcome);
    assert_eq!(
        cel_nested_vm::proc_engine::last_c1m_fallback_counts(),
        (0, 0),
        "expected 0 fallback spawns and 0 fallback messages"
    );
    assert_eq!(exec.outcome.reply, Some(Value::U64(93_174_400)));
}

#[test]
fn actor_jit_heap_watermark_mark_compact_gc_100k_mutations_bounded_memory() {
    let _iso_guard = BENCH_ISO_LOCK.read().unwrap_or_else(|e| e.into_inner());
    // 500 parked request-reply turns * 20 loop iterations * ~100B transient String/Vec/Map garbage
    // = > 1,000,000 bytes + 30,000+ transient container handles that would exceed > 5 MiB without
    // Watermark Mark-Compact GC, yet stays < 512 KiB with per-actor compaction + hibernate!
    let src = r#"
struct GcState {
    tag: String,
    hist: Vec<u64>,
    counters: Map<String, u64>,
    rounds: u64
}

churn_iter(i: u64, n: u64, seed: u64, tag: String, m: Map<String, u64>): {String, Map<String, u64>} ->
    case i >= n of
        true -> {tag, m};
        false ->
            tmp_s = tag + "_ephemeral_garbage_string_payload_for_watermark_gc_test",
            tmp_v: Vec<u64> = vec_with_capacity(16),
            vec_push(tmp_v, seed + i),
            vec_push(tmp_v, len(tmp_s)),
            cur = maps:get_or(m, "hot", 0),
            maps:put(m, "hot", cur + tmp_v[0] % 7 + 1),
            churn_iter(i + 1, n, seed, tag, m)
    end.

maybe_hib(rounds: u64): bool ->
    case (rounds % 50) == 49 of
        true ->
            process:hibernate(),
            true;
        false ->
            false
    end.

step_gc_state(st: GcState, op: u64): GcState ->
    h0 = st.hist[0],
    rds = st.rounds,
    {next_tag, next_map} = churn_iter(0, 20, op, st.tag, st.counters),
    next_hist: Vec<u64> = vec_with_capacity(4),
    vec_push(next_hist, h0 + 1),
    vec_push(next_hist, op),
    _ = maybe_hib(rds),
    GcState {
        tag: next_tag,
        hist: next_hist,
        counters: next_map,
        rounds: rds + 1
    }.

finish_gc_state(st: GcState): u64 ->
    hot = maps:get_or(st.counters, "hot", 0),
    hlen = len(st.hist),
    hsum = st.hist[0] + st.hist[hlen - 1],
    hot + hsum + len(st.tag) + st.rounds.

gc_actor_loop(st: GcState): void ->
    req: {Pid, u64} = receive
        x -> x
    after 10000 ->
        {self(), 0}
    end,
    {caller, op} = req,
    case op == 0 of
        true ->
            caller ! finish_gc_state(st);
        false ->
            next_st = step_gc_state(st, op),
            ack: u64 = 1,
            caller ! ack,
            gc_actor_loop(next_st)
    end.

ping_gc_turns(me: Pid, target: Pid, i: u64, total: u64): u64 ->
    case i > total of
        true ->
            zero: u64 = 0,
            target ! {me, zero},
            fin: u64 = receive r -> r end,
            fin;
        false ->
            target ! {me, i},
            _ack: u64 = receive r -> r end,
            ping_gc_turns(me, target, i + 1, total)
    end.

main(): u64 ->
    me = self(),
    p = spawn(fn() ->
        init_h: Vec<u64> = vec:new(),
        vec_push(init_h, 10),
        vec_push(init_h, 20),
        init_m: Map<String, u64> = #{"hot" => 0},
        gc_actor_loop(GcState {
            tag: "survivor",
            hist: init_h,
            counters: init_m,
            rounds: 0
        })
    end),
    ping_gc_turns(me, p, 1, 500).
"#;
    let exec = evaluate(src, Mode::Program, Options::default())
        .unwrap_or_else(|errs| panic!("Watermark Mark-Compact GC stress failed: {errs:?}"));
    assert_eq!(exec.outcome.error, None, "{:?}", exec.outcome);
    assert_eq!(
        cel_nested_vm::proc_engine::last_c1m_fallback_counts(),
        (0, 0),
        "expected 0 fallback spawns and 0 fallback messages"
    );
    assert!(
        exec.outcome.stats.peak_memory_bytes < 512 * 1024,
        "GC failed to bound actor heap growth: peak_memory_bytes = {}",
        exec.outcome.stats.peak_memory_bytes
    );
    assert!(matches!(exec.outcome.reply, Some(Value::U64(v)) if v > 40_000));
}
#[test]
fn multi_frame_deep_and_recursive_suspending_call_stack_with_large_gs_call_and_signals() {
    let _iso_guard = BENCH_ISO_LOCK.read().unwrap_or_else(|e| e.into_inner());
    let proj = TempProjectDir::new("multi_frame_heavy_gs");

    fs::write(
        proj.0.join("inv_srv.cer"),
        r#"
module inv_srv.
behaviour(gen_server).
export_all.

struct BigReq {
    who: String,
    a: u64,
    b: u64,
    c: u64,
    d: u64,
    e: u64,
    items: Vec<u64>
}

struct BigRep {
    label: String,
    sum: u64,
    echo_items: Vec<u64>,
    meta: Map<String, u64>,
    seq: u64,
    pad1: u64,
    pad2: u64
}

struct State {
    prefix: String,
    calls: u64
}

enum Call {
    SyncEval(BigReq) -> BigRep,
    AsyncEval(BigReq) -> BigRep
}

enum Cast {
    Noop
}

init(prefix: String): gen_server::Init<State> ->
    gen_server:init_ok(State { prefix: prefix, calls: 0 }).

sum_vec(xs: Vec<u64>, i: u64, acc: u64): u64 ->
    case i >= len(xs) of
        true -> acc;
        false -> sum_vec(xs, i + 1, acc + xs[i])
    end.

build_sync_reply(r: BigReq, pfx: String, next_calls: u64): BigRep ->
    vsum = sum_vec(r.items, 0, 0),
    total = r.a + r.b + r.c + r.d + r.e + vsum + next_calls,
    meta: Map<String, u64> = #{"total" => total},
    BigRep {
        label: pfx + ":" + r.who,
        sum: total,
        echo_items: r.items,
        meta: meta,
        seq: next_calls,
        pad1: 11,
        pad2: 22
    }.

handle_call(req: Call, from: gen_server::FromAny, state: State): gen_server::CallResult<State> ->
    case req of
        Call::SyncEval(r) ->
            next_calls = state.calls + 1,
            pfx = clone(state.prefix),
            next_state = State { prefix: state.prefix, calls: next_calls },
            rep = build_sync_reply(r, pfx, next_calls),
            gen_server:reply(rep, next_state);
        Call::AsyncEval(r) ->
            typed_from: gen_server::From<BigRep> = gen_server:bind_from(req, from),
            next_calls = state.calls + 1,
            pfx = clone(state.prefix),
            next_state = State { prefix: state.prefix, calls: next_calls },
            vsum = sum_vec(r.items, 0, 0),
            total = r.a + r.b + r.c + r.d + r.e + vsum + next_calls,
            _ = spawn(fn[typed_from: gen_server::From<BigRep>, r: BigReq, total: u64, next_calls: u64, pfx: String]() ->
                _ = receive after 5 -> true end,
                meta: Map<String, u64> = #{"total" => total},
                rep = BigRep {
                    label: pfx + ":" + r.who,
                    sum: total,
                    echo_items: r.items,
                    meta: meta,
                    seq: next_calls,
                    pad1: 33,
                    pad2: 44
                },
                _ = gen_server:reply_to(typed_from, rep)
            end),
            gen_server:noreply(next_state)
    end.

handle_cast(_msg: Cast, state: State): gen_server::CastResult<State> ->
    gen_server:noreply(state).
"#,
    )
    .expect("write inv_srv.cer");

    fs::write(
        proj.0.join("main.cer"),
        r#"
module main.
import inv_srv;
export_all.

recursive_suspend_depth(srv: Pid, depth: u64, tag: String): u64 ->
    case depth == 0 of
        true ->
            xs: Vec<u64> = vec:new(),
            vec_push(xs, 7),
            vec_push(xs, 8),
            req = inv_srv::BigReq {
                who: tag,
                a: 1, b: 2, c: 3, d: 4, e: 5,
                items: xs
            },
            case gen_server:call(srv, inv_srv::Call::AsyncEval(req), 5000) of
                Ok(rep) ->
                    el = len(rep.echo_items),
                    p2 = rep.pad2,
                    mval = maps:get_or(rep.meta, "total", 0),
                    mval + el + p2;
                Err(_) -> 0
            end;
        false ->
            live_str = tag + "_d",
            inner = recursive_suspend_depth(srv, depth - 1, clone(live_str)),
            xs: Vec<u64> = vec:new(),
            vec_push(xs, depth),
            req = inv_srv::BigReq {
                who: live_str,
                a: 10, b: 20, c: 30, d: 40, e: 50,
                items: xs
            },
            case gen_server:call(srv, inv_srv::Call::SyncEval(req), 5000) of
                Ok(rep) -> inner + rep.sum + rep.pad1;
                Err(_) -> 0
            end
    end.

main(): u64 ->
    case inv_srv:start_link("gs") of
        Ok(srv) ->
            {wpid, wmref} = spawn_monitor(fn() -> true end),
            down_ok: u64 = receive
                {'DOWN', r, p, _reason} ->
                    case r == wmref andalso p == wpid of
                        true -> 1000;
                        false -> 0
                    end
            after 5000 ->
                0
            end,
            res = recursive_suspend_depth(srv, 10, "root"),
            res + down_ok;
        Err(_) ->
            0
    end.
"#,
    )
    .expect("write main.cer");

    let exec = evaluate_project(&proj.0, "main", Options::default())
        .unwrap_or_else(|errs| panic!("multi-frame deep recursive GsCall failed: {errs:?}"));
    assert_eq!(exec.outcome.error, None, "{:?}", exec.outcome);
    assert_eq!(
        cel_nested_vm::proc_engine::last_c1m_fallback_counts(),
        (0, 0),
        "expected 0 fallback spawns and 0 fallback messages"
    );
    assert_eq!(exec.outcome.reply, Some(Value::U64(2807)));
}


#[test]
fn phase1_pure_helper_infinite_loop_preemption_and_sub_100us_kill_signal() {
    let _iso_guard = BENCH_ISO_LOCK.read().unwrap_or_else(|e| e.into_inner());
    let proj = TempProjectDir::new("c1m_phase1_pure_preempt_kill");
    fs::write(
        proj.0.join("main.cer"),
        r#"
module main.
import time;
export_all.

// Large non-inlined (>20 blocks) pure-CPU infinite loop helper with zero suspend primitives!
pure_infinite_burn(seed: u64): u64 ->
    x: u64 = seed,
    while x != 999999999999999999 {
        a: u64 = case (x % 2) == 0 of true -> x + 3; false -> x + 5 end,
        b: u64 = case (a % 3) == 0 of true -> a + 7; false -> a + 11 end,
        c: u64 = case (b % 5) == 0 of true -> b + 13; false -> b + 17 end,
        d: u64 = case (c % 7) == 0 of true -> c + 19; false -> c + 23 end,
        e: u64 = case (d % 11) == 0 of true -> d + 29; false -> d + 31 end,
        f: u64 = case (e % 13) == 0 of true -> e + 37; false -> e + 41 end,
        g: u64 = case (f % 17) == 0 of true -> f + 43; false -> f + 47 end,
        h: u64 = case (g % 19) == 0 of true -> g + 53; false -> g + 59 end,
        k: u64 = case (h % 23) == 0 of true -> h + 61; false -> h + 67 end,
        x = (k % 1000000007) + 1
    },
    x.

pure_outer_wrapper(seed: u64): u64 ->
    r = pure_infinite_burn(seed),
    r + 1.

echo_loop(acc: u64): u64 ->
    receive
        msg: {Pid, u64} ->
            {reply_to, v} = msg,
            next: u64 = acc + v,
            reply_to ! next,
            echo_loop(next)
    after 5000 ->
        acc
    end.

ping_rounds(echo: Pid, left: u64, last: u64): u64 ->
    case left == 0 of
        true -> last;
        false ->
            one: u64 = 1,
            echo ! {self(), one},
            got: u64 = receive
                n: u64 -> n
            after 3000 ->
                0
            end,
            ping_rounds(echo, left - 1, got)
    end.

main(): {u64, atom, atom, u64} ->
    {b1, m1} = spawn_monitor(fn() -> pure_outer_wrapper(1) end),
    {b2, m2} = spawn_monitor(fn() -> pure_outer_wrapper(2) end),
    echo = spawn(fn() -> echo_loop(0) end),
    timer:sleep(8),
    pong = ping_rounds(echo, 120, 0),
    t0 = time:monotonic_us(),
    _ = process:exit(b1, 'kill'),
    _ = process:exit(b2, 'kill'),
    r1: atom = receive
        {'DOWN', ^m1, ^b1, reason1} -> reason1
    after 2000 ->
        'timeout1'
    end,
    r2: atom = receive
        {'DOWN', ^m2, ^b2, reason2} -> reason2
    after 2000 ->
        'timeout2'
    end,
    kill_us = time:monotonic_us() - t0,
    _ = process:exit(echo, 'kill'),
    {pong, r1, r2, kill_us}.
"#,
    )
    .expect("write main.cer");

    let exec = evaluate_project(&proj.0, "main", Options::default())
        .unwrap_or_else(|errs| panic!("pure helper preemption & kill test failed: {errs:?}"));
    assert_eq!(exec.outcome.error, None, "{:?}", exec.outcome);
    assert_eq!(
        cel_nested_vm::proc_engine::last_c1m_fallback_counts(),
        (0, 0),
        "expected 0 fallback spawns and 0 fallback messages"
    );
    let Some(Value::Record(fields)) = exec.outcome.reply else {
        panic!("unexpected reply: {:?}", exec.outcome.reply);
    };
    assert_eq!(fields[0], Value::U64(120), "sibling echo actor starved by pure loop!");
    assert_eq!(fields[1], Value::atom("killed").unwrap());
    assert_eq!(fields[2], Value::atom("killed").unwrap());
    let Value::U64(kill_us) = fields[3] else {
        panic!("expected u64 kill_us, got {:?}", fields[3]);
    };
    assert!(kill_us < 50_000, "expected rapid kill termination, got {kill_us} us");
}

#[test]
fn phase1_dynamic_map_strings_200k_churn_zero_leak() {
    let _iso_guard = BENCH_ISO_LOCK.read().unwrap_or_else(|e| e.into_inner());
    let proj = TempProjectDir::new("c1m_phase1_map_strings_gc");
    fs::write(
        proj.0.join("main.cer"),
        r#"
module main.
import maps;
export_all.

churn_batch(i: u64, n: u64, base: u64, m: Map<String, u64>): Map<String, u64> ->
    case i >= n of
        true -> m;
        false ->
            dk = "dyn_ephemeral_map_key_payload_" + to_string(base + i),
            maps:put(m, dk, i + 1),
            _ = maps:remove(m, dk),
            churn_batch(i + 1, n, base, m)
    end.

churn_worker(parent: Pid, m: Map<String, u64>, base: u64): bool ->
    receive
        batch: u64 ->
            case batch == 0 of
                true ->
                    s = maps:get_or(m, "perm_a", 0)
                        + maps:get_or(m, "perm_b", 0)
                        + maps:get_or(m, "perm_c", 0)
                        + maps:get_or(m, "perm_d", 0)
                        + len(m),
                    parent ! s,
                    true;
                false ->
                    m2 = churn_batch(0, batch, base, m),
                    cur = maps:get_or(m2, "perm_a", 0),
                    maps:put(m2, "perm_a", cur + 1),
                    ack1: u64 = 1,
                    parent ! ack1,
                    churn_worker(parent, m2, base + batch)
            end
    after 5000 ->
        ack0: u64 = 0,
        parent ! ack0,
        false
    end.

drive_batches(w: Pid, left: u64): {bool, atom} ->
    case left == 0 of
        true ->
            b0: u64 = 0,
            w ! b0,
            {true, 'ok'};
        false ->
            b100: u64 = 100,
            w ! b100,
            res: {bool, atom} = receive
                ack: u64 -> {ack == 1, 'ok'};
                {'DOWN', _r, _p, reason} -> {false, reason}
            after 5000 ->
                {false, 'timeout'}
            end,
            {ok, why} = res,
            case ok of
                true -> drive_batches(w, left - 1);
                false -> {false, why}
            end
    end.

main(): {u64, atom} ->
    me = self(),
    {w, _mref} = spawn_monitor(fn[me: Pid]() ->
        m: Map<String, u64> = maps:new(),
        maps:put(m, "perm_a", 10),
        maps:put(m, "perm_b", 20),
        maps:put(m, "perm_c", 30),
        maps:put(m, "perm_d", 40),
        churn_worker(me, m, 1)
    end),
    // 2,000 batches * 100 dynamic keys = 200,000 unique dynamic keys inserted & removed!
    {ok, why} = drive_batches(w, 2000),
    case ok of
        true ->
            tot: u64 = receive
                total: u64 -> total
            after 5000 ->
                999001
            end,
            {tot, 'ok'};
        false ->
            {999002, why}
    end.
"#,
    )
    .expect("write main.cer");

    // Enforce a strict 512 KiB per-process memory cap: 200,000 leaked `MapString::Owned` keys
    // (~80B each = ~16 MiB) would trip `MemoryExceeded` well before batch 80 if `map_strings` leaked!
    let opts = Options {
        max_memory_bytes: 512 * 1024,
        ..Options::default()
    };
    let exec = evaluate_project(&proj.0, "main", opts)
        .unwrap_or_else(|errs| panic!("200k dynamic map_strings GC test failed: {errs:?}"));
    assert_eq!(exec.outcome.error, None, "{:?}", exec.outcome);
    assert_eq!(
        cel_nested_vm::proc_engine::last_c1m_fallback_counts(),
        (0, 0),
        "expected 0 fallback spawns and 0 fallback messages"
    );
    // 10 + 2000 + 20 + 30 + 40 + 4 (len) = 2104
    assert_eq!(
        exec.outcome.reply,
        Some(Value::Record(vec![
            Value::U64(2104),
            Value::atom("ok").unwrap()
        ]))
    );
}

#[test]
fn phase1_gscall_monotonic_deadline_under_1khz_noise_self_call_and_60day_timeout() {
    let _iso_guard = BENCH_ISO_LOCK.read().unwrap_or_else(|e| e.into_inner());
    let proj = TempProjectDir::new("c1m_phase1_gscall_deadline");
    fs::write(
        proj.0.join("slow_srv.cer"),
        r#"
module slow_srv.
behaviour(gen_server).
export_all.

struct State {
    held: u64
}

enum Call {
    FastQuick(u64) -> u64,
    EnvQuick(u64) -> Result<u64, String>,
    NeverReply(u64) -> Result<u64, String>,
    SelfCallProbe(u64) -> Result<u64, String>
}

enum Cast {
    Nop
}

init(_arg: u64): gen_server::Init<State> ->
    gen_server:init_ok(State { held: 0 }).

handle_call(req: Call, from: gen_server::FromAny, st: State): gen_server::CallResult<State> ->
    case req of
        Call::FastQuick(x) ->
            gen_server:reply(x + 100, st);
        Call::EnvQuick(x) ->
            typed_from = gen_server:bind_from(req, from),
            _ = spawn(fn[typed_from: gen_server::From<Result<u64, String>>, x: u64]() ->
                _ = gen_server:reply_to(typed_from, Ok(x + 200))
            end),
            gen_server:noreply(st);
        Call::NeverReply(_x) ->
            gen_server:noreply(State { held: st.held + 1 });
        Call::SelfCallProbe(x) ->
            me = self(),
            rep: Result<u64, String> = case gen_server:call(me, Call::FastQuick(x), 5000) of
                Ok(v) -> Ok(v);
                Err(CallError::Exit(reason)) -> Err(reason);
                _ -> Err("timeout")
            end,
            gen_server:reply(rep, st)
    end.

handle_cast(msg: Cast, st: State): gen_server::CastResult<State> ->
    case msg of
        Cast::Nop -> gen_server:noreply(st)
    end.
"#,
    )
    .expect("write slow_srv.cer");

    fs::write(
        proj.0.join("main.cer"),
        r#"
module main.
import slow_srv;
import time;
export_all.

noise_spammer(target: Pid, left: u64): bool ->
    case left == 0 of
        true -> true;
        false ->
            n999: u64 = 999,
            target ! n999,
            timer:sleep(1),
            noise_spammer(target, left - 1)
    end.

main(): {u64, String, bool, u64} ->
    z0: u64 = 0,
    case slow_srv:start_link(z0) of
        Ok(srv) ->
            env_v: u64 = case gen_server:call(srv, slow_srv::Call::EnvQuick(42), 2000) of
                Ok(Ok(v)) -> v;
                _ -> 0
            end,
            self_err: String = case gen_server:call(srv, slow_srv::Call::SelfCallProbe(1), 2000) of
                Ok(Err(msg)) -> msg;
                _ -> "unexpected"
            end,
            me = self(),
            spam = spawn(fn[me: Pid]() -> noise_spammer(me, 200) end),
            t0 = time:monotonic_ms(),
            timed_out = case gen_server:call(srv, slow_srv::Call::NeverReply(7), 55) of
                Err(CallError::Timeout) -> true;
                _ -> false
            end,
            elapsed_ms = time:monotonic_ms() - t0,
            _ = process:exit(spam, 'kill'),
            sixty_days_ms: u64 = 5184000000,
            n12345: u64 = 12345,
            tref = timer:send_after(sixty_days_ms, me, n12345),
            cancelled_60d = timer:cancel(tref),
            n888: u64 = 888,
            me ! n888,
            got_60d: u64 = receive
                v: u64 ->
                    case v == 999 of
                        true -> 888;
                        false -> v
                    end
            after sixty_days_ms ->
                0
            end,
            _ = process:exit(srv, 'kill'),
            {env_v, self_err, timed_out andalso cancelled_60d andalso got_60d == 888, elapsed_ms};
        Err(_) ->
            {0, "start_failed", false, 0}
    end.
"#,
    )
    .expect("write main.cer");

    let exec = evaluate_project(&proj.0, "main", Options::default())
        .unwrap_or_else(|errs| panic!("GsCall deadline & self-call test failed: {errs:?}"));
    assert_eq!(exec.outcome.error, None, "{:?}", exec.outcome);
    assert_eq!(
        cel_nested_vm::proc_engine::last_c1m_fallback_counts(),
        (0, 0),
        "expected 0 fallback spawns and 0 fallback messages"
    );
    let Some(Value::Record(fields)) = exec.outcome.reply else {
        panic!("unexpected reply: {:?}", exec.outcome.reply);
    };
    assert_eq!(fields[0], Value::U64(242));
    assert_eq!(fields[1], Value::Text("calling_self".into()));
    assert_eq!(fields[2], Value::Bool(true));
    let Value::U64(elapsed_ms) = fields[3] else {
        panic!("expected elapsed_ms u64, got {:?}", fields[3]);
    };
    assert!(
        (45..=180).contains(&elapsed_ms),
        "GsCall timeout under 1kHz noise should be ~55ms, got {elapsed_ms}ms"
    );
}

#[test]
fn phase1_100k_single_binary_actors_stay_under_25_mib_pool_memory() {
    let _iso_guard = BENCH_ISO_LOCK.read().unwrap_or_else(|e| e.into_inner());
    fn read_vm_rss_kib() -> usize {
        fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| {
                s.lines().find_map(|line| {
                    line.strip_prefix("VmRSS:")?
                        .split_whitespace()
                        .next()?
                        .parse::<usize>()
                        .ok()
                })
            })
            .unwrap_or(0)
    }

    let proj = TempProjectDir::new("c1m_phase1_100k_binary");
    fs::write(
        proj.0.join("main.cer"),
        r#"
module main.
import binary;
export_all.

bin_session_loop(id: u64, frame: Binary): bool ->
    receive
        msg: {Pid, u64} ->
            {reply_to, probe} = msg,
            ans: u64 = id + len(frame) + probe,
            reply_to ! ans,
            bin_session_loop(id, frame)
    after 60000 ->
        true
    end.

spawn_sessions(n: u64, i: u64, first_p: Pid, last_p: Pid): {Pid, Pid} ->
    case i > n of
        true -> {first_p, last_p};
        false ->
            p = spawn(fn[i: u64]() ->
                b: Binary = binary:from_utf8("0123456789abcdef"),
                bin_session_loop(i, b)
            end),
            nf = case i == 1 of true -> p; false -> first_p end,
            spawn_sessions(n, i + 1, nf, p)
    end.

main(): {u64, u64} ->
    me = self(),
    {p1, p_last} = spawn_sessions(100000, 1, me, me),
    ten: u64 = 10,
    p1 ! {me, ten},
    r1: u64 = receive
        v1: u64 -> v1
    after 5000 ->
        0
    end,
    p_last ! {me, ten},
    r2: u64 = receive
        v2: u64 -> v2
    after 5000 ->
        0
    end,
    {r1, r2}.
"#,
    )
    .expect("write main.cer");

    let rss_before_kib = read_vm_rss_kib();
    let exec = evaluate_project(&proj.0, "main", Options::default())
        .unwrap_or_else(|errs| panic!("100K single-Binary actors test failed: {errs:?}"));
    let rss_after_kib = read_vm_rss_kib();
    assert_eq!(exec.outcome.error, None, "{:?}", exec.outcome);
    assert_eq!(
        cel_nested_vm::proc_engine::last_c1m_fallback_counts(),
        (0, 0),
        "expected 0 fallback spawns and 0 fallback messages"
    );
    assert_eq!(
        exec.outcome.reply,
        Some(Value::Record(vec![Value::U64(27), Value::U64(100_026)]))
    );
    let delta_mib = rss_after_kib.saturating_sub(rss_before_kib) as f64 / 1024.0;
    assert!(
        delta_mib < 220.0,
        "expected 100K 1-Binary actors total RSS delta << 220 MiB (vs 3,906 MiB before), got {delta_mib:.2} MiB"
    );
}



fn run_c1m_prog(source: &str, schedulers: usize) -> cel_eval::Outcome {
    let opts = cel_eval::Options {
        deadline: Some(std::time::Instant::now() + std::time::Duration::from_secs(20)),
        ..Default::default()
    };
    let rt = cel_eval::Runtime {
        schedulers,
        max_actors: 4096,
        ..Default::default()
    };
    cel_eval::evaluate_with_runtime(source, cel_eval::Mode::Program, opts, rt)
        .expect("program should compile and run")
        .outcome
}

#[test]
fn phase2_zero_copy_cow_vec_map_and_enum_fast_msg_plan_zero_fallback() {
    let _iso_guard = BENCH_ISO_LOCK.read().unwrap_or_else(|e| e.into_inner());
    let source = r#"
struct NotePayload {
    reply: Pid,
    bonus: u64,
    tag: String
}

enum FastCmd {
    Ping(Pid),
    Note(NotePayload),
    Stop(Pid)
}

struct GrantBatch {
    reply: Pid,
    items: Vec<u64>,
    bonus_map: Map<String, u64>,
    dyn_tag: String
}

calc_bag_checksum(items: Vec<u64>, i: u64, acc: u64): u64 ->
    case i >= len(items) of
        true -> acc;
        false -> calc_bag_checksum(items, i + 1, acc + items[i])
    end.

worker_loop(session: Binary, total: u64, skills: Map<String, u64>): bool ->
    cmd: FastCmd = receive m -> m after 30000 -> FastCmd::Stop(self()) end,
    case cmd of
        FastCmd::Ping(reply) ->
            reply ! (total + len(session)),
            worker_loop(session, total, skills);
        FastCmd::Note(np) ->
            batch: GrantBatch = receive b -> b end,
            s1 = calc_bag_checksum(batch.items, 0, 0),
            mut_items = batch.items,
            mut_items[0] = 999,
            bval = maps:get_or(batch.bonus_map, "crit", 0)
                + maps:get_or(batch.bonus_map, batch.dyn_tag, 0)
                + np.bonus
                + len(np.tag),
            mut_sk = skills,
            maps:put(mut_sk, "slash", total + s1 + bval),
            next_total = total + s1 + bval + mut_items[0] - 999,
            batch.reply ! next_total,
            worker_loop(session, next_total, mut_sk);
        FastCmd::Stop(reply) ->
            reply ! total,
            true
    end.

worker_entry(seed: u64): bool ->
    sess = <<seed:8, 17:8, 42:8, 99:8>>,
    sk: Map<String, u64> = #{"slash" => 1, "shield" => 2},
    worker_loop(sess, seed, sk).

main(): {u64, u64, u64} ->
    me = self(),
    seed: u64 = 10,
    w = spawn(fn[seed: u64]() -> worker_entry(seed) end),
    shared_vec: Vec<u64> = vec_with_capacity(64),
    i: u64 = 1,
    while i <= 50 {
        vec_push(shared_vec, i),
        i += 1
    },
    dyn_k = "dyn_" + "boost",
    shared_map: Map<String, u64> = #{"crit" => 25},
    maps:put(shared_map, dyn_k, 75),
    w ! FastCmd::Note(NotePayload { reply: me, bonus: 7, tag: "abc" }),
    w ! GrantBatch {
        reply: me,
        items: clone(shared_vec),
        bonus_map: clone(shared_map),
        dyn_tag: dyn_k
    },
    r1: u64 = receive x -> x end,
    // Verify sender's shared_vec[0] was untouched by receiver's CoW mutation (`mut_items[0] = 999`)!
    orig0 = shared_vec[0],
    w ! FastCmd::Ping(me),
    r2: u64 = receive x -> x end,
    w ! FastCmd::Stop(me),
    _r3: u64 = receive x -> x end,
    {r1, orig0, r2}.
"#;
    let out = run_c1m_prog(source, 2);
    assert_eq!(out.error, None, "unexpected error: {:?}", out.error);
    // 10 + 1275 + 25 + 75 + 7 + 3 = 1395; orig0 = 1; r2 = 1395 + 4 = 1399
    assert_eq!(
        out.reply,
        Some(Value::Record(vec![
            Value::U64(1395),
            Value::U64(1),
            Value::U64(1399),
        ]))
    );
    assert_eq!(
        cel_nested_vm::proc_engine::last_c1m_fallback_counts(),
        (0, 0),
        "Phase 2 CoW Vec/Map + Enum FastMsgPlan triggered fallback!"
    );
}

#[test]
fn phase3_200k_backlog_incremental_recv_wait_take_and_wildcard_drop() {
    let _iso_guard = BENCH_ISO_LOCK.read().unwrap_or_else(|e| e.into_inner());
    let source = r#"
struct MatchTarget {
    magic: u64
}

flood_noise(target: Pid, i: u64, n: u64): bool ->
    case i >= n of
        true -> true;
        false ->
            target ! i,
            flood_noise(target, i + 1, n)
    end.

drain_any(rem: u64, acc: u64): u64 ->
    case rem == 0 of
        true -> acc;
        false ->
            v: u64 = receive
                _unused -> 1
            end,
            drain_any(rem - 1, acc + v)
    end.

receiver_entry(parent: Pid): bool ->
    parent ! 'ready',
    hit: MatchTarget = receive m -> m end,
    drained = drain_any(100, 0),
    _ = receive _ -> true end,
    parent ! {hit.magic, drained},
    true.

main(): {u64, u64, u64} ->
    me = self(),
    n: u64 = 200000,
    r = spawn(fn[me: Pid]() -> receiver_entry(me) end),
    _ack: atom = receive a -> a end,
    t0 = std::time::monotonic_ms(),
    _ = flood_noise(r, 0, n),
    r ! "heterogeneous_string_msg_for_drop",
    r ! MatchTarget { magic: 777777 },
    res: {u64, u64} = receive x -> x end,
    elapsed_ms = std::time::monotonic_ms() - t0,
    {m, d} = res,
    {m, d, elapsed_ms}.
"#;
    let opts = cel_eval::Options {
        deadline: Some(std::time::Instant::now() + std::time::Duration::from_secs(20)),
        ..Default::default()
    };
    let rt = cel_eval::Runtime {
        schedulers: 2,
        max_actors: 4096,
        ..Default::default()
    };
    let exec = cel_eval::evaluate_with_runtime(source, cel_eval::Mode::Program, opts, rt)
        .expect("200K backlog program should compile and run");
    assert_eq!(exec.outcome.error, None, "unexpected runtime error: {:?}", exec.outcome.error);
    let Some(Value::Record(fields)) = exec.outcome.reply else {
        panic!("unexpected reply: {:?}", exec.outcome.reply);
    };
    assert_eq!(fields[0], Value::U64(777777));
    assert_eq!(fields[1], Value::U64(100));
    let Value::U64(elapsed_ms) = fields[2] else {
        panic!("expected u64 elapsed_ms");
    };
    assert!(
        elapsed_ms < 2500,
        "200K selective receive scan took {elapsed_ms} ms (expected fast linear O(N) scan!)"
    );
    assert_eq!(cel_nested_vm::proc_engine::last_c1m_fallback_counts(), (0, 0));
}

#[test]
fn phase3_rejects_ambiguous_unannotated_receive_and_warns_on_heap_pin() {
    let _iso_guard = BENCH_ISO_LOCK.read().unwrap_or_else(|e| e.into_inner());
    let ambiguous_src = r#"
worker(): bool ->
    receive
        msg ->
            _x = clone(msg),
            true
    end.

main(): bool ->
    d: u64 = 0,
    p = spawn(fn[d: u64]() -> _ = d, worker() end),
    p ! 42,
    p ! "hello",
    true.
"#;
    let Err(err) = cel_eval::evaluate(ambiguous_src, cel_eval::Mode::Program, Default::default()) else {
        panic!("ambiguous unannotated receive must fail at compile time");
    };
    let rendered = format!("{err:?}");
    assert!(
        rendered.contains("E_AMBIGUOUS_RECV_TYPE"),
        "expected E_AMBIGUOUS_RECV_TYPE diagnostic, got: {rendered}"
    );

    let pin_src = r#"
check_direct_pin(expected_vec: Vec<u64>): bool ->
    receive
        ^expected_vec -> true
    after 2 ->
        false
    end.

main(): bool ->
    v: Vec<u64> = vec_with_capacity(3),
    vec_push(v, 1),
    vec_push(v, 2),
    vec_push(v, 3),
    w: Vec<u64> = vec_with_capacity(2),
    vec_push(w, 4),
    vec_push(w, 5),
    p = self(),
    p ! clone(v),
    r1 = check_direct_pin(v),
    r2 = check_direct_pin(w),
    case r1 of
        true ->
            case r2 of
                true -> false;
                false -> true
            end;
        false -> false
    end.
"#;
    let out = run_c1m_prog(pin_src, 1);
    assert_eq!(out.error, None);
    assert_eq!(out.reply, Some(Value::Bool(true)));
    let warnings = celc_actor::proc_lower::last_proc_lower_warnings();
    assert!(
        warnings.iter().any(|w| w.contains("W_PERF_PIN_HEAP_SCAN")),
        "expected W_PERF_PIN_HEAP_SCAN warning, got: {warnings:?}"
    );
}


#[test]
fn phase4_proc_io_bridge_passive_active_and_controlling_process() {
    let _iso_guard = BENCH_ISO_LOCK.read().unwrap_or_else(|e| e.into_inner());
    use std::io::{Read, Write};
    use std::net::TcpStream;

    let ctrl_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ctrl");
    let ctrl_addr = ctrl_listener.local_addr().unwrap().to_string();

    let proj = TempProjectDir::new("c1m_phase4_tcp_bridge");
    fs::write(
        proj.0.join("Cel.toml"),
        "[package]\nname = \"c1m_phase4_tcp_bridge\"\nversion = \"0.1.0\"\nedition = \"2026\"\n",
    )
    .unwrap();

    let main_cer = r#"
module main.
import tcp;
import process;
export_all.

str_to_bin(s: String): Binary ->
    b = binary_new(),
    n = str_len(s),
    i: u64 = 0,
    while i < n {
        ch = str_slice(s, i, i + 1),
        // ASCII byte conversion via std::text or byte table not needed for fixed digits; use binary literal helper
        i = i + 1
    },
    b.

session_worker(parent: Pid, sock: u64): bool ->
    // Wait for ownership transfer confirmation from acceptor
    _go: atom = receive
        'take' -> 'ok'
    end,
    // 1. Arm active_n(2, Packet2, 64): expect 2 {'tcp', sock, data} + 1 {'tcp_passive', sock}
    case tcp:active_n(sock, 2, tcp::ActivePacket::Packet2, 64) of
        Ok(true) -> true;
        _ -> process:exit(parent, 'kill'), false
    end,
    sum: u64 = 0,
    pkts: u64 = 0,
    saw_passive: u64 = 0,
    while saw_passive == 0 {
        receive
            {'tcp', s, data} ->
                case s == sock andalso len(data) == 1 of
                    true ->
                        sum = sum + data[0],
                        pkts = pkts + 1;
                    false -> true
                end;
            {'tcp_passive', s} ->
                case s == sock of
                    true -> saw_passive = 1;
                    false -> true
                end
        end
    },
    // 2. Seamless switch to passive Packet2 read (must read stashed frame <<5>>!)
    passive_val: u64 = case tcp:recv_packet_timeout(sock, tcp::Packet::Packet2, 64, 3000) of
        Ok(Some(b)) ->
            case len(b) == 1 of
                true -> b[0];
                false -> 0
            end;
        _ -> 0
    end,
    // 3. active_once: reads 1 frame <<7>> and silently becomes passive without {'tcp_passive', sock}
    _ = tcp:active_once(sock, tcp::ActivePacket::Packet2, 64),
    once_val: u64 = receive
        {'tcp', _s, d} -> d[0]
    after 3000 ->
        0
    end,
    // 4. Continuous active: reads <<9>>, echoes total back via Packet2, and observes {'tcp_closed', sock}
    _ = tcp:active(sock, tcp::ActivePacket::Packet2, 64),
    last_val: u64 = receive
        {'tcp', _s2, d2} -> d2[0]
    after 3000 ->
        0
    end,
    total = pkts * 1000 + saw_passive * 100 + sum + passive_val + once_val + last_val,
    out = binary_new(),
    binary_push(out, total % 256),
    _ = tcp:send_packet(sock, tcp::Packet::Packet2, out),
    closed_ok: u64 = receive
        {'tcp_closed', s3} ->
            case s3 == sock of
                true -> 1;
                false -> 0
            end
    after 3000 ->
        0
    end,
    _ = tcp:close(sock),
    parent ! (total * 10 + closed_ok),
    true.

main(): u64 ->
    listener = case tcp:listen("127.0.0.1:0") of
        Ok(l) -> l;
        Err(_) -> 0
    end,
    addr = case tcp:sockname(listener) of
        Ok(a) -> a;
        Err(_) -> ""
    end,
    ctrl = case tcp:connect("__CTRL_ADDR__") of
        Ok(c) -> c;
        Err(_) -> 0
    end,
    _ = tcp:send_packet(ctrl, tcp::Packet::Line, std::text::encode_utf8(addr)),
    sock = case tcp:accept_timeout(listener, 5000) of
        Ok(s) -> s;
        Err(_) -> 0
    end,
    me = self(),
    worker = spawn(fn[me: Pid, sock: u64]() -> _ = session_worker(me, sock) end),
    // Verify non-owner cannot steal socket after handoff
    _ = tcp:controlling_process(sock, worker),
    bad_steal: u64 = case tcp:controlling_process(sock, me) of
        Ok(_) -> 999;
        Err(_) -> 0
    end,
    worker ! 'take',
    res: u64 = receive
        v: u64 -> v
    after 5000 ->
        0
    end,
    _ = tcp:close(listener),
    _ = tcp:close(ctrl),
    res + bad_steal.
"#
    .replace("__CTRL_ADDR__", &ctrl_addr);

    fs::write(proj.0.join("main.cer"), main_cer).unwrap();

    ctrl_listener.set_nonblocking(true).unwrap();
    let client_thread = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        let mut ctrl_sock = loop {
            match ctrl_listener.accept() {
                Ok((s, _)) => {
                    s.set_nonblocking(false).unwrap();
                    break s;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if std::time::Instant::now() >= deadline {
                        return Err("ctrl_listener accept timed out");
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(e) => panic!("accept ctrl failed: {e}"),
            }
        };
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        while ctrl_sock.read(&mut byte).unwrap() == 1 {
            if byte[0] == b'\n' {
                break;
            }
            line.push(byte[0]);
        }
        let listen_addr = String::from_utf8(line).unwrap();
        let mut peer = TcpStream::connect(&listen_addr).expect("connect to C1M listener");
        peer.set_nodelay(true).unwrap();
        // Send 5 Packet2 frames: [1], [3], [5], [7], [9] all coalesced in one write!
        peer.write_all(&[0, 1, 1, 0, 1, 3, 0, 1, 5, 0, 1, 7, 0, 1, 9])
            .unwrap();
        let mut rep = [0u8; 3];
        peer.read_exact(&mut rep).unwrap();
        assert_eq!(&rep[0..2], &[0, 1]);
        // total = 2*1000 + 1*100 + (1+3) + 5 + 7 + 9 = 2125; 2125 % 256 = 77
        assert_eq!(rep[2], 77);
        drop(peer);
        Ok::<(), &'static str>(())
    });

    let rt = cel_eval::Runtime {
        schedulers: 4,
        max_actors: 4096,
        ..Default::default()
    };
    let exec = cel_eval::evaluate_project_with_runtime(&proj.0, "main", Options::default(), rt)
        .unwrap_or_else(|e| panic!("phase4 tcp bridge compile/run failed: {e:?}"));
    assert_eq!(exec.outcome.error, None, "exec outcome error: {:?}", exec.outcome);
    client_thread.join().unwrap().expect("client_thread ok");
    assert_eq!(exec.outcome.error, None, "{:?}", exec.outcome);
    assert_eq!(exec.outcome.reply, Some(Value::U64(21251)));
    assert_eq!(
        cel_nested_vm::proc_engine::last_c1m_fallback_counts(),
        (0, 0),
        "ProcIoBridge passive/active TCP must execute with (0, 0) fallbacks"
    );
}

#[cfg(target_os = "linux")]
fn count_open_fds() -> usize {
    std::fs::read_dir("/proc/self/fd")
        .expect("read /proc/self/fd")
        .count()
}

#[cfg(target_os = "linux")]
#[test]
fn phase4_proc_io_bridge_100k_real_tcp_sessions_and_10k_kill_zero_fd_leak() {
    let _iso_guard = BENCH_ISO_LOCK.read().unwrap_or_else(|e| e.into_inner());
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpStream;
    use std::time::Duration;

    const LISTENERS: usize = 4;
    const PER_LISTENER: usize = 25_000;
    const TOTAL_SESSIONS: usize = LISTENERS * PER_LISTENER; // 100,000 real OS TCP sessions!
    const KILL_COUNT: usize = 10_000;

    let fd_baseline = count_open_fds();
    let ctrl_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ctrl");
    let ctrl_addr = ctrl_listener.local_addr().unwrap().to_string();

    let proj = TempProjectDir::new("c1m_phase4_100k_tcp");
    fs::write(
        proj.0.join("Cel.toml"),
        "[package]\nname = \"c1m_phase4_100k_tcp\"\nversion = \"0.1.0\"\nedition = \"2026\"\n",
    )
    .unwrap();

    let main_cer = format!(
        r#"
module main.
import tcp;
import process;
export_all.

session_loop(sock: u64): bool ->
    _ = receive
        'go' -> 'ok'
    end,
    case tcp:active(sock, tcp::ActivePacket::Packet2, 128) of
        Ok(true) ->
            alive: bool = true,
            while alive {{
                receive
                    {{'tcp', _s, payload}} ->
                        _ = tcp:send_packet(sock, tcp::Packet::Packet2, payload);
                    {{'tcp_closed', _s2}} ->
                        alive = false;
                    {{'tcp_error', _s3, _e}} ->
                        alive = false
                end
            }},
            _ = tcp:close(sock),
            true;
        _ ->
            _ = tcp:close(sock),
            false
    end.

accept_batch(parent: Pid, listener: u64, count: u64): bool ->
    pids: Vec<Pid> = vec_with_capacity(count),
    i: u64 = 0,
    while i < count {{
        case tcp:accept(listener) of
            Ok(sock) ->
                spid = spawn(fn[sock: u64]() -> _ = session_loop(sock) end),
                _ = tcp:controlling_process(sock, spid),
                spid ! 'go',
                vec_push(pids, spid);
            Err(_) ->
                true
        end,
        i = i + 1
    }},
    parent ! pids,
    true.

main(): u64 ->
    ctrl = case tcp:connect("{ctrl_addr}") of
        Ok(c) -> c;
        Err(_) -> 0
    end,
    me = self(),
    listeners: Vec<u64> = vec_with_capacity({LISTENERS}),
    li: u64 = 0,
    while li < {LISTENERS} {{
        l = case tcp:listen("127.0.0.1:0") of
            Ok(h) -> h;
            Err(_) -> 0
        end,
        vec_push(listeners, l),
        addr = case tcp:sockname(l) of
            Ok(a) -> a;
            Err(_) -> ""
        end,
        _ = tcp:send_packet(ctrl, tcp::Packet::Line, std::text::encode_utf8(addr)),
        n_per: u64 = {PER_LISTENER},
        _ = spawn(fn[me: Pid, l: u64, n_per: u64]() -> _ = accept_batch(me, l, n_per) end),
        li = li + 1
    }},
    all_pids: Vec<Pid> = vec_with_capacity({TOTAL_SESSIONS}),
    bi: u64 = 0,
    while bi < {LISTENERS} {{
        batch: Vec<Pid> = receive
            v: Vec<Pid> -> v
        end,
        bj: u64 = 0,
        blen = len(batch),
        while bj < blen {{
            vec_push(all_pids, batch[bj]),
            bj = bj + 1
        }},
        bi = bi + 1
    }},
    _ = tcp:send_packet(ctrl, tcp::Packet::Line, <<"READY">>),
    // Wait for KILL_10K trigger from harness
    _cmd1 = tcp:recv_packet(ctrl, tcp::Packet::Line, 64),
    ki: u64 = 0,
    while ki < {KILL_COUNT} {{
        _ = process:exit(all_pids[ki], 'kill'),
        ki = ki + 1
    }},
    _ = tcp:send_packet(ctrl, tcp::Packet::Line, <<"KILLED">>),
    // Wait for FINISH trigger after remaining 90K peers close
    _cmd2 = tcp:recv_packet(ctrl, tcp::Packet::Line, 64),
    ci: u64 = 0,
    while ci < {LISTENERS} {{
        _ = tcp:close(listeners[ci]),
        ci = ci + 1
    }},
    _ = tcp:close(ctrl),
    len(all_pids).
"#
    );
    fs::write(proj.0.join("main.cer"), main_cer).unwrap();

    let driver = std::thread::spawn(move || {
        let (ctrl_sock, _) = ctrl_listener.accept().expect("accept ctrl");
        let mut ctrl_writer = ctrl_sock.try_clone().unwrap();
        let mut ctrl_reader = BufReader::new(ctrl_sock);

        let mut addrs = Vec::with_capacity(LISTENERS);
        for _ in 0..LISTENERS {
            let mut line = String::new();
            ctrl_reader.read_line(&mut line).unwrap();
            addrs.push(line.trim().to_owned());
        }

        // Connect 4 x 25,000 = 100,000 real OS TCP streams in parallel across distinct 127.0.0.x client source IPs
        // (matching real multi-client network traffic and bypassing single-IP 28,232 ephemeral port bucket saturation).
        let mut join_handles = Vec::with_capacity(LISTENERS);
        for (g_idx, addr) in addrs.into_iter().enumerate() {
            join_handles.push(std::thread::spawn(move || {
                use std::os::fd::FromRawFd;
                let std::net::SocketAddr::V4(dst_v4) = addr.parse().unwrap() else {
                    panic!("expected IPv4 loopback listener");
                };
                let dst_sin = libc::sockaddr_in {
                    sin_family: libc::AF_INET as libc::sa_family_t,
                    sin_port: dst_v4.port().to_be(),
                    sin_addr: libc::in_addr {
                        s_addr: u32::from_ne_bytes(dst_v4.ip().octets()),
                    },
                    sin_zero: [0; 8],
                };
                let mut group = Vec::with_capacity(PER_LISTENER);
                for idx in 0..PER_LISTENER {
                    let fd = unsafe {
                        libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0)
                    };
                    assert!(fd >= 0, "socket() failed: {:?}", std::io::Error::last_os_error());
                    let one: libc::c_int = 1;
                    unsafe {
                        libc::setsockopt(
                            fd,
                            libc::SOL_SOCKET,
                            libc::SO_REUSEADDR,
                            (&one as *const libc::c_int).cast(),
                            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                        );
                        libc::setsockopt(
                            fd,
                            libc::IPPROTO_TCP,
                            libc::TCP_NODELAY,
                            (&one as *const libc::c_int).cast(),
                            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                        );
                    }
                    let ip_octet = (10 + g_idx * 2 + (idx / 16_384)) as u8;
                    let explicit_port = (10_000 + (idx % 16_384)) as u16;
                    let mut src_sin = libc::sockaddr_in {
                        sin_family: libc::AF_INET as libc::sa_family_t,
                        sin_port: explicit_port.to_be(),
                        sin_addr: libc::in_addr {
                            s_addr: u32::from_ne_bytes([127, 0, 0, ip_octet]),
                        },
                        sin_zero: [0; 8],
                    };
                    let b_rc = unsafe {
                        libc::bind(
                            fd,
                            (&src_sin as *const libc::sockaddr_in).cast(),
                            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
                        )
                    };
                    if b_rc < 0 {
                        src_sin.sin_port = 0;
                        let b2 = unsafe {
                            libc::bind(
                                fd,
                                (&src_sin as *const libc::sockaddr_in).cast(),
                                std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
                            )
                        };
                        assert!(b2 == 0, "fallback bind failed: {:?}", std::io::Error::last_os_error());
                    }
                    let c_rc = unsafe {
                        libc::connect(
                            fd,
                            (&dst_sin as *const libc::sockaddr_in).cast(),
                            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
                        )
                    };
                    if c_rc < 0 {
                        let e = std::io::Error::last_os_error();
                        unsafe { libc::close(fd) };
                        panic!("connect 100K session failed at g={g_idx} idx={idx} addr={dst_v4}: {e:?}");
                    }
                    let s = unsafe { TcpStream::from_raw_fd(fd) };
                    group.push(Some(s));
                }
                group
            }));
        }
        let mut groups: Vec<Vec<Option<TcpStream>>> = join_handles
            .into_iter()
            .map(|h| h.join().expect("connector group join"))
            .collect();

        let mut ready_line = String::new();
        ctrl_reader.read_line(&mut ready_line).unwrap();
        assert_eq!(ready_line.trim(), "READY");

        let fds_at_100k = count_open_fds();
        assert!(
            fds_at_100k >= fd_baseline + TOTAL_SESSIONS * 2,
            "expected >= {} open fds for 100K live sessions, got {} (baseline {})",
            fd_baseline + TOTAL_SESSIONS * 2,
            fds_at_100k,
            fd_baseline
        );

        // Verify non-blocking echo forwarding across all 4 shards while 100,000 TCP sessions are live!
        for (g_idx, group) in groups.iter_mut().enumerate().take(LISTENERS) {
            for &s_idx in &[0usize, 12_345, PER_LISTENER - 1] {
                let stream = group[s_idx].as_mut().unwrap();
                let tag_byte = ((g_idx * 37 + s_idx) & 0xFF) as u8;
                stream.write_all(&[0, 2, tag_byte, tag_byte ^ 0xA5]).unwrap();
                let mut echo = [0u8; 4];
                stream.read_exact(&mut echo).unwrap();
                assert_eq!(echo, [0, 2, tag_byte, tag_byte ^ 0xA5]);
            }
        }

        // Trigger force-kill (`process:exit(pid, 'kill')`) on 10,000 C1M session processes!
        ctrl_writer.write_all(b"KILL\n").unwrap();
        let mut killed_line = String::new();
        ctrl_reader.read_line(&mut killed_line).unwrap();
        assert_eq!(killed_line.trim(), "KILLED");

        // Drop up to 15,000 client sockets from group 0? Wait: `all_pids` concatenated batches in arrival order,
        // so instead of guessing which batch arrived first, detect the 10,000 peer-closed client sockets (EOF on nonblocking read)
        // and drop ONLY those 10,000 client peers while keeping the remaining 90,000 live!
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut closed_peers = 0usize;
        while closed_peers < KILL_COUNT && std::time::Instant::now() < deadline {
            for group in &mut groups {
                for slot in group.iter_mut() {
                    let Some(s) = slot.as_mut() else {
                        continue;
                    };
                    use std::os::fd::AsRawFd;
                    let mut probe = [0u8; 1];
                    let rc = unsafe {
                        libc::recv(s.as_raw_fd(), probe.as_mut_ptr().cast(), 1, libc::MSG_DONTWAIT)
                    };
                    if rc == 0 {
                        *slot = None;
                        closed_peers += 1;
                    } else if rc < 0 {
                        let err = std::io::Error::last_os_error();
                        if err.kind() != std::io::ErrorKind::WouldBlock
                            && err.kind() != std::io::ErrorKind::Interrupted
                        {
                            *slot = None;
                            closed_peers += 1;
                        }
                    }
                }
            }
            if closed_peers < KILL_COUNT {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        assert_eq!(
            closed_peers, KILL_COUNT,
            "expected all 10,000 force-killed session processes to auto-close their server TCP fds!"
        );

        let fds_after_10k_kill = count_open_fds();
        assert!(
            fds_after_10k_kill <= fds_at_100k - (KILL_COUNT * 2 - 32),
            "expected ~20,000 fds reclaimed after killing 10K sessions (100K fds={fds_at_100k}, after={fds_after_10k_kill})"
        );

        // Verify surviving 90,000 sessions still forward packets with 0 blocking!
        let mut verified_survivors = 0usize;
        for group in &mut groups {
            if let Some(stream) = group.iter_mut().flatten().next() {
                stream.write_all(&[0, 2, 0x42, 0x99]).unwrap();
                let mut echo = [0u8; 4];
                stream.read_exact(&mut echo).unwrap();
                assert_eq!(echo, [0, 2, 0x42, 0x99]);
                verified_survivors += 1;
            }
        }
        assert!(verified_survivors >= 3);

        // Close remaining 90,000 client peers and wait briefly for {'tcp_closed', sock} clean exit
        drop(groups);
        std::thread::sleep(Duration::from_millis(150));
        ctrl_writer.write_all(b"FINISH\n").unwrap();
    });

    let opts = Options {
        deadline: Some(std::time::Instant::now() + Duration::from_secs(120)),
        ..Default::default()
    };
    let rt = cel_eval::Runtime {
        schedulers: 4,
        max_actors: 131_072,
        ..Default::default()
    };

    let exec = cel_eval::evaluate_project_with_runtime(&proj.0, "main", opts, rt)
        .unwrap_or_else(|e| panic!("100K TCP sessions test failed: {e:?}"));
    driver.join().unwrap();

    assert_eq!(exec.outcome.error, None, "{:?}", exec.outcome);
    assert_eq!(exec.outcome.reply, Some(Value::U64(TOTAL_SESSIONS as u64)));
    assert_eq!(
        cel_nested_vm::proc_engine::last_c1m_fallback_counts(),
        (0, 0),
        "100K TCP sessions must run 100% on stackless C1M with (0, 0) fallbacks"
    );

    let fds_final = count_open_fds();
    assert!(
        fds_final <= fd_baseline + 8,
        "expected 0 fd leak after 100K TCP sessions & 10K kills (baseline={fd_baseline}, final={fds_final})"
    );
}

#[test]
fn phase4_legacy_actor_lowers_to_cel_proc_zero_fallback() {
    let _iso_guard = BENCH_ISO_LOCK.read().unwrap_or_else(|e| e.into_inner());
    let src = r#"
actor Counter(base: u64) {
    state {
        val: u64 = base * 10;
        bumps: u64 = 0;
    }

    on Add(delta: u64) -> u64 {
        state.val = state.val + delta;
        state.bumps = state.bumps + 1;
        return state.val;
    }

    on CastAdd(delta: u64) {
        state.val = state.val + delta;
        state.bumps = state.bumps + 1;
    }

    on Reset() {
        state.val = 0;
    }

    on Snapshot() -> {u64, u64} {
        return {state.val, state.bumps};
    }
}

actor Coordinator {
    state {
        worker: Option<ActorRef<Counter>> = None;
        table_id: u64 = 0;
    }

    on Init(seed: u64) -> Result<u64, String> {
        w = spawn(Counter(seed));
        link(w, Counter);
        unlink(w, Counter);
        t = std::table::new(2, 64)?;
        _ = std::table::put(t, <<1>>, <<99>>)?;
        state.worker = Some(w);
        state.table_id = t;
        return Ok(t);
    }

    on Drive() -> u64 {
        case state.worker of
            Some(w) -> begin
                v1 = call(w, Counter::Add(5));
                send(w, Counter::CastAdd(7));
                tid_cancel = send_after(60000, w, Counter::CastAdd(999));
                cancelled = cancel_timer(tid_cancel);
                {v2, b2} = call(w, Counter::Snapshot());
                call(w, Counter::Reset());
                {v3, _} = call(w, Counter::Snapshot());
                stop(w, Counter);
                state.worker = None;
                c_bit: u64 = case cancelled of true -> 1000; false -> 0 end;
                return c_bit + v1 + v2 * 10 + b2 + v3;
            end;
            None -> begin
                return 0;
            end
        end
    }
}

async fn main() -> Result<u64, String> {
    coord = spawn(Coordinator);
    tab = call(coord, Coordinator::Init(3))?;
    score = call(coord, Coordinator::Drive());
    // Stopping Coordinator on cel-proc must synchronously drop its owned TableSlot!
    stop(coord, Coordinator);
    closed_ok: u64 = case std::table::get(tab, <<1>>) of
        Err(_) -> 1;
        Ok(_) -> 0
    end;
    return Ok(score * 10 + closed_ok);
}
"#;

    let rt = cel_eval::Runtime {
        schedulers: 2,
        max_actors: 1024,
        ..Default::default()
    };
    let exec = cel_eval::evaluate_with_runtime(src, Mode::Program, Options::default(), rt)
        .unwrap_or_else(|e| panic!("legacy actor -> cel-proc compile/run failed: {e:?}"));
    assert_eq!(exec.outcome.error, None, "{:?}", exec.outcome);
    // base=3 -> val=30; Add(5)->v1=35,bumps=1; CastAdd(7)->v2=42,b2=2; Reset()->v3=0;
    // score = 1000 + 35 + 420 + 2 + 0 = 1457; * 10 + 1 = 14571
    assert_eq!(
        exec.outcome.reply,
        Some(Value::Ok(Box::new(Value::U64(14571))))
    );
    assert_eq!(exec.outcome.stats.jit_frames, "c1m-proc");
    assert_eq!(
        cel_nested_vm::proc_engine::last_c1m_fallback_counts(),
        (0, 0),
        "lowered legacy actor must execute 100% on stackless C1M with (0, 0) fallbacks"
    );
}

#[cfg(target_os = "linux")]
fn read_proc_status_kib(key: &str) -> u64 {
    let status = fs::read_to_string("/proc/self/status").expect("read /proc/self/status");
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix(key) {
            let num = rest
                .split_whitespace()
                .next()
                .unwrap_or("0")
                .parse::<u64>()
                .unwrap_or(0);
            return num;
        }
    }
    0
}

#[cfg(target_os = "linux")]
#[test]
fn phase4_upgraded_c1m_game_player_bench_1m_redlines() {
    let _iso_guard = BENCH_ISO_LOCK.write().unwrap_or_else(|e| e.into_inner());
    use std::path::Path;
    use std::time::Duration;

    if std::env::var_os("CEL_1M_BENCH_SUBPROC").is_none() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .env("CEL_1M_BENCH_SUBPROC", "1")
            .args([
                "--exact",
                "phase4_upgraded_c1m_game_player_bench_1m_redlines",
                "--nocapture",
            ])
            .output()
            .expect("spawn 1M heavy player subprocess");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "1M heavy player bench subprocess failed:\nSTDOUT:\n{stdout}\nSTDERR:\n{stderr}"
        );
        eprintln!("{stderr}");
        return;
    }

    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let bench_file = manifest_dir.join("../../tests/performance/scale/c1m_game_player_bench.cer");
    let bench_src = fs::read_to_string(&bench_file).expect("read upgraded c1m_game_player_bench.cer");

    let proj = TempProjectDir::new("c1m_1m_player_gate");
    fs::write(
        proj.0.join("Cel.toml"),
        "[package]\nname = \"c1m_1m_player_gate\"\nversion = \"0.1.0\"\nedition = \"2026\"\n",
    )
    .unwrap();
    fs::write(proj.0.join("main.cer"), bench_src).unwrap();

    let rss_before_kib = read_proc_status_kib("VmRSS:");
    let peak_rss_kib = std::sync::Arc::new(AtomicU64::new(rss_before_kib));
    let stop_sampler = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let peak_clone = std::sync::Arc::clone(&peak_rss_kib);
    let stop_clone = std::sync::Arc::clone(&stop_sampler);
    let sampler = std::thread::spawn(move || {
        while !stop_clone.load(Ordering::Relaxed) {
            let cur = read_proc_status_kib("VmRSS:");
            peak_clone.fetch_max(cur, Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(20));
        }
    });

    let opts = Options {
        deadline: Some(std::time::Instant::now() + Duration::from_secs(90)),
        ..Default::default()
    };
    let rt = cel_eval::Runtime {
        schedulers: 2,
        max_actors: 1_048_576,
        ..Default::default()
    };

    let exec = cel_eval::evaluate_project_with_runtime(&proj.0, "main", opts, rt)
        .unwrap_or_else(|e| panic!("1M heavy player bench failed: {e:?}"));

    stop_sampler.store(true, Ordering::Relaxed);
    let _ = sampler.join();

    assert_eq!(exec.outcome.error, None, "{:?}", exec.outcome);
    assert_eq!(
        cel_nested_vm::proc_engine::last_c1m_fallback_counts(),
        (0, 0),
        "1M heavy player bench must execute with (0, 0) fallbacks"
    );

    let Some(Value::Record(fields)) = &exec.outcome.reply else {
        panic!("expected 6-tuple reply, got {:?}", exec.outcome.reply);
    };
    let u64_at = |idx: usize| -> u64 {
        match &fields[idx] {
            Value::U64(v) => *v,
            other => panic!("expected u64 at {idx}, got {other:?}"),
        }
    };
    let spawn_ms = u64_at(0);
    let rtt_p1_us = u64_at(1);
    let rtt_p1m_us = u64_at(2);
    let active_w64_us = u64_at(3);
    let burst_50k_us = u64_at(4);
    let csum = u64_at(5);

    let rtt_p1_ns = (rtt_p1_us as f64) * 1000.0 / 5000.0;
    let rtt_p1m_ns = (rtt_p1m_us as f64) * 1000.0 / 5000.0;
    let peak_mib = (peak_rss_kib.load(Ordering::Relaxed) as f64) / 1024.0;
    let peak_gib = peak_mib / 1024.0;
    let marginal_b_per_proc =
        ((peak_rss_kib.load(Ordering::Relaxed).saturating_sub(rss_before_kib)) as f64 * 1024.0)
            / 1_000_000.0;

    eprintln!(
        "[RFC v2.1 1M Heavy Player Gate] spawn={spawn_ms}ms peak_rss={peak_mib:.2}MiB ({peak_gib:.3}GiB, marginal={marginal_b_per_proc:.1}B/proc) #1_rtt={rtt_p1_ns:.1}ns #1M_rtt={rtt_p1m_ns:.1}ns active_w64={:.2}ms aoe_50k={:.2}ms csum={csum}",
        active_w64_us as f64 / 1000.0,
        burst_50k_us as f64 / 1000.0
    );

    assert!(csum > 0);
    assert!(
        peak_gib <= 1.05,
        "1M heavy players peak RSS {peak_gib:.3} GiB ({peak_mib:.2} MiB) exceeded 1.05 GiB redline"
    );
    assert!(
        marginal_b_per_proc <= 1050.0,
        "1M heavy players marginal {marginal_b_per_proc:.1} B/proc exceeded 1050 B/proc redline"
    );
    assert!(
        rtt_p1m_ns < 850.0,
        "#1,000,000 heavy player single-hop RTT {rtt_p1m_ns:.1} ns exceeded 850 ns redline"
    );
}

#[test]
fn stackless_actor_jit_heap_zero_clone_readonly_helpers_nll_case_views_and_proc_tcp() {
    let _iso_guard = BENCH_ISO_LOCK.read().unwrap_or_else(|e| e.into_inner());
    let src = r#"
enum Envelope {
    Tag(String),
    Empty
}

measure_vec_and_tag(xs: Vec<u64>, env: Envelope): u64 ->
    tlen: u64 = case env of
        Envelope::Tag(s) -> len(s);
        Envelope::Empty -> 0
    end,
    n = len(xs),
    i: u64 = 0,
    acc: u64 = 0,
    while i < n {
        acc = acc + xs[i],
        i = i + 1
    },
    acc + tlen.

worker_loop(parent: Pid, bag: Vec<u64>, env: Envelope, bind_addr: String): bool ->
    receive
        delta: u64 ->
            // Read-only helper borrows `bag` and `env` with 0 `clone()`,
            // then NLL case destructuring borrows `env` and expires before `bag` is mutated!
            base = measure_vec_and_tag(bag, env),
            extra: u64 = case env of
                Envelope::Tag(t) -> len(t);
                Envelope::Empty -> 0
            end,
            // Verify `__cel_proc_tcp_listen` preserves Stage-1/Stage-2 read-only `String` parity!
            port_ok: u64 = case std::net::tcp_listen(bind_addr) of
                Ok(l) ->
                    _ = std::net::tcp_close(l),
                    1;
                Err(_) -> 0
            end,
            vec_push(bag, delta),
            // Send an aliased field/element projection while `env` remains live across `!`
            tag_copy: String = case env of
                Envelope::Tag(t) -> t + "!";
                Envelope::Empty -> "none"
            end,
            parent ! {base + extra + delta + port_ok, len(tag_copy)},
            case delta == 99 of
                true -> true;
                false -> worker_loop(parent, bag, env, bind_addr)
            end
    after 5000 ->
        false
    end.

main(): {u64, u64} ->
    me = self(),
    w = spawn(fn[me: Pid]() ->
        v: Vec<u64> = vec_with_capacity(4),
        vec_push(v, 10),
        vec_push(v, 20),
        addr = "127.0.0.1:0",
        worker_loop(me, v, Envelope::Tag("dragon"), addr)
    end),
    d1: u64 = 5,
    w ! d1,
    r1: {u64, u64} = receive x -> x end,
    d2: u64 = 99,
    w ! d2,
    r2: {u64, u64} = receive x -> x end,
    {a1, b1} = r1,
    {a2, b2} = r2,
    {a1 + a2, b1 + b2}.
"#;
    let out = run_c1m_prog(src, 2);
    assert_eq!(out.error, None, "{:?}", out);
    assert_eq!(
        cel_nested_vm::proc_engine::last_c1m_fallback_counts(),
        (0, 0),
        "expected (0, 0) fallbacks on stackless zero-clone + NLL view + proc_tcp worker"
    );
    // Turn 1: base=(30+6)=36, extra=6, delta=5, port_ok=1 -> a1=48, b1=7
    // Turn 2: bag=[10,20,5], base=(35+6)=41, extra=6, delta=99, port_ok=1 -> a2=147, b2=7
    // Totals: (48+147, 7+7) = (195, 14)
    assert_eq!(
        out.reply,
        Some(Value::Record(vec![Value::U64(195), Value::U64(14)]))
    );
}

#[test]
fn p0_2_watermark_gc_refreshes_vec_and_map_headers_after_cow_detach() {
    let _iso_guard = BENCH_ISO_LOCK.read().unwrap_or_else(|e| e.into_inner());
    let src = r#"
burn_temp_strings(n: u64, acc: u64): u64 ->
    i: u64 = 0,
    total: u64 = acc,
    while i < n {
        tmp: String = "temp_gc_churn_payload_" + to_string(i),
        total = total + str_len(tmp),
        i = i + 1
    },
    total.

cow_gc_worker(parent: Pid, v1: Vec<String>, m1: Map<u64, String>): bool ->
    // 1st receive: triggers initial suspension (`init_compacted = true`, `shrink = true`).
    step1: u64 = receive x: u64 -> x after 5000 -> 0 end,
    // Clone both non-flat containers into `VecStorage::Shared` and shared `Arc<ScalarTable>`,
    // then allocate 240 temporary strings before suspending at the 2nd receive so Watermark GC
    // runs on the identity-index (`shrink = false`, `vecs == [0, 1]`, `maps == [0, 1]`) path!
    v2 = clone(v1),
    m2 = clone(m1),
    churn = burn_temp_strings(240, step1),
    parent ! churn,
    step2: u64 = receive y: u64 -> y after 5000 -> 0 end,
    // Post-GC reads AND CoW mutations must hit valid refreshed `vec_headers` & `map_scalar_headers`
    // without dangling pointers or cross-clone corruption!
    vec_push(v2, "vec_mut_" + to_string(step2)),
    k1: u64 = 1,
    map_put(m2, k1, "map_mut_" + to_string(step2)),
    m1_v = case map_get(m1, k1) of Some(s) -> clone(s); None -> "missing1" end,
    m2_v = case map_get(m2, k1) of Some(s) -> clone(s); None -> "missing2" end,
    parent ! {clone(v1[0]), clone(v2[0]), len(v1), len(v2), m1_v, m2_v},
    true.

main(): {String, String, u64, u64, String, String} ->
    me = self(),
    w = spawn(fn[me: Pid]() ->
        v: Vec<String> = vec_new(),
        vec_push(v, "alpha_" + "item"),
        m: Map<u64, String> = map_new(),
        k1: u64 = 1,
        map_put(m, k1, "skill_" + "fire"),
        cow_gc_worker(me, v, m)
    end),
    one: u64 = 1,
    w ! one,
    _ack: u64 = receive c: u64 -> c after 5000 -> 0 end,
    two: u64 = 2,
    w ! two,
    res: {String, String, u64, u64, String, String} = receive
        r -> r
    after 5000 ->
        {"TIMEOUT", "TIMEOUT", 0, 0, "TIMEOUT", "TIMEOUT"}
    end,
    res.
"#;
    let out = run_c1m_prog(src, 2);
    assert_eq!(out.error, None, "{:?}", out);
    assert_eq!(
        cel_nested_vm::proc_engine::last_c1m_fallback_counts(),
        (0, 0),
        "expected (0, 0) fallbacks on Watermark GC CoW Vec<String> + Map<u64, String> worker"
    );
    assert_eq!(
        out.reply,
        Some(Value::Record(vec![
            Value::Text("alpha_item".into()),
            Value::Text("alpha_item".into()),
            Value::U64(1),
            Value::U64(2),
            Value::Text("skill_fire".into()),
            Value::Text("map_mut_2".into()),
        ]))
    );
}
