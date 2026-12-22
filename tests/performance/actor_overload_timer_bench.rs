//! Actor overload & timer interference benchmark:
//! Sweeps fixed arrival rates against a bounded-mailbox actor while concurrently running
//! lightweight RPC probes and short timers, verifying exact sent == succeeded + cancelled + timed_out + rejected.
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use cel_code_lifetime::CodeImage;
use cel_nested_vm::local_actor::Catalog;
use cel_nested_vm::owned_async::Options;
use cel_nested_vm::scheduled_actor::{Config, ScheduledActor, Service};
use cel_runtime::Vm;
use cel_timer::TimerService;
use celc_mir::sum_layout::Value;

fn compile_catalog(source: &str) -> (Arc<Catalog>, Arc<CodeImage>) {
    let parsed = celc_parser::parse(source).expect("parse actor source");
    let prepared = celc_actor::local_actor::prepare(&parsed).expect("prepare actor");
    let image = Arc::new(CodeImage::new(1, [1; 32], 1, ()));
    let catalog = Arc::new(Catalog::compile(&prepared, Arc::clone(&image)).expect("compile catalog"));
    (catalog, image)
}

fn percentile_us(samples: &mut [f64], pct: usize) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    samples.sort_by(|a, b| a.total_cmp(b));
    let idx = ((samples.len() * pct).div_ceil(100)).saturating_sub(1).min(samples.len() - 1);
    samples[idx]
}

