use std::time::Instant;
use cel_nested_vm::eval::{Options, Program, Stats};
use celc_mir::sum_layout::Value;

#[global_allocator]
static ALLOCATOR: cel_allocator::RuntimeAllocator = cel_allocator::RuntimeAllocator;

fn run(program: &Program, name: &str, input: &[Value], expected: &[Value]) -> (u128, Stats) {
    let start = Instant::now();
    let result = program.run(name, input, Options::default());
    let elapsed = start.elapsed().as_nanos();
    assert!(result.error.is_none(), "{name}: {:?}", result.error);
    match result.reply.unwrap() {
        Value::U64(sum) if name == "fold" => {
            let n = expected.len() as u64;
            assert_eq!(sum, 3 * n * (n - 1) + n);
        }
        Value::Vector { elements, .. } if name != "fold" => assert_eq!(elements, expected),
        other => panic!("{name}: unexpected result {other:?}"),
    }
    (elapsed, result.stats)
}

fn main() {
    let source = celc_parser::parse(include_str!("workload.cer")).unwrap();
    let program = Program::new(celc_mir::nested::lower(&source).unwrap()).unwrap();
    println!("case,units,median_ns,ns_per_unit,steps_per_unit,fuel,min_ns,max_ns");
    for count in [512, 2048, 8192] {
        let input = [Value::Vector {
            elements: (0..count as u64).map(Value::U64).collect(),
            capacity: count,
        }];
        let expected: Vec<_> = (0..count as u64)
            .step_by(2)
            .map(|item| Value::U64(item * 3 + 1))
            .collect();
        for name in ["comprehend", "manual_for", "fold"] {
            run(&program, name, &input, &expected);
            let mut samples: Vec<_> = (0..7).map(|_| run(&program, name, &input, &expected)).collect();
            samples.sort_by_key(|sample| sample.0);
            let (ns, stats) = samples[3];
            println!("{name},{count},{ns},{:.2},{:.2},{},{},{}",
                ns as f64 / count as f64, stats.steps as f64 / count as f64, stats.fuel_used,
                samples[0].0, samples[6].0);
        }
    }
}
