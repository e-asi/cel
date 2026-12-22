//! Service soak, traffic-bearing repeated live upgrades (with old CodeImage retirement),
//! and Observer ON vs OFF A/B overhead benchmark.
#[path = "../../src/cel-distributed/examples/support/mod.rs"]
mod support;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};
use cel_code_lifetime::CodeImage;
use cel_nested_vm::async_actor::{Plan, UpgradeStatus};
use cel_nested_vm::local_actor::Catalog;
use cel_nested_vm::owned_async::Options;
use cel_nested_vm::scheduled_actor::{Config, ScheduledActor, Service};
use cel_runtime::Vm;
use celc_actor::nested_contract::decode_typed;
use celc_mir::sum_layout::{Value, ValueShape};

fn percentile_us(samples: &mut [f64], pct: usize) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    samples.sort_by(|a, b| a.total_cmp(b));
    let idx = ((samples.len() * pct).div_ceil(100)).saturating_sub(1).min(samples.len() - 1);
    samples[idx]
}

fn rss_bytes() -> usize {
    support::Metrics::start().finish().2.unwrap_or(0)
}

fn compile_catalog(source: &str) -> (Arc<Catalog>, Arc<CodeImage>) {
    let parsed = celc_parser::parse(source).expect("parse actor");
    let prepared = celc_actor::local_actor::prepare(&parsed).expect("prepare actor");
    let image = Arc::new(CodeImage::new(1, [1; 32], 1, ()));
    let catalog = Arc::new(Catalog::compile(&prepared, Arc::clone(&image)).expect("compile catalog"));
    (catalog, image)
}

fn run_observer_ab(workers: usize, duration_ms: u64, observer_on: bool) -> (f64, f64, f64, usize) {
    let source = include_str!("service_soak_upgrade_observer_bench.cer");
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
        0,
        None,
    )
    .expect("service");

    let actors: Vec<Arc<ScheduledActor>> = (0..4)
        .map(|_| service.spawn(catalog.plans()["Worker"].clone(), Arc::clone(&image), 0).expect("spawn"))
        .collect();
    for a in &actors {
        let c = a.try_call(1, vec![Value::U64(1)]).expect("warmup");
        c.receiver().recv_timeout(Duration::from_secs(5)).expect("warmup recv").expect("warmup ok");
    }

    let stop = AtomicBool::new(false);
    let ops = AtomicU64::new(0);
    let polls = AtomicU64::new(0);
    let window = Duration::from_millis(duration_ms);
    let start = Instant::now();

    struct StopGuard<'a>(&'a AtomicBool);
    impl Drop for StopGuard<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    let mut lats = std::thread::scope(|scope| {
        let _stop_guard = StopGuard(&stop);
        let stop_ref = &stop;
        let ops_ref = &ops;
        let polls_ref = &polls;

        let poller = if observer_on {
            let obs = service.observer();
            Some(scope.spawn(move || {
                while !stop_ref.load(Ordering::Acquire) {
                    let _ = obs.summary();
                    let _ = obs.actors(None, 64);
                    let _ = obs.scheduler();
                    let _ = obs.tables(None, 32);
                    polls_ref.fetch_add(1, Ordering::Relaxed);
                    std::thread::sleep(Duration::from_millis(5));
                }
            }))
        } else {
            None
        };

        let mut samples = Vec::new();
        let mut i = 0u64;
        while Instant::now() < start + window {
            let actor = &actors[(i as usize) % actors.len()];
            let t0 = Instant::now();
            let call = actor.try_call(1, vec![Value::U64(i)]).expect("call");
            call.receiver().recv_timeout(Duration::from_secs(5)).expect("recv").expect("ok");
            samples.push(t0.elapsed().as_secs_f64() * 1e6);
            ops_ref.fetch_add(1, Ordering::Relaxed);
            i += 1;
        }
        stop_ref.store(true, Ordering::Relaxed);
        if let Some(h) = poller {
            h.join().expect("poller");
        }
        samples
    });

    let elapsed_s = start.elapsed().as_secs_f64();
    let total_ops = ops.load(Ordering::Relaxed);
    let ops_per_sec = total_ops as f64 / elapsed_s.max(1e-9);
    let p50 = percentile_us(&mut lats, 50);
    let p99 = percentile_us(&mut lats, 99);
    let rss = rss_bytes();
    let label = if observer_on { "observer_on" } else { "observer_off" };
    println!(
        "{{\"suite\":\"service\",\"case\":\"{label}\",\"ops\":{total_ops},\"ops_per_sec\":{ops_per_sec:.1},\"p50_us\":{p50:.2},\"p99_us\":{p99:.2},\"observer_polls\":{},\"rss_bytes\":{rss},\"verified\":true}}",
        polls.load(Ordering::Relaxed)
    );
    service.shutdown();
    vm.shutdown();
    (ops_per_sec, p50, p99, rss)
}

