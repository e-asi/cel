#[path = "../../cel-distributed/examples/support/mod.rs"]
mod support;

use std::sync::Arc;
use std::time::{Duration, Instant};
use cel_code_lifetime::CodeImage;
use cel_nested_vm::local_actor::Catalog;
use cel_nested_vm::owned_async::Options;
use cel_nested_vm::scheduled_actor::{Config, ScheduledActor, Service};
use cel_runtime::Vm;
use celc_mir::sum_layout::Value;

fn compile_catalog(source: &str) -> (Arc<Catalog>, Arc<CodeImage>) {
    let parsed = celc_parser::parse(source).expect("parse benchmark actor");
    let prepared = celc_actor::local_actor::prepare(&parsed).expect("prepare actor");
    let image = Arc::new(CodeImage::new(1, [1; 32], 1, ()));
    let catalog = Arc::new(Catalog::compile(&prepared, Arc::clone(&image)).expect("compile catalog"));
    (catalog, image)
}

#[allow(clippy::too_many_arguments)]
fn run_burst(
    name: &str,
    source: &str,
    sink_name: &str,
    sender_name: &str,
    workers: usize,
    pairs: usize,
    per_pair: u64,
    expected_per_sink: u64,
) {
    let (catalog, image) = compile_catalog(source);
    let mut vm = Vm::new(workers, 256).unwrap();
    let service = Service::attach_local(
        &vm,
        Config {
            max_actors: 128,
            frame: Options::default(),
            ..Default::default()
        },
        Arc::clone(&catalog),
        0,
        None,
    )
    .unwrap();
    let total_msgs = pairs as u64 * per_pair;
    let sinks: Vec<Arc<ScheduledActor>> = (0..pairs)
        .map(|_| service.spawn(catalog.plans()[sink_name].clone(), Arc::clone(&image), 0).unwrap())
        .collect();
    let senders: Vec<Arc<ScheduledActor>> = (0..pairs)
        .map(|_| service.spawn(catalog.plans()[sender_name].clone(), Arc::clone(&image), 0).unwrap())
        .collect();
    let domain = vm.instance_id();
    let t0 = Instant::now();
    let mut calls = Vec::with_capacity(pairs);
    for (sender, sink) in senders.iter().zip(&sinks) {
        let actor_ref = Value::Record(vec![Value::U64(domain), Value::U64(sink.id())]);
        calls.push(
            sender
                .try_call(1, vec![actor_ref, Value::U64(per_pair)])
                .unwrap(),
        );
    }
    for call in calls {
        call.receiver().recv_timeout(Duration::from_secs(30)).unwrap().unwrap();
    }
    let senders_elapsed = t0.elapsed();
    let shape = catalog.plans()[sink_name].contract().handlers[1]
        .output
        .clone()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut polls = 0u32;
    for sink in &sinks {
        loop {
            let read = sink.try_call(2, vec![]).unwrap();
            let wire = read.receiver().recv_timeout(Duration::from_secs(30)).unwrap().unwrap();
            let Value::U64(v) = celc_actor::nested_contract::decode_typed(&shape, &wire).unwrap() else {
                panic!("expected u64");
            };
            polls += 1;
            if v == expected_per_sink {
                break;
            }
            assert!(v <= expected_per_sink, "{name}: sink over-counted {v} > {expected_per_sink}");
            assert!(Instant::now() < deadline, "{name}: sink stalled at {v}/{expected_per_sink}");
            std::hint::spin_loop();
        }
    }
    let elapsed = t0.elapsed();
    println!(
        "{{\"bench\":\"{name}\",\"workers\":{workers},\"pairs\":{pairs},\"msgs\":{total_msgs},\"wall_ms\":{:.3},\"senders_ms\":{:.3},\"msgs_per_sec\":{:.1},\"drain_polls\":{polls}}}",
        elapsed.as_secs_f64() * 1000.0,
        senders_elapsed.as_secs_f64() * 1000.0,
        total_msgs as f64 / elapsed.as_secs_f64()
    );
    service.shutdown();
    vm.shutdown();
}

