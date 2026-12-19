//! Persistent store (`dets` / `disk_log` backend via `std::store::*`) benchmark
//! with same-host native `redb` baseline (`cel_store_bench`).
//!
//! Scenarios:
//!   - `dets_put_seq`: 200 durable 256 B `std::store::put` commits
//!   - `dets_get_seq`: 5,000 sequential 256 B `std::store::get` reads
//!   - `dets_get_conc_4w`: 4 concurrent Cel actors × 2,000 `std::store::get` reads (8,000 total)
//!   - `disk_log_append_seq`: 200 durable 256 B `std::store::append` commits
//!   - `disk_log_read_seq`: 5,000 sequential 256 B `std::store::read` reads
use std::{
    fs,
    path::PathBuf,
    sync::{Arc, Barrier},
    thread,
    time::{Duration, Instant},
};

use cel_code_lifetime::CodeImage;
use cel_nested_vm::local_actor::Catalog;
use cel_nested_vm::owned_async::Options as FrameOptions;
use cel_nested_vm::scheduled_actor::{Config, Service};
use cel_nested_vm::std_io::Config as IoConfig;
use cel_runtime::Vm;
use celc_mir::sum_layout::Value;
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};

const ROWS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("cel.rows.v1");
const LOG: TableDefinition<u64, &[u8]> = TableDefinition::new("cel.log.v1");

const STORE_BENCH_SOURCE: &str = r#"
actor StoreWorker {
    state {}
    async on DetsPut(handle: u64, keys: Vec<Binary>, payload: Binary) -> Result<u64, String> {
        n = len(keys);
        i: u64 = 0;
        while i < n {
            _ = (await std::store::put(handle, clone(keys[i]), clone(payload)))?;
            i += 1;
        }
        return Ok(n);
    }
    async on DetsGet(handle: u64, key: Binary, iters: u64) -> Result<u64, String> {
        i: u64 = 0;
        total: u64 = 0;
        while i < iters {
            case (await std::store::get(handle, clone(key)))? of
                Some(v) -> begin total += len(v); end;
                None -> begin return Err("missing key"); end
            end
            i += 1;
        }
        return Ok(total);
    }
    async on LogAppend(handle: u64, count: u64, payload: Binary) -> Result<u64, String> {
        i: u64 = 0;
        last: u64 = 0;
        while i < count {
            last = (await std::store::append(handle, clone(payload)))?;
            i += 1;
        }
        return Ok(last + 1);
    }
    async on LogRead(handle: u64, entries: u64, iters: u64) -> Result<u64, String> {
        i: u64 = 0;
        total: u64 = 0;
        while i < iters {
            case (await std::store::read(handle, i % entries))? of
                Some(v) -> begin total += len(v); end;
                None -> begin return Err("missing log entry"); end
            end
            i += 1;
        }
        return Ok(total);
    }
    async on Open(name: String, mode: atom, keypos: u64) -> Result<u64, String> {
        return std::store::open(name, mode, keypos);
    }
    async on Close(handle: u64) -> Result<bool, String> {
        return std::store::close(handle);
    }
}
"#;

