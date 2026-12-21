use super::{affinity, workers};
use cel_code_lifetime::CodeImage;
use cel_nested_vm::{
    local_actor::Catalog,
    scheduled_actor::{Config, ScheduledActor, Service},
};
use cel_runtime::Vm;
use cel_schema::Value as Reply;
use celc_mir::sum_layout::Value;
use serde_json::json;
use std::{
    collections::BTreeMap,
    sync::{Arc, Barrier, OnceLock},
    time::{Duration, Instant},
};

const PROGRAM: &str = include_str!("point.cer");
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Set,
    Ordered,
    Bag,
    DuplicateBag,
}
impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Set => "set",
            Self::Ordered => "ordered_set",
            Self::Bag => "bag",
            Self::DuplicateBag => "duplicate_bag",
        }
    }
    fn is_bag(self) -> bool {
        matches!(self, Self::Bag | Self::DuplicateBag)
    }
    fn source(self) -> String {
        match self {
            Self::Set => PROGRAM.into(),
            Self::Ordered => format!(
                "{}\n{}\n}}",
                PROGRAM
                    .trim_end()
                    .strip_suffix('}')
                    .unwrap()
                    .replace("table:", "ordered_set_table:"),
                include_str!("ordered-check.cer")
            ),
            Self::Bag | Self::DuplicateBag => {
                include_str!("bag.cer").replace("BAG::", &format!("{}_table:", self.name()))
            }
        }
    }
}
const MIN_SAMPLES: usize = 10_000;
const QUICK_REQUESTS: usize = 2_000;
const TIMEOUT: Duration = Duration::from_secs(10);
fn call(a: &ScheduledActor, h: u32, args: Vec<Value>) -> Reply {
    a.try_call(h, args)
        .expect("admission")
        .receiver()
        .recv_timeout(TIMEOUT)
        .expect("deadline")
        .expect("handler")
}
fn admit(
    actor: &ScheduledActor,
    handler: u32,
    args: Vec<Value>,
    inline: bool,
) -> cel_nested_vm::scheduled_actor::Call {
    if inline {
        actor.try_call_inline(handler, args)
    } else {
        actor.try_call(handler, args)
    }
    .expect("admission")
}
struct RequestTiming {
    parts: [u64; 7],
    on_caller: bool,
    #[cfg(feature = "actor-profile")]
    scheduler: Option<SchedulerTiming>,
}

#[cfg(feature = "actor-profile")]
struct SchedulerTiming {
    caller: u32,
    receive_end: i64,
    send: Arc<cel_nested_vm::perf::request::SendTiming>,
}

