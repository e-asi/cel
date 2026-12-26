//! Runtime regression sources. Compilation does not execute Actors or timers.
use super::*;
use crate::shell::{Config, Session};
use celc_mir::sum_layout::Value;
fn run(source:&str)->Execution{
 let execution=evaluate_with_runtime(source,Mode::Program,Options::default(),Runtime::default()).unwrap();
 assert_eq!(execution.outcome.error,None);execution
}
#[test]
fn gen_server_call_preserves_reply_types_and_timeout() {
 let source=r#"
 actor Worker {
  Echo(value: i64):i64 -> value .
  Slow():i64 -> timer=make_ref(), receive(timer,Worker::Slow,30), 9 .
 }
 main(): bool ->
    worker = spawn(Worker),
    ok: Result<i64,std_gen_server::CallError> = std_gen_server:call(worker,Worker::Echo(42)),
    slow: Result<i64,std_gen_server::CallError> = std_gen_server:call(worker,Worker::Slow(),0),
    success = case ok of Ok(n) -> n == 42; _ -> false end,
    timed_out = case slow of Err(std_gen_server::CallError::Timeout) -> true; _ -> false end,
    stop(worker, Worker),
    closed: Result<i64,std_gen_server::CallError> = std_gen_server:call(worker,Worker::Echo(7)),
    exited = case closed of Err(std_gen_server::CallError::Exit(_)) -> true; _ -> false end,
    success andalso timed_out andalso exited.
 "#;
 assert_eq!(run(source).outcome.reply, Some(Value::Bool(true)));
 assert_eq!(run(&source.replace("std_gen_server", "gen_server")).outcome.reply, Some(Value::Bool(true)));
 assert_eq!(run(&source.replace("std_gen_server", "gen_server")).outcome.reply, Some(Value::Bool(true)));
 let invalid=source.replace("Worker::Echo(42)", "Worker::Echo(true)");
 assert!(evaluate(&invalid,Mode::Program,Options::default()).is_err());
}

#[test]
fn request_refs_receive_later_reply_without_discarding_older_one(){
 let returned=run(include_str!("../../../examples/receive-ref/main.cer"));
 assert_eq!(returned.outcome.reply,Some(Value::Ok(Box::new(Value::Some(Box::new(Value::I64(40)))))));
 assert_eq!(returned.outcome.output,b"1");
}
#[test]
fn two_messages_with_one_ref_keep_original_fifo(){
 let returned=run(include_str!("../../../examples/receive-ref/post.cer"));
 assert_eq!(returned.outcome.reply,Some(Value::Ok(Box::new(Value::Some(Box::new(Value::I64(78)))))));
}
#[test]
fn timeout_does_not_cancel_or_consume_a_late_reply(){
 let source=include_str!("../../../examples/receive-ref/timeout.cer");
 let returned=run(source);
 assert_eq!(returned.outcome.reply,Some(Value::Record(vec![Value::Ok(Box::new(Value::None)),Value::Ok(Box::new(Value::Some(Box::new(Value::I64(9)))))])));
}

#[test]
fn receive_clauses_handle_timeout_and_then_receive_the_late_reply_in_an_actor(){
 let returned=run(include_str!("../../../examples/receive-ref/clauses.cer"));
 assert_eq!(returned.outcome.reply,Some(Value::Ok(Box::new(Value::I64(42)))));
}

#[test]
fn receive_clauses_keep_request_failure_distinct_from_timeout(){
 let source=r#"
 actor Worker {
  Fail():i64 -> assert(false), 0 .
 }
 main():i64 ->
  worker=spawn(Worker),
  reference=request(worker,Worker::Fail()),
  alias=clone(reference),
  result=receive alias of
   _ -> 0;
   Err(reason) -> begin assert(len(reason)>0), 42 end
  after 1000 -> 1 end,
  result
 .
 "#;
 assert_eq!(run(source).outcome.reply,Some(Value::I64(42)));
}

#[test]
fn receive_reply_guards_fall_through_without_running_nonmatching_guards() {
    let execution = run(include_str!("../../../examples/receive-ref/guards.cer"));
    assert_eq!(execution.outcome.reply, Some(Value::I64(42)));
    assert_eq!(execution.outcome.output, b"first;second;");
}

