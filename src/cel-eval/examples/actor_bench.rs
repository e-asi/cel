//! Actual resident CER Actor, local and over cookie-authenticated RPC.
#[path = "../../cel-distributed/examples/support/mod.rs"]
mod support;
use std::{
    collections::BTreeSet,
    net::{TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};
use cel_distributed::{
    cookie::Cookie,
    manager::PeerLease,
    node::{NodeIdentity, NodeName},
    rpc::{Answer, Endpoint, Pending},
    transport::{PeerConnection, PeerOptions, TransportPolicy},
    NodeId,
};
use cel_eval::resident::{Config, Plan};
use celc_actor::nested_contract::TypedReply;
use celc_mir::sum_layout::Value;
const SOURCE: &str = r#"actor Counter {
 state { total: u64 = 0 }
 Add(value: u64): u64 -> state.total += value, return state.total.
}"#;
const LOCAL_CALL_SOURCE: &str = r#"
actor Counter {
    state { total: u64 = 0 }
    Add(value: u64): u64 -> state.total += value, return state.total.
}
relay(target: ActorRef<Counter>, count: u64): u64 ->
    remaining: u64 = count,
    last: u64 = 0,
    while remaining > 0 {
        last = call(target, Counter::Add(1)),
        remaining -= 1
    },
    return last
