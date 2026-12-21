use std::{
    hint::black_box,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Barrier,
    },
    thread,
    time::{Duration, Instant},
};
use cel_nested_vm::eval::{Error, Options, Program};
use celc_mir::sum_layout::Value;

#[global_allocator]
static ALLOCATOR: cel_allocator::RuntimeAllocator = cel_allocator::RuntimeAllocator;

fn prepare(source: &str) -> Program {
    let ast = celc_parser::parse(source).unwrap();
    let ast = celc_project::link_standard_imports(ast).unwrap();
    Program::new(celc_mir::nested::lower(&ast).unwrap()).unwrap()
}

fn options() -> Options {
    Options::default()
}

fn throughput(program: &Program, entry: &str, args: &[Value]) {
    const WARMUP: usize = 2;
    const SAMPLES: usize = 9;
    let cancel = Arc::new(AtomicBool::new(false));
    let expected = program.run(entry, args, options());
    assert_eq!(expected.error, None);
    let mut samples: [Vec<f64>; 3] = Default::default();
    for trial in 0..WARMUP + SAMPLES {
        for offset in 0..3 {
            let mode = (trial + offset) % 3;
            let limits = match mode {
                0 => options(),
                1 => Options {
                    cancel: Some(Arc::clone(&cancel)),
                    ..options()
                },
                _ => Options {
                    deadline: Some(Instant::now() + Duration::from_secs(10)),
                    ..options()
                },
            };
            let start = Instant::now();
            let actual = black_box(program.run(entry, black_box(args), limits));
            let elapsed = start.elapsed().as_secs_f64() * 1e6;
            assert_eq!(actual, expected, "{entry}");
            if trial >= WARMUP {
                samples[mode].push(elapsed);
            }
        }
    }
    let [plain, flag, deadline] = samples.map(|mut values| {
        values.sort_by(f64::total_cmp);
        values[SAMPLES / 2]
    });
    println!(
        "{entry},{plain:.3},{flag:.3},{deadline:.3},{},{},{}",
        expected.stats.fuel_used, expected.stats.steps, expected.stats.peak_memory_bytes
    );
}

fn cancellation(program: &Program) {
    const WARMUP: usize = 10;
    const SAMPLES: usize = 100;
    let mut samples = Vec::with_capacity(SAMPLES);
    let mut started = 0;
    let mut early = 0;
    assert!(program.supports_bytecode("cancel_loop"));
    while samples.len() < SAMPLES {
        let cancel = Arc::new(AtomicBool::new(false));
        let ready = Barrier::new(2);
        let (requested, (finished, outcome)) = thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let limits = Options {
                    cancel: Some(Arc::clone(&cancel)),
                    deadline: Some(Instant::now() + Duration::from_secs(5)),
                    ..options()
                };
                ready.wait();
                let outcome = program.run("cancel_loop", &[Value::U64(u64::MAX)], limits);
                (Instant::now(), outcome)
            });
            ready.wait();
            thread::sleep(Duration::from_millis(2));
            let requested = Instant::now();
            cancel.store(true, Ordering::Release);
            (requested, worker.join().unwrap())
        });
        assert_eq!(outcome.error, Some(Error::Cancelled));
        assert_eq!(outcome.reply, None);
        if outcome.stats.steps < 100 {
            early += 1;
            assert!(
                early <= SAMPLES,
                "worker repeatedly missed its start window"
            );
            continue;
        }
        assert_eq!(outcome.output, b"1");
        started += 1;
        if started > WARMUP {
            samples.push(finished.duration_since(requested).as_secs_f64() * 1e6);
        }
    }
    samples.sort_by(f64::total_cmp);
    println!("cancel_samples,p50_us,p95_us,p99_us,max_us,did_not_enter_loop");
    println!(
        "{SAMPLES},{:.3},{:.3},{:.3},{:.3},{early}",
        samples[49], samples[94], samples[98], samples[99]
    );
}

fn main() {
    let program = prepare(include_str!("four-language/kernels.cer"));
    let local = prepare(
        r#"
        fn leaf(value: u64) -> u64 { return (value * 3 + 1) % 1000003; }
        fn called(n: u64, seed: u64) -> u64 {
            v = seed; i: u64 = 0;
            while i < n { v = leaf(v); i += 1; }
            return v;
        }
        fn json_builtin(n: u64) -> u64 {
            j = json:null(); count: u64 = 0; i: u64 = 0;
            while i < n {
                if json:is_null(j) -> begin count += 1; end end
                i += 1;
            }
            return count;
        }
        fn cancel_loop(n: u64) -> u64 {
            print_bool(true);
            count: u64 = 0; i: u64 = 0;
            while i < n { count = (count + i) % 1000003; i += 1; }
            return count;
        }
        "#,
    );
    println!("case,plain_us,cancel_flag_us,deadline_us,fuel,steps,logical_peak_bytes");
    for (entry, size) in [
        ("integer_branch", 8192),
        ("float_accumulate", 8192),
        ("recursion", 262144),
        ("alloc_churn", 65536),
        ("ok_path", 65536),
    ] {
        throughput(&program, entry, &[Value::U64(size), Value::U64(37)]);
    }
    throughput(&local, "called", &[Value::U64(100000), Value::U64(37)]);
    throughput(&local, "json_builtin", &[Value::U64(100000)]);
    cancellation(&local);
}
