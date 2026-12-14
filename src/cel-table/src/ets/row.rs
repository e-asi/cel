//! Shared zero-cost row schema, inline/COW row storage, and borrowed query keys for ETS tables.

use crate::ets::EtsError;
use crate::fast_hash::FastBuildHasher;
use crate::small_bytes::SmallBytes;
use std::cmp::Ordering;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::Arc;

/// Compile-time scalar column kinds stored as native 64-bit words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScalarKind {
    U64,
    I64,
    F64,
    Bool,
    Atom,
    Char,
}

/// Variable-length or encoded column kinds stored in `SmallBytes` (`<=15B` inline, `>15B` `Arc<[u8]>`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VarKind {
    String,
    Binary,
    /// Canonical self-describing binary-encoded dynamic `Term`.
    Term,
    /// Canonical `sum_layout`-encoded nested `Struct`/`Tuple`/`Enum`/`Vec`/`Map`.
    Encoded,
}

/// Logical column type declared in a `RowSchema`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColType {
    Fixed(ScalarKind),
    Var(VarKind),
}

/// Physical slot assignment for a single column inside `RowPayload`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColSlot {
    Fixed { slot: u16, kind: ScalarKind },
    Var { slot: u16, kind: VarKind },
}

/// Per-column descriptor indexed by the original 0-based struct/tuple column index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColDesc {
    pub col: u16,
    pub slot: ColSlot,
}

/// Specialized key dispatch tag computed once at table creation to keep inner loops branch-minimal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyKind {
    SingleU64 { slot: u16 },
    SingleI64 { slot: u16 },
    SingleF64 { slot: u16 },
    SingleBytes { slot: u16 },
    SingleTerm { slot: u16 },
    /// Composite tuple key: ordered list of sub-column descriptors (zero-copy direct comparison).
    Tuple(Box<[ColDesc]>),
}

/// Immutable compile-time schema describing how a `struct` or `tuple` row maps to `RowPayload`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowSchema {
    pub cols: Box<[ColDesc]>,
    pub key_cols: Box<[usize]>,
    pub key_kind: KeyKind,
    pub fixed_count: usize,
    pub var_count: usize,
}

impl RowSchema {
    /// Build a schema with a single primary-key column (0-based `key_col`).
    pub fn new(col_types: &[ColType], key_col: usize) -> Self {
        Self::with_key_cols(col_types, &[key_col])
    }

    /// Build a schema with a single or composite tuple primary key (list of 0-based `key_cols`).
    pub fn with_key_cols(col_types: &[ColType], key_cols: &[usize]) -> Self {
        assert!(!col_types.is_empty(), "RowSchema requires at least one column");
        assert!(!key_cols.is_empty(), "RowSchema requires at least one key column");

        let mut fixed_count = 0usize;
        let mut var_count = 0usize;
        let mut cols = Vec::with_capacity(col_types.len());

        for (i, &ty) in col_types.iter().enumerate() {
            let slot = match ty {
                ColType::Fixed(kind) => {
                    let s = fixed_count as u16;
                    fixed_count += 1;
                    ColSlot::Fixed { slot: s, kind }
                }
                ColType::Var(kind) => {
                    let s = var_count as u16;
                    var_count += 1;
                    ColSlot::Var { slot: s, kind }
                }
            };
            cols.push(ColDesc { col: i as u16, slot });
        }

        for &kc in key_cols {
            assert!(kc < cols.len(), "key column {kc} out of bounds (cols={})", cols.len());
        }

        let key_kind = if key_cols.len() == 1 {
            match cols[key_cols[0]].slot {
                ColSlot::Fixed { slot, kind } => match kind {
                    ScalarKind::I64 => KeyKind::SingleI64 { slot },
                    ScalarKind::F64 => KeyKind::SingleF64 { slot },
                    ScalarKind::U64 | ScalarKind::Bool | ScalarKind::Atom | ScalarKind::Char => {
                        KeyKind::SingleU64 { slot }
                    }
                },
                ColSlot::Var { slot, kind } => match kind {
                    VarKind::Term => KeyKind::SingleTerm { slot },
                    VarKind::String | VarKind::Binary | VarKind::Encoded => {
                        KeyKind::SingleBytes { slot }
                    }
                },
            }
        } else {
            let descs: Vec<ColDesc> = key_cols.iter().map(|&c| cols[c]).collect();
            KeyKind::Tuple(descs.into_boxed_slice())
        };

        Self {
            cols: cols.into_boxed_slice(),
            key_cols: key_cols.to_vec().into_boxed_slice(),
            key_kind,
            fixed_count,
            var_count,
        }
    }

    /// Validate that a `KeyRef` matches this schema's primary key type and arity.
    #[inline]
    pub fn validate_key_ref(&self, key: KeyRef<'_>) -> Result<(), EtsError> {
        match (&self.key_kind, key) {
            (KeyKind::SingleU64 { .. }, KeyRef::U64(_))
            | (KeyKind::SingleI64 { .. }, KeyRef::I64(_))
            | (KeyKind::SingleF64 { .. }, KeyRef::F64(_))
            | (KeyKind::SingleBytes { .. }, KeyRef::Bytes(_))
            | (KeyKind::SingleTerm { .. }, KeyRef::Term(_)) => Ok(()),
            (KeyKind::Tuple(descs), KeyRef::Tuple(atoms))
                if descs.len() == atoms.len() =>
            {
                for (d, a) in descs.iter().zip(atoms.iter()) {
                    let ok = matches!(
                        (d.slot, a),
                        (
                            ColSlot::Fixed {
                                kind: ScalarKind::U64 | ScalarKind::Bool | ScalarKind::Atom | ScalarKind::Char,
                                ..
                            },
                            KeyAtom::U64(_),
                        )
                            | (ColSlot::Fixed { kind: ScalarKind::I64, .. }, KeyAtom::I64(_))
                            | (ColSlot::Fixed { kind: ScalarKind::F64, .. }, KeyAtom::F64(_))
                            | (
                                ColSlot::Var {
                                    kind: VarKind::String | VarKind::Binary | VarKind::Encoded,
                                    ..
                                },
                                KeyAtom::Bytes(_),
                            )
                            | (ColSlot::Var { kind: VarKind::Term, .. }, KeyAtom::Term(_))
                    );
                    if !ok {
                        return Err(EtsError::KeyKindMismatch);
                    }
                }
                Ok(())
            }
            _ => Err(EtsError::KeyKindMismatch),
        }
    }

    #[inline(always)]
    pub fn is_key_col(&self, col: usize) -> bool {
        self.key_cols.contains(&col)
    }

    /// Pre-validate every `(col, val)` update against this schema before acquiring shard locks.
    pub fn validate_updates(&self, updates: &[(usize, CellValue)]) -> Result<(), EtsError> {
        for (col, val) in updates {
            if self.is_key_col(*col) {
                return Err(EtsError::ImmutableKeyColumn(*col));
            }
            let desc = self.col_desc(*col)?;
            match (desc.slot, val) {
                (ColSlot::Fixed { .. }, CellValue::Scalar(_))
                | (ColSlot::Var { .. }, CellValue::Bytes(_)) => {}
                _ => return Err(EtsError::TypeMismatch { col: *col }),
            }
        }
        Ok(())
    }

    #[inline(always)]
    pub fn col_desc(&self, col: usize) -> Result<ColDesc, EtsError> {
        self.cols.get(col).copied().ok_or(EtsError::InvalidColumn(col))
    }
}

