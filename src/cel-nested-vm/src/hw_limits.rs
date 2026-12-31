//! Hardware-adaptive runtime resource limits (CPU & container/host memory aware).
//!
//! Computes sensible defaults once at startup via `OnceLock` so hot paths incur
//! zero syscalls or allocations, while automatically scaling up on multi-core /
//! high-memory servers and shrinking safely inside constrained containers.
//! Every limit can also be overridden explicitly via its `CEL_*` environment variable.

use std::sync::OnceLock;

const MIB: usize = 1024 * 1024;
const DEFAULT_FALLBACK_MEMORY_BYTES: usize = 8 * 1024 * MIB;
/// Kernel/cgroup sentinel values above 1 PiB indicate "unlimited".
const UNLIMITED_MEM_SENTINEL: u64 = 1u64 << 50;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HardwareProfile {
    pub(crate) cores: usize,
    pub(crate) memory_bytes: usize,
}

impl HardwareProfile {
    fn detect() -> Self {
        let cores = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(4)
            .max(1);
        let memory_bytes = detect_effective_memory_bytes().unwrap_or(DEFAULT_FALLBACK_MEMORY_BYTES);
        Self {
            cores,
            memory_bytes,
        }
    }
}

pub(crate) fn hardware_profile() -> HardwareProfile {
    static PROFILE: OnceLock<HardwareProfile> = OnceLock::new();
    *PROFILE.get_or_init(HardwareProfile::detect)
}

#[cfg(target_os = "linux")]
fn detect_effective_memory_bytes() -> Option<usize> {
    let mut best: Option<u64> = parse_proc_meminfo_total_bytes();
    for cgroup_limit in [
        parse_cgroup_bytes("/sys/fs/cgroup/memory.max"),
        parse_cgroup_bytes("/sys/fs/cgroup/memory/memory.limit_in_bytes"),
    ]
    .into_iter()
    .flatten()
    {
        best = Some(best.map_or(cgroup_limit, |cur| cur.min(cgroup_limit)));
    }
    best.and_then(|b| usize::try_from(b).ok()).filter(|&b| b > 0)
}

#[cfg(not(target_os = "linux"))]
fn detect_effective_memory_bytes() -> Option<usize> {
    None
}

#[cfg(target_os = "linux")]
fn parse_proc_meminfo_total_bytes() -> Option<u64> {
    let raw = std::fs::read_to_string("/proc/meminfo").ok()?;
    parse_meminfo_str(&raw)
}

