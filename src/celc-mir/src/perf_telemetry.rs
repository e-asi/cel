//! Compile-time gated (`#[cfg(feature = "perf-telemetry")]`) thread-local slow-path telemetry
//! and batch-expiring call-site allowlist (Gate 1).
//!
//! In default `--release` builds (`perf-telemetry` disabled), every recording hook compiles
//! to an empty `#[inline(always)]` no-op with zero instructions and zero benchmark perturbation.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SlowPathSnapshot {
    pub decode_entry_value: u64,
    pub encode_entry_value: u64,
    pub jit_value_codec_slow: u64,
    pub value_wire_encode: u64,
    pub validate_deferred_value: u64,
    pub cell_alloc_owned: u64,
    pub jit_bailout_count: u64,
}

impl SlowPathSnapshot {
    #[inline]
    pub fn total(&self) -> u64 {
        self.decode_entry_value
            .saturating_add(self.encode_entry_value)
            .saturating_add(self.jit_value_codec_slow)
            .saturating_add(self.value_wire_encode)
            .saturating_add(self.validate_deferred_value)
            .saturating_add(self.cell_alloc_owned)
            .saturating_add(self.jit_bailout_count)
    }

    #[inline]
    pub fn delta_since(&self, baseline: &Self) -> Self {
        Self {
            decode_entry_value: self.decode_entry_value.saturating_sub(baseline.decode_entry_value),
            encode_entry_value: self.encode_entry_value.saturating_sub(baseline.encode_entry_value),
            jit_value_codec_slow: self
                .jit_value_codec_slow
                .saturating_sub(baseline.jit_value_codec_slow),
            value_wire_encode: self.value_wire_encode.saturating_sub(baseline.value_wire_encode),
            validate_deferred_value: self
                .validate_deferred_value
                .saturating_sub(baseline.validate_deferred_value),
            cell_alloc_owned: self.cell_alloc_owned.saturating_sub(baseline.cell_alloc_owned),
            jit_bailout_count: self.jit_bailout_count.saturating_sub(baseline.jit_bailout_count),
        }
    }
}

/// Structured call-site allowlist rule: `allow_until_batch == u8::MAX` marks a permanent
/// external Rust host `Value` boundary; `1..=6` marks a transitional site that MUST reach
/// zero hits once `completed_batch >= allow_until_batch`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlowPathAllowRule {
    pub call_site_id: &'static str,
    pub allow_until_batch: u8,
}

pub const HOST_BOUNDARY_FOREVER: u8 = u8::MAX;

pub const DEFAULT_ALLOWLIST: &[SlowPathAllowRule] = &[
    SlowPathAllowRule {
        call_site_id: "host_top_level_entry",
        allow_until_batch: HOST_BOUNDARY_FOREVER,
    },
    SlowPathAllowRule {
        call_site_id: "host_actor_snapshot_export",
        allow_until_batch: HOST_BOUNDARY_FOREVER,
    },
    SlowPathAllowRule {
        call_site_id: "host_format_values",
        allow_until_batch: HOST_BOUNDARY_FOREVER,
    },
];

#[cfg(feature = "perf-telemetry")]
mod imp {
    use super::{SlowPathAllowRule, SlowPathSnapshot};
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;

    struct ThreadCounters {
        decode_entry_value: Cell<u64>,
        encode_entry_value: Cell<u64>,
        jit_value_codec_slow: Cell<u64>,
        value_wire_encode: Cell<u64>,
        validate_deferred_value: Cell<u64>,
        cell_alloc_owned: Cell<u64>,
        jit_bailout_count: Cell<u64>,
        site_hits: RefCell<HashMap<&'static str, u64>>,
    }

    thread_local! {
        static COUNTERS: ThreadCounters = ThreadCounters {
            decode_entry_value: Cell::new(0),
            encode_entry_value: Cell::new(0),
            jit_value_codec_slow: Cell::new(0),
            value_wire_encode: Cell::new(0),
            validate_deferred_value: Cell::new(0),
            cell_alloc_owned: Cell::new(0),
            jit_bailout_count: Cell::new(0),
            site_hits: RefCell::new(HashMap::new()),
        };
    }

    #[inline(always)]
    fn record_site(site: &'static str) {
        if !site.is_empty() {
            COUNTERS.with(|c| {
                *c.site_hits.borrow_mut().entry(site).or_insert(0) += 1;
            });
        }
    }

    #[inline(always)]
    pub fn record_decode_entry_value(site: &'static str) {
        COUNTERS.with(|c| c.decode_entry_value.set(c.decode_entry_value.get() + 1));
        record_site(site);
    }

