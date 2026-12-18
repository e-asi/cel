//! Cel-only steady-state in-process file I/O benchmark (`cel_file_io_bench`).
//!
//! Measures `std::fs::write` + `std::fs::read` inside Cel actors without CLI cold-start overhead:
//!   - `fs_seq_64k`: sequential 64 KiB write+read roundtrips (MB/s, ops/s, P50/P99)
//!   - `fs_conc_8workers_4k`: 8 concurrent Cel actors doing 4 KiB write+read roundtrips (per-request P50/P99)
use std::{
    env, fs,
    path::PathBuf,
    sync::{Arc, Barrier},
    thread,
    time::{Duration, Instant},
};

use cel_code_lifetime::CodeImage;
use cel_nested_vm::local_actor::Catalog;
use cel_nested_vm::owned_async::Options as FrameOptions;
use cel_nested_vm::scheduled_actor::{Config, Service};
use cel_runtime::Vm;
use celc_mir::sum_layout::Value;

#[global_allocator]
static ALLOCATOR: cel_allocator::RuntimeAllocator = cel_allocator::RuntimeAllocator;

const FS_BENCH_SOURCE: &str = r#"
actor FsWorker {
    state {}
    async on RoundTrip(path: String, payload: Binary, iters: u64, max_bytes: u64) -> Result<i64, String> {
        total: i64 = 0;
        i: u64 = 0;
        plen = len(payload);
        while i < iters {
            _ = (await std::fs::write(clone(path), clone(payload)))?;
            data = (await std::fs::read(clone(path), max_bytes))?;
            if len(data) != plen -> begin
                return Err("fs length mismatch");
            end end
            if std::binary::starts_with(clone(data), clone(payload)) == false -> begin
                return Err("fs content mismatch");
            end end
            head = std::binary::read_i64(clone(data), 0, 32, true);
            tail = std::binary::read_i64(data, plen - 4, 32, true);
            total += head + tail;
            i += 1;
        }
        return Ok(total);
    }
}
"#;

fn unwrap_ok_i64(v: Value) -> i64 {
    match v {
        Value::Ok(inner) => match *inner {
            Value::I64(n) => n,
            other => panic!("expected Ok(I64), got {other:?}"),
        },
        other => panic!("expected Ok(I64), got {other:?}"),
    }
}

fn expected_digest(payload: &[u8]) -> u64 {
    let n = payload.len();
    let head = u32::from_le_bytes(payload[..4].try_into().unwrap()) as u64;
    let tail = u32::from_le_bytes(payload[n - 4..].try_into().unwrap()) as u64;
    head + tail
}

fn percentile_us(sorted_ns: &[u64], num: usize, den: usize) -> f64 {
    if sorted_ns.is_empty() {
        return 0.0;
    }
    let idx = (sorted_ns.len().saturating_sub(1) * num) / den;
    sorted_ns[idx] as f64 / 1000.0
}

fn make_payload(size: usize) -> Vec<u8> {
    (0..size)
        .map(|i| ((i * 73 + (i >> 8) * 17) & 0x7f) as u8)
        .collect()
}

