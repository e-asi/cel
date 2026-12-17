use super::*;
use crate::small_bytes::SmallBytes;
use std::sync::Arc;
use std::thread;

fn player_schema() -> Arc<RowSchema> {
    // struct Player { id: u64 (col 0, key), score: i64 (col 1), kills: u64 (col 2), name: String (col 3) }
    Arc::new(RowSchema::new(
        &[
            ColType::Fixed(ScalarKind::U64),
            ColType::Fixed(ScalarKind::I64),
            ColType::Fixed(ScalarKind::U64),
            ColType::Var(VarKind::String),
        ],
        0,
    ))
}

fn make_player(schema: &RowSchema, id: u64, score: i64, kills: u64, name: &str) -> RowPayload {
    RowPayload::build(
        schema,
        &[id, score as u64, kills],
        &[SmallBytes::from_slice(name.as_bytes())],
    )
    .unwrap()
}

#[test]
fn set_crud_elements_counters_and_cas() {
    let schema = player_schema();
    let tab = EtsSet::new(Arc::clone(&schema));

    assert!(tab.insert_new(make_player(&schema, 1, 100, 3, "alice")));
    assert!(!tab.insert_new(make_player(&schema, 1, 999, 9, "dup")));
    assert!(tab.member(KeyRef::U64(1)).unwrap());
    assert!(!tab.member(KeyRef::U64(2)).unwrap());

    // lookup returns complete row (including key col 0) without reassembly errors
    let row = tab.lookup(KeyRef::U64(1)).unwrap().unwrap();
    assert_eq!(row.get_col(&schema, 0).unwrap().as_u64(), Some(1));
    assert_eq!(row.get_col(&schema, 1).unwrap().as_i64(), Some(100));
    assert_eq!(row.get_col(&schema, 2).unwrap().as_u64(), Some(3));
    assert_eq!(row.get_col(&schema, 3).unwrap().as_bytes(), Some(b"alice".as_slice()));

    // lookup_element & update_element
    assert_eq!(tab.lookup_element(KeyRef::U64(1), 3).unwrap().unwrap().as_bytes(), Some(b"alice".as_slice()));
    assert!(tab.update_element(KeyRef::U64(1), 3, CellValue::bytes(b"alice_long_name_over_15_bytes")).unwrap());
    assert_eq!(
        tab.lookup_element(KeyRef::U64(1), 3).unwrap().unwrap().as_bytes(),
        Some(b"alice_long_name_over_15_bytes".as_slice())
    );
    // mutating key column is rejected
    assert_eq!(
        tab.update_element(KeyRef::U64(1), 0, CellValue::u64(99)),
        Err(EtsError::ImmutableKeyColumn(0))
    );

    // update_counter with threshold clamp/wrap & default row creation
    let next = tab.update_counter(KeyRef::U64(1), CounterOp::add(1, 50)).unwrap();
    assert_eq!(next, 150);
    let capped = tab
        .update_counter(KeyRef::U64(1), CounterOp::with_threshold(1, 100, 200, 200))
        .unwrap();
    assert_eq!(capped, 200);

    // Multi-column counter + default row insert on missing key 2
    let default_p2 = make_player(&schema, 2, 0, 0, "bob");
    let res = tab
        .update_counters_default(
            KeyRef::U64(2),
            &[CounterOp::add(1, 10), CounterOp::add(2, 1)],
            Some(default_p2),
        )
        .unwrap();
    assert_eq!(res, vec![10, 1]);
    assert_eq!(tab.lookup_element(KeyRef::U64(2), 1).unwrap().unwrap().as_i64(), Some(10));
    assert_eq!(tab.lookup_element(KeyRef::U64(2), 2).unwrap().unwrap().as_u64(), Some(1));

    // CAS compare_exchange
    let (ver, _) = tab.lookup_versioned(KeyRef::U64(2)).unwrap().unwrap();
    assert!(tab.compare_exchange(ver, make_player(&schema, 2, 55, 5, "bob2")));
    assert!(!tab.compare_exchange(ver, make_player(&schema, 2, 66, 6, "bob3")));

    // delete_object only deletes exact match
    assert!(!tab.delete_object(&make_player(&schema, 2, 999, 5, "bob2")));
    assert!(tab.delete_object(&make_player(&schema, 2, 55, 5, "bob2")));
    assert!(!tab.member(KeyRef::U64(2)).unwrap());

    // take atomically returns & deletes
    let taken = tab.take(KeyRef::U64(1)).unwrap().unwrap();
    assert_eq!(taken.get_col(&schema, 1).unwrap().as_i64(), Some(200));
    assert!(tab.is_empty());
}