    #[inline(always)]
    pub fn record_encode_entry_value(site: &'static str) {
        COUNTERS.with(|c| c.encode_entry_value.set(c.encode_entry_value.get() + 1));
        record_site(site);
    }

    #[inline(always)]
    pub fn record_jit_value_codec_slow(site: &'static str) {
        COUNTERS.with(|c| c.jit_value_codec_slow.set(c.jit_value_codec_slow.get() + 1));
        record_site(site);
    }

    #[inline(always)]
    pub fn record_value_wire_encode(site: &'static str) {
        COUNTERS.with(|c| c.value_wire_encode.set(c.value_wire_encode.get() + 1));
        record_site(site);
    }

    #[inline(always)]
    pub fn record_validate_deferred_value(site: &'static str) {
        COUNTERS.with(|c| {
            c.validate_deferred_value
                .set(c.validate_deferred_value.get() + 1)
        });
        record_site(site);
    }

    #[inline(always)]
    pub fn record_cell_alloc_owned(site: &'static str) {
        COUNTERS.with(|c| c.cell_alloc_owned.set(c.cell_alloc_owned.get() + 1));
        record_site(site);
    }

    #[inline(always)]
    pub fn record_jit_bailout(site: &'static str) {
        COUNTERS.with(|c| c.jit_bailout_count.set(c.jit_bailout_count.get() + 1));
        record_site(site);
    }

    pub fn reset_thread_telemetry() {
        COUNTERS.with(|c| {
            c.decode_entry_value.set(0);
            c.encode_entry_value.set(0);
            c.jit_value_codec_slow.set(0);
            c.value_wire_encode.set(0);
            c.validate_deferred_value.set(0);
            c.cell_alloc_owned.set(0);
            c.jit_bailout_count.set(0);
            c.site_hits.borrow_mut().clear();
        });
    }

    pub fn snapshot_thread_telemetry() -> SlowPathSnapshot {
        COUNTERS.with(|c| SlowPathSnapshot {
            decode_entry_value: c.decode_entry_value.get(),
            encode_entry_value: c.encode_entry_value.get(),
            jit_value_codec_slow: c.jit_value_codec_slow.get(),
            value_wire_encode: c.value_wire_encode.get(),
            validate_deferred_value: c.validate_deferred_value.get(),
            cell_alloc_owned: c.cell_alloc_owned.get(),
            jit_bailout_count: c.jit_bailout_count.get(),
        })
    }

    pub fn check_thread_allowlist(
        completed_batch: u8,
        allowlist: &[SlowPathAllowRule],
    ) -> Result<(), Vec<(&'static str, u64)>> {
        let mut violations = Vec::new();
        COUNTERS.with(|c| {
            for (&site, &hits) in c.site_hits.borrow().iter() {
                if hits == 0 {
                    continue;
                }
                let allowed = allowlist
                    .iter()
                    .find(|r| r.call_site_id == site)
                    .is_some_and(|r| completed_batch < r.allow_until_batch);
                if !allowed {
                    violations.push((site, hits));
                }
            }
        });
        if violations.is_empty() {
            Ok(())
        } else {
            violations.sort_by_key(|&(s, _)| s);
            Err(violations)
        }
    }
}

#[cfg(not(feature = "perf-telemetry"))]
mod imp {
    use super::{SlowPathAllowRule, SlowPathSnapshot};

    #[inline(always)]
    pub fn record_decode_entry_value(_site: &'static str) {}
    #[inline(always)]
    pub fn record_encode_entry_value(_site: &'static str) {}
    #[inline(always)]
    pub fn record_jit_value_codec_slow(_site: &'static str) {}
    #[inline(always)]
    pub fn record_value_wire_encode(_site: &'static str) {}
    #[inline(always)]
    pub fn record_validate_deferred_value(_site: &'static str) {}
    #[inline(always)]
    pub fn record_cell_alloc_owned(_site: &'static str) {}
    #[inline(always)]
    pub fn record_jit_bailout(_site: &'static str) {}
    #[inline(always)]
    pub fn reset_thread_telemetry() {}
    #[inline(always)]
    pub fn snapshot_thread_telemetry() -> SlowPathSnapshot {
        SlowPathSnapshot::default()
    }
    #[inline(always)]
    pub fn check_thread_allowlist(
        _completed_batch: u8,
        _allowlist: &[SlowPathAllowRule],
    ) -> Result<(), Vec<(&'static str, u64)>> {
        Ok(())
    }
}

pub use imp::*;
