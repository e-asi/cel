#[path = "../../cel-distributed/examples/support/mod.rs"]
mod support;

use std::sync::Arc;
use std::time::{Duration, Instant};
use cel_code_lifetime::CodeImage;
use cel_nested_vm::local_actor::Catalog;
use cel_nested_vm::owned_async::Options;
use cel_nested_vm::scheduled_actor::{Config, ScheduledActor, Service};
use cel_runtime::Vm;
use celc_mir::ordered_map::OrderedMap;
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

fn bench_spawn_100k() {
    let source = "actor Leaf { state { v: u64 = 0; } on Set(x: u64) { state.v = x; } on Get() -> u64 { return state.v; } }";
    let (catalog, image) = compile_catalog(source);
    let count: usize = support::option("--actors", 100_000) as usize;
    let mut vm = Vm::new(4, 128).unwrap();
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
    // Warm up allocator / directory before measuring RSS delta
    let _warm = service.spawn(Arc::clone(&plan), Arc::clone(&image), 0).unwrap();
    let rss_before = rss_bytes();
    let start = Instant::now();
    let mut actors: Vec<Arc<ScheduledActor>> = Vec::with_capacity(count);
    for _ in 0..count {
        actors.push(service.spawn(Arc::clone(&plan), Arc::clone(&image), 0).unwrap());
    }
    let elapsed = start.elapsed();
    let rss_after = rss_bytes();
    let delta = rss_after.saturating_sub(rss_before);
    let bytes_per_actor = delta as f64 / count as f64;
    let struct_size = std::mem::size_of::<ScheduledActor>();
    let spawns_per_sec = count as f64 / elapsed.as_secs_f64();
    println!(
        "{{\"runtime\":\"cel_vm\",\"bench\":\"spawn_100k\",\"actors\":{count},\"wall_ms\":{:.3},\"spawns_per_sec\":{:.1},\"rss_before_bytes\":{rss_before},\"rss_after_bytes\":{rss_after},\"rss_delta_bytes\":{delta},\"bytes_per_actor\":{:.1},\"struct_bytes\":{struct_size}}}",
        elapsed.as_secs_f64() * 1000.0,
        spawns_per_sec,
        bytes_per_actor
    );
    drop(actors);
    service.shutdown();
    vm.shutdown();
}

#[allow(clippy::too_many_arguments)]
fn run_concurrent_calls(
    bench_name: &str,
    source: &str,
    actor_name: &str,
    handler_id: u32,
    workers: usize,
    actor_count: usize,
    calls_per_actor: usize,
    make_args: impl Fn(usize) -> Vec<Value> + Sync,
) {
    let (catalog, image) = compile_catalog(source);
    let mut vm = Vm::new(workers, 128).unwrap();
    let service = Service::attach_local(
        &vm,
        Config {
            max_actors: actor_count + 16,
            ..Default::default()
        },
        Arc::clone(&catalog),
        0,
        None,
    )
    .unwrap();
    let plan = catalog.plans()[actor_name].clone();
    let actors: Vec<Arc<ScheduledActor>> = (0..actor_count)
        .map(|_| service.spawn(Arc::clone(&plan), Arc::clone(&image), 0).unwrap())
        .collect();
    // Warmup
    for actor in &actors {
        let c = actor.try_call(handler_id, make_args(0)).unwrap();
        c.receiver().recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
    }
    let total_calls = actor_count * calls_per_actor;
    let start = Instant::now();
    let latencies: Vec<u64> = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(actor_count);
        for (idx, actor) in actors.iter().enumerate() {
            let make_args = &make_args;
            handles.push(scope.spawn(move || {
                let mut local = Vec::with_capacity(calls_per_actor);
                for i in 0..calls_per_actor {
                    let t0 = Instant::now();
                    let call = actor
                        .try_call_with_options(handler_id, make_args(idx * calls_per_actor + i), Options::default())
                        .unwrap();
                    call.receiver().recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
                    local.push(t0.elapsed().as_nanos() as u64);
                }
                local
            }));
        }
        let mut all = Vec::with_capacity(total_calls);
        for h in handles {
            all.extend(h.join().unwrap());
        }
        all
    });
    let elapsed = start.elapsed();
    let mut sorted = latencies;
    sorted.sort_unstable();
    let throughput = total_calls as f64 / elapsed.as_secs_f64();
    println!(
        "{{\"runtime\":\"cel_vm\",\"bench\":\"{bench_name}\",\"workers\":{workers},\"actors\":{actor_count},\"ops\":{total_calls},\"wall_ms\":{:.3},\"ops_per_sec\":{:.1},\"p50_us\":{:.3},\"p95_us\":{:.3},\"p99_us\":{:.3}}}",
        elapsed.as_secs_f64() * 1000.0,
        throughput,
        p(&sorted, 50),
        p(&sorted, 95),
        p(&sorted, 99)
    );
    service.shutdown();
    vm.shutdown();
}

