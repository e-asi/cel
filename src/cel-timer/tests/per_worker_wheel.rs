//! T2.6b Per-Worker Timer Wheel correctness tests:
//! handle routing, actor migration, cross-core cancellation, earlier-deadline wakeup
//! while sleeping, cancel-vs-expiry concurrency, shutdown drain, and global capacity.

use cel_timer::sharded::{ShardedTimerId, ShardedTimerService};
use cel_timer::TimerError;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc, Arc, Barrier,
};
use std::thread;
use std::time::{Duration, Instant};

struct DropCounter(Arc<AtomicUsize>);
impl Drop for DropCounter {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
}

#[test]
fn actor_migration_and_cross_worker_cancel_route_exact_shard() {
    let mut svc = ShardedTimerService::start(4, 1024);
    let drops = Arc::new(AtomicUsize::new(0));
    let fired = Arc::new(AtomicBool::new(false));

    // Actor starts on worker 0 and schedules a far-future timer.
    let g = DropCounter(Arc::clone(&drops));
    let f = Arc::clone(&fired);
    let id = svc
        .schedule_on(0, Duration::from_secs(60), move || {
            let _g = g;
            f.store(true, Ordering::Release);
        })
        .unwrap();
    assert_eq!(id.worker, 0);

    // Actor migrates to another thread (simulating worker 3) and cancels the timer.
    let svc_ref = &svc;
    let cancelled = thread::scope(|s| {
        s.spawn(move || {
            let ok = svc_ref.cancel(id);
            let second = svc_ref.cancel(id);
            (ok, second)
        })
        .join()
        .unwrap()
    });
    assert_eq!(cancelled, (true, false));
    assert!(!fired.load(Ordering::Acquire));
    assert_eq!(drops.load(Ordering::Acquire), 1);
    assert_eq!(svc.pending(), 0);

    // Invalid shard index returns false safely.
    assert!(!svc.cancel(ShardedTimerId {
        worker: 99,
        handle: id.handle
    }));
    svc.shutdown();
}

#[test]
fn sleeping_worker_wakes_promptly_on_earlier_deadline_from_other_thread() {
    let mut svc = ShardedTimerService::start(4, 256);
    // Park all 4 shards on 60s far-future timers.
    let mut far_ids = Vec::new();
    for w in 0..4 {
        far_ids.push(
            svc.schedule_on(w, Duration::from_secs(60), || {
                panic!("far timer should be cancelled")
            })
            .unwrap(),
        );
    }
    thread::sleep(Duration::from_millis(15));

    // From another thread, insert a 5ms timer on each sleeping shard and verify prompt wakeup.
    let (tx, rx) = mpsc::channel();
    let submitted = Instant::now();
    for w in 0..4 {
        let tx = tx.clone();
        svc.schedule_on(w, Duration::from_millis(5), move || {
            tx.send((w, Instant::now())).unwrap();
        })
        .unwrap();
    }
    drop(tx);

    let mut seen = [false; 4];
    for _ in 0..4 {
        let (w, fired_at) = rx.recv_timeout(Duration::from_millis(500)).unwrap();
        assert!(fired_at >= submitted + Duration::from_millis(5));
        assert!(!seen[w]);
        seen[w] = true;
    }
    for id in far_ids {
        assert!(svc.cancel(id));
    }
    svc.shutdown();
}

