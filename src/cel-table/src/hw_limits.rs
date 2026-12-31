//! Hardware-adaptive limits for `cel-table` (ETS default shards & snapshot table pool).
//!
//! Computed once at startup via `OnceLock` with cgroup-aware memory detection and
//! explicit `CEL_*` environment variable overrides.

use std::sync::OnceLock;

const MIB: usize = 1024 * 1024;
const DEFAULT_FALLBACK_MEMORY_BYTES: usize = 8 * 1024 * MIB;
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

fn hardware_profile() -> HardwareProfile {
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
pub(crate) fn compute_default_ets_shards(cores: usize) -> usize {
    // 1-4 cores -> 16, 5-8 -> 32, 9-16 -> 64, 17-32 -> 128, 33+ -> 256.
    // Capped at 256 so full-table scans and empty-table memory stay bounded.
    cores
        .max(1)
        .saturating_mul(4)
        .clamp(16, 256)
        .next_power_of_two()
}

#[inline]
pub(crate) fn compute_max_pooled_tables(hw: HardwareProfile) -> usize {
    let mem_mib = hw.memory_bytes / MIB;
    let ram_cap = (mem_mib / 4).clamp(32, 2048);
    let core_target = hw.cores.max(1).saturating_mul(16).clamp(64, 2048);
    core_target.min(ram_cap).clamp(32, 2048)
}

#[inline]
pub(crate) fn default_ets_shards() -> usize {
    static VALUE: OnceLock<usize> = OnceLock::new();
    *VALUE.get_or_init(|| {
        let default = compute_default_ets_shards(hardware_profile().cores);
        read_env_override("CEL_ETS_DEFAULT_SHARDS", default, 1, 1024).next_power_of_two()
    })
}

#[inline]
pub(crate) fn max_pooled_tables() -> usize {
    static VALUE: OnceLock<usize> = OnceLock::new();
    *VALUE.get_or_init(|| {
        let default = compute_max_pooled_tables(hardware_profile());
        read_env_override("CEL_MAX_POOLED_TABLES", default, 0, 8192)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ets_shards_scale_as_powers_of_two() {
        assert_eq!(compute_default_ets_shards(1), 16);
        assert_eq!(compute_default_ets_shards(4), 16);
        assert_eq!(compute_default_ets_shards(8), 32);
        assert_eq!(compute_default_ets_shards(16), 64);
        assert_eq!(compute_default_ets_shards(32), 128);
        assert_eq!(compute_default_ets_shards(64), 256);
        assert_eq!(compute_default_ets_shards(256), 256);
        for cores in [1, 2, 3, 5, 12, 24, 48, 96, 128] {
            let s = compute_default_ets_shards(cores);
            assert!(s.is_power_of_two());
            assert!((16..=256).contains(&s));
        }
    }

    #[test]
    fn snapshot_pool_scales_across_profiles() {
        let tiny = HardwareProfile {
            cores: 2,
            memory_bytes: 128 * MIB,
        };
        let dev = HardwareProfile {
            cores: 16,
            memory_bytes: 16 * 1024 * MIB,
        };
        let big = HardwareProfile {
            cores: 128,
            memory_bytes: 256 * 1024 * MIB,
        };
        assert_eq!(compute_max_pooled_tables(tiny), 32);
        assert_eq!(compute_max_pooled_tables(dev), 256);
        assert_eq!(compute_max_pooled_tables(big), 2048);
    }

    #[test]
    fn parses_meminfo_and_cgroup_limits() {
        assert_eq!(
            parse_meminfo_str("MemTotal:       16777216 kB\n"),
            Some(16 * 1024 * 1024 * 1024)
        );
        assert_eq!(parse_cgroup_limit_str("max\n"), None);
        assert_eq!(parse_cgroup_limit_str("9223372036854771712\n"), None);
        assert_eq!(parse_cgroup_limit_str("536870912\n"), Some(536_870_912));
    }
}
