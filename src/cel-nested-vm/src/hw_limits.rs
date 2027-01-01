//! Deterministic scheduler-proportional runtime pool and staging capacities.
//!
//! Scales linearly and deterministically from the configured VM scheduler count
//! (`--workers` / `--schedulers` via `cel_memory::topology::scheduler_count()`),
//! with zero physical-memory probing and no premature `16,384` / `1,024` ceilings.
//! Every limit remains explicitly overridable via its `CEL_*` environment variable.

use std::sync::OnceLock;

use cel_memory::topology::{read_env_override, scheduler_count, MIB};

const ENV_UNBOUNDED_MAX: usize = usize::MAX / 2;

#[inline]
fn active_workers() -> usize {
    scheduler_count().max(1)
}

#[inline]
pub(crate) const fn compute_max_io_fibers(workers: usize) -> usize {
    let w = if workers == 0 { 1 } else { workers };
    let target = w.saturating_mul(512);
    if target < 2048 { 2048 } else { target }
}

#[inline]
pub(crate) const fn compute_max_proc_fibers_small_scale(workers: usize) -> usize {
    let w = if workers == 0 { 1 } else { workers };
    let target = w.saturating_mul(640);
    if target < 2560 { 2560 } else { target }
}

#[inline]
pub(crate) const fn compute_max_proc_fibers_mass_scale(workers: usize) -> usize {
    let w = if workers == 0 { 1 } else { workers };
    let target = w.saturating_mul(8);
    if target < 64 { 64 } else { target }
}

#[inline]
pub(crate) const fn compute_fiber_tls_pool_cap(workers: usize, max_io: usize) -> usize {
    let w = if workers == 0 { 1 } else { workers };
    let share = max_io / w;
    if share < 8 {
        8
    } else if share > 512 {
        512
    } else {
        share
    }
}

#[inline]
pub(crate) const fn compute_max_pooled_maps(workers: usize) -> usize {
    let w = if workers == 0 { 1 } else { workers };
    let target = w.saturating_mul(256);
    if target < 1024 {
        1024
    } else if target > 65_536 {
        65_536
    } else {
        target
    }
}

#[inline]
pub(crate) const fn compute_max_pooled_vecs(workers: usize) -> usize {
    let w = if workers == 0 { 1 } else { workers };
    let target = w.saturating_mul(1024);
    if target < 4096 {
        4096
    } else if target > 262_144 {
        262_144
    } else {
        target
    }
}

#[inline]
pub(crate) const fn compute_max_pooled_binaries(workers: usize) -> usize {
    let w = if workers == 0 { 1 } else { workers };
    let target = w.saturating_mul(2048);
    if target < 8192 {
        8192
    } else if target > 524_288 {
        524_288
    } else {
        target
    }
}

#[inline]
pub(crate) const fn compute_max_pooled_cells(workers: usize) -> usize {
    let w = if workers == 0 { 1 } else { workers };
    let target = w.saturating_mul(8192);
    if target < 32_768 {
        32_768
    } else if target > 2_097_152 {
        2_097_152
    } else {
        target
    }
}

#[inline]
pub(crate) const fn compute_flat_msg_pool_cap(workers: usize) -> usize {
    let w = if workers == 0 { 1 } else { workers };
    let target = w.saturating_mul(128);
    if target < 512 { 512 } else { target }
}

#[inline]
pub(crate) const fn compute_direct_ref_max_bytes(workers: usize) -> usize {
    let w = if workers == 0 { 1 } else { workers };
    let target = w.saturating_mul(32 * MIB);
    if target < 64 * MIB {
        64 * MIB
    } else if target > 512 * MIB {
        512 * MIB
    } else {
        target
    }
}

#[inline]
pub(crate) const fn compute_direct_ref_max_entries(workers: usize) -> usize {
    let w = if workers == 0 { 1 } else { workers };
    let target = w.saturating_mul(32_768);
    if target < 65_536 {
        65_536
    } else if target > 524_288 {
        524_288
    } else {
        target
    }
}

#[inline]
pub(crate) fn max_io_fibers() -> usize {
    static VALUE: OnceLock<usize> = OnceLock::new();
    *VALUE.get_or_init(|| {
        let default = compute_max_io_fibers(active_workers());
        read_env_override("CEL_MAX_IO_FIBERS", default, 64, ENV_UNBOUNDED_MAX)
    })
}

#[inline]
pub(crate) fn max_proc_fibers_small_scale() -> usize {
    static VALUE: OnceLock<usize> = OnceLock::new();
    *VALUE.get_or_init(|| {
        let default = compute_max_proc_fibers_small_scale(active_workers());
        read_env_override("CEL_MAX_PROC_FIBERS_SMALL", default, 64, ENV_UNBOUNDED_MAX)
    })
}

