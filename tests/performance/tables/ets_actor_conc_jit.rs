//! Multi-Actor concurrent `.cer` + Cranelift JIT benchmark for ETS row tables.
use cel_code_lifetime::CodeImage;
use cel_nested_vm::{
    local_actor::Catalog,
    scheduled_actor::{Config, ScheduledActor, Service},
};
use cel_runtime::Vm;
use cel_schema::Value as Reply;
use celc_mir::sum_layout::Value;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn call_u64(actor: &ScheduledActor, handler: u32, args: Vec<Value>) -> u64 {
    let ticket = actor.try_call(handler, args).unwrap();
    match ticket
        .receiver()
        .recv_timeout(Duration::from_secs(60))
        .unwrap()
        .unwrap()
    {
        Reply::U64(n) => n,
        other => panic!("unexpected reply {other:?}"),
    }
}

fn fmt_median(ops: u64, mut samples: Vec<f64>) -> String {
    samples.sort_by(|a, b| a.total_cmp(b));
    let med = samples[samples.len() / 2];
    let min = samples[0];
    let max = samples[samples.len() - 1];
    format!(
        "{:.2}M/s ({:.2} ms)  [min {:.2} ms .. max {:.2} ms]",
        ops as f64 / med / 1e6,
        med * 1e3,
        min * 1e3,
        max * 1e3
    )
}

