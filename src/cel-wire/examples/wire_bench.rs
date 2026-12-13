use cel_schema::{decode as schema_decode, encode as schema_encode, Field, Kind, Schema, Value};
use cel_wire::{decode as wire_decode, encode as wire_encode, WireRegistry};
use std::collections::BTreeMap;
use std::hint::black_box;
use std::sync::Arc;
use std::thread;
use std::time::Instant;

fn make_v1_schema() -> Schema {
    Schema {
        type_id: 0x0123_4567_89ab_cdef_fedc_ba98_7654_3210,
        version: 1,
        fields: vec![
            Field { id: 1, name: "order_id".into(), kind: Kind::U64, default: None },
            Field { id: 2, name: "amount_cents".into(), kind: Kind::I64, default: None },
            Field { id: 3, name: "currency".into(), kind: Kind::Text, default: Some(Value::Text("USD".into())) },
            Field { id: 4, name: "urgent".into(), kind: Kind::Bool, default: Some(Value::Bool(false)) },
            Field { id: 5, name: "tags".into(), kind: Kind::Array, default: None },
            Field { id: 6, name: "meta".into(), kind: Kind::Record, default: None },
        ],
    }
}

fn make_v2_schema() -> Schema {
    let mut fields = make_v1_schema().fields;
    fields.push(Field { id: 7, name: "region".into(), kind: Kind::Text, default: Some(Value::Text("us-west".into())) });
    fields.push(Field { id: 8, name: "retry_limit".into(), kind: Kind::U64, default: Some(Value::U64(3)) });
    Schema {
        type_id: 0x0123_4567_89ab_cdef_fedc_ba98_7654_3210,
        version: 2,
        fields,
    }
}

fn make_mixed_record(include_v2: bool) -> Value {
    let mut m = BTreeMap::new();
    m.insert(1, Value::U64(987_654_321));
    m.insert(2, Value::I64(42_500));
    m.insert(3, Value::Text("USD".into()));
    // Leave field 4 ("urgent") omitted in v1 to exercise default filling
    if include_v2 {
        m.insert(4, Value::Bool(true));
    }
    m.insert(
        5,
        Value::Array(vec![
            Value::Text("vip".into()),
            Value::Text("express".into()),
            Value::I64(100),
            Value::Record(BTreeMap::from([
                (1, Value::Text("sku-101".into())),
                (2, Value::U64(2)),
            ])),
        ]),
    );
    m.insert(
        6,
        Value::Record(BTreeMap::from([
            (1, Value::Text("trace-abc-12345".into())),
            (2, Value::U64(1_700_000_000)),
            (3, Value::Bool(false)),
        ])),
    );
    if include_v2 {
        m.insert(7, Value::Text("ap-east".into()));
        m.insert(8, Value::U64(5));
    }
    Value::Record(m)
}

fn bench<F: FnMut()>(name: &str, iters: usize, mut f: F) {
    // Warmup
    for _ in 0..(iters / 10).max(1) {
        f();
    }
    let start = Instant::now();
    for _ in 0..iters {
        f();
    }
    let elapsed = start.elapsed();
    let ns_per_op = elapsed.as_nanos() as f64 / iters as f64;
    let mops = (iters as f64) / elapsed.as_secs_f64() / 1_000_000.0;
    println!(
        "{:<26} iters={:<8} elapsed={:>7.2} ms  {:>7.1} ns/op  {:>6.3} M ops/s",
        name,
        iters,
        elapsed.as_secs_f64() * 1000.0,
        ns_per_op,
        mops
    );
}

fn main() {
    let v1 = make_v1_schema();
    let v2 = make_v2_schema();
    let type_id = v1.type_id;
    let handler_id = 7u32;

    let registry = Arc::new(WireRegistry::new());
    registry.register(type_id, handler_id, v1.clone()).unwrap();
    registry.register(type_id, handler_id, v2.clone()).unwrap();

    let rec_v1 = make_mixed_record(false);
    let rec_v2 = make_mixed_record(true);

    let encoded_schema = schema_encode(&rec_v2).unwrap();
    let env_v1 = registry.prepare(type_id, 1, handler_id, 1001, rec_v1.clone()).unwrap();
    let env_v2 = registry.prepare(type_id, 2, handler_id, 1002, rec_v2.clone()).unwrap();
    let wire_bytes = wire_encode(&env_v2).unwrap();

    bench("schema_encode_mixed", 300_000, || {
        black_box(schema_encode(black_box(&rec_v2)).unwrap());
    });
    bench("schema_decode_mixed", 300_000, || {
        black_box(schema_decode(black_box(&encoded_schema)).unwrap());
    });
    bench("schema_adapt_v1_to_v2", 200_000, || {
        black_box(v1.adapt(&v2, black_box(&rec_v1)).unwrap());
    });
    bench("wire_prepare_v2", 300_000, || {
        black_box(
            registry
                .prepare(type_id, 2, handler_id, 1002, black_box(rec_v2.clone()))
                .unwrap(),
        );
    });
    bench("wire_encode_v2", 200_000, || {
        black_box(wire_encode(black_box(&env_v2)).unwrap());
    });
    bench("wire_decode_v2", 200_000, || {
        black_box(wire_decode(black_box(&wire_bytes)).unwrap());
    });
    bench("wire_adapt_same_v2", 200_000, || {
        black_box(registry.adapt_to_guest(black_box(&env_v2), 2, type_id).unwrap());
    });
    bench("wire_adapt_v1_to_v2", 200_000, || {
        black_box(registry.adapt_to_guest(black_box(&env_v1), 2, type_id).unwrap());
    });

    // 4-thread concurrent adapt_to_guest (steady-state same version)
    let per_thread = 100_000usize;
    let start = Instant::now();
    let mut handles = Vec::with_capacity(4);
    for _ in 0..4 {
        let reg = Arc::clone(&registry);
        let env = env_v2.clone();
        handles.push(thread::spawn(move || {
            for _ in 0..per_thread {
                black_box(reg.adapt_to_guest(black_box(&env), 2, type_id).unwrap());
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let elapsed = start.elapsed();
    let total = per_thread * 4;
    let mops = (total as f64) / elapsed.as_secs_f64() / 1_000_000.0;
    println!(
        "{:<26} iters={:<8} elapsed={:>7.2} ms  {:>7.1} ns/op  {:>6.3} M ops/s",
        "wire_adapt_4t_same_v2",
        total,
        elapsed.as_secs_f64() * 1000.0,
        elapsed.as_nanos() as f64 / total as f64,
        mops
    );
}