fn unwrap_ok_u64(v: Value) -> u64 {
    match v {
        Value::Ok(inner) => match *inner {
            Value::U64(n) => n,
            other => panic!("expected Ok(u64), got {other:?}"),
        },
        other => panic!("expected Ok(u64), got {other:?}"),
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "cel_store_bench_{}_{}_{}",
        tag,
        std::process::id(),
        Instant::now().elapsed().as_nanos()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn run_native_baselines(put_n: u64, get_n: u64, conc_workers: usize, conc_per_worker: u64) {
    let dir = temp_dir("native");
    let payload = vec![0x5au8; 256];

    // 1. Native redb dets_put_seq
    let dets_path = dir.join("native_dets.redb");
    let db = Arc::new(
        Database::builder()
            .set_cache_size(16 * 1024 * 1024)
            .create(&dets_path)
            .unwrap(),
    );
    {
        let w = db.begin_write().unwrap();
        w.open_table(ROWS).unwrap();
        w.commit().unwrap();
    }
    let t0 = Instant::now();
    for i in 0..put_n {
        let w = db.begin_write().unwrap();
        w.open_table(ROWS)
            .unwrap()
            .insert(i.to_be_bytes().as_slice(), payload.as_slice())
            .unwrap();
        w.commit().unwrap();
    }
    let elapsed = t0.elapsed();
    println!(
        "{{\"engine\":\"redb_native\",\"scenario\":\"dets_put_seq\",\"ops\":{put_n},\"elapsed_ms\":{:.2},\"ops_per_s\":{:.1}}}",
        elapsed.as_secs_f64() * 1e3,
        put_n as f64 / elapsed.as_secs_f64()
    );

    // 2. Native redb dets_get_seq
    let t0 = Instant::now();
    let mut total = 0usize;
    for i in 0..get_n {
        let k = (i % put_n).to_be_bytes();
        let r = db.begin_read().unwrap();
        let t = r.open_table(ROWS).unwrap();
        let v = t.get(k.as_slice()).unwrap().unwrap();
        total += v.value().len();
    }
    assert_eq!(total as u64, get_n * 256);
    let elapsed = t0.elapsed();
    println!(
        "{{\"engine\":\"redb_native\",\"scenario\":\"dets_get_seq\",\"ops\":{get_n},\"elapsed_ms\":{:.2},\"ops_per_s\":{:.1}}}",
        elapsed.as_secs_f64() * 1e3,
        get_n as f64 / elapsed.as_secs_f64()
    );

    // 3. Native redb dets_get_conc_4w
    let barrier = Arc::new(Barrier::new(conc_workers));
    let t0 = Instant::now();
    let mut handles = Vec::with_capacity(conc_workers);
    for _ in 0..conc_workers {
        let db = Arc::clone(&db);
        let b = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            b.wait();
            let mut sum = 0usize;
            for i in 0..conc_per_worker {
                let k = (i % put_n).to_be_bytes();
                let r = db.begin_read().unwrap();
                let t = r.open_table(ROWS).unwrap();
                let v = t.get(k.as_slice()).unwrap().unwrap();
                sum += v.value().len();
            }
            sum
        }));
    }
    for h in handles {
        assert_eq!(h.join().unwrap() as u64, conc_per_worker * 256);
    }
    let elapsed = t0.elapsed();
    let total_ops = conc_workers as u64 * conc_per_worker;
    println!(
        "{{\"engine\":\"redb_native\",\"scenario\":\"dets_get_conc_4w\",\"ops\":{total_ops},\"elapsed_ms\":{:.2},\"ops_per_s\":{:.1}}}",
        elapsed.as_secs_f64() * 1e3,
        total_ops as f64 / elapsed.as_secs_f64()
    );

    // 4. Native redb disk_log_append_seq
    let log_path = dir.join("native_log.redb");
    let log_db = Database::builder()
        .set_cache_size(16 * 1024 * 1024)
        .create(&log_path)
        .unwrap();
    {
        let w = log_db.begin_write().unwrap();
        w.open_table(LOG).unwrap();
        w.commit().unwrap();
    }
    let t0 = Instant::now();
    for _ in 0..put_n {
        let w = log_db.begin_write().unwrap();
        {
            let mut t = w.open_table(LOG).unwrap();
            let idx = t.last().unwrap().map_or(0, |(k, _)| k.value() + 1);
            t.insert(idx, payload.as_slice()).unwrap();
        }
        w.commit().unwrap();
    }
    let elapsed = t0.elapsed();
    println!(
        "{{\"engine\":\"redb_native\",\"scenario\":\"disk_log_append_seq\",\"ops\":{put_n},\"elapsed_ms\":{:.2},\"ops_per_s\":{:.1}}}",
        elapsed.as_secs_f64() * 1e3,
        put_n as f64 / elapsed.as_secs_f64()
    );

    // 5. Native redb disk_log_read_seq
    let t0 = Instant::now();
    let mut total = 0usize;
    for i in 0..get_n {
        let r = log_db.begin_read().unwrap();
        let t = r.open_table(LOG).unwrap();
        let v = t.get(i % put_n).unwrap().unwrap();
        total += v.value().len();
    }
    assert_eq!(total as u64, get_n * 256);
    let elapsed = t0.elapsed();
    println!(
        "{{\"engine\":\"redb_native\",\"scenario\":\"disk_log_read_seq\",\"ops\":{get_n},\"elapsed_ms\":{:.2},\"ops_per_s\":{:.1}}}",
        elapsed.as_secs_f64() * 1e3,
        get_n as f64 / elapsed.as_secs_f64()
    );

    let _ = fs::remove_dir_all(&dir);
}

