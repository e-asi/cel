#[path = "../../cel-distributed/examples/support/mod.rs"]
mod support;

use std::sync::Arc;
use std::time::{Duration, Instant};
use cel_code_lifetime::CodeImage;
use cel_mailbox::{RefMailbox, Reference};
use cel_nested_vm::local_actor::Catalog;
use cel_nested_vm::owned_async::Options;
use cel_nested_vm::scheduled_actor::{Config, ScheduledActor, Service};
use cel_runtime::Vm;
use celc_mir::sum_layout::Value;

fn rss_bytes() -> usize {
    let m = support::Metrics::start();
    m.finish().2.unwrap_or(0)
}

fn p(sorted: &[u64], pct: usize) -> f64 {
    support::percentile(sorted, pct)
}

fn compile_catalog(source: &str) -> (Arc<Catalog>, Arc<CodeImage>) {
    let parsed = celc_parser::parse(source).expect("parse benchmark actor");
    let prepared = celc_actor::local_actor::prepare(&parsed).expect("prepare actor");
    let image = Arc::new(CodeImage::new(1, [1; 32], 1, ()));
    let catalog = Arc::new(Catalog::compile(&prepared, Arc::clone(&image)).expect("compile catalog"));
    (catalog, image)
}

/// P0-1: Pure in-VM Actor-to-Actor `send` burst (lock-free MPSC direct fast path).
fn bench_p0_internal_send_burst(workers: usize) {
    let source = r#"
    actor Sink {
        state { total: u64 = 0; }
        on Push(v: u64) { state.total += v; }
        on Total() -> u64 { return state.total; }
    }
    actor Sender {
        on Blast(target: ActorRef<Sink>, count: u64) -> u64 {
            i: u64 = 0;
            while i < count {
                send(target, Sink::Push(1)),
                i += 1
            }
            return count;
        }
    }
    "#;
    let (catalog, image) = compile_catalog(source);
    let mut vm = Vm::new(workers, 256).unwrap();
    let service = Service::attach_local(
        &vm,
        Config {
            max_actors: 64,
            frame: Options {
                ..Default::default()
            },
            ..Default::default()
        },
        Arc::clone(&catalog),
        0,
        None,
    )
    .unwrap();
    let pairs = support::option("--pairs", 8) as usize;
    let per_pair = support::option("--per-pair", 20_000);
    assert!((1..=32).contains(&pairs) && per_pair > 0, "invalid send workload");
    let total_msgs = pairs as u64 * per_pair;
    let sinks: Vec<Arc<ScheduledActor>> = (0..pairs)
        .map(|_| service.spawn(catalog.plans()["Sink"].clone(), Arc::clone(&image), 0).unwrap())
        .collect();
    let senders: Vec<Arc<ScheduledActor>> = (0..pairs)
        .map(|_| service.spawn(catalog.plans()["Sender"].clone(), Arc::clone(&image), 0).unwrap())
        .collect();
    let domain = vm.instance_id();
    let t0 = Instant::now();
    let mut calls = Vec::with_capacity(pairs);
    for (sender, sink) in senders.iter().zip(&sinks) {
        let actor_ref = Value::Record(vec![Value::U64(domain), Value::U64(sink.id())]);
        calls.push(
            sender
                .try_call(1, vec![actor_ref, Value::U64(per_pair)])
                .unwrap(),
        );
    }
    for call in calls {
        call.receiver().recv_timeout(Duration::from_secs(30)).unwrap().unwrap();
    }
    let senders_elapsed = t0.elapsed();
    // Actor mailboxes from different senders have no cross-sender ordering
    // guarantee, so a `Total()` request may be served while a sink still has
    // queued `Push` traffic. Poll each sink until it reports the exact count
    // instead of assuming one read observes the drained mailbox.
    let shape = catalog.plans()["Sink"].contract().handlers[1]
        .output
        .clone()
        .unwrap();
    let expected = per_pair;
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut sum = 0u64;
    let mut polls = 0u32;
    for sink in &sinks {
        loop {
            let read = sink.try_call(2, vec![]).unwrap();
            let wire = read.receiver().recv_timeout(Duration::from_secs(30)).unwrap().unwrap();
            let Value::U64(v) = celc_actor::nested_contract::decode_typed(&shape, &wire).unwrap() else {
                panic!("expected u64");
            };
            polls += 1;
            if v == expected {
                sum += v;
                break;
            }
            assert!(v <= expected, "sink over-counted: {v} > {expected}");
            assert!(Instant::now() < deadline, "sink stalled at {v}/{expected}");
            std::hint::spin_loop();
        }
    }
    let elapsed = t0.elapsed();
    assert_eq!(sum, total_msgs);
    println!(
        "{{\"runtime\":\"cel_vm\",\"bench\":\"p0_internal_send_burst\",\"workers\":{workers},\"pairs\":{pairs},\"msgs\":{total_msgs},\"wall_ms\":{:.3},\"senders_ms\":{:.3},\"msgs_per_sec\":{:.1},\"drain_polls\":{polls}}}",
        elapsed.as_secs_f64() * 1000.0,
        senders_elapsed.as_secs_f64() * 1000.0,
        total_msgs as f64 / elapsed.as_secs_f64()
    );
    service.shutdown();
    vm.shutdown();
}