#[cfg(feature = "actor-profile")]
fn timed_call(
    a: &ScheduledActor,
    h: u32,
    args: Vec<Value>,
    begin: Instant,
    inline: bool,
    scheduler_trace: bool,
) -> (Reply, u64, RequestTiming) {
    let ticket = admit(a, h, args, inline);
    let reply = ticket
        .receiver()
        .recv_timeout(TIMEOUT)
        .expect("deadline")
        .expect("handler");
    let receive_end = scheduler_trace.then(cel_nested_vm::perf::request::qpc);
    let end = Instant::now();
    let timing = ticket.report().timing.expect("request timing");
    let dequeue = timing.dequeued.unwrap();
    let done = timing.handler_done.unwrap();
    let ready = timing.reply_ready.unwrap();
    assert!(
        begin <= timing.enqueued
            && timing.enqueued <= dequeue
            && dequeue <= done
            && done <= ready
            && ready <= end
    );
    assert_eq!(timing.table.calls, 1);
    let parts = [
        timing.enqueued - begin,
        dequeue - timing.enqueued,
        timing.table.registry - timing.table.operation,
        timing.table.operation,
        (done - dequeue) - timing.table.registry,
        ready - done,
        end - ready,
    ];
    let ns = |d: Duration| d.as_nanos() as u64;
    (
        reply,
        ns(end - begin),
        RequestTiming {
            parts: parts.map(ns),
            on_caller: timing.dequeued_on_caller,
            scheduler: receive_end.map(|receive_end| SchedulerTiming {
                caller: cel_nested_vm::perf::request::os_thread(),
                receive_end,
                send: timing.send.expect("send timing"),
            }),
        },
    )
}
fn probe(a: &ScheduledActor, h: u32, args: Vec<Value>, want: Reply) -> serde_json::Value {
    let ticket = a.try_call(h, args).unwrap();
    assert_eq!(
        ticket.receiver().recv_timeout(TIMEOUT).unwrap().unwrap(),
        want
    );
    let s = ticket.report().stats;
    assert!(!s.jit_unaccounted && s.fuel_used > 0);
    json!({"backend":s.backend,"jit_frames":s.jit_frames,"fuel":s.fuel_used,"metered":true})
}
fn schedule(cpu: usize, keys: usize, pct: usize, len: usize) -> Vec<(usize, bool)> {
    let mut seed = 0x6a09e667f3bcc909u64 ^ cpu as u64;
    let mut rand = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed as usize
    };
    let mut ops = Vec::new();
    while ops.len() < len {
        let chunk = (len - ops.len()).min(100);
        assert_eq!(chunk * pct % 100, 0);
        let mut b: Vec<_> = (0..chunk)
            .map(|i| (rand() % keys, i < chunk * pct / 100))
            .collect();
        for i in (1..chunk).rev() {
            b.swap(i, rand() % (i + 1));
        }
        ops.extend(b);
    }
    ops
}
#[allow(clippy::too_many_arguments)]
fn run(
    kind: Kind,
    cpus: &[usize],
    keys: usize,
    pct: usize,
    window_ms: Option<u64>,
    trace: bool,
    inline: bool,
    scheduler_trace: bool,
) -> serde_json::Value {
    let quick = window_ms.is_none();
    let image = Arc::new(CodeImage::new(1, [1; 32], 1, ()));
    let ast = celc_parser::parse(&kind.source()).expect("parse");
    let ast = celc_project::link_standard_imports(ast).expect("link stdlib");
    let prepared = celc_actor::local_actor::prepare(&ast).expect("prepare");
    let catalog =
        Arc::new(Catalog::compile_managed(&prepared, image.clone()).expect("compile managed"));
    let before = workers::threads();
    let mut vm = Vm::new(cpus.len(), 128).unwrap();
    let pins = workers::Pins::set(before, cpus);
    let service = Service::attach_local(
        &vm,
        Config {
            max_actors: cpus.len() + 1,
            ..Default::default()
        },
        catalog.clone(),
        8,
        None,
    )
    .unwrap();
    let plan = &catalog.plans()["Rows"];
    let handler = |s: &str| {
        plan.contract()
            .handlers
            .iter()
            .find(|h| h.name == s)
            .unwrap()
            .id
    };
    let [open, seed, get, put, size] = ["Open", "Seed", "Get", "Put", "Size"].map(handler);
    let remove = kind.is_bag().then(|| handler("Remove"));
    let spawn = || service.spawn(plan.clone(), image.clone(), 0).unwrap();
    let owner = spawn();
    let lanes: Vec<_> = cpus.iter().map(|_| spawn()).collect();
    let Reply::U64(t) = call(&owner, open, vec![]) else {
        panic!("open")
    };
    assert_ne!(t, 0);
    let u = Value::U64;
    let mut blocks: Vec<_> = (0..keys).step_by(32).collect();
    if kind == Kind::Ordered {
        blocks.reverse();
    }
    for i in blocks {
        assert_eq!(
            call(
                &owner,
                seed,
                vec![u(t), u(i as u64), u(keys.min(i + 32) as u64)]
            ),
            Reply::Bool(true)
        );
    }
    let duplicate = kind == Kind::DuplicateBag;
    let probes = if let Some(delete) = remove {
        let hit = probe(&lanes[0], get, vec![u(t), u(0)], Reply::Bool(true));
        let insert = probe(&lanes[0], put, vec![u(t), u(0), u(1)], Reply::Bool(true));
        let second = probe(
            &lanes[0],
            put,
            vec![u(t), u(0), u(1)],
            Reply::Bool(duplicate),
        );
        let removed = probe(
            &lanes[0],
            delete,
            vec![u(t), u(0), u(1)],
            Reply::U64(if duplicate { 2 } else { 1 }),
        );
        json!({"contains":hit,"insert":insert,"repeat_insert":second,"delete_object":removed})
    } else {
        json!({"get":probe(&lanes[0],get,vec![u(t),u(0)],Reply::U64(0)),"put":probe(&lanes[0],put,vec![u(t),u(0),u(0)],Reply::Bool(true))})
    };
    let ready = Barrier::new(cpus.len());
    let clocks: [OnceLock<Instant>; 5] = std::array::from_fn(|_| OnceLock::new());
    let samples = std::thread::scope(|scope| {
        let joins: Vec<_> = cpus
            .iter()
            .zip(&lanes)
            .enumerate()
            .map(|(lane, (&cpu, actor))| {
                let (clocks, ready) = (&clocks, &ready);
                scope.spawn(move || {
                    affinity::pin(cpu);
                    let ops = schedule(
                        cpu,
                        keys,
                        pct,
                        if quick {
                            QUICK_REQUESTS / cpus.len()
                        } else {
                            6400
                        },
                    );
                    let mut last = vec![0u64; keys];
                    let mut seq = 0u64;
                    let mut write_steps = [0u64; 3];
                    #[cfg(feature = "actor-profile")]
                    let mut timings: Vec<RequestTiming> = Vec::new();
                    #[cfg(not(feature = "actor-profile"))]
                    let timings: Vec<RequestTiming> = Vec::new();
                    let mut latency = Vec::with_capacity(if quick { ops.len() } else { 256_000 });
                    let mut finish = 0;
                    for (phase, clock) in clocks.iter().enumerate() {
                        let measured = phase == 4;
                        if quick && !measured {
                            continue;
                        }
                        affinity::verify(cpu);
                        ready.wait();
                        let start = *clock.get_or_init(Instant::now);
                        let deadline = start
                            + Duration::from_millis(if measured {
                                window_ms.unwrap_or(0)
                            } else {
                                20
                            });
                        let mut offset = 0;
                        loop {
                            let end = (offset + 100).min(ops.len());
                            for &(key, write) in &ops[offset..end] {
                                let key64 = key as u64;
                                let step = if kind.is_bag() { last[key] as usize } else { 0 };
                                let word = if kind.is_bag() {
                                    (key64 << 32) | (lane + 1) as u64
                                } else {
                                    (key64 << 32) | (((lane + 1) as u64) << 24) | (seq + 1)
                                };
                                let begin = Instant::now();
                                let (handler, args) = if write {
                                    (
                                        if step == 2 { remove.unwrap() } else { put },
                                        vec![u(t), u(key64), u(word)],
                                    )
                                } else {
                                    (get, vec![u(t), u(key64)])
                                };
                                #[cfg(feature = "actor-profile")]
                                let (reply, elapsed) = if trace && measured {
                                    let (reply, elapsed, timing) = timed_call(
                                        actor,
                                        handler,
                                        args,
                                        begin,
                                        inline,
                                        scheduler_trace,
                                    );
                                    timings.push(timing);
                                    (reply, elapsed)
                                } else {
                                    let reply = admit(actor, handler, args, inline)
                                        .receiver()
                                        .recv_timeout(TIMEOUT)
                                        .expect("deadline")
                                        .expect("handler");
                                    (reply, begin.elapsed().as_nanos() as u64)
                                };
                                #[cfg(not(feature = "actor-profile"))]
                                let (reply, elapsed) = {
                                    let reply = admit(actor, handler, args, inline)
                                        .receiver()
                                        .recv_timeout(TIMEOUT)
                                        .expect("deadline")
                                        .expect("handler");
                                    (reply, begin.elapsed().as_nanos() as u64)
                                };
                                if measured {
                                    latency.push((elapsed, write));
                                }
                                if kind.is_bag() && write {
                                    assert_eq!(
                                        reply,
                                        match step {
                                            0 => Reply::Bool(true),
                                            1 => Reply::Bool(duplicate),
                                            2 => Reply::U64(if duplicate { 2 } else { 1 }),
                                            _ => unreachable!(),
                                        }
                                    );
                                    last[key] = ((step + 1) % 3) as u64;
                                    if measured {
                                        write_steps[step] += 1;
                                    }
                                } else if kind.is_bag() {
                                    assert_eq!(reply, Reply::Bool(true));
                                } else if write {
                                    assert_eq!(reply, Reply::Bool(true));
                                    seq += 1;
                                    assert!(seq < 1 << 24);
                                    last[key] = word;
                                } else {
                                    let Reply::U64(v) = reply else {
                                        panic!("get type")
                                    };
                                    let tag = v as u32;
                                    assert_eq!(v >> 32, key64);
                                    assert!(
                                        tag == 0
                                            || ((1..=cpus.len() as u32).contains(&(tag >> 24))
                                                && tag & 0xffffff != 0)
                                    );
                                }
                            }
                            offset = end % ops.len();
                            let now = Instant::now();
                            if (quick && offset == 0)
                                || (!quick
                                    && now >= deadline
                                    && (!measured
                                        || latency.len() >= MIN_SAMPLES.div_ceil(cpus.len())))
                            {
                                if measured {
                                    finish = (now - start).as_nanos() as u64;
                                }
                                break;
                            }
                        }
                        affinity::verify(cpu);
                    }
                    (latency, last, finish, write_steps, timings)
                })
            })
            .collect();
        joins
            .into_iter()
            .map(|j| j.join().unwrap())
            .collect::<Vec<_>>()
    });
    pins.check();
    if kind.is_bag() {
        let verify = handler("Verify");
        let mut objects = 0;
        for key in 0..keys {
            // Base-4 digits count exact multiplicities of both seed values and each lane's value.
            let mut expected = 1u64 + (1 << 18);
            objects += 2;
            for (i, s) in samples.iter().enumerate() {
                let phase = s.1[key];
                let n = if duplicate { phase } else { phase.min(1) };
                expected += n << (2 * (i + 1));
                objects += n;
            }
            assert_eq!(
                call(&owner, verify, vec![u(t), u(key as u64), u(expected)]),
                Reply::Bool(true)
            );
        }
        assert_eq!(call(&owner, size, vec![u(t)]), Reply::U64(objects));
    } else {
        assert_eq!(call(&owner, size, vec![u(t)]), Reply::U64(keys as u64));
        if kind == Kind::Ordered {
            assert_eq!(
                call(&owner, handler("Order"), vec![u(t), u(keys as u64)]),
                Reply::Bool(true)
            );
        }
        // A lane waits for its reply before issuing its next write. The winning
        // value must be that writer's last acknowledged value for this exact key.
        for key in 0..keys {
            let Reply::U64(word) = call(&owner, get, vec![u(t), u(key as u64)]) else {
                panic!("final value")
            };
            assert_eq!(word >> 32, key as u64);
            let writer = (word as u32 >> 24) as usize;
            if writer == 0 {
                assert_eq!(word, (key as u64) << 32);
                assert!(samples.iter().all(|s| s.1[key] == 0));
            } else {
                assert_eq!(word, samples[writer - 1].1[key]);
            }
        }
    }
    service.shutdown();
    vm.shutdown();
    let wall = samples.iter().map(|s| s.2).max().unwrap();
    let mut hist = BTreeMap::new();
    let mut count = [0u64; 2];
    let mut writes_by_step = [0u64; 3];
    let mut stages = Vec::new();
    #[cfg(feature = "actor-profile")]
    let mut scheduler_stamps = Vec::new();
    let mut dequeued_on_caller = 0;
    for (samples, _, _, steps, timings) in samples {
        assert_eq!(timings.len(), if trace { samples.len() } else { 0 });
        for i in 0..3 {
            writes_by_step[i] += steps[i];
        }
        for (i, (ns, write)) in samples.into_iter().enumerate() {
            hist.entry(ns).or_insert([0u64; 2])[write as usize] += 1;
            count[write as usize] += 1;
            if trace {
                let timing = &timings[i];
                assert_eq!(timing.parts.iter().sum::<u64>(), ns);
                stages.push((ns, write, timing.parts));
                dequeued_on_caller += usize::from(timing.on_caller);
                #[cfg(feature = "actor-profile")]
                if let Some(s) = &timing.scheduler {
                    let (sender, start, end) = s.send.stamps();
                    assert!(sender != 0 && start <= s.receive_end && start <= end);
                    scheduler_stamps.push((s.caller, sender, start, end, s.receive_end));
                }
            }
        }
    }
    assert_eq!(count[1] * 100, count.iter().sum::<u64>() * pct as u64);
    if quick {
        assert_eq!(count.iter().sum::<u64>(), QUICK_REQUESTS as u64);
    }
    if kind.is_bag() {
        assert_eq!(writes_by_step.iter().sum::<u64>(), count[1]);
    }
    let mut result = json!({"table":kind.name(),"inline":inline,"bag_write_steps":writes_by_step,"cpus":cpus,"mask":format!("{:#x}",affinity::mask()),"workers":cpus.len(),"actors":lanes.len(),"verified":true,"probes":probes,
        "reads":count[0],"writes":count[1],"wall_ns":wall,"hist":hist.into_iter().map(|(ns,[r,w])|[ns,r,w]).collect::<Vec<_>>()});
    if trace {
        result["stages"] = json!(stages);
        result["dequeued_on_caller"] = json!(dequeued_on_caller);
        result["stage_names"] = json!([
            "admission",
            "mailbox",
            "lookup_access",
            "table",
            "handler_other",
            "reply_prepare",
            "reply_transfer"
        ]);
    }
    if scheduler_trace {
        #[cfg(feature = "actor-profile")]
        {
            assert_eq!(scheduler_stamps.len(), QUICK_REQUESTS);
            result["scheduler_stamps"] = json!(scheduler_stamps);
            result["qpc_frequency"] = json!(cel_nested_vm::perf::request::qpc_frequency());
        }
    }
    result
}
pub fn main() {
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |e| {
        hook(e);
        std::process::exit(1);
    }));
    let mut a: Vec<_> = std::env::args().skip(1).collect();
    let mut trace = false;
    let mut inline = false;
    let mut scheduler_trace = false;
    while let Some(flag) = a.last().map(String::as_str) {
        match flag {
            "--trace" if !trace => trace = true,
            "--inline" if !inline => inline = true,
            "--scheduler-trace" if !scheduler_trace => scheduler_trace = true,
            _ => break,
        }
        a.pop();
    }
    if trace || scheduler_trace {
        trace = true;
        #[cfg(feature = "actor-profile")]
        if scheduler_trace {
            assert!(!inline);
            cel_nested_vm::perf::request::enable_scheduler();
        } else {
            cel_nested_vm::perf::request::enable();
        }
        #[cfg(not(feature = "actor-profile"))]
        panic!("--trace requires --features actor-profile");
    }
    let topology = affinity::topology();
    if a.as_slice() == ["topology"] {
        println!("{topology}");
        return;
    }
    assert!(matches!(a.len(), 4 | 5));
    let kind = match a.get(4).map(String::as_str).unwrap_or("set") {
        "set" => Kind::Set,
        "ordered_set" => Kind::Ordered,
        "bag" => Kind::Bag,
        "duplicate_bag" => Kind::DuplicateBag,
        _ => panic!("table type"),
    };
    let cpus: Vec<usize> = a[0].split(',').map(|s| s.parse().unwrap()).collect();
    let mut physical = std::collections::HashSet::new();
    for &id in &cpus {
        let c = topology["cpus"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["cpu"] == id && c["eligible"] == true)
            .unwrap();
        assert!(physical.insert((c["group"].as_u64(), c["core"].as_u64())));
    }
    affinity::restrict(&cpus);
    let keys = match a[1].as_str() {
        "hot" => 1,
        "uniform" => 1024,
        _ => panic!("layout"),
    };
    let pct = a[2].parse().unwrap();
    let window_ms = match a[3].as_str() {
        "quick" => {
            assert!(matches!(cpus.len(), 1 | 2 | 4 | 8) && matches!(pct, 0 | 10 | 50 | 100));
            None
        }
        "240" => Some(240),
        _ => panic!("expected quick or historical 240 ms window"),
    };
    assert!(pct <= 100);
    assert!(
        !(trace || inline) || window_ms.is_none(),
        "--trace and --inline require a fixed request count"
    );
    println!(
        "{}",
        run(
            kind,
            &cpus,
            keys,
            pct,
            window_ms,
            trace,
            inline,
            scheduler_trace
        )
    );
}