#[test]
fn set_safe_fixtable_and_select_pushdown() {
    let schema = player_schema();
    let tab = EtsSet::new(Arc::clone(&schema));
    for i in 0..200u64 {
        tab.insert(make_player(&schema, i, (i as i64) * 10, i % 5, if i % 2 == 0 { "even" } else { "odd" }));
    }

    // safe_fixtable traversal while deleting odd keys
    tab.safe_fixtable(true);
    let mut visited = 0usize;
    let mut cur = tab.first();
    while let Some((c, row)) = cur {
        visited += 1;
        let id = row.get_col(&schema, 0).unwrap().as_u64().unwrap();
        if id % 2 == 1 {
            assert!(tab.delete(KeyRef::U64(id)).unwrap());
        }
        cur = tab.next(c);
    }
    assert_eq!(visited, 200);
    assert_eq!(tab.len(), 100);
    tab.safe_fixtable(false);
    assert_eq!(tab.len(), 100);

    // Pushed-down select / select_count / select_cols / select_replace / select_delete
    let high_score = RowFilter::And(vec![
        RowFilter::ge_i64(1, 1000),
        RowFilter::eq_bytes(3, b"even"),
    ]);
    assert_eq!(tab.select_count(&high_score), 50);
    let top5 = tab.select_cols(&high_score, &[0, 1], 5).unwrap();
    assert_eq!(top5.len(), 5);
    let updated = tab
        .select_replace(&high_score, &[(3, CellValue::bytes(b"vip"))])
        .unwrap();
    assert_eq!(updated, 50);
    assert_eq!(tab.select_count(&RowFilter::eq_bytes(3, b"vip")), 50);
    assert_eq!(tab.select_delete(&RowFilter::eq_bytes(3, b"vip")), 50);
    assert_eq!(tab.len(), 50);
}

#[test]
fn ordered_set_composite_tuple_key_and_term_column() {
    // Row = { room_id: u64 (key0), ts: i64 (key1), payload: Term (col 2) }
    let schema = Arc::new(RowSchema::with_key_cols(
        &[
            ColType::Fixed(ScalarKind::U64),
            ColType::Fixed(ScalarKind::I64),
            ColType::Var(VarKind::Term),
        ],
        &[0, 1],
    ));
    let tab = EtsOrderedSet::new(Arc::clone(&schema));

    for room in [2u64, 1, 3] {
        for ts in [-10i64, 0, 5, 20, -1] {
            let term_blob = format!("\x01r{room}_t{ts}");
            let row = RowPayload::from_inline_mixed(
                [room, ts as u64, 0],
                SmallBytes::from_slice(term_blob.as_bytes()),
            );
            assert!(tab.insert(row));
        }
    }
    assert_eq!(tab.len(), 15);

    // First should be (1, -10), last should be (3, 20)
    let first = tab.first().unwrap();
    assert_eq!(first.get_col(&schema, 0).unwrap().as_u64(), Some(1));
    assert_eq!(first.get_col(&schema, 1).unwrap().as_i64(), Some(-10));
    let last = tab.last().unwrap();
    assert_eq!(last.get_col(&schema, 0).unwrap().as_u64(), Some(3));
    assert_eq!(last.get_col(&schema, 1).unwrap().as_i64(), Some(20));

    // Range query over room 2: [ (2, -5) .. (2, 10) ] -> should match -1, 0, 5
    let start_atoms = [KeyAtom::U64(2), KeyAtom::I64(-5)];
    let end_atoms = [KeyAtom::U64(2), KeyAtom::I64(10)];
    let rows = tab.range(KeyRef::Tuple(&start_atoms), KeyRef::Tuple(&end_atoms), 100);
    let timestamps: Vec<i64> = rows
        .iter()
        .map(|r| r.get_col(&schema, 1).unwrap().as_i64().unwrap())
        .collect();
    assert_eq!(timestamps, vec![-1, 0, 5]);

    // Point lookup & Term column update
    let k = [KeyAtom::U64(2), KeyAtom::I64(0)];
    assert!(tab.member(KeyRef::Tuple(&k)));
    assert!(tab
        .update_element(KeyRef::Tuple(&k), 2, CellValue::bytes(b"\x02updated_term_payload_long"))
        .unwrap());
    assert_eq!(
        tab.lookup_element(KeyRef::Tuple(&k), 2).unwrap().unwrap().as_bytes(),
        Some(b"\x02updated_term_payload_long".as_slice())
    );

    // next / prev across partitions
    let n = tab.next(KeyRef::Tuple(&k)).unwrap();
    assert_eq!(n.get_col(&schema, 1).unwrap().as_i64(), Some(5));
    let p = tab.prev(KeyRef::Tuple(&k)).unwrap();
    assert_eq!(p.get_col(&schema, 1).unwrap().as_i64(), Some(-1));

    // remove_range over room 2
    assert_eq!(tab.remove_range(KeyRef::Tuple(&start_atoms), KeyRef::Tuple(&end_atoms)), 3);
    assert_eq!(tab.len(), 12);
}

