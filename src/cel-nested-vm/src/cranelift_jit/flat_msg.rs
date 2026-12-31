//! Compact zero-`Value`-tree cross-mailbox payload for Cranelift JIT `DirectSend`.
//!
//! When an actor running in Cranelift JIT sends a flat struct/tuple with strings,
//! a small `Vec<T>` (e.g. `Vec<Term>`), or a small `Map<scalar, T>` (e.g. `Map<atom, Term>`)
//! to another local actor, this module packs the raw JIT slot words and inline strings
//! into a single `Box<FlatJitPayload>` without materializing intermediate `Value` trees,
//! `Box<Value>` payloads, `String` clones (for `<= 23`-byte strings), or `OrderedMap`s.
//!
//! If the receiving actor cannot take the direct JIT fast path (e.g. mailbox quota,
//! hot code upgrade, paused/suspended frame, or non-JIT handler), `into_direct_args()`
//! lazily reconstructs the exact `DirectArgs` (`Value` tree) from the compile-time
//! `FlatMsgDesc`.

use std::ops::Range;
use std::sync::Arc;

use celc_mir::atom::AtomId;
use celc_mir::ordered_map::OrderedMap;
use celc_mir::sum_layout::{FloatKind, FloatValue, Value, ValueShape};

use super::map::JitMap;
use super::text::{self, BORROWED_TEXT_TAG};
use super::{decode_value, is_heap_carrier, is_json_shape, slot_count, JitContext};
use crate::owned_async::DirectArgs;

pub(crate) const FLAT_MAX_WORDS: usize = 24;
pub(crate) const FLAT_OVERFLOW_MAX_WORDS: usize = 4096;
pub(crate) const FLAT_MAX_TEXTS: usize = 8;

/// Inline-first immutable UTF-8 string (24 bytes, zero heap alloc for `<= 23` bytes).
pub(crate) enum FlatText {
    Inline { len: u8, bytes: [u8; 23] },
    Heap(Box<str>),
}

impl FlatText {
    pub(crate) const EMPTY: Self = Self::Inline {
        len: 0,
        bytes: [0; 23],
    };

    #[allow(dead_code)]
    #[inline]
    pub(crate) fn from_str(s: &str) -> Self {
        let b = s.as_bytes();
        if b.len() <= 23 {
            let mut bytes = [0u8; 23];
            bytes[..b.len()].copy_from_slice(b);
            Self::Inline {
                len: b.len() as u8,
                bytes,
            }
        } else {
            Self::Heap(Box::from(s))
        }
    }

    #[inline]
    pub(crate) fn set_str(&mut self, s: &str) {
        let b = s.as_bytes();
        if b.len() <= 23 {
            match self {
                Self::Inline { len, bytes } => {
                    bytes[..b.len()].copy_from_slice(b);
                    *len = b.len() as u8;
                }
                Self::Heap(_) => {
                    let mut bytes = [0u8; 23];
                    bytes[..b.len()].copy_from_slice(b);
                    *self = Self::Inline {
                        len: b.len() as u8,
                        bytes,
                    };
                }
            }
        } else {
            *self = Self::Heap(Box::from(s));
        }
    }

    #[inline]
    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::Inline { len, bytes } => {
                // SAFETY: constructed exclusively from valid `&str` in `from_str` or `EMPTY`.
                unsafe { std::str::from_utf8_unchecked(&bytes[..*len as usize]) }
            }
            Self::Heap(s) => s,
        }
    }
}

/// Compile-time descriptor of where `Text`/`HeapText` handles live inside flat `[u64]` slots.
pub(crate) enum FlatShapeWalk {
    NoTexts,
    TextAt(u16),
    OptionalTextAt(u16),
    FixedTexts(Box<[u16]>),
    Tagged {
        tag_offset: u16,
        variants: Box<[FlatShapeWalk]>,
    },
    Seq(Box<[FlatShapeWalk]>),
}