/// P0-2: 1,000,000 Actor creation + RSS memory + random wakeup.
fn bench_p0_million_actors(workers: usize) {
    let count: usize = support::option("--million", 1_000_000) as usize;
    assert!(count > 0, "actor count must be positive");
    let source = "actor Leaf { state { v: u64 = 0; } on Set(x: u64) -> u64 { state.v = x; return state.v; } on Get() -> u64 { return state.v; } }";
    let (catalog, image) = compile_catalog(source);
    let mut vm = Vm::new(workers, 128).unwrap();
    let service = Service::attach_local(
        &vm,
        Config {
            max_actors: count + 16,
            ..Default::default()
        },
        Arc::clone(&catalog),
        0,
        None,
    )
    .unwrap();
    let plan = catalog.plans()["Leaf"].clone();
    let _warm = service.spawn(Arc::clone(&plan), Arc::clone(&image), 0).unwrap();
    let rss_before = rss_bytes();
    let t0 = Instant::now();
    let mut actors: Vec<Arc<ScheduledActor>> = Vec::with_capacity(count);
    for _ in 0..count {
        actors.push(service.spawn(Arc::clone(&plan), Arc::clone(&image), 0).unwrap());
    }
    let spawn_elapsed = t0.elapsed();
    let rss_after = rss_bytes();
    let delta = rss_after.saturating_sub(rss_before);
    // Deterministic strided access, not random. Count only completed turns.
    let wake_count = 10_000usize.min(count);
    let stride = (count / wake_count).max(1);
    let set_output = plan.contract().handlers[0].output.clone().unwrap();
    let get_output = plan.contract().handlers[1].output.clone().unwrap();
    let mut calls = Vec::with_capacity(wake_count);
    let t_wake = Instant::now();
    for i in 0..wake_count {
        let a = &actors[i * stride];
        calls.push(a.try_call(1, vec![Value::U64(i as u64 + 1)]).unwrap());
    }
    for (i, call) in calls.into_iter().enumerate() {
        let wire = call.receiver().recv_timeout(Duration::from_secs(30)).unwrap().unwrap();
        let value = celc_actor::nested_contract::decode_typed(&set_output, &wire).unwrap();
        assert_eq!(value, Value::U64(i as u64 + 1), "wake reply mismatch");
    }
    let wake_elapsed = t_wake.elapsed();
    // Verify all committed states outside the timed interval.
    for i in 0..wake_count {
        let call = actors[i * stride].try_call(2, vec![]).unwrap();
        let wire = call.receiver().recv_timeout(Duration::from_secs(30)).unwrap().unwrap();
        let value = celc_actor::nested_contract::decode_typed(&get_output, &wire).unwrap();
        assert_eq!(value, Value::U64(i as u64 + 1), "wake state mismatch");
    }
    println!(
        "{{\"runtime\":\"cel_vm\",\"bench\":\"p0_million_actors\",\"actors\":{count},\"wall_ms\":{:.3},\"spawns_per_sec\":{:.1},\"rss_delta_bytes\":{delta},\"bytes_per_actor\":{:.1},\"struct_bytes\":{},\"workers\":{workers},\"wake_count\":{wake_count},\"wake_10k_ms\":{:.3},\"wake_all_verified\":true}}",
        spawn_elapsed.as_secs_f64() * 1000.0,
        count as f64 / spawn_elapsed.as_secs_f64(),
        delta as f64 / count as f64,
        std::mem::size_of::<ScheduledActor>(),
        wake_elapsed.as_secs_f64() * 1000.0
    );
    drop(actors);
    service.shutdown();
    vm.shutdown();
}