fn compile_versioned_plan(version: u32) -> (Arc<Plan>, Arc<CodeImage>) {
    let source = format!(
        r#"
        actor LiveService {{
            state {{ count: i64 = 0; }}
            on Step(delta: i64) -> i64 {{
                state.count = state.count + delta;
                return state.count * 100 + {version};
            }}
        }}
        "#
    );
    let parsed = celc_parser::parse(&source).expect("parse versioned actor");
    let plan = Arc::new(
        Plan::compile_external(&parsed, "LiveService", version, &[]).expect("compile plan"),
    );
    let mut hash = [0u8; 32];
    hash[0] = version as u8;
    let image = Arc::new(CodeImage::new(version as u64, hash, version, ()));
    (plan, image)
}

fn run_live_upgrade_under_traffic(workers: usize, upgrades: u32, calls_per_version: u64) {
    let mut vm = Vm::new(workers, 256).expect("vm");
    let service = Service::attach(
        &vm,
        Config {
            max_actors: 32,
            frame: Options::default(),
            ..Default::default()
        },
    )
    .expect("service");

    let (plan1, image1) = compile_versioned_plan(1);
    let mut retired_pins: Vec<Weak<CodeImage>> = vec![Arc::downgrade(&image1)];
    let actor = service.spawn(plan1, image1, 64).expect("spawn v1");

    let stop = AtomicBool::new(false);
    let completed = AtomicU64::new(0);
    let errors = AtomicU64::new(0);
    let max_seen_ver = AtomicU64::new(1);

    struct AliveGuard<'a>(&'a AtomicBool);
    impl Drop for AliveGuard<'_> {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
        }
    }
    let traffic_alive = AtomicBool::new(true);

    let mut lats = std::thread::scope(|scope| {
        let stop_ref = &stop;
        let alive_ref = &traffic_alive;
        let actor_ref = &actor;
        let completed_ref = &completed;
        let errors_ref = &errors;
        let max_ver_ref = &max_seen_ver;

        let traffic = scope.spawn(move || {
            let _alive = AliveGuard(alive_ref);
            let mut samples = Vec::new();
            let mut prev_count = 0i64;
            let mut prev_ver = 1i64;
            while !stop_ref.load(Ordering::Relaxed) {
                let t0 = Instant::now();
                match actor_ref.try_call(1, vec![Value::I64(1)]) {
                    Ok(call) => match call.receiver().recv_timeout(Duration::from_secs(5)) {
                        Ok(Ok(reply)) => {
                            samples.push(t0.elapsed().as_secs_f64() * 1e6);
                            let val = match decode_typed(&ValueShape::I64, &reply).expect("decode i64") {
                                Value::I64(v) => v,
                                other => panic!("unexpected reply: {other:?}"),
                            };
                            let count = val / 100;
                            let ver = val % 100;
                            assert_eq!(count, prev_count + 1, "state count continuity broken across upgrade");
                            assert!(ver >= prev_ver, "code version regressed: {ver} < {prev_ver}");
                            prev_count = count;
                            prev_ver = ver;
                            max_ver_ref.fetch_max(ver as u64, Ordering::Relaxed);
                            completed_ref.fetch_add(1, Ordering::Relaxed);
                        }
                        _ => {
                            errors_ref.fetch_add(1, Ordering::Relaxed);
                        }
                    },
                    Err(_) => {
                        std::thread::yield_now();
                    }
                }
            }
            samples
        });

        for next_ver in 2..=upgrades {
            let target_calls = completed.load(Ordering::Relaxed) + calls_per_version;
            let wait_deadline = Instant::now() + Duration::from_secs(30);
            while completed.load(Ordering::Relaxed) < target_calls {
                assert!(traffic_alive.load(Ordering::Acquire), "traffic thread exited before reaching {target_calls} calls");
                assert!(Instant::now() < wait_deadline, "timed out waiting for {target_calls} calls");
                std::thread::sleep(Duration::from_millis(1));
            }
            let (next_plan, next_image) = compile_versioned_plan(next_ver);
            let next_pin = Arc::downgrade(&next_image);
            let req = actor
                .request_upgrade(next_plan, next_image)
                .expect("request_upgrade");
            let deadline = Instant::now() + Duration::from_secs(5);
            while !matches!(req.status(), UpgradeStatus::Applied { .. }) {
                assert!(Instant::now() < deadline, "upgrade to v{next_ver} did not apply");
                std::thread::sleep(Duration::from_millis(1));
            }
            retired_pins.push(next_pin);
        }

        let final_target = completed.load(Ordering::Relaxed) + calls_per_version;
        let final_deadline = Instant::now() + Duration::from_secs(30);
        while completed.load(Ordering::Relaxed) < final_target
            || max_seen_ver.load(Ordering::Relaxed) < upgrades as u64
        {
            assert!(traffic_alive.load(Ordering::Acquire), "traffic thread exited before reaching {final_target} calls");
            assert!(Instant::now() < final_deadline, "timed out waiting for {final_target} calls on v{upgrades}");
            std::thread::sleep(Duration::from_millis(1));
        }
        stop.store(true, Ordering::Release);
        traffic.join().expect("traffic")
    });

    assert_eq!(errors.load(Ordering::Relaxed), 0, "live upgrade must produce 0 errors");
    assert_eq!(max_seen_ver.load(Ordering::Relaxed), upgrades as u64);

    // Every previous CodeImage (all except the active final version) must be retired & dropped.
    let retired_count = retired_pins[..retired_pins.len() - 1]
        .iter()
        .filter(|w| w.upgrade().is_none())
        .count();
    assert_eq!(
        retired_count,
        (upgrades - 1) as usize,
        "all old CodeImages must be reclaimed after upgrade"
    );

    let p50 = percentile_us(&mut lats, 50);
    let p99 = percentile_us(&mut lats, 99);
    let rss = rss_bytes();
    println!(
        "{{\"suite\":\"service\",\"case\":\"live_upgrade_under_traffic\",\"upgrades\":{},\"completed\":{},\"errors\":0,\"retired_images\":{retired_count},\"p50_us\":{p50:.2},\"p99_us\":{p99:.2},\"rss_bytes\":{rss},\"verified\":true}}",
        upgrades - 1,
        completed.load(Ordering::Relaxed)
    );

    service.shutdown();
    vm.shutdown();
}