#[inline]
pub(crate) fn max_proc_fibers_mass_scale() -> usize {
    static VALUE: OnceLock<usize> = OnceLock::new();
    *VALUE.get_or_init(|| {
        let default = compute_max_proc_fibers_mass_scale(active_workers());
        read_env_override("CEL_MAX_PROC_FIBERS_MASS", default, 16, ENV_UNBOUNDED_MAX)
    })
}

#[inline]
pub(crate) fn fiber_tls_pool_cap() -> usize {
    static VALUE: OnceLock<usize> = OnceLock::new();
    *VALUE.get_or_init(|| {
        let default = compute_fiber_tls_pool_cap(active_workers(), max_io_fibers());
        read_env_override("CEL_FIBER_TLS_POOL_CAP", default, 4, 4096)
    })
}

#[inline]
pub(crate) fn max_pooled_maps() -> usize {
    static VALUE: OnceLock<usize> = OnceLock::new();
    *VALUE.get_or_init(|| {
        let default = compute_max_pooled_maps(active_workers());
        read_env_override("CEL_MAX_POOLED_MAPS", default, 64, ENV_UNBOUNDED_MAX)
    })
}

#[inline]
pub(crate) fn max_pooled_vecs() -> usize {
    static VALUE: OnceLock<usize> = OnceLock::new();
    *VALUE.get_or_init(|| {
        let default = compute_max_pooled_vecs(active_workers());
        read_env_override("CEL_MAX_POOLED_VECS", default, 256, ENV_UNBOUNDED_MAX)
    })
}

#[inline]
pub(crate) fn max_pooled_binaries() -> usize {
    static VALUE: OnceLock<usize> = OnceLock::new();
    *VALUE.get_or_init(|| {
        let default = compute_max_pooled_binaries(active_workers());
        read_env_override("CEL_MAX_POOLED_BINARIES", default, 512, ENV_UNBOUNDED_MAX)
    })
}

#[inline]
pub(crate) fn max_pooled_cells() -> usize {
    static VALUE: OnceLock<usize> = OnceLock::new();
    *VALUE.get_or_init(|| {
        let default = compute_max_pooled_cells(active_workers());
        read_env_override("CEL_MAX_POOLED_CELLS", default, 1024, ENV_UNBOUNDED_MAX)
    })
}

#[inline]
pub(crate) fn flat_msg_pool_cap() -> usize {
    static VALUE: OnceLock<usize> = OnceLock::new();
    *VALUE.get_or_init(|| {
        let default = compute_flat_msg_pool_cap(active_workers());
        read_env_override("CEL_FLAT_MSG_POOL_CAP", default, 64, ENV_UNBOUNDED_MAX)
    })
}

#[inline]
pub(crate) fn direct_ref_max_bytes() -> usize {
    static VALUE: OnceLock<usize> = OnceLock::new();
    *VALUE.get_or_init(|| {
        let default = compute_direct_ref_max_bytes(active_workers());
        read_env_override("CEL_DIRECT_REF_MAX_BYTES", default, MIB, ENV_UNBOUNDED_MAX)
    })
}

#[inline]
pub(crate) fn direct_ref_max_entries() -> usize {
    static VALUE: OnceLock<usize> = OnceLock::new();
    *VALUE.get_or_init(|| {
        let default = compute_direct_ref_max_entries(active_workers());
        read_env_override("CEL_DIRECT_REF_MAX_ENTRIES", default, 1024, ENV_UNBOUNDED_MAX)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scales_deterministically_from_configured_scheduler_workers() {
        assert_eq!(compute_max_io_fibers(1), 2048);
        assert_eq!(compute_max_io_fibers(4), 2048);
        assert_eq!(compute_max_io_fibers(128), 65_536);
        assert_eq!(compute_max_io_fibers(512), 262_144);

        assert_eq!(compute_max_proc_fibers_small_scale(4), 2560);
        assert_eq!(compute_max_proc_fibers_small_scale(128), 128 * 640);

        assert_eq!(compute_max_proc_fibers_mass_scale(4), 64);
        assert_eq!(compute_max_proc_fibers_mass_scale(128), 1024);
        assert_eq!(compute_max_proc_fibers_mass_scale(512), 4096);

        assert!(compute_max_pooled_maps(128) > compute_max_pooled_maps(4));
        assert!(compute_max_pooled_vecs(128) > compute_max_pooled_vecs(4));
        assert!(compute_max_pooled_binaries(128) > compute_max_pooled_binaries(4));
        assert!(compute_max_pooled_cells(128) > compute_max_pooled_cells(4));
        assert!(compute_flat_msg_pool_cap(128) > compute_flat_msg_pool_cap(4));

        assert_eq!(compute_direct_ref_max_bytes(1), 64 * MIB);
        assert_eq!(compute_direct_ref_max_bytes(16), 512 * MIB);
        assert_eq!(compute_direct_ref_max_entries(1), 65_536);
        assert_eq!(compute_direct_ref_max_entries(32), 524_288);
    }
}
