//! Bounded linear-time regex engine aligned with Erlang `re`.
//!
//! Backed by `regex::Regex` with strict pattern/size/DFA/nesting limits (guaranteed
//! linear-time O(N * M), immune to catastrophic backtracking / ReDoS) and a bounded
//! thread-local + dynamically-sharded O(1) compiled-program cache.
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{OnceLock, RwLock};
use crate::const_table::FastBuildHasher;
use crate::sum_layout::Value;

type Result<T> = std::result::Result<T, String>;

const MAX_PATTERN_BYTES: usize = 4096;
const MIN_SHARDS: usize = 16;
const MAX_SHARDS: usize = 64;
const MIN_SHARD_CAP: usize = 64;
const MIN_SHARD_BYTE_BUDGET: usize = 256 * 1024;
const MIB: usize = 1024 * 1024;
const DEFAULT_FALLBACK_MEMORY_BYTES: usize = 8 * 1024 * MIB;
const UNLIMITED_MEM_SENTINEL: u64 = 1u64 << 50;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RegexCacheLimits {
    global_cap: usize,
    global_byte_budget: usize,
    tls_cap: usize,
}

#[cfg(target_os = "linux")]
fn detect_effective_memory_bytes() -> Option<usize> {
    let mut best: Option<u64> = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|raw| parse_meminfo_str(&raw));
    for path in [
        "/sys/fs/cgroup/memory.max",
        "/sys/fs/cgroup/memory/memory.limit_in_bytes",
    ] {
        if let Some(limit) = std::fs::read_to_string(path)
            .ok()
            .and_then(|raw| parse_cgroup_limit_str(&raw))
        {
            best = Some(best.map_or(limit, |cur| cur.min(limit)));
        }
    }
    best.and_then(|b| usize::try_from(b).ok()).filter(|&b| b > 0)
}

