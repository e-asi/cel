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
            it = clone(loot[idx]),
            vec_push(bag, it),
            merge_loot(bag, loot, idx + 1)
    end.

bag_score(bag: Vec<BagItem>, idx: u64, acc: u64): u64 ->
    case idx >= len(bag) of
        true -> acc;
        false ->
            it = clone(bag[idx]),
            bag_score(bag, idx + 1, acc + it.item_id * it.count + it.grade)
    end.

step_player(st: PlayerState, cmd: GameCmd): PlayerState ->
    skey = cmd.skill_key,
    new_bag = merge_loot(st.bag, cmd.loot, 0),
    skills_mut = st.skills,
    prev_lv = maps:get_or(clone(skills_mut), clone(skey), 0),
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
    blen = len(clone(st.bag)),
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
            tmp_s = clone(tag) + "_ephemeral_garbage_string_payload_for_watermark_gc_test",
            tmp_v: Vec<u64> = vec_with_capacity(16),
            vec_push(tmp_v, seed + i),
            vec_push(tmp_v, len(tmp_s)),
            cur = maps:get_or(clone(m), "hot", 0),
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
    hlen = len(clone(st.hist)),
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
    vsum = sum_vec(clone(r.items), 0, 0),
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
            vsum = sum_vec(clone(r.items), 0, 0),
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