fn main() {
    let mut workers: usize = 2;
    let mut duration_ms: u64 = 500;
    let mut upgrades: u32 = 5;
    let mut calls_per_version: u64 = 200;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--quick" => {
                duration_ms = 200;
                upgrades = 3;
                calls_per_version = 80;
            }
            "--workers" => workers = args.next().expect("--workers").parse().expect("usize"),
            "--duration-ms" => duration_ms = args.next().expect("--duration-ms").parse().expect("u64"),
            "--upgrades" => upgrades = args.next().expect("--upgrades").parse().expect("u32"),
            "--calls-per-version" => calls_per_version = args.next().expect("--calls-per-version").parse().expect("u64"),
            other => panic!("unknown argument: {other}"),
        }
    }

    let (off_ops, _, off_p99, _) = run_observer_ab(workers, duration_ms, false);
    let (on_ops, _, on_p99, _) = run_observer_ab(workers, duration_ms, true);
    let overhead_pct = if off_ops > 0.0 {
        ((off_ops - on_ops) / off_ops) * 100.0
    } else {
        0.0
    };
    println!(
        "{{\"suite\":\"service\",\"case\":\"observer_ab_delta\",\"off_ops_per_sec\":{off_ops:.1},\"on_ops_per_sec\":{on_ops:.1},\"off_p99_us\":{off_p99:.2},\"on_p99_us\":{on_p99:.2},\"overhead_pct\":{overhead_pct:.2},\"verified\":true}}"
    );

    run_live_upgrade_under_traffic(workers, upgrades, calls_per_version);
}
