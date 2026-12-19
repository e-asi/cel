use cel_table::ets::{
    CellValue, ColType, CounterOp, EtsBag, EtsDuplicateBag, EtsOrderedSet, EtsSet, KeyAtom,
    KeyRef, RowFilter, RowPayload, RowSchema, ScalarKind, VarKind,
};
use cel_table::SmallBytes;
use std::hint::black_box;
use std::sync::Arc;
use std::time::Instant;

fn fmt_rate(ops: usize, secs: f64) -> String {
    format!("{:.2}M/s ({:.2} ms)", ops as f64 / secs / 1e6, secs * 1e3)
}

fn main() {
    let n = 100_000usize;

    // 1. EtsSet: Player { id: u64, score: i64, kills: u64, tag: u64 } (InlineFixed, 0 heap alloc)
    let fixed_schema = Arc::new(RowSchema::new(
        &[
            ColType::Fixed(ScalarKind::U64),
            ColType::Fixed(ScalarKind::I64),
            ColType::Fixed(ScalarKind::U64),
            ColType::Fixed(ScalarKind::U64),
        ],
        0,
    ));
    let set = EtsSet::new(Arc::clone(&fixed_schema));

    let t0 = Instant::now();
    for i in 0..n as u64 {
        set.insert(RowPayload::from_inline_fixed([i, (i as i64) as u64, i & 7, 1]));
    }
    println!("EtsSet insert (100K InlineFixed):       {}", fmt_rate(n, t0.elapsed().as_secs_f64()));

    let t0 = Instant::now();
    let mut sum = 0u64;
    for i in 0..n as u64 {
        if let Some(r) = set.lookup_u64(i) {
            sum = sum.wrapping_add(r.fixed_at(1));
        }
    }
    black_box(sum);
    println!("EtsSet lookup_u64 (100K full row):      {}", fmt_rate(n, t0.elapsed().as_secs_f64()));

    let t0 = Instant::now();
    let mut sum = 0u64;
    for i in 0..n as u64 {
        if let Some(v) = set.lookup_element_u64_fixed(i, 1) {
            sum = sum.wrapping_add(v);
        }
    }
    black_box(sum);
    println!("EtsSet lookup_element (100K scalar):    {}", fmt_rate(n, t0.elapsed().as_secs_f64()));

    let t0 = Instant::now();
    for i in 0..n as u64 {
        let _ = set.update_element(KeyRef::U64(i), 1, CellValue::i64((i as i64) * 2));
    }
    println!("EtsSet update_element (100K in-place):  {}", fmt_rate(n, t0.elapsed().as_secs_f64()));

    let t0 = Instant::now();
    let mut csum = 0i64;
    for i in 0..n as u64 {
        csum = csum.wrapping_add(
            set.update_counter(KeyRef::U64(i & 1023), CounterOp::add(1, 1)).unwrap(),
        );
    }
    black_box(csum);
    println!("EtsSet update_counter (100K hot 1K):    {}", fmt_rate(n, t0.elapsed().as_secs_f64()));

    let filter = RowFilter::ge_i64(1, 100_000);
    let t0 = Instant::now();
    let matched = set.select_count(&filter);
    black_box(matched);
    println!(
        "EtsSet select_count (100K scan, hit={}): {}",
        matched,
        fmt_rate(n, t0.elapsed().as_secs_f64())
    );

    // 2. EtsOrderedSet: { room: u64, ts: i64, payload: Binary } (composite tuple key!)
    let ord_schema = Arc::new(RowSchema::with_key_cols(
        &[
            ColType::Fixed(ScalarKind::U64),
            ColType::Fixed(ScalarKind::I64),
            ColType::Var(VarKind::Binary),
        ],
        &[0, 1],
    ));
    let ord = EtsOrderedSet::new(Arc::clone(&ord_schema));
    let payload = SmallBytes::from_slice(b"msg_payload");

    let t0 = Instant::now();
    for i in 0..n as u64 {
        ord.insert(RowPayload::from_inline_mixed([i / 100, i % 100, 0], payload.clone()));
    }
    println!("EtsOrderedSet insert (100K tuple key):  {}", fmt_rate(n, t0.elapsed().as_secs_f64()));

    let t0 = Instant::now();
    let mut walked = 0usize;
    let mut cur = ord.first();
    while let Some(r) = cur {
        walked += 1;
        let k = [KeyAtom::U64(r.fixed_at(0)), KeyAtom::I64(r.fixed_at(1) as i64)];
        cur = ord.next(KeyRef::Tuple(&k));
    }
    black_box(walked);
    println!(
        "EtsOrderedSet first/next walk ({}): {}",
        walked,
        fmt_rate(walked, t0.elapsed().as_secs_f64())
    );

    // 3. EtsBag & EtsDuplicateBag: { key: u64, val: u64 }
    let kv_schema = Arc::new(RowSchema::new(
        &[ColType::Fixed(ScalarKind::U64), ColType::Fixed(ScalarKind::U64)],
        0,
    ));
    let bag = EtsBag::new(Arc::clone(&kv_schema));
    let t0 = Instant::now();
    for i in 0..n as u64 {
        bag.insert(RowPayload::from_inline_fixed([i & 4095, i, 0, 0]));
    }
    println!("EtsBag insert (100K dedup):             {}", fmt_rate(n, t0.elapsed().as_secs_f64()));

    let t0 = Instant::now();
    let mut bsum = 0usize;
    for i in 0..n as u64 {
        bsum += bag.lookup(KeyRef::U64(i & 4095)).unwrap().len();
    }
    black_box(bsum);
    println!("EtsBag lookup (100K buckets):           {}", fmt_rate(n, t0.elapsed().as_secs_f64()));

    let dbag = EtsDuplicateBag::new(Arc::clone(&kv_schema));
    let t0 = Instant::now();
    for i in 0..n as u64 {
        dbag.insert(RowPayload::from_inline_fixed([i & 4095, i, 0, 0]));
    }
    println!("EtsDuplicateBag insert (100K O(1)):     {}", fmt_rate(n, t0.elapsed().as_secs_f64()));

    // ------------------------------------------------------------------
    // 5. High-concurrency: Same-key hot contention & Multi-key parallel
    // ------------------------------------------------------------------
    {
        use std::thread;
        let player_schema = Arc::new(RowSchema::new(
            &[
                ColType::Fixed(ScalarKind::U64),
                ColType::Fixed(ScalarKind::I64),
                ColType::Fixed(ScalarKind::U64),
                ColType::Var(VarKind::String),
            ],
            0,
        ));
        let report = |label: &str, ops: usize, dur: std::time::Duration| {
            println!("{label:<40}{}", fmt_rate(ops, dur.as_secs_f64()));
        };

        let threads = 4usize;
        let ops_per_thread = 100_000usize;
        let total_ops = threads * ops_per_thread;

        // 5a. Same-key concurrent update_counter (4 threads hammering 1 key)
        let hot_set = Arc::new(EtsSet::new(Arc::clone(&player_schema)));
        let hot_row = RowPayload::build(
            &player_schema,
            &[1, 0, 0],
            &[SmallBytes::from_slice(b"hot_player")],
        )
        .unwrap();
        hot_set.insert(hot_row);

        let t0 = Instant::now();
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                let s = Arc::clone(&hot_set);
                thread::spawn(move || {
                    for _ in 0..ops_per_thread {
                        let _ = s.update_counter(KeyRef::U64(1), CounterOp::add(1, 1)).unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let final_val = hot_set.lookup_element(KeyRef::U64(1), 1).unwrap().unwrap().as_i64().unwrap();
        assert_eq!(final_val, total_ops as i64);
        report("4T SAME-KEY update_counter", total_ops, t0.elapsed());

        // 5b. Same-key mixed 2R + 2W (2 readers lookup_element + 2 writers update_counter on SAME key)
        let t0 = Instant::now();
        let handles: Vec<_> = (0..threads)
            .map(|tid| {
                let s = Arc::clone(&hot_set);
                thread::spawn(move || {
                    let mut acc = 0u64;
                    if tid % 2 == 0 {
                        for _ in 0..ops_per_thread {
                            acc ^= s.lookup_element_u64_fixed(1, 1).unwrap_or(0);
                        }
                    } else {
                        for _ in 0..ops_per_thread {
                            let _ = s.update_counter(KeyRef::U64(1), CounterOp::add(1, 1)).unwrap();
                        }
                    }
                    std::hint::black_box(acc);
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        report("4T SAME-KEY 2R+2W mixed", total_ops, t0.elapsed());

        // 5c. Multi-key parallel insert (4 threads, disjoint keys, 400K inserts)
        let par_set = Arc::new(EtsSet::new(Arc::clone(&player_schema)));
        let t0 = Instant::now();
        let handles: Vec<_> = (0..threads)
            .map(|tid| {
                let s = Arc::clone(&par_set);
                let schema = Arc::clone(&player_schema);
                thread::spawn(move || {
                    let base = (tid as u64) * (ops_per_thread as u64);
                    let name = SmallBytes::from_slice(b"player_x");
                    for i in 0..ops_per_thread as u64 {
                        let row = RowPayload::build(&schema, &[base + i, i as i64 as u64, 1], std::slice::from_ref(&name)).unwrap();
                        s.insert(row);
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(par_set.len(), total_ops);
        report("4T MULTI-KEY insert", total_ops, t0.elapsed());

        // 5d. Multi-key parallel lookup (4 threads, 400K lookups)
        let t0 = Instant::now();
        let handles: Vec<_> = (0..threads)
            .map(|tid| {
                let s = Arc::clone(&par_set);
                thread::spawn(move || {
                    let base = (tid as u64) * (ops_per_thread as u64);
                    let mut sum = 0u64;
                    for i in 0..ops_per_thread as u64 {
                        sum = sum.wrapping_add(s.lookup_element_u64_fixed(base + i, 1).unwrap_or(0));
                    }
                    std::hint::black_box(sum);
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        report("4T MULTI-KEY lookup_elem", total_ops, t0.elapsed());

        // ------------------------------------------------------------------
        // 6. Apples-to-apples Native Rust 64-shard RwLock<HashMap> baseline
        // ------------------------------------------------------------------
        {
            use cel_table::FastBuildHasher;
            use std::collections::HashMap;
            use std::hash::{BuildHasher, Hasher};
            use std::sync::RwLock;

            #[repr(align(64))]
            struct NativeShard(RwLock<HashMap<u64, (i64, u64, SmallBytes), FastBuildHasher>>);

            let hasher = FastBuildHasher::new();
            let shards: Arc<Box<[NativeShard]>> = Arc::new(
                (0..64)
                    .map(|_| NativeShard(RwLock::new(HashMap::with_hasher(FastBuildHasher::new()))))
                    .collect::<Vec<_>>()
                    .into_boxed_slice(),
            );
            let shard_of = |k: u64, h: &FastBuildHasher| -> usize {
                let mut st = h.build_hasher();
                st.write_u64(k);
                ((st.finish() >> 32) as usize) & 63
            };

            // 6a. Native Rust 1T insert (100K)
            let t0 = Instant::now();
            {
                let name = SmallBytes::from_slice(b"player_x");
                for i in 0..100_000u64 {
                    let s = &shards[shard_of(i, &hasher)].0;
                    s.write().unwrap().insert(i, (i as i64, 1, name.clone()));
                }
            }
            report("Native 64-shard 1T insert (100K)", 100_000, t0.elapsed());

            // 6b. Native Rust 1T lookup (100K)
            let t0 = Instant::now();
            {
                let mut sum = 0i64;
                for i in 0..100_000u64 {
                    let s = &shards[shard_of(i, &hasher)].0;
                    if let Some(v) = s.read().unwrap().get(&i) {
                        sum = sum.wrapping_add(v.0);
                    }
                }
                std::hint::black_box(sum);
            }
            report("Native 64-shard 1T lookup (100K)", 100_000, t0.elapsed());

            // 6c. Native Rust 4T MULTI-KEY insert (400K)
            let shards4: Arc<Box<[NativeShard]>> = Arc::new(
                (0..64)
                    .map(|_| NativeShard(RwLock::new(HashMap::with_hasher(FastBuildHasher::new()))))
                    .collect::<Vec<_>>()
                    .into_boxed_slice(),
            );
            let t0 = Instant::now();
            let handles: Vec<_> = (0..threads)
                .map(|tid| {
                    let sh = Arc::clone(&shards4);
                    thread::spawn(move || {
                        let h = FastBuildHasher::new();
                        let base = (tid as u64) * (ops_per_thread as u64);
                        let name = SmallBytes::from_slice(b"player_x");
                        for i in 0..ops_per_thread as u64 {
                            let k = base + i;
                            let mut st = h.build_hasher();
                            st.write_u64(k);
                            let idx = ((st.finish() >> 32) as usize) & 63;
                            sh[idx].0.write().unwrap().insert(k, (i as i64, 1, name.clone()));
                        }
                    })
                })
                .collect();
            for h in handles {
                h.join().unwrap();
            }
            report("Native 64-shard 4T MULTI-KEY insert", total_ops, t0.elapsed());

            // 6d. Native Rust 4T MULTI-KEY lookup (400K)
            let t0 = Instant::now();
            let handles: Vec<_> = (0..threads)
                .map(|tid| {
                    let sh = Arc::clone(&shards4);
                    thread::spawn(move || {
                        let h = FastBuildHasher::new();
                        let base = (tid as u64) * (ops_per_thread as u64);
                        let mut sum = 0i64;
                        for i in 0..ops_per_thread as u64 {
                            let k = base + i;
                            let mut st = h.build_hasher();
                            st.write_u64(k);
                            let idx = ((st.finish() >> 32) as usize) & 63;
                            if let Some(v) = sh[idx].0.read().unwrap().get(&k) {
                                sum = sum.wrapping_add(v.0);
                            }
                        }
                        std::hint::black_box(sum);
                    })
                })
                .collect();
            for h in handles {
                h.join().unwrap();
            }
            report("Native 64-shard 4T MULTI-KEY lookup", total_ops, t0.elapsed());

            // 6e. Native Rust 4T SAME-KEY 2R+2W mixed
            let hot_native = Arc::new(RwLock::new(HashMap::with_hasher(FastBuildHasher::new())));
            hot_native.write().unwrap().insert(1u64, (0i64, 0u64, SmallBytes::from_slice(b"hot_player")));
            let t0 = Instant::now();
            let handles: Vec<_> = (0..threads)
                .map(|tid| {
                    let m = Arc::clone(&hot_native);
                    thread::spawn(move || {
                        let mut acc = 0i64;
                        if tid % 2 == 0 {
                            for _ in 0..ops_per_thread {
                                acc ^= m.read().unwrap().get(&1u64).map_or(0, |v| v.0);
                            }
                        } else {
                            for _ in 0..ops_per_thread {
                                if let Some(v) = m.write().unwrap().get_mut(&1u64) {
                                    v.0 += 1;
                                }
                            }
                        }
                        std::hint::black_box(acc);
                    })
                })
                .collect();
            for h in handles {
                h.join().unwrap();
            }
            report("Native RwLock 4T SAME-KEY 2R+2W mixed", total_ops, t0.elapsed());
        }
    }
}