impl FlatShapeWalk {
    pub(crate) fn compile(shape: &ValueShape, base: u16) -> Option<Self> {
        match shape {
            ValueShape::I64
            | ValueShape::U64
            | ValueShape::Wide(_)
            | ValueShape::Narrow(_)
            | ValueShape::Float(_)
            | ValueShape::Bool
            | ValueShape::Char
            | ValueShape::Atom => Some(Self::NoTexts),
            ValueShape::Text | ValueShape::HeapText => Some(Self::TextAt(base)),
            ValueShape::Struct { fields, .. } if !is_heap_carrier(shape) && !is_json_shape(shape) => {
                let mut cursor = base;
                let mut fixed = Vec::new();
                let mut dynamic = Vec::new();
                for (_, fs) in fields {
                    let w = slot_count(fs)?;
                    let sub = Self::compile(fs, cursor)?;
                    match sub {
                        Self::NoTexts => {}
                        Self::TextAt(off) => fixed.push(off),
                        Self::FixedTexts(offs) => fixed.extend_from_slice(&offs),
                        other => dynamic.push(other),
                    }
                    cursor = cursor.checked_add(u16::try_from(w).ok()?)?;
                }
                if dynamic.is_empty() {
                    match fixed.len() {
                        0 => Some(Self::NoTexts),
                        1 => Some(Self::TextAt(fixed[0])),
                        _ => Some(Self::FixedTexts(fixed.into_boxed_slice())),
                    }
                } else {
                    if !fixed.is_empty() {
                        if fixed.len() == 1 {
                            dynamic.push(Self::TextAt(fixed[0]));
                        } else {
                            dynamic.push(Self::FixedTexts(fixed.into_boxed_slice()));
                        }
                    }
                    Some(Self::Seq(dynamic.into_boxed_slice()))
                }
            }
            ValueShape::Array(elem, len) if super::is_inline_array(elem, *len) => {
                let w = slot_count(elem)?;
                let mut cursor = base;
                let mut fixed = Vec::new();
                let mut dynamic = Vec::new();
                for _ in 0..*len {
                    let sub = Self::compile(elem, cursor)?;
                    match sub {
                        Self::NoTexts => {}
                        Self::TextAt(off) => fixed.push(off),
                        Self::FixedTexts(offs) => fixed.extend_from_slice(&offs),
                        other => dynamic.push(other),
                    }
                    cursor = cursor.checked_add(u16::try_from(w).ok()?)?;
                }
                if dynamic.is_empty() {
                    match fixed.len() {
                        0 => Some(Self::NoTexts),
                        1 => Some(Self::TextAt(fixed[0])),
                        _ => Some(Self::FixedTexts(fixed.into_boxed_slice())),
                    }
                } else {
                    if !fixed.is_empty() {
                        if fixed.len() == 1 {
                            dynamic.push(Self::TextAt(fixed[0]));
                        } else {
                            dynamic.push(Self::FixedTexts(fixed.into_boxed_slice()));
                        }
                    }
                    Some(Self::Seq(dynamic.into_boxed_slice()))
                }
            }
            ValueShape::Option(inner) => {
                if super::has_u64_max_niche(inner) {
                    return match inner.as_ref() {
                        ValueShape::Text | ValueShape::HeapText => Some(Self::OptionalTextAt(base)),
                        _ => None,
                    };
                }
                if super::is_niche_bool_option_inner(inner) {
                    return Some(Self::NoTexts);
                }
                let some_walk = Self::compile(inner, base.checked_add(1)?)?;
                if matches!(some_walk, Self::NoTexts) {
                    Some(Self::NoTexts)
                } else {
                    Some(Self::Tagged {
                        tag_offset: base,
                        variants: vec![Self::NoTexts, some_walk].into_boxed_slice(),
                    })
                }
            }
            ValueShape::Result(ok, err) => {
                let ok_walk = Self::compile(ok, base.checked_add(1)?)?;
                let err_walk = Self::compile(err, base.checked_add(1)?)?;
                if matches!(ok_walk, Self::NoTexts) && matches!(err_walk, Self::NoTexts) {
                    Some(Self::NoTexts)
                } else {
                    Some(Self::Tagged {
                        tag_offset: base,
                        variants: vec![ok_walk, err_walk].into_boxed_slice(),
                    })
                }
            }
            ValueShape::Enum { variants, .. } => {
                if super::has_indirect_enum_variant(shape) {
                    return None;
                }
                let mut compiled = Vec::with_capacity(variants.len());
                let mut any_text = false;
                for (_, payload) in variants {
                    let w = match payload {
                        Some(ps) => Self::compile(ps, base.checked_add(1)?)?,
                        None => Self::NoTexts,
                    };
                    if !matches!(w, Self::NoTexts) {
                        any_text = true;
                    }
                    compiled.push(w);
                }
                if !any_text {
                    Some(Self::NoTexts)
                } else {
                    Some(Self::Tagged {
                        tag_offset: base,
                        variants: compiled.into_boxed_slice(),
                    })
                }
            }
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn extract_texts(
        &self,
        ctx: &JitContext,
        words: &mut [u64],
        base: usize,
        texts: &mut [FlatText; FLAT_MAX_TEXTS],
        texts_len: &mut u8,
    ) -> Option<()> {
        match self {
            Self::NoTexts => Some(()),
            Self::TextAt(off) => {
                let slot_idx = base + *off as usize;
                let handle = *words.get(slot_idx)?;
                let s = text::resolve_str(ctx, handle)?;
                let tidx = *texts_len as usize;
                if tidx >= FLAT_MAX_TEXTS {
                    return None;
                }
                texts[tidx].set_str(s);
                *texts_len = (tidx + 1) as u8;
                words[slot_idx] = BORROWED_TEXT_TAG | (tidx as u64);
                Some(())
            }
            Self::OptionalTextAt(off) => {
                let slot_idx = base + *off as usize;
                let handle = *words.get(slot_idx)?;
                if handle == u64::MAX {
                    return Some(());
                }
                let s = text::resolve_str(ctx, handle)?;
                let tidx = *texts_len as usize;
                if tidx >= FLAT_MAX_TEXTS {
                    return None;
                }
                texts[tidx].set_str(s);
                *texts_len = (tidx + 1) as u8;
                words[slot_idx] = BORROWED_TEXT_TAG | (tidx as u64);
                Some(())
            }
            Self::FixedTexts(offs) => {
                for &off in offs.iter() {
                    let slot_idx = base + off as usize;
                    let handle = *words.get(slot_idx)?;
                    let s = text::resolve_str(ctx, handle)?;
                    let tidx = *texts_len as usize;
                    if tidx >= FLAT_MAX_TEXTS {
                        return None;
                    }
                    texts[tidx].set_str(s);
                    *texts_len = (tidx + 1) as u8;
                    words[slot_idx] = BORROWED_TEXT_TAG | (tidx as u64);
                }
                Some(())
            }
            Self::Tagged {
                tag_offset,
                variants,
            } => {
                let tag = *words.get(base + *tag_offset as usize)? as usize;
                let v = variants.get(tag)?;
                v.extract_texts(ctx, words, base, texts, texts_len)
            }
            Self::Seq(items) => {
                for item in items.iter() {
                    item.extract_texts(ctx, words, base, texts, texts_len)?;
                }
                Some(())
            }
        }
    }
}

/// Deterministic structural fingerprint of a `ValueShape` for O(1) sender/receiver ABI match.
pub(crate) fn shape_fingerprint(shape: &ValueShape) -> u64 {
    fn mix(h: &mut u64, v: u64) {
        *h ^= v;
        *h = h.wrapping_mul(0x100000001b3);
    }
    fn walk(shape: &ValueShape, h: &mut u64) {
        match shape {
            ValueShape::I64 => mix(h, 1),
            ValueShape::U64 => mix(h, 2),
            ValueShape::Bool => mix(h, 3),
            ValueShape::Char => mix(h, 4),
            ValueShape::Atom => mix(h, 5),
            ValueShape::Text => mix(h, 6),
            ValueShape::HeapText => mix(h, 7),
            ValueShape::Binary => mix(h, 8),
            ValueShape::Float(FloatKind::F32) => mix(h, 9),
            ValueShape::Float(FloatKind::F64) => mix(h, 10),
            ValueShape::Wide(w) => {
                mix(h, 11);
                mix(h, u64::from(matches!(w, celc_mir::sum_layout::WideInt::I128)));
            }
            ValueShape::Narrow(n) => {
                mix(h, 12);
                mix(h, u64::from(n.signed()));
                mix(h, u64::from(n.bits()));
            }
            ValueShape::Vector(e) => {
                mix(h, 13);
                walk(e, h);
            }
            ValueShape::Array(e, n) => {
                mix(h, 14);
                mix(h, *n as u64);
                walk(e, h);
            }
            ValueShape::Slice(e) => {
                mix(h, 15);
                walk(e, h);
            }
            ValueShape::Map(_) => {
                mix(h, 16);
                if let Ok((k, v)) = shape.map_parts() {
                    walk(k, h);
                    walk(v, h);
                }
            }
            ValueShape::Struct { fields, .. } => {
                mix(h, 17);
                mix(h, fields.len() as u64);
                mix(h, u64::from(is_heap_carrier(shape)) | (u64::from(is_json_shape(shape)) << 1));
                for (name, fs) in fields {
                    for &b in name.as_bytes() {
                        mix(h, u64::from(b));
                    }
                    walk(fs, h);
                }
            }
            ValueShape::Option(inner) => {
                mix(h, 18);
                walk(inner, h);
            }
            ValueShape::Result(ok, err) => {
                mix(h, 19);
                walk(ok, h);
                walk(err, h);
            }
            ValueShape::Enum { variants, .. } => {
                mix(h, 20);
                mix(h, variants.len() as u64);
                for (name, p) in variants {
                    for &b in name.as_bytes() {
                        mix(h, u64::from(b));
                    }
                    match p {
                        Some(ps) => {
                            mix(h, 1);
                            walk(ps, h);
                        }
                        None => mix(h, 0),
                    }
                }
            }
        }
    }
    let mut h = 0xcbf29ce484222325u64;
    walk(shape, &mut h);
    h
}

pub(crate) enum FlatDescKind {
    Slots {
        total_slots: u16,
        walk: FlatShapeWalk,
    },
    Vec {
        elem_slots: u16,
        walk: FlatShapeWalk,
    },
    Map {
        val_slots: u16,
        walk: FlatShapeWalk,
    },
    Envelope {
        total_slots: u16,
    },
}

pub(crate) struct FlatMsgDesc {
    pub(crate) arg_shapes: Vec<ValueShape>,
    pub(crate) arg_hashes: Vec<u64>,
    pub(crate) kind: FlatDescKind,
}

pub(crate) fn is_pure_scalar_shape(shape: &ValueShape) -> bool {
    matches!(
        shape,
        ValueShape::I64
            | ValueShape::U64
            | ValueShape::Wide(_)
            | ValueShape::Narrow(_)
            | ValueShape::Bool
            | ValueShape::Char
            | ValueShape::Atom
            | ValueShape::Float(_)
    )
}

fn is_pure_scalar_key(shape: &ValueShape) -> bool {
    matches!(
        shape,
        ValueShape::I64
            | ValueShape::U64
            | ValueShape::Narrow(_)
            | ValueShape::Bool
            | ValueShape::Char
            | ValueShape::Atom
            | ValueShape::Float(_)
    )
}

impl FlatMsgDesc {
    /// Analyze a `DirectSend` call's payload arguments (excluding the leading `ActorRef`)
    /// at compile time. Returns `Some` when the payload can be transferred flat.
    pub(crate) fn compile(payload_args: &[(ValueShape, Range<usize>)]) -> Option<Arc<Self>> {
        if payload_args.is_empty() {
            return None;
        }
        let arg_shapes: Vec<ValueShape> = payload_args.iter().map(|(s, _)| s.clone()).collect();
        let arg_hashes: Vec<u64> = arg_shapes.iter().map(shape_fingerprint).collect();

        // Single container argument fast paths: Vec<T> or Map<scalar, T>, falling through to
        // unified `FlatEnvelope` (`#8`, `P0-10`) for rich / zero-copy `Arc` maps and vectors!
        if let [(shape, _)] = payload_args {
            if let ValueShape::Vector(elem) = shape {
                let elem_slots = slot_count(elem)?;
                if (1..=8).contains(&elem_slots) {
                    if let Some(walk) = FlatShapeWalk::compile(elem, 0) {
                        return Some(Arc::new(Self {
                            arg_shapes,
                            arg_hashes,
                            kind: FlatDescKind::Vec {
                                elem_slots: elem_slots as u16,
                                walk,
                            },
                        }));
                    }
                }
            }
            if let ValueShape::Map(_) = shape {
                let (k_shape, v_shape) = shape.map_parts().ok()?;
                if is_pure_scalar_key(k_shape) && slot_count(k_shape)? == 1 {
                    let val_slots = slot_count(v_shape)?;
                    if val_slots > 1 && val_slots <= 4 {
                        if let Some(walk) = FlatShapeWalk::compile(v_shape, 0) {
                            return Some(Arc::new(Self {
                                arg_shapes,
                                arg_hashes,
                                kind: FlatDescKind::Map {
                                    val_slots: val_slots as u16,
                                    walk,
                                },
                            }));
                        }
                    }
                }
            }
        }

        // General flat argument list (e.g. Struct+String, Tuple+String, Enum+String, or mixed
        // Struct/Binary/Vec/Slice/Map/ColdEnum via unified `FlatEnvelope`, `#8`, `P0-10`).
        let mut cursor = 0u16;
        let mut walks = Vec::new();
        let mut needs_envelope = false;
        for (shape, range) in payload_args {
            let w = slot_count(shape)?;
            if range.len() != w {
                return None;
            }
            if !needs_envelope {
                match FlatShapeWalk::compile(shape, cursor) {
                    Some(FlatShapeWalk::NoTexts) => {}
                    Some(sub) => walks.push(sub),
                    None => needs_envelope = true,
                }
            }
            cursor = cursor.checked_add(u16::try_from(w).ok()?)?;
        }
        if cursor == 0 || (cursor as usize) > FLAT_OVERFLOW_MAX_WORDS {
            return None;
        }
        if needs_envelope {
            return Some(Arc::new(Self {
                arg_shapes,
                arg_hashes,
                kind: FlatDescKind::Envelope {
                    total_slots: cursor,
                },
            }));
        }
        let walk = match walks.len() {
            0 => FlatShapeWalk::NoTexts,
            1 => walks.pop().unwrap(),
            _ => FlatShapeWalk::Seq(walks.into_boxed_slice()),
        };
        Some(Arc::new(Self {
            arg_shapes,
            arg_hashes,
            kind: FlatDescKind::Slots {
                total_slots: cursor,
                walk,
            },
        }))
    }
}

#[derive(Clone, Copy)]
pub(crate) enum FlatKind {
    Slots,
    Vec {
        elem_slots: u16,
        len: u32,
        capacity: u32,
    },
    Map {
        val_slots: u16,
        len: u32,
    },
    Envelope,
}

pub(crate) struct FlatJitPayload {
    pub(crate) desc: Arc<FlatMsgDesc>,
    next_free: Option<Box<FlatJitPayload>>,
    pub(crate) kind: FlatKind,
    pub(crate) words_len: u16,
    pub(crate) texts_len: u8,
    pub(crate) words: [u64; FLAT_MAX_WORDS],
    pub(crate) words_overflow: Option<Vec<u64>>,
    pub(crate) texts: [FlatText; FLAT_MAX_TEXTS],
    pub(crate) envelope: Option<Box<super::proc_stackless::FlatEnvelope>>,
}

const FLAT_RETURN_BATCH: usize = 64;
const FLAT_RECYCLE_SLOTS: usize = 8;

thread_local! {
    #[allow(clippy::vec_box)]
    static FLAT_POOL: std::cell::RefCell<Vec<Box<FlatJitPayload>>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[repr(align(64))]
struct CachePaddedFlatSlots([std::sync::atomic::AtomicPtr<FlatJitPayload>; FLAT_RECYCLE_SLOTS]);

/// Per-actor lock-free multi-batch recycler (8 slots x 64 = 512 payloads in flight):
/// the exclusive consumer accumulates retired `Box<FlatJitPayload>`s in `State`
/// across turns and publishes full batches of `FLAT_RETURN_BATCH` (64) into the
/// next empty slot via a single `store(Release)`. Producers steal an entire chain
/// in one `swap(AcqRel)` only when their worker-local `FLAT_POOL` is empty,
/// absorbing multi-burst producer/consumer skew without cross-core allocator churn.
pub(crate) struct FlatRecycle {
    slots: CachePaddedFlatSlots,
}

unsafe impl Send for FlatRecycle {}
unsafe impl Sync for FlatRecycle {}

impl FlatRecycle {
    pub(crate) const fn new() -> Self {
        Self {
            slots: CachePaddedFlatSlots([const { std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()) }; FLAT_RECYCLE_SLOTS]),
        }
    }

    #[inline]
    pub(crate) fn publish_chain(&self, head: Box<FlatJitPayload>, cursor: &mut usize) -> Option<Box<FlatJitPayload>> {
        use std::sync::atomic::Ordering;
        let start = *cursor;
        for step in 0..FLAT_RECYCLE_SLOTS {
            let idx = (start + step) & (FLAT_RECYCLE_SLOTS - 1);
            if self.slots.0[idx].load(Ordering::Relaxed).is_null() {
                self.slots.0[idx].store(Box::into_raw(head), Ordering::Release);
                *cursor = (idx + 1) & (FLAT_RECYCLE_SLOTS - 1);
                return None;
            }
        }
        Some(head)
    }

    #[cold]
    pub(crate) fn take_into_pool(&self) -> Option<Box<FlatJitPayload>> {
        use std::sync::atomic::Ordering;
        for slot in &self.slots.0 {
            if slot.load(Ordering::Relaxed).is_null() {
                continue;
            }
            let raw = slot.swap(std::ptr::null_mut(), Ordering::AcqRel);
            if raw.is_null() {
                continue;
            }
            let mut first = unsafe { Box::from_raw(raw) };
            let mut rest = first.next_free.take();
            if rest.is_some() {
                let _ = FLAT_POOL.try_with(|pool| {
                    let mut pool = pool.borrow_mut();
                    let pool_cap = crate::hw_limits::flat_msg_pool_cap();
                    while let Some(mut node) = rest.take() {
                        rest = node.next_free.take();
                        if pool.len() < pool_cap {
                            pool.push(node);
                        }
                    }
                });
                while let Some(mut node) = rest.take() {
                    rest = node.next_free.take();
                }
            }
            return Some(first);
        }
        None
    }
}

impl FlatRecycle {
    /// Atomically drain all published recycle chains back to the allocator.
    /// Thread-safe while the owning actor is alive and idle.
    pub(crate) fn drain(&self) {
        use std::sync::atomic::Ordering;
        for slot in &self.slots.0 {
            if slot.load(Ordering::Relaxed).is_null() {
                continue;
            }
            let raw = slot.swap(std::ptr::null_mut(), Ordering::AcqRel);
            if !raw.is_null() {
                let mut cur = Some(unsafe { Box::from_raw(raw) });
                while let Some(mut node) = cur.take() {
                    cur = node.next_free.take();
                }
            }
        }
    }
}

impl Drop for FlatRecycle {
    fn drop(&mut self) {
        self.drain();
    }
}

/// Persistent consumer-owned batch collector stored in `ScheduledActor`'s `State`.
/// Publishes full batches of 64 across the 8 lock-free `FlatRecycle` slots.
#[derive(Default)]
pub(crate) struct FlatPendingReturn {
    head: Option<Box<FlatJitPayload>>,
    len: usize,
    cursor: usize,
}

impl FlatPendingReturn {
    #[inline]
    pub(crate) fn retire(&mut self, mut payload: Box<FlatJitPayload>, target: &FlatRecycle) {
        payload.clear_for_reuse();
        if self.len == FLAT_RETURN_BATCH {
            if let Some(head) = self.head.take() {
                self.len = 0;
                if let Some(rejected) = target.publish_chain(head, &mut self.cursor) {
                    self.head = Some(rejected);
                    self.len = FLAT_RETURN_BATCH;
                }
            }
        }
        if self.len < FLAT_RETURN_BATCH {
            payload.next_free = self.head.take();
            self.head = Some(payload);
            self.len += 1;
            if self.len == FLAT_RETURN_BATCH {
                if let Some(head) = self.head.take() {
                    self.len = 0;
                    if let Some(rejected) = target.publish_chain(head, &mut self.cursor) {
                        self.head = Some(rejected);
                        self.len = FLAT_RETURN_BATCH;
                    }
                }
            }
            return;
        }
        payload.recycle();
    }
}

impl FlatPendingReturn {
    pub(crate) fn drain(&mut self) {
        let mut cur = self.head.take();
        self.len = 0;
        while let Some(mut node) = cur.take() {
            cur = node.next_free.take();
        }
    }
}

impl Drop for FlatPendingReturn {
    fn drop(&mut self) {
        self.drain();
    }
}

impl FlatJitPayload {
    #[inline]
    pub(crate) fn words_slice(&self) -> &[u64] {
        let len = self.words_len as usize;
        if len <= FLAT_MAX_WORDS {
            &self.words[..len]
        } else if let Some(ov) = self.words_overflow.as_deref() {
            &ov[..len]
        } else {
            &self.words[..0]
        }
    }

    #[inline]
    fn prepare_words_mut(&mut self, len: usize) -> &mut [u64] {
        if len <= FLAT_MAX_WORDS {
            &mut self.words[..len]
        } else {
            let ov = self.words_overflow.get_or_insert_with(|| Vec::with_capacity(len));
            ov.resize(len, 0);
            &mut ov[..len]
        }
    }

    #[inline]
    fn clear_for_reuse(&mut self) {
        let tlen = (self.texts_len as usize).min(FLAT_MAX_TEXTS);
        for text in &mut self.texts[..tlen] {
            if matches!(text, FlatText::Heap(_)) {
                *text = FlatText::EMPTY;
            }
        }
        if let Some(ov) = self.words_overflow.as_mut() {
            if ov.capacity() > 512 {
                self.words_overflow = None;
            } else {
                ov.clear();
            }
        }
        self.envelope = None;
        self.words_len = 0;
        self.texts_len = 0;
        self.next_free = None;
    }

    #[inline]
    #[cfg(test)]
    fn take_pooled(desc: &Arc<FlatMsgDesc>) -> Box<Self> {
        Self::take_pooled_with(desc, || None)
    }

    fn take_pooled_with(
        desc: &Arc<FlatMsgDesc>,
        refill: impl FnOnce() -> Option<Box<Self>>,
    ) -> Box<Self> {
        let reused = FLAT_POOL
            .try_with(|pool| pool.borrow_mut().pop())
            .ok()
            .flatten()
            .or_else(refill);
        if let Some(mut boxed) = reused {
            if !Arc::ptr_eq(&boxed.desc, desc) {
                boxed.desc = Arc::clone(desc);
            }
            boxed.texts_len = 0;
            boxed.next_free = None;
            boxed
        } else {
            Box::new(Self {
                desc: Arc::clone(desc),
                kind: FlatKind::Slots,
                words_len: 0,
                texts_len: 0,
                words: [0u64; FLAT_MAX_WORDS],
                words_overflow: None,
                texts: [const { FlatText::EMPTY }; FLAT_MAX_TEXTS],
                envelope: None,
                next_free: None,
            })
        }
    }

    #[inline]
    pub(crate) fn recycle(mut self: Box<Self>) {
        self.clear_for_reuse();
        let _ = FLAT_POOL.try_with(|pool| {
            let mut pool = pool.borrow_mut();
            if pool.len() < crate::hw_limits::flat_msg_pool_cap() {
                pool.push(self);
            }
        });
    }

    /// Pack a `DirectSend` call's arguments from `JitContext` into a `Box<FlatJitPayload>`.
    /// Returns `None` if the runtime container exceeds inline bounds (caller falls back
    /// to `decode_entry_value` + `send_inline`).
    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn pack(
        ctx: &mut JitContext,
        desc: &Arc<FlatMsgDesc>,
        payload_args: &[(ValueShape, Range<usize>)],
    ) -> Option<Box<Self>> {
        Self::pack_with_refill(ctx, desc, payload_args, || None)
    }

    pub(crate) fn pack_with_refill(
        ctx: &mut JitContext,
        desc: &Arc<FlatMsgDesc>,
        payload_args: &[(ValueShape, Range<usize>)],
        refill: impl FnOnce() -> Option<Box<Self>>,
    ) -> Option<Box<Self>> {
        match &desc.kind {
            FlatDescKind::Slots { total_slots, walk } => {
                let total = *total_slots as usize;
                if total > FLAT_OVERFLOW_MAX_WORDS {
                    return None;
                }
                let mut boxed = Self::take_pooled_with(desc, refill);
                let mut texts_len = 0u8;
                let ok = {
                    let dst = boxed.prepare_words_mut(total);
                    let mut cursor = 0usize;
                    for (_, range) in payload_args {
                        let src = &ctx.arg_slots[range.clone()];
                        dst[cursor..cursor + src.len()].copy_from_slice(src);
                        cursor += src.len();
                    }
                    debug_assert_eq!(cursor, total);
                    let texts = &mut boxed.texts;
                    let words = if total <= FLAT_MAX_WORDS { &mut boxed.words[..total] } else { &mut boxed.words_overflow.as_mut().unwrap()[..total] };
                    walk.extract_texts(ctx, words, 0, texts, &mut texts_len).is_some()
                };
                if !ok {
                    boxed.texts_len = texts_len;
                    boxed.recycle();
                    return None;
                }
                boxed.kind = FlatKind::Slots;
                boxed.words_len = *total_slots;
                boxed.texts_len = texts_len;
                Some(boxed)
            }
            FlatDescKind::Vec { elem_slots, walk } => {
                let (_, range) = payload_args.first()?;
                let handle = *ctx.arg_slots.get(range.start)? as usize;
                let v = ctx.vecs.get(handle)?;
                let vlen = ctx.vec_headers.get(handle).map_or(v.len(), |h| h.len as usize);
                let es = *elem_slots as usize;
                let total_words = vlen.checked_mul(es)?;
                if total_words > FLAT_OVERFLOW_MAX_WORDS {
                    return None;
                }
                let mut boxed = Self::take_pooled_with(desc, refill);
                let dst_words = boxed.prepare_words_mut(total_words);
                if v.data.is_packed() {
                    for (i, slot) in dst_words.iter_mut().enumerate().take(vlen) {
                        *slot = v.data.read_packed_elem(i)?;
                    }
                } else {
                    let src = unsafe { std::slice::from_raw_parts(v.data.as_ptr(), total_words) };
                    dst_words.copy_from_slice(src);
                }
                let mut texts_len = 0u8;
                if !matches!(walk, FlatShapeWalk::NoTexts) {
                    let words = if total_words <= FLAT_MAX_WORDS { &mut boxed.words[..total_words] } else { &mut boxed.words_overflow.as_mut().unwrap()[..total_words] };
                    let texts = &mut boxed.texts;
                    for i in 0..vlen {
                        if walk.extract_texts(ctx, words, i * es, texts, &mut texts_len).is_none() {
                            boxed.texts_len = texts_len;
                            boxed.recycle();
                            return None;
                        }
                    }
                }
                boxed.kind = FlatKind::Vec {
                    elem_slots: *elem_slots,
                    len: vlen as u32,
                    capacity: v.cap_elems().max(vlen) as u32,
                };
                boxed.words_len = total_words as u16;
                boxed.texts_len = texts_len;
                Some(boxed)
            }
            FlatDescKind::Map { val_slots, walk } => {
                let (_, range) = payload_args.first()?;
                let handle = *ctx.arg_slots.get(range.start)? as usize;
                let m = ctx.maps.get(handle)?;
                let JitMap::Multi { entries, .. } = m else {
                    return None;
                };
                let mlen = entries.len();
                let vs = *val_slots as usize;
                let stride = 1 + vs;
                let total_words = mlen.checked_mul(stride)?;
                if total_words > FLAT_OVERFLOW_MAX_WORDS {
                    return None;
                }
                let mut boxed = Self::take_pooled_with(desc, refill);
                let _ = boxed.prepare_words_mut(total_words);
                let mut texts_len = 0u8;
                let ok = {
                    let words = if total_words <= FLAT_MAX_WORDS { &mut boxed.words[..total_words] } else { &mut boxed.words_overflow.as_mut().unwrap()[..total_words] };
                    let texts = &mut boxed.texts;
                    let mut good = true;
                    if vs == 2 && entries.is_flat1x2() {
                        let mut cursor = 0usize;
                        for e in &entries.flat1x2[..mlen] {
                            words[cursor] = e[0];
                            words[cursor + 1] = e[1];
                            words[cursor + 2] = e[2];
                            if !matches!(walk, FlatShapeWalk::NoTexts)
                                && walk.extract_texts(ctx, words, cursor + 1, texts, &mut texts_len).is_none()
                            {
                                good = false;
                                break;
                            }
                            cursor += 3;
                        }
                    } else {
                        let mut cursor = 0usize;
                        for (k, v) in entries.iter() {
                            if k.len() != 1 || v.len() != vs {
                                good = false;
                                break;
                            }
                            words[cursor] = k[0];
                            words[cursor + 1..cursor + stride].copy_from_slice(v);
                            if !matches!(walk, FlatShapeWalk::NoTexts)
                                && walk.extract_texts(ctx, words, cursor + 1, texts, &mut texts_len).is_none()
                            {
                                good = false;
                                break;
                            }
                            cursor += stride;
                        }
                    }
                    good
                };
                if !ok {
                    boxed.texts_len = texts_len;
                    boxed.recycle();
                    return None;
                }
                boxed.kind = FlatKind::Map {
                    val_slots: *val_slots,
                    len: mlen as u32,
                };
                boxed.words_len = total_words as u16;
                boxed.texts_len = texts_len;
                Some(boxed)
            }
            FlatDescKind::Envelope { total_slots } => {
                let env = super::proc_stackless::FlatEnvelope::pack_args_from_ctx(
                    ctx,
                    payload_args,
                    *total_slots as usize,
                )?;
                let mut boxed = Self::take_pooled_with(desc, refill);
                boxed.kind = FlatKind::Envelope;
                boxed.words_len = *total_slots;
                boxed.texts_len = 0;
                boxed.envelope = Some(Box::new(env));
                Some(boxed)
            }
        }
    }

    /// Lazily reconstruct `DirectArgs` (`Value` tree) on fallback paths.
    pub(crate) fn into_direct_args(self) -> DirectArgs {
        let words = self.words_slice();
        let texts = &self.texts[..self.texts_len as usize];
        match self.kind {
            FlatKind::Envelope => {
                let env = self.envelope.expect("verified FlatKind::Envelope payload");
                let mut vals = env
                    .decode_args_to_values(&self.desc.arg_shapes)
                    .expect("verified FlatEnvelope values");
                if vals.len() == 1 {
                    DirectArgs::One(vals.pop().unwrap())
                } else {
                    DirectArgs::Many(vals)
                }
            }
            FlatKind::Slots => {
                if let [shape] = self.desc.arg_shapes.as_slice() {
                    let (v, _) = decode_flat_value(shape, words, texts)
                        .expect("verified flat slot value");
                    return DirectArgs::One(v);
                }
                let mut out = Vec::with_capacity(self.desc.arg_shapes.len());
                let mut cursor = 0usize;
                for shape in &self.desc.arg_shapes {
                    let (v, used) = decode_flat_value(shape, &words[cursor..], texts)
                        .expect("verified flat slot value");
                    cursor += used;
                    out.push(v);
                }
                DirectArgs::Many(out)
            }
            FlatKind::Vec {
                elem_slots,
                len,
                capacity,
            } => {
                let [ValueShape::Vector(elem)] = self.desc.arg_shapes.as_slice() else {
                    unreachable!("flat vec descriptor mismatch");
                };
                let es = elem_slots as usize;
                let mut elements = Vec::with_capacity(len as usize);
                for chunk in words.chunks_exact(es) {
                    let (v, _) =
                        decode_flat_value(elem, chunk, texts).expect("verified flat vec elem");
                    elements.push(v);
                }
                DirectArgs::One(Value::Vector {
                    capacity: (capacity as usize).max(elements.len()),
                    elements: elements.into(),
                })
            }
            FlatKind::Map { val_slots, len } => {
                let [shape @ ValueShape::Map(_)] = self.desc.arg_shapes.as_slice() else {
                    unreachable!("flat map descriptor mismatch");
                };
                let (k_shape, v_shape) = shape.map_parts().expect("verified flat map shape");
                let stride = 1 + val_slots as usize;
                let map = OrderedMap::try_from_unique_iter(
                    len as usize,
                    words.chunks_exact(stride).map(|chunk| {
                        let (kv, _) = decode_flat_value(k_shape, &chunk[..1], texts)?;
                        let (vv, _) = decode_flat_value(v_shape, &chunk[1..], texts)?;
                        Some((kv, vv))
                    }),
                )
                .expect("verified flat map entries");
                DirectArgs::One(Value::Map(map))
            }
        }
    }
}

fn decode_flat_value(shape: &ValueShape, slots: &[u64], texts: &[FlatText]) -> Option<(Value, usize)> {
    match shape {
        ValueShape::Text | ValueShape::HeapText => {
            let h = *slots.first()?;
            if (h & BORROWED_TEXT_TAG) == 0 {
                return None;
            }
            let idx = (h & !BORROWED_TEXT_TAG) as usize;
            let s = texts.get(idx)?.as_str().to_owned();
            Some((Value::Text(s), 1))
        }
        ValueShape::Atom => {
            let raw = *slots.first()?;
            let atom = AtomId::from_raw(raw)?;
            Some((Value::Atom(atom), 1))
        }
        ValueShape::Float(FloatKind::F32) => {
            Some((Value::Float(FloatValue::F32(*slots.first()? as u32)), 1))
        }
        ValueShape::Float(FloatKind::F64) => {
            Some((Value::Float(FloatValue::F64(*slots.first()?)), 1))
        }
        ValueShape::Array(elem, len) if super::is_inline_array(elem, *len) => {
            let mut cursor = 0;
            let mut out = Vec::with_capacity(*len);
            for _ in 0..*len {
                let (v, used) = decode_flat_value(elem, &slots[cursor..], texts)?;
                cursor += used;
                out.push(v);
            }
            Some((Value::Array(out), cursor))
        }
        ValueShape::Struct { fields, .. } => {
            let mut cursor = 0;
            let mut out = Vec::with_capacity(fields.len());
            for (_, fs) in fields {
                let (v, used) = decode_flat_value(fs, &slots[cursor..], texts)?;
                cursor += used;
                out.push(v);
            }
            Some((Value::Record(out), cursor))
        }
        ValueShape::Option(inner) => {
            let width = slot_count(shape)?;
            if super::has_u64_max_niche(inner) {
                let raw = *slots.first()?;
                let val = if raw == u64::MAX {
                    Value::None
                } else {
                    let (v, _) = decode_flat_value(inner, &slots[..1], texts)?;
                    Value::Some(Box::new(v))
                };
                return Some((val, 1));
            }
            if super::is_niche_bool_option_inner(inner) {
                let val = match *slots.first()? as u8 {
                    0 => Value::Some(Box::new(Value::Bool(false))),
                    1 => Value::Some(Box::new(Value::Bool(true))),
                    2 => Value::None,
                    _ => return None,
                };
                return Some((val, 1));
            }
            let tag = *slots.first()? as u8;
            let val = if tag == 0 {
                Value::None
            } else {
                let (v, _) = decode_flat_value(inner, &slots[1..], texts)?;
                Value::Some(Box::new(v))
            };
            Some((val, width))
        }
        ValueShape::Result(ok, err) => {
            let width = slot_count(shape)?;
            let tag = *slots.first()? as u8;
            let val = if tag == 0 {
                let (v, _) = decode_flat_value(ok, &slots[1..], texts)?;
                Value::Ok(Box::new(v))
            } else {
                let (v, _) = decode_flat_value(err, &slots[1..], texts)?;
                Value::Err(Box::new(v))
            };
            Some((val, width))
        }
        ValueShape::Enum { variants, .. } => {
            let width = slot_count(shape)?;
            let tag = u32::try_from(*slots.first()?).ok()?;
            let (_, pshape) = variants.get(tag as usize)?;
            let payload = match pshape {
                Some(ps) => Some(Box::new(decode_flat_value(ps, &slots[1..], texts)?.0)),
                None => None,
            };
            Some((Value::Variant { tag, payload }, width))
        }
        _ => decode_value(shape, slots),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flat_text_inline_and_heap_roundtrip() {
        let short = FlatText::from_str("order.fill");
        assert!(matches!(short, FlatText::Inline { len: 10, .. }));
        assert_eq!(short.as_str(), "order.fill");

        let exact23 = "12345678901234567890123";
        let t23 = FlatText::from_str(exact23);
        assert!(matches!(t23, FlatText::Inline { len: 23, .. }));
        assert_eq!(t23.as_str(), exact23);

        let long = "this_string_exceeds_23_bytes_inline_limit";
        let tl = FlatText::from_str(long);
        assert!(matches!(tl, FlatText::Heap(_)));
        assert_eq!(tl.as_str(), long);
    }

    #[test]
    fn flat_payload_into_direct_args_slots_vec_map_and_pool_recycle() {
        let struct_shape = ValueShape::Struct {
            name: "Event".into(),
            fields: vec![
                ("id".into(), ValueShape::U64),
                ("tag".into(), ValueShape::Text),
                ("delta".into(), ValueShape::I64),
            ],
        };
        let desc = FlatMsgDesc::compile(&[(struct_shape.clone(), 0..3)]).expect("slots desc");
        assert!(matches!(desc.kind, FlatDescKind::Slots { total_slots: 3, .. }));
        let mut p = FlatJitPayload::take_pooled(&desc);
        p.kind = FlatKind::Slots;
        p.words_len = 3;
        p.words[0] = 42;
        p.words[1] = BORROWED_TEXT_TAG;
        p.words[2] = (-7i64) as u64;
        p.texts[0] = FlatText::from_str("order.fill");
        p.texts_len = 1;
        let DirectArgs::One(Value::Record(fields)) = (*p).into_direct_args() else {
            panic!("expected Record");
        };
        assert_eq!(
            fields,
            vec![Value::U64(42), Value::Text("order.fill".into()), Value::I64(-7)]
        );

        let term_shape = ValueShape::Enum {
            name: "Term".into(),
            variants: vec![
                ("Nil".into(), None),
                ("Int".into(), Some(ValueShape::I64)),
                ("Str".into(), Some(ValueShape::Text)),
            ],
        };
        let vec_shape = ValueShape::Vector(Box::new(term_shape.clone()));
        let vdesc = FlatMsgDesc::compile(&[(vec_shape, 0..1)]).expect("vec desc");
        let mut vp = FlatJitPayload::take_pooled(&vdesc);
        vp.kind = FlatKind::Vec { elem_slots: 2, len: 2, capacity: 4 };
        vp.words_len = 4;
        vp.words[0] = 1; // Term::Int
        vp.words[1] = 99;
        vp.words[2] = 2; // Term::Str
        vp.words[3] = BORROWED_TEXT_TAG;
        vp.texts[0] = FlatText::from_str("a_heap_allocated_string_longer_than_23_bytes");
        vp.texts_len = 1;
        let DirectArgs::One(Value::Vector { elements, capacity }) = (*vp).into_direct_args() else {
            panic!("expected Vector");
        };
        assert_eq!(capacity, 4);
        assert_eq!(elements.len(), 2);
        assert_eq!(elements[0], Value::Variant { tag: 1, payload: Some(Box::new(Value::I64(99))) });
        assert_eq!(
            elements[1],
            Value::Variant {
                tag: 2,
                payload: Some(Box::new(Value::Text("a_heap_allocated_string_longer_than_23_bytes".into())))
            }
        );

        // Verify pool recycle cleans heap text and reuses allocation cleanly.
        let mut rp = FlatJitPayload::take_pooled(&desc);
        rp.texts[0] = FlatText::from_str("another_heap_string_over_23_bytes_long");
        rp.texts_len = 1;
        rp.recycle();
        let reused = FlatJitPayload::take_pooled(&desc);
        assert_eq!(reused.texts_len, 0);
        assert!(matches!(reused.texts[0], FlatText::Inline { len: 0, .. }));
        reused.recycle();
    }

    #[test]
    fn flat_payload_overflow_buffer_and_recycle() {
        let vec_shape = ValueShape::Vector(Box::new(ValueShape::U64));
        let vdesc = FlatMsgDesc::compile(&[(vec_shape, 0..1)]).expect("vec u64 desc");
        let mut p = FlatJitPayload::take_pooled(&vdesc);
        let n = 64usize; // > FLAT_MAX_WORDS (24), uses overflow buffer
        p.kind = FlatKind::Vec { elem_slots: 1, len: n as u32, capacity: n as u32 };
        p.words_len = n as u16;
        {
            let dst = p.prepare_words_mut(n);
            for (i, slot) in dst.iter_mut().enumerate().take(n) {
                *slot = (i as u64) * 3 + 1;
            }
        }
        assert!(p.words_overflow.is_some());
        assert_eq!(p.words_slice().len(), n);
        let DirectArgs::One(Value::Vector { elements, capacity }) = (*p).into_direct_args() else {
            panic!("expected Vector");
        };
        assert_eq!(capacity, n);
        assert_eq!(elements.len(), n);
        assert_eq!(elements[0], Value::U64(1));
        assert_eq!(elements[63], Value::U64(190));

        // Verify oversized overflow buffer (>512 words) is dropped on recycle.
        let mut big = FlatJitPayload::take_pooled(&vdesc);
        let _ = big.prepare_words_mut(1024);
        assert!(big.words_overflow.is_some());
        big.recycle();
        let reused = FlatJitPayload::take_pooled(&vdesc);
        assert!(reused.words_overflow.is_none());
        reused.recycle();
    }
}