/// Heap-backed row storage for large structs/tuples (`>4` fixed cols or `>1` var cols).
/// Wrapped in `Arc` inside `RowPayload::Heap` for O(1) zero-copy `lookup` and COW `update_element`.
#[derive(Clone, Debug)]
pub struct HeapRow {
    pub fixed: Box<[u64]>,
    pub vars: Box<[SmallBytes]>,
}

/// Complete row payload containing ALL columns (including the primary key column(s)).
///
/// Small rows live completely inline with zero per-row heap allocation:
/// - `InlineFixed`: up to 4 scalar columns, 0 var columns (32B payload)
/// - `InlineMixed`: up to 2 scalar columns + 1 var column (40B payload)
/// - `Heap`: arbitrary number of fixed + var columns behind `Arc<HeapRow>`
#[derive(Clone, Debug)]
pub enum RowPayload {
    InlineFixed([u64; 4]),
    InlineMixed { fixed: [u64; 3], var0: SmallBytes },
    Heap(Arc<HeapRow>),
}

/// Single-column owned value for `lookup_element` / `update_element`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CellValue {
    Scalar(u64),
    Bytes(SmallBytes),
}

impl CellValue {
    #[inline(always)]
    pub fn u64(v: u64) -> Self {
        Self::Scalar(v)
    }
    #[inline(always)]
    pub fn i64(v: i64) -> Self {
        Self::Scalar(v as u64)
    }
    #[inline(always)]
    pub fn f64(v: f64) -> Self {
        Self::Scalar(v.to_bits())
    }
    #[inline(always)]
    pub fn bool(v: bool) -> Self {
        Self::Scalar(u64::from(v))
    }
    #[inline(always)]
    pub fn bytes(b: &[u8]) -> Self {
        Self::Bytes(SmallBytes::from_slice(b))
    }
    #[inline(always)]
    pub fn as_u64(&self) -> Option<u64> {
        match *self {
            Self::Scalar(v) => Some(v),
            _ => None,
        }
    }
    #[inline(always)]
    pub fn as_i64(&self) -> Option<i64> {
        match *self {
            Self::Scalar(v) => Some(v as i64),
            _ => None,
        }
    }
    #[inline(always)]
    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Bytes(b) => Some(b.as_slice()),
            _ => None,
        }
    }
}

/// Counter update specification aligned with Erlang `ets:update_counter/3,4`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CounterOp {
    pub col: usize,
    pub delta: i64,
    /// Optional `(threshold, set_value)`:
    /// - If `delta >= 0` and `next > threshold`, clamps/wraps to `set_value`.
    /// - If `delta < 0` and `next < threshold`, clamps/wraps to `set_value`.
    pub threshold: Option<(i64, i64)>,
}

impl CounterOp {
    #[inline(always)]
    pub const fn add(col: usize, delta: i64) -> Self {
        Self { col, delta, threshold: None }
    }

    #[inline(always)]
    pub const fn with_threshold(col: usize, delta: i64, threshold: i64, set_value: i64) -> Self {
        Self { col, delta, threshold: Some((threshold, set_value)) }
    }
}