fn run_rate_step(
    workers: usize,
    rate_per_sec: u64,
    duration_ms: u64,
    mailbox_cap: usize,
    work_iters: u64,
) {
    let source = include_str!("actor_overload_timer_bench.cer");
    let (catalog, image) = compile_catalog(source);
    let mut vm = Vm::new(workers, 256).expect("vm");
    let service = Service::attach_local(
        &vm,
        Config {
            max_actors: 64,
            frame: Options::default(),
            ..Default::default()
        },
        Arc::clone(&catalog),
        mailbox_cap,
        None,
    )
    .expect("service");

    let target: Arc<ScheduledActor> = service
        .spawn(catalog.plans()["LoadTarget"].clone(), Arc::clone(&image), 0)
        .expect("spawn target");
    let rpc: Arc<ScheduledActor> = service
        .spawn(catalog.plans()["LightRpc"].clone(), Arc::clone(&image), 0)
        .expect("spawn rpc");

    // Warmup JIT
    let w = target.try_call(1, vec![Value::U64(64), Value::U64(1)]).expect("warmup target");
    w.receiver().recv_timeout(Duration::from_secs(5)).expect("warmup recv").expect("warmup ok");
    let r = rpc.try_call(1, vec![Value::U64(1)]).expect("warmup rpc");
    r.receiver().recv_timeout(Duration::from_secs(5)).expect("warmup rpc recv").expect("warmup rpc ok");

    let stop = AtomicBool::new(false);
    let sent = AtomicU64::new(0);
    let succeeded = AtomicU64::new(0);
    let cancelled = AtomicU64::new(0);
    let timed_out = AtomicU64::new(0);
    let rejected = AtomicU64::new(0);
    let queue_peak = AtomicU64::new(0);

    let interval_ns = (1_000_000_000u64 / rate_per_sec.max(1)).max(1);
    let window = Duration::from_millis(duration_ms);
    let start = Instant::now();

    let (mut rpc_lats_us, mut timer_jitter_us, drain_ms) = std::thread::scope(|scope| {
        let stop_ref = &stop;
        let target_ref = &target;
        let rpc_ref = &rpc;
        let sent_ref = &sent;
        let succ_ref = &succeeded;
        let cancel_ref = &cancelled;
        let timeout_ref = &timed_out;
        let rej_ref = &rejected;
        let peak_ref = &queue_peak;

        // 1. Fixed arrival rate producer
        let producer = scope.spawn(move || {
            let mut in_flight = Vec::new();
            let mut seq = 0u64;
            let mut next_due = start;
            while Instant::now() < start + window {
                let now = Instant::now();
                if now < next_due {
                    let wait = next_due - now;
                    if wait > Duration::from_micros(200) {
                        std::thread::sleep(wait - Duration::from_micros(100));
                    } else {
                        std::hint::spin_loop();
                    }
                    continue;
                }
                seq += 1;
                sent_ref.fetch_add(1, Ordering::Relaxed);
                match target_ref.try_call(1, vec![Value::U64(work_iters), Value::U64(seq)]) {
                    Ok(call) => {
                        in_flight.push((next_due, call));
                        let pending = in_flight.len() as u64;
                        peak_ref.fetch_max(pending, Ordering::Relaxed);
                    }
                    Err(_) => {
                        rej_ref.fetch_add(1, Ordering::Relaxed);
                    }
                }
                // Reap completed calls non-blockingly so in_flight tracks active backlog
                in_flight.retain(|(_, call)| match call.receiver().try_recv() {
                    Ok(Ok(_)) => {
                        succ_ref.fetch_add(1, Ordering::Relaxed);
                        false
                    }
                    Ok(Err(_)) => {
                        cancel_ref.fetch_add(1, Ordering::Relaxed);
                        false
                    }
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        cancel_ref.fetch_add(1, Ordering::Relaxed);
                        false
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => true,
                });
                next_due += Duration::from_nanos(interval_ns);
            }

            // Drain remaining in-flight requests and measure recovery/drain time
            let drain_start = Instant::now();
            for (_, call) in in_flight {
                match call.receiver().recv_timeout(Duration::from_secs(5)) {
                    Ok(Ok(_)) => {
                        succ_ref.fetch_add(1, Ordering::Relaxed);
                    }
                    Ok(Err(_)) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        cancel_ref.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        timeout_ref.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            drain_start.elapsed().as_secs_f64() * 1e3
        });

        // 2. Concurrent lightweight RPC probe (measures planned-send-to-reply latency)
        let rpc_probe = scope.spawn(move || {
            let mut lats = Vec::new();
            let mut i = 0u64;
            let mut due = start + Duration::from_millis(5);
            while !stop_ref.load(Ordering::Relaxed) && Instant::now() < start + window {
                let now = Instant::now();
                if now < due {
                    std::thread::sleep(due - now);
                }
                i += 1;
                if let Ok(call) = rpc_ref.try_call(1, vec![Value::U64(i)]) {
                    if let Ok(Ok(_)) = call.receiver().recv_timeout(Duration::from_secs(2)) {
                        lats.push(due.elapsed().as_secs_f64() * 1e6);
                    }
                }
                due += Duration::from_millis(5);
            }
            lats
        });

        // 3. Concurrent short timer jitter probe using real cel_timer::TimerService
        let timer_probe = scope.spawn(move || {
            let timers = TimerService::start(1024);
            let mut jitter = Vec::new();
            let step = Duration::from_millis(5);
            while !stop_ref.load(Ordering::Relaxed) && Instant::now() < start + window {
                let (tx, rx) = std::sync::mpsc::channel();
                let deadline = Instant::now() + step;
                if timers.schedule(step, move || {
                    let _ = tx.send(Instant::now());
                }).is_ok() {
                    if let Ok(fired_at) = rx.recv_timeout(Duration::from_secs(2)) {
                        let late_us = fired_at.saturating_duration_since(deadline).as_secs_f64() * 1e6;
                        jitter.push(late_us);
                    }
                }
            }
            jitter
        });

        let drain_ms = producer.join().expect("producer");
        stop.store(true, Ordering::Relaxed);
        let rpc_lats = rpc_probe.join().expect("rpc_probe");
        let timer_jit = timer_probe.join().expect("timer_probe");
        (rpc_lats, timer_jit, drain_ms)
    });

    let s = sent.load(Ordering::Relaxed);
    let ok = succeeded.load(Ordering::Relaxed);
    let can = cancelled.load(Ordering::Relaxed);
    let to = timed_out.load(Ordering::Relaxed);
    let rej = rejected.load(Ordering::Relaxed);
    assert_eq!(
        s,
        ok + can + to + rej,
        "accounting mismatch: sent={s} != ok={ok} + cancelled={can} + timed_out={to} + rejected={rej}"
    );

    let rpc_p99 = percentile_us(&mut rpc_lats_us, 99);
    let timer_p99 = percentile_us(&mut timer_jitter_us, 99);
    let peak = queue_peak.load(Ordering::Relaxed);

    println!(
        "{{\"suite\":\"actors\",\"case\":\"overload_rate_{rate_per_sec}\",\"rate_per_sec\":{rate_per_sec},\"sent\":{s},\"succeeded\":{ok},\"cancelled\":{can},\"timed_out\":{to},\"rejected\":{rej},\"queue_peak\":{peak},\"drain_ms\":{drain_ms:.2},\"p99_us\":{rpc_p99:.2},\"timer_jitter_p99_us\":{timer_p99:.2},\"verified\":true}}"
    );

    vm.shutdown();
}

fn main() {
    let mut workers: usize = 2;
    let mut rates: Vec<u64> = vec![2_000, 10_000, 25_000];
    let mut duration_ms: u64 = 500;
    let mut mailbox_cap: usize = 256;
    let mut work_iters: u64 = 512;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--quick" => {
                rates = vec![1_000, 5_000];
                duration_ms = 200;
            }
            "--workers" => workers = args.next().expect("--workers").parse().expect("usize"),
            "--rates" => {
                let raw = args.next().expect("--rates");
                rates = raw.split(',').map(|s| s.parse().expect("u64")).collect();
            }
            "--duration-ms" => duration_ms = args.next().expect("--duration-ms").parse().expect("u64"),
            "--mailbox-cap" => mailbox_cap = args.next().expect("--mailbox-cap").parse().expect("usize"),
            "--work-iters" => work_iters = args.next().expect("--work-iters").parse().expect("u64"),
            other => panic!("unknown argument: {other}"),
        }
    }
    for rate in rates {
        run_rate_step(workers, rate, duration_ms, mailbox_cap, work_iters);
    }
    // Genuine saturation/overload tier: bounded mailbox + heavier handler work to exercise rejections & drain recovery.
    run_rate_step(workers, 50_000, duration_ms.min(400), 32, work_iters.max(4096));
}