fn bench_table_leaderboard(workers: usize) {
    let source = r#"
    actor Leaderboard {
        state { table: u64 = 0; }
        on Init() -> Result<u64, String> {
            t = std::table::new(16, 1048576)?;
            assert(std::table::put(t, <<1>>, <<"init">>)?) ;
            state.table = t;
            return Ok(t);
        }
        on Publish(snapshot: Binary) -> Result<bool, String> {
            return std::table::put(state.table, <<1>>, snapshot);
        }
    }
    actor Player {
        on ReadBoard(table: u64) -> Result<u64, String> {
            case std::table::get(table, <<1>>)? of
                Some(bytes) -> begin return Ok(len(bytes)); end;
                None -> begin return Err("missing"); end
            end
        }
    }
    "#;
    let (catalog, image) = compile_catalog(source);
    let mut vm = Vm::new(workers, 128).unwrap();
    let service = Service::attach_local(
        &vm,
        Config {
            max_actors: 64,
            ..Default::default()
        },
        Arc::clone(&catalog),
        0,
        None,
    )
    .unwrap();
    let board = service
        .spawn(catalog.plans()["Leaderboard"].clone(), Arc::clone(&image), 0)
        .unwrap();
    let init = board.try_call(1, vec![]).unwrap();
    let wire = init.receiver().recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
    let shape = catalog.plans()["Leaderboard"].contract().handlers[0]
        .output
        .clone()
        .unwrap();
    let Value::Ok(table_val) = celc_actor::nested_contract::decode_typed(&shape, &wire).unwrap() else {
        panic!("init failed");
    };
    let Value::U64(table_id) = *table_val else {
        panic!("expected table id");
    };
    let players: Vec<Arc<ScheduledActor>> = (0..8)
        .map(|_| service.spawn(catalog.plans()["Player"].clone(), Arc::clone(&image), 0).unwrap())
        .collect();
    let calls_per_player = 2000usize;
    let stop = std::sync::atomic::AtomicBool::new(false);
    let start = Instant::now();
    let latencies: Vec<u64> = std::thread::scope(|scope| {
        let stop_ref = &stop;
        let board_ref = &board;
        let writer = scope.spawn(move || {
            let mut round = 0u64;
            while !stop_ref.load(std::sync::atomic::Ordering::Relaxed) {
                let snap = vec![(round % 251) as u8; 1024];
                let c = board_ref.try_call(2, vec![Value::Bytes(snap.into())]).unwrap();
                let _ = c.receiver().recv_timeout(Duration::from_secs(5));
                round += 1;
            }
            round
        });
        let mut readers = Vec::with_capacity(players.len());
        for player in &players {
            readers.push(scope.spawn(move || {
                let mut local = Vec::with_capacity(calls_per_player);
                for _ in 0..calls_per_player {
                    let t0 = Instant::now();
                    let c = player.try_call(1, vec![Value::U64(table_id)]).unwrap();
                    c.receiver().recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
                    local.push(t0.elapsed().as_nanos() as u64);
                }
                local
            }));
        }
        let mut all = Vec::with_capacity(players.len() * calls_per_player);
        for r in readers {
            all.extend(r.join().unwrap());
        }
        stop_ref.store(true, std::sync::atomic::Ordering::Relaxed);
        let _writes = writer.join().unwrap();
        all
    });
    let elapsed = start.elapsed();
    let mut sorted = latencies;
    sorted.sort_unstable();
    let ops = sorted.len();
    println!(
        "{{\"runtime\":\"cel_vm\",\"bench\":\"table_leaderboard\",\"workers\":{workers},\"actors\":9,\"ops\":{ops},\"wall_ms\":{:.3},\"ops_per_sec\":{:.1},\"p50_us\":{:.3},\"p95_us\":{:.3},\"p99_us\":{:.3}}}",
        elapsed.as_secs_f64() * 1000.0,
        ops as f64 / elapsed.as_secs_f64(),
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
    bench_spawn_100k();

    // 1. Scalar u64 concurrent scheduling
    run_concurrent_calls(
        "scalar_u64",
        "actor Counter { state { total: u64 = 0; } on Add(v: u64) -> u64 { state.total += v; return state.total; } }",
        "Counter",
        1,
        workers,
        16,
        3000,
        |i| vec![Value::U64((i % 7 + 1) as u64)],
    );

    // 2. 4 KiB Binary payload concurrent scheduling
    let bin_template = vec![0x5Au8; 4096];
    run_concurrent_calls(
        "binary_4k",
        "actor BinEcho { on Process(b: Binary) -> u64 { return len(b) + b[0] + b[4095]; } }",
        "BinEcho",
        1,
        workers,
        16,
        2000,
        |_| vec![Value::Bytes(bin_template.clone().into())],
    );

    // 3. Struct + Vec<u64> (64 elements) concurrent scheduling
    let vec_template: celc_mir::sum_layout::SharedVec = (0..64u64).map(Value::U64).collect();
    run_concurrent_calls(
        "struct_vec64",
        r#"
        struct Packet { id: u64, items: Vec<u64> }
        actor PacketProc {
            on Sum(p: Packet) -> u64 {
                acc: u64 = p.id;
                for x in p.items { acc += x }
                return acc;
            }
        }
        "#,
        "PacketProc",
        1,
        workers,
        16,
        1500,
        |i| {
            vec![Value::Record(vec![
                Value::U64(i as u64),
                Value::Vector {
                    capacity: 64,
                    elements: vec_template.clone(),
                },
            ])]
        },
    );

    // 4. Map<String, u64> (16 keys) concurrent scheduling
    let mut map_template = OrderedMap::default();
    for k in 0..16u64 {
        map_template.put(Value::Text(format!("k{k}")), Value::U64(k * 3 + 1));
    }
    run_concurrent_calls(
        "map_16",
        r#"
        actor MapProc {
            on ReadSum(m: Map<String, u64>) -> u64 {
                acc: u64 = 0;
                case map_get(m, "k0") of Some(v) -> begin acc += v; end; None -> begin end end
                case map_get(m, "k5") of Some(v) -> begin acc += v; end; None -> begin end end
                case map_get(m, "k10") of Some(v) -> begin acc += v; end; None -> begin end end
                case map_get(m, "k15") of Some(v) -> begin acc += v; end; None -> begin end end
                return acc;
            }
        }
        "#,
        "MapProc",
        1,
        workers,
        16,
        1500,
        |_| vec![Value::Map(map_template.clone())],
    );

    // 5. Leaderboard std_table Top 100 snapshot + concurrent Player reads
    bench_table_leaderboard(workers);
}