#[cfg(not(target_os = "linux"))]
fn detect_effective_memory_bytes() -> Option<usize> {
    None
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

fn compute_regex_cache_limits(memory_bytes: usize) -> RegexCacheLimits {
    // Target ~1/256 of effective RAM (8 MiB ..= 128 MiB) for the shared compiled cache.
    // Keep per-thread TLS cap strictly bounded (1024 ..= 4096) so high-core hosts do not
    // multiply TLS regex memory linearly with thread count.
    let global_byte_budget = (memory_bytes / 256).clamp(8 * MIB, 128 * MIB);
    let global_cap = (global_byte_budget / 4096).clamp(2048, 32_768);
    let tls_cap = (global_cap / 2).clamp(1024, 4096);
    RegexCacheLimits {
        global_cap,
        global_byte_budget,
        tls_cap,
    }
}

#[inline]
fn regex_cache_limits() -> RegexCacheLimits {
    static LIMITS: OnceLock<RegexCacheLimits> = OnceLock::new();
    *LIMITS.get_or_init(|| {
        let mem = detect_effective_memory_bytes().unwrap_or(DEFAULT_FALLBACK_MEMORY_BYTES);
        let base = compute_regex_cache_limits(mem);
        RegexCacheLimits {
            global_byte_budget: read_env_override(
                "CEL_REGEX_CACHE_BYTES",
                base.global_byte_budget,
                MIB,
                512 * MIB,
            ),
            global_cap: read_env_override(
                "CEL_REGEX_CACHE_CAP",
                base.global_cap,
                256,
                131_072,
            ),
            tls_cap: read_env_override(
                "CEL_REGEX_TLS_CACHE_CAP",
                base.tls_cap,
                128,
                16_384,
            ),
        }
    })
}

struct CacheEntry {
    key: String,
    regex: regex::Regex,
    cost: usize,
    referenced: AtomicBool,
}

/// Bounded O(1)-lookup Clock (second-chance) cache.
/// Hits only perform a hash lookup and set a single `referenced` byte—no shifting or scanning.
struct ClockCache {
    entries: Vec<CacheEntry>,
    index: HashMap<String, usize, FastBuildHasher>,
    hand: usize,
    cap: usize,
    used_bytes: usize,
    byte_budget: usize,
}

impl ClockCache {
    fn new(cap: usize, byte_budget: usize) -> Self {
        Self {
            entries: Vec::new(),
            index: HashMap::with_hasher(FastBuildHasher::default()),
            hand: 0,
            cap: cap.max(1),
            used_bytes: 0,
            byte_budget: byte_budget.max(1),
        }
    }

    #[inline]
    fn get_with<R>(&self, pattern: &str, f: impl FnOnce(&regex::Regex) -> R) -> Option<R> {
        let idx = *self.index.get(pattern)?;
        let entry = &self.entries[idx];
        if !entry.referenced.load(Ordering::Relaxed) {
            entry.referenced.store(true, Ordering::Relaxed);
        }
        Some(f(&entry.regex))
    }

    #[inline]
    fn get_cloned(&self, pattern: &str) -> Option<regex::Regex> {
        self.get_with(pattern, |re| re.clone())
    }

    #[inline]
    fn needs_eviction(&self, cost: usize) -> bool {
        self.entries.len() >= self.cap
            || (!self.entries.is_empty() && self.used_bytes.saturating_add(cost) > self.byte_budget)
    }

    fn evict_one(&mut self) {
        if self.entries.is_empty() {
            return;
        }
        loop {
            if self.hand >= self.entries.len() {
                self.hand = 0;
            }
            if self.entries[self.hand].referenced.swap(false, Ordering::Relaxed) {
                self.hand += 1;
                continue;
            }
            let evicted_idx = self.hand;
            let last_idx = self.entries.len() - 1;
            let evicted = self.entries.swap_remove(evicted_idx);
            self.index.remove(evicted.key.as_str());
            self.used_bytes = self.used_bytes.saturating_sub(evicted.cost);
            if evicted_idx < last_idx {
                let moved_key = self.entries[evicted_idx].key.as_str();
                if let Some(slot) = self.index.get_mut(moved_key) {
                    *slot = evicted_idx;
                }
            } else {
                self.hand = 0;
            }
            return;
        }
    }

    fn insert(&mut self, pattern: &str, regex: regex::Regex, cost: usize) {
        if let Some(&idx) = self.index.get(pattern) {
            self.entries[idx].referenced.store(true, Ordering::Relaxed);
            return;
        }
        while self.needs_eviction(cost) {
            self.evict_one();
        }
        let idx = self.entries.len();
        let key = pattern.to_owned();
        self.index.insert(key.clone(), idx);
        self.entries.push(CacheEntry {
            key,
            regex,
            cost,
            referenced: AtomicBool::new(true),
        });
        self.used_bytes = self.used_bytes.saturating_add(cost);
    }
}

struct GlobalCache {
    shards: Box<[RwLock<ClockCache>]>,
    mask: usize,
}

impl GlobalCache {
    fn new() -> Self {
        let cpus = std::thread::available_parallelism().map_or(4, |n| n.get());
        let num_shards = cpus.saturating_mul(4).next_power_of_two().clamp(MIN_SHARDS, MAX_SHARDS);
        let limits = regex_cache_limits();
        let shard_cap = (limits.global_cap / num_shards).max(MIN_SHARD_CAP);
        let shard_bytes = (limits.global_byte_budget / num_shards).max(MIN_SHARD_BYTE_BUDGET);
        let shards = (0..num_shards)
            .map(|_| RwLock::new(ClockCache::new(shard_cap, shard_bytes)))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            shards,
            mask: num_shards - 1,
        }
    }

    #[inline]
    fn shard_for(&self, pattern: &str) -> &RwLock<ClockCache> {
        let mut h: u64 = 0xcbf29ce484222325;
        for &b in pattern.as_bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        &self.shards[(h as usize) & self.mask]
    }
}

#[inline]
fn global_cache() -> &'static GlobalCache {
    static GLOBAL_CACHE: OnceLock<GlobalCache> = OnceLock::new();
    GLOBAL_CACHE.get_or_init(GlobalCache::new)
}

#[inline]
fn approx_regex_bytes(pattern: &str) -> usize {
    pattern.len().saturating_mul(8).saturating_add(4096)
}

thread_local! {
    static TLS_CACHE: RefCell<ClockCache> =
        RefCell::new(ClockCache::new(regex_cache_limits().tls_cap, usize::MAX));
}