#[test]
fn receive_reply_patterns_keep_timeout_failure_and_business_err_separate() {
    let execution = run(r#"
        actor Worker {
            Reply(): Result<{i64, i64}, i64> -> Err(42) .
            Fail(): Option<i64> -> assert(false), None() .
        }
        check(n: i64): bool ->
            std::time::sleep_ms(0),
            n > 0
        .
        unexpected(value: Result<{i64, i64}, i64>): bool ->
            assert(false),
            true
        .
        main(): Result<{i64, i64, i64}, String> ->
            worker = spawn(Worker),
            reference = request(worker, Worker::Reply()),
            value = receive reference of
                Ok({a, a}) when check(a) -> 0;
                Ok({a, b}) -> a + b;
                Err(n) when check(n) -> n;
                Err(_) -> 0
            after 1000 -> -1 end,

            missing = make_ref(),
            timeout = receive missing, Worker::Reply of
                payload when unexpected(payload) -> -1;
                _ -> -2
            after 0 -> 2 end,

            failed = request(worker, Worker::Fail()),
            fault = receive failed of
                Some(n) when n > 0 -> n;
                _ -> -1;
                Err(reason) -> begin assert(len(reason) > 0), 3 end
            after 1000 -> -2 end,
            Ok({value, timeout, fault})
        .
    "#);
    assert_eq!(execution.outcome.reply, Some(Value::Ok(Box::new(Value::Record(vec![
        Value::I64(42), Value::I64(2), Value::I64(3),
    ])))));
}

#[test]
fn receive_reply_patterns_and_guards_are_checked_in_shell() {
    let config = Config {
        module_root: concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples/receive-ref").into(),
        request_timeout: std::time::Duration::from_secs(2),
        ..Default::default()
    };
    let mut shell = Session::new(config).unwrap();
    shell.submit("expected = 42").unwrap();
    shell.load_module("guards").unwrap();
    shell.submit("worker = spawn(Worker)").unwrap();
    shell.submit("reference = request(worker, Worker::Reply(expected))").unwrap();
    shell.submit("alias = clone(reference)").unwrap();
    assert!(shell.drop_binding("reference"));
    let source = r#"
        answer = receive alias of
            Some(n) when n < 0 -> 0;
            value when case value of Some(n) -> n == 0; None -> true end -> 1;
            Some(n) when n == expected -> n;
            _ -> -1;
            Err(reason) -> -2
        after 1000 -> -3 end,
        answer
    "#;
    let execution = shell.submit(source).unwrap();
    assert_eq!(execution.outcome.error, None);
    assert_eq!(execution.outcome.reply, Some(Value::I64(42)));
    assert_eq!(shell.submit("answer").unwrap().outcome.reply, Some(Value::I64(42)));
    assert!(shell.bindings().iter().any(|(name, _)| *name == "worker"));
    assert!(!shell.bindings().iter().any(|(name, _)| matches!(*name, "reference" | "n" | "value")));

    for branches in ["Some(n) when n > 0 -> n", "Some(n) when n -> n; _ -> 0"] {
        let source = format!("receive alias of {branches} after 0 -> 0 end");
        assert!(shell.submit(&source).is_err(), "accepted {source}");
    }
}

#[test]
fn shell_actor_state_and_late_ref_replies_survive_submissions_and_reload() {
    let mut shell = Session::new(Config {
        module_root: concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples/receive-ref").into(),
        ..Default::default()
    }).unwrap();
    shell.load_module("guards").unwrap();
    shell.submit("worker = spawn(Worker)").unwrap();
    shell.submit("r = request(worker, Worker::Delayed(42, 500))").unwrap();
    let receive = |milliseconds| format!("receive r of Some(n) when n > 0 -> n; _ -> -1; Err(reason) -> -2 after {milliseconds} -> 0 end");
    assert_eq!(shell.submit(&receive(0)).unwrap().outcome.reply, Some(Value::I64(0)));
    shell.reload_modules().unwrap();
    assert_eq!(shell.submit(&receive(2000)).unwrap().outcome.reply, Some(Value::I64(42)));
    assert_eq!(shell.submit(&receive(0)).unwrap().outcome.reply, Some(Value::I64(0)));

    for (increment, total) in [(20, 20), (22, 42)] {
        shell.submit(&format!("r = request(worker, Worker::Add({increment}))")).unwrap();
        let failed = shell.submit("r = make_ref(), assert(false)").unwrap();
        assert!(failed.outcome.error.is_some());
        assert_eq!(shell.submit(&receive(1000)).unwrap().outcome.reply, Some(Value::I64(total)));
    }

    shell.submit("stop(worker, Worker)").unwrap();
    assert!(shell.submit("request(worker, Worker::Reply(1))").unwrap().outcome.error.is_some());
    shell.submit("worker = spawn(Worker)").unwrap();
    shell.submit("r = request(worker, Worker::Delayed(1, 10000))").unwrap();
    let reset_started = std::time::Instant::now();
    shell.reset();
    assert!(reset_started.elapsed() < std::time::Duration::from_secs(5));
    assert!(shell.bindings().is_empty());
    assert!(shell.submit(&receive(0)).is_err());
}

#[test]
fn shell_inline_actor_definitions_survive_loading_modules_and_redefinition() {
    let mut shell = Session::new(Config::default()).unwrap();
    let counter = |multiplier, initial| format!(r#"
        actor Counter {{
            state {{ total: i64 = {initial} }}
            Add(amount: i64): i64 ->
                scale = fn(n: i64): i64 -> n * {multiplier} end,
                state.total += scale(amount),
                state.total
            .
        }}
    "#);
    shell.submit(&counter(1, 0)).unwrap();
    assert!(shell.definitions().contains(&"actor Counter"));
    shell.submit("counter = spawn(Counter)").unwrap();
    shell.submit("peer = spawn(Counter)").unwrap();
    shell.submit("r = request(counter, Counter::Add(20))").unwrap();
    shell.load_module("std.list").unwrap();

    let receive = "receive r of total when total > 0 -> total; _ -> 0; Err(reason) -> -1 after 1000 -> -2 end";
    let first = shell.submit(receive).unwrap().outcome;
    assert_eq!(first.reply, Some(Value::I64(20)));
    assert_eq!(first.stats.backend, "cranelift-jit");
    assert!(shell.submit("actor Counter { state { total: i64 = 0 } Add(amount: i64): bool -> true . }").is_err());
    assert!(shell.submit("actor Counter { state { total: i64 = 0, extra: i64 = 1 } Add(amount: i64): i64 -> amount . }").is_err());
    assert!(shell.submit("actor Broken { Reply(): i64 -> true . }").is_err());
    assert!(!shell.definitions().contains(&"actor Broken"));
    shell.submit("r = request(counter, Counter::Add(1))").unwrap();
    assert_eq!(shell.submit(receive).unwrap().outcome.reply, Some(Value::I64(21)));

    shell.submit(&counter(2, 100)).unwrap();
    shell.submit("r = request(counter, Counter::Add(22))").unwrap();
    assert_eq!(shell.submit(receive).unwrap().outcome.reply, Some(Value::I64(65)));
    shell.submit("r = request(peer, Counter::Add(21))").unwrap();
    assert_eq!(shell.submit(receive).unwrap().outcome.reply, Some(Value::I64(42)));
    shell.submit("fresh = spawn(Counter)").unwrap();
    shell.submit("r = request(fresh, Counter::Add(21))").unwrap();
    assert_eq!(shell.submit(receive).unwrap().outcome.reply, Some(Value::I64(142)));
    shell.reset();
    assert!(!shell.definitions().contains(&"actor Counter"));
}

#[test]
fn shell_redefinition_switches_queued_turns_and_preserves_the_parked_turn() {
    let mut shell = Session::new(Config::default()).unwrap();
    let counter = |factor| format!(r#"
        actor Counter {{
            state {{ total: i64 = 0 }}
            Release(value: i64): i64 -> value .
            Hold(latch: ActorRef<Latch>, token: Ref): i64 ->
                send(latch, Latch::Mark()),
                amount = receive token, Counter::Release of
                    value -> value;
                    Err(reason) -> -100
                after 10000 -> -200 end,
                state.total += amount * {factor},
                state.total
            .
            Add(amount: i64): i64 ->
                state.total += amount * {factor},
                state.total
            .
        }}
    "#);
    shell.submit("actor Latch { state { ready: bool = false } Mark() -> state.ready = true . Seen(): bool -> state.ready . }").unwrap();
    shell.submit(&counter(1)).unwrap();
    for source in ["latch = spawn(Latch)", "worker = spawn(Counter)", "token = make_ref()",
                   "parked = request(worker, Counter::Hold(latch, token))"] {
        assert_eq!(shell.submit(source).unwrap().outcome.error, None);
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let execution = shell.submit("call(latch, Latch::Seen())").unwrap();
        assert_eq!(execution.outcome.error, None);
        if execution.outcome.reply == Some(Value::Bool(true)) { break; }
        assert!(std::time::Instant::now() < deadline, "old Handler did not start");
    }
    assert_eq!(shell.submit("queued = request(worker, Counter::Add(11))").unwrap().outcome.error, None);
    shell.submit(&counter(2)).unwrap();
    assert_eq!(shell.submit("post(worker, token, Counter::Release(20))").unwrap().outcome.error, None);
    for (name, expected) in [("parked", 20), ("queued", 42)] {
        let source = format!("receive {name} of value -> value; Err(reason) -> -1 after 2000 -> -2 end");
        assert_eq!(shell.submit(&source).unwrap().outcome.reply, Some(Value::I64(expected)));
    }
}

#[test]
fn shell_state_migration_waits_for_the_current_handler_and_keeps_queued_replies() {
    let mut shell = Session::new(Config::default()).unwrap();
    let source = r#"
        actor Counter {
            state { total: i64 = 0 }
            Hold(latch: ActorRef<Latch>): i64 ->
                send(latch, Latch::Mark()),
                std::time::sleep_ms(1000),
                state.total += 20,
                state.total
            .
            Add(n: i64): i64 -> state.total += n, state.total .
        }
    "#;
    shell.submit("actor Latch { state { ready: bool = false } Mark() -> state.ready = true . Seen(): bool -> state.ready . }").unwrap();
    shell.submit(source).unwrap();
    shell.submit("latch = spawn(Latch)").unwrap();
    shell.submit("worker = spawn(Counter)").unwrap();
    shell.submit("running = request(worker, Counter::Hold(latch))").unwrap();
    let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let execution = shell.submit("call(latch, Latch::Seen())").unwrap();
        assert_eq!(execution.outcome.error, None);
        if execution.outcome.reply == Some(Value::Bool(true)) { break; }
        assert!(std::time::Instant::now() < until, "old Handler did not start");
    }
    shell.submit("queued = request(worker, Counter::Add(11))").unwrap();
    let next = source.replace("actor Counter", "actor Counter version 2")
        .replace("total: i64 = 0", "total: i64 = 0, bonus: i64 = 1")
        .replace("state.total += n,", "state.total += n * 2 + state.bonus,");
    shell.submit(&next).unwrap();
    for (name, expected) in [("running", 20), ("queued", 43)] {
        let source = format!("receive {name} of value -> value; Err(reason) -> -1 after 2000 -> -2 end");
        assert_eq!(shell.submit(&source).unwrap().outcome.reply, Some(Value::I64(expected)));
    }
}

#[test]
fn shell_redefinition_checks_live_generic_actors_without_a_saved_handle() {
    let mut shell = Session::new(Config::default()).unwrap();
    shell.submit("actor Worker<T> { Echo(value: T): T -> value . }").unwrap();
    shell.submit("worker = spawn(Worker::<i64>)").unwrap();
    shell.submit("pending = request(worker, Worker::<i64>::Echo(42))").unwrap();
    assert!(shell.drop_binding("worker"));
    assert!(shell.submit("actor Worker<T> { Echo(value: T): bool -> true . }").is_err());
    shell.submit("actor Worker<T> { Echo(value: T): T -> clone(value) . }").unwrap();
    let execution = shell.submit("receive pending of value -> value; Err(reason) -> -1 after 1000 -> -2 end").unwrap();
    assert_eq!(execution.outcome.reply, Some(Value::I64(42)));
}

#[test]
fn shell_state_migration_applies_defaults_and_explicit_type_changes() {
    let mut shell = Session::new(Config::default()).unwrap();
    shell.submit(r#"
        actor Counter {
            state { total: i64 = 0 }
            Add(n: i64): i64 -> state.total += n, state.total .
            Read(): {i64, i64} -> {state.total, 0} .
        }
    "#).unwrap();
    shell.submit("worker = spawn(Counter)").unwrap();
    shell.submit("pending = request(worker, Counter::Add(20))").unwrap();
    let read = |shell: &mut Session| {
        let execution = shell.submit("call(worker, Counter::Read())").unwrap();
        assert_eq!(execution.outcome.error, None);
        execution.outcome.reply
    };
    let pair = |left, right| Some(Value::Record(vec![Value::I64(left), Value::I64(right)]));
    assert_eq!(read(&mut shell), pair(20, 0));

    shell.submit(r#"
        actor Counter version 2 {
            state { total: i64 = 100, bonus: i64 = 2 }
            Add(n: i64): i64 -> state.total += n, state.total .
            Read(): {i64, i64} -> {state.total, state.bonus} .
        }
    "#).unwrap();
    assert_eq!(read(&mut shell), pair(20, 2));

    let next = r#"
        actor Counter version 3 {
            state { balance: Option<i64> = None(), bonus: i64 = 99 }
            Add(n: i64): i64 -> n .
            Read(): {i64, i64} ->
                case state.balance of Some(n) -> {n, state.bonus}; None -> {0, state.bonus} end
            .
            code_change(2, old) ->
                Ok(State { balance: Some(old.total), bonus: old.bonus + 3 }).
        }
    "#;
    let missing = next.replace("code_change(2", "code_change(1");
    assert!(shell.submit(&missing).is_err());
    shell.submit(next).unwrap();
    assert_eq!(read(&mut shell), pair(20, 5));
    let response = shell.submit("receive pending of n -> n; Err(reason) -> -1 after 1000 -> -2 end").unwrap();
    assert_eq!(response.outcome.reply, Some(Value::I64(20)));
    shell.submit("worker = spawn(Counter)").unwrap();
    assert_eq!(read(&mut shell), pair(0, 99));
}

#[test]
fn shell_state_migration_failure_rolls_back_every_actor() {
    let mut shell = Session::new(Config::default()).unwrap();
    shell.submit("actor Account { state { total: i64 = 0 } Set(n: i64) -> state.total = n . Read(): i64 -> state.total . }").unwrap();
    for (name, value) in [("first", 20), ("second", -1)] {
        shell.submit(&format!("{name} = spawn(Account)")).unwrap();
        let execution = shell.submit(&format!("call({name}, Account::Set({value}))")).unwrap();
        assert_eq!(execution.outcome.error, None);
    }
    let next = r#"
        actor Account version 2 {
            state { balance: i64 = 0 }
            Set(n: i64) -> state.balance = n .
            Read(): i64 -> state.balance .
            code_change(1, old) ->
                if
                    old.total < 0 -> Err("negative total");
                    _ -> Ok(State { balance: old.total + 1 })
                end.
        }
    "#;
    let rejected = shell.submit(next).err().expect("failed migration rejected the definition");
    assert!(rejected.iter().any(|diagnostic| diagnostic.message.contains("negative total")), "{rejected:?}");
    assert_eq!(shell.submit("call(first, Account::Read())").unwrap().outcome.reply, Some(Value::I64(20)));
    assert_eq!(shell.submit("call(second, Account::Read())").unwrap().outcome.reply, Some(Value::I64(-1)));

    assert_eq!(shell.submit("call(second, Account::Set(41))").unwrap().outcome.error, None);
    shell.submit(next).unwrap();
    assert_eq!(shell.submit("call(first, Account::Read())").unwrap().outcome.reply, Some(Value::I64(21)));
    assert_eq!(shell.submit("call(second, Account::Read())").unwrap().outcome.reply, Some(Value::I64(42)));
}

#[test]
fn source_code_change_migrates_live_actors_when_a_module_is_reloaded() {
    let root = std::env::temp_dir().join(format!("cel-code-change-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("accounts.cer");
    std::fs::write(&path, r#"
        module accounts.
        actor Account {
            state { total: i64 = 0 }
            Set(n: i64) -> state.total = n .
            Read(): i64 -> state.total.
        }
    "#).unwrap();
    let mut shell = Session::new(Config { module_root: root.clone(), ..Default::default() }).unwrap();
    shell.load_module("accounts").unwrap();
    shell.submit("account = spawn(Account)").unwrap();
    shell.submit("call(account, Account::Set(42))").unwrap();
    std::fs::write(&path, r#"
        module accounts.
        actor Account version 2 {
            state { balance: Option<i64> = None() }
            Read(): i64 -> case state.balance of Some(n) -> n; None -> 0 end.
            Set(n: i64) -> state.balance = Some(n).
            code_change(1, old) -> Ok(State { balance: Some(old.total) }).
        }
    "#).unwrap();
    shell.reload_modules().unwrap();
    assert_eq!(shell.submit("call(account, Account::Read())").unwrap().outcome.reply, Some(Value::I64(42)));
    std::fs::remove_file(&path).unwrap();
    std::fs::remove_dir(&root).unwrap();
}

#[test]
fn arrow_functions_pipe_and_inferred_lambda_work_in_source_and_shell() {
    let definition = "map<T, U>(items: Vec<T>, transform: Fn<T, U>): Vec<U> -> [transform(item) || item <- items].";
    let input = "vec_from([20, 21]) |> map(fn (x) -> x * 2 end)";
    let source = format!("{definition}\nmain(): i64 -> items = {input}, items[1].");
    assert_eq!(run(&source).outcome.reply, Some(Value::I64(42)));
    let mut shell = Session::new(Config::default()).unwrap();
    shell.submit(definition).unwrap();
    shell.submit(&format!("items = {input}")).unwrap();
    assert_eq!(shell.submit("items[1]").unwrap().outcome.reply, Some(Value::I64(42)));
    shell.submit("twice: Fn<i64, i64> = fn (x) -> x * 2 end").unwrap();
    assert_eq!(shell.submit("21 |> twice()").unwrap().outcome.reply, Some(Value::I64(42)));
    assert!(shell.submit("1 |> 2").is_err());
    assert!(shell.submit("fn (x) -> x end").is_err());
}

#[test]
fn pipeline_propagates_result_at_the_current_stage() {
    let source = r#"
        parse_value(n: i64): Result<i64, String> ->
            if n < 0 -> Err("negative"); _ -> Ok(n) end.
        double(n: i64): i64 -> n * 2.
        result(n: i64): Result<i64, String> -> Ok(n |> parse_value()? |> double()).
        main(): {Result<i64, String>, Result<i64, String>} -> {result(21), result(-1)}.
    "#;
    assert_eq!(run(source).outcome.reply, Some(Value::Record(vec![
        Value::Ok(Box::new(Value::I64(42))), Value::Err(Box::new(Value::Text("negative".into()))),
    ])));
}

#[test]
fn direct_local_send_preserves_stdout_in_program_and_actor_entry(){
 let source=include_str!("../../../examples/local-actors/main.cer");
 let execution=run(source);
 assert_eq!(execution.outcome.reply,Some(Value::U64(7)));
 assert_eq!(execution.outcome.output,b"add;7");
 let runtime=Runtime{actor:Some(ActorEntry{actor:"Launcher".into(),handler:"Run".into(),arguments:vec![]}),..Runtime::default()};
 let execution=evaluate_with_runtime(source,Mode::Program,Options::default(),runtime).unwrap();
 assert_eq!(execution.outcome.error,None);
 assert_eq!(execution.outcome.reply,Some(Value::U64(7)));
 assert_eq!(execution.outcome.output,b"add;7");
}
#[test]
fn direct_local_send_and_request_keep_each_child_output_once(){
 let execution=run(r#"
 actor Worker {
  state { total:u64=0 }
  Add(value:u64) -> state.total+=value, print("a") .
  Read():u64 -> print("b"), return state.total .
 }
 main():u64 ->
  worker=spawn(Worker),
  send(worker,Worker::Add(1)),
  send(worker,Worker::Add(2)),
  value:u64=call(worker,Worker::Read()),
  print("c"),
  return value
 .
 "#);
 assert_eq!(execution.outcome.reply,Some(Value::U64(3)));
 assert_eq!(execution.outcome.output,b"aabc");
}
