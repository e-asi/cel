//! Active VM scheduler concurrency tracking (`--workers` / `--schedulers`) and
//! deterministic worker-proportional sharding & cache helpers.
//!
//! All runtime shard counts, reactor pools, and cache capacities derive
//! deterministically from the configured VM scheduler count (`scheduler_count()`,
//! wired from `--workers` / `--schedulers` and defaulting to `available_parallelism()`),
//! with zero host physical-RAM probing or memory-division heuristics.

use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;

pub const MIB: usize = 1024 * 1024;
/// Production 512 KiB stack size for auxiliary I/O, DNS, H3, and reclamation OS threads
/// (16x smaller than Linux's 8 MiB pthread default; unoptimized debug builds use 2 MiB).
pub const AUX_STACK_BUDGET_BYTES: usize = 512 * 1024;
#[cfg(not(debug_assertions))]
pub const AUX_THREAD_STACK_BYTES: usize = AUX_STACK_BUDGET_BYTES;
#[cfg(debug_assertions)]
pub const AUX_THREAD_STACK_BYTES: usize = 2 * 1024 * 1024;

thread_local! {
    static TLS_SCHEDULER_WORKERS: Cell<usize> = const { Cell::new(0) };
}

static GLOBAL_SCHEDULER_WORKERS: AtomicUsize = AtomicUsize::new(0);

pub struct SchedulerCountGuard {
    prev: usize,
}

impl Drop for SchedulerCountGuard {
    fn drop(&mut self) {
        let _ = TLS_SCHEDULER_WORKERS.try_with(|c| c.set(self.prev));
    }
}

#[inline]
pub fn enter_scheduler_count(workers: usize) -> SchedulerCountGuard {
    let w = workers.max(1);
    GLOBAL_SCHEDULER_WORKERS.store(w, Ordering::Relaxed);
    let prev = TLS_SCHEDULER_WORKERS
        .try_with(|c| {
            let old = c.get();
            c.set(w);
            old
        })
        .unwrap_or(0);
    SchedulerCountGuard { prev }
}

#[inline]
pub fn set_worker_scheduler_count(workers: usize) {
    let w = workers.max(1);
    if GLOBAL_SCHEDULER_WORKERS.load(Ordering::Relaxed) != w {
        GLOBAL_SCHEDULER_WORKERS.store(w, Ordering::Relaxed);
    }
    let _ = TLS_SCHEDULER_WORKERS.try_with(|c| {
        if c.get() != w {
            c.set(w);
        }
    });
}

#[inline]
pub fn host_cores() -> usize {
    static CORES: OnceLock<usize> = OnceLock::new();
    *CORES.get_or_init(|| {
        std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1)
            .max(1)
    })
}

/// Returns the active VM scheduler worker count configured via `--workers` / `--schedulers`
/// (falling back to `host_cores()` only before a VM initializes).
#[inline]
pub fn scheduler_count() -> usize {
    let tls = TLS_SCHEDULER_WORKERS.try_with(|c| c.get()).unwrap_or(0);
    if tls > 0 {
        return tls;
    }
    let global = GLOBAL_SCHEDULER_WORKERS.load(Ordering::Relaxed);
    if global > 0 {
        return global;
    }
    host_cores()
}

#[inline]
pub fn read_env_override(name: &str, default: usize, min: usize, max: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .map_or(default, |v| v.clamp(min, max.max(min)))
}

#[inline]
pub const fn prev_or_eq_power_of_two(n: usize) -> usize {
    if n <= 1 {
        1
    } else {
        1usize << (usize::BITS - 1 - n.leading_zeros())
    }
}

/// Computes a deterministic power-of-two shard count purely from active VM `workers`
/// (`(workers * mult).max(min_shards).next_power_of_two()`), with no artificial upper ceiling
/// and no physical-memory probing.
#[inline]
pub const fn shards_for_workers(workers: usize, mult: usize, min_shards: usize) -> usize {
    let floor_in = if min_shards == 0 { 1 } else { min_shards };
    let floor = floor_in.next_power_of_two();
    let w = if workers == 0 { 1 } else { workers };
    let m = if mult == 0 { 1 } else { mult };
    let raw = w.saturating_mul(m);
    if raw <= floor {
        floor
    } else {
        raw.next_power_of_two()
    }
}

/// Divides a global cache entry cap across active VM `workers` (`(global_cap / workers).clamp(min_floor, max_cap)`).
#[inline]
pub const fn per_thread_tls_cap(
    global_cap: usize,
    workers: usize,
    min_floor: usize,
    max_cap: usize,
) -> usize {
    let w = if workers == 0 { 1 } else { workers };
    let floor = if min_floor == 0 { 1 } else { min_floor };
    let ceil = if max_cap < floor { floor } else { max_cap };
    let share = global_cap / w;
    if share < floor {
        floor
    } else if share > ceil {
        ceil
    } else {
        share
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shards_and_tls_caps_scale_deterministically_from_workers() {
        assert_eq!(shards_for_workers(1, 2, 8), 8);
        assert_eq!(shards_for_workers(2, 2, 8), 8);
        assert_eq!(shards_for_workers(8, 4, 16), 32);
        assert_eq!(shards_for_workers(64, 4, 16), 256);
        assert_eq!(shards_for_workers(512, 4, 16), 2048);

        assert_eq!(per_thread_tls_cap(16_384, 2, 64, 4096), 4096);
        assert_eq!(per_thread_tls_cap(16_384, 8, 64, 4096), 2048);
        assert_eq!(per_thread_tls_cap(16_384, 128, 64, 4096), 128);
        assert_eq!(per_thread_tls_cap(16_384, 512, 64, 4096), 64);

        {
            let _g = enter_scheduler_count(32);
            assert_eq!(scheduler_count(), 32);
        }
    }
}