/// Atomic element inside a composite tuple `KeyRef`.
#[derive(Clone, Copy, Debug)]
pub enum KeyAtom<'a> {
    U64(u64),
    I64(i64),
    F64(f64),
    Bytes(&'a [u8]),
    Term(&'a [u8]),
}

/// Zero-allocation borrowed lookup key.
#[derive(Clone, Copy, Debug)]
pub enum KeyRef<'a> {
    U64(u64),
    I64(i64),
    F64(f64),
    Bytes(&'a [u8]),
    Term(&'a [u8]),
    Tuple(&'a [KeyAtom<'a>]),
}

/// Intrusive hash/BTree entry storing the complete `RowPayload` alongside its cached hash and version.
///
/// Convention: live entries always have `version >= 1`. `version == 0` is reserved as an
/// in-place tombstone marker while `safe_fixtable` is active (zero extra bytes per entry).
/// Unified read-only column view implemented by both `RowPayload` and `StoredRow`.
pub trait RowView {
    fn fixed_at(&self, slot: usize) -> u64;
    fn var_at(&self, slot: usize) -> &SmallBytes;
}

impl RowView for RowPayload {
    #[inline(always)]
    fn fixed_at(&self, slot: usize) -> u64 {
        RowPayload::fixed_at(self, slot)
    }

    #[inline(always)]
    fn var_at(&self, slot: usize) -> &SmallBytes {
        RowPayload::var_at(self, slot)
    }
}

/// In-table row representation storing fixed scalar columns in `AtomicU64` so
/// `update_counter` and scalar `update_element` execute lock-free under a shared
/// shard/partition read lock (zero `unsafe`, zero extra bytes per row).
#[derive(Debug)]
pub enum StoredRow {
    InlineFixed([AtomicU64; 4]),
    InlineMixed { fixed: [AtomicU64; 3], var0: SmallBytes },
    Heap { fixed: Box<[AtomicU64]>, vars: Box<[SmallBytes]> },
}

impl StoredRow {
    #[inline]
    pub fn from_payload(row: RowPayload) -> Self {
        match row {
            RowPayload::InlineFixed([a, b, c, d]) => Self::InlineFixed([
                AtomicU64::new(a),
                AtomicU64::new(b),
                AtomicU64::new(c),
                AtomicU64::new(d),
            ]),
            RowPayload::InlineMixed { fixed: [a, b, c], var0 } => Self::InlineMixed {
                fixed: [AtomicU64::new(a), AtomicU64::new(b), AtomicU64::new(c)],
                var0,
            },
            RowPayload::Heap(h) => Self::Heap {
                fixed: h.fixed.iter().map(|&v| AtomicU64::new(v)).collect(),
                vars: h.vars.clone(),
            },
        }
    }

    #[inline]
    pub fn to_payload(&self) -> RowPayload {
        match self {
            Self::InlineFixed(arr) => RowPayload::InlineFixed([
                arr[0].load(AtomicOrdering::Acquire),
                arr[1].load(AtomicOrdering::Acquire),
                arr[2].load(AtomicOrdering::Acquire),
                arr[3].load(AtomicOrdering::Acquire),
            ]),
            Self::InlineMixed { fixed, var0 } => RowPayload::InlineMixed {
                fixed: [
                    fixed[0].load(AtomicOrdering::Acquire),
                    fixed[1].load(AtomicOrdering::Acquire),
                    fixed[2].load(AtomicOrdering::Acquire),
                ],
                var0: var0.clone(),
            },
            Self::Heap { fixed, vars } => RowPayload::Heap(Arc::new(HeapRow {
                fixed: fixed.iter().map(|a| a.load(AtomicOrdering::Acquire)).collect(),
                vars: vars.clone(),
            })),
        }
    }

    #[inline(always)]
    pub fn fixed_atomic(&self, slot: usize) -> &AtomicU64 {
        match self {
            Self::InlineFixed(arr) => &arr[slot],
            Self::InlineMixed { fixed, .. } => &fixed[slot],
            Self::Heap { fixed, .. } => &fixed[slot],
        }
    }

    #[inline(always)]
    pub fn fixed_at(&self, slot: usize) -> u64 {
        self.fixed_atomic(slot).load(AtomicOrdering::Acquire)
    }

    #[inline(always)]
    pub fn var_at(&self, slot: usize) -> &SmallBytes {
        match self {
            Self::InlineMixed { var0, .. } => {
                debug_assert_eq!(slot, 0);
                var0
            }
            Self::Heap { vars, .. } => &vars[slot],
            Self::InlineFixed(_) => unreachable!("InlineFixed row has no var columns"),
        }
    }

    #[inline(always)]
    pub fn var_mut(&mut self, slot: usize) -> &mut SmallBytes {
        match self {
            Self::InlineMixed { var0, .. } => {
                debug_assert_eq!(slot, 0);
                var0
            }
            Self::Heap { vars, .. } => &mut vars[slot],
            Self::InlineFixed(_) => unreachable!("InlineFixed row has no var columns"),
        }
    }

    #[inline]
    pub fn get_col(&self, schema: &RowSchema, col: usize) -> Result<CellValue, EtsError> {
        let desc = schema.col_desc(col)?;
        Ok(match desc.slot {
            ColSlot::Fixed { slot, .. } => CellValue::Scalar(self.fixed_at(slot as usize)),
            ColSlot::Var { slot, .. } => CellValue::Bytes(self.var_at(slot as usize).clone()),
        })
    }

    /// Lock-free single fixed-column update under a shared read lock.
    #[inline]
    pub fn set_fixed_atomic(&self, schema: &RowSchema, col: usize, val: u64) -> Result<(), EtsError> {
        if schema.is_key_col(col) {
            return Err(EtsError::ImmutableKeyColumn(col));
        }
        let desc = schema.col_desc(col)?;
        match desc.slot {
            ColSlot::Fixed { slot, .. } => {
                self.fixed_atomic(slot as usize).store(val, AtomicOrdering::Release);
                Ok(())
            }
            ColSlot::Var { .. } => Err(EtsError::TypeMismatch { col }),
        }
    }

    /// Mutate any non-key column under an exclusive write lock.
    #[inline]
    pub fn set_col(&mut self, schema: &RowSchema, col: usize, val: CellValue) -> Result<(), EtsError> {
        if schema.is_key_col(col) {
            return Err(EtsError::ImmutableKeyColumn(col));
        }
        let desc = schema.col_desc(col)?;
        match (desc.slot, val) {
            (ColSlot::Fixed { slot, .. }, CellValue::Scalar(v)) => {
                self.fixed_atomic(slot as usize).store(v, AtomicOrdering::Release);
                Ok(())
            }
            (ColSlot::Var { slot, .. }, CellValue::Bytes(b)) => {
                *self.var_mut(slot as usize) = b;
                Ok(())
            }
            _ => Err(EtsError::TypeMismatch { col }),
        }
    }

    /// Lock-free atomic counter update under a shared read lock (zero write-lock contention).
    #[inline]
    pub fn apply_counter_atomic(&self, schema: &RowSchema, op: CounterOp) -> Result<i64, EtsError> {
        if schema.is_key_col(op.col) {
            return Err(EtsError::ImmutableKeyColumn(op.col));
        }
        let desc = schema.col_desc(op.col)?;
        let (slot, kind) = match desc.slot {
            ColSlot::Fixed { slot, kind: kind @ (ScalarKind::I64 | ScalarKind::U64) } => {
                (slot as usize, kind)
            }
            _ => return Err(EtsError::NotACounterColumn(op.col)),
        };
        let cell = self.fixed_atomic(slot);
        let mut cur = cell.load(AtomicOrdering::Acquire);
        loop {
            let next_i64 = match kind {
                ScalarKind::I64 => {
                    let mut next = (cur as i64).checked_add(op.delta).ok_or(EtsError::Overflow)?;
                    if let Some((threshold, set_val)) = op.threshold {
                        if (op.delta >= 0 && next > threshold) || (op.delta < 0 && next < threshold)
                        {
                            next = set_val;
                        }
                    }
                    next
                }
                ScalarKind::U64 => {
                    let next_u64 = if op.delta >= 0 {
                        cur.checked_add(op.delta as u64).ok_or(EtsError::Overflow)?
                    } else {
                        cur.checked_sub(op.delta.unsigned_abs()).ok_or(EtsError::Overflow)?
                    };
                    let mut next = i64::try_from(next_u64).map_err(|_| EtsError::Overflow)?;
                    if let Some((threshold, set_val)) = op.threshold {
                        if (op.delta >= 0 && next > threshold) || (op.delta < 0 && next < threshold)
                        {
                            if set_val < 0 {
                                return Err(EtsError::Overflow);
                            }
                            next = set_val;
                        }
                    }
                    next
                }
                _ => unreachable!(),
            };
            match cell.compare_exchange_weak(
                cur,
                next_i64 as u64,
                AtomicOrdering::AcqRel,
                AtomicOrdering::Acquire,
            ) {
                Ok(_) => return Ok(next_i64),
                Err(actual) => cur = actual,
            }
        }
    }

    #[inline]
    pub fn key_eq_ref(&self, schema: &RowSchema, key: KeyRef<'_>) -> bool {
        row_key_eq_ref(self, schema, key)
    }

    #[inline]
    pub fn key_eq_row<R: RowView>(&self, schema: &RowSchema, other: &R) -> bool {
        row_key_eq_row(self, schema, other)
    }

    #[inline]
    pub fn key_cmp_ref(&self, schema: &RowSchema, key: KeyRef<'_>) -> Ordering {
        row_key_cmp_ref(self, schema, key)
    }

    #[inline]
    pub fn key_cmp_row<R: RowView>(&self, schema: &RowSchema, other: &R) -> Ordering {
        row_key_cmp_row(self, schema, other)
    }

    #[inline]
    pub fn row_eq_payload(&self, schema: &RowSchema, other: &RowPayload) -> bool {
        for desc in &schema.cols {
            if let ColSlot::Fixed { slot, kind } = desc.slot {
                let s = slot as usize;
                let a = self.fixed_at(s);
                let b = other.fixed_at(s);
                let eq = if kind == ScalarKind::F64 {
                    canonical_f64_bits(f64::from_bits(a)) == canonical_f64_bits(f64::from_bits(b))
                } else {
                    a == b
                };
                if !eq {
                    return false;
                }
            }
        }
        for i in 0..schema.var_count {
            if self.var_at(i).as_slice() != other.var_at(i).as_slice() {
                return false;
            }
        }
        true
    }

    #[inline]
    pub fn approx_bytes(&self) -> usize {
        match self {
            Self::InlineFixed(_) => std::mem::size_of::<RowEntry>(),
            Self::InlineMixed { var0, .. } => {
                std::mem::size_of::<RowEntry>() + if var0.is_inline() { 0 } else { var0.len() }
            }
            Self::Heap { fixed, vars } => {
                let var_heap: usize =
                    vars.iter().map(|v| if v.is_inline() { 0 } else { v.len() }).sum();
                std::mem::size_of::<RowEntry>()
                    + fixed.len() * std::mem::size_of::<AtomicU64>()
                    + vars.len() * std::mem::size_of::<SmallBytes>()
                    + var_heap
            }
        }
    }
}

impl RowView for StoredRow {
    #[inline(always)]
    fn fixed_at(&self, slot: usize) -> u64 {
        StoredRow::fixed_at(self, slot)
    }

    #[inline(always)]
    fn var_at(&self, slot: usize) -> &SmallBytes {
        StoredRow::var_at(self, slot)
    }
}

/// Intrusive hash/BTree entry storing the complete `StoredRow` alongside its cached hash and version.
///
/// Convention: live entries always have `version >= 1`. `version == 0` is reserved as an
/// in-place tombstone marker while `safe_fixtable` is active (zero extra bytes per entry).
#[derive(Debug)]
pub struct RowEntry {
    pub hash: u64,
    pub version: AtomicU64,
    pub row: StoredRow,
}

impl RowEntry {
    #[inline(always)]
    pub fn new(hash: u64, version: u64, row: RowPayload) -> Self {
        Self { hash, version: AtomicU64::new(version), row: StoredRow::from_payload(row) }
    }

    #[inline(always)]
    pub fn is_tombstone(&self) -> bool {
        self.version.load(AtomicOrdering::Acquire) == 0
    }

    #[inline(always)]
    pub fn version(&self) -> u64 {
        self.version.load(AtomicOrdering::Acquire)
    }

    #[inline(always)]
    pub fn set_version(&mut self, v: u64) {
        *self.version.get_mut() = v;
    }

    #[inline(always)]
    pub fn set_version_atomic(&self, v: u64) {
        self.version.store(v, AtomicOrdering::Release);
    }

    #[inline(always)]
    fn next_even_version(cur: u64, next_epoch: &AtomicU64) -> u64 {
        let base = cur & !1u64;
        if base == 0 || (base & 0xFFFF_FFFF) >= 0xFFFF_FFFE {
            let e = next_epoch.fetch_add(1, AtomicOrdering::Relaxed);
            let epoch = if e == 0 { next_epoch.fetch_add(1, AtomicOrdering::Relaxed) } else { e };
            (epoch << 32) | 2
        } else {
            base + 2
        }
    }

    /// Acquire per-row seqlock (odd version bit = write in progress) so concurrent
    /// `snapshot_versioned()` readers never observe a new value paired with an old version
    /// or a torn multi-column state.
    #[inline(always)]
    pub fn lock_seqlock(&self) -> u64 {
        let mut cur = self.version.load(AtomicOrdering::Acquire);
        loop {
            if (cur & 1) != 0 {
                std::hint::spin_loop();
                cur = self.version.load(AtomicOrdering::Acquire);
                continue;
            }
            match self.version.compare_exchange_weak(
                cur,
                cur | 1,
                AtomicOrdering::AcqRel,
                AtomicOrdering::Acquire,
            ) {
                Ok(_) => return cur,
                Err(actual) => {
                    std::hint::spin_loop();
                    cur = actual;
                }
            }
        }
    }

    /// Commit a seqlock-protected write by publishing the next even non-zero version.
    #[inline(always)]
    pub fn commit_seqlock(&self, prev_even: u64, next_epoch: &AtomicU64) {
        let next = Self::next_even_version(prev_even, next_epoch);
        self.version.store(next, AtomicOrdering::Release);
    }

    /// Abort a seqlock-protected write without mutating the row, restoring the prior even version.
    #[inline(always)]
    pub fn abort_seqlock(&self, prev_even: u64) {
        self.version.store(prev_even, AtomicOrdering::Release);
    }

    /// Execute a fallible in-place update under the per-row seqlock.
    #[inline(always)]
    pub fn try_seqlock_write<T, E>(
        &self,
        next_epoch: &AtomicU64,
        f: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        let prev = self.lock_seqlock();
        match f() {
            Ok(v) => {
                self.commit_seqlock(prev, next_epoch);
                Ok(v)
            }
            Err(e) => {
                self.abort_seqlock(prev);
                Err(e)
            }
        }
    }

    #[inline(always)]
    pub fn snapshot_versioned(&self) -> (u64, RowPayload) {
        loop {
            let v1 = self.version.load(AtomicOrdering::Acquire);
            if (v1 & 1) != 0 {
                std::hint::spin_loop();
                continue;
            }
            let payload = self.row.to_payload();
            std::sync::atomic::fence(AtomicOrdering::Acquire);
            let v2 = self.version.load(AtomicOrdering::Acquire);
            if v1 == v2 {
                return (v1, payload);
            }
            std::hint::spin_loop();
        }
    }

    #[inline(always)]
    pub fn bump_version_in_epoch(&self, next_epoch: &AtomicU64) {
        let mut cur = self.version.load(AtomicOrdering::Acquire);
        loop {
            let next = Self::next_even_version(cur, next_epoch);
            match self.version.compare_exchange_weak(
                cur,
                next,
                AtomicOrdering::AcqRel,
                AtomicOrdering::Acquire,
            ) {
                Ok(_) => return,
                Err(actual) => cur = actual,
            }
        }
    }

    #[inline(always)]
    pub fn bump_version_atomic(&self) -> u64 {
        let mut cur = self.version.load(AtomicOrdering::Acquire);
        loop {
            let base = cur & !1u64;
            let next = if base >= u64::MAX - 2 { 2 } else { base + 2 };
            match self.version.compare_exchange_weak(
                cur,
                next,
                AtomicOrdering::AcqRel,
                AtomicOrdering::Acquire,
            ) {
                Ok(_) => return next,
                Err(actual) => cur = actual,
            }
        }
    }
}

#[inline(always)]
pub(crate) fn canonical_f64_bits(v: f64) -> u64 {
    if v == 0.0 {
        0.0f64.to_bits()
    } else if v.is_nan() {
        f64::NAN.to_bits()
    } else {
        v.to_bits()
    }
}

#[inline(always)]
pub(crate) fn cmp_f64_canonical(a: f64, b: f64) -> Ordering {
    f64::from_bits(canonical_f64_bits(a)).total_cmp(&f64::from_bits(canonical_f64_bits(b)))
}

#[inline(always)]
pub(crate) fn hash_u64(v: u64, seed: u64) -> u64 {
    // Rapid 64-bit avalanche mix (wyhash/splitmix64 style), 3 ops.
    let mut x = v ^ seed;
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

#[inline(always)]
pub(crate) fn cmp_term_bytes(a: &[u8], b: &[u8]) -> Ordering {
    // Canonical Term encoding starts with a 1-byte type tag ordered by Erlang term order;
    // lexicographical byte order matches tag order and deterministic payload order.
    a.cmp(b)
}

impl RowPayload {
    /// Construct a `RowPayload` matching `schema` from fixed words and var `SmallBytes`.
    #[inline]
    pub fn build(schema: &RowSchema, fixed: &[u64], vars: &[SmallBytes]) -> Result<Self, EtsError> {
        if fixed.len() != schema.fixed_count || vars.len() != schema.var_count {
            return Err(EtsError::RowShapeMismatch);
        }
        if schema.var_count == 0 && schema.fixed_count <= 4 {
            let mut buf = [0u64; 4];
            buf[..fixed.len()].copy_from_slice(fixed);
            Ok(Self::InlineFixed(buf))
        } else if schema.var_count == 1 && schema.fixed_count <= 3 {
            let mut buf = [0u64; 3];
            buf[..fixed.len()].copy_from_slice(fixed);
            Ok(Self::InlineMixed { fixed: buf, var0: vars[0].clone() })
        } else {
            Ok(Self::Heap(Arc::new(HeapRow {
                fixed: fixed.to_vec().into_boxed_slice(),
                vars: vars.to_vec().into_boxed_slice(),
            })))
        }
    }

    /// Zero-overhead constructor for pure-scalar rows (`<= 4` fixed cols, `0` var cols).
    #[inline(always)]
    pub const fn from_inline_fixed(words: [u64; 4]) -> Self {
        Self::InlineFixed(words)
    }

    /// Zero-overhead constructor for mixed rows (`<= 2` fixed cols, `1` var col).
    #[inline(always)]
    pub const fn from_inline_mixed(fixed: [u64; 3], var0: SmallBytes) -> Self {
        Self::InlineMixed { fixed, var0 }
    }

    #[inline(always)]
    pub fn fixed_at(&self, slot: usize) -> u64 {
        match self {
            Self::InlineFixed(arr) => arr[slot],
            Self::InlineMixed { fixed, .. } => fixed[slot],
            Self::Heap(h) => h.fixed[slot],
        }
    }

    #[inline(always)]
    pub fn fixed_mut(&mut self, slot: usize) -> &mut u64 {
        match self {
            Self::InlineFixed(arr) => &mut arr[slot],
            Self::InlineMixed { fixed, .. } => &mut fixed[slot],
            Self::Heap(h) => &mut Arc::make_mut(h).fixed[slot],
        }
    }

    #[inline(always)]
    pub fn var_at(&self, slot: usize) -> &SmallBytes {
        match self {
            Self::InlineMixed { var0, .. } => {
                debug_assert_eq!(slot, 0);
                var0
            }
            Self::Heap(h) => &h.vars[slot],
            Self::InlineFixed(_) => unreachable!("InlineFixed row has no var columns"),
        }
    }

    #[inline(always)]
    pub fn var_mut(&mut self, slot: usize) -> &mut SmallBytes {
        match self {
            Self::InlineMixed { var0, .. } => {
                debug_assert_eq!(slot, 0);
                var0
            }
            Self::Heap(h) => &mut Arc::make_mut(h).vars[slot],
            Self::InlineFixed(_) => unreachable!("InlineFixed row has no var columns"),
        }
    }

    /// Read a single column value without cloning unrelated columns.
    #[inline]
    pub fn get_col(&self, schema: &RowSchema, col: usize) -> Result<CellValue, EtsError> {
        let desc = schema.col_desc(col)?;
        Ok(match desc.slot {
            ColSlot::Fixed { slot, .. } => CellValue::Scalar(self.fixed_at(slot as usize)),
            ColSlot::Var { slot, .. } => CellValue::Bytes(self.var_at(slot as usize).clone()),
        })
    }

    /// Mutate a single non-key column in place (COW if `Heap` row is shared).
    #[inline]
    pub fn set_col(
        &mut self,
        schema: &RowSchema,
        col: usize,
        val: CellValue,
    ) -> Result<(), EtsError> {
        if schema.is_key_col(col) {
            return Err(EtsError::ImmutableKeyColumn(col));
        }
        let desc = schema.col_desc(col)?;
        match (desc.slot, val) {
            (ColSlot::Fixed { slot, .. }, CellValue::Scalar(v)) => {
                *self.fixed_mut(slot as usize) = v;
                Ok(())
            }
            (ColSlot::Var { slot, .. }, CellValue::Bytes(b)) => {
                *self.var_mut(slot as usize) = b;
                Ok(())
            }
            _ => Err(EtsError::TypeMismatch { col }),
        }
    }

    /// Apply an atomic `CounterOp` in place to an integer column.
    #[inline]
    pub fn apply_counter(&mut self, schema: &RowSchema, op: CounterOp) -> Result<i64, EtsError> {
        if schema.is_key_col(op.col) {
            return Err(EtsError::ImmutableKeyColumn(op.col));
        }
        let desc = schema.col_desc(op.col)?;
        let (slot, kind) = match desc.slot {
            ColSlot::Fixed { slot, kind: kind @ (ScalarKind::I64 | ScalarKind::U64) } => {
                (slot as usize, kind)
            }
            _ => return Err(EtsError::NotACounterColumn(op.col)),
        };

        let cell = self.fixed_mut(slot);
        match kind {
            ScalarKind::I64 => {
                let cur = *cell as i64;
                let mut next = cur.checked_add(op.delta).ok_or(EtsError::Overflow)?;
                if let Some((threshold, set_val)) = op.threshold {
                    if (op.delta >= 0 && next > threshold) || (op.delta < 0 && next < threshold) {
                        next = set_val;
                    }
                }
                *cell = next as u64;
                Ok(next)
            }
            ScalarKind::U64 => {
                let cur = *cell;
                let next_u64 = if op.delta >= 0 {
                    cur.checked_add(op.delta as u64).ok_or(EtsError::Overflow)?
                } else {
                    cur.checked_sub(op.delta.unsigned_abs()).ok_or(EtsError::Overflow)?
                };
                let mut next_i64 = i64::try_from(next_u64).map_err(|_| EtsError::Overflow)?;
                if let Some((threshold, set_val)) = op.threshold {
                    if (op.delta >= 0 && next_i64 > threshold)
                        || (op.delta < 0 && next_i64 < threshold)
                    {
                        if set_val < 0 {
                            return Err(EtsError::Overflow);
                        }
                        next_i64 = set_val;
                    }
                }
                *cell = next_i64 as u64;
                Ok(next_i64)
            }
            _ => unreachable!(),
        }
    }

    /// Compute hash of this row's primary key(s).
    #[inline]
    pub fn hash_key(&self, schema: &RowSchema, hasher: &FastBuildHasher, seed: u64) -> u64 {
        match &schema.key_kind {
            KeyKind::SingleU64 { slot } | KeyKind::SingleI64 { slot } => {
                hash_u64(self.fixed_at(*slot as usize), seed)
            }
            KeyKind::SingleF64 { slot } => {
                let bits = canonical_f64_bits(f64::from_bits(self.fixed_at(*slot as usize)));
                hash_u64(bits, seed)
            }
            KeyKind::SingleBytes { slot } | KeyKind::SingleTerm { slot } => {
                let mut h = hasher.build_hasher();
                h.write(self.var_at(*slot as usize).as_slice());
                h.finish()
            }
            KeyKind::Tuple(descs) => {
                let mut h = hasher.build_hasher();
                for desc in descs.iter() {
                    match desc.slot {
                        ColSlot::Fixed { slot, kind: ScalarKind::F64 } => {
                            let bits =
                                canonical_f64_bits(f64::from_bits(self.fixed_at(slot as usize)));
                            h.write_u64(bits);
                        }
                        ColSlot::Fixed { slot, .. } => h.write_u64(self.fixed_at(slot as usize)),
                        ColSlot::Var { slot, .. } => {
                            let b = self.var_at(slot as usize).as_slice();
                            h.write_usize(b.len());
                            h.write(b);
                        }
                    }
                }
                h.finish()
            }
        }
    }

    /// Compare this row's primary key against a borrowed `KeyRef`.
    #[inline]
    pub fn key_eq_ref(&self, schema: &RowSchema, key: KeyRef<'_>) -> bool {
        match (&schema.key_kind, key) {
            (KeyKind::SingleU64 { slot }, KeyRef::U64(k)) => self.fixed_at(*slot as usize) == k,
            (KeyKind::SingleI64 { slot }, KeyRef::I64(k)) => {
                self.fixed_at(*slot as usize) as i64 == k
            }
            (KeyKind::SingleF64 { slot }, KeyRef::F64(k)) => {
                canonical_f64_bits(f64::from_bits(self.fixed_at(*slot as usize)))
                    == canonical_f64_bits(k)
            }
            (KeyKind::SingleBytes { slot }, KeyRef::Bytes(k)) => {
                self.var_at(*slot as usize).eq_slice(k)
            }
            (KeyKind::SingleTerm { slot }, KeyRef::Term(k)) => {
                self.var_at(*slot as usize).eq_slice(k)
            }
            (KeyKind::Tuple(descs), KeyRef::Tuple(atoms)) if descs.len() == atoms.len() => {
                for (desc, &atom) in descs.iter().zip(atoms.iter()) {
                    let eq = match (desc.slot, atom) {
                        (ColSlot::Fixed { slot, kind: ScalarKind::I64 }, KeyAtom::I64(v)) => {
                            self.fixed_at(slot as usize) as i64 == v
                        }
                        (ColSlot::Fixed { slot, kind: ScalarKind::F64 }, KeyAtom::F64(v)) => {
                            canonical_f64_bits(f64::from_bits(self.fixed_at(slot as usize)))
                                == canonical_f64_bits(v)
                        }
                        (ColSlot::Fixed { slot, .. }, KeyAtom::U64(v)) => {
                            self.fixed_at(slot as usize) == v
                        }
                        (ColSlot::Var { slot, kind: VarKind::Term }, KeyAtom::Term(b)) => {
                            self.var_at(slot as usize).eq_slice(b)
                        }
                        (ColSlot::Var { slot, .. }, KeyAtom::Bytes(b)) => {
                            self.var_at(slot as usize).eq_slice(b)
                        }
                        _ => false,
                    };
                    if !eq {
                        return false;
                    }
                }
                true
            }
            _ => false,
        }
    }

    /// Compare primary keys of two rows.
    #[inline]
    pub fn key_eq_row(&self, schema: &RowSchema, other: &Self) -> bool {
        match &schema.key_kind {
            KeyKind::SingleU64 { slot } | KeyKind::SingleI64 { slot } => {
                self.fixed_at(*slot as usize) == other.fixed_at(*slot as usize)
            }
            KeyKind::SingleF64 { slot } => {
                canonical_f64_bits(f64::from_bits(self.fixed_at(*slot as usize)))
                    == canonical_f64_bits(f64::from_bits(other.fixed_at(*slot as usize)))
            }
            KeyKind::SingleBytes { slot } | KeyKind::SingleTerm { slot } => {
                self.var_at(*slot as usize) == other.var_at(*slot as usize)
            }
            KeyKind::Tuple(descs) => {
                for desc in descs.iter() {
                    let eq = match desc.slot {
                        ColSlot::Fixed { slot, kind: ScalarKind::F64 } => {
                            canonical_f64_bits(f64::from_bits(self.fixed_at(slot as usize)))
                                == canonical_f64_bits(f64::from_bits(other.fixed_at(slot as usize)))
                        }
                        ColSlot::Fixed { slot, .. } => {
                            self.fixed_at(slot as usize) == other.fixed_at(slot as usize)
                        }
                        ColSlot::Var { slot, .. } => {
                            self.var_at(slot as usize).as_slice()
                                == other.var_at(slot as usize).as_slice()
                        }
                    };
                    if !eq {
                        return false;
                    }
                }
                true
            }
        }
    }

    /// Total order comparison of this row's key against `KeyRef` (used by `EtsOrderedSet`).
    #[inline]
    pub fn key_cmp_ref(&self, schema: &RowSchema, key: KeyRef<'_>) -> Ordering {
        match (&schema.key_kind, key) {
            (KeyKind::SingleU64 { slot }, KeyRef::U64(k)) => {
                self.fixed_at(*slot as usize).cmp(&k)
            }
            (KeyKind::SingleI64 { slot }, KeyRef::I64(k)) => {
                (self.fixed_at(*slot as usize) as i64).cmp(&k)
            }
            (KeyKind::SingleF64 { slot }, KeyRef::F64(k)) => {
                cmp_f64_canonical(f64::from_bits(self.fixed_at(*slot as usize)), k)
            }
            (KeyKind::SingleBytes { slot }, KeyRef::Bytes(k)) => {
                self.var_at(*slot as usize).as_slice().cmp(k)
            }
            (KeyKind::SingleTerm { slot }, KeyRef::Term(k)) => {
                cmp_term_bytes(self.var_at(*slot as usize).as_slice(), k)
            }
            (KeyKind::Tuple(descs), KeyRef::Tuple(atoms)) => {
                for (desc, &atom) in descs.iter().zip(atoms.iter()) {
                    let ord = match (desc.slot, atom) {
                        (ColSlot::Fixed { slot, kind: ScalarKind::I64 }, KeyAtom::I64(v)) => {
                            (self.fixed_at(slot as usize) as i64).cmp(&v)
                        }
                        (ColSlot::Fixed { slot, kind: ScalarKind::F64 }, KeyAtom::F64(v)) => {
                            cmp_f64_canonical(f64::from_bits(self.fixed_at(slot as usize)), v)
                        }
                        (ColSlot::Fixed { slot, .. }, KeyAtom::U64(v)) => {
                            self.fixed_at(slot as usize).cmp(&v)
                        }
                        (ColSlot::Var { slot, kind: VarKind::Term }, KeyAtom::Term(b)) => {
                            cmp_term_bytes(self.var_at(slot as usize).as_slice(), b)
                        }
                        (ColSlot::Var { slot, .. }, KeyAtom::Bytes(b)) => {
                            self.var_at(slot as usize).as_slice().cmp(b)
                        }
                        _ => Ordering::Equal,
                    };
                    if ord != Ordering::Equal {
                        return ord;
                    }
                }
                descs.len().cmp(&atoms.len())
            }
            _ => Ordering::Equal,
        }
    }

    /// Total order comparison of primary keys between two rows (used by `EtsOrderedSet`).
    #[inline]
    pub fn key_cmp_row(&self, schema: &RowSchema, other: &Self) -> Ordering {
        match &schema.key_kind {
            KeyKind::SingleU64 { slot } => {
                self.fixed_at(*slot as usize).cmp(&other.fixed_at(*slot as usize))
            }
            KeyKind::SingleI64 { slot } => {
                (self.fixed_at(*slot as usize) as i64).cmp(&(other.fixed_at(*slot as usize) as i64))
            }
            KeyKind::SingleF64 { slot } => cmp_f64_canonical(f64::from_bits(self.fixed_at(*slot as usize)), f64::from_bits(other.fixed_at(*slot as usize))),
            KeyKind::SingleBytes { slot } => {
                self.var_at(*slot as usize).as_slice().cmp(other.var_at(*slot as usize).as_slice())
            }
            KeyKind::SingleTerm { slot } => cmp_term_bytes(
                self.var_at(*slot as usize).as_slice(),
                other.var_at(*slot as usize).as_slice(),
            ),
            KeyKind::Tuple(descs) => {
                for desc in descs.iter() {
                    let ord = match desc.slot {
                        ColSlot::Fixed { slot, kind: ScalarKind::I64 } => {
                            (self.fixed_at(slot as usize) as i64)
                                .cmp(&(other.fixed_at(slot as usize) as i64))
                        }
                        ColSlot::Fixed { slot, kind: ScalarKind::F64 } => {
                            cmp_f64_canonical(f64::from_bits(self.fixed_at(slot as usize)), f64::from_bits(other.fixed_at(slot as usize)))
                        }
                        ColSlot::Fixed { slot, .. } => {
                            self.fixed_at(slot as usize).cmp(&other.fixed_at(slot as usize))
                        }
                        ColSlot::Var { slot, kind: VarKind::Term } => cmp_term_bytes(
                            self.var_at(slot as usize).as_slice(),
                            other.var_at(slot as usize).as_slice(),
                        ),
                        ColSlot::Var { slot, .. } => self
                            .var_at(slot as usize)
                            .as_slice()
                            .cmp(other.var_at(slot as usize).as_slice()),
                    };
                    if ord != Ordering::Equal {
                        return ord;
                    }
                }
                Ordering::Equal
            }
        }
    }

    /// Exact whole-row equality across all columns (used by `EtsBag` dedup and `delete_object`).
    #[inline]
    pub fn row_eq(&self, schema: &RowSchema, other: &Self) -> bool {
        let has_f64 = schema.cols.iter().any(|c| matches!(c.slot, ColSlot::Fixed { kind: ScalarKind::F64, .. }));
        if has_f64 {
            for c in &schema.cols {
                match c.slot {
                    ColSlot::Fixed { slot, kind: ScalarKind::F64 } => {
                        let a = canonical_f64_bits(f64::from_bits(self.fixed_at(slot as usize)));
                        let b = canonical_f64_bits(f64::from_bits(other.fixed_at(slot as usize)));
                        if a != b {
                            return false;
                        }
                    }
                    ColSlot::Fixed { slot, .. } => {
                        if self.fixed_at(slot as usize) != other.fixed_at(slot as usize) {
                            return false;
                        }
                    }
                    ColSlot::Var { slot, .. } => {
                        if self.var_at(slot as usize) != other.var_at(slot as usize) {
                            return false;
                        }
                    }
                }
            }
            return true;
        }
        match (self, other) {
            (Self::InlineFixed(a), Self::InlineFixed(b)) => {
                a[..schema.fixed_count] == b[..schema.fixed_count]
            }
            (
                Self::InlineMixed { fixed: fa, var0: va },
                Self::InlineMixed { fixed: fb, var0: vb },
            ) => fa[..schema.fixed_count] == fb[..schema.fixed_count] && va == vb,
            (Self::Heap(a), Self::Heap(b)) => {
                Arc::ptr_eq(a, b)
                    || (a.fixed == b.fixed
                        && a.vars
                            .iter()
                            .zip(b.vars.iter())
                            .all(|(x, y)| x == y))
            }
            _ => false,
        }
    }

    /// Whole-row hash for large-bucket `EtsBag` deduplication.
    #[inline]
    pub fn hash_whole_row(&self, schema: &RowSchema, hasher: &FastBuildHasher) -> u64 {
        let mut h = hasher.build_hasher();
        for c in &schema.cols {
            if let ColSlot::Fixed { slot, kind } = c.slot {
                let bits = self.fixed_at(slot as usize);
                let canon = if kind == ScalarKind::F64 {
                    canonical_f64_bits(f64::from_bits(bits))
                } else {
                    bits
                };
                h.write_u64(canon);
            }
        }
        for i in 0..schema.var_count {
            let b = self.var_at(i).as_slice();
            h.write_usize(b.len());
            h.write(b);
        }
        h.finish()
    }

    /// Approximate heap + inline memory footprint in bytes for `EtsInfo`.
    #[inline]
    pub fn approx_bytes(&self) -> usize {
        match self {
            Self::InlineFixed(_) => std::mem::size_of::<RowEntry>(),
            Self::InlineMixed { var0, .. } => {
                std::mem::size_of::<RowEntry>() + if var0.is_inline() { 0 } else { var0.len() }
            }
            Self::Heap(h) => {
                let var_heap: usize = h.vars.iter().map(|v| if v.is_inline() { 0 } else { v.len() }).sum();
                std::mem::size_of::<RowEntry>()
                    + std::mem::size_of::<HeapRow>()
                    + h.fixed.len() * std::mem::size_of::<u64>()
                    + h.vars.len() * std::mem::size_of::<SmallBytes>()
                    + var_heap
            }
        }
    }
}


#[inline]
pub(crate) fn row_key_eq_ref<R: RowView>(row: &R, schema: &RowSchema, key: KeyRef<'_>) -> bool {
    match (&schema.key_kind, key) {
        (KeyKind::SingleU64 { slot }, KeyRef::U64(k)) => row.fixed_at(*slot as usize) == k,
        (KeyKind::SingleI64 { slot }, KeyRef::I64(k)) => row.fixed_at(*slot as usize) as i64 == k,
        (KeyKind::SingleF64 { slot }, KeyRef::F64(k)) => {
            canonical_f64_bits(f64::from_bits(row.fixed_at(*slot as usize)))
                == canonical_f64_bits(k)
        }
        (KeyKind::SingleBytes { slot }, KeyRef::Bytes(k)) => {
            row.var_at(*slot as usize).eq_slice(k)
        }
        (KeyKind::SingleTerm { slot }, KeyRef::Term(k)) => {
            row.var_at(*slot as usize).eq_slice(k)
        }
        (KeyKind::Tuple(descs), KeyRef::Tuple(atoms)) if descs.len() == atoms.len() => {
            for (desc, &atom) in descs.iter().zip(atoms.iter()) {
                let eq = match (desc.slot, atom) {
                    (ColSlot::Fixed { slot, kind: ScalarKind::I64 }, KeyAtom::I64(v)) => {
                        row.fixed_at(slot as usize) as i64 == v
                    }
                    (ColSlot::Fixed { slot, kind: ScalarKind::F64 }, KeyAtom::F64(v)) => {
                        canonical_f64_bits(f64::from_bits(row.fixed_at(slot as usize)))
                            == canonical_f64_bits(v)
                    }
                    (ColSlot::Fixed { slot, .. }, KeyAtom::U64(v)) => {
                        row.fixed_at(slot as usize) == v
                    }
                    (ColSlot::Var { slot, kind: VarKind::Term }, KeyAtom::Term(b)) => {
                        row.var_at(slot as usize).eq_slice(b)
                    }
                    (ColSlot::Var { slot, .. }, KeyAtom::Bytes(b)) => {
                        row.var_at(slot as usize).eq_slice(b)
                    }
                    _ => false,
                };
                if !eq {
                    return false;
                }
            }
            true
        }
        _ => false,
    }
}

#[inline]
pub(crate) fn row_key_eq_row<A: RowView, B: RowView>(a: &A, schema: &RowSchema, b: &B) -> bool {
    match &schema.key_kind {
        KeyKind::SingleU64 { slot } | KeyKind::SingleI64 { slot } => {
            a.fixed_at(*slot as usize) == b.fixed_at(*slot as usize)
        }
        KeyKind::SingleF64 { slot } => {
            canonical_f64_bits(f64::from_bits(a.fixed_at(*slot as usize)))
                == canonical_f64_bits(f64::from_bits(b.fixed_at(*slot as usize)))
        }
        KeyKind::SingleBytes { slot } | KeyKind::SingleTerm { slot } => {
            a.var_at(*slot as usize) == b.var_at(*slot as usize)
        }
        KeyKind::Tuple(descs) => {
            for desc in descs.iter() {
                let eq = match desc.slot {
                    ColSlot::Fixed { slot, kind: ScalarKind::F64 } => {
                        canonical_f64_bits(f64::from_bits(a.fixed_at(slot as usize)))
                            == canonical_f64_bits(f64::from_bits(b.fixed_at(slot as usize)))
                    }
                    ColSlot::Fixed { slot, .. } => {
                        a.fixed_at(slot as usize) == b.fixed_at(slot as usize)
                    }
                    ColSlot::Var { slot, .. } => {
                        a.var_at(slot as usize).as_slice() == b.var_at(slot as usize).as_slice()
                    }
                };
                if !eq {
                    return false;
                }
            }
            true
        }
    }
}

#[inline]
pub(crate) fn row_key_cmp_ref<R: RowView>(row: &R, schema: &RowSchema, key: KeyRef<'_>) -> Ordering {
    match (&schema.key_kind, key) {
        (KeyKind::SingleU64 { slot }, KeyRef::U64(k)) => row.fixed_at(*slot as usize).cmp(&k),
        (KeyKind::SingleI64 { slot }, KeyRef::I64(k)) => {
            (row.fixed_at(*slot as usize) as i64).cmp(&k)
        }
        (KeyKind::SingleF64 { slot }, KeyRef::F64(k)) => {
            cmp_f64_canonical(f64::from_bits(row.fixed_at(*slot as usize)), k)
        }
        (KeyKind::SingleBytes { slot }, KeyRef::Bytes(k)) => {
            row.var_at(*slot as usize).as_slice().cmp(k)
        }
        (KeyKind::SingleTerm { slot }, KeyRef::Term(k)) => {
            cmp_term_bytes(row.var_at(*slot as usize).as_slice(), k)
        }
        (KeyKind::Tuple(descs), KeyRef::Tuple(atoms)) => {
            for (desc, &atom) in descs.iter().zip(atoms.iter()) {
                let ord = match (desc.slot, atom) {
                    (ColSlot::Fixed { slot, kind: ScalarKind::I64 }, KeyAtom::I64(v)) => {
                        (row.fixed_at(slot as usize) as i64).cmp(&v)
                    }
                    (ColSlot::Fixed { slot, kind: ScalarKind::F64 }, KeyAtom::F64(v)) => {
                        cmp_f64_canonical(f64::from_bits(row.fixed_at(slot as usize)), v)
                    }
                    (ColSlot::Fixed { slot, .. }, KeyAtom::U64(v)) => {
                        row.fixed_at(slot as usize).cmp(&v)
                    }
                    (ColSlot::Var { slot, kind: VarKind::Term }, KeyAtom::Term(b)) => {
                        cmp_term_bytes(row.var_at(slot as usize).as_slice(), b)
                    }
                    (ColSlot::Var { slot, .. }, KeyAtom::Bytes(b)) => {
                        row.var_at(slot as usize).as_slice().cmp(b)
                    }
                    _ => Ordering::Less,
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            descs.len().cmp(&atoms.len())
        }
        _ => Ordering::Less,
    }
}

#[inline]
pub(crate) fn row_key_cmp_row<A: RowView, B: RowView>(a: &A, schema: &RowSchema, b: &B) -> Ordering {
    match &schema.key_kind {
        KeyKind::SingleU64 { slot } => a.fixed_at(*slot as usize).cmp(&b.fixed_at(*slot as usize)),
        KeyKind::SingleI64 { slot } => {
            (a.fixed_at(*slot as usize) as i64).cmp(&(b.fixed_at(*slot as usize) as i64))
        }
        KeyKind::SingleF64 { slot } => cmp_f64_canonical(f64::from_bits(a.fixed_at(*slot as usize)), f64::from_bits(b.fixed_at(*slot as usize))),
        KeyKind::SingleBytes { slot } => {
            a.var_at(*slot as usize).as_slice().cmp(b.var_at(*slot as usize).as_slice())
        }
        KeyKind::SingleTerm { slot } => cmp_term_bytes(
            a.var_at(*slot as usize).as_slice(),
            b.var_at(*slot as usize).as_slice(),
        ),
        KeyKind::Tuple(descs) => {
            for desc in descs.iter() {
                let ord = match desc.slot {
                    ColSlot::Fixed { slot, kind: ScalarKind::I64 } => {
                        (a.fixed_at(slot as usize) as i64)
                            .cmp(&(b.fixed_at(slot as usize) as i64))
                    }
                    ColSlot::Fixed { slot, kind: ScalarKind::F64 } => {
                        cmp_f64_canonical(f64::from_bits(a.fixed_at(slot as usize)), f64::from_bits(b.fixed_at(slot as usize)))
                    }
                    ColSlot::Fixed { slot, .. } => {
                        a.fixed_at(slot as usize).cmp(&b.fixed_at(slot as usize))
                    }
                    ColSlot::Var { slot, kind: VarKind::Term } => cmp_term_bytes(
                        a.var_at(slot as usize).as_slice(),
                        b.var_at(slot as usize).as_slice(),
                    ),
                    ColSlot::Var { slot, .. } => a
                        .var_at(slot as usize)
                        .as_slice()
                        .cmp(b.var_at(slot as usize).as_slice()),
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            Ordering::Equal
        }
    }
}

impl KeyRef<'_> {
    /// Compute hash of a borrowed `KeyRef`, guaranteed identical to `RowPayload::hash_key`.
    #[inline]
    pub fn hash(&self, schema: &RowSchema, hasher: &FastBuildHasher, seed: u64) -> Result<u64, EtsError> {
        match (&schema.key_kind, *self) {
            (KeyKind::SingleU64 { .. }, Self::U64(k)) => Ok(hash_u64(k, seed)),
            (KeyKind::SingleI64 { .. }, Self::I64(k)) => Ok(hash_u64(k as u64, seed)),
            (KeyKind::SingleF64 { .. }, Self::F64(k)) => Ok(hash_u64(canonical_f64_bits(k), seed)),
            (KeyKind::SingleBytes { .. }, Self::Bytes(k))
            | (KeyKind::SingleTerm { .. }, Self::Term(k)) => {
                let mut h = hasher.build_hasher();
                h.write(k);
                Ok(h.finish())
            }
            (KeyKind::Tuple(descs), Self::Tuple(atoms)) if descs.len() == atoms.len() => {
                let mut h = hasher.build_hasher();
                for (desc, &atom) in descs.iter().zip(atoms.iter()) {
                    match (desc.slot, atom) {
                        (ColSlot::Fixed { kind: ScalarKind::I64, .. }, KeyAtom::I64(v)) => {
                            h.write_u64(v as u64);
                        }
                        (ColSlot::Fixed { kind: ScalarKind::F64, .. }, KeyAtom::F64(v)) => {
                            h.write_u64(canonical_f64_bits(v));
                        }
                        (ColSlot::Fixed { .. }, KeyAtom::U64(v)) => h.write_u64(v),
                        (ColSlot::Var { kind: VarKind::Term, .. }, KeyAtom::Term(b)) => {
                            h.write_usize(b.len());
                            h.write(b);
                        }
                        (ColSlot::Var { .. }, KeyAtom::Bytes(b)) => {
                            h.write_usize(b.len());
                            h.write(b);
                        }
                        _ => return Err(EtsError::KeyKindMismatch),
                    }
                }
                Ok(h.finish())
            }
            _ => Err(EtsError::KeyKindMismatch),
        }
    }
}
