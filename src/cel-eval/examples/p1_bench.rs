#[path = "../../cel-distributed/examples/support/mod.rs"]
mod support;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use cel_code_lifetime::CodeImage;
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

/// P1-1: Heavy CPU-bound long-running Actors saturating all worker threads while
/// independent short Actors fire periodic latency-sensitive requests.
fn bench_p1_preemption_p99(workers: usize) {
    let source = r#"
    actor Heavy {
        state { acc: u64 = 0; }
        on Crunch(iters: u64, seed: u64) -> u64 {
            x: u64 = seed;
            i: u64 = 0;
            while i < iters {
                x = ((x band 4294967295) * 1664525 + 1013904223) bxor (x bsr 7),
                i += 1
            }
            state.acc = state.acc bxor x;
            return x;
        }
    }
    actor Short {
        state { hits: u64 = 0; }
        on Ping(v: u64) -> u64 {
            state.hits += 1;
            return state.hits + v;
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
    let heavy_count = workers * 2;
    let heavies: Vec<Arc<ScheduledActor>> = (0..heavy_count)
        .map(|_| service.spawn(catalog.plans()["Heavy"].clone(), Arc::clone(&image), 0).unwrap())
        .collect();
    let short_actor = service
        .spawn(catalog.plans()["Short"].clone(), Arc::clone(&image), 0)
        .unwrap();

    // Warmup JIT
    for h in &heavies {
        let c = h.try_call(1, vec![Value::U64(1024), Value::U64(37)]).unwrap();
        c.receiver().recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
    }
    let c = short_actor.try_call(1, vec![Value::U64(1)]).unwrap();
    c.receiver().recv_timeout(Duration::from_secs(5)).unwrap().unwrap();

    let stop = AtomicBool::new(false);
    let long_completed = AtomicU64::new(0);
    let window = Duration::from_millis(1200);
    let start = Instant::now();

    let short_lats: Vec<u64> = std::thread::scope(|scope| {
        let stop_ref = &stop;
        let long_ref = &long_completed;
        let mut drivers = Vec::with_capacity(heavy_count);
        for (idx, h) in heavies.iter().enumerate() {
            drivers.push(scope.spawn(move || {
                let mut seed = (idx as u64) + 37;
                while !stop_ref.load(Ordering::Relaxed) {
                    let c = h.try_call(1, vec![Value::U64(8192), Value::U64(seed)]).unwrap();
                    c.receiver().recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
                    long_ref.fetch_add(1, Ordering::Relaxed);
                    seed = seed.wrapping_add(1);
                }
            }));
        }
        // Let heavy actors saturate all worker threads
        std::thread::sleep(Duration::from_millis(100));
        let mut lats = Vec::with_capacity(600);
        let probe_end = Instant::now() + window;
        let mut seq = 1u64;
        while Instant::now() < probe_end {
            let t0 = Instant::now();
            let c = short_actor.try_call(1, vec![Value::U64(seq)]).unwrap();
            c.receiver().recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
            lats.push(t0.elapsed().as_nanos() as u64);
            seq += 1;
            std::thread::sleep(Duration::from_millis(2));
        }
        stop_ref.store(true, Ordering::Relaxed);
        for d in drivers {
            d.join().unwrap();
        }
        lats
    });
    let elapsed = start.elapsed();
    let long_ops = long_completed.load(Ordering::Relaxed);
    let mut sorted = short_lats;
    sorted.sort_unstable();
    println!(
        "{{\"runtime\":\"cel_vm\",\"bench\":\"p1_preemption_p99\",\"workers\":{workers},\"long_ops\":{long_ops},\"long_ops_per_sec\":{:.1},\"short_samples\":{},\"short_p50_us\":{:.3},\"short_p95_us\":{:.3},\"short_p99_us\":{:.3}}}",
        long_ops as f64 / elapsed.as_secs_f64(),
        sorted.len(),
        p(&sorted, 50),
        p(&sorted, 95),
        p(&sorted, 99)
    );
    service.shutdown();
    vm.shutdown();
}

/// P1-2: High-frequency large payload (64 KiB & 256 KiB Binary) local Actor handoff
/// measuring throughput, P99, and RSS delta under Phase 6 local zero-copy.
fn bench_p1_large_payload(workers: usize, payload_bytes: usize, iters: usize) {
    let source = r#"
    actor Receiver {
        state { bytes: u64 = 0; }
        on Ingest(buf: Binary) -> u64 {
            n: u64 = len(buf);
            state.bytes += n;
            return n + buf[0] + buf[n - 1];
        }
    }
    actor Relay {
        on Forward(target: ActorRef<Receiver>, buf: Binary, rounds: u64) -> Result<u64, String> {
            total: u64 = 0;
            i: u64 = 0;
            while i < rounds {
                pending = request(target, Receiver::Ingest(clone(buf))),
                case receive(pending, Receiver::Ingest, 5000)? of
                    Some(v) -> begin total += v; end;
                    None -> begin return Err("timeout"); end
                end,
                i += 1
            }
            return Ok(total);
        }
    }
    "#;
    let (catalog, image) = compile_catalog(source);
    let mut vm = Vm::new(workers, 128).unwrap();
    let service = Service::attach_local(
        &vm,
        Config {
            max_actors: 32,
            frame: Options {
                ..Default::default()
            },
            ..Default::default()
        },
        Arc::clone(&catalog),
        16,
        None,
    )
    .unwrap();
    let pairs = 4usize;
    let per_pair = (iters / pairs).max(1) as u64;
    let receivers: Vec<Arc<ScheduledActor>> = (0..pairs)
        .map(|_| service.spawn(catalog.plans()["Receiver"].clone(), Arc::clone(&image), 16).unwrap())
        .collect();
    let relays: Vec<Arc<ScheduledActor>> = (0..pairs)
        .map(|_| service.spawn(catalog.plans()["Relay"].clone(), Arc::clone(&image), 16).unwrap())
        .collect();
    let domain = vm.instance_id();
    let template = vec![0xA5u8; payload_bytes];
    let relay_output = catalog.plans()["Relay"].contract().handlers[0]
        .output
        .clone()
        .unwrap();
    let expected_one = payload_bytes as u64 + 0xA5 + 0xA5;
    let expected_pair = expected_one * per_pair;
    let shared_buf: celc_mir::sum_layout::SharedBytes = template.into();
    // Warmup
    let wref = Value::Record(vec![Value::U64(domain), Value::U64(receivers[0].id())]);
    let w = relays[0]
        .try_call(1, vec![wref, Value::Bytes(shared_buf.clone()), Value::U64(2)])
        .unwrap();
    let w_wire = w.receiver().recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
    let w_val = celc_actor::nested_contract::decode_typed(&relay_output, &w_wire).unwrap();
    assert_eq!(w_val, Value::Ok(Box::new(Value::U64(expected_one * 2))));

    let rss_before = rss_bytes();
    let t0 = Instant::now();
    let mut calls = Vec::with_capacity(pairs);
    for (relay, recv) in relays.iter().zip(&receivers) {
        let tref = Value::Record(vec![Value::U64(domain), Value::U64(recv.id())]);
        calls.push(
            relay
                .try_call(1, vec![tref, Value::Bytes(shared_buf.clone()), Value::U64(per_pair)])
                .unwrap(),
        );
    }
    for c in calls {
        let wire = c.receiver().recv_timeout(Duration::from_secs(30)).unwrap().unwrap();
        let val = celc_actor::nested_contract::decode_typed(&relay_output, &wire).unwrap();
        assert_eq!(
            val,
            Value::Ok(Box::new(Value::U64(expected_pair))),
            "Relay::Forward did not complete all rounds cleanly"
        );
    }
    let elapsed = t0.elapsed();
    let rss_after = rss_bytes();

    // HOST -> Relay -> Receiver -> Relay -> HOST probe, not internal RTT.
    let rtt_samples = 500usize;
    let mut rtt_lats = Vec::with_capacity(rtt_samples);
    let rtt_tref = Value::Record(vec![Value::U64(domain), Value::U64(receivers[0].id())]);
    for _ in 0..rtt_samples {
        let payload = Value::Bytes(shared_buf.clone());
        let s0 = Instant::now();
        let c = relays[0]
            .try_call(1, vec![rtt_tref.clone(), payload, Value::U64(1)])
            .unwrap();
        let wire = c.receiver().recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
        let rtt = s0.elapsed().as_nanos() as u64;
        let val = celc_actor::nested_contract::decode_typed(&relay_output, &wire).unwrap();
        assert_eq!(val, Value::Ok(Box::new(Value::U64(expected_one))));
        rtt_lats.push(rtt);
    }
    rtt_lats.sort_unstable();
    let rtt_mean_us = (rtt_lats.iter().sum::<u64>() as f64 / rtt_lats.len() as f64) / 1000.0;

    let total_ops = pairs as u64 * per_pair;
    let mb_per_sec = (total_ops as f64 * payload_bytes as f64) / (1024.0 * 1024.0) / elapsed.as_secs_f64();
    println!(
        "{{\"runtime\":\"cel_vm\",\"bench\":\"p1_large_payload_{}k\",\"workers\":{workers},\"pairs\":{pairs},\"payload_bytes\":{payload_bytes},\"ops\":{total_ops},\"wall_ms\":{:.3},\"ops_per_sec\":{:.1},\"mb_per_sec\":{:.1},\"single_rtt_mean_us\":{:.3},\"single_rtt_p50_us\":{:.3},\"single_rtt_p95_us\":{:.3},\"single_rtt_p99_us\":{:.3},\"single_rtt_scope\":\"host_relay_receiver_roundtrip\",\"rss_delta_bytes\":{}}}",
        payload_bytes / 1024,
        elapsed.as_secs_f64() * 1000.0,
        total_ops as f64 / elapsed.as_secs_f64(),
        mb_per_sec,
        rtt_mean_us,
        p(&rtt_lats, 50),
        p(&rtt_lats, 95),
        p(&rtt_lats, 99),
        rss_after.saturating_sub(rss_before)
    );
    service.shutdown();
    vm.shutdown();
}

fn main() {
    support::fail_fast();
    let workers = support::option("--workers", 4) as usize;
    bench_p1_preemption_p99(workers);
    bench_p1_large_payload(workers, 64 * 1024, 4000);
    bench_p1_large_payload(workers, 256 * 1024, 2000);
}