fn call_handler(
    actor: &Arc<cel_nested_vm::scheduled_actor::ScheduledActor>,
    plan: &Arc<cel_nested_vm::async_actor::Plan>,
    name: &str,
    args: Vec<Value>,
) -> Value {
    let h = plan
        .contract()
        .handlers
        .iter()
        .find(|h| h.name == name)
        .unwrap_or_else(|| panic!("missing handler {name}"));
    let shape = h.output.clone().expect("handler output shape");
    let ticket = actor.try_call(h.id, args).expect("try_call");
    let raw = ticket
        .receiver()
        .recv_timeout(Duration::from_secs(60))
        .expect("recv_timeout")
        .expect("handler reply");
    celc_actor::nested_contract::decode_typed(&shape, &raw).expect("decode")
}

fn run_cel_store(put_n: u64, get_n: u64, conc_workers: usize, conc_per_worker: u64) {
    let dir = temp_dir("cel");
    let parsed = celc_parser::parse(STORE_BENCH_SOURCE).expect("parse store bench");
    let prepared = celc_actor::local_actor::prepare(&parsed).expect("prepare store bench");
    let image = Arc::new(CodeImage::new(1, [4; 32], 1, ()));
    let catalog =
        Arc::new(Catalog::compile(&prepared, Arc::clone(&image)).expect("compile store catalog"));
    let vm = Vm::new(4, 1024).expect("vm");
    let io_cfg = IoConfig {
        root: dir.clone(),
        max_bytes: 1024 * 1024,
        file_workers: 4,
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
    let plan = catalog.plans()["StoreWorker"].clone();
    let worker = service
        .spawn(plan.clone(), Arc::clone(&image), 0)
        .expect("spawn worker");
    let payload = Value::bytes(vec![0x5au8; 256]);
    let keys_val = Value::Vector { elements: (0..put_n).map(|i| Value::bytes(i.to_be_bytes().to_vec())).collect(), capacity: put_n as usize };

    // Open dets
    let dets_handle = unwrap_ok_u64(call_handler(
        &worker,
        &plan,
        "Open",
        vec![
            Value::Text("cel_dets.redb".into()),
            Value::Atom("set".into()),
            Value::U64(1),
        ],
    ));

    // 1. dets_put_seq
    let t0 = Instant::now();
    let got = unwrap_ok_u64(call_handler(
        &worker,
        &plan,
        "DetsPut",
        vec![Value::U64(dets_handle), keys_val.clone(), payload.clone()],
    ));
    assert_eq!(got, put_n);
    let elapsed = t0.elapsed();
    println!(
        "{{\"engine\":\"cel_store\",\"scenario\":\"dets_put_seq\",\"ops\":{put_n},\"elapsed_ms\":{:.2},\"ops_per_s\":{:.1}}}",
        elapsed.as_secs_f64() * 1e3,
        put_n as f64 / elapsed.as_secs_f64()
    );

    // 2. dets_get_seq
    let t0 = Instant::now();
    let got = unwrap_ok_u64(call_handler(
        &worker,
        &plan,
        "DetsGet",
        vec![
            Value::U64(dets_handle),
            Value::bytes(0u64.to_be_bytes().to_vec()),
            Value::U64(get_n),
        ],
    ));
    assert_eq!(got, get_n * 256);
    let elapsed = t0.elapsed();
    println!(
        "{{\"engine\":\"cel_store\",\"scenario\":\"dets_get_seq\",\"ops\":{get_n},\"elapsed_ms\":{:.2},\"ops_per_s\":{:.1}}}",
        elapsed.as_secs_f64() * 1e3,
        get_n as f64 / elapsed.as_secs_f64()
    );

    // 3. dets_get_conc_4w
    let workers: Vec<_> = (0..conc_workers)
        .map(|_| {
            service
                .spawn(plan.clone(), Arc::clone(&image), 0)
                .expect("spawn conc worker")
        })
        .collect();
    let barrier = Arc::new(Barrier::new(conc_workers));
    let t0 = Instant::now();
    let mut threads = Vec::with_capacity(conc_workers);
    for w in workers {
        let p = plan.clone();
        let b = Arc::clone(&barrier);
        let kv = Value::bytes(0u64.to_be_bytes().to_vec());
        threads.push(thread::spawn(move || {
            b.wait();
            let got = unwrap_ok_u64(call_handler(
                &w,
                &p,
                "DetsGet",
                vec![
                    Value::U64(dets_handle),
                    kv,
                    Value::U64(conc_per_worker),
                ],
            ));
            assert_eq!(got, conc_per_worker * 256);
        }));
    }
    for t in threads {
        t.join().unwrap();
    }
    let elapsed = t0.elapsed();
    let total_ops = conc_workers as u64 * conc_per_worker;
    println!(
        "{{\"engine\":\"cel_store\",\"scenario\":\"dets_get_conc_4w\",\"ops\":{total_ops},\"elapsed_ms\":{:.2},\"ops_per_s\":{:.1}}}",
        elapsed.as_secs_f64() * 1e3,
        total_ops as f64 / elapsed.as_secs_f64()
    );

    let _ = call_handler(&worker, &plan, "Close", vec![Value::U64(dets_handle)]);

    // Open disk_log
    let log_handle = unwrap_ok_u64(call_handler(
        &worker,
        &plan,
        "Open",
        vec![
            Value::Text("cel_log.redb".into()),
            Value::Atom("log".into()),
            Value::U64(0),
        ],
    ));

    // 4. disk_log_append_seq
    let t0 = Instant::now();
    let got = unwrap_ok_u64(call_handler(
        &worker,
        &plan,
        "LogAppend",
        vec![Value::U64(log_handle), Value::U64(put_n), payload],
    ));
    assert_eq!(got, put_n);
    let elapsed = t0.elapsed();
    println!(
        "{{\"engine\":\"cel_store\",\"scenario\":\"disk_log_append_seq\",\"ops\":{put_n},\"elapsed_ms\":{:.2},\"ops_per_s\":{:.1}}}",
        elapsed.as_secs_f64() * 1e3,
        put_n as f64 / elapsed.as_secs_f64()
    );

    // 5. disk_log_read_seq
    let t0 = Instant::now();
    let got = unwrap_ok_u64(call_handler(
        &worker,
        &plan,
        "LogRead",
        vec![
            Value::U64(log_handle),
            Value::U64(put_n),
            Value::U64(get_n),
        ],
    ));
    assert_eq!(got, get_n * 256);
    let elapsed = t0.elapsed();
    println!(
        "{{\"engine\":\"cel_store\",\"scenario\":\"disk_log_read_seq\",\"ops\":{get_n},\"elapsed_ms\":{:.2},\"ops_per_s\":{:.1}}}",
        elapsed.as_secs_f64() * 1e3,
        get_n as f64 / elapsed.as_secs_f64()
    );

    let _ = call_handler(&worker, &plan, "Close", vec![Value::U64(log_handle)]);
    drop(service);
    let _ = fs::remove_dir_all(&dir);
}

fn main() {
    let put_n = 200u64;
    let get_n = 5_000u64;
    let conc_workers = 4usize;
    let conc_per_worker = 2_000u64;
    run_native_baselines(put_n, get_n, conc_workers, conc_per_worker);
    run_cel_store(put_n, get_n, conc_workers, conc_per_worker);
}