fn with_compiled<T>(pattern: &str, f: impl FnOnce(&regex::Regex) -> T) -> Result<T> {
    if pattern.len() > MAX_PATTERN_BYTES {
        return Err("regex exceeds pattern limit".into());
    }
    let mut f = Some(f);
    let tls_res = TLS_CACHE.with(|cell| {
        let cache = cell.borrow();
        cache.get_with(pattern, |re| (f.take().unwrap())(re))
    });
    if let Some(res) = tls_res {
        return Ok(res);
    }

    let shard = global_cache().shard_for(pattern);
    let global_hit = {
        let guard = shard.read().unwrap_or_else(|e| e.into_inner());
        guard.get_cloned(pattern)
    };
    let compiled = if let Some(re) = global_hit {
        re
    } else {
        // Compile completely off-lock so slow regex builds never stall other workers.
        let built = regex::RegexBuilder::new(pattern)
            .size_limit(256 * 1024)
            .dfa_size_limit(64 * 1024)
            .nest_limit(64)
            .build()
            .map_err(|e| e.to_string())?;
        let cost = approx_regex_bytes(pattern);
        let mut guard = shard.write().unwrap_or_else(|e| e.into_inner());
        guard.insert(pattern, built.clone(), cost);
        built
    };

    let out = (f.take().unwrap())(&compiled);
    TLS_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        cache.insert(pattern, compiled, 1);
    });
    Ok(out)
}

struct IdTable {
    by_id: Vec<regex::Regex>,
    by_pat: HashMap<String, u64, FastBuildHasher>,
}

fn id_table() -> &'static RwLock<IdTable> {
    static TABLE: OnceLock<RwLock<IdTable>> = OnceLock::new();
    TABLE.get_or_init(|| {
        RwLock::new(IdTable {
            by_id: Vec::new(),
            by_pat: HashMap::with_hasher(FastBuildHasher::default()),
        })
    })
}

thread_local! {
    static TLS_ID_SLOTS: RefCell<Vec<Option<regex::Regex>>> = const { RefCell::new(Vec::new()) };
}

/// Compile and register a pattern, returning a 1-based O(1) `cache_id` (0 if the ID table is full,
/// in which case execution falls back seamlessly to `with_compiled(&pattern)`).
pub fn compile_id(pattern: &str) -> Result<u64> {
    let re = with_compiled(pattern, |r| r.clone())?;
    let global_cap = regex_cache_limits().global_cap;
    {
        let rguard = id_table().read().unwrap_or_else(|e| e.into_inner());
        if let Some(&id) = rguard.by_pat.get(pattern) {
            return Ok(id);
        }
        if rguard.by_id.len() >= global_cap {
            return Ok(0);
        }
    }
    let mut wguard = id_table().write().unwrap_or_else(|e| e.into_inner());
    if let Some(&id) = wguard.by_pat.get(pattern) {
        return Ok(id);
    }
    if wguard.by_id.len() >= global_cap {
        return Ok(0);
    }
    let id = (wguard.by_id.len() + 1) as u64;
    wguard.by_id.push(re.clone());
    wguard.by_pat.insert(pattern.to_owned(), id);
    drop(wguard);
    TLS_ID_SLOTS.with(|cell| {
        let mut slots = cell.borrow_mut();
        let idx = id as usize;
        if slots.len() <= idx {
            slots.resize(idx + 1, None);
        }
        slots[idx] = Some(re);
    });
    Ok(id)
}

#[inline]
pub fn with_compiled_id<T>(cache_id: u64, fallback_pattern: &str, f: impl FnOnce(&regex::Regex) -> T) -> Result<T> {
    if cache_id > 0 && (cache_id as usize) <= regex_cache_limits().global_cap {
        let idx = cache_id as usize;
        let mut f_opt = Some(f);
        let tls_hit = TLS_ID_SLOTS.with(|cell| {
            let slots = cell.borrow();
            slots.get(idx).and_then(|opt| opt.as_ref()).map(|re| (f_opt.take().unwrap())(re))
        });
        if let Some(res) = tls_hit {
            return Ok(res);
        }
        let cloned = {
            let rguard = id_table().read().unwrap_or_else(|e| e.into_inner());
            rguard.by_id.get(idx - 1).cloned()
        };
        if let Some(re) = cloned {
            let res = (f_opt.take().unwrap())(&re);
            TLS_ID_SLOTS.with(|cell| {
                let mut slots = cell.borrow_mut();
                if slots.len() <= idx {
                    slots.resize(idx + 1, None);
                }
                slots[idx] = Some(re);
            });
            return Ok(res);
        }
        return with_compiled(fallback_pattern, f_opt.take().unwrap());
    }
    with_compiled(fallback_pattern, f)
}