.
actor Caller {
    state { target: Option<ActorRef<Counter>> = None }
    Initialize() ->
        counter: ActorRef<Counter> = spawn(Counter),
        state.target = Some(counter)
    .
    Run(count: u64): u64 ->
        return case clone(state.target) of
            Some(target) -> relay(target, count);
            None -> 0
        end
    .
}
"#;
const LOCAL_CALL_BATCH: u64 = 64;
const TIME: Duration = Duration::from_secs(10);
fn identity(name: &str, id: u8) -> NodeIdentity {
    NodeIdentity::new(
        NodeName::parse(name).unwrap(),
        NodeId([id; 16]),
        u64::from(id),
    )
    .unwrap()
}
fn endpoints() -> (Endpoint, Endpoint) {
    let (a, b) = (identity("a@localhost", 1), identity("b@localhost", 2));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let options = PeerOptions {
        policy: TransportPolicy::Cookie,
        cookie: Some(Cookie::new(b"actor-benchmark-only").unwrap()),
        ..Default::default()
    };
    let (local, peer, accept) = (b.clone(), a.clone(), options.clone());
    let accepted = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        PeerConnection::accept(stream, local, peer, accept).unwrap()
    });
    let connected = PeerConnection::connect(
        TcpStream::connect(address).unwrap(),
        a.clone(),
        b.clone(),
        options,
    )
    .unwrap();
    (
        Endpoint::start(a, vec![PeerLease::from_connection(connected).unwrap()]).unwrap(),
        Endpoint::start(
            b,
            vec![PeerLease::from_connection(accepted.join().unwrap()).unwrap()],
        )
        .unwrap(),
    )
}
fn completion(pending: &mut Pending) -> Answer {
    loop {
        if let Some(done) = pending.poll().expect("RPC completion") {
            return done.into_result().expect("RPC answer");
        }
        thread::park_timeout(Duration::from_millis(1));
    }
}
fn blocking_answer(pending:Pending)->Answer{
    pending.wait(TIME).expect("blocking RPC completion").into_result().expect("RPC answer")
}
fn phase(duration: Duration, mut request: impl FnMut()) -> (u64, Vec<u64>) {
    let until = Instant::now() + duration;
    let mut samples = vec![];
    let mut count = 0;
    while Instant::now() < until {
        let began = Instant::now();
        request();
        samples.push(began.elapsed().as_nanos() as u64);
        count += 1;
    }
    (count, samples)
}
fn report(case: &str, trial: u64, count: u64, mut latency: Vec<u64>, metrics: support::Metrics, handoff:Option<cel_distributed::rpc::HandoffStats>) {
    let (wall, cpu, rss, cycles) = metrics.finish();
    latency.sort_unstable();
    let handoff=format!("{},\"actor_profile\":{},\"handoff_profile\":{}",handoff.map(|stats|format!(",\"direct_submissions\":{},\"queued_submissions\":{},\"idle_socket_completions\":{},\"handoff_scope\":\"endpoint-including-warmup\"",stats.direct_submissions,stats.queued_submissions,stats.idle_socket_completions)).unwrap_or_default(),cfg!(feature="actor-profile"),cfg!(feature="handoff-profile"));
    let calls_per_sample=if case=="local-actor-call"{LOCAL_CALL_BATCH}else{1};
    println!("{{\"kind\":\"cer_actor\",\"case\":\"{case}\",\"trial\":{trial},\"window\":1,\"calls_per_sample\":{calls_per_sample},\"completed\":{count},\"wall_seconds\":{:.6},\"rpc_per_second\":{:.3},\"p50_us\":{:.3},\"p95_us\":{:.3},\"p99_us\":{:.3},\"cpu_seconds\":{},\"cpu_cycles_per_rpc\":{},\"rss_bytes\":{}{handoff}}}",
  wall.as_secs_f64(),count as f64/wall.as_secs_f64(),support::percentile(&latency,50),support::percentile(&latency,95),support::percentile(&latency,99),
  support::number(cpu),support::number(cycles.map(|v|v as f64/count as f64)),support::memory(rss));
}
fn local_actor_call(trial: u64, duration: Duration, warmup: Duration) {
    let mut session = Plan::compile(LOCAL_CALL_SOURCE, "Caller", Config::default())
        .unwrap()
        .start()
        .unwrap();
    let initialized = session.request_values(1, vec![], Instant::now() + TIME).unwrap();
    assert!(initialized.outcome.error.is_none(), "{:?}", initialized.outcome.error);
    let mut expected = 0;
    let mut request = || {
        expected += LOCAL_CALL_BATCH;
        let execution = session
            .request_values(2, vec![Value::U64(LOCAL_CALL_BATCH)], Instant::now() + TIME)
            .unwrap();
        assert!(execution.outcome.error.is_none(), "{:?}", execution.outcome.error);
        assert_eq!(execution.outcome.reply, Some(Value::U64(expected)));
    };
    phase(warmup, &mut request);
    let metrics = support::Metrics::start();
    let (count, latency) = phase(duration, &mut request);
    report("local-actor-call", trial, count * LOCAL_CALL_BATCH, latency, metrics, None);
    session.shutdown();
}
fn local(trial: u64, duration: Duration, warmup: Duration) {
    let mut session = Plan::compile(SOURCE, "Counter", Config::default())
        .unwrap()
        .start()
        .unwrap();
    let mut expected = 0;
    let mut request = || {
        expected += 1;
        let execution = session
            .request_values(1, vec![Value::U64(1)], Instant::now() + TIME)
            .unwrap();
        assert!(
            execution.outcome.error.is_none(),
            "{:?}",
            execution.outcome.error
        );
        assert_eq!(execution.outcome.reply, Some(Value::U64(expected)));
    };
    phase(warmup, &mut request);
    let metrics = support::Metrics::start();
    let (count, latency) = phase(duration, &mut request);
    report("local-resident", trial, count, latency, metrics,None);
    session.shutdown();
}
fn remote(trial: u64, duration: Duration, warmup: Duration, native: bool, blocking:bool) {
    let (a, b) = endpoints();
    let config = Config { attached_node: true, ..Default::default() };
    let plan = Plan::compile(SOURCE, "Counter", config).unwrap();
    let client_contract = plan.clone();
    let contract = plan.contract();
    let handle = b.handle();
    let address = handle
        .publish(
            "counter",
            contract.actor_type_id,
            contract.version,
            contract.directory_hash,
            BTreeSet::from([1]),
        )
        .unwrap();
    let mut pool = plan.start_pool().unwrap();
    let id = pool.spawn().unwrap();
    pool.attach(handle.clone()).unwrap();
    pool.bind(handle, address, id).unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let stop = Arc::clone(&done);
    let worker = thread::spawn(move || {
        let mut native_total = 0u64;
        while !stop.load(Ordering::Acquire) {
            let Some(incoming) = b.receive_timeout(Duration::from_millis(10)).unwrap() else {
                continue;
            };
            let (handler, request, args) =
                pool.contract().decode_message(&incoming.payload).unwrap();
            let value = if native {
                let [Value::U64(value)] = args.as_slice() else { panic!("counter arguments") };
                native_total += value;
                Some(Value::U64(native_total))
            } else {
            let execution = pool
                .request_values(id, handler, args, incoming.deadline)
                .unwrap();
            assert!(execution.outcome.error.is_none());
            execution.outcome.reply
            };
            let payload = pool
                .contract()
                .encode_reply(
                    handler,
                    request,
                    &TypedReply::Success(value),
                )
                .unwrap();
            incoming
                .reply(payload)
                .map_err(|(error, _, _)| error)
                .unwrap();
        }
        pool.stop(id);
    });
    let here = thread::current();
    let client = a
        .handle()
        .with_completion_waker(Arc::new(move || here.unpark()));
    let contract = client_contract.contract();
    let mut lookup = client
        .lookup(
            &NodeName::parse("b@localhost").unwrap(),
            "counter",
            contract.actor_type_id,
            contract.version,
            contract.directory_hash,
            TIME,
        )
        .unwrap();
    let binding = match if blocking {blocking_answer(lookup)}else{completion(&mut lookup)} {
        Answer::Found(binding) => binding,
        other => panic!("lookup: {other:?}"),
    };
    let mut expected = 0;
    let mut request = || {
        expected += 1;
        let reference = cel_mailbox::Reference::fresh().unwrap();
        let serial = u128::from(reference.parts()[2]);
        let bytes = contract
            .encode_message(1, serial, &[Value::U64(1)])
            .unwrap();
        let mut pending = client.request(&binding, reference, 1, bytes, TIME).unwrap();
        let Answer::Reply(bytes) = (if blocking {blocking_answer(pending)}else{completion(&mut pending)}) else {
            panic!("missing Actor reply")
        };
        match contract.decode_reply(&bytes, 1, serial).unwrap() {
            TypedReply::Success(Some(value)) => assert_eq!(value, Value::U64(expected)),
            other => panic!("Actor reply: {other:?}"),
        }
    };
    phase(warmup, &mut request);
    let metrics = support::Metrics::start();
    let (count, latency) = phase(duration, &mut request);
    report(if native { "remote-native-diagnostic" } else if blocking {"remote-resident-blocking"} else { "remote-resident" }, trial, count, latency, metrics,Some(client.handoff_stats()));
    for sample in cel_distributed::perf::snapshot(){
        eprintln!("{{\"stage\":\"{}\",\"count\":{},\"mean_us\":{:.4}}}",sample.name,sample.count,sample.nanos as f64/sample.count.max(1)as f64/1000.0);
    }
    cel_distributed::perf::reset();
    for sample in cel_nested_vm::perf::snapshot(){
        eprintln!("{{\"stage\":\"{}\",\"count\":{},\"mean_us\":{:.4}}}",sample.name,sample.count,sample.nanoseconds as f64/sample.count.max(1)as f64/1000.0);
    }
    cel_nested_vm::perf::reset();
    done.store(true, Ordering::Release);
    worker.join().unwrap();
}
fn main() {
    support::fail_fast();
    if cfg!(debug_assertions) { panic!("benchmark requires --release"); }
    let duration = Duration::from_millis(support::option("--duration-ms", 2000));
    let warmup = Duration::from_millis(support::option("--warmup-ms", 300));
    for trial in 1..=support::option("--trials", 3) {
        if support::option("--local-actor-only", 0) != 0 {
            local_actor_call(trial, duration, warmup);
            continue;
        }
        if support::option("--local-only", 0) != 0 {
            local(trial, duration, warmup);
            continue;
        }
        if support::option("--blocking-only", 0) != 0 {
            remote(trial,duration,warmup,false,true);
            continue;
        }
        if support::option("--remote-only",0)!=0{
            remote(trial,duration,warmup,false,false);
            continue;
        }
        if support::option("--native-only", 0) != 0 {
            remote(trial, duration, warmup, true,false);
            continue;
        }
        local(trial, duration, warmup);
        remote(trial, duration, warmup, false,false);
    }
}