#[test]
fn ordered_set_large_split_and_walk() {
    let schema = Arc::new(RowSchema::new(
        &[ColType::Fixed(ScalarKind::I64), ColType::Fixed(ScalarKind::U64)],
        0,
    ));
    let tab = EtsOrderedSet::new(Arc::clone(&schema));
    for i in (-500i64..500).rev() {
        tab.insert(RowPayload::from_inline_fixed([i as u64, (i + 1000) as u64, 0, 0]));
    }
    assert_eq!(tab.len(), 1000);
    assert!(tab.info().shards > 1);

    // Walk entire ordered_set via first/next and verify strictly ascending order
    let mut prev_k = i64::MIN;
    let mut count = 0usize;
    let mut cur = tab.first();
    while let Some(r) = cur {
        let k = r.get_col(&schema, 0).unwrap().as_i64().unwrap();
        assert!(k > prev_k);
        prev_k = k;
        count += 1;
        cur = tab.next(KeyRef::I64(k));
    }
    assert_eq!(count, 1000);
    assert_eq!(prev_k, 499);
}

#[test]
fn bag_dedup_promotion_and_duplicate_bag_semantics() {
    let schema = Arc::new(RowSchema::new(
        &[ColType::Fixed(ScalarKind::U64), ColType::Fixed(ScalarKind::U64)],
        0,
    ));
    let bag = EtsBag::new(Arc::clone(&schema));
    let dbag = EtsDuplicateBag::new(Arc::clone(&schema));

    // Insert 20 distinct values + duplicates under key 7 (triggers dedup promotion > 8 in EtsBag)
    for v in 0..20u64 {
        let row = RowPayload::from_inline_fixed([7, v, 0, 0]);
        assert!(bag.insert(row.clone()));
        assert!(!bag.insert(row.clone())); // deduped in EtsBag
        assert!(dbag.insert(row.clone()));
        assert!(dbag.insert(row)); // kept in EtsDuplicateBag
    }
    assert_eq!(bag.count(KeyRef::U64(7)).unwrap(), 20);
    assert_eq!(dbag.count(KeyRef::U64(7)).unwrap(), 40);

    // insert_new fails when key exists
    assert!(!bag.insert_new(RowPayload::from_inline_fixed([7, 999, 0, 0])));
    assert!(!dbag.insert_new(RowPayload::from_inline_fixed([7, 999, 0, 0])));

    // delete_object removes 1 in EtsBag, 2 (all duplicates) in EtsDuplicateBag
    let target = RowPayload::from_inline_fixed([7, 5, 0, 0]);
    assert!(bag.delete_object(&target));
    assert!(!bag.delete_object(&target));
    assert_eq!(bag.count(KeyRef::U64(7)).unwrap(), 19);

    assert_eq!(dbag.delete_object(&target), 2);
    assert_eq!(dbag.count(KeyRef::U64(7)).unwrap(), 38);

    // select_delete
    let del_bag = bag.select_delete(&RowFilter::ColScalar { col: 1, op: CmpOp::Ge, value: 10 });
    assert_eq!(del_bag, 10);
    assert_eq!(bag.len(), 9);

    let del_dbag = dbag.select_delete(&RowFilter::ColScalar { col: 1, op: CmpOp::Ge, value: 10 });
    assert_eq!(del_dbag, 20);
    assert_eq!(dbag.len(), 18);
}