/// Compiled programs are immutable. The bounded cache can evict a program;
/// a Cel pattern retains its source and remains usable across runs and VMs.
pub(super) fn prepare(pattern: &str) -> Result<regex::Regex> {
    with_compiled(pattern, |re| re.clone())
}

pub fn run_raw(subject: &str, pattern: &str) -> Result<Option<(u64, u64)>> {
    with_compiled(pattern, |re| Ok(re.find(subject).map(|m| (m.start() as u64, m.len() as u64))))?
}

/// Match first occurrence, returning `Option<{byte_offset, byte_length}>` (like Erlang `re:run/2`).
pub fn run(subject: &str, pattern: &str) -> Result<Value> {
    Ok(match run_raw(subject, pattern)? {
        Some((start, len)) => Value::Some(Box::new(Value::Record(vec![Value::U64(start), Value::U64(len)]))),
        None => Value::None,
    })
}

pub fn find_all_ranges(subject: &str, pattern: &str) -> Result<Vec<(usize, usize)>> {
    with_compiled(pattern, |re| {
        let mut out = Vec::new();
        for m in re.find_iter(subject) {
            if out.len() >= crate::sum_layout::max_container_items() {
                return Err("too many regex matches".into());
            }
            out.push((m.start(), m.end()));
        }
        Ok(out)
    })?
}

/// Find all non-overlapping matches as `Vec<String>`.
pub fn find_all(subject: &str, pattern: &str) -> Result<Value> {
    with_compiled(pattern, |re| {
        let out: Vec<Value> = re.find_iter(subject).map(|m| Value::Text(m.as_str().to_owned())).collect();
        Value::Vector { capacity: out.len(), elements: out.into() }
    })
}

/// Replace first or all (`global = true`) matches literally (like Erlang `re:replace/4`).
/// Uses `find` / `find_iter` directly to bypass capture-group overhead.
pub fn replace(subject: &str, pattern: &str, replacement: &str, global: bool) -> Result<String> {
    with_compiled(pattern, |re| {
        if !global {
            return match re.find(subject) {
                Some(m) => {
                    let mut out = String::with_capacity(subject.len() - m.len() + replacement.len());
                    out.push_str(&subject[..m.start()]);
                    out.push_str(replacement);
                    out.push_str(&subject[m.end()..]);
                    out
                }
                None => subject.to_owned(),
            };
        }
        let mut out = String::with_capacity(subject.len());
        let mut last = 0usize;
        for m in re.find_iter(subject) {
            out.push_str(&subject[last..m.start()]);
            out.push_str(replacement);
            last = m.end();
        }
        if last == 0 {
            return subject.to_owned();
        }
        out.push_str(&subject[last..]);
        out
    })
}

pub fn split_ranges(subject: &str, pattern: &str) -> Result<Vec<(usize, usize)>> {
    with_compiled(pattern, |re| {
        let mut out = Vec::new();
        let base = subject.as_ptr() as usize;
        for s in re.split(subject) {
            if out.len() >= crate::sum_layout::max_container_items() {
                return Err("too many regex split fragments".into());
            }
            let start = (s.as_ptr() as usize) - base;
            out.push((start, start + s.len()));
        }
        Ok(out)
    })?
}

/// Split `subject` by regex matches (like Erlang `re:split/2`).
pub fn split(subject: &str, pattern: &str) -> Result<Value> {
    with_compiled(pattern, |re| {
        let out: Vec<Value> = re.split(subject).map(|s| Value::Text(s.to_owned())).collect();
        Value::Vector { capacity: out.len(), elements: out.into() }
    })
}

pub type RawCaptures = Option<Vec<Option<(u64, u64)>>>;