/// P0-3: Deep mailbox (5,000 unrelated queued messages) exact-Ref O(1) lookup.
fn bench_p0_deep_ref_selective() {
    let depth = 5_000usize;
    let queries = 2_000usize;
    let mailbox = Arc::new(RefMailbox::<u64>::new(depth + 64));
    for i in 0..depth {
        let noise = Reference::fresh().unwrap();
        mailbox.try_send(noise, i as u64).unwrap();
    }
    let mut lats = Vec::with_capacity(queries);
    let t0 = Instant::now();
    for i in 0..queries {
        let target = Reference::fresh().unwrap();
        mailbox.try_send(target, 999_000 + i as u64).unwrap();
        let s0 = Instant::now();
        let claim = mailbox.try_claim(target).unwrap().expect("exact Ref hit");
        let val = claim.commit();
        lats.push(s0.elapsed().as_nanos() as u64);
        assert_eq!(val, 999_000 + i as u64);
    }
    let elapsed = t0.elapsed();
    lats.sort_unstable();
    println!(
        "{{\"runtime\":\"cel_vm\",\"bench\":\"p0_deep_ref_selective\",\"depth\":{depth},\"queries\":{queries},\"wall_ms\":{:.3},\"ops_per_sec\":{:.1},\"p50_us\":{:.3},\"p95_us\":{:.3},\"p99_us\":{:.3}}}",
        elapsed.as_secs_f64() * 1000.0,
        queries as f64 / elapsed.as_secs_f64(),
        p(&lats, 50),
        p(&lats, 95),
        p(&lats, 99)
    );
}

/// P2-1: Table owner crash/exit storm (200 owners holding tables exit) while Player reads run.
fn bench_p2_table_owner_crash_storm(workers: usize) {
    let source = r#"
    actor TableOwner {
        state { t: u64 = 0; }
        on Alloc() -> Result<bool, String> {
            tbl = std::table::new(256, 65536)?;
            i: u64 = 0;
            while i < 64 {
                assert(std::table::put(tbl, <<i>>, <<"payload-data-0123456789">>)?) ,
                i += 1
            }
            state.t = tbl;
            return Ok(true);
        }
    }
    actor Player {
        state { score: u64 = 0; }
        on Tick(v: u64) -> u64 {
            state.score += v;
            return state.score;
        }
    }
    "#;
    let (catalog, image) = compile_catalog(source);
    let mut vm = Vm::new(workers, 128).unwrap();
    let service = Service::attach_local(
        &vm,
        Config {
            max_actors: 1024,
            ..Default::default()
        },
        Arc::clone(&catalog),
        0,
        None,
    )
    .unwrap();
    let player = service
        .spawn(catalog.plans()["Player"].clone(), Arc::clone(&image), 0)
        .unwrap();
    let stop = std::sync::atomic::AtomicBool::new(false);
    let t0 = Instant::now();
    let latencies: Vec<u64> = std::thread::scope(|scope| {
        let stop_ref = &stop;
        let service_ref = &service;
        let owner_plan = catalog.plans()["TableOwner"].clone();
        let img_ref = &image;
        let alloc_output = owner_plan.contract().handlers[0].output.clone().unwrap();
        let storm = scope.spawn(move || {
            let mut retired = 0u64;
            for _ in 0..200 {
                let owner = service_ref
                    .spawn(Arc::clone(&owner_plan), Arc::clone(img_ref), 0)
                    .unwrap();
                let c = owner.try_call(1, vec![]).unwrap();
                let wire = c.receiver().recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
                let value = celc_actor::nested_contract::decode_typed(&alloc_output, &wire).unwrap();
                assert_eq!(value, Value::Ok(Box::new(Value::Bool(true))));
                assert!(service_ref.stop(owner.id()), "table owner was not retired");
                retired += 1;
            }
            stop_ref.store(true, std::sync::atomic::Ordering::Relaxed);
            retired
        });
        let player_ref = &player;
        let reader = scope.spawn(move || {
            let mut lats = Vec::with_capacity(4096);
            while !stop_ref.load(std::sync::atomic::Ordering::Relaxed) {
                let s0 = Instant::now();
                let c = player_ref.try_call(1, vec![Value::U64(1)]).unwrap();
                c.receiver().recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
                lats.push(s0.elapsed().as_nanos() as u64);
            }
            lats
        });
        let _retired = storm.join().unwrap();
        reader.join().unwrap()
    });
    let elapsed = t0.elapsed();
    let mut sorted = latencies;
    sorted.sort_unstable();
    println!(
        "{{\"runtime\":\"cel_vm\",\"bench\":\"p2_table_crash_storm\",\"workers\":{workers},\"owners_retired\":200,\"player_ops\":{},\"wall_ms\":{:.3},\"player_p50_us\":{:.3},\"player_p95_us\":{:.3},\"player_p99_us\":{:.3}}}",
        sorted.len(),
        elapsed.as_secs_f64() * 1000.0,
        p(&sorted, 50),
        p(&sorted, 95),
        p(&sorted, 99)
    );
    service.shutdown();
    vm.shutdown();
}

fn main() {
    support::fail_fast();
    let workers = support::option("--workers", 4) as usize;
    bench_p0_internal_send_burst(workers);
    bench_p0_deep_ref_selective();
    bench_p2_table_owner_crash_storm(workers);
    bench_p0_million_actors(workers);
}
