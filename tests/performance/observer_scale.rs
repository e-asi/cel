//! Run with cargo run -p cel-eval --release --example observer_scale -- 10000 1000000
use std::{
    borrow::Cow,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use cel_code_lifetime::CodeImage;
use cel_nested_vm::{
    async_actor::Plan,
    scheduled_actor::{Config, Service},
};
use cel_runtime::Vm;
use cel_table::snapshots::{Condition, SnapshotTable};

fn report(label: &str, mut samples: Vec<Duration>, busy: usize) {
    assert!(!samples.is_empty());
    samples.sort_unstable();
    println!(
        "{label}: samples={} busy={} p50={:.2} us p99={:.2} us",
        samples.len(),
        busy,
        samples[samples.len() / 2].as_secs_f64() * 1e6,
        samples[(samples.len() - 1) * 99 / 100].as_secs_f64() * 1e6
    );
}
fn main() {
    let mut args = std::env::args().skip(1);
    let actors = args
        .next()
        .map(|s| s.parse().unwrap())
        .unwrap_or(10_000usize);
    let count = args
        .next()
        .map(|s| s.parse().unwrap())
        .unwrap_or(1_000_000u64);
    assert!(actors >= 96 && count >= 96);
    let table = Arc::new(SnapshotTable::new(32, usize::MAX, usize::MAX));
    for i in 0..count {
        table
            .put_bytes(Cow::Borrowed(&i.to_be_bytes()), &[3; 64], Condition::Any)
            .unwrap();
    }
    let mut vm = Vm::new(2, 4096).unwrap();
    let service = Service::attach(
        &vm,
        Config {
            max_actors: actors,
            ..Default::default()
        },
    )
    .unwrap();
    let parsed =
        celc_parser::parse(include_str!("observer_scale.cer")).unwrap();
    let plan = Arc::new(Plan::compile(&parsed, "Leaf", 1).unwrap());
    let image = Arc::new(CodeImage::new(1, [1; 32], 1, ()));
    for _ in 0..actors {
        service.spawn(plan.clone(), image.clone(), 0).unwrap();
    }
    let observer = service.observer();
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        if observer.summary().is_some_and(|s| s.actors == actors) {
            break;
        }
        assert!(Instant::now() < until);
        std::thread::yield_now();
    }
    let mut samples = Vec::new();
    let mut busy = 0;
    let mut cursor = None;
    for _ in 0..2000 {
        let start = Instant::now();
        if let Some(page) = observer.actors(cursor, 48) {
            samples.push(start.elapsed());
            cursor = page.last().map(|r| r.id);
            if page.len() < 48 {
                cursor = None;
            }
        } else {
            busy += 1;
        }
    }
    println!("Actors={actors}, Set rows={count}, page=48");
    report("Actor page", samples, busy);
    let stop = Arc::new(AtomicBool::new(false));
    let writer_stop = stop.clone();
    let shared = table.clone();
    let writer = std::thread::spawn(move || {
        let mut i = 0u64;
        while !writer_stop.load(Ordering::Acquire) {
            shared
                .put_bytes(
                    Cow::Borrowed(&(i % count).to_be_bytes()),
                    &[i as u8; 64],
                    Condition::Any,
                )
                .unwrap();
            i += 1;
        }
        i
    });
    let mut samples = Vec::new();
    let mut busy = 0;
    let mut records = 0usize;
    let mut cursor = 0;
    while records < count as usize {
        let start = Instant::now();
        let Some((next, page)) = table.preview(cursor, 48) else {
            busy += 1;
            continue;
        };
        samples.push(start.elapsed());
        assert!(page.len() <= 48);
        assert!(page
            .iter()
            .all(|r| r.key.len() == 8 && r.value.len() == 32 && r.value_len == 64));
        records += page.len();
        let Some(n) = next else {
            break;
        };
        cursor = n;
    }
    stop.store(true, Ordering::Release);
    let writes = writer.join().unwrap();
    assert_eq!(records, count as usize);
    report("Set page (concurrent overwrites)", samples, busy);
    println!("writer completed {writes} updates");
    service.shutdown();
    vm.shutdown();
}