pub fn captures_raw_id(
    subject: &str,
    cache_id: u64,
    pattern: &str,
    offset: u64,
) -> Result<RawCaptures> {
    let offset = usize::try_from(offset)
        .ok()
        .filter(|i| subject.is_char_boundary(*i))
        .ok_or("invalid UTF-8 byte offset")?;
    with_compiled_id(cache_id, pattern, |re| {
        re.captures_at(subject, offset).map(|captures| {
            captures
                .iter()
                .map(|m| m.map(|m| (m.start() as u64, m.len() as u64)))
                .collect::<Vec<_>>()
        })
    })
}

pub(super) fn captures_with_id(subject: &str, cache_id: u64, pattern: &str, offset: u64) -> Result<Value> {
    Ok(super::some(captures_raw_id(subject, cache_id, pattern, offset)?.map(|groups| {
        let elements = groups
            .into_iter()
            .map(|g| super::some(g.map(|(s, l)| Value::Record(vec![Value::U64(s), Value::U64(l)]))))
            .collect::<Vec<_>>();
        Value::Vector { capacity: elements.len(), elements: elements.into() }
    })))
}

pub(super) fn captures(subject: &str, pattern: &str, offset: u64) -> Result<Value> {
    captures_with_id(subject, 0, pattern, offset)
}

#[cfg(test)]
mod sharded_lru_tests {
    use super::*;

    #[test]
    fn regex_sharded_lru_handles_beyond_512_patterns_without_thrash() {
        // Compile and match 800 distinct patterns concurrently across 4 threads
        // (exceeding the legacy 512 FIFO single-mutex cap) and verify exact results.
        std::thread::scope(|scope| {
            for t in 0..4usize {
                scope.spawn(move || {
                    for i in 0..200usize {
                        let id = t * 200 + i;
                        let pat = format!(r"^item_{id}_([0-9]+)$");
                        let subj = format!("item_{id}_42");
                        assert!(matches!(run(&subj, &pat).unwrap(), Value::Some(_)));
                        assert!(matches!(run("item_other_42", &pat).unwrap(), Value::None));
                    }
                });
            }
        });
    }

    #[test]
    fn clock_cache_evicts_and_keeps_index_consistent() {
        let mut cache = ClockCache::new(4, usize::MAX);
        for i in 0..20usize {
            let pat = format!("^p_{i}$");
            let re = regex::Regex::new(&pat).unwrap();
            cache.insert(&pat, re, 1);
            assert_eq!(cache.entries.len(), cache.index.len());
            assert!(cache.entries.len() <= 4);
            for (idx, e) in cache.entries.iter().enumerate() {
                assert_eq!(cache.index.get(&e.key).copied(), Some(idx));
            }
            assert!(cache.get_with(&pat, |r| r.is_match(&format!("p_{i}"))).unwrap());
        }
        let g = global_cache();
        assert!(g.shards.len().is_power_of_two());
        assert!(g.shards.len() >= MIN_SHARDS && g.shards.len() <= MAX_SHARDS);
    }

    #[test]
    fn regex_cache_limits_scale_safely_with_ram() {
        let tiny = compute_regex_cache_limits(512 * MIB);
        let mid = compute_regex_cache_limits(4 * 1024 * MIB);
        let big = compute_regex_cache_limits(64 * 1024 * MIB);

        assert_eq!(tiny.global_byte_budget, 8 * MIB);
        assert_eq!(tiny.global_cap, 2048);
        assert_eq!(tiny.tls_cap, 1024);

        assert_eq!(mid.global_byte_budget, 16 * MIB);
        assert_eq!(mid.global_cap, 4096);
        assert_eq!(mid.tls_cap, 2048);

        assert_eq!(big.global_byte_budget, 128 * MIB);
        assert_eq!(big.global_cap, 32_768);
        assert_eq!(big.tls_cap, 4096);

        assert_eq!(
            parse_meminfo_str("MemTotal:       8388608 kB\n"),
            Some(8 * 1024 * 1024 * 1024)
        );
        assert_eq!(parse_cgroup_limit_str("max\n"), None);
        assert_eq!(parse_cgroup_limit_str("268435456\n"), Some(268_435_456));
    }
}