fn main() {
    let workers = support::option("--workers", 4) as usize;
    let pairs = support::option("--pairs", 8) as usize;
    let per_pair = support::option("--per-pair", 20_000);

    // 1. Multi-arg tuple message: Order(id: u64, price: u64, qty: u64)
    let tuple_src = r#"
    actor OrderBook {
        state { count: u64 = 0; volume: u64 = 0; last_id: u64 = 0; }
        on Order(id: u64, price: u64, qty: u64) {
            state.count += 1;
            state.volume += price * qty;
            state.last_id = id;
        }
        on Count() -> u64 { return state.count; }
    }
    actor Trader {
        on Run(target: ActorRef<OrderBook>, count: u64) -> u64 {
            i: u64 = 0;
            while i < count {
                send(target, OrderBook::Order(i, 100, 2));
                i += 1;
            }
            return count;
        }
    }
    "#;
    run_burst("tuple_3_scalar", tuple_src, "OrderBook", "Trader", workers, pairs, per_pair, per_pair);

    // 2. Flat scalar struct message: struct Tick { seq: u64, price: i64, qty: u64 }
    let struct_src = r#"
    struct Tick { seq: u64, price: i64, qty: u64 }
    actor FeedSink {
        state { count: u64 = 0; volume: u64 = 0; last_price: i64 = 0; }
        on OnTick(t: Tick) {
            state.count += 1;
            state.volume += t.qty;
            state.last_price = t.price;
        }
        on Count() -> u64 { return state.count; }
    }
    actor FeedSender {
        on Run(target: ActorRef<FeedSink>, count: u64) -> u64 {
            i: u64 = 0;
            while i < count {
                t = Tick { seq: i, price: 4200, qty: 3 };
                send(target, FeedSink::OnTick(t));
                i += 1;
            }
            return count;
        }
    }
    "#;
    run_burst("struct_3_scalar", struct_src, "FeedSink", "FeedSender", workers, pairs, per_pair, per_pair);

    // 3. Mixed struct with String field: struct Event { id: u64, tag: String, delta: i64 }
    let mixed_src = r#"
    struct Event { id: u64, tag: String, delta: i64 }
    actor AuditSink {
        state { count: u64 = 0; sum: i64 = 0; }
        on Record(ev: Event) {
            state.count += 1;
            state.sum += ev.delta;
        }
        on Count() -> u64 { return state.count; }
    }
    actor AuditSender {
        on Run(target: ActorRef<AuditSink>, count: u64) -> u64 {
            i: u64 = 0;
            while i < count {
                ev = Event { id: i, tag: "order.fill", delta: 5 };
                send(target, AuditSink::Record(ev));
                i += 1;
            }
            return count;
        }
    }
    "#;
    run_burst("struct_mixed_string", mixed_src, "AuditSink", "AuditSender", workers, pairs, per_pair, per_pair);

    // 4. Mixed struct where receiver reads and branches on String field
    let mixed_read_src = r#"
    struct Event { id: u64, tag: String, delta: i64 }
    actor FilterSink {
        state { count: u64 = 0; sum: i64 = 0; }
        on Record(ev: Event) {
            state.count += 1;
            add: i64 = case ev.tag == "order.fill" of true -> ev.delta; false -> 0 end;
            state.sum += add;
        }
        on Count() -> u64 { return state.count; }
    }
    actor FilterSender {
        on Run(target: ActorRef<FilterSink>, count: u64) -> u64 {
            i: u64 = 0;
            while i < count {
                ev = Event { id: i, tag: "order.fill", delta: 5 };
                send(target, FilterSink::Record(ev));
                i += 1;
            }
            return count;
        }
    }
    "#;
    run_burst("struct_mixed_read_str", mixed_read_src, "FilterSink", "FilterSender", workers, pairs, per_pair, per_pair);

    // 5. Map<atom, Term> message
    let map_term_src = r#"
    enum Term { Nil, Int(i64), Str(String), Bool(bool) }
    actor MapSink {
        state { count: u64 = 0; sum: i64 = 0; }
        on OnMap(m: Map<atom, Term>) {
            state.count += 1;
            add: i64 = case map_get(m, 'delta') of
                Some(Term::Int(d)) -> d;
                _ -> 0
            end;
            state.sum += add;
        }
        on Count() -> u64 { return state.count; }
    }
    actor MapSender {
        on Run(target: ActorRef<MapSink>, count: u64) -> u64 {
            i: u64 = 0;
            while i < count {
                m: Map<atom, Term> = map_new();
                map_put(m, 'id', Term::Int(1));
                map_put(m, 'tag', Term::Str("order.fill"));
                map_put(m, 'delta', Term::Int(5));
                send(target, MapSink::OnMap(m));
                i += 1;
            }
            return count;
        }
    }
    "#;
    run_burst("map_term", map_term_src, "MapSink", "MapSender", workers, pairs, per_pair, per_pair);

    // 6. List (Vec<Term>) message
    let list_term_src = r#"
    enum Term { Nil, Int(i64), Str(String), Bool(bool) }
    actor ListSink {
        state { count: u64 = 0; sum: i64 = 0; }
        on OnList(xs: Vec<Term>) {
            state.count += 1;
            add: i64 = case len(xs) == 3 of
                true -> case xs[2] of Term::Int(d) -> d; _ -> 0 end;
                false -> 0
            end;
            state.sum += add;
        }
        on Count() -> u64 { return state.count; }
    }
    actor ListSender {
        on Run(target: ActorRef<ListSink>, count: u64) -> u64 {
            i: u64 = 0;
            while i < count {
                xs: Vec<Term> = vec_new();
                vec_push(xs, Term::Int(1));
                vec_push(xs, Term::Str("order.fill"));
                vec_push(xs, Term::Int(5));
                send(target, ListSink::OnList(xs));
                i += 1;
            }
            return count;
        }
    }
    "#;
    run_burst("list_term", list_term_src, "ListSink", "ListSender", workers, pairs, per_pair, per_pair);
}