#[cfg(any(target_os = "linux", test))]
fn parse_meminfo_str(raw: &str) -> Option<u64> {
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            let kb = rest.split_whitespace().next()?.parse::<u64>().ok()?;
            return kb.checked_mul(1024);
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn parse_cgroup_bytes(path: &str) -> Option<u64> {
    let raw = std::fs::read_to_string(path).ok()?;
    parse_cgroup_limit_str(&raw)
}

#[cfg(any(target_os = "linux", test))]
fn parse_cgroup_limit_str(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("max") {
        return None;
    }
    let val = trimmed.parse::<u64>().ok()?;
    if val == 0 || val >= UNLIMITED_MEM_SENTINEL {
        return None;
    }
    Some(val)
}

fn read_env_override(name: &str, default: usize, min: usize, max: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .map_or(default, |v| v.clamp(min, max))
}

#[inline]
pub(crate) fn compute_max_io_fibers(hw: HardwareProfile) -> usize {
    // Keep worst-case committed I/O fiber working set (~16 KiB/fiber) within ~2% of RAM.
    let ram_cap = (hw.memory_bytes / 50) / (16 * 1024);
    let core_target = hw.cores.saturating_mul(512).clamp(2048, 16_384);
    core_target.min(ram_cap.max(256)).clamp(256, 65_536)
}

#[inline]
pub(crate) fn compute_max_proc_fibers_small_scale(hw: HardwareProfile) -> usize {
    // Keep worst-case committed small-scale proc fiber working set within ~2.5% of RAM.
    let ram_cap = (hw.memory_bytes / 40) / (16 * 1024);
    let core_target = hw.cores.saturating_mul(640).clamp(2560, 16_384);
    core_target.min(ram_cap.max(256)).clamp(256, 32_768)
}

#[inline]
pub(crate) fn compute_max_proc_fibers_mass_scale(hw: HardwareProfile) -> usize {
    // Ensure high-core servers (>= 64 cores) never starve workers while small boxes stay at 64.
    let io_quarter = (compute_max_io_fibers(hw) / 4).max(32);
    hw.cores.saturating_mul(8).clamp(64, 1024).min(io_quarter)
}

#[inline]
pub(crate) fn compute_fiber_tls_pool_cap(hw: HardwareProfile, max_io: usize) -> usize {
    // Bound total TLS-cached fiber stacks across all worker threads proportionally to `max_io`.
    (max_io / hw.cores.max(1)).clamp(32, 512)
}

#[inline]
pub(crate) fn compute_max_pooled_maps(hw: HardwareProfile) -> usize {
    let mem_mib = hw.memory_bytes / MIB;
    (mem_mib / 16).clamp(512, 8192)
}

#[inline]
pub(crate) fn compute_max_pooled_vecs(hw: HardwareProfile) -> usize {
    let mem_mib = hw.memory_bytes / MIB;
    (mem_mib / 4).clamp(2048, 32_768)
}

#[inline]
pub(crate) fn compute_max_pooled_binaries(hw: HardwareProfile) -> usize {
    let mem_mib = hw.memory_bytes / MIB;
    mem_mib.clamp(4096, 65_536)
}

#[inline]
pub(crate) fn compute_max_pooled_cells(hw: HardwareProfile) -> usize {
    let mem_mib = hw.memory_bytes / MIB;
    mem_mib.saturating_mul(4).clamp(16_384, 262_144)
}

#[inline]
pub(crate) fn compute_flat_msg_pool_cap(hw: HardwareProfile) -> usize {
    let mem_mib = hw.memory_bytes / MIB;
    let ram_cap = (mem_mib / 2).clamp(128, 4096);
    hw.cores.saturating_mul(128).clamp(512, 4096).min(ram_cap)
}

#[inline]
pub(crate) fn max_io_fibers() -> usize {
    static VALUE: OnceLock<usize> = OnceLock::new();
    *VALUE.get_or_init(|| {
        let default = compute_max_io_fibers(hardware_profile());
        read_env_override("CEL_MAX_IO_FIBERS", default, 256, 65_536)
    })
}

#[inline]
pub(crate) fn max_proc_fibers_small_scale() -> usize {
    static VALUE: OnceLock<usize> = OnceLock::new();
    *VALUE.get_or_init(|| {
        let default = compute_max_proc_fibers_small_scale(hardware_profile());
        read_env_override("CEL_MAX_PROC_FIBERS_SMALL", default, 256, 32_768)
    })
}

#[inline]
pub(crate) fn max_proc_fibers_mass_scale() -> usize {
    static VALUE: OnceLock<usize> = OnceLock::new();
    *VALUE.get_or_init(|| {
        let default = compute_max_proc_fibers_mass_scale(hardware_profile());
        read_env_override("CEL_MAX_PROC_FIBERS_MASS", default, 32, 2048)
    })
}

#[inline]
pub(crate) fn fiber_tls_pool_cap() -> usize {
    static VALUE: OnceLock<usize> = OnceLock::new();
    *VALUE.get_or_init(|| {
        let default = compute_fiber_tls_pool_cap(hardware_profile(), max_io_fibers());
        read_env_override("CEL_FIBER_TLS_POOL_CAP", default, 16, 512)
    })
}

#[inline]
pub(crate) fn max_pooled_maps() -> usize {
    static VALUE: OnceLock<usize> = OnceLock::new();
    *VALUE.get_or_init(|| {
        let default = compute_max_pooled_maps(hardware_profile());
        read_env_override("CEL_MAX_POOLED_MAPS", default, 64, 16_384)
    })
}

#[inline]
pub(crate) fn max_pooled_vecs() -> usize {
    static VALUE: OnceLock<usize> = OnceLock::new();
    *VALUE.get_or_init(|| {
        let default = compute_max_pooled_vecs(hardware_profile());
        read_env_override("CEL_MAX_POOLED_VECS", default, 1024, 65_536)
    })
}

#[inline]
pub(crate) fn max_pooled_binaries() -> usize {
    static VALUE: OnceLock<usize> = OnceLock::new();
    *VALUE.get_or_init(|| {
        let default = compute_max_pooled_binaries(hardware_profile());
        read_env_override("CEL_MAX_POOLED_BINARIES", default, 2048, 131_072)
    })
}

#[inline]
pub(crate) fn max_pooled_cells() -> usize {
    static VALUE: OnceLock<usize> = OnceLock::new();
    *VALUE.get_or_init(|| {
        let default = compute_max_pooled_cells(hardware_profile());
        read_env_override("CEL_MAX_POOLED_CELLS", default, 8192, 524_288)
    })
}

#[inline]
pub(crate) fn compute_direct_ref_max_bytes(hw: HardwareProfile) -> usize {
    // Keep one actor's buffered direct-call replies within ~1/32 of effective RAM
    // (16 MiB in tiny containers, 64 MiB at 2 GiB, up to 512 MiB on large servers).
    (hw.memory_bytes / 32).clamp(16 * MIB, 512 * MIB)
}

#[inline]
pub(crate) fn compute_direct_ref_max_entries(hw: HardwareProfile) -> usize {
    let mem_mib = hw.memory_bytes / MIB;
    mem_mib.saturating_mul(32).clamp(16_384, 524_288)
}

#[inline]
pub(crate) fn flat_msg_pool_cap() -> usize {
    static VALUE: OnceLock<usize> = OnceLock::new();
    *VALUE.get_or_init(|| {
        let default = compute_flat_msg_pool_cap(hardware_profile());
        read_env_override("CEL_FLAT_MSG_POOL_CAP", default, 128, 8192)
    })
}

#[inline]
pub(crate) fn direct_ref_max_bytes() -> usize {
    static VALUE: OnceLock<usize> = OnceLock::new();
    *VALUE.get_or_init(|| {
        let default = compute_direct_ref_max_bytes(hardware_profile());
        read_env_override("CEL_DIRECT_REF_MAX_BYTES", default, MIB, 2048 * MIB)
    })
}

#[inline]
pub(crate) fn direct_ref_max_entries() -> usize {
    static VALUE: OnceLock<usize> = OnceLock::new();
    *VALUE.get_or_init(|| {
        let default = compute_direct_ref_max_entries(hardware_profile());
        read_env_override("CEL_DIRECT_REF_MAX_ENTRIES", default, 1024, 2_097_152)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scales_across_container_devbox_and_server_profiles() {
        let tiny = HardwareProfile {
            cores: 1,
            memory_bytes: 256 * MIB,
        };
        let dev = HardwareProfile {
            cores: 4,
            memory_bytes: 16 * 1024 * MIB,
        };
        let server = HardwareProfile {
            cores: 128,
            memory_bytes: 256 * 1024 * MIB,
        };

        assert!(compute_max_io_fibers(tiny) < compute_max_io_fibers(dev));
        assert_eq!(compute_max_io_fibers(dev), 2048);
        assert_eq!(compute_max_io_fibers(server), 16_384);

        assert!(compute_max_proc_fibers_small_scale(tiny) < 1024);
        assert_eq!(compute_max_proc_fibers_small_scale(dev), 2560);
        assert_eq!(compute_max_proc_fibers_small_scale(server), 16_384);

        assert_eq!(compute_max_proc_fibers_mass_scale(dev), 64);
        // 128-core server must get at least 1 fiber per core (was starved at 64).
        assert!(compute_max_proc_fibers_mass_scale(server) >= server.cores);

        // Per-thread TLS stack cache shrinks on high-core hosts so total cached stacks stay bounded.
        assert!(
            compute_fiber_tls_pool_cap(server, compute_max_io_fibers(server))
                < compute_fiber_tls_pool_cap(dev, compute_max_io_fibers(dev))
        );

        assert!(compute_max_pooled_maps(dev) >= 1024);
        assert!(compute_max_pooled_maps(server) > compute_max_pooled_maps(dev));
        assert!(compute_max_pooled_vecs(server) > compute_max_pooled_vecs(dev));
        assert!(compute_max_pooled_binaries(server) > compute_max_pooled_binaries(dev));
        assert!(compute_max_pooled_cells(server) > compute_max_pooled_cells(dev));
        assert!(compute_flat_msg_pool_cap(server) > compute_flat_msg_pool_cap(dev));

        assert_eq!(compute_direct_ref_max_bytes(tiny), 16 * MIB);
        assert_eq!(compute_direct_ref_max_bytes(dev), 512 * MIB);
        assert_eq!(compute_direct_ref_max_bytes(server), 512 * MIB);
        assert_eq!(compute_direct_ref_max_entries(tiny), 16_384);
        assert_eq!(compute_direct_ref_max_entries(dev), 524_288);
        assert_eq!(compute_direct_ref_max_entries(server), 524_288);
    }

    #[test]
    fn parses_meminfo_and_cgroup_sentinels() {
        let meminfo = "MemTotal:       16393216 kB\nMemFree:        10000000 kB\n";
        assert_eq!(parse_meminfo_str(meminfo), Some(16_393_216 * 1024));
        assert_eq!(parse_cgroup_limit_str("max\n"), None);
        assert_eq!(parse_cgroup_limit_str("9223372036854771712\n"), None);
        assert_eq!(parse_cgroup_limit_str("536870912\n"), Some(536_870_912));
    }
}