fn main() {
    let workers: usize = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(2);
    let num_actors: usize = std::env::args()
        .nth(2)
        .and_then(|s| s.parse().ok())
        .unwrap_or(4);
    let per_actor: u64 = 100_000;
    let total_ops: u64 = per_actor * num_actors as u64;
    let rounds: usize = 5;

    let program = include_str!("ets_actor_conc_jit.cer");
    let ast = celc_parser::parse(program).expect("parse ets_actor_conc_jit.cer");
    let ast = celc_project::link_standard_imports(ast).expect("link stdlib");
    let prepared = celc_actor::local_actor::prepare(&ast).expect("prepare actor");
    let image = Arc::new(CodeImage::new(1, [0; 32], 1, ()));
    let catalog = Arc::new(Catalog::compile_managed(&prepared, image.clone()).expect("compile"));

    let mut vm = Vm::new(workers, 128).expect("start VM");
    let service = Service::attach_local(
        &vm,
        Config {
            max_actors: num_actors + 2,
            ..Default::default()
        },
        catalog.clone(),
        8,
        None,
    )
    .expect("attach service");

    let plan = &catalog.plans()["EtsConcBench"];
    let actors: Vec<Arc<ScheduledActor>> = (0..num_actors)
        .map(|_| service.spawn(plan.clone(), image.clone(), 0).expect("spawn actor"))
        .collect();

    let handler = |name: &str| {
        plan.contract()
            .handlers
            .iter()
            .find(|h| h.name == name)
            .unwrap_or_else(|| panic!("missing handler {name}"))
            .id
    };

    let h_open = handler("Open");
    let h_seed = handler("SeedHotKey");
    let h_read_score = handler("ReadScore");
    let h_fill = handler("FillRange");
    let h_lookup = handler("LookupRange");
    let h_update_elem = handler("UpdateElemRange");
    let h_same_counter = handler("SameKeyCounter");
    let h_same_read = handler("SameKeyRead");
    let h_size = handler("Size");

    println!(
        "=== Multi-Actor .cer + Cranelift JIT ETS Benchmark ({workers} VM workers, {num_actors} Actors, {total_ops} ops/round, {rounds} rounds) ==="
    );

    // Warmup JIT handlers on a tiny table
    {
        let wt = call_u64(&actors[0], h_open, vec![]);
        assert_eq!(call_u64(&actors[0], h_seed, vec![Value::U64(wt), Value::U64(0)]), 1);
        assert_eq!(call_u64(&actors[0], h_fill, vec![Value::U64(wt), Value::U64(1), Value::U64(17)]), 16);
        let _ = call_u64(&actors[0], h_lookup, vec![Value::U64(wt), Value::U64(1), Value::U64(17)]);
        let _ = call_u64(&actors[0], h_update_elem, vec![Value::U64(wt), Value::U64(1), Value::U64(17)]);
        let _ = call_u64(&actors[0], h_same_counter, vec![Value::U64(wt), Value::U64(0), Value::U64(16)]);
        let _ = call_u64(&actors[0], h_same_read, vec![Value::U64(wt), Value::U64(0), Value::U64(16)]);
    }

    // 1. 4-Actor SAME-KEY update_counter_u64 (400K ops)
    let mut same_counter_samples = Vec::with_capacity(rounds);
    for _ in 0..rounds {
        let t = call_u64(&actors[0], h_open, vec![]);
        assert_eq!(call_u64(&actors[0], h_seed, vec![Value::U64(t), Value::U64(0)]), 1);
        let t0 = Instant::now();
        std::thread::scope(|s| {
            for actor in &actors {
                s.spawn(move || {
                    let done = call_u64(
                        actor,
                        h_same_counter,
                        vec![Value::U64(t), Value::U64(0), Value::U64(per_actor)],
                    );
                    assert_eq!(done, per_actor);
                });
            }
        });
        same_counter_samples.push(t0.elapsed().as_secs_f64());
        let final_score = call_u64(&actors[0], h_read_score, vec![Value::U64(t), Value::U64(0)]);
        assert_eq!(final_score, total_ops);
    }
    println!(
        "{num_actors}A SAME-KEY update_counter ({total_ops}):  {}",
        fmt_median(total_ops, same_counter_samples)
    );

    // 2. 4-Actor SAME-KEY 2R+2W mixed (400K ops)
    let mut same_mixed_samples = Vec::with_capacity(rounds);
    for _ in 0..rounds {
        let t = call_u64(&actors[0], h_open, vec![]);
        assert_eq!(call_u64(&actors[0], h_seed, vec![Value::U64(t), Value::U64(0)]), 1);
        let half = num_actors / 2;
        let t0 = Instant::now();
        std::thread::scope(|s| {
            for (idx, actor) in actors.iter().enumerate() {
                s.spawn(move || {
                    let h = if idx < half { h_same_read } else { h_same_counter };
                    let done = call_u64(
                        actor,
                        h,
                        vec![Value::U64(t), Value::U64(0), Value::U64(per_actor)],
                    );
                    assert_eq!(done, per_actor);
                });
            }
        });
        same_mixed_samples.push(t0.elapsed().as_secs_f64());
        let final_score = call_u64(&actors[0], h_read_score, vec![Value::U64(t), Value::U64(0)]);
        assert_eq!(final_score, (num_actors - half) as u64 * per_actor);
    }
    println!(
        "{num_actors}A SAME-KEY 2R+2W mixed ({total_ops}):     {}",
        fmt_median(total_ops, same_mixed_samples)
    );

    // 3. 4-Actor MULTI-KEY insert_u64_4 (400K ops) + 4. lookup + 5. update_element
    let mut multi_insert_samples = Vec::with_capacity(rounds);
    let mut multi_lookup_samples = Vec::with_capacity(rounds);
    let mut multi_update_samples = Vec::with_capacity(rounds);

    for _ in 0..rounds {
        let t = call_u64(&actors[0], h_open, vec![]);

        // Multi-key concurrent insert
        let t0 = Instant::now();
        std::thread::scope(|s| {
            for (idx, actor) in actors.iter().enumerate() {
                let start = idx as u64 * per_actor;
                let end = start + per_actor;
                s.spawn(move || {
                    let done = call_u64(
                        actor,
                        h_fill,
                        vec![Value::U64(t), Value::U64(start), Value::U64(end)],
                    );
                    assert_eq!(done, per_actor);
                });
            }
        });
        multi_insert_samples.push(t0.elapsed().as_secs_f64());
        assert_eq!(call_u64(&actors[0], h_size, vec![Value::U64(t)]), total_ops);

        // Multi-key concurrent lookup_element_u64
        let t0 = Instant::now();
        std::thread::scope(|s| {
            for (idx, actor) in actors.iter().enumerate() {
                let start = idx as u64 * per_actor;
                let end = start + per_actor;
                s.spawn(move || {
                    let acc = call_u64(
                        actor,
                        h_lookup,
                        vec![Value::U64(t), Value::U64(start), Value::U64(end)],
                    );
                    let expected = (start + end - 1) * per_actor / 2;
                    assert_eq!(acc, expected);
                });
            }
        });
        multi_lookup_samples.push(t0.elapsed().as_secs_f64());

        // Multi-key concurrent update_element_u64
        let t0 = Instant::now();
        std::thread::scope(|s| {
            for (idx, actor) in actors.iter().enumerate() {
                let start = idx as u64 * per_actor;
                let end = start + per_actor;
                s.spawn(move || {
                    let done = call_u64(
                        actor,
                        h_update_elem,
                        vec![Value::U64(t), Value::U64(start), Value::U64(end)],
                    );
                    assert_eq!(done, per_actor);
                });
            }
        });
        multi_update_samples.push(t0.elapsed().as_secs_f64());
    }

    println!(
        "{num_actors}A MULTI-KEY insert_u64_4 ({total_ops}):   {}",
        fmt_median(total_ops, multi_insert_samples)
    );
    println!(
        "{num_actors}A MULTI-KEY lookup_elem ({total_ops}):    {}",
        fmt_median(total_ops, multi_lookup_samples)
    );
    println!(
        "{num_actors}A MULTI-KEY update_elem ({total_ops}):    {}",
        fmt_median(total_ops, multi_update_samples)
    );

    service.shutdown();
    vm.shutdown();
}