#[test]
fn cross_core_cancel_vs_expiry_is_strictly_at_most_once() {
    let mut svc = ShardedTimerService::start(8, 4096);
    const TOTAL: usize = 512;
    let fired = Arc::new((0..TOTAL).map(|_| AtomicUsize::new(0)).collect::<Vec<_>>());
    let drops = Arc::new(AtomicUsize::new(0));

    let ids: Vec<ShardedTimerId> = (0..TOTAL)
        .map(|i| {
            let f = Arc::clone(&fired);
            let g = DropCounter(Arc::clone(&drops));
            svc.schedule_on(i % 8, Duration::from_millis((i % 6) as u64), move || {
                let _g = g;
                f[i].fetch_add(1, Ordering::AcqRel);
            })
            .unwrap()
        })
        .collect();

    // Cancel from 8 threads hitting foreign shards simultaneously.
    let barrier = Barrier::new(8);
    let cancelled: Vec<bool> = thread::scope(|s| {
        let svc_ref = &svc;
        let barrier_ref = &barrier;
        let handles: Vec<_> = (0..8)
            .map(|t| {
                let slice: Vec<ShardedTimerId> = ids
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| i % 8 == t)
                    .map(|(_, &id)| id)
                    .collect();
                s.spawn(move || {
                    barrier_ref.wait();
                    slice
                        .into_iter()
                        .map(|id| svc_ref.cancel(id))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let mut out = vec![false; TOTAL];
        for (t, h) in handles.into_iter().enumerate() {
            for (k, was_cancelled) in h.join().unwrap().into_iter().enumerate() {
                out[k * 8 + t] = was_cancelled;
            }
        }
        out
    });

    let deadline = Instant::now() + Duration::from_secs(2);
    while svc.pending() > 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    svc.shutdown();

    for (i, was_cancelled) in cancelled.into_iter().enumerate() {
        let c = fired[i].load(Ordering::Acquire);
        if was_cancelled {
            assert_eq!(c, 0, "cancelled timer {i} must not fire");
        } else {
            assert_eq!(c, 1, "uncancelled timer {i} must fire exactly once");
        }
    }
    assert_eq!(drops.load(Ordering::Acquire), TOTAL);
}

#[test]
fn global_capacity_is_enforced_and_reclaimed_across_shards_and_shutdown_drains() {
    const CAP: usize = 200;
    let mut svc = ShardedTimerService::start(4, CAP);
    let drops = Arc::new(AtomicUsize::new(0));
    let mut ids = Vec::new();

    // Fill all 200 slots across shards 0..3.
    for i in 0..CAP {
        let g = DropCounter(Arc::clone(&drops));
        let id = svc
            .schedule_on(i % 4, Duration::from_secs(60), move || {
                let _g = g;
            })
            .unwrap();
        ids.push(id);
    }
    // 201st must fail with Full on any shard.
    for w in 0..4 {
        assert_eq!(
            svc.schedule_on(w, Duration::from_secs(60), || {}),
            Err(TimerError::Full)
        );
    }

    // Cancel 50 timers on shard 1..3, then schedule 50 new timers exclusively on shard 0.
    let mut cancelled = 0;
    for id in ids.drain(..50) {
        assert!(svc.cancel(id));
        cancelled += 1;
    }
    assert_eq!(cancelled, 50);
    assert_eq!(drops.load(Ordering::Acquire), 50);

    for _ in 0..50 {
        let g = DropCounter(Arc::clone(&drops));
        svc.schedule_on(0, Duration::from_secs(60), move || {
            let _g = g;
        })
        .unwrap();
    }
    assert_eq!(
        svc.schedule_on(0, Duration::from_secs(60), || {}),
        Err(TimerError::Full)
    );

    // Shutdown must drain all remaining 200 timers and drop their captures.
    svc.shutdown();
    assert_eq!(drops.load(Ordering::Acquire), 250);
}

#[test]
fn same_shard_equal_deadline_tickets_fire_strictly_fifo() {
    use std::sync::Mutex;
    let order = Arc::new(Mutex::new(Vec::with_capacity(64)));
    let order_cb = Arc::clone(&order);
    let mut svc = ShardedTimerService::start_with_ticket_handler(4, 128, move |ticket| {
        order_cb.lock().unwrap().push(ticket);
    });
    let deadline = Instant::now() + Duration::from_millis(15);
    for id in 1..=64u64 {
        svc.schedule_ticket_at(2, deadline, id).unwrap();
    }
    let start = Instant::now();
    while order.lock().unwrap().len() < 64 {
        assert!(start.elapsed() < Duration::from_secs(5));
        thread::sleep(Duration::from_millis(2));
    }
    let observed = order.lock().unwrap().clone();
    let expected: Vec<u64> = (1..=64).collect();
    assert_eq!(observed, expected, "equal-deadline tickets on one shard must fire strictly FIFO");
    svc.shutdown();
}

#[test]
fn sharded_timer_long_horizon_survives_burst_reclaim_and_cancel() {
    use std::sync::atomic::AtomicUsize;
    let fired = Arc::new(AtomicUsize::new(0));
    let fired_cb = Arc::clone(&fired);
    let mut svc = ShardedTimerService::start_with_ticket_handler(2, 16_384, move |_ticket| {
        fired_cb.fetch_add(1, Ordering::Relaxed);
    });
    // Pin two 24h timers on shard 0 so the wheel never empties during burst drain.
    let long_at = Instant::now() + Duration::from_secs(24 * 3600);
    let h_long_1 = svc.schedule_ticket_at(0, long_at, 999_001).unwrap();
    // Burst 6,000 short timers on shard 0 (~24 chunks, well past 4096-slot reclaim threshold).
    let short_at = Instant::now() + Duration::from_millis(5);
    let mut burst_ids = Vec::with_capacity(6_000);
    for i in 1..=6_000u64 {
        burst_ids.push(svc.schedule_ticket_at(0, short_at, i).unwrap());
    }
    let h_long_2 = svc.schedule_ticket_at(0, long_at, 999_002).unwrap();

    // Wait for all 6,000 short timers to fire while both 24h timers remain live.
    let start = Instant::now();
    while fired.load(Ordering::Acquire) < 6_000 {
        assert!(start.elapsed() < Duration::from_secs(10), "burst timers stalled");
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(svc.pending(), 2);

    // Re-burst 2,000 timers to reuse reclaimed chunks, verify stale cancels return false.
    let short_at_2 = Instant::now() + Duration::from_millis(5);
    for i in 1..=2_000u64 {
        let _ = svc.schedule_ticket_at(0, short_at_2, 10_000 + i).unwrap();
    }
    for &stale in burst_ids.iter().step_by(97) {
        assert!(!svc.cancel(stale), "stale timer id must not cancel new or live timers");
    }
    let start2 = Instant::now();
    while fired.load(Ordering::Acquire) < 8_000 {
        assert!(start2.elapsed() < Duration::from_secs(10), "second burst stalled");
        thread::sleep(Duration::from_millis(2));
    }
    // Both original 24h timers must still be live and cancellable exactly once.
    assert!(svc.cancel(h_long_1));
    assert!(!svc.cancel(h_long_1));
    assert!(svc.cancel(h_long_2));
    assert!(!svc.cancel(h_long_2));
    assert_eq!(svc.pending(), 0);
    svc.shutdown();
}
