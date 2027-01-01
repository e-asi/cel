//! Scheduler-proportional limits for `cel-table` (ETS default shards & 9-bucket 1..=256 table reuse pools).
//!
//! Derived deterministically from `cel_memory::topology::scheduler_count()` (`--workers` / `--schedulers`)
//! with explicit `CEL_*` environment variable overrides and zero host physical-RAM probing.

use std::sync::OnceLock;

use cel_memory::topology::{read_env_override, scheduler_count};

pub(crate) const MAX_POOLED_SHARDS: usize = 256;
pub(crate) const POOL_BUCKETS: usize = 9; // 2^0 (1) ..= 2^8 (256)

#[inline]
pub(crate) fn compute_default_ets_shards(workers: usize) -> usize {
    // 1-4 workers -> 16, 5-8 -> 32, 9-16 -> 64, 17-32 -> 128, 33+ -> 256.
    // Capped at 256 per table so full-table scans and empty-table footprint stay bounded,
    // while all 9 power-of-two sizes (1..=256) are backed by O(1) reuse pools.
    workers
        .max(1)
        .saturating_mul(4)
        .clamp(16, MAX_POOLED_SHARDS)
        .next_power_of_two()
}

#[inline]
pub(crate) const fn compute_max_pooled_tables(workers: usize) -> usize {
    // Expressed in 32-shard table equivalents so larger shard buckets (64/128/256)
    // scale entry counts inversely to keep worst-case retained capacity uniform.
    let w = if workers == 0 { 1 } else { workers };
    let target = w.saturating_mul(16);
    if target < 64 {
        64
    } else if target > 4096 {
        4096
    } else {
        target
    }
}

#[inline]
pub(crate) fn default_ets_shards() -> usize {
    static VALUE: OnceLock<usize> = OnceLock::new();
    *VALUE.get_or_init(|| {
        let default = compute_default_ets_shards(scheduler_count());
        read_env_override("CEL_ETS_DEFAULT_SHARDS", default, 1, 1024).next_power_of_two()
    })
}

#[inline]
pub(crate) fn max_pooled_tables() -> usize {
    static VALUE: OnceLock<usize> = OnceLock::new();
    *VALUE.get_or_init(|| {
        let default = compute_max_pooled_tables(scheduler_count());
        read_env_override("CEL_MAX_POOLED_TABLES", default, 0, 65_536)
    })
}

#[inline]
pub(crate) const fn pool_bucket_index(shards: usize) -> Option<usize> {
    if shards > 0 && shards <= MAX_POOLED_SHARDS && shards.is_power_of_two() {
        Some(shards.trailing_zeros() as usize)
    } else {
        None
    }
}

/// Per-bucket capacity for `SnapshotTable` weighted by 32-shard equivalents.
#[inline]
pub(crate) fn max_pooled_for_bucket_with_base(shards: usize, base_32: usize) -> usize {
    if base_32 == 0 || shards == 0 {
        return 0;
    }
    let scaled = base_32.saturating_mul(32) / shards.max(32);
    scaled.clamp(1, base_32)
}

#[inline]
pub(crate) fn max_pooled_for_bucket(shards: usize) -> usize {
    max_pooled_for_bucket_with_base(shards, max_pooled_tables())
}

/// Per-bucket capacity for `BagTable` and `CacheTable` reuse pools.
#[inline]
pub(crate) fn max_aux_pooled_for_bucket(shards: usize) -> usize {
    let snap_cap = max_pooled_for_bucket(shards);
    if snap_cap == 0 {
        0
    } else {
        (snap_cap / 4).clamp(2, 64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ets_shards_and_9_bucket_weights_scale_deterministically_from_workers() {
        assert_eq!(compute_default_ets_shards(1), 16);
        assert_eq!(compute_default_ets_shards(4), 16);
        assert_eq!(compute_default_ets_shards(8), 32);
        assert_eq!(compute_default_ets_shards(16), 64);
        assert_eq!(compute_default_ets_shards(32), 128);
        assert_eq!(compute_default_ets_shards(64), 256);
        assert_eq!(compute_default_ets_shards(512), 256);
        for (b, s) in [1usize, 2, 4, 8, 16, 32, 64, 128, 256].into_iter().enumerate() {
            assert_eq!(pool_bucket_index(s), Some(b));
        }
        assert_eq!(pool_bucket_index(0), None);
        assert_eq!(pool_bucket_index(3), None);
        assert_eq!(pool_bucket_index(512), None);

        assert_eq!(max_pooled_for_bucket_with_base(16, 64), 64);
        assert_eq!(max_pooled_for_bucket_with_base(32, 64), 64);
        assert_eq!(max_pooled_for_bucket_with_base(64, 64), 32);
        assert_eq!(max_pooled_for_bucket_with_base(128, 64), 16);
        assert_eq!(max_pooled_for_bucket_with_base(256, 64), 8);

        assert_eq!(compute_max_pooled_tables(2), 64);
        assert_eq!(compute_max_pooled_tables(16), 256);
        assert_eq!(compute_max_pooled_tables(256), 4096);
    }
}