fn temp_bench_dir() -> PathBuf {
    let dir = env::temp_dir().join(format!("cel_file_io_bench_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let quick = args.iter().any(|a| a == "--quick");
    let workers: usize = args
        .windows(2)
        .find(|w| w[0] == "--workers")
        .and_then(|w| w[1].parse().ok())
        .unwrap_or(4);

    let root_dir = temp_bench_dir();
    let parsed = celc_parser::parse(FS_BENCH_SOURCE).expect("parse fs bench");
    let prepared = celc_actor::local_actor::prepare(&parsed).expect("prepare fs bench");
    let image = Arc::new(CodeImage::new(1, [4; 32], 1, ()));
    let catalog =
        Arc::new(Catalog::compile(&prepared, Arc::clone(&image)).expect("compile fs catalog"));

    let mut vm = Vm::new(workers, 1024).expect("vm");
    let io_cfg = cel_nested_vm::std_io::Config {
        root: root_dir.clone(),
        file_workers: workers,
        ..Default::default()
    };
    let service = Service::attach_local(
        &vm,
        Config {
            max_actors: 256,
            frame: FrameOptions::default(),
            ..Default::default()
        },
        Arc::clone(&catalog),
        0,
        Some(io_cfg),
    )
    .expect("service");

    let plan = catalog.plans()["FsWorker"].clone();
    let h = plan
        .contract()
        .handlers
        .iter()
        .find(|h| h.name == "RoundTrip")
        .expect("RoundTrip handler");
    let rt_id = h.id;
    let rt_shape = h.output.clone().expect("RoundTrip output shape");

    // 1. Sequential 64 KiB write+read roundtrips
    let seq_rounds = if quick { 40 } else { 200 };
    let payload_64k = make_payload(64 * 1024);
    let digest_64k = expected_digest(&payload_64k);
    let seq_actor = service
        .spawn(plan.clone(), Arc::clone(&image), 0)
        .expect("spawn seq FsWorker");

    // Warmup
    let warm = seq_actor
        .try_call(
            rt_id,
            vec![
                Value::Text("seq.bin".into()),
                Value::bytes(payload_64k.clone()),
                Value::U64(5),
                Value::U64(65536),
            ],
        )
        .expect("warmup call");
    let warm_sum = unwrap_ok_i64(
        celc_actor::nested_contract::decode_typed(
            &rt_shape,
            &warm
                .receiver()
                .recv_timeout(Duration::from_secs(30))
                .expect("warmup recv")
                .expect("warmup ok"),
        )
        .expect("decode"),
    ) as u64;
    assert_eq!(warm_sum, digest_64k * 5, "warmup digest mismatch");

    let mut lat_ns = Vec::with_capacity(seq_rounds);
    let mut seq_checksum = 0u64;
    let t_total = Instant::now();
    for _ in 0..seq_rounds {
        let t0 = Instant::now();
        let call = seq_actor
            .try_call(
                rt_id,
                vec![
                    Value::Text("seq.bin".into()),
                    Value::bytes(payload_64k.clone()),
                    Value::U64(1),
                    Value::U64(65536),
                ],
            )
            .expect("try_call");
        let wire = call
            .receiver()
            .recv_timeout(Duration::from_secs(30))
            .expect("recv")
            .expect("ok");
        let val = celc_actor::nested_contract::decode_typed(&rt_shape, &wire).expect("decode");
        seq_checksum += unwrap_ok_i64(val) as u64;
        lat_ns.push(t0.elapsed().as_nanos() as u64);
    }
    let elapsed_ms = t_total.elapsed().as_secs_f64() * 1000.0;
    lat_ns.sort_unstable();
    let ops = seq_rounds as u64;
    assert_eq!(seq_checksum, digest_64k * ops, "seq digest mismatch");
    let qps = (ops as f64) / (elapsed_ms / 1000.0);
    // Each roundtrip writes 64 KiB and reads 64 KiB = 128 KiB transferred
    let mb_s = ((ops as f64) * 131072.0) / (1024.0 * 1024.0) / (elapsed_ms / 1000.0);
    println!(
        "{{\"suite\":\"cel-self\",\"bench\":\"cel_file_io_bench\",\"scenario\":\"fs_seq_64k\",\"ops\":{ops},\"elapsed_ms\":{elapsed_ms:.4},\"qps\":{qps:.2},\"throughput_mb_s\":{mb_s:.2},\"p50_us\":{:.2},\"p99_us\":{:.2},\"checksum\":{seq_checksum}}}",
        percentile_us(&lat_ns, 50, 100),
        percentile_us(&lat_ns, 99, 100)
    );

    // 2. Concurrent 8 actors x 4 KiB write+read roundtrips (per-request latency sampling)
    let conc_actors_n = 8usize;
    let conc_iters_per_actor: usize = if quick { 40 } else { 200 };
    let payload_4k = make_payload(4096);
    let digest_4k = expected_digest(&payload_4k);
    let mut actors = Vec::with_capacity(conc_actors_n);
    for _ in 0..conc_actors_n {
        actors.push(
            service
                .spawn(plan.clone(), Arc::clone(&image), 0)
                .expect("spawn conc FsWorker"),
        );
    }

    let start_barrier = Arc::new(Barrier::new(conc_actors_n + 1));
    let mut conc_lat_ns = Vec::with_capacity(conc_actors_n * conc_iters_per_actor);
    let mut conc_checksum = 0u64;
    let mut conc_ms = 0.0f64;

    thread::scope(|s| {
        let mut handles = Vec::with_capacity(conc_actors_n);
        for (idx, actor) in actors.iter().enumerate() {
            let barrier = Arc::clone(&start_barrier);
            let payload_ref = &payload_4k;
            let shape_ref = &rt_shape;
            handles.push(s.spawn(move || {
                let path_str = format!("conc-{idx}.bin");
                let mut local_lat = Vec::with_capacity(conc_iters_per_actor);
                let mut local_sum = 0u64;
                barrier.wait();
                for _ in 0..conc_iters_per_actor {
                    let req_t0 = Instant::now();
                    let call = actor
                        .try_call(
                            rt_id,
                            vec![
                                Value::Text(path_str.clone().into()),
                                Value::bytes(payload_ref.clone()),
                                Value::U64(1),
                                Value::U64(4096),
                            ],
                        )
                        .expect("try_call conc");
                    let wire = call
                        .receiver()
                        .recv_timeout(Duration::from_secs(60))
                        .expect("recv")
                        .expect("ok");
                    let val = celc_actor::nested_contract::decode_typed(shape_ref, &wire)
                        .expect("decode");
                    local_sum += unwrap_ok_i64(val) as u64;
                    local_lat.push(req_t0.elapsed().as_nanos() as u64);
                }
                (local_sum, local_lat)
            }));
        }
        start_barrier.wait();
        let t0 = Instant::now();
        for h in handles {
            let (sum, lats) = h.join().expect("worker thread");
            conc_checksum += sum;
            conc_lat_ns.extend_from_slice(&lats);
        }
        conc_ms = t0.elapsed().as_secs_f64() * 1000.0;
    });

    conc_lat_ns.sort_unstable();
    let conc_ops = (conc_actors_n * conc_iters_per_actor) as u64;
    assert_eq!(conc_checksum, digest_4k * conc_ops, "conc digest mismatch");
    let conc_qps = (conc_ops as f64) / (conc_ms / 1000.0);
    let conc_mb_s = ((conc_ops as f64) * 8192.0) / (1024.0 * 1024.0) / (conc_ms / 1000.0);
    println!(
        "{{\"suite\":\"cel-self\",\"bench\":\"cel_file_io_bench\",\"scenario\":\"fs_conc_8workers_4k\",\"ops\":{conc_ops},\"elapsed_ms\":{conc_ms:.4},\"qps\":{conc_qps:.2},\"throughput_mb_s\":{conc_mb_s:.2},\"p50_us\":{:.2},\"p99_us\":{:.2},\"checksum\":{conc_checksum}}}",
        percentile_us(&conc_lat_ns, 50, 100),
        percentile_us(&conc_lat_ns, 99, 100)
    );

    // 3. Native Rust baselines on the exact same root_dir for apples-to-apples comparison
    {
        let seq_path = root_dir.join("rust_seq.bin");
        for _ in 0..5 {
            fs::write(&seq_path, &payload_64k).expect("rust warmup write");
            let data = fs::read(&seq_path).expect("rust warmup read");
            assert_eq!(data.len(), payload_64k.len());
        }
        let mut r_lat = Vec::with_capacity(seq_rounds);
        let mut r_sum = 0u64;
        let t_total = Instant::now();
        for _ in 0..seq_rounds {
            let t0 = Instant::now();
            fs::write(&seq_path, &payload_64k).expect("rust write");
            let data = fs::read(&seq_path).expect("rust read");
            assert!(data.len() == payload_64k.len() && data.starts_with(&payload_64k));
            let head = u32::from_le_bytes(data[..4].try_into().unwrap()) as u64;
            let tail = u32::from_le_bytes(data[data.len() - 4..].try_into().unwrap()) as u64;
            r_sum += head + tail;
            r_lat.push(t0.elapsed().as_nanos() as u64);
        }
        let r_ms = t_total.elapsed().as_secs_f64() * 1000.0;
        r_lat.sort_unstable();
        assert_eq!(r_sum, digest_64k * ops);
        let r_qps = (ops as f64) / (r_ms / 1000.0);
        let r_mb_s = ((ops as f64) * 131072.0) / (1024.0 * 1024.0) / (r_ms / 1000.0);
        println!(
            "{{\"suite\":\"cel-self\",\"bench\":\"cel_file_io_bench\",\"scenario\":\"rust_native_seq_64k\",\"ops\":{ops},\"elapsed_ms\":{r_ms:.4},\"qps\":{r_qps:.2},\"throughput_mb_s\":{r_mb_s:.2},\"p50_us\":{:.2},\"p99_us\":{:.2},\"checksum\":{r_sum}}}",
            percentile_us(&r_lat, 50, 100),
            percentile_us(&r_lat, 99, 100)
        );
    }
    {
        let start_b = Arc::new(Barrier::new(conc_actors_n + 1));
        let mut r_lat = Vec::with_capacity(conc_actors_n * conc_iters_per_actor);
        let mut r_sum = 0u64;
        let mut r_ms = 0.0f64;
        thread::scope(|s| {
            let mut handles = Vec::with_capacity(conc_actors_n);
            for idx in 0..conc_actors_n {
                let barrier = Arc::clone(&start_b);
                let path = root_dir.join(format!("rust_conc-{idx}.bin"));
                let payload_ref = &payload_4k;
                handles.push(s.spawn(move || {
                    let mut local_lat = Vec::with_capacity(conc_iters_per_actor);
                    let mut local_sum = 0u64;
                    barrier.wait();
                    for _ in 0..conc_iters_per_actor {
                        let t0 = Instant::now();
                        fs::write(&path, payload_ref).expect("rust conc write");
                        let data = fs::read(&path).expect("rust conc read");
                        assert!(data.len() == payload_ref.len() && data.starts_with(payload_ref));
                        let head = u32::from_le_bytes(data[..4].try_into().unwrap()) as u64;
                        let tail = u32::from_le_bytes(data[data.len() - 4..].try_into().unwrap()) as u64;
                        local_sum += head + tail;
                        local_lat.push(t0.elapsed().as_nanos() as u64);
                    }
                    (local_sum, local_lat)
                }));
            }
            start_b.wait();
            let t0 = Instant::now();
            for h in handles {
                let (sum, lats) = h.join().expect("rust conc worker");
                r_sum += sum;
                r_lat.extend_from_slice(&lats);
            }
            r_ms = t0.elapsed().as_secs_f64() * 1000.0;
        });
        r_lat.sort_unstable();
        assert_eq!(r_sum, digest_4k * conc_ops);
        let r_qps = (conc_ops as f64) / (r_ms / 1000.0);
        let r_mb_s = ((conc_ops as f64) * 8192.0) / (1024.0 * 1024.0) / (r_ms / 1000.0);
        println!(
            "{{\"suite\":\"cel-self\",\"bench\":\"cel_file_io_bench\",\"scenario\":\"rust_native_conc_8workers_4k\",\"ops\":{conc_ops},\"elapsed_ms\":{r_ms:.4},\"qps\":{r_qps:.2},\"throughput_mb_s\":{r_mb_s:.2},\"p50_us\":{:.2},\"p99_us\":{:.2},\"checksum\":{r_sum}}}",
            percentile_us(&r_lat, 50, 100),
            percentile_us(&r_lat, 99, 100)
        );
    }

    drop(service);
    let _ = vm.shutdown();
    let _ = fs::remove_dir_all(&root_dir);
}
