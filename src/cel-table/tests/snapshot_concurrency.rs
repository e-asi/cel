use cel_table::snapshots::{Condition, SnapshotTable};
use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread;

#[test]
fn snapshot_dense_shard_concurrent_pagination_and_shrink() {
    // Use 4 shards so individual shards easily exceed 8192 entries and then shrink below 256,
    // exercising DenseShardMap::insert_new, remove (swap_remove index repair), shrink_if_sparse,
    // and O(1) slice_from(offset) pagination concurrently.
    let table = Arc::new(SnapshotTable::new(4, 100_000, 64 * 1024 * 1024));

    // Phase 1: pre-populate 36,000 rows (~9,000 per shard -> capacity >= 8192).
    for i in 0..36_000u32 {
        let key = format!("k-{i:06}");
        let val = i.to_le_bytes();
        assert!(table
            .put_bytes(Cow::Borrowed(key.as_bytes()), &val, Condition::Any)
            .expect("initial put"));
    }
    assert_eq!(table.len(), 36_000);

    // Phase 2: concurrent writers (delete most rows to trigger shrink_if_sparse, then re-insert)
    // alongside concurrent paginators calling scan() and preview() with varied page sizes.
    let stop = Arc::new(AtomicBool::new(false));
    let mut readers = Vec::new();
    for tid in 0..4usize {
        let t = Arc::clone(&table);
        let s = Arc::clone(&stop);
        readers.push(thread::spawn(move || {
            let page_size = 17 + tid * 31;
            let mut pages_read = 0usize;
            while !s.load(Ordering::Relaxed) {
                let mut cursor = 0u64;
                let mut steps = 0usize;
                loop {
                    let (next, rows) = t
                        .scan(cursor, page_size, 1024 * 1024)
                        .expect("concurrent scan must not fail");
                    assert!(rows.len() <= page_size);
                    for (k, row) in &rows {
                        assert!(!k.is_empty());
                        assert_eq!(row.bytes.len(), 4);
                    }
                    pages_read += 1;
                    steps += 1;
                    if next == 0 || steps > 200 {
                        break;
                    }
                    cursor = next;
                }
                let _ = t.preview(0, 32);
            }
            assert!(pages_read > 0);
        }));
    }

    let mut writers = Vec::new();
    for wid in 0..4u32 {
        let t = Arc::clone(&table);
        writers.push(thread::spawn(move || {
            // Delete 99% of keys owned by this worker to push shard lengths <= 256 (triggers shrink).
            for i in (wid..36_000u32).step_by(4) {
                if i % 100 != 0 {
                    let key = format!("k-{i:06}");
                    t.remove(key.as_bytes(), None);
                }
            }
            // Overwrite surviving keys and insert a fresh disjoint set.
            for i in (wid..36_000u32).step_by(4) {
                if i % 100 == 0 {
                    let key = format!("k-{i:06}");
                    let val = (i + 1).to_le_bytes();
                    t.put_bytes(Cow::Borrowed(key.as_bytes()), &val, Condition::Any)
                        .expect("overwrite put");
                }
            }
            for j in 0..250u32 {
                let key = format!("new-{wid}-{j:04}");
                let val = (j ^ wid).to_le_bytes();
                t.put_bytes(Cow::Borrowed(key.as_bytes()), &val, Condition::Any)
                    .expect("new put");
            }
        }));
    }

    for w in writers {
        w.join().expect("writer thread");
    }
    stop.store(true, Ordering::Relaxed);
    for r in readers {
        r.join().expect("reader thread");
    }

    // Phase 3: after quiescence, full cursor pagination must visit every surviving row exactly once.
    // Surviving: 360 original keys (i % 100 == 0) + 4 * 250 new keys = 1360 rows.
    assert_eq!(table.len(), 1360);
    let mut seen: HashSet<Vec<u8>> = HashSet::with_capacity(1360);
    let mut cursor = 0u64;
    loop {
        let (next, rows) = table.scan(cursor, 29, 1024 * 1024).expect("final scan");
        for (k, row) in rows {
            assert!(
                seen.insert(k.to_vec()),
                "duplicate key during quiescent pagination: {:?}",
                String::from_utf8_lossy(&k)
            );
            let fetched = table.get(&k).expect("key returned by scan must exist in get()");
            assert_eq!(fetched.version, row.version);
            assert_eq!(fetched.bytes.as_slice(), row.bytes.as_slice());
        }
        if next == 0 {
            break;
        }
        cursor = next;
    }
    assert_eq!(seen.len(), 1360);
}