#[test]
fn concurrent_set_counter_stress() {
    let schema = Arc::new(RowSchema::new(
        &[ColType::Fixed(ScalarKind::U64), ColType::Fixed(ScalarKind::I64)],
        0,
    ));
    let tab = Arc::new(EtsSet::new(Arc::clone(&schema)));
    for k in 0..16u64 {
        tab.insert(RowPayload::from_inline_fixed([k, 0, 0, 0]));
    }
    let mut handles = Vec::new();
    for _ in 0..4 {
        let t = Arc::clone(&tab);
        handles.push(thread::spawn(move || {
            for i in 0..5_000u64 {
                t.update_counter(KeyRef::U64(i & 15), CounterOp::add(1, 1)).unwrap();
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let total = tab.foldl(0i64, |r, acc| acc + r.fixed_at(1) as i64);
    assert_eq!(total, 20_000);
}


#[test]
fn ordered_set_concurrent_split_never_loses_keys() {
    let schema = Arc::new(RowSchema::new(&[ColType::Fixed(ScalarKind::U64), ColType::Fixed(ScalarKind::U64)], 0));
    let table = Arc::new(EtsOrderedSet::new(schema));
    let threads = 4u64;
    let per_thread = 5_000u64;
    std::thread::scope(|s| {
        for t in 0..threads {
            let table = Arc::clone(&table);
            s.spawn(move || {
                for i in 0..per_thread {
                    let k = i * threads + t;
                    assert!(table.insert(RowPayload::from_inline_fixed([k, k * 10, 0, 0])));
                }
            });
        }
    });
    assert_eq!(table.len(), (threads * per_thread) as usize);
    for k in 0..(threads * per_thread) {
        let got = table.lookup(KeyRef::U64(k));
        assert!(got.is_some(), "missing key {k} after concurrent split");
        assert_eq!(got.unwrap().fixed_at(1), k * 10);
    }
}

#[test]
fn ordered_set_rejects_mismatched_key_type() {
    let schema = Arc::new(RowSchema::new(&[ColType::Fixed(ScalarKind::I64), ColType::Fixed(ScalarKind::U64)], 0));
    let table = EtsOrderedSet::new(schema);
    table.insert(RowPayload::from_inline_fixed([5i64 as u64, 42, 0, 0]));
    assert!(table.lookup(KeyRef::U64(999)).is_none());
    assert!(!table.member(KeyRef::U64(999)));
    assert!(!table.delete(KeyRef::U64(999)));
    assert!(matches!(table.lookup_element(KeyRef::U64(999), 1), Err(EtsError::KeyKindMismatch)));
    assert!(matches!(table.update_counter(KeyRef::U64(999), CounterOp::add(1, 1)), Err(EtsError::KeyKindMismatch)));
    assert_eq!(table.lookup_element(KeyRef::I64(5), 1).unwrap(), Some(CellValue::Scalar(42)));
}

#[test]
fn set_and_ordered_set_cas_rejects_stale_version_after_atomic_counter() {
    let schema = Arc::new(RowSchema::new(&[ColType::Fixed(ScalarKind::U64), ColType::Fixed(ScalarKind::I64)], 0));
    let set = EtsSet::new(Arc::clone(&schema));
    set.insert(RowPayload::from_inline_fixed([1, 10, 0, 0]));
    let _ = set.update_counter(KeyRef::U64(1), CounterOp::add(1, 5)).unwrap();
    let (v, _) = set.lookup_versioned(KeyRef::U64(1)).unwrap().unwrap();
    assert!(set.compare_exchange(v, RowPayload::from_inline_fixed([1, 100, 0, 0])));
    assert!(!set.compare_exchange(v, RowPayload::from_inline_fixed([1, 200, 0, 0])));

    let ord = EtsOrderedSet::new(schema);
    ord.insert(RowPayload::from_inline_fixed([1, 10, 0, 0]));
    let _ = ord.update_counter(KeyRef::U64(1), CounterOp::add(1, 5)).unwrap();
    let (v, _) = ord.lookup_versioned(KeyRef::U64(1)).unwrap();
    assert!(ord.compare_exchange(v, RowPayload::from_inline_fixed([1, 100, 0, 0])));
    assert!(!ord.compare_exchange(v, RowPayload::from_inline_fixed([1, 200, 0, 0])));
}

#[test]
fn update_counters_default_rejects_mismatched_default_row_key() {
    let schema = Arc::new(RowSchema::new(&[ColType::Fixed(ScalarKind::U64), ColType::Fixed(ScalarKind::I64)], 0));
    let set = EtsSet::new(Arc::clone(&schema));
    let bad_default = RowPayload::from_inline_fixed([2, 0, 0, 0]);
    assert!(matches!(
        set.update_counters_default(KeyRef::U64(1), &[CounterOp::add(1, 1)], Some(bad_default.clone())),
        Err(EtsError::KeyKindMismatch)
    ));
    assert_eq!(set.len(), 0);
    assert!(!set.member(KeyRef::U64(1)).unwrap());
    assert!(!set.member(KeyRef::U64(2)).unwrap());

    let ord = EtsOrderedSet::new(schema);
    assert!(matches!(
        ord.update_counters_default(KeyRef::U64(1), &[CounterOp::add(1, 1)], Some(bad_default)),
        Err(EtsError::KeyKindMismatch)
    ));
    assert_eq!(ord.len(), 0);
}

#[test]
fn select_page_and_lookup_versioned_row_cover_all_four_tables() {
    let schema = Arc::new(RowSchema::new(
        &[ColType::Fixed(ScalarKind::U64), ColType::Fixed(ScalarKind::U64)],
        0,
    ));
    let filter = RowFilter::ColScalar { col: 1, op: CmpOp::Ge, value: 100 };

    // 1. EtsSet
    let set = EtsSet::new(Arc::clone(&schema));
    for i in 1u64..=25 {
        set.insert(RowPayload::from_inline_fixed([i, i * 10, 0, 0]));
    }
    let vr = set.lookup_versioned_row(KeyRef::U64(15)).unwrap().unwrap();
    assert!(vr.version >= 1);
    assert_eq!(vr.row.fixed_at(1), 150);
    let mut keys = Vec::new();
    let mut cursor = 0u64;
    let mut pages = 0usize;
    loop {
        let page = set.select_page(&filter, 4, cursor);
        pages += 1;
        for r in page.rows {
            keys.push(r.fixed_at(0));
        }
        match page.continuation {
            Some(next) => cursor = next,
            None => break,
        }
    }
    keys.sort_unstable();
    assert_eq!(keys, (10u64..=25).collect::<Vec<_>>());
    assert!(pages >= 4);

    // 2. EtsOrderedSet (must preserve ascending key order across pages)
    let ord = EtsOrderedSet::new(Arc::clone(&schema));
    for i in 1u64..=25 {
        ord.insert(RowPayload::from_inline_fixed([i, i * 10, 0, 0]));
    }
    let vr_ord = ord.lookup_versioned_row(KeyRef::U64(12)).unwrap();
    assert!(vr_ord.version >= 1);
    assert_eq!(vr_ord.row.fixed_at(1), 120);
    let mut ord_keys = Vec::new();
    let mut cursor = 0u64;
    loop {
        let page = ord.select_page(&filter, 5, cursor);
        for r in page.rows {
            ord_keys.push(r.fixed_at(0));
        }
        match page.continuation {
            Some(next) => cursor = next,
            None => break,
        }
    }
    assert_eq!(ord_keys, (10u64..=25).collect::<Vec<_>>());

    // 3. EtsBag & EtsDuplicateBag
    let bag = EtsBag::new(Arc::clone(&schema));
    let dbag = EtsDuplicateBag::new(Arc::clone(&schema));
    for i in 1u64..=12 {
        bag.insert(RowPayload::from_inline_fixed([i % 4, i * 20, 0, 0]));
        dbag.insert(RowPayload::from_inline_fixed([i % 4, i * 20, 0, 0]));
        dbag.insert(RowPayload::from_inline_fixed([i % 4, i * 20, 0, 0]));
    }
    let mut bag_count = 0usize;
    let mut cursor = 0u64;
    loop {
        let page = bag.select_page(&filter, 3, cursor);
        bag_count += page.rows.len();
        match page.continuation {
            Some(next) => cursor = next,
            None => break,
        }
    }
    assert_eq!(bag_count, bag.select_count(&filter));

    let mut dbag_count = 0usize;
    let mut cursor = 0u64;
    loop {
        let page = dbag.select_page(&filter, 3, cursor);
        dbag_count += page.rows.len();
        match page.continuation {
            Some(next) => cursor = next,
            None => break,
        }
    }
    assert_eq!(dbag_count, dbag.select_count(&filter));
    assert_eq!(dbag_count, bag_count * 2);
}

#[test]
fn fixed_table_delete_and_reinsert_never_reuses_version() {
    let schema = Arc::new(RowSchema::new(&[ColType::Fixed(ScalarKind::U64), ColType::Fixed(ScalarKind::U64)], 0));
    let set = EtsSet::new(Arc::clone(&schema));
    assert!(set.insert(RowPayload::build(&schema, &[1, 10], &[]).unwrap()));
    let (v1, _) = set.lookup_versioned(KeyRef::U64(1)).unwrap().unwrap();
    set.safe_fixtable(true);
    assert!(set.delete(KeyRef::U64(1)).unwrap());
    assert!(set.insert(RowPayload::build(&schema, &[1, 20], &[]).unwrap()));
    let (v2, _) = set.lookup_versioned(KeyRef::U64(1)).unwrap().unwrap();
    assert_ne!(v1, v2, "re-inserted key on fixed table must get a new version");
    assert!(!set.compare_exchange(v1, RowPayload::build(&schema, &[1, 99], &[]).unwrap()));
    assert!(set.compare_exchange(v2, RowPayload::build(&schema, &[1, 30], &[]).unwrap()));
    set.safe_fixtable(false);
}

#[test]
fn select_replace_bumps_version_and_rejects_stale_cas() {
    let schema = Arc::new(RowSchema::new(&[ColType::Fixed(ScalarKind::U64), ColType::Fixed(ScalarKind::U64)], 0));
    let set = EtsSet::new(Arc::clone(&schema));
    assert!(set.insert(RowPayload::build(&schema, &[1, 10], &[]).unwrap()));
    assert!(set.update_element(KeyRef::U64(1), 1, CellValue::Scalar(20)).unwrap());
    assert!(set.update_element(KeyRef::U64(1), 1, CellValue::Scalar(30)).unwrap());
    let (v_before, _) = set.lookup_versioned(KeyRef::U64(1)).unwrap().unwrap();

    let replaced = set
        .select_replace(
            &RowFilter::ColScalar { col: 0, op: CmpOp::Eq, value: 1 },
            &[(1, CellValue::Scalar(40))],
        )
        .unwrap();
    assert_eq!(replaced, 1);

    let (v_after, row_after) = set.lookup_versioned(KeyRef::U64(1)).unwrap().unwrap();
    assert_ne!(v_before, v_after, "select_replace must advance row version");
    assert_eq!(row_after.fixed_at(1), 40);
    assert!(
        !set.compare_exchange(v_before, RowPayload::build(&schema, &[1, 999], &[]).unwrap()),
        "stale version must not overwrite select_replace update"
    );
    assert!(set.compare_exchange(v_after, RowPayload::build(&schema, &[1, 50], &[]).unwrap()));
}

#[test]
fn bag_and_duplicate_bag_select_page_with_8192_shards_no_wraparound() {
    use std::collections::HashSet;
    let schema = Arc::new(RowSchema::new(&[ColType::Fixed(ScalarKind::U64), ColType::Fixed(ScalarKind::U64)], 0));
    let bag = EtsBag::with_shards(Arc::clone(&schema), 8192);
    let dbag = EtsDuplicateBag::with_shards(Arc::clone(&schema), 8192);
    for k in 1u64..=64 {
        assert!(bag.insert(RowPayload::build(&schema, &[k, k * 10], &[]).unwrap()));
        assert!(dbag.insert(RowPayload::build(&schema, &[k, k * 10], &[]).unwrap()));
    }

    let mut seen_bag = HashSet::new();
    let mut cursor = 0u64;
    let mut pages = 0usize;
    loop {
        let page = bag.select_page(&RowFilter::True, 1, cursor);
        pages += 1;
        assert!(pages <= 80, "bag select_page wrapped around into infinite/repeated loop");
        for r in &page.rows {
            let k = r.fixed_at(0);
            assert!(seen_bag.insert(k), "bag select_page returned duplicate key {k}");
        }
        match page.continuation {
            Some(next) => cursor = next,
            None => break,
        }
    }
    assert_eq!(seen_bag.len(), 64);

    let mut seen_dbag = HashSet::new();
    let mut cursor = 0u64;
    let mut pages = 0usize;
    loop {
        let page = dbag.select_page(&RowFilter::True, 1, cursor);
        pages += 1;
        assert!(pages <= 80, "duplicate_bag select_page wrapped around into infinite/repeated loop");
        for r in &page.rows {
            let k = r.fixed_at(0);
            assert!(seen_dbag.insert(k), "duplicate_bag select_page returned duplicate key {k}");
        }
        match page.continuation {
            Some(next) => cursor = next,
            None => break,
        }
    }
    assert_eq!(seen_dbag.len(), 64);
}

#[test]
fn select_replace_prevalidates_type_before_mutating() {
    let schema = Arc::new(RowSchema::new(&[ColType::Fixed(ScalarKind::U64), ColType::Fixed(ScalarKind::I64)], 0));
    let set = EtsSet::new(Arc::clone(&schema));
    let oset = EtsOrderedSet::new(Arc::clone(&schema));
    for k in 1u64..=8 {
        let row = RowPayload::build(&schema, &[k, k as i64 as u64], &[]).unwrap();
        set.insert(row.clone());
        oset.insert(row);
    }
    let bad = vec![(1usize, CellValue::bytes(b"oops"))];
    assert!(matches!(set.select_replace(&RowFilter::True, &bad), Err(EtsError::TypeMismatch { .. })));
    assert!(matches!(oset.select_replace(&RowFilter::True, &bad), Err(EtsError::TypeMismatch { .. })));
    for k in 1u64..=8 {
        assert_eq!(set.lookup(KeyRef::U64(k)).unwrap().unwrap().fixed_at(1), k);
        assert_eq!(oset.lookup(KeyRef::U64(k)).unwrap().fixed_at(1), k);
    }
}

#[test]
fn select_replace_mixed_valid_and_invalid_updates_are_atomic() {
    let schema = Arc::new(RowSchema::new(
        &[
            ColType::Fixed(ScalarKind::U64),
            ColType::Fixed(ScalarKind::I64),
            ColType::Var(VarKind::String),
        ],
        0,
    ));
    let set = EtsSet::new(Arc::clone(&schema));
    let oset = EtsOrderedSet::new(Arc::clone(&schema));
    for k in 1u64..=4 {
        let row = RowPayload::build(&schema, &[k, k], &[SmallBytes::from_slice(b"init")]).unwrap();
        set.insert(row.clone());
        oset.insert(row);
    }
    let mixed = vec![(1usize, CellValue::Scalar(999)), (2usize, CellValue::Scalar(777))];
    assert!(matches!(set.select_replace(&RowFilter::True, &mixed), Err(EtsError::TypeMismatch { col: 2 })));
    assert!(matches!(oset.select_replace(&RowFilter::True, &mixed), Err(EtsError::TypeMismatch { col: 2 })));
    let no_match = RowFilter::ColScalar { col: 0, op: CmpOp::Eq, value: 999_999 };
    assert!(matches!(set.select_replace(&no_match, &mixed), Err(EtsError::TypeMismatch { col: 2 })));
    assert!(matches!(oset.select_replace(&no_match, &mixed), Err(EtsError::TypeMismatch { col: 2 })));
    for k in 1u64..=4 {
        assert_eq!(set.lookup(KeyRef::U64(k)).unwrap().unwrap().fixed_at(1), k);
        assert_eq!(oset.lookup(KeyRef::U64(k)).unwrap().fixed_at(1), k);
    }
}

#[test]
fn f64_filter_canonicalizes_negative_zero() {
    let schema = Arc::new(RowSchema::new(&[ColType::Fixed(ScalarKind::U64), ColType::Fixed(ScalarKind::F64)], 0));
    let set = EtsSet::new(Arc::clone(&schema));
    set.insert(RowPayload::build(&schema, &[1, (-0.0f64).to_bits()], &[]).unwrap());
    let rows = set.select(&RowFilter::ColScalar {
        col: 1,
        op: CmpOp::Eq,
        value: (0.0f64).to_bits(),
    }, 10);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].fixed_at(0), 1);
}

#[test]
fn ordered_set_concurrent_delete_all_objects_preserves_len_and_consistency() {
    let schema = Arc::new(RowSchema::new(&[ColType::Fixed(ScalarKind::U64), ColType::Fixed(ScalarKind::U64)], 0));
    let tbl = Arc::new(EtsOrderedSet::new(Arc::clone(&schema)));
    for k in 0u64..600 {
        tbl.insert(RowPayload::build(&schema, &[k, k], &[]).unwrap());
    }
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut handles = Vec::new();
    for tid in 0..4u64 {
        let tbl = Arc::clone(&tbl);
        let schema = Arc::clone(&schema);
        let stop = Arc::clone(&stop);
        handles.push(std::thread::spawn(move || {
            let mut n = 0u64;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let k = tid * 1000 + (n % 300);
                tbl.insert(RowPayload::build(&schema, &[k, n], &[]).unwrap());
                let _ = tbl.lookup(KeyRef::U64(k));
                n += 1;
            }
        }));
    }
    for _ in 0..15 {
        tbl.delete_all_objects();
        std::thread::yield_now();
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    for h in handles {
        h.join().unwrap();
    }
    let walked = tbl.select(&RowFilter::True, 100_000).len();
    assert_eq!(tbl.len(), walked);
}

#[test]
fn seqlock_versioned_read_never_pairs_new_value_with_old_version() {
    let schema = Arc::new(RowSchema::new(
        &[ColType::Fixed(ScalarKind::U64), ColType::Fixed(ScalarKind::U64)],
        0,
    ));
    let set = Arc::new(EtsSet::new(Arc::clone(&schema)));
    set.insert(RowPayload::build(&schema, &[1, 0], &[]).unwrap());
    let writer_set = Arc::clone(&set);
    let writer = std::thread::spawn(move || {
        for v in 1u64..=50_000 {
            assert_eq!(writer_set.update_element_u64_col(1, 1, v), Some(true));
        }
    });
    let mut last_ver = 0u64;
    let mut last_val = 0u64;
    let mut seen = std::collections::HashMap::new();
    while !writer.is_finished() {
        let (ver, row) = set.lookup_versioned(KeyRef::U64(1)).unwrap().unwrap();
        let val = row.fixed_at(1);
        assert_eq!(ver & 1, 0, "published version must be even");
        if let Some(&prev_val) = seen.get(&ver) {
            assert_eq!(
                prev_val, val,
                "same version {ver} observed two different values: {prev_val} vs {val}"
            );
        } else {
            seen.insert(ver, val);
        }
        if ver == last_ver {
            assert_eq!(val, last_val, "value changed without version bump");
        } else {
            assert!(val >= last_val, "value regressed across newer version");
        }
        last_ver = ver;
        last_val = val;
    }
    writer.join().unwrap();
}

#[test]
fn set_select_page_single_shard_linear_pagination_and_mutation_invalidation() {
    let schema = Arc::new(RowSchema::new(
        &[
            ColType::Fixed(ScalarKind::U64),
            ColType::Fixed(ScalarKind::U64),
        ],
        0,
    ));
    let set = EtsSet::with_shards(schema, 1);
    let total = 4_000u64;
    for k in 0..total {
        assert!(set.insert(RowPayload::InlineFixed([k, k * 10, 0, 0])));
    }

    // Full pagination with small page size (8) should visit every key exactly once.
    let mut seen = std::collections::HashSet::with_capacity(total as usize);
    let mut cursor = 0u64;
    let mut pages = 0usize;
    loop {
        let page = set.select_page(&RowFilter::True, 8, cursor);
        pages += 1;
        for row in page.rows {
            let k = row.fixed_at(0);
            assert_eq!(row.fixed_at(1), k * 10);
            assert!(seen.insert(k), "duplicate key {k} in select_page");
        }
        match page.continuation {
            Some(next) => cursor = next,
            None => break,
        }
    }
    assert_eq!(seen.len(), total as usize);
    assert_eq!(pages, (total / 8) as usize);

    // Mid-pagination mutation must invalidate cached shard snapshot immediately.
    let first_page = set.select_page(&RowFilter::True, 8, 0);
    let cont = first_page.continuation.expect("expected continuation cursor");
    // Mutate all remaining keys via read-lock seqlock fast path.
    for k in 0..total {
        assert_eq!(set.update_element_u64_col(k, 1, k * 10 + 7), Some(true));
    }
    let second_page = set.select_page(&RowFilter::True, 8, cont);
    assert!(!second_page.rows.is_empty());
    for row in second_page.rows {
        let k = row.fixed_at(0);
        assert_eq!(row.fixed_at(1), k * 10 + 7, "stale cached row returned after update_element");
    }
}

#[test]
fn ets_set_select_page_dual_concurrent_readers_do_not_interfere() {
    let schema = Arc::new(RowSchema::new(
        &[
            ColType::Fixed(ScalarKind::U64),
            ColType::Fixed(ScalarKind::U64),
        ],
        0,
    ));
    let set = EtsSet::with_shards(schema, 8);
    let total = 300u64;
    for k in 0..total {
        assert!(set.insert(RowPayload::InlineFixed([k, k * 3, 0, 0])));
    }
    set.safe_fixtable(true);
    let mut c1 = 0u64;
    let mut c2 = 0u64;
    let mut seen1 = std::collections::HashSet::new();
    let mut seen2 = std::collections::HashSet::new();
    let mut done1 = false;
    let mut done2 = false;
    // Interleave two independent cursors with different page sizes.
    while !done1 || !done2 {
        if !done1 {
            let p1 = set.select_page(&RowFilter::True, 7, c1);
            for r in p1.rows {
                let k = r.fixed_at(0);
                assert_eq!(r.fixed_at(1), k * 3);
                assert!(seen1.insert(k), "reader 1 saw duplicate key {k}");
            }
            match p1.continuation {
                Some(next) => c1 = next,
                None => done1 = true,
            }
        }
        if !done2 {
            let p2 = set.select_page(&RowFilter::True, 13, c2);
            for r in p2.rows {
                let k = r.fixed_at(0);
                assert_eq!(r.fixed_at(1), k * 3);
                assert!(seen2.insert(k), "reader 2 saw duplicate key {k}");
            }
            match p2.continuation {
                Some(next) => c2 = next,
                None => done2 = true,
            }
        }
    }
    set.safe_fixtable(false);
    assert_eq!(seen1.len(), total as usize);
    assert_eq!(seen2.len(), total as usize);
}
