//! Zero-fiber unboxed stackless Cranelift compilation & execution for C1M processes.
//!
//! Compiles `.cer` `main` and spawned actor/GenServer call graphs (including arbitrary
//! `String`, `Vec`, `Map`, `Binary`, recursive `Heap<T>`/`Owned<T>`, large structs/enums,
//! deep multi-function `reaches_suspend` chains, >256-block functions, and recursion)
//! directly into unboxed native Cranelift machine code executing on the worker OS thread
//! stack with **zero `corosensei` fiber stacks**, **zero `Value` tree round-trips**, and
//! **static-root Watermark Mark-Compact per-actor GC**.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Instant;

use celc_async_mir::owned::{OwnedPlan, SegmentExit};
use celc_mir::nested::{BasicBlock, Block as MirBlock, Exit, Function, Op, Reg};
use celc_mir::sum_layout::{
    FloatKind, FloatValue, SharedBytes as VmSharedBytes, SumVariant, Value, ValueShape, WideValue,
};
use celc_mir::vector_liveness::VectorPlan;
use celc_parser::wide::WideInt;
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{
    types, AbiParam, Block, FuncRef, InstBuilder, MemFlags, Signature, Value as ClifVal,
};
use cranelift_codegen::isa::CallConv;
use cranelift_codegen::Context;
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Switch, Variable};
use cranelift_jit::JITModule;
use cranelift_module::{FuncId, Linkage, Module};

use super::fuel_register::{self, Counter, MeteredImport};
use super::heap_cells::classify_heap_intrinsic;
use super::lower::{
    call_fault, call_function, charge_block, enter_frame, internal_signature, load_slot,
    reserve_frame, scalar_self_recursion, slot_base, start_scalar_tree, store_slot,
    RuntimeHelperIds, RuntimeHelperRefs,
};
use super::ops::{lower_clone_value, lower_op, pack_slot_to_i64, unpack_slot_from_i64};
use super::{
    binary, codecs, contains_carrier, create_jit_module, decode_entry_value, decode_value,
    encode_entry_value, encode_value, function_locally_eligible, heap_cells, host_call, host_heap,
    is_heap_carrier, is_json_shape, json_tape, logical_frame_bytes, map, print_builtin_kind, term_arena,
    register_runtime_clone_plan, slot_count, slots, stack, text, vec, Arena, ArenaVec,
    BorrowedText, ClonePlan, CodeMemory, JitContext, ShapeLayout, DUMMY_DEADLINE, FAULT_ARITHMETIC,
    FAULT_BRIDGE, FAULT_CANCELLED, FAULT_CODEC, FAULT_DEADLINE, FAULT_DEPTH, FAULT_HOST_CALL,
    FAULT_BOUNDS, FAULT_EXIT, FAULT_INVALID_VALUE, FAULT_MEMORY, FAULT_NONE, FAULT_OUTPUT, FAULT_THROW, FAULT_TRAP, FAULT_USER_RAISE, FAULT_WRONG_VARIANT,
    FUEL_SLICE, OFF_ARG_SLOTS, OFF_FAULT, OFF_PROC_ALLOW_YIELD, OFF_PROC_CKPT_LEN,
    OFF_PROC_CKPT_PTR, OFF_PROC_RESUME_SITE, OFF_RET_SLOTS, STATUS_PROC_PARKED,
    STATUS_PROC_YIELDED,
};
use crate::eval::Error as EvalError;
use crate::owned_async::DirectSendHost;
use crate::Fault;

type StacklessTrampoline = unsafe extern "C" fn(*mut JitContext<'_>, u64) -> i32;

/// Returns `true` iff every flattened slot of `shape` is pure self-contained bits
/// (zero pointers, zero `JitContext` pool handles, trivial copy/drop).
#[inline]
pub(crate) fn is_self_contained_flat_shape(shape: &ValueShape) -> bool {
    if is_heap_carrier(shape) || is_json_shape(shape) {
        return false;
    }
    match shape {
        ValueShape::I64
        | ValueShape::U64
        | ValueShape::Wide(_)
        | ValueShape::Narrow(_)
        | ValueShape::Bool
        | ValueShape::Char
        | ValueShape::Atom
        | ValueShape::Float(_) => true,
        ValueShape::Array(elem, len) if super::is_inline_array(elem, *len) => {
            is_self_contained_flat_shape(elem)
        }
        ValueShape::Struct { fields, .. } => {
            fields.iter().all(|(_, fs)| is_self_contained_flat_shape(fs))
        }
        ValueShape::Option(inner) => {
            !super::has_u64_max_niche(inner) && is_self_contained_flat_shape(inner)
        }
        ValueShape::Result(ok, err) => {
            is_self_contained_flat_shape(ok) && is_self_contained_flat_shape(err)
        }
        ValueShape::Enum { variants, .. } => {
            !super::has_indirect_enum_variant(shape)
                && variants
                    .iter()
                    .all(|(_, ps)| ps.as_ref().is_none_or(is_self_contained_flat_shape))
        }
        _ => false,
    }
}

#[inline]
fn is_supported_stackless_shape(shape: &ValueShape) -> bool {
    ShapeLayout::of(shape).is_some()
}

#[inline]
fn is_suspending_call_name(name: &str) -> bool {
    if let Some(callee) = celc_async_mir::owned::inline_proc_callee(name) {
        if celc_async_mir::owned::is_suspending_proc_callee(callee) {
            return true;
        }
    }
    if let Some(p4) = celc_async_mir::owned::inline_packet4_callee(name) {
        if p4 == celc_async_mir::builtins::SLEEP_MS {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Multi-Frame Stackless Continuation Frame & Per-Actor `ActorJitHeap`
// ---------------------------------------------------------------------------

const CKPT_INLINE_CAP: usize = 12;

#[derive(Clone, Debug)]
pub(crate) struct CkptWords {
    inline: [u64; CKPT_INLINE_CAP],
    len: u16,
    spill: Option<Box<[u64]>>,
}

impl CkptWords {
    #[inline]
    pub(crate) fn from_slice(src: &[u64]) -> Self {
        let n = src.len();
        if n <= CKPT_INLINE_CAP {
            let mut inline = [0u64; CKPT_INLINE_CAP];
            inline[..n].copy_from_slice(src);
            Self {
                inline,
                len: n as u16,
                spill: None,
            }
        } else {
            Self {
                inline: [0u64; CKPT_INLINE_CAP],
                len: n as u16,
                spill: Some(src.into()),
            }
        }
    }

    #[inline]
    pub(crate) fn as_slice(&self) -> &[u64] {
        match &self.spill {
            Some(b) => b,
            None => &self.inline[..self.len as usize],
        }
    }

    #[inline]
    pub(crate) fn as_mut_slice(&mut self) -> &mut [u64] {
        match &mut self.spill {
            Some(b) => b,
            None => &mut self.inline[..self.len as usize],
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct SavedCkptFrame {
    pub(crate) fn_id: u16,
    pub(crate) site_id: u16,
    pub(crate) words: CkptWords,
}

const _: () = assert!(std::mem::size_of::<SavedCkptFrame>() == 128);

#[derive(Default)]
pub(in crate::cranelift_jit) struct PushedCkptArena {
    pub(crate) frames: Vec<(u16, u16, u32, u32)>,
    pub(crate) words: Vec<u64>,
}

impl PushedCkptArena {
    #[inline]
    fn with_default_capacity() -> Self {
        Self {
            frames: Vec::with_capacity(16),
            words: Vec::with_capacity(256),
        }
    }

    #[inline]
    fn clear(&mut self) {
        self.frames.clear();
        self.words.clear();
    }
}

/// C-ABI helper invoked on the cold park/yield unwind path of stackless sub-functions
/// (and outer callers unwinding above a parked sub-function). Appends a continuation
/// frame `[innermost .. outermost]` into the flat TLS arena (0 heap allocations in steady
/// state) and returns the destination `*mut u64` buffer.
pub(super) extern "C" fn jit_proc_push_ckpt(
    raw_ctx: *mut JitContext<'_>,
    fn_id: u32,
    site_id: u32,
    words_len: u32,
) -> *mut u64 {
    let ctx = unsafe { &mut *raw_ctx };
    debug_assert!(!ctx.proc_ckpt_frames.is_null());
    let arena = unsafe { &mut *ctx.proc_ckpt_frames };
    let n = words_len as usize;
    let start = arena.words.len();
    if n > 0 {
        arena.words.resize(start + n, 0);
    }
    arena
        .frames
        .push((fn_id as u16, site_id as u16, start as u32, words_len));
    if n == 0 {
        arena.words.as_mut_ptr()
    } else {
        unsafe { arena.words.as_mut_ptr().add(start) }
    }
}

const INITIAL_GC_HANDLE_THRESHOLD: usize = 64;

/// Inline continuation frame tail words inside `SlimActorHeap` (`16` PCB inline words + `4` tail
/// words = `20` `u64` words (`160 B`) of zero-spill actor checkpoint state!).
pub(crate) const SLIM_FRAME_TAIL_WORDS: usize = 2;

const SMALL_UNPAIRED_HDR_CAP: usize = 4;

/// Paired 24-byte `VecArena` (`8 + 8 + 4 + 4 = 24 B`) enabling `O(1)` 24B mount/unmount into
/// `JitContext` for large handle sets (`cap > 4`) while omitting separate `Vec<JitVecHeader>`
/// heap blocks for tiny sleeping actors (`cap <= 4`, `hdrs_ptr.is_null()`).
pub(crate) struct VecArena {
    pub(in crate::cranelift_jit) hdrs_ptr: *mut vec::JitVecHeader,
    pub(in crate::cranelift_jit) items_ptr: *mut vec::JitVec,
    pub(crate) len: u32,
    pub(crate) cap: u32,
}

impl VecArena {
    #[inline]
    pub(crate) const fn new() -> Self {
        Self {
            hdrs_ptr: std::ptr::null_mut(),
            items_ptr: std::ptr::NonNull::<vec::JitVec>::dangling().as_ptr(),
            len: 0,
            cap: 0,
        }
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    #[allow(dead_code)]
    pub(crate) fn len(&self) -> usize {
        self.len as usize
    }

    #[inline]
    pub(in crate::cranelift_jit) fn from_unpaired_small(items: Vec<vec::JitVec>) -> Self {
        if items.is_empty() && items.capacity() == 0 {
            return Self::new();
        }
        let len = items.len() as u32;
        let cap = items.capacity() as u32;
        let mut items_md = std::mem::ManuallyDrop::new(items);
        Self {
            hdrs_ptr: std::ptr::null_mut(),
            items_ptr: items_md.as_mut_ptr(),
            len,
            cap,
        }
    }

    #[inline]
    pub(in crate::cranelift_jit) fn from_paired(mut items: Vec<vec::JitVec>, mut hdrs: Vec<vec::JitVecHeader>) -> Self {
        if items.is_empty() && items.capacity() == 0 {
            return Self::new();
        }

        if hdrs.len() != items.len() {
            hdrs.clear();
            hdrs.reserve_exact(items.capacity());
            hdrs.extend(items.iter().map(vec::make_vec_header));
        }
        if hdrs.capacity() != items.capacity() {
            let mut aligned = Vec::with_capacity(items.capacity());
            aligned.extend_from_slice(&hdrs);
            hdrs = aligned;
            if hdrs.capacity() != items.capacity() {
                let mut aligned_items = Vec::with_capacity(hdrs.capacity());
                aligned_items.extend(items);
                items = aligned_items;
            }
        }
        debug_assert_eq!(items.len(), hdrs.len());
        debug_assert_eq!(items.capacity(), hdrs.capacity());
        let len = items.len() as u32;
        let cap = items.capacity() as u32;
        let mut items_md = std::mem::ManuallyDrop::new(items);
        let mut hdrs_md = std::mem::ManuallyDrop::new(hdrs);
        Self {
            hdrs_ptr: hdrs_md.as_mut_ptr(),
            items_ptr: items_md.as_mut_ptr(),
            len,
            cap,
        }
    }

    #[inline]
    pub(in crate::cranelift_jit) fn mount_into(
        &mut self,
        dst_items: &mut Vec<vec::JitVec>,
        dst_hdrs: &mut Vec<vec::JitVecHeader>,
        dst_hdrs_ptr: &mut *const vec::JitVecHeader,
    ) {
        if self.cap == 0 {
            dst_items.clear();
            dst_hdrs.clear();
        } else {
            let len = self.len as usize;
            let cap = self.cap as usize;
            let items_ptr = self.items_ptr;
            let hdrs_ptr = self.hdrs_ptr;
            self.hdrs_ptr = std::ptr::null_mut();
            self.items_ptr = std::ptr::NonNull::<vec::JitVec>::dangling().as_ptr();
            self.len = 0;
            self.cap = 0;
            *dst_items = unsafe { Vec::from_raw_parts(items_ptr, len, cap) };
            if hdrs_ptr.is_null() {
                dst_hdrs.clear();
                dst_hdrs.extend(dst_items.iter().map(vec::make_vec_header));
            } else {
                *dst_hdrs = unsafe { Vec::from_raw_parts(hdrs_ptr, len, cap) };
            }
        }
        *dst_hdrs_ptr = dst_hdrs.as_ptr();
    }
}

impl Drop for VecArena {
    fn drop(&mut self) {
        if self.cap != 0 {
            let len = self.len as usize;
            let cap = self.cap as usize;
            let items_ptr = self.items_ptr;
            let hdrs_ptr = self.hdrs_ptr;
            self.hdrs_ptr = std::ptr::null_mut();
            self.items_ptr = std::ptr::NonNull::<vec::JitVec>::dangling().as_ptr();
            self.len = 0;
            self.cap = 0;
            unsafe {
                drop(Vec::from_raw_parts(items_ptr, len, cap));
                if !hdrs_ptr.is_null() {
                    drop(Vec::from_raw_parts(hdrs_ptr, len, cap));
                }
            }
        }
    }
}

/// Paired 24-byte `MapArena` (`8 + 8 + 4 + 4 = 24 B`) enabling `O(1)` 24B mount/unmount into
/// `JitContext` for large handle sets (`cap > 4`) while omitting separate `Vec<ScalarMapHeader>`
/// heap blocks for tiny sleeping actors (`cap <= 4`, `hdrs_ptr.is_null()`).
pub(crate) struct MapArena {
    pub(in crate::cranelift_jit) hdrs_ptr: *mut map::ScalarMapHeader,
    pub(in crate::cranelift_jit) items_ptr: *mut map::JitMap,
    pub(crate) len: u32,
    pub(crate) cap: u32,
}

impl MapArena {
    #[inline]
    pub(crate) const fn new() -> Self {
        Self {
            hdrs_ptr: std::ptr::null_mut(),
            items_ptr: std::ptr::NonNull::<map::JitMap>::dangling().as_ptr(),
            len: 0,
            cap: 0,
        }
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    #[allow(dead_code)]
    pub(crate) fn len(&self) -> usize {
        self.len as usize
    }

    #[inline]
    pub(in crate::cranelift_jit) fn from_unpaired_small(items: Vec<map::JitMap>) -> Self {
        if items.is_empty() && items.capacity() == 0 {
            return Self::new();
        }
        let len = items.len() as u32;
        let cap = items.capacity() as u32;
        let mut items_md = std::mem::ManuallyDrop::new(items);
        Self {
            hdrs_ptr: std::ptr::null_mut(),
            items_ptr: items_md.as_mut_ptr(),
            len,
            cap,
        }
    }

    #[inline]
    pub(in crate::cranelift_jit) fn from_paired(mut items: Vec<map::JitMap>, mut hdrs: Vec<map::ScalarMapHeader>) -> Self {
        if items.is_empty() && items.capacity() == 0 {
            return Self::new();
        }

        if hdrs.len() != items.len() {
            hdrs.clear();
            hdrs.reserve_exact(items.capacity());
            hdrs.extend(items.iter().map(map::JitMap::scalar_header));
        }
        if hdrs.capacity() != items.capacity() {
            let mut aligned = Vec::with_capacity(items.capacity());
            aligned.extend_from_slice(&hdrs);
            hdrs = aligned;
            if hdrs.capacity() != items.capacity() {
                let mut aligned_items = Vec::with_capacity(hdrs.capacity());
                aligned_items.extend(items);
                items = aligned_items;
            }
        }
        debug_assert_eq!(items.len(), hdrs.len());
        debug_assert_eq!(items.capacity(), hdrs.capacity());
        let len = items.len() as u32;
        let cap = items.capacity() as u32;
        let mut items_md = std::mem::ManuallyDrop::new(items);
        let mut hdrs_md = std::mem::ManuallyDrop::new(hdrs);
        Self {
            hdrs_ptr: hdrs_md.as_mut_ptr(),
            items_ptr: items_md.as_mut_ptr(),
            len,
            cap,
        }
    }

    #[inline]
    pub(in crate::cranelift_jit) fn mount_into(
        &mut self,
        dst_items: &mut Vec<map::JitMap>,
        dst_hdrs: &mut Vec<map::ScalarMapHeader>,
        dst_hdrs_ptr: &mut *const map::ScalarMapHeader,
    ) {
        if self.cap == 0 {
            dst_items.clear();
            dst_hdrs.clear();
        } else {
            let len = self.len as usize;
            let cap = self.cap as usize;
            let items_ptr = self.items_ptr;
            let hdrs_ptr = self.hdrs_ptr;
            self.hdrs_ptr = std::ptr::null_mut();
            self.items_ptr = std::ptr::NonNull::<map::JitMap>::dangling().as_ptr();
            self.len = 0;
            self.cap = 0;
            *dst_items = unsafe { Vec::from_raw_parts(items_ptr, len, cap) };
            if hdrs_ptr.is_null() {
                dst_hdrs.clear();
                dst_hdrs.extend(dst_items.iter().map(map::JitMap::scalar_header));
            } else {
                *dst_hdrs = unsafe { Vec::from_raw_parts(hdrs_ptr, len, cap) };
            }
        }
        *dst_hdrs_ptr = dst_hdrs.as_ptr();
    }
}

impl Drop for MapArena {
    fn drop(&mut self) {
        if self.cap != 0 {
            let len = self.len as usize;
            let cap = self.cap as usize;
            let items_ptr = self.items_ptr;
            let hdrs_ptr = self.hdrs_ptr;
            self.hdrs_ptr = std::ptr::null_mut();
            self.items_ptr = std::ptr::NonNull::<map::JitMap>::dangling().as_ptr();
            self.len = 0;
            self.cap = 0;
            unsafe {
                drop(Vec::from_raw_parts(items_ptr, len, cap));
                if !hdrs_ptr.is_null() {
                    drop(Vec::from_raw_parts(hdrs_ptr, len, cap));
                }
            }
        }
    }
}

const _: () = assert!(
    std::mem::size_of::<VecArena>() == 24 && std::mem::size_of::<MapArena>() == 24
);

#[derive(Default)]
pub(crate) struct BinaryColdArena {
    binaries: binary::BinaryPool,
    binary_headers: Vec<vec::VecHeader<u8>>,
    binary_caps: Vec<u64>,
}

#[derive(Default)]
pub(crate) struct HostBridgeCold {
    pinned_binary_buffers: Vec<binary::SharedBytes>,
    host_cells: Vec<host_heap::FastHostCell>,
    host_vm_cells: HashMap<usize, Value>,
    runtime_clone_plans: Vec<Arc<ClonePlan>>,
    runtime_clone_shapes: Vec<ValueShape>,
}

impl HostBridgeCold {
    #[inline]
    fn is_empty(&self) -> bool {
        self.pinned_binary_buffers.is_empty()
            && self.host_cells.is_empty()
            && self.host_vm_cells.is_empty()
            && self.runtime_clone_plans.is_empty()
            && self.runtime_clone_shapes.is_empty()
    }
}

/// Compact `<= 96 B` cold arena bundle (`P1-1`) where each rare sub-arena is allocated lazily.
pub(crate) struct SlimDataArenas {
    pub(crate) binaries: Option<Box<BinaryColdArena>>,
    pub(crate) frame_overflow: Box<[u64]>,
    pub(in crate::cranelift_jit) map_strings: Option<Box<map::FastIndexSet<map::MapString<'static>>>>,
    pub(crate) term_nodes: Option<Box<ArenaVec<u64>>>,
    pub(in crate::cranelift_jit) jsons: Option<Box<json_tape::JsonArena>>,
    pub(crate) host_bridge: Option<Box<HostBridgeCold>>,
}

const _: () = assert!(std::mem::size_of::<SlimDataArenas>() <= 96);

impl SlimDataArenas {
    #[inline]
    fn new_empty() -> Self {
        Self {
            binaries: None,
            frame_overflow: Box::new([]),
            map_strings: None,
            term_nodes: None,
            jsons: None,
            host_bridge: None,
        }
    }

    #[inline]
    fn is_completely_empty(&self) -> bool {
        self.binaries.as_ref().is_none_or(|b| b.binaries.len() == 0 && b.binary_headers.is_empty())
            && self.frame_overflow.is_empty()
            && self.map_strings.as_ref().is_none_or(|m| m.is_empty())
            && self.term_nodes.as_ref().is_none_or(|t| t.is_empty())
            && self.jsons.as_ref().is_none_or(|j| j.is_empty())
            && self.host_bridge.as_ref().is_none_or(|h| his_empty(h))
    }
}

#[inline]
fn his_empty(h: &HostBridgeCold) -> bool {
    h.is_empty()
}

pub(crate) const COLD_TAG_MASK: usize = 0b11;
pub(crate) const COLD_TAG_EMPTY: usize = 0b00;
pub(crate) const COLD_TAG_SINGLE_BIN0: usize = 0b01;
pub(crate) const COLD_TAG_OVERFLOW_ONLY: usize = 0b10;
pub(crate) const COLD_TAG_FULL: usize = 0b11;

/// Low-2-bit tagged cold pointer (`P1-1`) eliminating `Box<Enum>` max-variant size bloat:
/// - `00`: empty (`0 B` heap)
/// - `01`: `Box<binary::CowBinary>` (`32 B` exact heap allocation)
/// - `10`: `Box<Box<[u64]>>` (`16 B` fat-pointer box + exact `frame_overflow` slice)
/// - `11`: `Box<SlimDataArenas>` (`56 B <= 96 B` cold arena directory)
#[repr(transparent)]
pub(crate) struct TaggedColdPtr(usize);

impl TaggedColdPtr {
    #[inline]
    pub(crate) const fn empty() -> Self {
        Self(0)
    }

    #[inline]
    pub(crate) fn tag(&self) -> usize {
        if self.0 == 0 {
            COLD_TAG_EMPTY
        } else {
            self.0 & COLD_TAG_MASK
        }
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.0 == 0
    }

    #[inline]
    pub(crate) fn from_single_bin0(bin: binary::CowBinary) -> Self {
        Self::from_boxed_single_bin0(Box::new(bin))
    }

    #[inline]
    pub(crate) fn from_boxed_single_bin0(boxed: Box<binary::CowBinary>) -> Self {
        let raw = Box::into_raw(boxed) as usize;
        debug_assert_eq!(raw & COLD_TAG_MASK, 0);
        Self(raw | COLD_TAG_SINGLE_BIN0)
    }

    #[inline]
    pub(crate) fn from_overflow(ov: Box<[u64]>) -> Self {
        let raw = Box::into_raw(Box::new(ov)) as usize;
        debug_assert_eq!(raw & COLD_TAG_MASK, 0);
        Self(raw | COLD_TAG_OVERFLOW_ONLY)
    }

    #[inline]
    pub(crate) fn from_full(full: SlimDataArenas) -> Self {
        let raw = Box::into_raw(Box::new(full)) as usize;
        debug_assert_eq!(raw & COLD_TAG_MASK, 0);
        Self(raw | COLD_TAG_FULL)
    }

    #[inline]
    pub(crate) fn as_full(&self) -> Option<&SlimDataArenas> {
        if self.tag() == COLD_TAG_FULL {
            Some(unsafe { &*((self.0 & !COLD_TAG_MASK) as *const SlimDataArenas) })
        } else {
            None
        }
    }

    #[inline]
    pub(crate) fn as_full_mut(&mut self) -> Option<&mut SlimDataArenas> {
        if self.tag() == COLD_TAG_FULL {
            Some(unsafe { &mut *((self.0 & !COLD_TAG_MASK) as *mut SlimDataArenas) })
        } else {
            None
        }
    }

    #[inline]
    pub(crate) fn as_overflow(&self) -> Option<&[u64]> {
        match self.tag() {
            COLD_TAG_OVERFLOW_ONLY => {
                let b = unsafe { &*((self.0 & !COLD_TAG_MASK) as *const Box<[u64]>) };
                Some(b.as_ref())
            }
            COLD_TAG_FULL => {
                let f = unsafe { &*((self.0 & !COLD_TAG_MASK) as *const SlimDataArenas) };
                Some(f.frame_overflow.as_ref())
            }
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn take_single_bin0(&mut self) -> Option<Box<binary::CowBinary>> {
        if self.tag() == COLD_TAG_SINGLE_BIN0 {
            let ptr = (self.0 & !COLD_TAG_MASK) as *mut binary::CowBinary;
            self.0 = 0;
            Some(unsafe { Box::from_raw(ptr) })
        } else {
            None
        }
    }

    #[inline]
    pub(crate) fn clear(&mut self) {
        let raw = self.0;
        if raw == 0 {
            return;
        }
        self.0 = 0;
        let ptr = raw & !COLD_TAG_MASK;
        unsafe {
            match raw & COLD_TAG_MASK {
                COLD_TAG_SINGLE_BIN0 => drop(Box::from_raw(ptr as *mut binary::CowBinary)),
                COLD_TAG_OVERFLOW_ONLY => drop(Box::from_raw(ptr as *mut Box<[u64]>)),
                COLD_TAG_FULL => drop(Box::from_raw(ptr as *mut SlimDataArenas)),
                _ => {}
            }
        }
    }
}

impl Drop for TaggedColdPtr {
    fn drop(&mut self) {
        self.clear();
    }
}

const SLIM_GC_THRESH_MASK: u32 = 0x1FFF_FFFF;
const SLIM_FLAG_HOT_ACTIVE: u32 = 1 << 29;
const SLIM_FLAG_INIT_COMPACTED: u32 = 1 << 30;
const SLIM_FLAG_HAS_EMPTY_BIN0: u32 = 1 << 31;

/// 120-byte `SlimActorHeap` (`<= 120 B` payload fits inside a 128-byte allocator chunk including
/// 8-byte allocator metadata, saving 16 B/actor across 1M resident processes vs 128B->144B bin!).
pub(crate) struct SlimActorHeap {
    pub(crate) frame_tail: [u64; SLIM_FRAME_TAIL_WORDS],
    pub(crate) texts: text::TextArena,
    pub(crate) vecs: VecArena,
    pub(crate) maps: MapArena,
    heap_units_16b: u32,
    gc_thresh_and_flags: u32,
    pub(crate) cold: TaggedColdPtr,
    pub(crate) rare_aux_ptr: *mut (),
}

pub(crate) type ActorJitHeap = SlimActorHeap;

const _: () = assert!(std::mem::size_of::<SlimActorHeap>() == 120);
const _: () = assert!(std::mem::size_of::<binary::CowBinary>() <= 72);

unsafe impl Send for SlimActorHeap {}

impl SlimActorHeap {
    pub(crate) fn new_empty() -> Self {
        Self {
            frame_tail: [0u64; SLIM_FRAME_TAIL_WORDS],
            texts: text::TextArena::new(),
            vecs: VecArena::new(),
            maps: MapArena::new(),
            heap_units_16b: 0,
            gc_thresh_and_flags: (INITIAL_GC_HANDLE_THRESHOLD as u32) & SLIM_GC_THRESH_MASK,
            cold: TaggedColdPtr::empty(),
            rare_aux_ptr: std::ptr::null_mut(),
        }
    }

    #[inline]
    pub(crate) fn heap_bytes(&self) -> usize {
        (self.heap_units_16b as usize) * 16
    }

    #[inline]
    pub(crate) fn set_heap_bytes(&mut self, bytes: usize) {
        self.heap_units_16b = bytes.div_ceil(16).min(u32::MAX as usize) as u32;
    }

    #[inline]
    pub(crate) fn gc_threshold(&self) -> u32 {
        self.gc_thresh_and_flags & SLIM_GC_THRESH_MASK
    }

    #[inline]
    pub(crate) fn set_gc_threshold(&mut self, thresh: u32) {
        let flags = self.gc_thresh_and_flags & !SLIM_GC_THRESH_MASK;
        self.gc_thresh_and_flags = flags | (thresh.min(SLIM_GC_THRESH_MASK) & SLIM_GC_THRESH_MASK);
    }

    #[inline]
    pub(crate) fn init_compacted(&self) -> bool {
        (self.gc_thresh_and_flags & SLIM_FLAG_INIT_COMPACTED) != 0
    }

    #[inline]
    pub(crate) fn set_init_compacted(&mut self, v: bool) {
        if v {
            self.gc_thresh_and_flags |= SLIM_FLAG_INIT_COMPACTED;
        } else {
            self.gc_thresh_and_flags &= !SLIM_FLAG_INIT_COMPACTED;
        }
    }

    #[inline]
    pub(crate) fn hot_active(&self) -> bool {
        (self.gc_thresh_and_flags & SLIM_FLAG_HOT_ACTIVE) != 0
    }

    #[inline]
    pub(crate) fn set_hot_active(&mut self, v: bool) {
        if v {
            self.gc_thresh_and_flags |= SLIM_FLAG_HOT_ACTIVE;
        } else {
            self.gc_thresh_and_flags &= !SLIM_FLAG_HOT_ACTIVE;
        }
    }

    #[inline]
    pub(crate) fn has_empty_bin0(&self) -> bool {
        (self.gc_thresh_and_flags & SLIM_FLAG_HAS_EMPTY_BIN0) != 0
    }

    #[inline]
    fn set_has_empty_bin0(&mut self, v: bool) {
        if v {
            self.gc_thresh_and_flags |= SLIM_FLAG_HAS_EMPTY_BIN0;
        } else {
            self.gc_thresh_and_flags &= !SLIM_FLAG_HAS_EMPTY_BIN0;
        }
    }

    #[inline]
    fn is_cold_full(&self) -> bool {
        self.cold.tag() == COLD_TAG_FULL
    }

    #[inline]
    fn promote_cold_full(&mut self) -> &mut SlimDataArenas {
        if !self.is_cold_full() {
            let mut full = SlimDataArenas::new_empty();
            if self.has_empty_bin0() {
                self.set_has_empty_bin0(false);
                let mut ba = BinaryColdArena::default();
                let view = binary::CowBinary::empty();
                ba.binaries.push(view);
                let sl = ba.binaries[0].as_slice();
                ba.binary_headers.push(vec::VecHeader {
                    ptr: sl.as_ptr(),
                    len: 0,
                });
                ba.binary_caps.push(binary::INLINE_BIN_CAP as u64);
                full.binaries = Some(Box::new(ba));
            } else if let Some(boxed_bin) = self.cold.take_single_bin0() {
                let view = *boxed_bin;
                let wcap = if matches!(&view, binary::CowBinary::Inline { .. }) {
                    binary::INLINE_BIN_CAP as u64
                } else {
                    0
                };
                let mut ba = BinaryColdArena::default();
                ba.binaries.push(view);
                let sl = ba.binaries[0].as_slice();
                ba.binary_headers.push(vec::VecHeader {
                    ptr: sl.as_ptr(),
                    len: sl.len() as u64,
                });
                ba.binary_caps.push(wcap);
                full.binaries = Some(Box::new(ba));
            } else if self.cold.tag() == COLD_TAG_OVERFLOW_ONLY {
                let raw = std::mem::replace(&mut self.cold, TaggedColdPtr::empty());
                let ptr = (raw.0 & !COLD_TAG_MASK) as *mut Box<[u64]>;
                std::mem::forget(raw);
                full.frame_overflow = unsafe { *Box::from_raw(ptr) };
            }
            self.cold = TaggedColdPtr::from_full(full);
        }
        self.cold.as_full_mut().expect("promoted full cold arenas")
    }

    #[inline]
    pub(crate) fn has_any_containers(&self) -> bool {
        !self.texts.is_empty()
            || !self.vecs.is_empty()
            || !self.maps.is_empty()
            || self.has_empty_bin0()
            || match self.cold.tag() {
                COLD_TAG_EMPTY | COLD_TAG_OVERFLOW_ONLY => false,
                COLD_TAG_SINGLE_BIN0 => true,
                COLD_TAG_FULL => {
                    let c = self.cold.as_full().unwrap();
                    c.map_strings.as_ref().is_some_and(|m| !m.is_empty())
                        || c.binaries.as_ref().is_some_and(|b| b.binaries.len() > 0)
                        || c.term_nodes.as_ref().is_some_and(|t| !t.is_empty())
                        || c.jsons.as_ref().is_some_and(|j| !j.is_empty())
                        || c.host_bridge.as_ref().is_some_and(|h| !h.is_empty())
                }
                _ => false,
            }
    }

    #[inline]
    pub(crate) fn overflow_words(&self) -> &[u64] {
        self.cold.as_overflow().unwrap_or(&[])
    }

    #[inline]
    pub(crate) fn set_overflow_words(&mut self, tail_after_20: &[u64], _shrink: bool) {
        if tail_after_20.is_empty() {
            match self.cold.tag() {
                COLD_TAG_OVERFLOW_ONLY => {
                    self.cold.clear();
                }
                COLD_TAG_FULL => {
                    if let Some(c) = self.cold.as_full_mut() {
                        c.frame_overflow = Box::new([]);
                        if c.is_completely_empty() {
                            self.cold.clear();
                        }
                    }
                }
                _ => {}
            }
        } else if self.cold.is_empty() && !self.has_empty_bin0() {
            self.cold = TaggedColdPtr::from_overflow(tail_after_20.to_vec().into_boxed_slice());
        } else if self.cold.tag() == COLD_TAG_OVERFLOW_ONLY {
            let ptr = (self.cold.0 & !COLD_TAG_MASK) as *mut Box<[u64]>;
            let slot = unsafe { &mut *ptr };
            if slot.len() == tail_after_20.len() {
                slot.copy_from_slice(tail_after_20);
            } else {
                *slot = tail_after_20.to_vec().into_boxed_slice();
            }
        } else {
            let c = self.promote_cold_full();
            if c.frame_overflow.len() == tail_after_20.len() {
                c.frame_overflow.copy_from_slice(tail_after_20);
            } else {
                c.frame_overflow = tail_after_20.to_vec().into_boxed_slice();
            }
        }
    }

    #[inline]
    pub(crate) fn ctx_has_any_heap(ctx: &JitContext<'_>) -> bool {
        !ctx.texts.is_empty()
            || !ctx.vecs.is_empty()
            || !ctx.maps.is_empty()
            || ctx.binaries.len() > 0
            || ctx.host_cells_len > 0
            || !ctx.host_cells.is_empty()
            || !ctx.term_nodes.is_empty()
            || !ctx.jsons.is_empty()
    }

    #[inline]
    fn ctx_needs_cold_arenas(ctx: &JitContext<'_>) -> bool {
        !ctx.map_strings.is_empty()
            || ctx.binaries.len() > 0
            || !ctx.pinned_binary_buffers.is_empty()
            || ctx.host_cells_len > 0
            || !ctx.host_cells.is_empty()
            || !ctx.host_vm_cells.is_empty()
            || !ctx.term_nodes.is_empty()
            || !ctx.jsons.is_empty()
            || !ctx.runtime_clone_plans.is_empty()
    }

    #[inline]
    pub(crate) fn ctx_total_handles(ctx: &JitContext<'_>) -> usize {
        ctx.texts.len()
            + ctx.vecs.len()
            + ctx.maps.len()
            + ctx.map_strings.len()
            + ctx.binaries.len()
            + ctx.host_cells_len
            + (ctx.term_nodes.len() / term_arena::TERM_NODE_WORDS)
            + ctx.jsons.len()
    }

    /// `O(1)` 24B-paired mount into `JitContext` (`#19`, `P0-9`, `0` handle loops!).
    #[inline]
    pub(crate) fn mount_into_ctx(&mut self, ctx: &mut JitContext<'_>) {
        std::mem::swap(&mut ctx.texts, &mut self.texts);
        ctx.text_fast_handle = u64::MAX;
        ctx.text_fast_ptr = std::ptr::null_mut();
        ctx.text_fast_len = 0;
        ctx.text_fast_cap = 0;

        self.vecs
            .mount_into(&mut ctx.vecs, &mut ctx.vec_headers, &mut ctx.vec_headers_ptr);
        ctx.vecs_len_dirty = false;
        ctx.scratch_vec_handle = u64::MAX;
        ctx.scratch_vec_handle2 = u64::MAX;

        self.maps.mount_into(
            &mut ctx.maps,
            &mut ctx.map_scalar_headers,
            &mut ctx.map_scalar_headers_ptr,
        );
        ctx.clear_string_key_cache_if_dirty();
        ctx.scratch_bin_handles = [u64::MAX, u64::MAX];
        ctx.clear_io_read_slots_if_dirty();
        ctx.bins_len_dirty = false;

        if self.has_empty_bin0() {
            self.set_has_empty_bin0(false);
            binary::mount_empty_slot0_fast(ctx);
        } else if let Some(mut boxed_bin) = self.cold.take_single_bin0() {
            let view = std::mem::replace(&mut *boxed_bin, binary::CowBinary::empty());
            ctx.recycled_single_bin0 = Some(boxed_bin);
            let _ = binary::push_view(ctx, view);
        } else if let Some(c) = self.cold.as_full_mut() {
            if let Some(ms) = c.map_strings.as_mut() {
                map::put_map_strings_from_static(&mut ctx.map_strings, ms);
            }
            if let Some(ba) = c.binaries.as_mut() {
                std::mem::swap(&mut ctx.binaries, &mut ba.binaries);
                std::mem::swap(&mut ctx.binary_headers, &mut ba.binary_headers);
                std::mem::swap(&mut ctx.binary_caps, &mut ba.binary_caps);
                ctx.binary_headers_ptr = ctx.binary_headers.as_ptr();
                ctx.binary_caps_ptr = ctx.binary_caps.as_ptr();
                ctx.first_writable_bin = 0;
            }
            if let Some(hb) = c.host_bridge.as_mut() {
                std::mem::swap(&mut ctx.pinned_binary_buffers, &mut hb.pinned_binary_buffers);
                std::mem::swap(&mut ctx.host_cells, &mut hb.host_cells);
                std::mem::swap(&mut ctx.host_vm_cells, &mut hb.host_vm_cells);
                ctx.host_cells_len = ctx.host_cells.len();
                ctx.host_cells_cap = ctx.host_cells.capacity();
                ctx.host_cells_ptr = if ctx.host_cells_cap > 0 {
                    ctx.host_cells.as_mut_ptr()
                } else {
                    std::ptr::null_mut()
                };
                std::mem::swap(&mut ctx.runtime_clone_plans, &mut hb.runtime_clone_plans);
                std::mem::swap(&mut ctx.runtime_clone_shapes, &mut hb.runtime_clone_shapes);
            }
            if let Some(tn) = c.term_nodes.as_mut() {
                std::mem::swap(&mut ctx.term_nodes, tn);
                ctx.sync_term_nodes_view();
            }
            if let Some(js) = c.jsons.as_mut() {
                std::mem::swap(&mut ctx.jsons, js);
            }
        }
        ctx.heap_bytes = self.heap_bytes();
    }

    /// Dirty-bit `O(1)` unmount from `JitContext` (`#19`, `0` length-scan loops on clean turns!).
    #[inline]
    pub(crate) fn unmount_from_ctx(&mut self, ctx: &mut JitContext<'_>) {
        ctx.sync_text_fast();
        if ctx.vecs_len_dirty && !ctx.vecs.is_empty() {
            vec::sync_all_vec_lens(ctx);
        }
        ctx.vecs_len_dirty = false;
        if ctx.bins_len_dirty && ctx.binaries.len() > 0 {
            binary::sync_all_binary_lens(ctx);
        }
        ctx.bins_len_dirty = false;
        if ctx.host_cells_len > 0 {
            host_heap::sync_host_cells_len(ctx);
        }

        std::mem::swap(&mut self.texts, &mut ctx.texts);
        ctx.text_fast_handle = u64::MAX;
        ctx.text_fast_ptr = std::ptr::null_mut();
        ctx.text_fast_len = 0;
        ctx.text_fast_cap = 0;

        let keep_unpaired_small = !self.hot_active();
        let taken_vecs = std::mem::take(&mut ctx.vecs);
        if keep_unpaired_small && taken_vecs.capacity() <= SMALL_UNPAIRED_HDR_CAP {
            ctx.vec_headers.clear();
            ctx.vec_headers_ptr = ctx.vec_headers.as_ptr();
            self.vecs = VecArena::from_unpaired_small(taken_vecs);
        } else {
            let taken_vhdrs = std::mem::take(&mut ctx.vec_headers);
            ctx.vec_headers_ptr = ctx.vec_headers.as_ptr();
            self.vecs = VecArena::from_paired(taken_vecs, taken_vhdrs);
        }
        ctx.scratch_vec_handle = u64::MAX;
        ctx.scratch_vec_handle2 = u64::MAX;

        let taken_maps = std::mem::take(&mut ctx.maps);
        if keep_unpaired_small && taken_maps.capacity() <= SMALL_UNPAIRED_HDR_CAP {
            ctx.map_scalar_headers.clear();
            ctx.map_scalar_headers_ptr = ctx.map_scalar_headers.as_ptr();
            self.maps = MapArena::from_unpaired_small(taken_maps);
        } else {
            let taken_mhdrs = std::mem::take(&mut ctx.map_scalar_headers);
            ctx.map_scalar_headers_ptr = ctx.map_scalar_headers.as_ptr();
            self.maps = MapArena::from_paired(taken_maps, taken_mhdrs);
        }
        ctx.clear_string_key_cache_if_dirty();
        ctx.scratch_bin_handles = [u64::MAX, u64::MAX];
        ctx.clear_io_read_slots_if_dirty();

        let single_unpinned_bin_only = self.cold.is_empty()
            && ctx.map_strings.is_empty()
            && ctx.binaries.len() == 1
            && ctx.pinned_binary_buffers.is_empty()
            && ctx.host_cells_len == 0
            && ctx.host_cells.is_empty()
            && ctx.host_vm_cells.is_empty()
            && ctx.term_nodes.is_empty()
            && ctx.jsons.is_empty()
            && ctx.runtime_clone_plans.is_empty();

        if single_unpinned_bin_only {
            if matches!(&ctx.binaries[0], binary::CowBinary::Inline { len: 0, .. }) {
                self.set_has_empty_bin0(true);
            } else {
                let b = std::mem::replace(&mut ctx.binaries[0], binary::CowBinary::empty());
                self.set_has_empty_bin0(false);
                self.cold = match ctx.recycled_single_bin0.take() {
                    Some(mut boxed) => {
                        *boxed = b;
                        TaggedColdPtr::from_boxed_single_bin0(boxed)
                    }
                    None => TaggedColdPtr::from_single_bin0(b),
                };
            }
            ctx.binaries.clear();
            ctx.binary_headers.clear();
            ctx.binary_caps.clear();
            ctx.binary_headers_ptr = ctx.binary_headers.as_ptr();
            ctx.binary_caps_ptr = ctx.binary_caps.as_ptr();
            ctx.first_writable_bin = usize::MAX;
        } else if self.is_cold_full() || Self::ctx_needs_cold_arenas(ctx) {
            let c = self.promote_cold_full();
            if !ctx.map_strings.is_empty() || c.map_strings.is_some() {
                let taken = map::take_map_strings_static(&mut ctx.map_strings);
                if taken.is_empty() && taken.capacity() == 0 {
                    c.map_strings = None;
                } else {
                    **c.map_strings.get_or_insert_with(Default::default) = taken;
                }
            }
            if ctx.binaries.len() > 0 || !ctx.binary_headers.is_empty() || c.binaries.is_some() {
                let ba = c.binaries.get_or_insert_with(Default::default);
                std::mem::swap(&mut ba.binaries, &mut ctx.binaries);
                std::mem::swap(&mut ba.binary_headers, &mut ctx.binary_headers);
                std::mem::swap(&mut ba.binary_caps, &mut ctx.binary_caps);
                ctx.binary_headers_ptr = ctx.binary_headers.as_ptr();
                ctx.binary_caps_ptr = ctx.binary_caps.as_ptr();
                ctx.first_writable_bin = usize::MAX;
                if ba.binaries.len() == 0 && ba.binary_headers.capacity() == 0 {
                    c.binaries = None;
                }
            }
            let need_hb = !ctx.pinned_binary_buffers.is_empty()
                || !ctx.host_cells.is_empty()
                || !ctx.host_vm_cells.is_empty()
                || !ctx.runtime_clone_plans.is_empty()
                || c.host_bridge.is_some();
            if need_hb {
                let hb = c.host_bridge.get_or_insert_with(Default::default);
                std::mem::swap(&mut hb.pinned_binary_buffers, &mut ctx.pinned_binary_buffers);
                std::mem::swap(&mut hb.host_cells, &mut ctx.host_cells);
                std::mem::swap(&mut hb.host_vm_cells, &mut ctx.host_vm_cells);
                ctx.host_cells_ptr = std::ptr::null_mut();
                ctx.host_cells_len = 0;
                ctx.host_cells_cap = 0;
                std::mem::swap(&mut hb.runtime_clone_plans, &mut ctx.runtime_clone_plans);
                std::mem::swap(&mut hb.runtime_clone_shapes, &mut ctx.runtime_clone_shapes);
                if hb.is_empty() && hb.host_cells.capacity() == 0 {
                    c.host_bridge = None;
                }
            }
            if !ctx.term_nodes.is_empty() || c.term_nodes.is_some() {
                let tn = c.term_nodes.get_or_insert_with(|| Box::new(ArenaVec::new_in(Arena)));
                std::mem::swap(tn.as_mut(), &mut ctx.term_nodes);
                ctx.sync_term_nodes_view();
                if tn.is_empty() && tn.capacity() == 0 {
                    c.term_nodes = None;
                }
            }
            if !ctx.jsons.is_empty() || c.jsons.is_some() {
                let js = c.jsons.get_or_insert_with(|| Box::new(json_tape::JsonArena::new()));
                std::mem::swap(js.as_mut(), &mut ctx.jsons);
                if js.is_empty() {
                    c.jsons = None;
                }
            }
            if c.is_completely_empty() {
                self.cold.clear();
            }
        }
        self.set_heap_bytes(ctx.heap_bytes);
        ctx.heap_bytes = 0;
    }
}

// ---------------------------------------------------------------------------
// Static-Root Watermark Mark-Compact GC (`O(live)` at Clean Suspend Boundaries)
// ---------------------------------------------------------------------------

fn collect_map_key_text_offsets(shape: &ValueShape, base: usize, out: &mut Vec<usize>) -> usize {
    match shape {
        ValueShape::Text | ValueShape::HeapText => {
            out.push(base);
            1
        }
        ValueShape::Array(elem, len) if super::is_inline_array(elem, *len) => {
            let mut cursor = 0usize;
            for _ in 0..*len {
                cursor += collect_map_key_text_offsets(elem, base + cursor, out);
            }
            cursor
        }
        ValueShape::Struct { fields, .. } => {
            let mut cursor = 0usize;
            for (_, fs) in fields {
                cursor += collect_map_key_text_offsets(fs, base + cursor, out);
            }
            cursor
        }
        _ => slot_count(shape).unwrap_or(1),
    }
}

struct MarkRemap {
    texts: Vec<u32>,
    next_text: u32,
    bins: Vec<u32>,
    next_bin: u32,
    vecs: Vec<u32>,
    next_vec: u32,
    maps: Vec<u32>,
    next_map: u32,
    map_text_offsets: Vec<Vec<usize>>,
    map_keys: Vec<u32>,
    next_map_key: u32,
    host_cells: Vec<u32>,
    next_host_cell: u32,
    term_nodes: Vec<u32>,
    next_term_node: u32,
    live_jsons: Vec<(u32, u32)>,
    json_slots_to_patch: Vec<*mut u64>,
    shared_vec_arcs: std::collections::HashMap<usize, Arc<ArenaVec<u64>>>,
    shared_scalar_maps: std::collections::HashMap<usize, Arc<map::ScalarTable>>,
    shared_multi_maps: std::collections::HashMap<usize, Arc<map::MultiTable>>,
}

impl MarkRemap {
    fn new(ctx: &JitContext<'_>) -> Self {
        Self {
            texts: vec![u32::MAX; ctx.texts.len()],
            next_text: 0,
            bins: vec![u32::MAX; ctx.binaries.len()],
            next_bin: 0,
            vecs: vec![u32::MAX; ctx.vecs.len()],
            next_vec: 0,
            maps: vec![u32::MAX; ctx.maps.len()],
            next_map: 0,
            map_text_offsets: vec![Vec::new(); ctx.maps.len()],
            map_keys: vec![u32::MAX; ctx.map_strings.len()],
            next_map_key: 0,
            host_cells: vec![u32::MAX; ctx.host_cells_len],
            next_host_cell: 0,
            term_nodes: vec![u32::MAX; ctx.term_nodes.len() / term_arena::TERM_NODE_WORDS],
            next_term_node: 0,
            live_jsons: Vec::new(),
            json_slots_to_patch: Vec::new(),
            shared_vec_arcs: std::collections::HashMap::new(),
            shared_scalar_maps: std::collections::HashMap::new(),
            shared_multi_maps: std::collections::HashMap::new(),
        }
    }

    #[inline]
    fn mark_map_key_ordinal(&mut self, ord: u64) {
        if (ord & map::CONST_MAP_KEY_BIT) != 0 {
            return;
        }
        let idx = ord as usize;
        if idx < self.map_keys.len() && self.map_keys[idx] == u32::MAX {
            let nid = self.next_map_key;
            self.next_map_key += 1;
            self.map_keys[idx] = nid;
        }
    }
}

fn mark_and_remap_slots(
    ctx: &mut JitContext<'_>,
    host_heap_ops: &host_heap::Operations,
    state: &mut MarkRemap,
    shape: &ValueShape,
    slots: &mut [u64],
) {
    if is_self_contained_flat_shape(shape) {
        return;
    }
    if is_json_shape(shape) {
        let (doc_id, node_idx) = json_tape::unpack_json_handle(slots[0]);
        if doc_id < ctx.jsons.len() {
            state.live_jsons.push((doc_id as u32, node_idx as u32));
            state.json_slots_to_patch.push(&mut slots[0] as *mut u64);
        }
        return;
    }
    if is_heap_carrier(shape) {
        if term_arena::is_term_arena_handle(slots[0]) {
            let old_idx = (slots[0] & !term_arena::TERM_ARENA_BIT) as usize;
            if old_idx >= state.term_nodes.len() {
                return;
            }
            let mapped = state.term_nodes[old_idx];
            if mapped != u32::MAX {
                slots[0] = term_arena::TERM_ARENA_BIT | u64::from(mapped);
                return;
            }
            let new_id = state.next_term_node;
            state.next_term_node += 1;
            state.term_nodes[old_idx] = new_id;
            slots[0] = term_arena::TERM_ARENA_BIT | u64::from(new_id);

            let base = old_idx * term_arena::TERM_NODE_WORDS;
            let shape_id = ctx.term_nodes[base] as u32;
            let tag = ctx.term_nodes[base + 1];
            let mut h_slot = [ctx.term_nodes[base + 2]];
            match tag {
                6 => {
                    mark_and_remap_slots(ctx, host_heap_ops, state, &ValueShape::HeapText, &mut h_slot);
                    ctx.term_nodes[base + 2] = h_slot[0];
                }
                7 => {
                    mark_and_remap_slots(ctx, host_heap_ops, state, &ValueShape::Binary, &mut h_slot);
                    ctx.term_nodes[base + 2] = h_slot[0];
                }
                8 | 9 => {
                    if let Some((vec_shape, _)) =
                        term_arena::term_container_shapes(host_heap_ops, shape_id)
                    {
                        let vs = vec_shape.clone();
                        mark_and_remap_slots(ctx, host_heap_ops, state, &vs, &mut h_slot);
                        ctx.term_nodes[base + 2] = h_slot[0];
                    }
                }
                10 => {
                    if let Some((_, map_shape)) =
                        term_arena::term_container_shapes(host_heap_ops, shape_id)
                    {
                        let ms = map_shape.clone();
                        mark_and_remap_slots(ctx, host_heap_ops, state, &ms, &mut h_slot);
                        ctx.term_nodes[base + 2] = h_slot[0];
                    }
                }
                _ => {}
            }
            return;
        }
        let old_idx = slots[0] as usize;
        if old_idx >= state.host_cells.len() {
            return;
        }
        let mapped = state.host_cells[old_idx];
        if mapped != u32::MAX {
            slots[0] = u64::from(mapped);
            return;
        }
        let new_id = state.next_host_cell;
        state.next_host_cell += 1;
        state.host_cells[old_idx] = new_id;
        slots[0] = u64::from(new_id);

        let cell = ctx.host_cells[old_idx];
        if host_heap::is_local_term_meta(cell.meta) {
            let mut h_slot = [cell.words[1]];
            match cell.words[0] {
                6 => {
                    mark_and_remap_slots(ctx, host_heap_ops, state, &ValueShape::HeapText, &mut h_slot);
                    ctx.host_cells[old_idx].words[1] = h_slot[0];
                }
                7 => {
                    mark_and_remap_slots(ctx, host_heap_ops, state, &ValueShape::Binary, &mut h_slot);
                    ctx.host_cells[old_idx].words[1] = h_slot[0];
                }
                _ => {}
            }
            return;
        }
        if let Some((inner_shape, fast_len, compact_tag)) =
            host_heap::fast_cell_shape(host_heap_ops, cell.meta)
        {
            if !is_self_contained_flat_shape(inner_shape) {
                let mut unpacked = [0u64; 4];
                if compact_tag {
                    unpacked[0] = (cell.meta >> 24) & 0xFF;
                    unpacked[1..4].copy_from_slice(&cell.words);
                } else {
                    unpacked[..fast_len].copy_from_slice(&cell.words[..fast_len]);
                }
                mark_and_remap_slots(ctx, host_heap_ops, state, inner_shape, &mut unpacked[..fast_len]);
                if compact_tag {
                    ctx.host_cells[old_idx].words.copy_from_slice(&unpacked[1..4]);
                } else {
                    ctx.host_cells[old_idx].words[..fast_len]
                        .copy_from_slice(&unpacked[..fast_len]);
                }
            }
        }
        return;
    }

    match shape {
        ValueShape::Text | ValueShape::HeapText => {
            let h = slots[0];
            if (h & (text::CONST_TEXT_TAG | text::BORROWED_TEXT_TAG)) != 0 {
                return;
            }
            let old_idx = h as usize;
            if old_idx >= state.texts.len() {
                return;
            }
            let mapped = state.texts[old_idx];
            if mapped != u32::MAX {
                slots[0] = u64::from(mapped);
            } else {
                let new_id = state.next_text;
                state.next_text += 1;
                state.texts[old_idx] = new_id;
                slots[0] = u64::from(new_id);
            }
        }
        ValueShape::Binary => {
            let old_idx = slots[0] as usize;
            if old_idx >= state.bins.len() {
                return;
            }
            let mapped = state.bins[old_idx];
            if mapped != u32::MAX {
                slots[0] = u64::from(mapped);
            } else {
                let new_id = state.next_bin;
                state.next_bin += 1;
                state.bins[old_idx] = new_id;
                slots[0] = u64::from(new_id);
            }
        }
        ValueShape::Array(elem, len) if super::is_inline_array(elem, *len) => {
            if !is_self_contained_flat_shape(elem) {
                if let Some(es) = slot_count(elem) {
                    for i in 0..*len {
                        let start = i * es;
                        if start + es <= slots.len() {
                            mark_and_remap_slots(ctx, host_heap_ops, state, elem, &mut slots[start..start + es]);
                        }
                    }
                }
            }
        }
        ValueShape::Slice(elem) => {
            let (_, slen) = super::unpack_slice_meta(slots[1]);
            if slen == 0 || slots[0] == u64::MAX {
                slots[0] = u64::MAX;
                slots[1] = 0;
                return;
            }
            let vec_shape = ValueShape::Vector(elem.clone());
            mark_and_remap_slots(ctx, host_heap_ops, state, &vec_shape, &mut slots[..1]);
        }
        ValueShape::Vector(elem) | ValueShape::Array(elem, _) => {
            let old_idx = slots[0] as usize;
            if old_idx >= state.vecs.len() {
                return;
            }
            let mapped = state.vecs[old_idx];
            if mapped != u32::MAX {
                slots[0] = u64::from(mapped);
                return;
            }
            let new_id = state.next_vec;
            state.next_vec += 1;
            state.vecs[old_idx] = new_id;
            slots[0] = u64::from(new_id);

            if !is_self_contained_flat_shape(elem) {
                let elem_slots = ctx.vecs[old_idx].elem_slots;
                match std::mem::replace(
                    &mut ctx.vecs[old_idx].data,
                    vec::VecStorage::Owned(ArenaVec::new_in(Arena)),
                ) {
                    vec::VecStorage::Owned(mut owned_buf) => {
                        for chunk in owned_buf.chunks_exact_mut(elem_slots) {
                            mark_and_remap_slots(ctx, host_heap_ops, state, elem, chunk);
                        }
                        ctx.vecs[old_idx].data = vec::VecStorage::Owned(owned_buf);
                    }
                    vec::VecStorage::Shared { buf, start, end } => {
                        let key = Arc::as_ptr(&buf) as usize;
                        let new_arc = if let Some(existing) = state.shared_vec_arcs.get(&key) {
                            Arc::clone(existing)
                        } else {
                            let mut cloned_buf = (*buf).clone();
                            for chunk in cloned_buf.chunks_exact_mut(elem_slots) {
                                mark_and_remap_slots(ctx, host_heap_ops, state, elem, chunk);
                            }
                            let arc = Arc::new(cloned_buf);
                            state.shared_vec_arcs.insert(key, Arc::clone(&arc));
                            arc
                        };
                        ctx.vecs[old_idx].data = vec::VecStorage::Shared { buf: new_arc, start, end };
                    }
                    other => {
                        ctx.vecs[old_idx].data = other;
                    }
                }
            }
        }
        ValueShape::Map(_) => {
            let old_idx = slots[0] as usize;
            if old_idx >= state.maps.len() {
                return;
            }
            let mapped = state.maps[old_idx];
            if mapped != u32::MAX {
                slots[0] = u64::from(mapped);
                return;
            }
            let new_id = state.next_map;
            state.next_map += 1;
            state.maps[old_idx] = new_id;
            slots[0] = u64::from(new_id);

            let Ok((k_shape, v_shape)) = shape.map_parts() else {
                return;
            };
            if !state.map_keys.is_empty() {
                let mut text_offs = Vec::new();
                collect_map_key_text_offsets(k_shape, 0, &mut text_offs);
                if !text_offs.is_empty() {
                    ctx.maps[old_idx].visit_text_key_ordinals(&text_offs, |ord| {
                        state.mark_map_key_ordinal(ord);
                    });
                    state.map_text_offsets[old_idx] = text_offs;
                }
            }
            if !is_self_contained_flat_shape(v_shape) {
                let mut taken = std::mem::replace(
                    &mut ctx.maps[old_idx],
                    map::JitMap::Scalar {
                        max_len: 0,
                        val_shape_id: u32::MAX,
                        entries: Arc::new(map::ScalarTable::new()),
                    },
                );
                match &mut taken {
                    map::JitMap::Scalar { entries, .. } => {
                        if Arc::strong_count(entries) == 1 {
                            let st = Arc::get_mut(entries).unwrap();
                            let _ = st.for_each_val_mut(|val_word| {
                                mark_and_remap_slots(ctx, host_heap_ops, state, v_shape, std::slice::from_mut(val_word));
                                true
                            });
                        } else {
                            let key = Arc::as_ptr(entries) as usize;
                            let new_arc = if let Some(existing) = state.shared_scalar_maps.get(&key) {
                                Arc::clone(existing)
                            } else {
                                let mut cloned_st = (**entries).clone();
                                let _ = cloned_st.for_each_val_mut(|val_word| {
                                    mark_and_remap_slots(ctx, host_heap_ops, state, v_shape, std::slice::from_mut(val_word));
                                    true
                                });
                                let arc = Arc::new(cloned_st);
                                state.shared_scalar_maps.insert(key, Arc::clone(&arc));
                                arc
                            };
                            *entries = new_arc;
                        }
                    }
                    map::JitMap::Multi { entries, .. } => {
                        if Arc::strong_count(entries) == 1 {
                            let mt = Arc::get_mut(entries).unwrap();
                            let _ = mt.for_each_val_mut(|val_slice| {
                                mark_and_remap_slots(ctx, host_heap_ops, state, v_shape, val_slice);
                                true
                            });
                        } else {
                            let key = Arc::as_ptr(entries) as usize;
                            let new_arc = if let Some(existing) = state.shared_multi_maps.get(&key) {
                                Arc::clone(existing)
                            } else {
                                let mut cloned_mt = (**entries).clone();
                                let _ = cloned_mt.for_each_val_mut(|val_slice| {
                                    mark_and_remap_slots(ctx, host_heap_ops, state, v_shape, val_slice);
                                    true
                                });
                                let arc = Arc::new(cloned_mt);
                                state.shared_multi_maps.insert(key, Arc::clone(&arc));
                                arc
                            };
                            *entries = new_arc;
                        }
                    }
                    map::JitMap::ScalarPersistent { .. } | map::JitMap::Host { .. } => {}
                }
                ctx.maps[old_idx] = taken;
            }
        }
        ValueShape::Struct { fields, .. } => {
            let mut cursor = 0usize;
            for (_, fs) in fields {
                let Some(w) = slot_count(fs) else {
                    return;
                };
                mark_and_remap_slots(ctx, host_heap_ops, state, fs, &mut slots[cursor..cursor + w]);
                cursor += w;
            }
        }
        ValueShape::Option(inner) => {
            if super::has_u64_max_niche(inner) {
                if slots[0] != u64::MAX {
                    mark_and_remap_slots(ctx, host_heap_ops, state, inner, &mut slots[..1]);
                }
            } else if !super::is_niche_bool_option_inner(inner) && slots[0] != 0 {
                if let Some(w) = slot_count(inner) {
                    mark_and_remap_slots(ctx, host_heap_ops, state, inner, &mut slots[1..1 + w]);
                }
            }
        }
        ValueShape::Result(ok, err) => {
            let branch = if slots[0] == 0 { ok } else { err };
            if let Some(w) = slot_count(branch) {
                mark_and_remap_slots(ctx, host_heap_ops, state, branch, &mut slots[1..1 + w]);
            }
        }
        ValueShape::Enum { variants, .. } => {
            let tag = slots[0] as usize;
            if let Some((_, Some(ps))) = variants.get(tag) {
                if super::is_enum_cold_payload_in(variants, ps) {
                    let vec_shape = ValueShape::Vector(Box::new(ps.clone()));
                    mark_and_remap_slots(ctx, host_heap_ops, state, &vec_shape, &mut slots[1..2]);
                } else if let Some(w) = slot_count(ps) {
                    mark_and_remap_slots(ctx, host_heap_ops, state, ps, &mut slots[1..1 + w]);
                }
            }
        }
        _ => {}
    }
}

#[allow(clippy::too_many_lines)]
fn compact_ctx_from_frame_roots(
    ctx: &mut JitContext<'static>,
    table: &StacklessProcTable,
    mut frame_slices: Vec<(u16, u16, &mut [u64])>,
    shrink: bool,
) -> usize {
    ctx.sync_text_fast();
    if !ctx.vecs.is_empty() {
        vec::sync_all_vec_lens(ctx);
    }
    if ctx.binaries.len() > 0 {
        binary::sync_all_binary_lens(ctx);
    }
    if ctx.host_cells_len > 0 {
        host_heap::sync_host_cells_len(ctx);
    }

    let mut state = MarkRemap::new(ctx);
    for (fn_id, site_id, words) in &mut frame_slices {
        let Some(fn_meta) = table.funcs.get(*fn_id as usize) else {
            continue;
        };
        let s_idx = (*site_id as usize).saturating_sub(1);
        let Some(site_meta) = fn_meta.sites.get(s_idx) else {
            continue;
        };
        for &(word_off, width, ref shape) in &site_meta.root_ranges {
            if word_off + width <= words.len() {
                mark_and_remap_slots(
                    ctx,
                    &table.host_heap_ops,
                    &mut state,
                    shape,
                    &mut words[word_off..word_off + width],
                );
            }
        }
    }

    finish_compact_ctx_from_mark_state(ctx, state, shrink)
}

pub(in crate::cranelift_jit) fn compact_ctx_from_shape_roots(
    ctx: &mut JitContext<'_>,
    host_heap_ops: &host_heap::Operations,
    shapes: &[ValueShape],
    slots: &mut [u64],
    shrink: bool,
) -> usize {
    ctx.sync_text_fast();
    if !ctx.vecs.is_empty() {
        vec::sync_all_vec_lens(ctx);
    }
    if ctx.binaries.len() > 0 {
        binary::sync_all_binary_lens(ctx);
    }
    if ctx.host_cells_len > 0 {
        host_heap::sync_host_cells_len(ctx);
    }
    let mut state = MarkRemap::new(ctx);
    let mut cursor = 0usize;
    for shape in shapes {
        let Some(w) = slot_count(shape) else {
            break;
        };
        if cursor + w <= slots.len() {
            mark_and_remap_slots(ctx, host_heap_ops, &mut state, shape, &mut slots[cursor..cursor + w]);
        }
        cursor += w;
    }
    finish_compact_ctx_from_mark_state(ctx, state, shrink)
}

#[allow(clippy::too_many_lines)]
fn finish_compact_ctx_from_mark_state(
    ctx: &mut JitContext<'_>,
    mut state: MarkRemap,
    shrink: bool,
) -> usize {
    let mut live_bytes = 0usize;

    // 1. Compact `texts` and clear `string_key_cache` if dirty so no stale handle->key_id survives.
    if !state.texts.is_empty() {
        let text_bytes = ctx
            .texts
            .compact_keep(&state.texts, state.next_text as usize, shrink);
        live_bytes = live_bytes.saturating_add(text_bytes);
        ctx.text_fast_handle = u64::MAX;
        ctx.text_fast_ptr = std::ptr::null_mut();
        ctx.text_fast_len = 0;
        ctx.text_fast_cap = 0;
        ctx.clear_string_key_cache_if_dirty();
    } else if shrink {
        ctx.texts.shrink_unused_chunks();
    }

    // 2. Compact `binaries`.
    if !state.bins.is_empty() {
        let bin_bytes =
            binary::compact_binaries(ctx, &state.bins, state.next_bin as usize, shrink);
        live_bytes = live_bytes.saturating_add(bin_bytes);
    }

    // 3. Compact `vecs` & rebuild `vec_headers`.
    if !state.vecs.is_empty() {
        let new_n = state.next_vec as usize;
        if new_n == 0 {
            ctx.vecs.clear();
            ctx.vec_headers.clear();
            if shrink || ctx.vecs.capacity() > 64 {
                ctx.vecs.shrink_to(0);
                // keep Worker-TLS vec_headers warm
            }
        } else if !shrink
            && new_n == ctx.vecs.len()
            && state.vecs.iter().enumerate().all(|(i, &d)| d as usize == i)
        {
            // Refresh `vec_headers[i]` unconditionally: `mark_and_remap_slots` may have
            // detached a non-flat `VecStorage::Shared` slice into a fresh `Owned` buffer
            // (freeing the previous `Arc<ArenaVec<u64>>`), or a sibling clone may have died.
            for (i, v) in ctx.vecs.iter().enumerate() {
                ctx.vec_headers[i] = vec::make_vec_header(v);
                live_bytes = live_bytes.saturating_add(v.data.readable_cap() * 8 + 64);
            }
        } else {
            let cap = if shrink { new_n } else { new_n.next_power_of_two() };
            let mut ordered: Vec<Option<vec::JitVec>> = (0..new_n).map(|_| None).collect();
            for (old_idx, v) in ctx.vecs.drain(..).enumerate() {
                let dst = state.vecs[old_idx];
                if dst != u32::MAX {
                    ordered[dst as usize] = Some(v);
                }
            }
            let mut out_vecs = Vec::with_capacity(cap);
            let reuse_warm_hdrs = cap <= SMALL_UNPAIRED_HDR_CAP;
            let mut out_hdrs = if reuse_warm_hdrs {
                ctx.vec_headers.clear();
                Vec::new()
            } else {
                Vec::with_capacity(cap)
            };
            for opt in ordered {
                let mut v = opt.expect("mapped live JitVec");
                if shrink {
                    vec::shrink_vec_storage(&mut v);
                }
                live_bytes = live_bytes.saturating_add(v.data.readable_cap() * 8 + 64);
                let hdr = vec::make_vec_header(&v);
                out_vecs.push(v);
                if reuse_warm_hdrs {
                    ctx.vec_headers.push(hdr);
                } else {
                    out_hdrs.push(hdr);
                }
            }
            ctx.vecs = out_vecs;
            if !reuse_warm_hdrs {
                ctx.vec_headers = out_hdrs;
            }
        }
        ctx.vec_headers_ptr = ctx.vec_headers.as_ptr();
        ctx.scratch_vec_handle = u64::MAX;
        ctx.scratch_vec_handle2 = u64::MAX;
        ctx.recycled_vec = None;
    }

    // 4. Compact `maps`, compact `map_strings` dead keys, & rebuild `map_scalar_headers`.
    if !state.maps.is_empty() || !ctx.map_strings.is_empty() {
        let new_n = state.next_map as usize;
        let mut live_map_entries = 0usize;
        if new_n == 0 {
            ctx.maps.clear();
            ctx.map_scalar_headers.clear();
            if shrink || ctx.maps.capacity() > 64 {
                ctx.maps.shrink_to(0);
                // keep Worker-TLS map_scalar_headers warm
            }
            ctx.map_strings.clear();
            if shrink || ctx.map_strings.capacity() > 16 {
                ctx.map_strings.shrink_to(0);
            }
        } else {
            let new_key_n = state.next_map_key as usize;
            let keys_identity = new_key_n == ctx.map_strings.len()
                && state
                    .map_keys
                    .iter()
                    .enumerate()
                    .all(|(i, &d)| d as usize == i);
            let need_key_remap = !keys_identity;
            if need_key_remap || shrink {
                if new_key_n == 0 {
                    ctx.map_strings.clear();
                    if shrink || ctx.map_strings.capacity() > 16 {
                        ctx.map_strings.shrink_to(0);
                    }
                } else if need_key_remap {
                    let mut ordered_keys: Vec<Option<map::MapString<'_>>> =
                        (0..new_key_n).map(|_| None).collect();
                    let old_keys = std::mem::take(&mut ctx.map_strings);
                    for (old_k, entry) in old_keys.into_iter().enumerate() {
                        let dst = state.map_keys[old_k];
                        if dst != u32::MAX {
                            ordered_keys[dst as usize] = Some(entry);
                        }
                    }
                    let key_cap = if shrink { new_key_n } else { new_key_n.next_power_of_two() };
                    let mut rebuilt = map::FastIndexSet::with_capacity_and_hasher(key_cap, Default::default());
                    for opt in ordered_keys {
                        rebuilt.insert(opt.expect("mapped live MapString"));
                    }
                    if shrink {
                        rebuilt.shrink_to_fit();
                    }
                    ctx.map_strings = rebuilt;
                } else if shrink {
                    ctx.map_strings.shrink_to_fit();
                }
            }

            let maps_identity = !shrink
                && new_n == ctx.maps.len()
                && state.maps.iter().enumerate().all(|(i, &d)| d as usize == i);
            if maps_identity {
                for (i, m) in ctx.maps.iter_mut().enumerate() {
                    if (need_key_remap || shrink) && !state.map_text_offsets[i].is_empty() {
                        m.remap_text_key_ordinals(
                            &state.map_text_offsets[i],
                            &state.map_keys,
                            shrink,
                        );
                    }
                    // Refresh `map_scalar_headers[i]` unconditionally: `mark_and_remap_slots`
                    // calls `Arc::make_mut` on non-flat `JitMap::Scalar` / `JitMap::Multi(1x2)`
                    // tables (reallocating `flat` / `flat1x2`), and dropping dead clones restores
                    // `Arc::strong_count == 1` (`writable_cap > 0`).
                    ctx.map_scalar_headers[i] = m.scalar_header();
                    live_map_entries = live_map_entries.saturating_add(m.len());
                    live_bytes = live_bytes.saturating_add(m.len() * 32 + 64);
                }
            } else {
                let cap = if shrink { new_n } else { new_n.next_power_of_two() };
                let mut ordered: Vec<Option<(map::JitMap, Vec<usize>)>> =
                    (0..new_n).map(|_| None).collect();
                for (old_idx, m) in ctx.maps.drain(..).enumerate() {
                    let dst = state.maps[old_idx];
                    if dst != u32::MAX {
                        let offs = std::mem::take(&mut state.map_text_offsets[old_idx]);
                        ordered[dst as usize] = Some((m, offs));
                    }
                }
                let mut out_maps = Vec::with_capacity(cap);
                let reuse_warm_hdrs = cap <= SMALL_UNPAIRED_HDR_CAP;
                let mut out_hdrs = if reuse_warm_hdrs {
                    ctx.map_scalar_headers.clear();
                    Vec::new()
                } else {
                    Vec::with_capacity(cap)
                };
                for opt in ordered {
                    let (mut m, offs) = opt.expect("mapped live JitMap");
                    if (need_key_remap || shrink) && !offs.is_empty() {
                        m.remap_text_key_ordinals(&offs, &state.map_keys, shrink);
                    } else if shrink {
                        m.shrink_for_hibernate();
                    }
                    live_map_entries = live_map_entries.saturating_add(m.len());
                    live_bytes = live_bytes.saturating_add(m.len() * 32 + 64);
                    let hdr = m.scalar_header();
                    out_maps.push(m);
                    if reuse_warm_hdrs {
                        ctx.map_scalar_headers.push(hdr);
                    } else {
                        out_hdrs.push(hdr);
                    }
                }
                ctx.maps = out_maps;
                if !reuse_warm_hdrs {
                    ctx.map_scalar_headers = out_hdrs;
                }
            }
        }
        let key_str_bytes: usize = ctx
            .map_strings
            .iter()
            .map(|ms| match ms {
                map::MapString::Const(_, _) => 24,
                map::MapString::Owned(s) => 24 + s.len(),
            })
            .sum();
        live_bytes = live_bytes.saturating_add(live_map_entries * 16 + key_str_bytes);
        ctx.map_scalar_headers_ptr = if ctx.map_scalar_headers.capacity() > 0 {
            ctx.map_scalar_headers.as_ptr()
        } else {
            std::ptr::null()
        };
        ctx.clear_string_key_cache_if_dirty();
        ctx.recycled_multi_map = None;
    }

    // 5. Compact `host_cells` & `host_vm_cells`.
    if !state.host_cells.is_empty() {
        let new_n = state.next_host_cell as usize;
        if new_n == 0 {
            ctx.host_cells.clear();
            ctx.host_vm_cells.clear();
            if shrink || ctx.host_cells.capacity() > 64 {
                ctx.host_cells.shrink_to(0);
                ctx.host_vm_cells.shrink_to_fit();
            }
            ctx.host_cells_ptr = std::ptr::null_mut();
            ctx.host_cells_len = 0;
            ctx.host_cells_cap = 0;
        } else {
            let cap = if shrink { new_n } else { new_n.next_power_of_two() };
            let mut out_cells = vec![
                host_heap::FastHostCell {
                    meta: 0,
                    words: [0; 3],
                };
                new_n
            ];
            let mut out_vm = HashMap::new();
            for (old_idx, &dst) in state.host_cells.iter().enumerate() {
                if dst != u32::MAX {
                    let d = dst as usize;
                    out_cells[d] = ctx.host_cells[old_idx];
                    if let Some(v) = ctx.host_vm_cells.remove(&old_idx) {
                        out_vm.insert(d, v);
                    }
                    live_bytes = live_bytes.saturating_add(48);
                }
            }
            if !shrink && out_cells.capacity() < cap {
                out_cells.reserve(cap - out_cells.len());
            }
            ctx.host_cells = out_cells;
            ctx.host_vm_cells = out_vm;
            ctx.host_cells_len = new_n;
            ctx.host_cells_cap = ctx.host_cells.capacity();
            ctx.host_cells_ptr = ctx.host_cells.as_mut_ptr();
        }
    }

    // 6. Compact `term_nodes` (`TermArena`).
    if !state.term_nodes.is_empty() {
        let new_n = state.next_term_node as usize;
        if new_n == 0 {
            ctx.term_nodes.clear();
            if shrink || ctx.term_nodes.capacity() > 256 {
                ctx.term_nodes.shrink_to_fit();
            }
        } else {
            let mut out_nodes = ArenaVec::with_capacity_in(new_n * term_arena::TERM_NODE_WORDS, Arena);
            out_nodes.resize(new_n * term_arena::TERM_NODE_WORDS, 0);
            for (old_idx, &dst) in state.term_nodes.iter().enumerate() {
                if dst != u32::MAX {
                    let s_off = old_idx * term_arena::TERM_NODE_WORDS;
                    let d_off = (dst as usize) * term_arena::TERM_NODE_WORDS;
                    out_nodes[d_off..d_off + term_arena::TERM_NODE_WORDS]
                        .copy_from_slice(&ctx.term_nodes[s_off..s_off + term_arena::TERM_NODE_WORDS]);
                }
            }
            live_bytes = live_bytes.saturating_add(new_n * 32);
            ctx.term_nodes = out_nodes;
        }
        ctx.sync_term_nodes_view();
    }

    // 7. Compact `jsons` (`JsonTape` arena with >4 KiB <1/8 live anti-pinning split).
    if !ctx.jsons.is_empty() {
        let (remap, json_bytes) = ctx.jsons.compact_from_live_handles(&state.live_jsons, shrink);
        for (&(old_d, old_n), &ptr) in state.live_jsons.iter().zip(state.json_slots_to_patch.iter()) {
            if let Some(&new_h) = remap.get(&(old_d, old_n)) {
                unsafe {
                    *ptr = new_h;
                }
            }
        }
        live_bytes = live_bytes.saturating_add(json_bytes);
    }

    ctx.heap_bytes = live_bytes;
    (state.next_text as usize)
        + (state.next_bin as usize)
        + (state.next_vec as usize)
        + (state.next_map as usize)
        + ctx.map_strings.len()
        + (state.next_host_cell as usize)
        + (state.next_term_node as usize)
        + ctx.jsons.len()
}

// ---------------------------------------------------------------------------
// Zero-`Value` Cross-Process Message & Container Transfer (`UnboxedProcMsg`)
// ---------------------------------------------------------------------------

const COMP_INLINE_WORDS: usize = 12;
const COMP_INLINE_TEXTS: usize = 4;
const TLS_UNBOXED_COMP_POOL_CAP: usize = 128;

#[derive(Clone, Debug)]
enum CompTextSlot {
    /// Zero-`Arc` compile-time constant string literal (`Copy` payload, `0` atomic refcount ops!).
    Const {
        pool_id: u32,
        idx: u32,
        s: &'static str,
    },
    Shared(Arc<String>),
}

impl CompTextSlot {
    #[inline]
    fn as_str(&self) -> &str {
        match self {
            Self::Const { s, .. } => s,
            Self::Shared(a) => a.as_str(),
        }
    }
}

#[derive(Clone, Debug)]
enum UnboxedVecData {
    /// Zero-copy `O(1)` `Arc<ArenaVec<u64>>` CoW transfer for flat-element `Vec`s (`Vec<u64>`, `Vec<BagItem>`, etc.).
    SharedFlat {
        elem_slots: usize,
        capacity: usize,
        buf: Arc<ArenaVec<u64>>,
        start: usize,
        end: usize,
    },
    PackedSharedFlat {
        stride: u8,
        signed: bool,
        capacity: usize,
        buf: Arc<ArenaVec<u64>>,
        start_elem: usize,
        end_elem: usize,
    },
    Words {
        elem_slots: usize,
        capacity: usize,
        words: Box<[u64]>,
    },
}

#[derive(Clone)]
enum UnboxedMapData {
    /// Zero-copy `O(1)` `Arc<ScalarTable>` CoW transfer for flat scalar or constant-string-keyed maps.
    SharedScalar {
        pool_id: u32,
        const_strs: Option<Arc<Vec<&'static str>>>,
        entries: Arc<map::ScalarTable>,
    },
    /// Zero-copy `O(1)` `Arc<PersistentScalarTable>` CoW transfer (`0` allocations).
    SharedScalarPersistent {
        entries: Arc<map::PersistentScalarTable>,
    },
    /// Zero-copy `O(1)` `Arc<MultiTable>` CoW transfer for flat-key/flat-val multi-slot maps (`0` allocations).
    SharedMulti {
        key_slots: usize,
        val_slots: usize,
        entries: Arc<map::MultiTable>,
    },
    /// Contiguous range inside `FlatEnvelope::word_tape` (`0` per-entry `Vec` allocations!).
    TapeSpan {
        key_slots: usize,
        val_slots: usize,
        count: usize,
        keys_off: usize,
        vals_off: usize,
    },
}

impl std::fmt::Debug for UnboxedMapData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SharedScalar { pool_id, entries, .. } => f
                .debug_struct("SharedScalar")
                .field("pool_id", pool_id)
                .field("len", &entries.len())
                .finish(),
            Self::SharedScalarPersistent { entries } => f
                .debug_struct("SharedScalarPersistent")
                .field("len", &entries.len())
                .finish(),
            Self::SharedMulti {
                key_slots,
                val_slots,
                entries,
            } => f
                .debug_struct("SharedMulti")
                .field("key_slots", key_slots)
                .field("val_slots", val_slots)
                .field("len", &entries.len())
                .finish(),
            Self::TapeSpan {
                key_slots,
                val_slots,
                count,
                keys_off,
                vals_off,
            } => f
                .debug_struct("TapeSpan")
                .field("key_slots", key_slots)
                .field("val_slots", val_slots)
                .field("count", count)
                .field("keys_off", keys_off)
                .field("vals_off", vals_off)
                .finish(),
        }
    }
}

pub(crate) type FlatEnvelope = UnboxedComposite;

#[derive(Clone, Debug, Default)]
pub(crate) struct UnboxedComposite {
    root_len: usize,
    cold_used: bool,
    root_inline: [u64; COMP_INLINE_WORDS],
    root_overflow: Vec<u64>,
    word_tape: Vec<u64>,
    texts_len: usize,
    texts_inline: [Option<CompTextSlot>; COMP_INLINE_TEXTS],
    texts_overflow: Vec<CompTextSlot>,
    binaries: Vec<VmSharedBytes>,
    vecs: Vec<UnboxedVecData>,
    maps: Vec<UnboxedMapData>,
    carriers: Vec<Value>,
    jsons: Vec<(Arc<json_tape::JsonTapeDoc>, u32)>,
}

impl UnboxedComposite {
    #[inline]
    fn clear_for_pool(&mut self) {
        self.root_len = 0;
        for slot in &mut self.texts_inline[..self.texts_len.min(COMP_INLINE_TEXTS)] {
            *slot = None;
        }
        self.texts_len = 0;
        if !self.cold_used {
            return;
        }
        self.cold_used = false;
        self.root_overflow.clear();
        if self.root_overflow.capacity() > 64 {
            self.root_overflow.shrink_to(0);
        }
        self.word_tape.clear();
        if self.word_tape.capacity() > 256 {
            self.word_tape.shrink_to(0);
        }
        self.texts_overflow.clear();
        if self.texts_overflow.capacity() > 16 {
            self.texts_overflow.shrink_to(0);
        }
        self.binaries.clear();
        if self.binaries.capacity() > 16 {
            self.binaries.shrink_to(0);
        }
        self.vecs.clear();
        if self.vecs.capacity() > 16 {
            self.vecs.shrink_to(0);
        }
        self.maps.clear();
        if self.maps.capacity() > 16 {
            self.maps.shrink_to(0);
        }
        self.carriers.clear();
        if self.carriers.capacity() > 16 {
            self.carriers.shrink_to(0);
        }
        self.jsons.clear();
        if self.jsons.capacity() > 16 {
            self.jsons.shrink_to(0);
        }
    }

    #[inline]
    fn init_root_len(&mut self, n: usize) {
        self.root_len = n;
        if n > COMP_INLINE_WORDS {
            self.cold_used = true;
            self.root_overflow.clear();
            self.root_overflow.resize(n, 0);
        } else {
            self.root_inline[..n].fill(0);
        }
    }

    #[inline]
    fn root_words(&self) -> &[u64] {
        if self.root_len <= COMP_INLINE_WORDS {
            &self.root_inline[..self.root_len]
        } else {
            &self.root_overflow[..self.root_len]
        }
    }

    #[inline]
    fn push_text_slot(&mut self, slot: CompTextSlot) -> u64 {
        let id = self.texts_len;
        self.texts_len += 1;
        if id < COMP_INLINE_TEXTS {
            self.texts_inline[id] = Some(slot);
        } else {
            self.cold_used = true;
            self.texts_overflow.push(slot);
        }
        id as u64
    }

    #[inline]
    fn push_text(&mut self, arc: Arc<String>) -> u64 {
        self.push_text_slot(CompTextSlot::Shared(arc))
    }

    #[inline]
    fn get_text_slot(&self, idx: usize) -> Option<&CompTextSlot> {
        if idx >= self.texts_len {
            return None;
        }
        if idx < COMP_INLINE_TEXTS {
            self.texts_inline[idx].as_ref()
        } else {
            self.texts_overflow.get(idx - COMP_INLINE_TEXTS)
        }
    }

    #[inline]
    fn take_or_clone_text_slot(&mut self, idx: usize) -> Option<CompTextSlot> {
        if idx >= self.texts_len {
            return None;
        }
        if idx < COMP_INLINE_TEXTS {
            self.texts_inline[idx].take()
        } else {
            self.texts_overflow.get(idx - COMP_INLINE_TEXTS).cloned()
        }
    }
}

#[inline]
fn export_ctx_text_slot(ctx: &mut JitContext<'_>, handle: u64) -> Option<CompTextSlot> {
    if (handle & text::CONST_TEXT_TAG) != 0
        && ctx.const_pool_id != 0
        && !ctx.const_static_strs.is_null()
    {
        let idx = (handle & !text::CONST_TEXT_TAG) as usize;
        let s = *(unsafe { &*ctx.const_static_strs }).get(idx)?;
        return Some(CompTextSlot::Const {
            pool_id: ctx.const_pool_id,
            idx: idx as u32,
            s,
        });
    }
    text::export_shared_arc(ctx, handle).map(CompTextSlot::Shared)
}

#[inline]
fn import_ctx_text_slot_owned(ctx: &mut JitContext<'_>, slot: CompTextSlot) -> Option<u64> {
    match slot {
        CompTextSlot::Const { pool_id, idx, s } => {
            if ctx.const_pool_id != 0 && ctx.const_pool_id == pool_id {
                Some(text::CONST_TEXT_TAG | u64::from(idx))
            } else {
                if !map::check_mem(ctx, s.len()) {
                    return None;
                }
                let id = ctx.texts.len() as u64;
                ctx.texts.push(s.to_owned());
                Some(id)
            }
        }
        CompTextSlot::Shared(arc) => {
            if !map::check_mem(ctx, arc.len()) {
                return None;
            }
            let id = ctx.texts.len() as u64;
            ctx.texts.push_shared(arc);
            Some(id)
        }
    }
}

#[inline]
fn import_ctx_text_slot_ref(ctx: &mut JitContext<'_>, slot: &CompTextSlot) -> Option<u64> {
    match slot {
        CompTextSlot::Const { pool_id, idx, s } => {
            if ctx.const_pool_id != 0 && ctx.const_pool_id == *pool_id {
                Some(text::CONST_TEXT_TAG | u64::from(*idx))
            } else {
                if !map::check_mem(ctx, s.len()) {
                    return None;
                }
                let id = ctx.texts.len() as u64;
                ctx.texts.push((*s).to_owned());
                Some(id)
            }
        }
        CompTextSlot::Shared(arc) => {
            if !map::check_mem(ctx, arc.len()) {
                return None;
            }
            let id = ctx.texts.len() as u64;
            ctx.texts.push_shared(Arc::clone(arc));
            Some(id)
        }
    }
}

thread_local! {
    #[allow(clippy::vec_box)]
    static TLS_UNBOXED_COMP_POOL: RefCell<Vec<Box<UnboxedComposite>>> = const { RefCell::new(Vec::new()) };
}

#[derive(Debug)]
pub(crate) struct UnboxedCompositeHandle(Option<Box<UnboxedComposite>>);

impl UnboxedCompositeHandle {
    #[inline]
    fn checkout() -> Self {
        let boxed = TLS_UNBOXED_COMP_POOL
            .try_with(|pool| pool.borrow_mut().pop())
            .ok()
            .flatten()
            .unwrap_or_default();
        Self(Some(boxed))
    }

    #[inline]
    fn get(&self) -> &UnboxedComposite {
        self.0.as_deref().expect("active UnboxedCompositeHandle")
    }

    #[inline]
    fn get_mut(&mut self) -> &mut UnboxedComposite {
        self.0.as_deref_mut().expect("active UnboxedCompositeHandle")
    }
}

impl Clone for UnboxedCompositeHandle {
    fn clone(&self) -> Self {
        let mut out = Self::checkout();
        *out.get_mut() = self.get().clone();
        out
    }
}

impl Drop for UnboxedCompositeHandle {
    #[inline]
    fn drop(&mut self) {
        if let Some(mut boxed) = self.0.take() {
            boxed.clear_for_pool();
            let _ = TLS_UNBOXED_COMP_POOL.try_with(|pool| {
                let mut pool = pool.borrow_mut();
                if pool.len() < TLS_UNBOXED_COMP_POOL_CAP {
                    pool.push(boxed);
                }
            });
        }
    }
}

const TLS_SMALL_WORDS_POOL_CAP: usize = 128;

#[derive(Clone, Copy, Debug)]
pub(crate) struct SmallWordsBuf {
    len: u8,
    active: u8,
    words: [u64; COMP_INLINE_WORDS],
}

struct TlsSmallWordsStack {
    len: std::cell::Cell<usize>,
    ptrs: [std::cell::Cell<*mut SmallWordsBuf>; TLS_SMALL_WORDS_POOL_CAP],
}

impl TlsSmallWordsStack {
    const fn new() -> Self {
        Self {
            len: std::cell::Cell::new(0),
            ptrs: [const { std::cell::Cell::new(std::ptr::null_mut()) }; TLS_SMALL_WORDS_POOL_CAP],
        }
    }
}

impl Drop for TlsSmallWordsStack {
    fn drop(&mut self) {
        let n = self.len.get();
        self.len.set(0);
        for slot in &self.ptrs[..n] {
            let p = slot.replace(std::ptr::null_mut());
            if !p.is_null() {
                unsafe { drop(Box::from_raw(p)) };
            }
        }
    }
}

thread_local! {
    static TLS_SMALL_WORDS_POOL: TlsSmallWordsStack = const { TlsSmallWordsStack::new() };
}

pub(crate) struct SmallWordsHandle(std::ptr::NonNull<SmallWordsBuf>);

unsafe impl Send for SmallWordsHandle {}
unsafe impl Sync for SmallWordsHandle {}

impl std::fmt::Debug for SmallWordsHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.get().fmt(f)
    }
}

impl SmallWordsHandle {
    #[inline(always)]
    fn checkout(len: u8, active: u8) -> Self {
        let ptr = TLS_SMALL_WORDS_POOL
            .try_with(|pool| {
                let n = pool.len.get();
                if n > 0 {
                    let idx = n - 1;
                    pool.len.set(idx);
                    Some(pool.ptrs[idx].get())
                } else {
                    None
                }
            })
            .ok()
            .flatten()
            .unwrap_or_else(|| {
                Box::into_raw(Box::new(SmallWordsBuf {
                    len: 0,
                    active: 0,
                    words: [0u64; COMP_INLINE_WORDS],
                }))
            });
        unsafe {
            (*ptr).len = len;
            (*ptr).active = active;
            Self(std::ptr::NonNull::new_unchecked(ptr))
        }
    }

    #[inline(always)]
    fn from_slice(words: &[u64]) -> Self {
        let n = words.len();
        debug_assert!(n <= COMP_INLINE_WORDS);
        let mut h = Self::checkout(n as u8, n as u8);
        h.get_mut().words[..n].copy_from_slice(words);
        h
    }

    #[inline(always)]
    fn get(&self) -> &SmallWordsBuf {
        unsafe { self.0.as_ref() }
    }

    #[inline(always)]
    fn get_mut(&mut self) -> &mut SmallWordsBuf {
        unsafe { self.0.as_mut() }
    }
}

impl Clone for SmallWordsHandle {
    #[inline]
    fn clone(&self) -> Self {
        let src = self.get();
        let mut out = Self::checkout(src.len, src.active);
        let aw = src.active as usize;
        out.get_mut().words[..aw].copy_from_slice(&src.words[..aw]);
        out
    }
}

impl Drop for SmallWordsHandle {
    #[inline(always)]
    fn drop(&mut self) {
        let ptr = self.0.as_ptr();
        let pushed = TLS_SMALL_WORDS_POOL
            .try_with(|pool| {
                let n = pool.len.get();
                if n < TLS_SMALL_WORDS_POOL_CAP {
                    pool.ptrs[n].set(ptr);
                    pool.len.set(n + 1);
                    true
                } else {
                    false
                }
            })
            .unwrap_or(false);
        if !pushed {
            unsafe { drop(Box::from_raw(ptr)) };
        }
    }
}

/// 24-byte (`<= 32B`) inline-envelope unboxed message carrier (`TAG_INLINE_MANAGED` inside
/// `Envelope`, zero outer `Box<UnboxedProcMsg>`, zero `Value` tree round-trip!).
#[derive(Clone, Debug)]
pub(crate) enum UnboxedProcMsg {
    SmallWords(SmallWordsHandle),
    FlatWords(Box<[u64]>),
    ConstText {
        pool_id: u32,
        idx: u32,
        s: &'static str,
    },
    Text(Arc<String>),
    Composite(UnboxedCompositeHandle),
}


impl UnboxedComposite {
    pub(in crate::cranelift_jit) fn pack_args_from_ctx(
        ctx: &mut JitContext<'_>,
        payload_args: &[(ValueShape, std::ops::Range<usize>)],
        total_slots: usize,
    ) -> Option<Self> {
        let mut comp = Self::default();
        comp.init_root_len(total_slots);
        let mut root_tmp = vec![0u64; total_slots];
        let mut cursor = 0usize;
        for (shape, range) in payload_args {
            let w = range.len();
            let src_copy: Vec<u64> = ctx.arg_slots.get(range.clone())?.to_vec();
            pack_composite_slots(ctx, shape, &src_copy, &mut comp, &mut root_tmp[cursor..cursor + w])?;
            cursor += w;
        }
        if total_slots <= COMP_INLINE_WORDS {
            comp.root_inline[..total_slots].copy_from_slice(&root_tmp);
        } else {
            comp.root_overflow = root_tmp;
        }
        Some(comp)
    }

    pub(in crate::cranelift_jit) fn unpack_args_into_ctx(
        &self,
        ctx: &mut JitContext<'_>,
        arg_shapes: &[ValueShape],
        dst_start: usize,
    ) -> bool {
        let src_root = self.root_words();
        let mut cursor = 0usize;
        for shape in arg_shapes {
            let Some(w) = slot_count(shape) else { return false };
            if cursor + w > src_root.len() || dst_start + cursor + w > ctx.arg_slots.len() {
                return false;
            }
            let mut tmp = vec![0u64; w];
            if unpack_composite_slots(ctx, shape, self, &src_root[cursor..cursor + w], &mut tmp).is_none() {
                return false;
            }
            ctx.arg_slots[dst_start + cursor..dst_start + cursor + w].copy_from_slice(&tmp);
            cursor += w;
        }
        true
    }

    pub(in crate::cranelift_jit) fn decode_args_to_values(
        &self,
        arg_shapes: &[ValueShape],
    ) -> Option<Vec<Value>> {
        let src_root = self.root_words();
        let mut out = Vec::with_capacity(arg_shapes.len());
        let mut cursor = 0usize;
        for shape in arg_shapes {
            let w = slot_count(shape)?;
            let (v, _) = composite_slots_to_value(shape, self, &src_root[cursor..cursor + w])?;
            cursor += w;
            out.push(v);
        }
        Some(out)
    }
}

impl UnboxedProcMsg {
    #[inline(always)]
    pub(crate) fn into_user_envelope(self, sender: cel_proc::Pid, unboxed_tag: u32) -> cel_proc::Envelope {
        if let Self::SmallWords(ref sw) = self {
            let b = sw.get();
            let aw = b.active as usize;
            if let Some(env) = cel_proc::Envelope::try_user_info_small_words(
                unboxed_tag,
                b.len,
                b.active,
                &b.words[..aw],
            ) {
                return env;
            }
        }
        cel_proc::Envelope::with_custom_tag(
            cel_proc::EnvelopeKind::UserInfo,
            0,
            unboxed_tag,
            sender.raw(),
            0,
            self,
        )
    }

    #[inline(always)]
    pub(crate) fn from_inline_small_envelope(env: &cel_proc::Envelope) -> Option<Self> {
        let mut words = [0u64; COMP_INLINE_WORDS];
        let (slot_len, active_len) = env.try_read_small_words(&mut words)?;
        let aw = (active_len as usize).min(COMP_INLINE_WORDS);
        let mut h = SmallWordsHandle::checkout(slot_len, active_len);
        h.get_mut().words[..aw].copy_from_slice(&words[..aw]);
        Some(Self::SmallWords(h))
    }
}

#[inline(always)]
pub(crate) fn unpack_inline_small_words_wakeup(
    ctx: &mut JitContext<'_>,
    plan_opt: Option<FastMsgPlan>,
    shape: &ValueShape,
    slot_len: u8,
    active_len: u8,
    words: &[u64; COMP_INLINE_WORDS],
    out_words: &mut [u64],
) -> Result<(), Fault> {
    let buf = SmallWordsBuf {
        len: slot_len,
        active: active_len,
        words: *words,
    };
    if let Some(plan) = plan_opt {
        unpack_small_words_with_plan(ctx, plan, &buf, out_words)
    } else {
        unpack_small_words_by_shape(ctx, shape, &buf, out_words)
    }
}

impl UnboxedProcMsg {
    #[inline]
    pub(crate) fn from_tcp_data(atom_raw: u64, sock: u64, bytes: VmSharedBytes) -> Self {
        if let Some(inline_w) = encode_inline_bin_word(bytes.as_slice()) {
            return Self::SmallWords(SmallWordsHandle::from_slice(&[atom_raw, sock, inline_w]));
        }
        let mut handle = UnboxedCompositeHandle::checkout();
        let comp = handle.get_mut();
        comp.init_root_len(3);
        comp.cold_used = true;
        comp.root_inline[0] = atom_raw;
        comp.root_inline[1] = sock;
        comp.root_inline[2] = 0;
        comp.binaries.push(bytes);
        Self::Composite(handle)
    }

    #[inline]
    pub(crate) fn from_tcp_error(atom_raw: u64, sock: u64, reason: String) -> Self {
        let mut handle = UnboxedCompositeHandle::checkout();
        let comp = handle.get_mut();
        comp.init_root_len(3);
        comp.root_inline[0] = atom_raw;
        comp.root_inline[1] = sock;
        comp.root_inline[2] = comp.push_text_slot(CompTextSlot::Shared(Arc::new(reason)));
        Self::Composite(handle)
    }
}

const _: () = assert!(
    std::mem::size_of::<UnboxedProcMsg>() <= 32 && std::mem::align_of::<UnboxedProcMsg>() <= 8
);

const INLINE_MSG_BIN_TAG: u64 = 0x8000_0000_0000_0000;
const COMP_INLINE_BINS: usize = 2;

#[inline(always)]
fn encode_inline_bin_word(bytes: &[u8]) -> Option<u64> {
    let n = bytes.len();
    if n > 7 {
        return None;
    }
    let mut raw = [0u8; 8];
    raw[..n].copy_from_slice(bytes);
    raw[7] = 0x80 | (n as u8);
    Some(u64::from_le_bytes(raw))
}

#[inline(always)]
fn decode_inline_bin_word(word: u64) -> Option<([u8; 7], usize)> {
    if (word & INLINE_MSG_BIN_TAG) == 0 {
        return None;
    }
    let raw = word.to_le_bytes();
    let n = (raw[7] & 0x7F) as usize;
    if n > 7 {
        return None;
    }
    let mut out = [0u8; 7];
    out[..n].copy_from_slice(&raw[..n]);
    Some((out, n))
}

#[inline]
fn export_ctx_bin_word(
    ctx: &mut JitContext<'_>,
    handle: u64,
    comp: &mut UnboxedComposite,
) -> Option<u64> {
    let idx = handle as usize;
    binary::sync_binary_len(ctx, idx);
    let b = ctx.binaries.get(idx)?;
    if let Some(w) = encode_inline_bin_word(b.as_slice()) {
        return Some(w);
    }
    comp.cold_used = true;
    let bytes = binary::export_shared_bytes(ctx, idx);
    let id = comp.binaries.len() as u64;
    comp.binaries.push(bytes);
    Some(id)
}

#[inline]
fn import_ctx_bin_word(
    ctx: &mut JitContext<'_>,
    word: u64,
    comp: &UnboxedComposite,
) -> Option<u64> {
    if let Some((buf7, n)) = decode_inline_bin_word(word) {
        if !map::check_mem(ctx, n) {
            return None;
        }
        return binary::push_view(ctx, binary::CowBinary::from_slice(&buf7[..n]));
    }
    let b = comp.binaries.get(word as usize)?;
    if !map::check_mem(ctx, b.len()) {
        return None;
    }
    binary::push_view(ctx, binary::CowBinary::from_shared(b))
}

fn pack_composite_slots(
    ctx: &mut JitContext<'_>,
    shape: &ValueShape,
    src: &[u64],
    comp: &mut UnboxedComposite,
    dst: &mut [u64],
) -> Option<()> {
    comp.cold_used = true;
    if is_self_contained_flat_shape(shape) {
        dst.copy_from_slice(src);
        return Some(());
    }
    if is_json_shape(shape) {
        let (doc_id, node_idx) = json_tape::unpack_json_handle(src[0]);
        let doc = ctx.jsons.get_doc(doc_id)?;
        let node = doc.nodes.get(node_idx)?;
        let span_len = (node.end - node.start) as usize;
        let pair = if doc.raw.len() > 4096 && span_len.saturating_mul(8) < doc.raw.len() {
            let sub = json_tape::JsonTapeDoc::from_trusted_or_raw(&doc.raw[node.start as usize..node.end as usize]);
            (sub, 0u32)
        } else {
            (Arc::clone(doc), node_idx as u32)
        };
        let id = comp.jsons.len() as u64;
        comp.jsons.push(pair);
        dst[0] = id;
        return Some(());
    }
    if is_heap_carrier(shape) {
        host_heap::sync_host_cells_len(ctx);
        let val = host_heap::export(ctx, src[0])?;
        let id = comp.carriers.len() as u64;
        comp.carriers.push(val);
        dst[0] = id;
        return Some(());
    }
    match shape {
        ValueShape::Text | ValueShape::HeapText => {
            let slot = export_ctx_text_slot(ctx, src[0])?;
            dst[0] = comp.push_text_slot(slot);
            Some(())
        }
        ValueShape::Binary => {
            dst[0] = export_ctx_bin_word(ctx, src[0], comp)?;
            Some(())
        }
        ValueShape::Array(elem, len) if super::is_inline_array(elem, *len) => {
            let es = slot_count(elem)?;
            for i in 0..*len {
                pack_composite_slots(ctx, elem, &src[i * es..(i + 1) * es], comp, &mut dst[i * es..(i + 1) * es])?;
            }
            Some(())
        }
        ValueShape::Slice(elem) => {
            let (start, slen) = super::unpack_slice_meta(src[1]);
            if slen == 0 {
                dst[0] = u64::MAX;
                dst[1] = 0;
                return Some(());
            }
            if src[0] == u64::MAX {
                return None;
            }
            let idx = usize::try_from(src[0]).ok()?;
            vec::sync_vec_len(ctx, idx);
            if start.checked_add(slen)? > ctx.vecs.get(idx)?.len() {
                return None;
            }
            if is_self_contained_flat_shape(elem) {
                let item = match vec::share_flat_storage(ctx, idx)? {
                    vec::SharedVecExport::Words { elem_slots, buf, start: bs, .. } => {
                        let s = bs + start * elem_slots;
                        let e = s + slen * elem_slots;
                        UnboxedVecData::SharedFlat { elem_slots, capacity: slen, buf, start: s, end: e }
                    }
                    vec::SharedVecExport::Packed { stride, signed, buf, start_elem: bs, .. } => {
                        let s = bs + start;
                        let e = s + slen;
                        UnboxedVecData::PackedSharedFlat { stride, signed, capacity: slen, buf, start_elem: s, end_elem: e }
                    }
                };
                let id = comp.vecs.len() as u64;
                comp.vecs.push(item);
                dst[0] = id;
                dst[1] = super::pack_slice_meta(0, slen)?;
                return Some(());
            }
            let elem_slots = ctx.vecs[idx].elem_slots;
            let s_w = start.checked_mul(elem_slots)?;
            let total_words = slen.checked_mul(elem_slots)?;
            let raw_words: Vec<u64> = ctx.vecs[idx].data.as_slice().get(s_w..s_w + total_words)?.to_vec();
            let mut out_w = vec![0u64; total_words];
            for (src_chunk, dst_chunk) in raw_words
                .chunks_exact(elem_slots)
                .zip(out_w.chunks_exact_mut(elem_slots))
            {
                pack_composite_slots(ctx, elem, src_chunk, comp, dst_chunk)?;
            }
            let id = comp.vecs.len() as u64;
            comp.vecs.push(UnboxedVecData::Words {
                elem_slots,
                capacity: slen,
                words: out_w.into_boxed_slice(),
            });
            dst[0] = id;
            dst[1] = super::pack_slice_meta(0, slen)?;
            Some(())
        }
        ValueShape::Vector(elem) | ValueShape::Array(elem, _) => {
            let idx = src[0] as usize;
            if is_self_contained_flat_shape(elem) {
                let item = match vec::share_flat_storage(ctx, idx)? {
                    vec::SharedVecExport::Words { elem_slots, capacity, buf, start, end } => {
                        UnboxedVecData::SharedFlat { elem_slots, capacity, buf, start, end }
                    }
                    vec::SharedVecExport::Packed { stride, signed, capacity, buf, start_elem, end_elem } => {
                        UnboxedVecData::PackedSharedFlat { stride, signed, capacity, buf, start_elem, end_elem }
                    }
                };
                let id = comp.vecs.len() as u64;
                comp.vecs.push(item);
                dst[0] = id;
                return Some(());
            }
            vec::sync_vec_len(ctx, idx);
            let elem_slots = ctx.vecs.get(idx)?.elem_slots;
            let cap = ctx.vecs[idx].cap_elems();
            let vlen = ctx.vecs[idx].len();
            let total_words = vlen.checked_mul(elem_slots)?;
            let raw_words: Vec<u64> = ctx.vecs[idx].data.as_slice().get(..total_words)?.to_vec();
            let mut out_w = vec![0u64; total_words];
            for (src_chunk, dst_chunk) in raw_words
                .chunks_exact(elem_slots)
                .zip(out_w.chunks_exact_mut(elem_slots))
            {
                pack_composite_slots(ctx, elem, src_chunk, comp, dst_chunk)?;
            }
            let id = comp.vecs.len() as u64;
            comp.vecs.push(UnboxedVecData::Words {
                elem_slots,
                capacity: cap.max(vlen),
                words: out_w.into_boxed_slice(),
            });
            dst[0] = id;
            Some(())
        }
        ValueShape::Map(_) => {
            let (k_shape_raw, v_shape_raw) = shape.map_parts().ok()?;
            let k_shape = k_shape_raw.clone();
            let v_shape = v_shape_raw.clone();
            let key_slots = slot_count(&k_shape)?;
            let val_slots = slot_count(&v_shape)?;
            let idx = src[0] as usize;
            if !map::ensure_native_map(ctx, idx) {
                return None;
            }

            // Zero-copy `O(1)` `Arc<ScalarTable>` CoW transfer for flat scalar maps and
            // constant-string-keyed scalar maps!
            if key_slots == 1 && val_slots == 1 && is_self_contained_flat_shape(&v_shape) {
                let shared_scalar_opt = match ctx.maps.get(idx)? {
                    map::JitMap::Scalar { entries, .. } => {
                        if is_self_contained_flat_shape(&k_shape) {
                            Some((0u32, None, Arc::clone(entries)))
                        } else if matches!(k_shape, ValueShape::Text | ValueShape::HeapText)
                            && ctx.const_pool_id != 0
                            && !ctx.const_static_strs.is_null()
                            && entries
                                .iter()
                                .all(|(&k, _)| (k & map::CONST_MAP_KEY_BIT) != 0)
                        {
                            let svec = unsafe { (&*ctx.const_static_strs).clone() };
                            Some((ctx.const_pool_id, Some(Arc::new(svec)), Arc::clone(entries)))
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                if let Some((pool_id, const_strs, entries)) = shared_scalar_opt {
                    if let Some(hdr) = ctx.map_scalar_headers.get_mut(idx) {
                        hdr.writable_cap = 0;
                    }
                    let id = comp.maps.len() as u64;
                    comp.maps.push(UnboxedMapData::SharedScalar {
                        pool_id,
                        const_strs,
                        entries,
                    });
                    dst[0] = id;
                    return Some(());
                }
            }

            if is_self_contained_flat_shape(&k_shape) && is_self_contained_flat_shape(&v_shape) {
                let shared_other = match ctx.maps.get(idx)? {
                    map::JitMap::ScalarPersistent { entries, .. } => {
                        Some(UnboxedMapData::SharedScalarPersistent {
                            entries: Arc::clone(entries),
                        })
                    }
                    map::JitMap::Multi { entries, .. } => Some(UnboxedMapData::SharedMulti {
                        key_slots,
                        val_slots,
                        entries: Arc::clone(entries),
                    }),
                    _ => None,
                };
                if let Some(mdata) = shared_other {
                    if let Some(hdr) = ctx.map_scalar_headers.get_mut(idx) {
                        hdr.writable_cap = 0;
                    }
                    let id = comp.maps.len() as u64;
                    comp.maps.push(mdata);
                    dst[0] = id;
                    return Some(());
                }
            }

            enum FlatMapRaw {
                Host(celc_mir::ordered_map::OrderedMap),
                Flat { count: usize, raw: Vec<u64> },
            }
            let snap = match ctx.maps.get(idx)? {
                map::JitMap::Host { entries, .. } => FlatMapRaw::Host((**entries).clone()),
                map::JitMap::Scalar { entries, .. } => {
                    let count = entries.len();
                    let mut raw = Vec::with_capacity(count * 2);
                    for (&k, &v) in entries.iter() {
                        raw.push(k);
                        raw.push(v);
                    }
                    FlatMapRaw::Flat { count, raw }
                }
                map::JitMap::ScalarPersistent { entries, .. } => {
                    let count = entries.len();
                    let mut raw = Vec::with_capacity(count * 2);
                    for &(k, v) in entries.iter() {
                        raw.push(k);
                        raw.push(v);
                    }
                    FlatMapRaw::Flat { count, raw }
                }
                map::JitMap::Multi { entries, .. } => {
                    let count = entries.len();
                    let mut raw = Vec::with_capacity(count * (key_slots + val_slots));
                    for (k, v) in entries.iter() {
                        raw.extend_from_slice(k);
                        raw.extend_from_slice(v);
                    }
                    FlatMapRaw::Flat { count, raw }
                }
            };

            let count = match &snap {
                FlatMapRaw::Host(e) => e.len(),
                FlatMapRaw::Flat { count, .. } => *count,
            };
            let mut keys_tmp = vec![0u64; count * key_slots];
            let mut vals_tmp = vec![0u64; count * val_slots];
            match snap {
                FlatMapRaw::Host(entries) => {
                    for (i, (kv, vv)) in entries.iter().enumerate() {
                        pack_value_into_composite(
                            &k_shape,
                            kv,
                            comp,
                            &mut keys_tmp[i * key_slots..(i + 1) * key_slots],
                        )?;
                        pack_value_into_composite(
                            &v_shape,
                            vv,
                            comp,
                            &mut vals_tmp[i * val_slots..(i + 1) * val_slots],
                        )?;
                    }
                }
                FlatMapRaw::Flat { count, raw } => {
                    let stride = key_slots + val_slots;
                    for i in 0..count {
                        let base = i * stride;
                        pack_map_key_slots(
                            ctx,
                            &k_shape,
                            &raw[base..base + key_slots],
                            comp,
                            &mut keys_tmp[i * key_slots..(i + 1) * key_slots],
                        )?;
                        pack_composite_slots(
                            ctx,
                            &v_shape,
                            &raw[base + key_slots..base + stride],
                            comp,
                            &mut vals_tmp[i * val_slots..(i + 1) * val_slots],
                        )?;
                    }
                }
            }
            let keys_off = comp.word_tape.len();
            comp.word_tape.extend_from_slice(&keys_tmp);
            let vals_off = comp.word_tape.len();
            comp.word_tape.extend_from_slice(&vals_tmp);
            let id = comp.maps.len() as u64;
            comp.maps.push(UnboxedMapData::TapeSpan {
                key_slots,
                val_slots,
                count,
                keys_off,
                vals_off,
            });
            dst[0] = id;
            Some(())
        }
        ValueShape::Struct { fields, .. } => {
            let mut cursor = 0usize;
            for (_, fs) in fields {
                let w = slot_count(fs)?;
                pack_composite_slots(
                    ctx,
                    fs,
                    &src[cursor..cursor + w],
                    comp,
                    &mut dst[cursor..cursor + w],
                )?;
                cursor += w;
            }
            Some(())
        }
        ValueShape::Option(inner) => {
            if super::has_u64_max_niche(inner) {
                if src[0] == u64::MAX {
                    dst[0] = u64::MAX;
                } else {
                    pack_composite_slots(ctx, inner, &src[..1], comp, &mut dst[..1])?;
                }
                return Some(());
            }
            if super::is_niche_bool_option_inner(inner) {
                dst[0] = src[0] & 0xFF;
                return Some(());
            }
            dst.fill(0);
            dst[0] = src[0];
            if src[0] != 0 {
                let w = slot_count(inner)?;
                pack_composite_slots(ctx, inner, &src[1..1 + w], comp, &mut dst[1..1 + w])?;
            }
            Some(())
        }
        ValueShape::Result(ok, err) => {
            dst.fill(0);
            dst[0] = src[0];
            let branch = if src[0] == 0 { ok } else { err };
            let w = slot_count(branch)?;
            pack_composite_slots(ctx, branch, &src[1..1 + w], comp, &mut dst[1..1 + w])?;
            Some(())
        }
        ValueShape::Enum { variants, .. } => {
            dst.fill(0);
            dst[0] = src[0];
            let (_, ps_opt) = variants.get(src[0] as usize)?;
            if let Some(ps) = ps_opt {
                if super::is_enum_cold_payload_in(variants, ps) {
                    let vec_shape = ValueShape::Vector(Box::new(ps.clone()));
                    pack_composite_slots(ctx, &vec_shape, &src[1..2], comp, &mut dst[1..2])?;
                } else {
                    let w = slot_count(ps)?;
                    pack_composite_slots(ctx, ps, &src[1..1 + w], comp, &mut dst[1..1 + w])?;
                }
            }
            Some(())
        }
        _ => None,
    }
}

fn pack_map_key_slots(
    ctx: &JitContext<'_>,
    shape: &ValueShape,
    src: &[u64],
    comp: &mut UnboxedComposite,
    dst: &mut [u64],
) -> Option<()> {
    match shape {
        ValueShape::HeapText | ValueShape::Text => {
            let raw_ord = src[0];
            if (raw_ord & map::CONST_MAP_KEY_BIT) != 0 {
                let cidx = (raw_ord & !map::CONST_MAP_KEY_BIT) as usize;
                if ctx.const_pool_id != 0 && !ctx.const_static_strs.is_null() {
                    let s = *(unsafe { &*ctx.const_static_strs }).get(cidx)?;
                    dst[0] = comp.push_text_slot(CompTextSlot::Const {
                        pool_id: ctx.const_pool_id,
                        idx: cidx as u32,
                        s,
                    });
                    return Some(());
                }
                let s = map::resolve_map_key_str(ctx, raw_ord)?;
                dst[0] = comp.push_text(Arc::new(s.to_owned()));
                return Some(());
            }
            let ord = usize::try_from(raw_ord).ok()?;
            let arc = match ctx.map_strings.get_index(ord)? {
                map::MapString::Const(_, const_handle) => {
                    let idx = (*const_handle & !text::CONST_TEXT_TAG) as usize;
                    if !ctx.const_text_arcs.is_null() {
                        let arcs = unsafe { &*ctx.const_text_arcs };
                        arcs.get(idx).cloned()?
                    } else {
                        Arc::new(ctx.map_strings.get_index(ord)?.as_str().to_owned())
                    }
                }
                map::MapString::Owned(arc) => Arc::clone(arc),
            };
            dst[0] = comp.push_text(arc);
            Some(())
        }
        ValueShape::Array(elem, len) if super::is_inline_array(elem, *len) => {
            let w = slot_count(elem)?;
            for i in 0..*len {
                let off = i * w;
                pack_map_key_slots(ctx, elem, &src[off..off + w], comp, &mut dst[off..off + w])?;
            }
            Some(())
        }
        ValueShape::Struct { fields, .. } => {
            let mut cursor = 0usize;
            for (_, fs) in fields {
                let w = slot_count(fs)?;
                pack_map_key_slots(
                    ctx,
                    fs,
                    &src[cursor..cursor + w],
                    comp,
                    &mut dst[cursor..cursor + w],
                )?;
                cursor += w;
            }
            Some(())
        }
        _ => {
            dst.copy_from_slice(src);
            Some(())
        }
    }
}

fn pack_value_into_composite(
    shape: &ValueShape,
    val: &Value,
    comp: &mut UnboxedComposite,
    dst: &mut [u64],
) -> Option<()> {
    comp.cold_used = true;
    if is_self_contained_flat_shape(shape) {
        let mut buf = [0u64; 16];
        if dst.len() <= 16 {
            let mut v = Vec::with_capacity(dst.len());
            encode_value(shape, val, &mut v)?;
            if v.len() != dst.len() {
                return None;
            }
            buf[..dst.len()].copy_from_slice(&v);
            dst.copy_from_slice(&buf[..dst.len()]);
            return Some(());
        }
        let mut v = Vec::with_capacity(dst.len());
        encode_value(shape, val, &mut v)?;
        if v.len() != dst.len() {
            return None;
        }
        dst.copy_from_slice(&v);
        return Some(());
    }
    if is_json_shape(shape) {
        let Value::Record(fields) = val else {
            return None;
        };
        let [Value::Text(s)] = fields.as_slice() else {
            return None;
        };
        let doc = json_tape::JsonTapeDoc::from_trusted_or_raw(s);
        let id = comp.jsons.len() as u64;
        comp.jsons.push((doc, 0));
        dst[0] = id;
        return Some(());
    }
    if is_heap_carrier(shape) {
        let Value::Record(fields) = val else {
            return None;
        };
        let [field] = fields.as_slice() else {
            return None;
        };
        let id = comp.carriers.len() as u64;
        comp.carriers.push(field.clone());
        dst[0] = id;
        return Some(());
    }
    match (shape, val) {
        (ValueShape::Text | ValueShape::HeapText, Value::Text(s)) => {
            dst[0] = comp.push_text(Arc::new(s.clone()));
            Some(())
        }
        (ValueShape::Binary, Value::Bytes(b)) => {
            if let Some(w) = encode_inline_bin_word(b.as_slice()) {
                dst[0] = w;
            } else {
                let id = comp.binaries.len() as u64;
                comp.binaries.push(b.clone());
                dst[0] = id;
            }
            Some(())
        }
        (ValueShape::Vector(elem), Value::Vector { elements, capacity }) => {
            let elem_slots = slot_count(elem)?;
            let mut words = vec![0u64; elements.len().checked_mul(elem_slots)?];
            for (i, ev) in elements.iter().enumerate() {
                pack_value_into_composite(
                    elem,
                    ev,
                    comp,
                    &mut words[i * elem_slots..(i + 1) * elem_slots],
                )?;
            }
            let id = comp.vecs.len() as u64;
            comp.vecs.push(UnboxedVecData::Words {
                elem_slots,
                capacity: (*capacity).max(elements.len()),
                words: words.into_boxed_slice(),
            });
            dst[0] = id;
            Some(())
        }
        (ValueShape::Array(elem, len), Value::Array(elements))
            if super::is_inline_array(elem, *len) =>
        {
            if elements.len() != *len { return None; }
            let es = slot_count(elem)?;
            for (i, ev) in elements.iter().enumerate() {
                pack_value_into_composite(elem, ev, comp, &mut dst[i * es..(i + 1) * es])?;
            }
            Some(())
        }
        (ValueShape::Slice(elem), Value::Slice(elements)) => {
            if elements.is_empty() {
                dst[0] = u64::MAX;
                dst[1] = 0;
                return Some(());
            }
            let meta = super::pack_slice_meta(0, elements.len())?;
            let elem_slots = slot_count(elem)?;
            let mut words = vec![0u64; elements.len().checked_mul(elem_slots)?];
            for (i, ev) in elements.iter().enumerate() {
                pack_value_into_composite(
                    elem,
                    ev,
                    comp,
                    &mut words[i * elem_slots..(i + 1) * elem_slots],
                )?;
            }
            let id = comp.vecs.len() as u64;
            comp.vecs.push(UnboxedVecData::Words {
                elem_slots,
                capacity: elements.len(),
                words: words.into_boxed_slice(),
            });
            dst[0] = id;
            dst[1] = meta;
            Some(())
        }
        (ValueShape::Array(elem, _), Value::Array(elements)) => {
            let elem_slots = slot_count(elem)?;
            let mut words = vec![0u64; elements.len().checked_mul(elem_slots)?];
            for (i, ev) in elements.iter().enumerate() {
                pack_value_into_composite(
                    elem,
                    ev,
                    comp,
                    &mut words[i * elem_slots..(i + 1) * elem_slots],
                )?;
            }
            let id = comp.vecs.len() as u64;
            comp.vecs.push(UnboxedVecData::Words {
                elem_slots,
                capacity: elements.len(),
                words: words.into_boxed_slice(),
            });
            dst[0] = id;
            Some(())
        }
        (ValueShape::Map(_), Value::Map(entries)) => {
            let (k_shape, v_shape) = shape.map_parts().ok()?;
            let key_slots = slot_count(k_shape)?;
            let val_slots = slot_count(v_shape)?;
            let mut keys = vec![0u64; entries.len().checked_mul(key_slots)?];
            let mut vals = vec![0u64; entries.len().checked_mul(val_slots)?];
            for (i, (kv, vv)) in entries.iter().enumerate() {
                pack_value_into_composite(
                    k_shape,
                    kv,
                    comp,
                    &mut keys[i * key_slots..(i + 1) * key_slots],
                )?;
                pack_value_into_composite(
                    v_shape,
                    vv,
                    comp,
                    &mut vals[i * val_slots..(i + 1) * val_slots],
                )?;
            }
            let count = entries.len();
            let keys_off = comp.word_tape.len();
            comp.word_tape.extend_from_slice(&keys);
            let vals_off = comp.word_tape.len();
            comp.word_tape.extend_from_slice(&vals);
            let id = comp.maps.len() as u64;
            comp.maps.push(UnboxedMapData::TapeSpan {
                key_slots,
                val_slots,
                count,
                keys_off,
                vals_off,
            });
            dst[0] = id;
            Some(())
        }
        (ValueShape::Struct { fields, .. }, Value::Record(vals))
            if fields.len() == vals.len() =>
        {
            let mut cursor = 0usize;
            for ((_, fs), fv) in fields.iter().zip(vals.iter()) {
                let w = slot_count(fs)?;
                pack_value_into_composite(fs, fv, comp, &mut dst[cursor..cursor + w])?;
                cursor += w;
            }
            Some(())
        }
        (ValueShape::Option(inner), Value::None) => {
            if super::has_u64_max_niche(inner) {
                dst[0] = u64::MAX;
                return Some(());
            }
            if super::is_niche_bool_option_inner(inner) {
                dst[0] = 2;
                return Some(());
            }
            dst.fill(0);
            Some(())
        }
        (ValueShape::Option(inner), Value::Some(v)) => {
            if super::has_u64_max_niche(inner) {
                return pack_value_into_composite(inner, v, comp, &mut dst[..1]);
            }
            if super::is_niche_bool_option_inner(inner) {
                let Value::Bool(b) = v.as_ref() else { return None; };
                dst[0] = u64::from(*b);
                return Some(());
            }
            dst.fill(0);
            dst[0] = 1;
            let w = slot_count(inner)?;
            pack_value_into_composite(inner, v, comp, &mut dst[1..1 + w])
        }
        (ValueShape::Result(ok, _), Value::Ok(v)) => {
            dst.fill(0);
            let w = slot_count(ok)?;
            pack_value_into_composite(ok, v, comp, &mut dst[1..1 + w])
        }
        (ValueShape::Result(_, err), Value::Err(v)) => {
            dst.fill(0);
            dst[0] = 1;
            let w = slot_count(err)?;
            pack_value_into_composite(err, v, comp, &mut dst[1..1 + w])
        }
        (ValueShape::Enum { variants, .. }, Value::Variant { tag, payload }) => {
            dst.fill(0);
            dst[0] = u64::from(*tag);
            let (_, ps_opt) = variants.get(*tag as usize)?;
            match (ps_opt, payload) {
                (Some(ps), Some(pv)) => {
                    if super::is_enum_cold_payload_in(variants, ps) {
                        let w = slot_count(ps)?;
                        let mut words = vec![0u64; w];
                        pack_value_into_composite(ps, pv, comp, &mut words)?;
                        let id = comp.vecs.len() as u64;
                        comp.vecs.push(UnboxedVecData::Words {
                            elem_slots: w,
                            capacity: 1,
                            words: words.into_boxed_slice(),
                        });
                        dst[1] = id;
                        Some(())
                    } else {
                        let w = slot_count(ps)?;
                        pack_value_into_composite(ps, pv, comp, &mut dst[1..1 + w])
                    }
                }
                (None, None) => Some(()),
                _ => None,
            }
        }
        _ => None,
    }
}

fn unpack_composite_slots(
    ctx: &mut JitContext<'_>,
    shape: &ValueShape,
    comp: &UnboxedComposite,
    src: &[u64],
    dst: &mut [u64],
) -> Option<()> {
    if is_self_contained_flat_shape(shape) {
        dst.copy_from_slice(src);
        return Some(());
    }
    if is_json_shape(shape) {
        let (doc, node_idx) = comp.jsons.get(src[0] as usize)?;
        let node = doc.nodes.get(*node_idx as usize)?;
        if !map::check_mem(ctx, (node.end - node.start) as usize) {
            return None;
        }
        dst[0] = ctx.jsons.push_handle(Arc::clone(doc), *node_idx)?;
        return Some(());
    }
    if is_heap_carrier(shape) {
        let field = comp.carriers.get(src[0] as usize)?;
        dst[0] = host_heap::import(ctx, field)?;
        return Some(());
    }
    match shape {
        ValueShape::Text | ValueShape::HeapText => {
            let slot = comp.get_text_slot(src[0] as usize)?;
            dst[0] = import_ctx_text_slot_ref(ctx, slot)?;
            Some(())
        }
        ValueShape::Binary => {
            dst[0] = import_ctx_bin_word(ctx, src[0], comp)?;
            Some(())
        }
        ValueShape::Array(elem, len) if super::is_inline_array(elem, *len) => {
            let es = slot_count(elem)?;
            for i in 0..*len {
                unpack_composite_slots(ctx, elem, comp, &src[i * es..(i + 1) * es], &mut dst[i * es..(i + 1) * es])?;
            }
            Some(())
        }
        ValueShape::Slice(elem) => {
            let (_, slen) = super::unpack_slice_meta(src[1]);
            if slen == 0 || src[0] == u64::MAX {
                dst[0] = u64::MAX;
                dst[1] = 0;
                return Some(());
            }
            let arr_shape = ValueShape::Array(elem.clone(), slen.max(9));
            let mut h_buf = [0u64; 1];
            unpack_composite_slots(ctx, &arr_shape, comp, &src[..1], &mut h_buf)?;
            let idx = h_buf[0] as usize;
            if matches!(ctx.vecs[idx].data, vec::VecStorage::Owned(_)) {
                let taken = match std::mem::replace(
                    &mut ctx.vecs[idx].data,
                    vec::VecStorage::Owned(ArenaVec::new_in(Arena)),
                ) {
                    vec::VecStorage::Owned(v) => v,
                    _ => unreachable!(),
                };
                let full_end = taken.len();
                ctx.vecs[idx].data = vec::VecStorage::Shared {
                    buf: Arc::new(taken),
                    start: 0,
                    end: full_end,
                };
                vec::sync_vec_header(ctx, idx);
            } else if let Some(hdr) = ctx.vec_headers.get_mut(idx) {
                hdr.fast_cap = 0;
            }
            dst[0] = h_buf[0];
            dst[1] = super::pack_slice_meta(0, slen)?;
            Some(())
        }
        ValueShape::Vector(elem) | ValueShape::Array(elem, _) => {
            match comp.vecs.get(src[0] as usize)? {
                UnboxedVecData::PackedSharedFlat {
                    stride,
                    signed,
                    capacity,
                    buf,
                    start_elem,
                    end_elem,
                } => {
                    let count = end_elem.saturating_sub(*start_elem);
                    if !map::check_mem(ctx, count.saturating_mul(*stride as usize)) {
                        return None;
                    }
                    let max_len = shape.sequence_capacity_verified().unwrap_or_else(|_| {
                        celc_mir::sum_layout::max_container_items().max(count.max(1))
                    });
                    let cap = if matches!(shape, ValueShape::Vector(_)) {
                        (*capacity).max(count)
                    } else {
                        count
                    };
                    dst[0] = vec::push_vec(
                        ctx,
                        vec::JitVec {
                            elem_slots: 1,
                            elem_shape_id: u32::MAX,
                            max_len,
                            capacity: cap,
                            data: vec::VecStorage::PackedShared {
                                buf: Arc::clone(buf),
                                start_elem: *start_elem,
                                end_elem: *end_elem,
                                stride: *stride,
                                signed: *signed,
                            },
                        },
                    );
                    Some(())
                }
                UnboxedVecData::SharedFlat {
                    elem_slots,
                    capacity,
                    buf,
                    start,
                    end,
                } => {
                    let word_len = end.saturating_sub(*start);
                    if !map::check_mem(ctx, word_len.saturating_mul(8)) {
                        return None;
                    }
                    let count = word_len / *elem_slots;
                    let max_len = shape.sequence_capacity_verified().unwrap_or_else(|_| {
                        celc_mir::sum_layout::max_container_items().max(count.max(1))
                    });
                    let cap = if matches!(shape, ValueShape::Vector(_)) {
                        (*capacity).max(count)
                    } else {
                        count
                    };
                    dst[0] = vec::push_vec(
                        ctx,
                        vec::JitVec {
                            elem_slots: *elem_slots,
                            elem_shape_id: u32::MAX,
                            max_len,
                            capacity: cap,
                            data: vec::VecStorage::Shared {
                                buf: Arc::clone(buf),
                                start: *start,
                                end: *end,
                            },
                        },
                    );
                    Some(())
                }
                UnboxedVecData::Words {
                    elem_slots,
                    capacity,
                    words,
                } => {
                    if let Some((stride, signed)) = super::packed_stride_info(elem) {
                        let count = words.len();
                        let storage = vec::alloc_packed_from_words(ctx, words, stride, signed)?;
                        let max_len = shape.sequence_capacity_verified().unwrap_or_else(|_| {
                            celc_mir::sum_layout::max_container_items().max(count.max(1))
                        });
                        let cap = if matches!(shape, ValueShape::Vector(_)) {
                            (*capacity).max(count)
                        } else {
                            count
                        };
                        dst[0] = vec::push_vec(
                            ctx,
                            vec::JitVec {
                                elem_slots: 1,
                                elem_shape_id: u32::MAX,
                                max_len,
                                capacity: cap,
                                data: storage,
                            },
                        );
                        return Some(());
                    }
                    let mut data = vec::try_alloc_words(ctx, words.len())?;
                    if is_self_contained_flat_shape(elem) {
                        data.extend_from_slice(words);
                    } else {
                        let es = *elem_slots;
                        let mut tmp = vec![0u64; es];
                        for chunk in words.chunks_exact(es) {
                            unpack_composite_slots(ctx, elem, comp, chunk, &mut tmp)?;
                            data.extend_from_slice(&tmp);
                        }
                    }
                    let elem_shape_id = register_runtime_clone_plan(ctx, elem);
                    let count = words.len() / *elem_slots;
                    let max_len = shape.sequence_capacity_verified().unwrap_or_else(|_| {
                        celc_mir::sum_layout::max_container_items().max(count.max(1))
                    });
                    let cap = if matches!(shape, ValueShape::Vector(_)) {
                        (*capacity).max(count)
                    } else {
                        count
                    };
                    dst[0] = vec::push_vec(
                        ctx,
                        vec::JitVec {
                            elem_slots: *elem_slots,
                            elem_shape_id,
                            max_len,
                            capacity: cap,
                            data: vec::VecStorage::Owned(data),
                        },
                    );
                    Some(())
                }
            }
        }
        ValueShape::Map(_) => {
            let (k_shape, v_shape) = shape.map_parts().ok()?;
            let max_len = shape
                .sequence_capacity_verified()
                .unwrap_or_else(|_| celc_mir::sum_layout::max_container_items());
            let jmap = match comp.maps.get(src[0] as usize)? {
                UnboxedMapData::SharedScalar {
                    pool_id,
                    const_strs,
                    entries,
                } => {
                    if *pool_id == 0 || (ctx.const_pool_id != 0 && ctx.const_pool_id == *pool_id) {
                        if !map::check_mem(ctx, entries.len().saturating_mul(16)) {
                            return None;
                        }
                        map::JitMap::Scalar {
                            max_len,
                            val_shape_id: u32::MAX,
                            entries: Arc::clone(entries),
                        }
                    } else {
                        let strs = const_strs.as_ref()?;
                        let mut hm = map::ScalarTable::new();
                        if !hm.reserve_slots(
                            entries.len(),
                            0,
                            &mut ctx.heap_bytes,
                            ctx.max_memory_bytes,
                        ) {
                            ctx.fault = FAULT_MEMORY;
                            return None;
                        }
                        for (&raw_k, &v) in entries.iter() {
                            let cidx = (raw_k & !map::CONST_MAP_KEY_BIT) as usize;
                            let s = *strs.get(cidx)?;
                            let k_id = map::string_key_id(ctx, map::KeySource::Host(s), true)?;
                            hm.insert(k_id, v);
                        }
                        hm.sync_flat();
                        map::JitMap::Scalar {
                            max_len,
                            val_shape_id: u32::MAX,
                            entries: Arc::new(hm),
                        }
                    }
                }
                UnboxedMapData::SharedScalarPersistent { entries } => {
                    if !map::check_mem(ctx, entries.len().saturating_mul(16)) {
                        return None;
                    }
                    map::JitMap::ScalarPersistent {
                        max_len,
                        entries: Arc::clone(entries),
                    }
                }
                UnboxedMapData::SharedMulti {
                    key_slots,
                    val_slots,
                    entries,
                } => {
                    if !map::check_mem(
                        ctx,
                        entries
                            .len()
                            .saturating_mul((*key_slots + *val_slots) * 8 + 16),
                    ) {
                        return None;
                    }
                    map::JitMap::Multi {
                        key_slots: *key_slots,
                        val_slots: *val_slots,
                        max_len,
                        val_shape_id: u32::MAX,
                        entries: Arc::clone(entries),
                    }
                }
                UnboxedMapData::TapeSpan {
                    key_slots,
                    val_slots,
                    count,
                    keys_off,
                    vals_off,
                } => {
                    let k_slots = *key_slots;
                    let v_slots = *val_slots;
                    let n = *count;
                    let keys = comp.word_tape.get(*keys_off..*keys_off + n * k_slots)?;
                    let vals = comp.word_tape.get(*vals_off..*vals_off + n * v_slots)?;
                    if k_slots == 1 && v_slots == 1 {
                        let mut hm = map::ScalarTable::new();
                        if !hm.reserve_slots(n, 0, &mut ctx.heap_bytes, ctx.max_memory_bytes) {
                            ctx.fault = FAULT_MEMORY;
                            return None;
                        }
                        let mut k_out = [0u64; 1];
                        let mut v_out = [0u64; 1];
                        for i in 0..n {
                            unpack_map_key_slots(ctx, k_shape, comp, &keys[i..i + 1], &mut k_out)?;
                            unpack_composite_slots(
                                ctx,
                                v_shape,
                                comp,
                                &vals[i..i + 1],
                                &mut v_out,
                            )?;
                            hm.insert(k_out[0], v_out[0]);
                        }
                        hm.sync_flat();
                        let val_shape_id = register_runtime_clone_plan(ctx, v_shape);
                        map::JitMap::Scalar {
                            max_len,
                            val_shape_id,
                            entries: Arc::new(hm),
                        }
                    } else {
                        let mut hm = map::OrderedTable::new();
                        let owned_words = k_slots.saturating_mul(2).saturating_add(v_slots);
                        if !hm.reserve_slots(
                            n,
                            owned_words,
                            &mut ctx.heap_bytes,
                            ctx.max_memory_bytes,
                        ) {
                            ctx.fault = FAULT_MEMORY;
                            return None;
                        }
                        let mut k_out = vec![0u64; k_slots];
                        let mut v_out = vec![0u64; v_slots];
                        for i in 0..n {
                            unpack_map_key_slots(
                                ctx,
                                k_shape,
                                comp,
                                &keys[i * k_slots..(i + 1) * k_slots],
                                &mut k_out,
                            )?;
                            unpack_composite_slots(
                                ctx,
                                v_shape,
                                comp,
                                &vals[i * v_slots..(i + 1) * v_slots],
                                &mut v_out,
                            )?;
                            hm.insert(
                                map::SmallSlots::from_slice(&k_out),
                                map::SmallSlots::from_slice(&v_out),
                            );
                        }
                        let val_shape_id = register_runtime_clone_plan(ctx, v_shape);
                        map::JitMap::Multi {
                            key_slots: k_slots,
                            val_slots: v_slots,
                            max_len,
                            val_shape_id,
                            entries: Arc::new(map::MultiTable::from_table(hm)),
                        }
                    }
                }
            };
            dst[0] = ctx.push_map(jmap);
            Some(())
        }
        ValueShape::Struct { fields, .. } => {
            let mut cursor = 0usize;
            for (_, fs) in fields {
                let w = slot_count(fs)?;
                unpack_composite_slots(
                    ctx,
                    fs,
                    comp,
                    &src[cursor..cursor + w],
                    &mut dst[cursor..cursor + w],
                )?;
                cursor += w;
            }
            Some(())
        }
        ValueShape::Option(inner) => {
            if super::has_u64_max_niche(inner) {
                if src[0] == u64::MAX {
                    dst[0] = u64::MAX;
                } else {
                    unpack_composite_slots(ctx, inner, comp, &src[..1], &mut dst[..1])?;
                }
                return Some(());
            }
            if super::is_niche_bool_option_inner(inner) {
                dst[0] = src[0] & 0xFF;
                return Some(());
            }
            dst.fill(0);
            dst[0] = src[0];
            if src[0] != 0 {
                let w = slot_count(inner)?;
                unpack_composite_slots(ctx, inner, comp, &src[1..1 + w], &mut dst[1..1 + w])?;
            }
            Some(())
        }
        ValueShape::Result(ok, err) => {
            dst.fill(0);
            dst[0] = src[0];
            let branch = if src[0] == 0 { ok } else { err };
            let w = slot_count(branch)?;
            unpack_composite_slots(ctx, branch, comp, &src[1..1 + w], &mut dst[1..1 + w])?;
            Some(())
        }
        ValueShape::Enum { variants, .. } => {
            dst.fill(0);
            dst[0] = src[0];
            let (_, ps_opt) = variants.get(src[0] as usize)?;
            if let Some(ps) = ps_opt {
                if super::is_enum_cold_payload_in(variants, ps) {
                    let vec_shape = ValueShape::Vector(Box::new(ps.clone()));
                    unpack_composite_slots(ctx, &vec_shape, comp, &src[1..2], &mut dst[1..2])?;
                } else {
                    let w = slot_count(ps)?;
                    unpack_composite_slots(ctx, ps, comp, &src[1..1 + w], &mut dst[1..1 + w])?;
                }
            }
            Some(())
        }
        _ => None,
    }
}

/// Fast move-unpack for inline composite structs/enums/options/results holding scalars & texts
/// (takes `Arc<String>` out by ownership with 0 atomic refcount ops and 0 heap allocations!).
fn try_unpack_fast_owned(
    ctx: &mut JitContext<'_>,
    shape: &ValueShape,
    comp: &mut UnboxedComposite,
    src: &[u64],
    dst: &mut [u64],
) -> Option<()> {
    if is_self_contained_flat_shape(shape) {
        dst.copy_from_slice(src);
        return Some(());
    }
    match shape {
        ValueShape::Text | ValueShape::HeapText => {
            let slot = comp.take_or_clone_text_slot(src[0] as usize)?;
            dst[0] = import_ctx_text_slot_owned(ctx, slot)?;
            Some(())
        }
        ValueShape::Binary => {
            dst[0] = import_ctx_bin_word(ctx, src[0], comp)?;
            Some(())
        }
        ValueShape::Array(elem, len) if super::is_inline_array(elem, *len) => {
            let w = slot_count(elem)?;
            for i in 0..*len {
                let off = i * w;
                try_unpack_fast_owned(ctx, elem, comp, &src[off..off + w], &mut dst[off..off + w])?;
            }
            Some(())
        }
        ValueShape::Struct { fields, .. } => {
            let mut cursor = 0usize;
            for (_, fs) in fields {
                let w = slot_count(fs)?;
                try_unpack_fast_owned(
                    ctx,
                    fs,
                    comp,
                    &src[cursor..cursor + w],
                    &mut dst[cursor..cursor + w],
                )?;
                cursor += w;
            }
            Some(())
        }
        ValueShape::Option(inner) => {
            if super::has_u64_max_niche(inner) {
                if src[0] == u64::MAX {
                    dst[0] = u64::MAX;
                } else {
                    try_unpack_fast_owned(ctx, inner, comp, &src[..1], &mut dst[..1])?;
                }
                return Some(());
            }
            if super::is_niche_bool_option_inner(inner) {
                dst[0] = src[0] & 0xFF;
                return Some(());
            }
            dst.fill(0);
            dst[0] = src[0];
            if src[0] != 0 {
                let w = slot_count(inner)?;
                try_unpack_fast_owned(ctx, inner, comp, &src[1..1 + w], &mut dst[1..1 + w])?;
            }
            Some(())
        }
        ValueShape::Result(ok, err) => {
            dst.fill(0);
            dst[0] = src[0];
            let branch = if src[0] == 0 { ok } else { err };
            let w = slot_count(branch)?;
            try_unpack_fast_owned(ctx, branch, comp, &src[1..1 + w], &mut dst[1..1 + w])?;
            Some(())
        }
        ValueShape::Enum { variants, .. } => {
            if super::has_indirect_enum_variant(shape) {
                return None;
            }
            dst.fill(0);
            dst[0] = src[0];
            let (_, ps_opt) = variants.get(src[0] as usize)?;
            if let Some(ps) = ps_opt {
                let w = slot_count(ps)?;
                try_unpack_fast_owned(ctx, ps, comp, &src[1..1 + w], &mut dst[1..1 + w])?;
            }
            Some(())
        }
        _ => None,
    }
}

fn unpack_map_key_slots(
    ctx: &mut JitContext<'_>,
    shape: &ValueShape,
    comp: &UnboxedComposite,
    src: &[u64],
    dst: &mut [u64],
) -> Option<()> {
    match shape {
        ValueShape::HeapText | ValueShape::Text => {
            match comp.get_text_slot(src[0] as usize)? {
                CompTextSlot::Const { pool_id, idx, s } => {
                    if ctx.const_pool_id != 0
                        && ctx.const_pool_id == *pool_id
                        && !ctx.const_text_index.is_null()
                    {
                        dst[0] = map::CONST_MAP_KEY_BIT | u64::from(*idx);
                    } else {
                        dst[0] = map::string_key_id(ctx, map::KeySource::Host(s), true)?;
                    }
                }
                CompTextSlot::Shared(arc) => {
                    dst[0] = map::string_key_id(ctx, map::KeySource::Host(arc.as_str()), true)?;
                }
            }
            Some(())
        }
        ValueShape::Array(elem, len) if super::is_inline_array(elem, *len) => {
            let w = slot_count(elem)?;
            for i in 0..*len {
                let off = i * w;
                unpack_map_key_slots(ctx, elem, comp, &src[off..off + w], &mut dst[off..off + w])?;
            }
            Some(())
        }
        ValueShape::Struct { fields, .. } => {
            let mut cursor = 0usize;
            for (_, fs) in fields {
                let w = slot_count(fs)?;
                unpack_map_key_slots(
                    ctx,
                    fs,
                    comp,
                    &src[cursor..cursor + w],
                    &mut dst[cursor..cursor + w],
                )?;
                cursor += w;
            }
            Some(())
        }
        _ => {
            dst.copy_from_slice(src);
            Some(())
        }
    }
}

fn composite_slots_to_value(
    shape: &ValueShape,
    comp: &UnboxedComposite,
    src: &[u64],
) -> Option<(Value, usize)> {
    if is_self_contained_flat_shape(shape) {
        return decode_value(shape, src);
    }
    if is_json_shape(shape) {
        let (doc, node_idx) = comp.jsons.get(src[0] as usize)?;
        let node = doc.nodes.get(*node_idx as usize)?;
        let s = doc.raw.get(node.start as usize..node.end as usize)?.to_owned();
        return Some((Value::Record(vec![Value::Text(s)]), 1));
    }
    if is_heap_carrier(shape) {
        let field = comp.carriers.get(src[0] as usize)?.clone();
        return Some((Value::Record(vec![field]), 1));
    }
    match shape {
        ValueShape::Text | ValueShape::HeapText => {
            Some((Value::Text(comp.get_text_slot(src[0] as usize)?.as_str().to_owned()), 1))
        }
        ValueShape::Binary => {
            if let Some((buf7, n)) = decode_inline_bin_word(src[0]) {
                return Some((Value::Bytes(VmSharedBytes::from(&buf7[..n])), 1));
            }
            Some((Value::Bytes(comp.binaries.get(src[0] as usize)?.clone()), 1))
        }
        ValueShape::Array(elem, len) if super::is_inline_array(elem, *len) => {
            let mut cursor = 0;
            let mut elements = Vec::with_capacity(*len);
            for _ in 0..*len {
                let (ev, used) = composite_slots_to_value(elem, comp, &src[cursor..])?;
                cursor += used;
                elements.push(ev);
            }
            Some((Value::Array(elements), cursor))
        }
        ValueShape::Slice(elem) => {
            let (_, slen) = super::unpack_slice_meta(src[1]);
            if slen == 0 || src[0] == u64::MAX {
                return Some((Value::Slice(Vec::new()), 2));
            }
            let arr_shape = ValueShape::Array(elem.clone(), slen.max(9));
            let (Value::Array(elements), _) = composite_slots_to_value(&arr_shape, comp, &src[..1])? else {
                return None;
            };
            Some((Value::Slice(elements), 2))
        }
        ValueShape::Vector(elem) | ValueShape::Array(elem, _) => {
            let packed_words_tmp: Vec<u64>;
            let (elem_slots, cap, slice): (usize, usize, &[u64]) = match comp.vecs.get(src[0] as usize)? {
                UnboxedVecData::PackedSharedFlat {
                    stride,
                    signed,
                    capacity,
                    buf,
                    start_elem,
                    end_elem,
                } => {
                    let count = end_elem.saturating_sub(*start_elem);
                    let mut w = Vec::with_capacity(count);
                    let base = buf.as_ptr() as *const u8;
                    for i in 0..count {
                        w.push(unsafe { vec::read_packed_at(base, *start_elem + i, *stride, *signed) });
                    }
                    packed_words_tmp = w;
                    (1, *capacity, packed_words_tmp.as_slice())
                }
                UnboxedVecData::SharedFlat {
                    elem_slots,
                    capacity,
                    buf,
                    start,
                    end,
                } => (*elem_slots, *capacity, buf.get(*start..*end)?),
                UnboxedVecData::Words {
                    elem_slots,
                    capacity,
                    words,
                } => (*elem_slots, *capacity, words),
            };
            let count = slice.len() / elem_slots;
            let mut elements = Vec::with_capacity(count);
            for chunk in slice.chunks_exact(elem_slots) {
                elements.push(composite_slots_to_value(elem, comp, chunk)?.0);
            }
            let val = match shape {
                ValueShape::Vector(_) => Value::Vector {
                    capacity: cap.max(elements.len()),
                    elements: elements.into(),
                },
                ValueShape::Array(..) => Value::Array(elements),
                _ => Value::Slice(elements),
            };
            Some((val, 1))
        }
        ValueShape::Map(_) => {
            let (k_shape, v_shape) = shape.map_parts().ok()?;
            match comp.maps.get(src[0] as usize)? {
                UnboxedMapData::SharedScalar {
                    pool_id,
                    const_strs,
                    entries,
                } => {
                    let map = celc_mir::ordered_map::OrderedMap::try_from_unique_iter(
                        entries.len(),
                        entries.iter().map(|(&raw_k, &raw_v)| {
                            let kv = if *pool_id != 0 {
                                let cidx = (raw_k & !map::CONST_MAP_KEY_BIT) as usize;
                                let s = *const_strs.as_ref()?.get(cidx)?;
                                Value::Text(s.to_owned())
                            } else {
                                decode_value(k_shape, &[raw_k])?.0
                            };
                            let vv = decode_value(v_shape, &[raw_v])?.0;
                            Some((kv, vv))
                        }),
                    )?;
                    Some((Value::Map(map), 1))
                }
                UnboxedMapData::SharedScalarPersistent { entries } => {
                    let map = celc_mir::ordered_map::OrderedMap::try_from_unique_iter(
                        entries.len(),
                        entries.iter().map(|&(raw_k, raw_v)| {
                            let kv = decode_value(k_shape, &[raw_k])?.0;
                            let vv = decode_value(v_shape, &[raw_v])?.0;
                            Some((kv, vv))
                        }),
                    )?;
                    Some((Value::Map(map), 1))
                }
                UnboxedMapData::SharedMulti { entries, .. } => {
                    let map = celc_mir::ordered_map::OrderedMap::try_from_unique_iter(
                        entries.len(),
                        entries.iter().map(|(raw_k, raw_v)| {
                            let kv = decode_value(k_shape, raw_k)?.0;
                            let vv = decode_value(v_shape, raw_v)?.0;
                            Some((kv, vv))
                        }),
                    )?;
                    Some((Value::Map(map), 1))
                }
                UnboxedMapData::TapeSpan {
                    key_slots,
                    val_slots,
                    count,
                    keys_off,
                    vals_off,
                } => {
                    let n = *count;
                    let keys = comp.word_tape.get(*keys_off..*keys_off + n * *key_slots)?;
                    let vals = comp.word_tape.get(*vals_off..*vals_off + n * *val_slots)?;
                    let map = celc_mir::ordered_map::OrderedMap::try_from_unique_iter(
                        n,
                        (0..n).map(|i| {
                            let kv = composite_slots_to_value(
                                k_shape,
                                comp,
                                &keys[i * *key_slots..(i + 1) * *key_slots],
                            )?
                            .0;
                            let vv = composite_slots_to_value(
                                v_shape,
                                comp,
                                &vals[i * *val_slots..(i + 1) * *val_slots],
                            )?
                            .0;
                            Some((kv, vv))
                        }),
                    )?;
                    Some((Value::Map(map), 1))
                }
            }
        }
        ValueShape::Struct { fields, .. } => {
            let mut cursor = 0usize;
            let mut out = Vec::with_capacity(fields.len());
            for (_, fs) in fields {
                let w = slot_count(fs)?;
                out.push(composite_slots_to_value(fs, comp, &src[cursor..cursor + w])?.0);
                cursor += w;
            }
            Some((Value::Record(out), cursor))
        }
        ValueShape::Option(inner) => {
            let w = slot_count(shape)?;
            if super::has_u64_max_niche(inner) {
                if src[0] == u64::MAX {
                    return Some((Value::None, 1));
                }
                return Some((
                    Value::Some(Box::new(composite_slots_to_value(inner, comp, &src[..1])?.0)),
                    1,
                ));
            }
            if super::is_niche_bool_option_inner(inner) {
                return match src[0] as u8 {
                    0 => Some((Value::Some(Box::new(Value::Bool(false))), 1)),
                    1 => Some((Value::Some(Box::new(Value::Bool(true))), 1)),
                    2 => Some((Value::None, 1)),
                    _ => None,
                };
            }
            if src[0] == 0 {
                Some((Value::None, w))
            } else {
                Some((
                    Value::Some(Box::new(composite_slots_to_value(inner, comp, &src[1..])?.0)),
                    w,
                ))
            }
        }
        ValueShape::Result(ok, err) => {
            let w = slot_count(shape)?;
            if src[0] == 0 {
                Some((
                    Value::Ok(Box::new(composite_slots_to_value(ok, comp, &src[1..])?.0)),
                    w,
                ))
            } else {
                Some((
                    Value::Err(Box::new(composite_slots_to_value(err, comp, &src[1..])?.0)),
                    w,
                ))
            }
        }
        ValueShape::Enum { variants, .. } => {
            let w = slot_count(shape)?;
            let tag = u32::try_from(src[0]).ok()?;
            let (_, ps_opt) = variants.get(tag as usize)?;
            let payload = match ps_opt {
                Some(ps) => {
                    if super::is_enum_cold_payload_in(variants, ps) {
                        let vec_idx = usize::try_from(src[1]).ok()?;
                        let pw = slot_count(ps)?;
                        match comp.vecs.get(vec_idx)? {
                            UnboxedVecData::Words { words, .. } => {
                                Some(Box::new(composite_slots_to_value(ps, comp, words.get(..pw)?)?.0))
                            }
                            UnboxedVecData::SharedFlat { buf, start, end, .. } => {
                                let slice = buf.get(*start..*end)?;
                                Some(Box::new(composite_slots_to_value(ps, comp, slice.get(..pw)?)?.0))
                            }
                            _ => return None,
                        }
                    } else {
                        Some(Box::new(composite_slots_to_value(ps, comp, &src[1..])?.0))
                    }
                }
                None => None,
            };
            Some((Value::Variant { tag, payload }, w))
        }
        _ => decode_value(shape, src),
    }
}

impl UnboxedProcMsg {
    pub(crate) fn from_value(val: &Value, shape: &ValueShape) -> Option<Self> {
        if matches!(shape, ValueShape::Text | ValueShape::HeapText) {
            if let Value::Text(s) = val {
                return Some(Self::Text(Arc::new(s.clone())));
            }
        }
        if is_self_contained_flat_shape(shape) {
            let mut words = Vec::with_capacity(slot_count(shape)?);
            encode_value(shape, val, &mut words)?;
            return Some(Self::FlatWords(words.into_boxed_slice()));
        }
        let width = slot_count(shape)?;
        let mut handle = UnboxedCompositeHandle::checkout();
        let comp = handle.get_mut();
        comp.init_root_len(width);
        if width <= COMP_INLINE_WORDS {
            let mut rw = [0u64; COMP_INLINE_WORDS];
            pack_value_into_composite(shape, val, comp, &mut rw[..width])?;
            comp.root_inline[..width].copy_from_slice(&rw[..width]);
        } else {
            let mut rw = vec![0u64; width];
            pack_value_into_composite(shape, val, comp, &mut rw)?;
            comp.root_overflow.copy_from_slice(&rw);
        }
        Some(Self::Composite(handle))
    }

    pub(crate) fn to_value(&self, shape: &ValueShape) -> Option<Value> {
        match self {
            Self::SmallWords(sw) => {
                let b = sw.get();
                let n = b.len as usize;
                let aw = (b.active as usize).min(n);
                let mut full = [0u64; COMP_INLINE_WORDS];
                full[..aw].copy_from_slice(&b.words[..aw]);
                small_words_to_value(shape, &full[..n]).map(|(v, _)| v)
            }
            Self::FlatWords(words) => decode_value(shape, words).map(|(v, _)| v),
            Self::ConstText { s, .. } => Some(Value::Text((*s).to_owned())),
            Self::Text(s) => Some(Value::Text((**s).clone())),
            Self::Composite(handle) => {
                let comp = handle.get();
                composite_slots_to_value(shape, comp, comp.root_words()).map(|(v, _)| v)
            }
        }
    }
}

const FAST_MSG_MAX_VARIANTS: usize = 12;

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct FastVariantPlan {
    pub(crate) active_words: u8,
    pub(crate) text_count: u8,
    pub(crate) text_offsets: [u8; COMP_INLINE_TEXTS],
    pub(crate) bin_count: u8,
    pub(crate) bin_offsets: [u8; COMP_INLINE_BINS],
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum FastMsgKind {
    FlatRecord(FastVariantPlan),
    Tagged {
        variant_count: u8,
        variants: [FastVariantPlan; FAST_MSG_MAX_VARIANTS],
    },
}

/// Precomputed flat-offset plan for structs/tuples AND `Enum` / `Option` / `Result` (`<= 12` words,
/// `<= 12` variants, `0..=4` `String` fields per active variant).
/// Eliminates recursive `ValueShape` tree walks and heap `Box<[u64]>` allocations on hot sends/receives!
#[derive(Clone, Copy, Debug)]
pub(crate) struct FastMsgPlan {
    pub(crate) slot_words: u8,
    pub(crate) kind: FastMsgKind,
}

impl FastMsgPlan {
    pub(crate) fn analyze(shape: &ValueShape) -> Option<Self> {
        fn walk_flat(
            shape: &ValueShape,
            cursor: &mut usize,
            texts: &mut [u8; COMP_INLINE_TEXTS],
            t_len: &mut usize,
            bins: &mut [u8; COMP_INLINE_BINS],
            b_len: &mut usize,
        ) -> Option<()> {
            if is_heap_carrier(shape) || is_json_shape(shape) {
                return None;
            }
            if is_self_contained_flat_shape(shape) {
                let w = slot_count(shape)?;
                *cursor = cursor.checked_add(w)?;
                return (*cursor <= COMP_INLINE_WORDS).then_some(());
            }
            match shape {
                ValueShape::Text | ValueShape::HeapText => {
                    if *t_len >= COMP_INLINE_TEXTS || *cursor >= COMP_INLINE_WORDS {
                        return None;
                    }
                    texts[*t_len] = *cursor as u8;
                    *t_len += 1;
                    *cursor += 1;
                    Some(())
                }
                ValueShape::Binary => {
                    if *b_len >= COMP_INLINE_BINS || *cursor >= COMP_INLINE_WORDS {
                        return None;
                    }
                    bins[*b_len] = *cursor as u8;
                    *b_len += 1;
                    *cursor += 1;
                    Some(())
                }
                ValueShape::Array(elem, len) if super::is_inline_array(elem, *len) => {
                    for _ in 0..*len {
                        walk_flat(elem, cursor, texts, t_len, bins, b_len)?;
                    }
                    Some(())
                }
                ValueShape::Struct { fields, .. } => {
                    for (_, fs) in fields {
                        walk_flat(fs, cursor, texts, t_len, bins, b_len)?;
                    }
                    Some(())
                }
                _ => None,
            }
        }

        let total_words = slot_count(shape)?;
        if total_words == 0 || total_words > COMP_INLINE_WORDS {
            return None;
        }

        match shape {
            ValueShape::Option(inner) if super::is_niche_option(shape) => {
                let _ = inner;
                None
            }
            ValueShape::Option(inner) => {
                let mut vtable = [FastVariantPlan::default(); FAST_MSG_MAX_VARIANTS];
                vtable[0] = FastVariantPlan {
                    active_words: 1,
                    ..FastVariantPlan::default()
                };
                let mut cur = 1usize;
                let mut texts = [0u8; COMP_INLINE_TEXTS];
                let mut t_len = 0usize;
                let mut bins = [0u8; COMP_INLINE_BINS];
                let mut b_len = 0usize;
                walk_flat(inner, &mut cur, &mut texts, &mut t_len, &mut bins, &mut b_len)?;
                vtable[1] = FastVariantPlan {
                    active_words: cur as u8,
                    text_count: t_len as u8,
                    text_offsets: texts,
                    bin_count: b_len as u8,
                    bin_offsets: bins,
                };
                Some(Self {
                    slot_words: total_words as u8,
                    kind: FastMsgKind::Tagged {
                        variant_count: 2,
                        variants: vtable,
                    },
                })
            }
            ValueShape::Result(ok, err) => {
                let mut vtable = [FastVariantPlan::default(); FAST_MSG_MAX_VARIANTS];
                for (vi, br) in [ok.as_ref(), err.as_ref()].into_iter().enumerate() {
                    let mut cur = 1usize;
                    let mut texts = [0u8; COMP_INLINE_TEXTS];
                    let mut t_len = 0usize;
                    let mut bins = [0u8; COMP_INLINE_BINS];
                    let mut b_len = 0usize;
                    walk_flat(br, &mut cur, &mut texts, &mut t_len, &mut bins, &mut b_len)?;
                    vtable[vi] = FastVariantPlan {
                        active_words: cur as u8,
                        text_count: t_len as u8,
                        text_offsets: texts,
                        bin_count: b_len as u8,
                        bin_offsets: bins,
                    };
                }
                Some(Self {
                    slot_words: total_words as u8,
                    kind: FastMsgKind::Tagged {
                        variant_count: 2,
                        variants: vtable,
                    },
                })
            }
            ValueShape::Enum { variants, .. } => {
                if variants.is_empty()
                    || variants.len() > FAST_MSG_MAX_VARIANTS
                    || super::has_indirect_enum_variant(shape)
                {
                    return None;
                }
                let mut vtable = [FastVariantPlan::default(); FAST_MSG_MAX_VARIANTS];
                for (vi, (_, payload_opt)) in variants.iter().enumerate() {
                    match payload_opt {
                        None => {
                            vtable[vi] = FastVariantPlan {
                                active_words: 1,
                                ..FastVariantPlan::default()
                            };
                        }
                        Some(ps) => {
                            let mut cur = 1usize;
                            let mut texts = [0u8; COMP_INLINE_TEXTS];
                            let mut t_len = 0usize;
                            let mut bins = [0u8; COMP_INLINE_BINS];
                            let mut b_len = 0usize;
                            walk_flat(ps, &mut cur, &mut texts, &mut t_len, &mut bins, &mut b_len)?;
                            vtable[vi] = FastVariantPlan {
                                active_words: cur as u8,
                                text_count: t_len as u8,
                                text_offsets: texts,
                                bin_count: b_len as u8,
                                bin_offsets: bins,
                            };
                        }
                    }
                }
                Some(Self {
                    slot_words: total_words as u8,
                    kind: FastMsgKind::Tagged {
                        variant_count: variants.len() as u8,
                        variants: vtable,
                    },
                })
            }
            _ => {
                fn has_nested_niche_handle_opt(s: &ValueShape) -> bool {
                    match s {
                        ValueShape::Option(i) => super::has_u64_max_niche(i),
                        ValueShape::Array(e, n) if super::is_inline_array(e, *n) => has_nested_niche_handle_opt(e),
                        ValueShape::Struct { fields, .. } => fields.iter().any(|(_, fs)| has_nested_niche_handle_opt(fs)),
                        _ => false,
                    }
                }
                if has_nested_niche_handle_opt(shape) {
                    return None;
                }
                let mut cursor = 0usize;
                let mut texts = [0u8; COMP_INLINE_TEXTS];
                let mut t_len = 0usize;
                let mut bins = [0u8; COMP_INLINE_BINS];
                let mut b_len = 0usize;
                walk_flat(shape, &mut cursor, &mut texts, &mut t_len, &mut bins, &mut b_len)?;
                if cursor != total_words {
                    return None;
                }
                Some(Self {
                    slot_words: total_words as u8,
                    kind: FastMsgKind::FlatRecord(FastVariantPlan {
                        active_words: total_words as u8,
                        text_count: t_len as u8,
                        text_offsets: texts,
                        bin_count: b_len as u8,
                        bin_offsets: bins,
                    }),
                })
            }
        }
    }
}

pub(crate) trait ProcJitWordCodec {
    fn pack_msg(&mut self, shape: &ValueShape, words: &[u64]) -> Result<UnboxedProcMsg, Fault>;
    fn pack_msg_fast(
        &mut self,
        plan: FastMsgPlan,
        words: &[u64],
    ) -> Result<UnboxedProcMsg, Fault>;
    fn pack_user_env_fast(
        &mut self,
        plan: FastMsgPlan,
        sender: cel_proc::Pid,
        unboxed_tag: u32,
        words: &[u64],
    ) -> Result<cel_proc::Envelope, Fault> {
        let msg = self.pack_msg_fast(plan, words)?;
        Ok(msg.into_user_envelope(sender, unboxed_tag))
    }
    fn unpack_msg(
        &mut self,
        shape: &ValueShape,
        msg: UnboxedProcMsg,
        out_words: &mut [u64],
    ) -> Result<(), Fault>;
    fn unpack_msg_fast(
        &mut self,
        plan: FastMsgPlan,
        msg: UnboxedProcMsg,
        out_words: &mut [u64],
    ) -> Result<(), Fault>;
    fn unpack_inline_small(
        &mut self,
        fast_plan: Option<FastMsgPlan>,
        shape: &ValueShape,
        slot_len: u8,
        active_len: u8,
        words: &[u64; COMP_INLINE_WORDS],
        out_words: &mut [u64],
    ) -> Result<(), Fault>;
    fn unpack_msg_ref(
        &mut self,
        shape: &ValueShape,
        msg: &UnboxedProcMsg,
        out_words: &mut [u64],
    ) -> Result<(), Fault>;
    fn pack_value(
        &mut self,
        shape: &ValueShape,
        val: &Value,
        out_words: &mut [u64],
    ) -> Result<(), Fault>;
    fn alloc_text(&mut self, text: String) -> Result<u64, Fault>;
    fn export_text(&mut self, handle: u64) -> Result<String, Fault>;
    fn export_binary(&mut self, handle: u64) -> Result<VmSharedBytes, Fault>;
    fn export_binary_vec(&mut self, vec_handle: u64) -> Result<Vec<VmSharedBytes>, Fault>;
    fn alloc_binary(&mut self, bytes: VmSharedBytes) -> Result<u64, Fault>;
    fn alloc_binary_vec(&mut self, items: Vec<VmSharedBytes>) -> Result<u64, Fault>;
    fn export_child_heap(
        &mut self,
        param_shapes: &[ValueShape],
        param_words: &[u64],
    ) -> Result<(Vec<u64>, Option<Box<ActorJitHeap>>), Fault>;
    fn read_cold_enum_payload(&self, vec_handle: u64, expected_words: usize) -> Option<Vec<u64>>;
    fn request_hibernate_gc(&mut self);
}

impl ProcJitWordCodec for JitContext<'_> {
    #[inline]
    fn pack_msg_fast(
        &mut self,
        plan: FastMsgPlan,
        words: &[u64],
    ) -> Result<UnboxedProcMsg, Fault> {
        let n = plan.slot_words as usize;
        if words.len() != n {
            return Err(Fault::InvalidValue("fast msg word length mismatch".into()));
        }
        let vp = match plan.kind {
            FastMsgKind::FlatRecord(vp) => vp,
            FastMsgKind::Tagged {
                variant_count,
                variants,
            } => {
                let tag = words[0] as usize;
                if tag >= variant_count as usize {
                    return Err(Fault::InvalidValue("fast enum variant tag out of range".into()));
                }
                variants[tag]
            }
        };
        if n == 1 && vp.text_count == 1 && matches!(plan.kind, FastMsgKind::FlatRecord(_)) {
            return match export_ctx_text_slot(self, words[0])
                .ok_or_else(|| Fault::InvalidValue("invalid text handle in proc msg".into()))?
            {
                CompTextSlot::Const { pool_id, idx, s } => {
                    Ok(UnboxedProcMsg::ConstText { pool_id, idx, s })
                }
                CompTextSlot::Shared(arc) => Ok(UnboxedProcMsg::Text(arc)),
            };
        }
        let aw = vp.active_words as usize;
        let tc = vp.text_count as usize;
        let bc = vp.bin_count as usize;

        // Fast `SmallWords` path (`0` `RefCell`, `0` `Vec`s, `104 B` L1 buffer): covers 100% of
        // flat `> 40B` structs/enums, constant-string structs/enums, and `<= 7B` inline binaries!
        let mut can_small = true;
        let mut encoded_texts = [0u64; COMP_INLINE_TEXTS];
        if tc > 0 {
            let pid = self.const_pool_id;
            if pid != 0 && !self.const_static_strs.is_null() {
                let pool_len = unsafe { (*self.const_static_strs).len() };
                for i in 0..tc {
                    let h = words[vp.text_offsets[i] as usize];
                    if (h & text::CONST_TEXT_TAG) == 0 {
                        can_small = false;
                        break;
                    }
                    let idx = (h & !text::CONST_TEXT_TAG) as usize;
                    if idx >= pool_len || idx > u32::MAX as usize {
                        return Err(Fault::InvalidValue(
                            "const text handle out of bounds in fast msg".into(),
                        ));
                    }
                    encoded_texts[i] = (u64::from(pid) << 32) | (idx as u64);
                }
            } else {
                can_small = false;
            }
        }
        let mut encoded_bins = [0u64; COMP_INLINE_BINS];
        if can_small && bc > 0 {
            for i in 0..bc {
                let bidx = words[vp.bin_offsets[i] as usize] as usize;
                binary::sync_binary_len(self, bidx);
                let b = self.binaries.get(bidx).ok_or_else(|| {
                    Fault::InvalidValue("invalid binary handle in fast msg".into())
                })?;
                if let Some(w) = encode_inline_bin_word(b.as_slice()) {
                    encoded_bins[i] = w;
                } else {
                    can_small = false;
                    break;
                }
            }
        }
        if can_small {
            let mut sw = SmallWordsHandle::checkout(n as u8, aw as u8);
            let dst = &mut sw.get_mut().words;
            dst[..aw].copy_from_slice(&words[..aw]);
            for i in 0..tc {
                dst[vp.text_offsets[i] as usize] = encoded_texts[i];
            }
            for i in 0..bc {
                dst[vp.bin_offsets[i] as usize] = encoded_bins[i];
            }
            return Ok(UnboxedProcMsg::SmallWords(sw));
        }

        let mut handle = UnboxedCompositeHandle::checkout();
        let comp = handle.get_mut();
        comp.root_len = n;
        comp.root_inline[..aw].copy_from_slice(&words[..aw]);
        if aw < n {
            comp.root_inline[aw..n].fill(0);
        }
        comp.texts_len = tc;
        for i in 0..tc {
            let off = vp.text_offsets[i] as usize;
            let slot = export_ctx_text_slot(self, words[off])
                .ok_or_else(|| Fault::InvalidValue("invalid text handle in fast msg".into()))?;
            comp.texts_inline[i] = Some(slot);
            comp.root_inline[off] = i as u64;
        }
        for &raw_off in vp.bin_offsets.iter().take(bc) {
            let off = raw_off as usize;
            comp.root_inline[off] = export_ctx_bin_word(self, words[off], comp)
                .ok_or_else(|| Fault::InvalidValue("invalid binary handle in fast msg".into()))?;
        }
        Ok(UnboxedProcMsg::Composite(handle))
    }

    #[inline(always)]
    fn pack_user_env_fast(
        &mut self,
        plan: FastMsgPlan,
        sender: cel_proc::Pid,
        unboxed_tag: u32,
        words: &[u64],
    ) -> Result<cel_proc::Envelope, Fault> {
        let n = plan.slot_words as usize;
        if words.len() == n {
            let vp_opt = match plan.kind {
                FastMsgKind::FlatRecord(vp) => Some(vp),
                FastMsgKind::Tagged {
                    variant_count,
                    variants,
                } => {
                    let tag = words[0] as usize;
                    (tag < variant_count as usize).then(|| variants[tag])
                }
            };
            if let Some(vp) = vp_opt {
                let aw = vp.active_words as usize;
                let tc = vp.text_count as usize;
                let bc = vp.bin_count as usize;
                if aw <= 7 || (aw == 8 && words[0] <= 0x0FFF && n <= 15) {
                    let mut can_inline = true;
                    let mut buf = [0u64; 8];
                    buf[..aw].copy_from_slice(&words[..aw]);
                    if tc > 0 {
                        let pid = self.const_pool_id;
                        if pid != 0 && !self.const_static_strs.is_null() {
                            let pool_len = unsafe { (*self.const_static_strs).len() };
                            for &raw_off in vp.text_offsets.iter().take(tc) {
                                let off = raw_off as usize;
                                let h = words[off];
                                if (h & text::CONST_TEXT_TAG) == 0 {
                                    can_inline = false;
                                    break;
                                }
                                let idx = (h & !text::CONST_TEXT_TAG) as usize;
                                if idx >= pool_len || idx > u32::MAX as usize {
                                    return Err(Fault::InvalidValue(
                                        "const text handle out of bounds in fast msg".into(),
                                    ));
                                }
                                buf[off] = (u64::from(pid) << 32) | (idx as u64);
                            }
                        } else {
                            can_inline = false;
                        }
                    }
                    if can_inline && bc > 0 {
                        for &raw_off in vp.bin_offsets.iter().take(bc) {
                            let off = raw_off as usize;
                            let bidx = words[off] as usize;
                            binary::sync_binary_len(self, bidx);
                            let b = self.binaries.get(bidx).ok_or_else(|| {
                                Fault::InvalidValue("invalid binary handle in fast msg".into())
                            })?;
                            if let Some(w) = encode_inline_bin_word(b.as_slice()) {
                                buf[off] = w;
                            } else {
                                can_inline = false;
                                break;
                            }
                        }
                    }
                    if can_inline {
                        if let Some(env) = cel_proc::Envelope::try_user_info_small_words(
                            unboxed_tag,
                            n as u8,
                            aw as u8,
                            &buf[..aw],
                        ) {
                            return Ok(env);
                        }
                    }
                }
            }
        }
        let msg = self.pack_msg_fast(plan, words)?;
        Ok(msg.into_user_envelope(sender, unboxed_tag))
    }

    #[inline(always)]
    fn unpack_inline_small(
        &mut self,
        fast_plan: Option<FastMsgPlan>,
        shape: &ValueShape,
        slot_len: u8,
        active_len: u8,
        words: &[u64; COMP_INLINE_WORDS],
        out_words: &mut [u64],
    ) -> Result<(), Fault> {
        unpack_inline_small_words_wakeup(
            self,
            fast_plan,
            shape,
            slot_len,
            active_len,
            words,
            out_words,
        )
    }

    #[inline]
    fn unpack_msg_fast(
        &mut self,
        plan: FastMsgPlan,
        msg: UnboxedProcMsg,
        out_words: &mut [u64],
    ) -> Result<(), Fault> {
        let n = plan.slot_words as usize;
        if out_words.len() != n {
            return Err(Fault::InvalidValue("fast unpack slot length mismatch".into()));
        }
        match msg {
            UnboxedProcMsg::SmallWords(sw) => {
                unpack_small_words_with_plan(self, plan, sw.get(), out_words)
            }
            UnboxedProcMsg::Composite(mut handle) => {
                let comp = handle.get_mut();
                if comp.root_len != n {
                    return Err(Fault::InvalidValue("fast composite length mismatch".into()));
                }
                let vp = match plan.kind {
                    FastMsgKind::FlatRecord(vp) => vp,
                    FastMsgKind::Tagged {
                        variant_count,
                        variants,
                    } => {
                        let tag = comp.root_inline[0] as usize;
                        if tag >= variant_count as usize {
                            return Err(Fault::InvalidValue(
                                "fast unpack enum variant out of range".into(),
                            ));
                        }
                        variants[tag]
                    }
                };
                let aw = vp.active_words as usize;
                out_words[..aw].copy_from_slice(&comp.root_inline[..aw]);
                if aw < n {
                    out_words[aw..n].fill(0);
                }
                let tc = vp.text_count as usize;
                for i in 0..tc {
                    let off = vp.text_offsets[i] as usize;
                    let slot = comp.texts_inline[i].take().ok_or_else(|| {
                        Fault::InvalidValue("missing fast text slot in composite".into())
                    })?;
                    let id = import_ctx_text_slot_owned(self, slot).ok_or_else(|| {
                        self.fault = FAULT_MEMORY;
                        Fault::InvalidValue("actor memory limit exceeded".into())
                    })?;
                    out_words[off] = id;
                }
                let bc = vp.bin_count as usize;
                for &raw_off in vp.bin_offsets.iter().take(bc) {
                    let off = raw_off as usize;
                    let id = import_ctx_bin_word(self, comp.root_inline[off], comp).ok_or_else(
                        || {
                            self.fault = FAULT_MEMORY;
                            Fault::InvalidValue("actor memory limit exceeded".into())
                        },
                    )?;
                    out_words[off] = id;
                }
                Ok(())
            }
            UnboxedProcMsg::ConstText { pool_id, idx, s } if n == 1 => {
                let id = import_ctx_text_slot_owned(self, CompTextSlot::Const { pool_id, idx, s })
                    .ok_or_else(|| {
                        self.fault = FAULT_MEMORY;
                        Fault::InvalidValue("actor memory limit exceeded".into())
                    })?;
                out_words[0] = id;
                Ok(())
            }
            UnboxedProcMsg::Text(arc) if n == 1 => {
                let id = import_ctx_text_slot_owned(self, CompTextSlot::Shared(arc))
                    .ok_or_else(|| {
                        self.fault = FAULT_MEMORY;
                        Fault::InvalidValue("actor memory limit exceeded".into())
                    })?;
                out_words[0] = id;
                Ok(())
            }
            UnboxedProcMsg::FlatWords(w) => {
                if w.len() != n {
                    return Err(Fault::InvalidValue("flat word length mismatch".into()));
                }
                out_words.copy_from_slice(&w);
                Ok(())
            }
            other => {
                let _ = other;
                Err(Fault::InvalidValue("unexpected fast msg variant".into()))
            }
        }
    }

    fn pack_msg(&mut self, shape: &ValueShape, words: &[u64]) -> Result<UnboxedProcMsg, Fault> {
        self.sync_text_fast();
        if matches!(shape, ValueShape::Text | ValueShape::HeapText) && words.len() == 1 {
            return match export_ctx_text_slot(self, words[0])
                .ok_or_else(|| Fault::InvalidValue("invalid text handle in proc msg".into()))?
            {
                CompTextSlot::Const { pool_id, idx, s } => {
                    Ok(UnboxedProcMsg::ConstText { pool_id, idx, s })
                }
                CompTextSlot::Shared(arc) => Ok(UnboxedProcMsg::Text(arc)),
            };
        }
        if is_self_contained_flat_shape(shape) {
            if words.len() <= COMP_INLINE_WORDS {
                return Ok(UnboxedProcMsg::SmallWords(SmallWordsHandle::from_slice(words)));
            }
            return Ok(UnboxedProcMsg::FlatWords(words.into()));
        }
        let n = words.len();
        let mut handle = UnboxedCompositeHandle::checkout();
        let comp = handle.get_mut();
        comp.init_root_len(n);
        if n <= COMP_INLINE_WORDS {
            let mut rw = [0u64; COMP_INLINE_WORDS];
            pack_composite_slots(self, shape, words, comp, &mut rw[..n])
                .ok_or_else(|| Fault::InvalidValue("failed to pack unboxed composite msg".into()))?;
            comp.root_inline[..n].copy_from_slice(&rw[..n]);
        } else {
            let mut rw = vec![0u64; n];
            pack_composite_slots(self, shape, words, comp, &mut rw)
                .ok_or_else(|| Fault::InvalidValue("failed to pack unboxed composite msg".into()))?;
            comp.root_overflow.copy_from_slice(&rw);
        }
        Ok(UnboxedProcMsg::Composite(handle))
    }

    fn unpack_msg(
        &mut self,
        shape: &ValueShape,
        msg: UnboxedProcMsg,
        out_words: &mut [u64],
    ) -> Result<(), Fault> {
        match msg {
            UnboxedProcMsg::SmallWords(sw) => {
                unpack_small_words_by_shape(self, shape, sw.get(), out_words)
            }
            UnboxedProcMsg::FlatWords(w) => {
                if w.len() != out_words.len() {
                    return Err(Fault::InvalidValue("flat word length mismatch".into()));
                }
                out_words.copy_from_slice(&w);
                Ok(())
            }
            UnboxedProcMsg::ConstText { pool_id, idx, s } => {
                if out_words.len() != 1 {
                    return Err(Fault::InvalidValue("text slot length mismatch".into()));
                }
                let id = import_ctx_text_slot_owned(self, CompTextSlot::Const { pool_id, idx, s })
                    .ok_or_else(|| {
                        self.fault = FAULT_MEMORY;
                        Fault::InvalidValue("actor memory limit exceeded".into())
                    })?;
                out_words[0] = id;
                Ok(())
            }
            UnboxedProcMsg::Text(arc) => {
                if out_words.len() != 1 {
                    return Err(Fault::InvalidValue("text slot length mismatch".into()));
                }
                let id = import_ctx_text_slot_owned(self, CompTextSlot::Shared(arc))
                    .ok_or_else(|| {
                        self.fault = FAULT_MEMORY;
                        Fault::InvalidValue("actor memory limit exceeded".into())
                    })?;
                out_words[0] = id;
                Ok(())
            }
            UnboxedProcMsg::Composite(mut handle) => {
                let comp = handle.get_mut();
                if comp.root_len != out_words.len() {
                    return Err(Fault::InvalidValue("composite slot length mismatch".into()));
                }
                let has_containers = !comp.binaries.is_empty()
                    || !comp.vecs.is_empty()
                    || !comp.maps.is_empty()
                    || !comp.carriers.is_empty();
                if !has_containers && comp.root_len <= COMP_INLINE_WORDS {
                    let rw = comp.root_inline;
                    if try_unpack_fast_owned(self, shape, comp, &rw[..comp.root_len], out_words)
                        .is_some()
                    {
                        return Ok(());
                    }
                }
                let comp_ref = handle.get();
                unpack_composite_slots(self, shape, comp_ref, comp_ref.root_words(), out_words)
                    .ok_or_else(|| Fault::InvalidValue("failed to unpack composite msg".into()))
            }
        }
    }

    fn unpack_msg_ref(
        &mut self,
        shape: &ValueShape,
        msg: &UnboxedProcMsg,
        out_words: &mut [u64],
    ) -> Result<(), Fault> {
        match msg {
            UnboxedProcMsg::SmallWords(sw) => {
                unpack_small_words_by_shape(self, shape, sw.get(), out_words)
            }
            UnboxedProcMsg::FlatWords(w) => {
                if w.len() != out_words.len() {
                    return Err(Fault::InvalidValue("flat word length mismatch".into()));
                }
                out_words.copy_from_slice(w);
                Ok(())
            }
            UnboxedProcMsg::ConstText { pool_id, idx, s } => {
                if out_words.len() != 1 {
                    return Err(Fault::InvalidValue("text slot length mismatch".into()));
                }
                let id = import_ctx_text_slot_owned(
                    self,
                    CompTextSlot::Const {
                        pool_id: *pool_id,
                        idx: *idx,
                        s,
                    },
                )
                .ok_or_else(|| {
                    self.fault = FAULT_MEMORY;
                    Fault::InvalidValue("actor memory limit exceeded".into())
                })?;
                out_words[0] = id;
                Ok(())
            }
            UnboxedProcMsg::Text(arc) => {
                if out_words.len() != 1 {
                    return Err(Fault::InvalidValue("text slot length mismatch".into()));
                }
                let id = import_ctx_text_slot_ref(self, &CompTextSlot::Shared(Arc::clone(arc)))
                    .ok_or_else(|| {
                        self.fault = FAULT_MEMORY;
                        Fault::InvalidValue("actor memory limit exceeded".into())
                    })?;
                out_words[0] = id;
                Ok(())
            }
            UnboxedProcMsg::Composite(handle) => {
                let comp = handle.get();
                if comp.root_len != out_words.len() {
                    return Err(Fault::InvalidValue("composite slot length mismatch".into()));
                }
                unpack_composite_slots(self, shape, comp, comp.root_words(), out_words)
                    .ok_or_else(|| Fault::InvalidValue("failed to unpack composite msg".into()))
            }
        }
    }

    fn pack_value(
        &mut self,
        shape: &ValueShape,
        val: &Value,
        out_words: &mut [u64],
    ) -> Result<(), Fault> {
        let mut buf = Vec::with_capacity(out_words.len());
        encode_entry_value(self, shape, val, &mut buf)
            .ok_or_else(|| Fault::InvalidValue("failed to import Value into JIT slots".into()))?;
        if buf.len() != out_words.len() {
            return Err(Fault::InvalidValue("imported Value slot length mismatch".into()));
        }
        out_words.copy_from_slice(&buf);
        Ok(())
    }

    fn alloc_text(&mut self, text: String) -> Result<u64, Fault> {
        self.sync_text_fast();
        if !map::check_mem(self, text.len()) {
            self.fault = FAULT_MEMORY;
            return Err(Fault::InvalidValue("actor memory limit exceeded".into()));
        }
        let id = self.texts.len() as u64;
        self.texts.push(text);
        Ok(id)
    }

    fn export_text(&mut self, handle: u64) -> Result<String, Fault> {
        self.sync_text_fast();
        export_ctx_text_slot(self, handle)
            .map(|s| s.as_str().to_owned())
            .ok_or_else(|| Fault::InvalidValue("invalid text handle".into()))
    }

    fn export_binary(&mut self, handle: u64) -> Result<VmSharedBytes, Fault> {
        let idx = usize::try_from(handle)
            .map_err(|_| Fault::InvalidValue("invalid binary handle".into()))?;
        if idx >= self.binaries.len() {
            return Err(Fault::InvalidValue("binary handle out of bounds".into()));
        }
        Ok(binary::export_shared_bytes(self, idx))
    }

    fn export_binary_vec(&mut self, vec_handle: u64) -> Result<Vec<VmSharedBytes>, Fault> {
        let idx = usize::try_from(vec_handle)
            .map_err(|_| Fault::InvalidValue("invalid vector handle".into()))?;
        vec::sync_vec_len(self, idx);
        let v = self
            .vecs
            .get(idx)
            .ok_or_else(|| Fault::InvalidValue("vector handle out of bounds".into()))?;
        if v.elem_slots != 1 || v.data.is_packed() {
            return Err(Fault::InvalidValue(
                "vectored write expects Vec<Binary>".into(),
            ));
        }
        let handles: Vec<u64> = v.data.as_slice().to_vec();
        let mut out = Vec::with_capacity(handles.len());
        for bh in handles {
            out.push(self.export_binary(bh)?);
        }
        Ok(out)
    }

    fn alloc_binary(&mut self, bytes: VmSharedBytes) -> Result<u64, Fault> {
        if !map::check_mem(self, bytes.len()) {
            self.fault = FAULT_MEMORY;
            return Err(Fault::InvalidValue("actor memory limit exceeded".into()));
        }
        binary::push_view(self, binary::CowBinary::from_shared(&bytes)).ok_or_else(|| {
            self.fault = FAULT_MEMORY;
            Fault::InvalidValue("actor binary pool limit exceeded".into())
        })
    }

    fn alloc_binary_vec(&mut self, items: Vec<VmSharedBytes>) -> Result<u64, Fault> {
        let count = items.len();
        let Some(mut data) = vec::try_alloc_words(self, count) else {
            self.fault = FAULT_MEMORY;
            return Err(Fault::InvalidValue("actor memory limit exceeded".into()));
        };
        for b in items {
            let bh = self.alloc_binary(b)?;
            data.push(bh);
        }
        let max_len = celc_mir::sum_layout::max_container_items().max(count);
        Ok(vec::push_vec(
            self,
            vec::JitVec {
                elem_slots: 1,
                elem_shape_id: super::BINARY_SINGLE_PLAN_ID,
                max_len,
                capacity: count,
                data: vec::VecStorage::Owned(data),
            },
        ))
    }

    fn export_child_heap(
        &mut self,
        param_shapes: &[ValueShape],
        param_words: &[u64],
    ) -> Result<(Vec<u64>, Option<Box<ActorJitHeap>>), Fault> {
        if param_shapes.iter().all(is_self_contained_flat_shape) {
            return Ok((param_words.to_vec(), None));
        }
        self.sync_text_fast();
        let n = param_words.len();
        let mut comp_handle = UnboxedCompositeHandle::checkout();
        let comp = comp_handle.get_mut();
        comp.init_root_len(n);
        let mut packed_roots = vec![0u64; n];
        let mut cursor = 0usize;
        for shape in param_shapes {
            let w = slot_count(shape)
                .ok_or_else(|| Fault::InvalidValue("unsupported spawn capture layout".into()))?;
            if cursor + w > n {
                return Err(Fault::InvalidValue("spawn capture word count mismatch".into()));
            }
            pack_composite_slots(
                self,
                shape,
                &param_words[cursor..cursor + w],
                comp,
                &mut packed_roots[cursor..cursor + w],
            )
            .ok_or_else(|| Fault::InvalidValue("failed to pack child spawn heap".into()))?;
            cursor += w;
        }
        let runner_box = TLS_PROC_JIT_RUNNERS
            .try_with(|pool| pool.borrow_mut().pop())
            .ok()
            .flatten()
            .unwrap_or_else(|| ProcJitRunner::new(256, 64));
        let mut guard = RunnerCheckoutGuard {
            runner: Some(runner_box),
            arenas_unmounted: false,
        };
        let runner = guard.runner.as_mut().unwrap();
        runner.unbind_table();
        runner.ctx.const_texts = self.const_texts;
        runner.ctx.const_text_arcs = self.const_text_arcs;
        runner.ctx.const_static_strs = self.const_static_strs;
        runner.ctx.const_text_index = self.const_text_index;
        runner.ctx.const_text_len_mask = self.const_text_len_mask;
        runner.ctx.const_pool_id = self.const_pool_id;

        let mut child_words = vec![0u64; n];
        let mut u_cursor = 0usize;
        let comp_ref = comp_handle.get();
        for shape in param_shapes {
            let w = slot_count(shape).unwrap();
            let unpack_res = unpack_composite_slots(
                &mut runner.ctx,
                shape,
                comp_ref,
                &packed_roots[u_cursor..u_cursor + w],
                &mut child_words[u_cursor..u_cursor + w],
            );
            if unpack_res.is_none() {
                runner.unbind_table();
                return Err(Fault::InvalidValue("failed to unpack child spawn heap".into()));
            }
            u_cursor += w;
        }
        runner.unbind_table();
        let heap = if SlimActorHeap::ctx_has_any_heap(&runner.ctx) {
            let mut h = Box::new(SlimActorHeap::new_empty());
            h.unmount_from_ctx(&mut runner.ctx);
            Some(h)
        } else {
            None
        };
        Ok((child_words, heap))
    }

    fn read_cold_enum_payload(&self, vec_handle: u64, expected_words: usize) -> Option<Vec<u64>> {
        let idx = usize::try_from(vec_handle).ok()?;
        let v = self.vecs.get(idx)?;
        Some(v.data.as_slice().get(..expected_words)?.to_vec())
    }

    fn request_hibernate_gc(&mut self) {
        self.proc_hibernate_gc = true;
    }
}

#[allow(dead_code)]
pub(crate) fn build_initial_heap_from_unboxed(
    shape: &ValueShape,
    msg: UnboxedProcMsg,
) -> Result<(Vec<u64>, Option<Box<ActorJitHeap>>), Fault> {
    let width = slot_count(shape)
        .ok_or_else(|| Fault::InvalidValue("unsupported spawn capture layout".into()))?;
    let runner_box = TLS_PROC_JIT_RUNNERS
        .try_with(|pool| pool.borrow_mut().pop())
        .ok()
        .flatten()
        .unwrap_or_else(|| ProcJitRunner::new(256, 64));
    let mut guard = RunnerCheckoutGuard { runner: Some(runner_box), arenas_unmounted: false };
    let runner = guard.runner.as_mut().unwrap();
    // Pooled runners may still hold raw const-table pointers from a previously bound
    // (and possibly dropped) StacklessProcTable; unbind before unpacking maps/text keys.
    runner.unbind_table();
    let mut out_words = vec![0u64; width];
    runner.ctx.unpack_msg(shape, msg, &mut out_words)?;
    let heap = if ActorJitHeap::ctx_has_any_heap(&runner.ctx) {
        let mut h = Box::new(ActorJitHeap::new_empty());
        h.unmount_from_ctx(&mut runner.ctx);
        Some(h)
    } else {
        None
    };
    Ok((out_words, heap))
}

pub(crate) fn build_initial_heap_from_values(
    param_shapes: &[ValueShape],
    param_values: &[Value],
) -> Option<(Vec<u64>, Option<Box<ActorJitHeap>>)> {
    if param_shapes.len() != param_values.len() {
        return None;
    }
    if param_shapes.is_empty() {
        return Some((Vec::new(), None));
    }
    let runner_box = TLS_PROC_JIT_RUNNERS
        .try_with(|pool| pool.borrow_mut().pop())
        .ok()
        .flatten()
        .unwrap_or_else(|| ProcJitRunner::new(256, 64));
    let mut guard = RunnerCheckoutGuard { runner: Some(runner_box), arenas_unmounted: false };
    let runner = guard.runner.as_mut().unwrap();
    // Pooled runners may still hold raw const-table pointers from a previously bound
    // (and possibly dropped) StacklessProcTable; unbind before encoding entry values.
    runner.unbind_table();
    let mut out_words = Vec::new();
    for (shape, val) in param_shapes.iter().zip(param_values.iter()) {
        encode_entry_value(&mut runner.ctx, shape, val, &mut out_words)?;
    }
    let heap = if ActorJitHeap::ctx_has_any_heap(&runner.ctx) {
        let mut h = Box::new(ActorJitHeap::new_empty());
        h.unmount_from_ctx(&mut runner.ctx);
        Some(h)
    } else {
        None
    };
    Some((out_words, heap))
}

pub(crate) fn shape_contains_text(shape: &ValueShape) -> bool {
    match shape {
        ValueShape::Text | ValueShape::HeapText => true,
        ValueShape::Vector(inner)
        | ValueShape::Array(inner, _)
        | ValueShape::Slice(inner)
        | ValueShape::Option(inner) => shape_contains_text(inner),
        ValueShape::Result(ok, err) => shape_contains_text(ok) || shape_contains_text(err),
        ValueShape::Map(_) => shape
            .map_parts()
            .is_ok_and(|(k, v)| shape_contains_text(k) || shape_contains_text(v)),
        ValueShape::Struct { fields, .. } => fields.iter().any(|(_, fs)| shape_contains_text(fs)),
        ValueShape::Enum { variants, .. } => variants
            .iter()
            .any(|(_, ps)| ps.as_ref().is_some_and(shape_contains_text)),
        _ => is_heap_carrier(shape),
    }
}

pub(crate) fn detach_const_texts_in_slots(
    ctx: &mut JitContext<'_>,
    shape: &ValueShape,
    slots: &mut [u64],
) {
    if !shape_contains_text(shape) {
        return;
    }
    match shape {
        ValueShape::Text | ValueShape::HeapText => {
            let h = slots[0];
            if (h & (text::CONST_TEXT_TAG | text::BORROWED_TEXT_TAG)) != 0 {
                if let Some(st) = text::resolve_str(ctx, h) {
                    let owned = st.to_owned();
                    let new_h = ctx.texts.len() as u64;
                    ctx.texts.push(owned);
                    slots[0] = new_h;
                }
            }
        }
        ValueShape::Array(elem, len) if super::is_inline_array(elem, *len) => {
            if let Some(es) = slot_count(elem) {
                for i in 0..*len {
                    let start = i * es;
                    if start + es <= slots.len() {
                        detach_const_texts_in_slots(ctx, elem, &mut slots[start..start + es]);
                    }
                }
            }
        }
        ValueShape::Slice(elem) => {
            let (_, slen) = super::unpack_slice_meta(slots[1]);
            if slen > 0 && slots[0] != u64::MAX {
                let vs = ValueShape::Vector(elem.clone());
                detach_const_texts_in_slots(ctx, &vs, &mut slots[..1]);
            }
        }
        ValueShape::Vector(elem) | ValueShape::Array(elem, _) => {
            let idx = slots[0] as usize;
            if idx >= ctx.vecs.len() {
                return;
            }
            vec::sync_vec_len(ctx, idx);
            let es = ctx.vecs[idx].elem_slots;
            let has_tagged = ctx.vecs[idx]
                .data
                .as_slice()
                .iter()
                .any(|&w| (w & (text::CONST_TEXT_TAG | text::BORROWED_TEXT_TAG | map::CONST_MAP_KEY_BIT)) != 0);
            if !has_tagged && matches!(elem.as_ref(), ValueShape::Text | ValueShape::HeapText) {
                return;
            }
            let mut buf = ctx.vecs[idx].data.as_slice().to_vec();
            let orig = buf.clone();
            for chunk in buf.chunks_exact_mut(es) {
                detach_const_texts_in_slots(ctx, elem, chunk);
            }
            if buf != orig {
                let mut av = ArenaVec::with_capacity_in(buf.len(), Arena);
                av.extend_from_slice(&buf);
                ctx.vecs[idx].data = vec::VecStorage::Owned(av);
                vec::sync_vec_header(ctx, idx);
            }
        }
        ValueShape::Map(_) => {
            let idx = slots[0] as usize;
            if idx >= ctx.maps.len() {
                return;
            }
            let Ok((k_shape, v_shape)) = shape.map_parts() else {
                return;
            };
            let mut text_offs = Vec::new();
            collect_map_key_text_offsets(k_shape, 0, &mut text_offs);
            if !text_offs.is_empty() && !ctx.const_texts.is_null() {
                let pool = unsafe { &*ctx.const_texts };
                let mut taken = std::mem::replace(
                    &mut ctx.maps[idx],
                    map::JitMap::Scalar {
                        max_len: 0,
                        val_shape_id: u32::MAX,
                        entries: Arc::new(map::ScalarTable::new()),
                    },
                );
                taken.materialize_const_key_ordinals(&text_offs, pool, &mut ctx.map_strings);
                ctx.maps[idx] = taken;
            }
            if shape_contains_text(v_shape) {
                let mut taken = std::mem::replace(
                    &mut ctx.maps[idx],
                    map::JitMap::Scalar {
                        max_len: 0,
                        val_shape_id: u32::MAX,
                        entries: Arc::new(map::ScalarTable::new()),
                    },
                );
                match &mut taken {
                    map::JitMap::Scalar { entries, .. } => {
                        let st = Arc::make_mut(entries);
                        let _ = st.for_each_val_mut(|vw| {
                            detach_const_texts_in_slots(ctx, v_shape, std::slice::from_mut(vw));
                            true
                        });
                    }
                    map::JitMap::Multi { entries, .. } => {
                        let mt = Arc::make_mut(entries);
                        let _ = mt.for_each_val_mut(|vs| {
                            detach_const_texts_in_slots(ctx, v_shape, vs);
                            true
                        });
                    }
                    _ => {}
                }
                ctx.map_scalar_headers[idx] = taken.scalar_header();
                ctx.maps[idx] = taken;
            }
        }
        ValueShape::Struct { fields, .. } => {
            let mut cursor = 0usize;
            for (_, fs) in fields {
                let Some(w) = slot_count(fs) else { return; };
                if cursor + w <= slots.len() {
                    detach_const_texts_in_slots(ctx, fs, &mut slots[cursor..cursor + w]);
                }
                cursor += w;
            }
        }
        ValueShape::Option(inner) => {
            if super::has_u64_max_niche(inner) {
                if slots[0] != u64::MAX {
                    detach_const_texts_in_slots(ctx, inner, &mut slots[..1]);
                }
            } else if !super::is_niche_bool_option_inner(inner) && slots[0] != 0 {
                if let Some(w) = slot_count(inner) {
                    if w < slots.len() {
                        detach_const_texts_in_slots(ctx, inner, &mut slots[1..1 + w]);
                    }
                }
            }
        }
        ValueShape::Result(ok, err) => {
            let branch = if slots[0] == 0 { ok } else { err };
            if let Some(w) = slot_count(branch) {
                if w < slots.len() {
                    detach_const_texts_in_slots(ctx, branch, &mut slots[1..1 + w]);
                }
            }
        }
        ValueShape::Enum { variants, .. } => {
            let tag = slots[0] as usize;
            if let Some((_, Some(ps))) = variants.get(tag) {
                if super::is_enum_cold_payload_in(variants, ps) {
                    let vs = ValueShape::Vector(Box::new(ps.clone()));
                    detach_const_texts_in_slots(ctx, &vs, &mut slots[1..2]);
                } else if let Some(w) = slot_count(ps) {
                    if w < slots.len() {
                        detach_const_texts_in_slots(ctx, ps, &mut slots[1..1 + w]);
                    }
                }
            }
        }
        _ => {}
    }
}

pub(crate) fn detach_const_texts_in_ctx(
    ctx: &mut JitContext<'_>,
    shapes: &[ValueShape],
    slots: &mut [u64],
) {
    ctx.sync_text_fast();
    if ctx.vecs_len_dirty && !ctx.vecs.is_empty() {
        vec::sync_all_vec_lens(ctx);
    }
    let mut cursor = 0usize;
    for shape in shapes {
        let Some(w) = slot_count(shape) else { break; };
        if cursor + w <= slots.len() {
            detach_const_texts_in_slots(ctx, shape, &mut slots[cursor..cursor + w]);
        }
        cursor += w;
    }
}

/// Persistent `SlimActorHeap` + flattened `u64` state slots for `ScheduledActor` (`Wave 6B`,
/// `#21`, `#24(ActorStore)`). Uses `std::sync::Mutex<SlimActorHeap>` so `&mut self` hot turns
/// access `self.heap.get_mut()` in `0` atomic instructions while `&self` snapshots / Observer
/// previews safely mount -> decode -> unmount without breaking `Actor: Send + Sync`.
pub(crate) struct NativeSlimState {
    pub(crate) heap: std::sync::Mutex<SlimActorHeap>,
    pub(crate) slots: Box<[u64]>,
    pub(crate) shapes: Box<[ValueShape]>,
    pub(crate) has_text: bool,
}

impl NativeSlimState {
    pub(crate) fn from_values(shapes: &[ValueShape], values: &[Value]) -> Option<Self> {
        if shapes.is_empty() || shapes.len() != values.len() {
            return None;
        }
        if shapes.iter().any(|s| is_heap_carrier(s) || is_json_shape(s)) {
            return None;
        }
        let (words, heap_opt) = build_initial_heap_from_values(shapes, values)?;
        let heap = heap_opt.map(|b| *b).unwrap_or_else(SlimActorHeap::new_empty);
        let has_text = shapes.iter().any(shape_contains_text);
        Some(Self {
            heap: std::sync::Mutex::new(heap),
            slots: words.into_boxed_slice(),
            shapes: shapes.to_vec().into_boxed_slice(),
            has_text,
        })
    }

    pub(crate) fn decode_values(&self) -> Option<Vec<Value>> {
        let mut heap = self.heap.lock().ok()?;
        let runner_box = TLS_PROC_JIT_RUNNERS
            .try_with(|pool| pool.borrow_mut().pop())
            .ok()
            .flatten()
            .unwrap_or_else(|| ProcJitRunner::new(256, 64));
        let mut guard = RunnerCheckoutGuard {
            runner: Some(runner_box),
            arenas_unmounted: false,
        };
        let runner = guard.runner.as_mut().unwrap();
        heap.mount_into_ctx(&mut runner.ctx);
        let mut out = Vec::with_capacity(self.shapes.len());
        let mut cursor = 0usize;
        let mut ok = true;
        for shape in self.shapes.iter() {
            match super::decode_entry_value(&runner.ctx, shape, &self.slots[cursor..]) {
                Some((v, used)) => {
                    cursor += used;
                    out.push(v);
                }
                None => {
                    ok = false;
                    break;
                }
            }
        }
        heap.unmount_from_ctx(&mut runner.ctx);
        guard.arenas_unmounted = true;
        ok.then_some(out)
    }
}

// ---------------------------------------------------------------------------
// Stackless Cranelift Module & Multi-Frame Continuation Compiler
// ---------------------------------------------------------------------------

struct CompiledSiteMeta {
    root_ranges: Vec<(usize, usize, ValueShape)>,
}

struct CompiledStacklessFn {
    trampoline: StacklessTrampoline,
    frame_bytes: usize,
    acyclic_stack_ok: bool,
    native_stack: Arc<stack::StackPlan>,
    sites: Vec<CompiledSiteMeta>,
    site_fault_resume: Box<[u16]>,
}

#[derive(Clone)]
pub(crate) struct StacklessProcEntry {
    pub(crate) root_fn_id: u16,
    pub(crate) param_words: usize,
    pub(crate) max_ckpt_words: usize,
    pub(crate) param_shapes: Vec<ValueShape>,
    pub(crate) params_have_heap: bool,
    pub(crate) uses_general_closure: bool,
    pub(crate) result_shape: Option<ValueShape>,
}

static NEXT_CONST_POOL_ID: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(1);
static NEXT_STACKLESS_TABLE_ID: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1);
static GLOBAL_CONST_STR_INTERNER: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashSet<&'static str>>,
> = std::sync::OnceLock::new();
type ConstPoolStrMap = HashMap<u32, Box<[&'static str]>>;
static GLOBAL_CONST_POOL_STRS: std::sync::OnceLock<std::sync::RwLock<ConstPoolStrMap>> =
    std::sync::OnceLock::new();

#[cold]
fn lookup_const_pool_static_str(pool_id: u32, idx: u32) -> Option<&'static str> {
    let reg = GLOBAL_CONST_POOL_STRS.get()?;
    let guard = reg.read().unwrap_or_else(|e| e.into_inner());
    guard.get(&pool_id)?.get(idx as usize).copied()
}

#[inline(always)]
fn unpack_small_words_with_plan(
    ctx: &mut JitContext<'_>,
    plan: FastMsgPlan,
    buf: &SmallWordsBuf,
    out_words: &mut [u64],
) -> Result<(), Fault> {
    let n = plan.slot_words as usize;
    if buf.len as usize != n || out_words.len() != n {
        return Err(Fault::InvalidValue("small words length mismatch".into()));
    }
    let vp = match plan.kind {
        FastMsgKind::FlatRecord(vp) => vp,
        FastMsgKind::Tagged {
            variant_count,
            variants,
        } => {
            let tag = buf.words[0] as usize;
            if tag >= variant_count as usize {
                return Err(Fault::InvalidValue(
                    "small words enum variant out of range".into(),
                ));
            }
            variants[tag]
        }
    };
    let aw = (vp.active_words as usize).min(buf.active as usize);
    out_words[..aw].copy_from_slice(&buf.words[..aw]);
    if aw < n {
        out_words[aw..n].fill(0);
    }
    let tc = vp.text_count as usize;
    let cur_pid = ctx.const_pool_id;
    for &raw_off in vp.text_offsets.iter().take(tc) {
        let off = raw_off as usize;
        let w = buf.words[off];
        let pool_id = (w >> 32) as u32;
        let idx = (w & 0xFFFF_FFFF) as u32;
        if cur_pid != 0 && cur_pid == pool_id {
            out_words[off] = text::CONST_TEXT_TAG | u64::from(idx);
        } else {
            let s = lookup_const_pool_static_str(pool_id, idx).ok_or_else(|| {
                Fault::InvalidValue("unknown const pool id in small words".into())
            })?;
            if !map::check_mem(ctx, s.len()) {
                ctx.fault = FAULT_MEMORY;
                return Err(Fault::InvalidValue("actor memory limit exceeded".into()));
            }
            let id = ctx.texts.len() as u64;
            ctx.texts.push(s.to_owned());
            out_words[off] = id;
        }
    }
    let bc = vp.bin_count as usize;
    for &raw_off in vp.bin_offsets.iter().take(bc) {
        let off = raw_off as usize;
        let (buf7, blen) = decode_inline_bin_word(buf.words[off]).ok_or_else(|| {
            Fault::InvalidValue("invalid inline binary in small words".into())
        })?;
        if !map::check_mem(ctx, blen) {
            ctx.fault = FAULT_MEMORY;
            return Err(Fault::InvalidValue("actor memory limit exceeded".into()));
        }
        let id = binary::push_view(ctx, binary::CowBinary::from_slice(&buf7[..blen])).ok_or_else(
            || {
                ctx.fault = FAULT_MEMORY;
                Fault::InvalidValue("actor memory limit exceeded".into())
            },
        )?;
        out_words[off] = id;
    }
    Ok(())
}

fn unpack_small_words_by_shape(
    ctx: &mut JitContext<'_>,
    shape: &ValueShape,
    buf: &SmallWordsBuf,
    out_words: &mut [u64],
) -> Result<(), Fault> {
    if let Some(plan) = FastMsgPlan::analyze(shape) {
        return unpack_small_words_with_plan(ctx, plan, buf, out_words);
    }
    let n = buf.len as usize;
    if n != out_words.len() || !is_self_contained_flat_shape(shape) {
        return Err(Fault::InvalidValue("small words shape mismatch".into()));
    }
    let aw = (buf.active as usize).min(n);
    out_words[..aw].copy_from_slice(&buf.words[..aw]);
    if aw < n {
        out_words[aw..n].fill(0);
    }
    Ok(())
}

fn small_words_to_value(shape: &ValueShape, src: &[u64]) -> Option<(Value, usize)> {
    if is_self_contained_flat_shape(shape) {
        return decode_value(shape, src);
    }
    match shape {
        ValueShape::Text | ValueShape::HeapText => {
            let w = *src.first()?;
            let pool_id = (w >> 32) as u32;
            let idx = (w & 0xFFFF_FFFF) as u32;
            let s = lookup_const_pool_static_str(pool_id, idx)?;
            Some((Value::Text(s.to_owned()), 1))
        }
        ValueShape::Binary => {
            let (buf7, n) = decode_inline_bin_word(*src.first()?)?;
            Some((Value::Bytes(VmSharedBytes::from(&buf7[..n])), 1))
        }
        ValueShape::Array(elem, len) if super::is_inline_array(elem, *len) => {
            let w = slot_count(elem)?;
            let mut out = Vec::with_capacity(*len);
            for i in 0..*len {
                let off = i * w;
                out.push(small_words_to_value(elem, &src[off..off + w])?.0);
            }
            Some((Value::Array(out), *len * w))
        }
        ValueShape::Struct { fields, .. } => {
            let mut cursor = 0usize;
            let mut out = Vec::with_capacity(fields.len());
            for (_, fs) in fields {
                let w = slot_count(fs)?;
                out.push(small_words_to_value(fs, &src[cursor..cursor + w])?.0);
                cursor += w;
            }
            Some((Value::Record(out), cursor))
        }
        ValueShape::Option(inner) => {
            let w = slot_count(shape)?;
            if super::has_u64_max_niche(inner) {
                if src[0] == u64::MAX {
                    return Some((Value::None, 1));
                }
                return Some((Value::Some(Box::new(small_words_to_value(inner, &src[..1])?.0)), 1));
            }
            if super::is_niche_bool_option_inner(inner) {
                return match src[0] as u8 {
                    0 => Some((Value::Some(Box::new(Value::Bool(false))), 1)),
                    1 => Some((Value::Some(Box::new(Value::Bool(true))), 1)),
                    2 => Some((Value::None, 1)),
                    _ => None,
                };
            }
            if src[0] == 0 {
                Some((Value::None, w))
            } else {
                Some((Value::Some(Box::new(small_words_to_value(inner, &src[1..])?.0)), w))
            }
        }
        ValueShape::Result(ok, err) => {
            let w = slot_count(shape)?;
            if src[0] == 0 {
                Some((Value::Ok(Box::new(small_words_to_value(ok, &src[1..])?.0)), w))
            } else {
                Some((Value::Err(Box::new(small_words_to_value(err, &src[1..])?.0)), w))
            }
        }
        ValueShape::Enum { variants, .. } => {
            if super::has_indirect_enum_variant(shape) {
                return None;
            }
            let w = slot_count(shape)?;
            let tag = u32::try_from(src[0]).ok()?;
            let (_, ps_opt) = variants.get(tag as usize)?;
            let payload = match ps_opt {
                Some(ps) => Some(Box::new(small_words_to_value(ps, &src[1..])?.0)),
                None => None,
            };
            Some((Value::Variant { tag, payload }, w))
        }
        _ => decode_value(shape, src),
    }
}

fn intern_static_const_str(s: &str) -> &'static str {
    if s.is_empty() {
        return "";
    }
    let set = GLOBAL_CONST_STR_INTERNER
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()));
    let mut guard = set.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&existing) = guard.get(s) {
        return existing;
    }
    let leaked: &'static str = Box::leak(s.to_owned().into_boxed_str());
    guard.insert(leaked);
    leaked
}

/// Module-unified compile-time string literal pool shared identically between `main` and all
/// `spawn`ed actors in a `PreparedProcProgram` (`same pool_id`, `0..K` indices valid everywhere).
pub(crate) struct SharedConstTextPool {
    pub(crate) pool_id: u32,
    pub(crate) texts: Vec<String>,
    pub(crate) static_strs: Vec<&'static str>,
    pub(crate) arcs: Vec<Arc<String>>,
    pub(crate) index: map::FastIndexSet<Box<str>>,
    pub(crate) len_mask: u64,
}

impl SharedConstTextPool {
    pub(crate) fn from_texts(texts: Vec<String>) -> Arc<Self> {
        let mut pool_id =
            NEXT_CONST_POOL_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if pool_id == 0 {
            pool_id = NEXT_CONST_POOL_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let static_strs: Vec<&'static str> =
            texts.iter().map(|s| intern_static_const_str(s)).collect();
        if !static_strs.is_empty() {
            let reg = GLOBAL_CONST_POOL_STRS
                .get_or_init(|| std::sync::RwLock::new(HashMap::new()));
            reg.write()
                .unwrap_or_else(|e| e.into_inner())
                .insert(pool_id, static_strs.clone().into_boxed_slice());
        }
        let arcs: Vec<Arc<String>> = texts.iter().cloned().map(Arc::new).collect();
        let len_mask = texts
            .iter()
            .fold(0u64, |acc, s| acc | (1u64 << s.len().min(63)));
        let index: map::FastIndexSet<Box<str>> = texts
            .iter()
            .map(|s| Box::<str>::from(s.as_str()))
            .collect();
        Arc::new(Self {
            pool_id,
            texts,
            static_strs,
            arcs,
            index,
            len_mask,
        })
    }
}

pub(crate) struct StacklessProcTable {
    table_id: u64,
    _module: CodeMemory,
    scratch: slots::ScratchLayout,
    const_pool: Arc<SharedConstTextPool>,
    const_bytes: Vec<Arc<[u8]>>,
    #[allow(clippy::vec_box)]
    _dispatch_tables: Vec<Box<super::branches::DispatchTable>>,
    clone_plans: Vec<ClonePlan>,
    host_heap_ops: host_heap::Operations,
    host_calls: host_call::Calls,
    pub(crate) uses_pdict_or_tables: bool,
    #[allow(dead_code)]
    pub(crate) closure_total_words: Option<usize>,
    funcs: Vec<CompiledStacklessFn>,
    variants: Vec<Option<StacklessProcEntry>>,
    general_entry: Option<StacklessProcEntry>,
}

unsafe impl Send for StacklessProcTable {}
unsafe impl Sync for StacklessProcTable {}

impl StacklessProcTable {
    #[inline]
    pub(crate) fn entry_for_variant(&self, variant_tag: u32) -> Option<&StacklessProcEntry> {
        if let Some(Some(entry)) = self.variants.get(variant_tag as usize) {
            return Some(entry);
        }
        self.general_entry.as_ref()
    }

    #[inline]
    pub(crate) fn main_entry(&self) -> Option<&StacklessProcEntry> {
        self.variants.first()?.as_ref()
    }

    pub(crate) fn install_shared_const_pool(&mut self, pool: Arc<SharedConstTextPool>) {
        self.const_pool = pool;
    }

    pub(crate) fn compile_multi(
        main_plans: &[Option<&OwnedPlan>],
        spawn_plan: Option<&OwnedPlan>,
    ) -> (Vec<Option<Arc<Self>>>, Option<Arc<Self>>) {
        let mut shared_consts: Vec<String> = Vec::new();
        let mut main_tbls: Vec<Option<Self>> = Vec::with_capacity(main_plans.len());
        for mp in main_plans {
            let tbl = mp.and_then(|plan| {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut local = shared_consts.clone();
                    let res = Self::compile_main_inner(plan, &mut local).ok().flatten();
                    if res.is_some() {
                        shared_consts = local;
                    }
                    res
                }))
                .ok()
                .flatten()
            });
            main_tbls.push(tbl);
        }
        let mut spawn_tbl = spawn_plan.and_then(|plan| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut local = shared_consts.clone();
                let res = Self::compile_spawn_inner(plan, &mut local).ok().flatten();
                if res.is_some() {
                    shared_consts = local;
                }
                res
            }))
            .ok()
            .flatten()
        });
        let pool = SharedConstTextPool::from_texts(shared_consts);
        let main_arcs = main_tbls
            .into_iter()
            .map(|mut m_opt| {
                if let Some(m) = m_opt.as_mut() {
                    m.install_shared_const_pool(Arc::clone(&pool));
                }
                m_opt.map(Arc::new)
            })
            .collect();
        if let Some(s) = spawn_tbl.as_mut() {
            s.install_shared_const_pool(pool);
        }
        (main_arcs, spawn_tbl.map(Arc::new))
    }


    fn compile_main_inner(
        plan: &OwnedPlan,
        const_texts: &mut Vec<String>,
    ) -> Result<Option<Self>, String> {
        if plan.segments().len() != 1
            || !matches!(plan.segments()[0].exit, SegmentExit::Complete)
        {
            return Ok(None);
        }
        let seg_fn = &plan.segments()[0].function;
        if !seg_fn.parameters.is_empty() {
            return Ok(None);
        }
        if let Some(res) = &seg_fn.signature.result {
            if !is_supported_stackless_shape(res) {
                return Ok(None);
            }
        }
        let mut opt_helpers: Vec<Function> = plan
            .helpers()
            .iter()
            .filter(|f| !host_call::recognizes(&f.name) && print_builtin_kind(&f.name).is_none())
            .cloned()
            .collect();
        for _ in 0..8 {
            let dp = eliminate_dead_phis(&mut opt_helpers);
            let s1 = celc_mir::clone_elision::elide_redundant_clones(&mut opt_helpers);
            let s2 = celc_mir::clone_elision::elide_readonly_borrow_clones(&mut opt_helpers);
            if dp == 0 && s1.total() == 0 && s2.total() == 0 {
                break;
            }
        }
        let helpers_by_name: HashMap<&str, &Function> = opt_helpers
            .iter()
            .map(|f| (f.name.as_str(), f))
            .collect();

        let reaches_suspend = compute_reaches_suspend(seg_fn, &helpers_by_name);
        let mut root_work = build_opportunistic_inlined_mir(
            "__cel_ps_main_root",
            seg_fn,
            true,
            &helpers_by_name,
            &reaches_suspend,
        );
        root_work.signature.result = seg_fn.signature.result.clone();

        Self::compile_from_roots(
            vec![Some((root_work, false))],
            None,
            None,
            &helpers_by_name,
            &reaches_suspend,
            const_texts,
        )
    }

    fn compile_spawn_inner(
        plan: &OwnedPlan,
        const_texts: &mut Vec<String>,
    ) -> Result<Option<Self>, String> {
        if plan.segments().len() != 1
            || !matches!(plan.segments()[0].exit, SegmentExit::Complete)
        {
            return Ok(None);
        }
        let seg_fn = &plan.segments()[0].function;
        if (plan.name() != celc_actor::proc_lower::RUN_SPAWNED_ENTRY
            && seg_fn.name != celc_actor::proc_lower::RUN_SPAWNED_ENTRY)
            || seg_fn.parameters.len() != 1
        {
            return Ok(None);
        }
        let closure_shape = &seg_fn.signature.parameters[0];
        let ValueShape::Enum { variants, .. } = closure_shape else {
            return Ok(None);
        };
        if variants.is_empty() {
            return Ok(None);
        }
        let closure_total_words = slot_count(closure_shape);

        let mut opt_helpers: Vec<Function> = plan
            .helpers()
            .iter()
            .filter(|f| !host_call::recognizes(&f.name) && print_builtin_kind(&f.name).is_none())
            .cloned()
            .collect();
        for _ in 0..8 {
            let dp = eliminate_dead_phis(&mut opt_helpers);
            let s1 = celc_mir::clone_elision::elide_redundant_clones(&mut opt_helpers);
            let s2 = celc_mir::clone_elision::elide_readonly_borrow_clones(&mut opt_helpers);
            if dp == 0 && s1.total() == 0 && s2.total() == 0 {
                break;
            }
        }
        let helpers_by_name: HashMap<&str, &Function> = opt_helpers
            .iter()
            .map(|f| (f.name.as_str(), f))
            .collect();

        let reaches_suspend = compute_reaches_suspend(seg_fn, &helpers_by_name);
        let variant_targets = extract_spawn_variant_targets(seg_fn, variants, &helpers_by_name);

        let mut root_candidates: Vec<Option<(Function, bool)>> = vec![None; variants.len()];
        let mut need_general_fallback = false;
        for (tag, target_opt) in variant_targets.iter().enumerate() {
            if let Some(target_name) = target_opt {
                if let Some(&target_fn) = helpers_by_name.get(target_name.as_str()) {
                    let mut root_base = target_fn.clone();
                    root_base.borrowed_params.clear();
                    let inlined = build_opportunistic_inlined_mir(
                        &format!("__cel_ps_variant_{tag}"),
                        &root_base,
                        false,
                        &helpers_by_name,
                        &reaches_suspend,
                    );
                    root_candidates[tag] = Some((inlined, false));
                    continue;
                }
            }
            need_general_fallback = true;
        }

        let general_fn = if need_general_fallback {
            let mut gen_base = seg_fn.clone();
            gen_base.borrowed_params.clear();
            Some(build_opportunistic_inlined_mir(
                "__cel_ps_general_spawn",
                &gen_base,
                false,
                &helpers_by_name,
                &reaches_suspend,
            ))
        } else {
            None
        };

        Self::compile_from_roots(
            root_candidates,
            general_fn,
            closure_total_words,
            &helpers_by_name,
            &reaches_suspend,
            const_texts,
        )
    }

    #[allow(clippy::too_many_lines)]
    fn compile_from_roots<'a>(
        root_candidates: Vec<Option<(Function, bool)>>,
        general_root: Option<Function>,
        closure_total_words: Option<usize>,
        helpers_by_name: &HashMap<&'a str, &'a Function>,
        reaches_suspend: &HashSet<&'a str>,
        const_texts: &mut Vec<String>,
    ) -> Result<Option<Self>, String> {
        // Discover all reachable stackless sub-functions (`needs_stackless_sub_fn`: functions
        // reaching suspend OR containing loop back-edges / call-graph recursion, plus all their
        // callers) vs bounded acyclic leaf helpers (`needed_helpers`).
        let needs_stackless_sub_fn =
            compute_needs_stackless_sub_fn(helpers_by_name, reaches_suspend);
        let mut stackless_sub_fns: HashMap<&'a str, &'a Function> = HashMap::new();
        let mut needed_helpers: HashMap<&'a str, &'a Function> = HashMap::new();
        let mut helper_edges: HashMap<&'a str, Vec<String>> = HashMap::new();

        let mut valid_roots: Vec<Option<Function>> = vec![None; root_candidates.len()];
        let mut any_root_ok = false;

        let check_and_collect_from_fn =
            |root_fn: &Function,
             stackless_sub_fns: &mut HashMap<&'a str, &'a Function>,
             needed_helpers: &mut HashMap<&'a str, &'a Function>,
             helper_edges: &mut HashMap<&'a str, Vec<String>>|
             -> bool {
                let Some(direct_callees) = collect_stackless_callees(root_fn) else {
                    return false;
                };
                let mut pending = direct_callees;
                let mut seen: HashSet<String> = HashSet::new();
                while let Some(cname) = pending.pop() {
                    if !seen.insert(cname.clone()) {
                        continue;
                    }
                    let Some(&cfn) = helpers_by_name.get(cname.as_str()) else {
                        return false;
                    };
                    if needs_stackless_sub_fn.contains(cname.as_str()) {
                        let Some(sub_callees) = collect_stackless_callees(cfn) else {
                            return false;
                        };
                        for sc in sub_callees {
                            pending.push(sc);
                        }
                        stackless_sub_fns.insert(cfn.name.as_str(), cfn);
                    } else {
                        let Some(sub_callees) = function_locally_eligible(cfn) else {
                            return false;
                        };
                        for sc in &sub_callees {
                            pending.push(sc.clone());
                        }
                        let hkey = cfn.name.as_str();
                        needed_helpers.insert(hkey, cfn);
                        helper_edges.insert(hkey, sub_callees);
                    }
                }
                true
            };

        for (idx, cand_opt) in root_candidates.into_iter().enumerate() {
            let Some((rfn, _)) = cand_opt else {
                continue;
            };
            let mut local_subs = stackless_sub_fns.clone();
            let mut local_helpers = needed_helpers.clone();
            let mut local_edges = helper_edges.clone();
            if check_and_collect_from_fn(
                &rfn,
                &mut local_subs,
                &mut local_helpers,
                &mut local_edges,
            ) {
                stackless_sub_fns = local_subs;
                needed_helpers = local_helpers;
                helper_edges = local_edges;
                valid_roots[idx] = Some(rfn);
                any_root_ok = true;
            }
        }

        let valid_general = if let Some(gfn) = general_root {
            let mut local_subs = stackless_sub_fns.clone();
            let mut local_helpers = needed_helpers.clone();
            let mut local_edges = helper_edges.clone();
            if check_and_collect_from_fn(
                &gfn,
                &mut local_subs,
                &mut local_helpers,
                &mut local_edges,
            ) {
                stackless_sub_fns = local_subs;
                needed_helpers = local_helpers;
                helper_edges = local_edges;
                any_root_ok = true;
                Some(gfn)
            } else {
                None
            }
        } else {
            None
        };

        if !any_root_ok {
            return Ok(None);
        }

        // Determine if ANY function in the module uses `Heap<T>` / `Owned<T>` carriers or
        // heap pack/unpack intrinsics; if so, enable unified `host_heap_ops` across the module!
        let use_host_cells = needed_helpers
            .values()
            .copied()
            .chain(stackless_sub_fns.values().copied())
            .chain(valid_roots.iter().filter_map(Option::as_ref))
            .chain(valid_general.iter())
            .any(|function| {
                function.kinds.iter().any(contains_carrier)
                    || function.signature.parameters.iter().any(contains_carrier)
                    || function
                        .signature
                        .result
                        .as_ref()
                        .is_some_and(contains_carrier)
                    || function
                        .blocks
                        .iter()
                        .flat_map(|b| &b.operations)
                        .any(|op| match op {
                            Op::Call { name, .. } | Op::CallUnit { name, .. } => {
                                classify_heap_intrinsic(name).is_some()
                            }
                            _ => false,
                        })
            });

        let mut memory = create_jit_module()?;
        let module = memory.0.as_mut().unwrap();
        let ptr_ty = module.target_config().pointer_type();
        let mut helper_ids = RuntimeHelperIds::new(ptr_ty);
        let mut fn_ctx = FunctionBuilderContext::new();
        let mut ctx = module.make_context();

        // 1. Declare all non-suspending Cranelift internal helper functions.
        let mut helper_names: Vec<&str> = needed_helpers.keys().copied().collect();
        helper_names.sort_unstable();
        let mut internal_ids: HashMap<String, FuncId> = HashMap::with_capacity(helper_names.len());
        for &hname in &helper_names {
            let hfn = needed_helpers[hname];
            let sig = internal_signature(module, hfn)?;
            let id = module
                .declare_function(&format!("__cel_ps_h_{hname}"), Linkage::Local, &sig)
                .map_err(|e| format!("declare helper {hname}: {e}"))?;
            internal_ids.insert(hname.to_string(), id);
        }

        // 2. Assign `fn_id` (`0..S`) and declare Fast-ABI + C-ABI trampolines for all
        //    stackless sub-functions (`reaches_suspend`).
        let mut sub_names: Vec<&str> = stackless_sub_fns.keys().copied().collect();
        sub_names.sort_unstable();
        let mut fast_sig = Signature::new(CallConv::Fast);
        fast_sig.params.push(AbiParam::new(ptr_ty));
        fast_sig.params.push(AbiParam::new(types::I64));
        fast_sig.returns.push(AbiParam::new(types::I8));

        let mut sub_fn_map: HashMap<String, (u16, FuncId)> =
            HashMap::with_capacity(sub_names.len());
        for (idx, &sname) in sub_names.iter().enumerate() {
            let fn_id = u16::try_from(idx).map_err(|_| "too many stackless sub-functions")?;
            let fid = module
                .declare_function(&format!("__cel_ps_sub_{fn_id}_{sname}"), Linkage::Local, &fast_sig)
                .map_err(|e| format!("declare stackless sub {sname}: {e}"))?;
            sub_fn_map.insert(sname.to_owned(), (fn_id, fid));
        }

        let mut const_bytes = Vec::new();
        let mut dispatch_tables = Vec::new();
        let mut clone_shapes: Vec<ValueShape> = Vec::new();
        let mut host_calls = host_call::Calls::default();
        let mut host_heap_ops = host_heap::Operations::default();
        let empty_set: HashSet<&str> = HashSet::new();

        // 3. Compile all non-suspending helpers via `lower::compile_function`.
        let mut frame_sizes: HashMap<String, usize> = HashMap::new();
        let mut all_edges: HashMap<String, Vec<String>> = HashMap::new();
        for (k, v) in &helper_edges {
            all_edges.insert((*k).to_owned(), v.clone());
        }
        for &hname in &helper_names {
            let hfn = needed_helpers[hname];
            let id = internal_ids[hname];
            let needs_tramp = helper_edges.get(hname).is_some_and(|e| !e.is_empty());
            let tramp_id = if needs_tramp {
                Some(super::lower::compile_trampoline(module, &mut ctx, hfn, id)?)
            } else {
                None
            };
            let fb = super::lower::compile_function(
                module,
                &mut ctx,
                hfn,
                id,
                tramp_id,
                &internal_ids,
                &needed_helpers,
                &empty_set,
                &empty_set,
                &mut helper_ids,
                &mut fn_ctx,
                const_texts,
                &mut const_bytes,
                &mut dispatch_tables,
                &mut clone_shapes,
                use_host_cells.then_some(&mut host_heap_ops),
                None,
                &mut host_calls,
                None,
            )?;
            frame_sizes.insert(hname.to_owned(), fb);
        }

        struct PendingFn {
            fn_id: u16,
            key_name: String,
            tramp_id: FuncId,
            frame_bytes: usize,
            stack_bytes: usize,
            callees: Vec<String>,
            sites: Vec<CompiledSiteMeta>,
            site_fault_resume: Box<[u16]>,
            param_words: usize,
            max_ckpt_words: usize,
        }
        let mut pending_fns: Vec<PendingFn> = Vec::new();

        // 4. Compile all stackless sub-functions (`is_root_fn == false`).
        for &sname in &sub_names {
            let sfn = stackless_sub_fns[sname];
            let (fn_id, internal_id) = sub_fn_map[sname];
            let callees = collect_stackless_callees(sfn).ok_or("ineligible stackless sub-fn")?;
            let Some(compiled) = compile_stackless_fn(
                module,
                &mut ctx,
                &mut fn_ctx,
                fn_id,
                false,
                Some(internal_id),
                sfn,
                &internal_ids,
                &sub_fn_map,
                &needed_helpers,
                &mut helper_ids,
                const_texts,
                &mut const_bytes,
                &mut clone_shapes,
                &mut host_heap_ops,
                &mut host_calls,
            )?
            else {
                return Ok(None);
            };
            frame_sizes.insert(sfn.name.clone(), compiled.stack_bytes);
            all_edges.insert(sfn.name.clone(), callees.clone());
            pending_fns.push(PendingFn {
                fn_id,
                key_name: sfn.name.clone(),
                tramp_id: compiled.tramp_id,
                frame_bytes: logical_frame_bytes(sfn),
                stack_bytes: compiled.stack_bytes,
                callees,
                sites: compiled.sites,
                site_fault_resume: compiled.site_fault_resume,
                param_words: compiled.param_words,
                max_ckpt_words: compiled.max_ckpt_words,
            });
        }

        // 5. Compile all root variant entries (`is_root_fn == true`).
        let mut root_fn_ids: Vec<Option<(u16, usize, usize)>> = vec![None; valid_roots.len()];
        for (tag, rfn_opt) in valid_roots.iter().enumerate() {
            let Some(rfn) = rfn_opt else {
                continue;
            };
            let fn_id =
                u16::try_from(pending_fns.len()).map_err(|_| "too many stackless functions")?;
            let Some(callees) = collect_stackless_callees(rfn) else {
                continue;
            };
            if let Some(compiled) = compile_stackless_fn(
                module,
                &mut ctx,
                &mut fn_ctx,
                fn_id,
                true,
                None,
                rfn,
                &internal_ids,
                &sub_fn_map,
                &needed_helpers,
                &mut helper_ids,
                const_texts,
                &mut const_bytes,
                &mut clone_shapes,
                &mut host_heap_ops,
                &mut host_calls,
            )? {
                frame_sizes.insert(rfn.name.clone(), compiled.stack_bytes);
                all_edges.insert(rfn.name.clone(), callees.clone());
                root_fn_ids[tag] = Some((fn_id, compiled.param_words, compiled.max_ckpt_words));
                pending_fns.push(PendingFn {
                    fn_id,
                    key_name: rfn.name.clone(),
                    tramp_id: compiled.tramp_id,
                    frame_bytes: logical_frame_bytes(rfn),
                    stack_bytes: compiled.stack_bytes,
                    callees,
                    sites: compiled.sites,
                    site_fault_resume: compiled.site_fault_resume,
                    param_words: compiled.param_words,
                    max_ckpt_words: compiled.max_ckpt_words,
                });
            }
        }

        let mut general_root_info: Option<(u16, usize, usize)> = None;
        if let Some(gfn) = &valid_general {
            let fn_id =
                u16::try_from(pending_fns.len()).map_err(|_| "too many stackless functions")?;
            if let Some(callees) = collect_stackless_callees(gfn) {
                if let Some(compiled) = compile_stackless_fn(
                    module,
                    &mut ctx,
                    &mut fn_ctx,
                    fn_id,
                    true,
                    None,
                    gfn,
                    &internal_ids,
                    &sub_fn_map,
                    &needed_helpers,
                    &mut helper_ids,
                    const_texts,
                    &mut const_bytes,
                    &mut clone_shapes,
                    &mut host_heap_ops,
                    &mut host_calls,
                )? {
                    frame_sizes.insert(gfn.name.clone(), compiled.stack_bytes);
                    all_edges.insert(gfn.name.clone(), callees.clone());
                    general_root_info =
                        Some((fn_id, compiled.param_words, compiled.max_ckpt_words));
                    pending_fns.push(PendingFn {
                        fn_id,
                        key_name: gfn.name.clone(),
                        tramp_id: compiled.tramp_id,
                        frame_bytes: logical_frame_bytes(gfn),
                        stack_bytes: compiled.stack_bytes,
                        callees,
                        sites: compiled.sites,
                        site_fault_resume: compiled.site_fault_resume,
                        param_words: compiled.param_words,
                        max_ckpt_words: compiled.max_ckpt_words,
                    });
                }
            }
        }

        if root_fn_ids.iter().all(Option::is_none) && general_root_info.is_none() {
            return Ok(None);
        }

        module
            .finalize_definitions()
            .map_err(|e| format!("finalize stackless proc module: {e}"))?;

        let edges_ref: HashMap<&str, Vec<String>> = all_edges
            .iter()
            .map(|(k, v)| (k.as_str(), v.clone()))
            .collect();
        let frames_ref: HashMap<&str, usize> =
            frame_sizes.iter().map(|(k, &v)| (k.as_str(), v)).collect();
        let mut stack_plans = stack::StackPlan::for_entries(&edges_ref, &frames_ref);

        let all_fns_iter = needed_helpers
            .values()
            .copied()
            .chain(stackless_sub_fns.values().copied())
            .chain(valid_roots.iter().filter_map(Option::as_ref))
            .chain(valid_general.iter());
        let scratch = slots::ScratchLayout::for_functions(all_fns_iter)?;
        let clone_plans: Vec<ClonePlan> = clone_shapes
            .iter()
            .map(ClonePlan::new)
            .collect::<Option<_>>()
            .ok_or_else(|| "unsupported stackless clone layout".to_owned())?;

        let max_ckpt_across_all = pending_fns
            .iter()
            .map(|pf| pf.max_ckpt_words)
            .max()
            .unwrap_or(0);

        let mut funcs = Vec::with_capacity(pending_fns.len());
        for pf in pending_fns {
            debug_assert_eq!(pf.fn_id as usize, funcs.len());
            let _ = (pf.stack_bytes, pf.callees, pf.param_words, pf.max_ckpt_words);
            let sp = stack_plans
                .remove(pf.key_name.as_str())
                .expect("stack plan for stackless fn");
            let acyclic_stack_ok = sp.has_small_acyclic_bound();
            let code_ptr = module.get_finalized_function(pf.tramp_id);
            let trampoline: StacklessTrampoline = unsafe { std::mem::transmute(code_ptr) };
            funcs.push(CompiledStacklessFn {
                trampoline,
                frame_bytes: pf.frame_bytes,
                acyclic_stack_ok,
                native_stack: Arc::new(sp),
                sites: pf.sites,
                site_fault_resume: pf.site_fault_resume,
            });
        }

        let mut out_variants: Vec<Option<StacklessProcEntry>> = vec![None; valid_roots.len()];
        for (tag, info_opt) in root_fn_ids.into_iter().enumerate() {
            let Some((root_fn_id, param_words, max_ckpt_words)) = info_opt else {
                continue;
            };
            let rfn = valid_roots[tag].as_ref().unwrap();
            let param_shapes = rfn.signature.parameters.clone();
            let params_have_heap = param_shapes.iter().any(|s| !is_self_contained_flat_shape(s));
            out_variants[tag] = Some(StacklessProcEntry {
                root_fn_id,
                param_words,
                max_ckpt_words: max_ckpt_words.max(max_ckpt_across_all),
                param_shapes,
                params_have_heap,
                uses_general_closure: false,
                result_shape: rfn.signature.result.clone(),
            });
        }

        let general_entry = general_root_info.map(|(root_fn_id, param_words, max_ckpt_words)| {
            let gfn = valid_general.as_ref().unwrap();
            let param_shapes = gfn.signature.parameters.clone();
            let params_have_heap = param_shapes.iter().any(|s| !is_self_contained_flat_shape(s));
            StacklessProcEntry {
                root_fn_id,
                param_words,
                max_ckpt_words: max_ckpt_words.max(max_ckpt_across_all),
                param_shapes,
                params_have_heap,
                uses_general_closure: true,
                result_shape: None,
            }
        });

        if use_host_cells {
            host_call::bind_uct_term_shapes(&mut host_calls, &mut host_heap_ops);
        }
        let uses_pdict_or_tables = host_call::calls_have_resumable_bridge(&host_calls)
            || needed_helpers
                .values()
                .copied()
                .chain(stackless_sub_fns.values().copied())
                .chain(valid_roots.iter().filter_map(Option::as_ref))
                .chain(valid_general.iter())
                .any(|function| {
                    function
                        .blocks
                        .iter()
                        .flat_map(|b| &b.operations)
                        .any(|op| match op {
                            Op::Call { name, .. } | Op::CallUnit { name, .. } => {
                                match celc_async_mir::owned::table_point_callee(name) {
                                    Some(
                                        "std::time::monotonic_ns"
                                        | "std::time::monotonic_us"
                                        | "std::time::monotonic_ms",
                                    ) => false,
                                    Some(_) => true,
                                    None => false,
                                }
                            }
                            _ => false,
                        })
                });
        let const_pool = SharedConstTextPool::from_texts(const_texts.clone());

        let table_id =
            NEXT_STACKLESS_TABLE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(Some(Self {
            table_id,
            _module: memory,
            scratch,
            const_pool,
            const_bytes,
            _dispatch_tables: dispatch_tables,
            clone_plans,
            host_heap_ops,
            host_calls,
            uses_pdict_or_tables,
            closure_total_words,
            funcs,
            variants: out_variants,
            general_entry,
        }))
    }
}

fn compute_reaches_suspend<'a>(
    entry_fn: &'a Function,
    helpers_by_name: &HashMap<&'a str, &'a Function>,
) -> HashSet<&'a str> {
    let mut reaches_suspend: HashSet<&'a str> = HashSet::new();
    for (&fname, &func) in helpers_by_name {
        let direct = func.blocks.iter().flat_map(|b| &b.operations).any(|op| match op {
            Op::Call { name, .. } | Op::CallUnit { name, .. } => is_suspending_call_name(name),
            _ => false,
        });
        if direct {
            reaches_suspend.insert(fname);
        }
    }
    let mut changed = true;
    while changed {
        changed = false;
        for (&fname, &func) in helpers_by_name {
            if reaches_suspend.contains(fname) {
                continue;
            }
            let calls_susp = func.blocks.iter().flat_map(|b| &b.operations).any(|op| match op {
                Op::Call { name, .. } | Op::CallUnit { name, .. } => {
                    reaches_suspend.contains(name.as_str())
                }
                _ => false,
            });
            if calls_susp {
                reaches_suspend.insert(fname);
                changed = true;
            }
        }
    }
    let _ = entry_fn;
    reaches_suspend
}

fn function_has_cfg_cycle(func: &Function) -> bool {
    let n = func.blocks.len();
    if n == 0 {
        return false;
    }
    let mut color = vec![0u8; n];
    fn dfs(func: &Function, u: usize, color: &mut [u8]) -> bool {
        color[u] = 1;
        let mut succs = [0usize; 3];
        let mut count = match &func.blocks[u].exit {
            Some(Exit::Jump(t)) => {
                succs[0] = t.0;
                1
            }
            Some(Exit::Branch { yes, no, .. }) => {
                succs[0] = yes.0;
                succs[1] = no.0;
                2
            }
            _ => 0,
        };
        if let Some(ft) = func.blocks[u].fault_target {
            succs[count] = ft.0;
            count += 1;
        }
        for &v in &succs[..count] {
            if v < func.blocks.len() {
                if color[v] == 1 {
                    return true;
                }
                if color[v] == 0 && dfs(func, v, color) {
                    return true;
                }
            }
        }
        color[u] = 2;
        false
    }
    for i in 0..n {
        if color[i] == 0 && dfs(func, i, &mut color) {
            return true;
        }
    }
    false
}

fn compute_needs_stackless_sub_fn<'a>(
    helpers_by_name: &HashMap<&'a str, &'a Function>,
    reaches_suspend: &HashSet<&'a str>,
) -> HashSet<&'a str> {
    let mut needs: HashSet<&'a str> = reaches_suspend.clone();
    let mut callees_of: HashMap<&'a str, Vec<&'a str>> =
        HashMap::with_capacity(helpers_by_name.len());

    for (&fname, &func) in helpers_by_name {
        if function_has_cfg_cycle(func) && collect_stackless_callees(func).is_some() {
            needs.insert(fname);
        }
        let mut edges = Vec::new();
        for blk in &func.blocks {
            for op in &blk.operations {
                if let Op::Call { name, .. } | Op::CallUnit { name, .. } = op {
                    if let Some((&canon, _)) = helpers_by_name.get_key_value(name.as_str()) {
                        edges.push(canon);
                    }
                }
            }
        }
        edges.sort_unstable();
        edges.dedup();
        callees_of.insert(fname, edges);
    }

    // Detect any function that can reach a call-graph cycle (`A ->+ A`), and promote it if eligible.
    for (&fname, &func) in helpers_by_name {
        if needs.contains(fname) || collect_stackless_callees(func).is_none() {
            continue;
        }
        let mut visited: HashSet<&'a str> = HashSet::new();
        let mut stack: Vec<&'a str> = callees_of.get(fname).cloned().unwrap_or_default();
        let mut on_cycle = false;
        while let Some(cur) = stack.pop() {
            if cur == fname {
                on_cycle = true;
                break;
            }
            if visited.insert(cur) {
                if let Some(sub) = callees_of.get(cur) {
                    stack.extend(sub.iter().copied());
                }
            }
        }
        if on_cycle {
            needs.insert(fname);
        }
    }

    // Upward closure: any eligible caller of a `needs` sub-function must also be stackless
    // so multi-frame `OpSiteKind::SubCall` yields unwind all the way to the root frame cleanly.
    let mut changed = true;
    while changed {
        changed = false;
        for (&fname, &func) in helpers_by_name {
            if needs.contains(fname) || collect_stackless_callees(func).is_none() {
                continue;
            }
            if callees_of
                .get(fname)
                .is_some_and(|es| es.iter().any(|c| needs.contains(c)))
            {
                needs.insert(fname);
                changed = true;
            }
        }
    }
    needs
}

fn extract_spawn_variant_targets(
    seg_fn: &Function,
    variants: &[(String, Option<ValueShape>)],
    helpers_by_name: &HashMap<&str, &Function>,
) -> Vec<Option<String>> {
    let mut out = vec![None; variants.len()];
    if seg_fn.blocks.is_empty() {
        return out;
    }
    let p0 = seg_fn.parameters[0];
    let mut p0_aliases: HashSet<Reg> = HashSet::from([p0]);
    let mut invoke_name_opt: Option<&str> = None;
    for op in &seg_fn.blocks[0].operations {
        match op {
            Op::Clone { dest, source } if p0_aliases.contains(source) => {
                p0_aliases.insert(*dest);
            }
            Op::CallUnit { name, args } | Op::Call { name, args, .. }
                if args.len() == 1
                    && p0_aliases.contains(&args[0])
                    && helpers_by_name.contains_key(name.as_str()) =>
            {
                invoke_name_opt = Some(name.as_str());
                break;
            }
            _ => {}
        }
    }
    let (invoke_name, invoke_fn) = match invoke_name_opt
        .and_then(|n| helpers_by_name.get(n).map(|&f| (n, f)))
    {
        Some(pair) if pair.1.parameters.len() == 1 => pair,
        _ => (seg_fn.name.as_str(), seg_fn),
    };
    let inv_p0 = invoke_fn.parameters[0];
    let mut inv_aliases: HashSet<Reg> = HashSet::from([inv_p0]);
    for blk in &invoke_fn.blocks {
        for op in &blk.operations {
            if let Op::Clone { dest, source } = op {
                if inv_aliases.contains(source) {
                    inv_aliases.insert(*dest);
                }
            }
        }
    }

    for blk in &invoke_fn.blocks {
        let Some(Exit::Branch { condition, yes, .. }) = &blk.exit else {
            continue;
        };
        let Some(tag) = blk.operations.iter().find_map(|op| match op {
            Op::Test {
                dest,
                source,
                variant: SumVariant::Named(t),
            } if *dest == *condition && inv_aliases.contains(source) => Some(*t as usize),
            _ => None,
        }) else {
            continue;
        };
        if tag >= variants.len() || yes.0 >= invoke_fn.blocks.len() {
            continue;
        }
        let arm_blk = &invoke_fn.blocks[yes.0];
        let arm_ret_ok = match &arm_blk.exit {
            Some(Exit::ReturnUnit | Exit::Return(_)) => true,
            Some(Exit::Jump(j)) if j.0 < invoke_fn.blocks.len() => {
                let jblk = &invoke_fn.blocks[j.0];
                jblk.operations.is_empty()
                    && matches!(jblk.exit, Some(Exit::ReturnUnit | Exit::Return(_)))
            }
            _ => false,
        };
        if !arm_ret_ok {
            continue;
        }
        let mut extracted_env: Option<Reg> = None;
        let mut field_of_reg: HashMap<Reg, usize> = HashMap::new();
        let mut call_found: Option<(&str, &[Reg])> = None;
        let mut arm_clean = true;

        for op in &arm_blk.operations {
            match op {
                Op::Extract {
                    dest,
                    source,
                    variant: SumVariant::Named(t),
                } if inv_aliases.contains(source) && (*t as usize) == tag => {
                    extracted_env = Some(*dest);
                }
                Op::Field {
                    dest,
                    source,
                    index,
                } if Some(*source) == extracted_env => {
                    field_of_reg.insert(*dest, *index);
                }
                Op::Clone { dest, source } => {
                    if Some(*source) == extracted_env {
                        extracted_env = Some(*dest);
                    } else if let Some(&fidx) = field_of_reg.get(source) {
                        field_of_reg.insert(*dest, fidx);
                    } else {
                        arm_clean = false;
                        break;
                    }
                }
                Op::CallUnit { name, args } | Op::Call { name, args, .. } => {
                    if name == "assert" || name == invoke_name || call_found.is_some() {
                        arm_clean = false;
                        break;
                    }
                    call_found = Some((name.as_str(), args.as_slice()));
                }
                Op::Const { .. } => {}
                _ => {
                    arm_clean = false;
                    break;
                }
            }
        }
        if !arm_clean {
            continue;
        }
        let Some((target_name, call_args)) = call_found else {
            continue;
        };
        let Some(&target_fn) = helpers_by_name.get(target_name) else {
            continue;
        };
        if !target_fn.captures.is_empty()
            || target_fn.parameters.len() != call_args.len()
            || !target_fn
                .signature
                .parameters
                .iter()
                .all(is_supported_stackless_shape)
        {
            continue;
        }
        match &variants[tag].1 {
            None => {
                if !call_args.is_empty() {
                    continue;
                }
            }
            Some(ValueShape::Struct { fields, .. }) => {
                if fields.len() != call_args.len() {
                    continue;
                }
                let order_ok = call_args
                    .iter()
                    .enumerate()
                    .all(|(i, r)| field_of_reg.get(r) == Some(&i))
                    && fields
                        .iter()
                        .zip(&target_fn.signature.parameters)
                        .all(|((_, fs), ps)| fs == ps);
                if !order_ok {
                    continue;
                }
            }
            Some(_) => continue,
        }
        out[tag] = Some(target_name.to_owned());
    }
    out
}

/// Validates that `func`'s registers, instructions, and calls can all execute natively
/// inside `compile_stackless_fn`, returning all user helper callees (both suspending and
/// non-suspending).
fn collect_stackless_callees(func: &Function) -> Option<Vec<String>> {
    if !func.captures.is_empty() || func.blocks.is_empty() {
        return None;
    }
    for s in &func.kinds {
        ShapeLayout::of(s)?;
    }
    let mut callees = Vec::new();
    for blk in &func.blocks {
        super::check_block(func, blk, &mut callees)?;
    }
    callees.sort_unstable();
    callees.dedup();
    Some(callees)
}

fn can_inline_suspending_callee<'a>(
    cname: &str,
    helpers: &HashMap<&'a str, &'a Function>,
    reaches_suspend: &HashSet<&'a str>,
) -> bool {
    let Some((&canon_name, &callee)) = helpers.get_key_value(cname) else {
        return false;
    };
    if callee.blocks.len() > 96 {
        return false;
    }
    // Do not inline a function that lies on a suspending recursion cycle; keep it as a
    // Multi-Frame Stackless sub-function instead!
    let mut visited: HashSet<&'a str> = HashSet::new();
    let mut stack = vec![canon_name];
    while let Some(cur) = stack.pop() {
        if let Some(&f) = helpers.get(cur) {
            for blk in &f.blocks {
                for op in &blk.operations {
                    if let Op::Call { name, .. } | Op::CallUnit { name, .. } = op {
                        if name == canon_name {
                            return false;
                        }
                        if let Some((&sub_canon, _)) = helpers.get_key_value(name.as_str()) {
                            if reaches_suspend.contains(sub_canon) && visited.insert(sub_canon) {
                                stack.push(sub_canon);
                            }
                        }
                    }
                }
            }
        }
    }
    true
}

/// Opportunistically flattens thin spawn wrappers and small non-recursive suspending helpers
/// so common shallow actors (`echo_loop`, `player_loop`, `gen_server` loop) run at depth 1
/// (`0` continuation frame headers), while leaving deep, large, or recursive suspending calls
/// intact as Multi-Frame Stackless sub-calls (zero compile failure!).
fn eliminate_dead_phis(functions: &mut [Function]) -> usize {
    let mut removed_total = 0usize;
    for f in functions.iter_mut() {
        let n_regs = f.kinds.len();
        if n_regs == 0 {
            continue;
        }
        loop {
            let mut used = vec![false; n_regs];
            for blk in &f.blocks {
                if let Some(exit) = &blk.exit {
                    match exit {
                        Exit::Return(r) | Exit::Branch { condition: r, .. } => {
                            if r.0 < n_regs {
                                used[r.0] = true;
                            }
                        }
                        Exit::ReturnCaptured { reply, values } => {
                            if let Some(r) = reply {
                                if r.0 < n_regs {
                                    used[r.0] = true;
                                }
                            }
                            for r in values {
                                if r.0 < n_regs {
                                    used[r.0] = true;
                                }
                            }
                        }
                        Exit::ReturnUnit | Exit::Jump(_) | Exit::Trap => {}
                    }
                }
                for op in &blk.operations {
                    if let Op::Phi { dest, sources } = op {
                        for &(_, src) in sources {
                            if src != *dest && src.0 < n_regs {
                                used[src.0] = true;
                            }
                        }
                    } else {
                        for u in celc_mir::nested::operand_iter(op) {
                            if u.0 < n_regs {
                                used[u.0] = true;
                            }
                        }
                    }
                }
            }
            let mut changed = false;
            for (bi, blk) in f.blocks.iter_mut().enumerate() {
                let has_dead = blk.operations.iter().any(|op| {
                    matches!(op, Op::Phi { dest, .. } if dest.0 < n_regs && !used[dest.0])
                });
                if !has_dead {
                    continue;
                }
                let old_len = blk.operations.len();
                let sync_locs = bi < f.locations.len() && f.locations[bi].len() == old_len;
                let mut new_ops = Vec::with_capacity(old_len);
                let mut new_locs = Vec::with_capacity(if sync_locs { old_len } else { 0 });
                for (oi, op) in blk.operations.drain(..).enumerate() {
                    let drop_phi = matches!(&op, Op::Phi { dest, .. } if dest.0 < n_regs && !used[dest.0]);
                    if drop_phi {
                        changed = true;
                        removed_total += 1;
                    } else {
                        new_ops.push(op);
                        if sync_locs {
                            new_locs.push(f.locations[bi][oi]);
                        }
                    }
                }
                blk.operations = new_ops;
                if sync_locs {
                    f.locations[bi] = new_locs;
                }
            }
            if !changed {
                break;
            }
        }
    }
    removed_total
}

fn build_opportunistic_inlined_mir<'a>(
    new_name: &str,
    target_fn: &'a Function,
    keep_result: bool,
    helpers_by_name: &HashMap<&'a str, &'a Function>,
    reaches_suspend: &HashSet<&'a str>,
) -> Function {
    let mut work = target_fn.clone();
    work.name = new_name.to_owned();
    if !keep_result {
        work.signature.result = None;
        for blk in &mut work.blocks {
            if matches!(blk.exit, Some(Exit::Return(_))) {
                blk.exit = Some(Exit::ReturnUnit);
            }
        }
    }

    // 1. If `work` is a single-block thin wrapper forwarding to a single non-self-recursive
    //    helper function, inline that direct body when compact.
    if !keep_result && work.blocks.len() == 1 {
        let call_indices: Vec<usize> = work.blocks[0]
            .operations
            .iter()
            .enumerate()
            .filter_map(|(oi, op)| match op {
                Op::Call { name, .. } | Op::CallUnit { name, .. }
                    if helpers_by_name.contains_key(name.as_str()) =>
                {
                    Some(oi)
                }
                _ => None,
            })
            .collect();
        if call_indices.len() == 1 {
            let oi = call_indices[0];
            let cname = match &work.blocks[0].operations[oi] {
                Op::Call { name, .. } | Op::CallUnit { name, .. } => name.clone(),
                _ => unreachable!(),
            };
            if let Some(&callee) = helpers_by_name.get(cname.as_str()) {
                let self_rec = callee.blocks.iter().flat_map(|b| &b.operations).any(|op| {
                    matches!(op, Op::Call { name, .. } | Op::CallUnit { name, .. } if name == &callee.name)
                });
                if !self_rec && callee.blocks.len() <= 192 {
                    let _ = inline_call_at(&mut work, 0, oi, callee);
                }
            }
        }
    }

    // 2. Opportunistically inline small non-recursive suspending callees AND loop-hot pure
    //    state-transition helpers (`<= 16` blocks, `<= 128` ops inside CFG loops; `<= 4` blocks,
    //    `<= 24` ops for cold non-loop setup so one-time init never bloats resume prologues)
    //    up to a 192-block budget!
    let block_in_cfg_cycle = |f: &Function, target_bi: usize| -> bool {
        let n = f.blocks.len();
        if target_bi >= n {
            return false;
        }
        let mut seen = vec![false; n];
        let mut q = std::collections::VecDeque::new();
        let push_succs = |bi: usize, seen: &mut [bool], q: &mut std::collections::VecDeque<usize>| {
            match &f.blocks[bi].exit {
                Some(Exit::Jump(to)) if to.0 < n && !seen[to.0] => {
                    seen[to.0] = true;
                    q.push_back(to.0);
                }
                Some(Exit::Branch { yes, no, .. }) => {
                    if yes.0 < n && !seen[yes.0] {
                        seen[yes.0] = true;
                        q.push_back(yes.0);
                    }
                    if no.0 < n && !seen[no.0] {
                        seen[no.0] = true;
                        q.push_back(no.0);
                    }
                }
                _ => {}
            }
            if let Some(ft) = f.blocks[bi].fault_target {
                if ft.0 < n && !seen[ft.0] {
                    seen[ft.0] = true;
                    q.push_back(ft.0);
                }
            }
        };
        push_succs(target_bi, &mut seen, &mut q);
        while let Some(cur) = q.pop_front() {
            if cur == target_bi {
                return true;
            }
            push_succs(cur, &mut seen, &mut q);
        }
        false
    };
    let can_inline_pure_helper = |cname: &str, in_loop: bool| -> bool {
        let Some((&canon_name, &callee)) = helpers_by_name.get_key_value(cname) else {
            return false;
        };
        let (max_blks, max_ops) = if in_loop { (16usize, 128usize) } else { (4usize, 24usize) };
        if callee.blocks.len() > max_blks {
            return false;
        }
        let op_count: usize = callee.blocks.iter().map(|b| b.operations.len()).sum();
        if op_count > max_ops {
            return false;
        }
        if collect_stackless_callees(callee).is_none() {
            return false;
        }
        let mut visited: HashSet<&'a str> = HashSet::new();
        let mut stack = vec![canon_name];
        while let Some(cur) = stack.pop() {
            if let Some(&f) = helpers_by_name.get(cur) {
                for blk in &f.blocks {
                    for op in &blk.operations {
                        if let Op::Call { name, .. } | Op::CallUnit { name, .. } = op {
                            if name == canon_name {
                                return false;
                            }
                            if let Some((&sub_canon, _)) = helpers_by_name.get_key_value(name.as_str()) {
                                if visited.insert(sub_canon) {
                                    stack.push(sub_canon);
                                }
                            }
                        }
                    }
                }
            }
        }
        true
    };

    const FAST_INLINE_STEPS: usize = 32;
    const FAST_INLINE_MAX_BLOCKS: usize = 192;
    let mut steps = 0usize;
    while steps < FAST_INLINE_STEPS {
        let mut next_site: Option<(usize, usize, String)> = None;
        'outer: for (bi, blk) in work.blocks.iter().enumerate() {
            for (oi, op) in blk.operations.iter().enumerate() {
                if let Op::Call { name, .. } | Op::CallUnit { name, .. } = op {
                    if print_builtin_kind(name).is_some()
                        || classify_heap_intrinsic(name).is_some()
                        || codecs::operation(name).is_some()
                        || host_call::recognizes(name)
                    {
                        continue;
                    }
                    let eligible = if reaches_suspend.contains(name.as_str()) {
                        can_inline_suspending_callee(name.as_str(), helpers_by_name, reaches_suspend)
                    } else {
                        can_inline_pure_helper(name.as_str(), block_in_cfg_cycle(&work, bi))
                    };
                    if eligible {
                        let callee = helpers_by_name[name.as_str()];
                        if work.blocks.len() + callee.blocks.len() <= FAST_INLINE_MAX_BLOCKS {
                            next_site = Some((bi, oi, name.clone()));
                            break 'outer;
                        }
                    }
                }
            }
        }
        let Some((bi, oi, cname)) = next_site else {
            break;
        };
        let callee = helpers_by_name[cname.as_str()];
        if inline_call_at(&mut work, bi, oi, callee).is_none() {
            break;
        }
        steps += 1;
    }

    for _ in 0..16 {
        let dp = eliminate_dead_phis(std::slice::from_mut(&mut work));
        let s1 = celc_mir::clone_elision::elide_redundant_clones(std::slice::from_mut(&mut work));
        let s2 = celc_mir::clone_elision::elide_readonly_borrow_clones(std::slice::from_mut(&mut work));
        if dp == 0 && s1.total() == 0 && s2.total() == 0 {
            break;
        }
    }
    work
}

fn remap_op_regs_and_blocks(op: &Op, reg_off: usize, blk_off: usize) -> Op {
    let r = |reg: Reg| Reg(reg.0 + reg_off);
    match op {
        Op::Const { dest, value } => Op::Const {
            dest: r(*dest),
            value: value.clone(),
        },
        Op::Array { dest, elements } => Op::Array {
            dest: r(*dest),
            elements: elements.iter().map(|x| r(*x)).collect(),
        },
        Op::Index {
            dest,
            source,
            index,
        } => Op::Index {
            dest: r(*dest),
            source: r(*source),
            index: r(*index),
        },
        Op::WithIndex {
            dest,
            source,
            index,
            value,
        } => Op::WithIndex {
            dest: r(*dest),
            source: r(*source),
            index: r(*index),
            value: r(*value),
        },
        Op::Slice {
            dest,
            source,
            start,
            end,
        } => Op::Slice {
            dest: r(*dest),
            source: r(*source),
            start: r(*start),
            end: r(*end),
        },
        Op::Len { dest, source } => Op::Len {
            dest: r(*dest),
            source: r(*source),
        },
        Op::TextConcat { dest, left, right } => Op::TextConcat {
            dest: r(*dest),
            left: r(*left),
            right: r(*right),
        },
        Op::TextClone { dest, source } => Op::TextClone {
            dest: r(*dest),
            source: r(*source),
        },
        Op::TextSplice {
            dest,
            source,
            start,
            end,
            replacement,
        } => Op::TextSplice {
            dest: r(*dest),
            source: r(*source),
            start: r(*start),
            end: r(*end),
            replacement: r(*replacement),
        },
        Op::TextTruncate {
            dest,
            source,
            length,
        } => Op::TextTruncate {
            dest: r(*dest),
            source: r(*source),
            length: r(*length),
        },
        Op::TextQuery {
            dest,
            source,
            needle,
            query,
        } => Op::TextQuery {
            dest: r(*dest),
            source: r(*source),
            needle: r(*needle),
            query: *query,
        },
        Op::Clone { dest, source } => Op::Clone {
            dest: r(*dest),
            source: r(*source),
        },
        Op::MapNew { dest } => Op::MapNew { dest: r(*dest) },
        Op::MapPut {
            dest,
            source,
            key,
            value,
        } => Op::MapPut {
            dest: r(*dest),
            source: r(*source),
            key: r(*key),
            value: r(*value),
        },
        Op::MapGet { dest, source, key } => Op::MapGet {
            dest: r(*dest),
            source: r(*source),
            key: r(*key),
        },
        Op::MapRemove {
            dest,
            updated,
            source,
            key,
        } => Op::MapRemove {
            dest: r(*dest),
            updated: r(*updated),
            source: r(*source),
            key: r(*key),
        },
        Op::BinaryNew { dest } => Op::BinaryNew { dest: r(*dest) },
        Op::BinaryPush {
            dest,
            source,
            value,
        } => Op::BinaryPush {
            dest: r(*dest),
            source: r(*source),
            value: r(*value),
        },
        Op::BinaryConcat { dest, left, right } => Op::BinaryConcat {
            dest: r(*dest),
            left: r(*left),
            right: r(*right),
        },
        Op::VecNew { dest, capacity } => Op::VecNew {
            dest: r(*dest),
            capacity: r(*capacity),
        },
        Op::VecFrom { dest, source } => Op::VecFrom {
            dest: r(*dest),
            source: r(*source),
        },
        Op::VecPush {
            dest,
            source,
            value,
        } => Op::VecPush {
            dest: r(*dest),
            source: r(*source),
            value: r(*value),
        },
        Op::VecInsert {
            dest,
            source,
            index,
            value,
        } => Op::VecInsert {
            dest: r(*dest),
            source: r(*source),
            index: r(*index),
            value: r(*value),
        },
        Op::VecReserve {
            dest,
            source,
            additional,
        } => Op::VecReserve {
            dest: r(*dest),
            source: r(*source),
            additional: r(*additional),
        },
        Op::VecClear { dest, source } => Op::VecClear {
            dest: r(*dest),
            source: r(*source),
        },
        Op::VecClone { dest, source } => Op::VecClone {
            dest: r(*dest),
            source: r(*source),
        },
        Op::VecExtend {
            dest,
            source,
            other,
        } => Op::VecExtend {
            dest: r(*dest),
            source: r(*source),
            other: r(*other),
        },
        Op::VecTruncate {
            dest,
            source,
            length,
        } => Op::VecTruncate {
            dest: r(*dest),
            source: r(*source),
            length: r(*length),
        },
        Op::VecReverse { dest, source } => Op::VecReverse {
            dest: r(*dest),
            source: r(*source),
        },
        Op::VecSwap {
            dest,
            source,
            left,
            right,
        } => Op::VecSwap {
            dest: r(*dest),
            source: r(*source),
            left: r(*left),
            right: r(*right),
        },
        Op::VecPop {
            dest,
            updated,
            source,
        } => Op::VecPop {
            dest: r(*dest),
            updated: r(*updated),
            source: r(*source),
        },
        Op::VecRemove {
            dest,
            updated,
            source,
            index,
        } => Op::VecRemove {
            dest: r(*dest),
            updated: r(*updated),
            source: r(*source),
            index: r(*index),
        },
        Op::Capacity { dest, source } => Op::Capacity {
            dest: r(*dest),
            source: r(*source),
        },
        Op::Record { dest, fields } => Op::Record {
            dest: r(*dest),
            fields: fields.iter().map(|x| r(*x)).collect(),
        },
        Op::Field {
            dest,
            source,
            index,
        } => Op::Field {
            dest: r(*dest),
            source: r(*source),
            index: *index,
        },
        Op::WithField {
            dest,
            source,
            index,
            value,
        } => Op::WithField {
            dest: r(*dest),
            source: r(*source),
            index: *index,
            value: r(*value),
        },
        Op::Make {
            dest,
            variant,
            payload,
        } => Op::Make {
            dest: r(*dest),
            variant: *variant,
            payload: payload.map(r),
        },
        Op::Test {
            dest,
            source,
            variant,
        } => Op::Test {
            dest: r(*dest),
            source: r(*source),
            variant: *variant,
        },
        Op::Extract {
            dest,
            source,
            variant,
        } => Op::Extract {
            dest: r(*dest),
            source: r(*source),
            variant: *variant,
        },
        Op::Equal { dest, left, right } => Op::Equal {
            dest: r(*dest),
            left: r(*left),
            right: r(*right),
        },
        Op::Binary {
            dest,
            op,
            left,
            right,
        } => Op::Binary {
            dest: r(*dest),
            op: *op,
            left: r(*left),
            right: r(*right),
        },
        Op::Unary { dest, op, value } => Op::Unary {
            dest: r(*dest),
            op: *op,
            value: r(*value),
        },
        Op::Call { dest, name, args } => Op::Call {
            dest: r(*dest),
            name: name.clone(),
            args: args.iter().map(|x| r(*x)).collect(),
        },
        Op::CallUnit { name, args } => Op::CallUnit {
            name: name.clone(),
            args: args.iter().map(|x| r(*x)).collect(),
        },
        Op::Phi { dest, sources } => Op::Phi {
            dest: r(*dest),
            sources: sources
                .iter()
                .map(|(b, s)| (MirBlock(b.0 + blk_off), r(*s)))
                .collect(),
        },
    }
}

fn inline_call_at(
    caller: &mut Function,
    b_idx: usize,
    op_idx: usize,
    callee: &Function,
) -> Option<()> {
    if !callee.captures.is_empty()
        || callee.blocks.is_empty()
        || callee.blocks[0]
            .operations
            .iter()
            .any(|op| matches!(op, Op::Phi { .. }))
    {
        return None;
    }
    let (call_dest, call_args) = match &caller.blocks[b_idx].operations[op_idx] {
        Op::Call { dest, args, .. } => (Some(*dest), args.clone()),
        Op::CallUnit { args, .. } => (None, args.clone()),
        _ => return None,
    };
    if call_args.len() != callee.parameters.len() {
        return None;
    }
    let orig_ft = caller.blocks[b_idx].fault_target;
    if let Some(ft) = orig_ft {
        let mut post_defs: HashSet<Reg> = HashSet::new();
        if let Some(d) = call_dest {
            post_defs.insert(d);
        }
        for pop in &caller.blocks[b_idx].operations[op_idx + 1..] {
            for d in celc_mir::nested::defined_register_iter(pop) {
                post_defs.insert(d);
            }
        }
        if !post_defs.is_empty() {
            for fop in &caller.blocks[ft.0].operations {
                if let Op::Phi { sources, .. } = fop {
                    for &(pred, sr) in sources {
                        if pred.0 == b_idx && post_defs.contains(&sr) {
                            return None;
                        }
                    }
                }
            }
        }
    }

    let reg_off = caller.kinds.len();
    caller.kinds.extend(callee.kinds.iter().cloned());
    for (sym, tbl) in &callee.const_tables {
        if !caller.const_tables.iter().any(|(s, _)| s == sym) {
            caller.const_tables.push((sym.clone(), Arc::clone(tbl)));
        }
    }

    while caller.locations.len() < caller.blocks.len() {
        caller.locations.push(Vec::new());
    }
    let mut post_ops = caller.blocks[b_idx].operations.split_off(op_idx + 1);
    let _removed_call = caller.blocks[b_idx].operations.pop();
    let post_locs = if caller.locations[b_idx].len() > op_idx + 1 {
        let tail = caller.locations[b_idx].split_off(op_idx + 1);
        let _ = caller.locations[b_idx].pop();
        tail
    } else {
        caller.locations[b_idx].truncate(op_idx);
        vec![None; post_ops.len()]
    };
    let orig_exit = caller.blocks[b_idx].exit.take();

    let after_blk_idx = caller.blocks.len();
    for existing in &mut caller.blocks {
        for op in &mut existing.operations {
            if let Op::Phi { sources, .. } = op {
                for (pred, _) in sources {
                    if pred.0 == b_idx {
                        *pred = MirBlock(after_blk_idx);
                    }
                }
            }
        }
    }

    for (&c_param, &arg_reg) in callee.parameters.iter().zip(call_args.iter()) {
        caller.blocks[b_idx].operations.push(Op::Clone {
            dest: Reg(reg_off + c_param.0),
            source: arg_reg,
        });
        caller.locations[b_idx].push(None);
    }

    caller.blocks.push(BasicBlock {
        operations: Vec::new(),
        exit: orig_exit,
        fault_target: orig_ft,
    });
    caller.locations.push(Vec::new());

    let callee_blk_off = caller.blocks.len();
    caller.blocks[b_idx].exit = Some(Exit::Jump(MirBlock(callee_blk_off)));

    let mut return_sources: Vec<(MirBlock, Reg)> = Vec::new();
    let mut unit_returns = 0usize;
    for (ci, cblk) in callee.blocks.iter().enumerate() {
        let mapped_idx = callee_blk_off + ci;
        let mapped_ops: Vec<Op> = cblk
            .operations
            .iter()
            .map(|op| remap_op_regs_and_blocks(op, reg_off, callee_blk_off))
            .collect();
        let mapped_locs = callee
            .locations
            .get(ci)
            .cloned()
            .unwrap_or_else(|| vec![None; mapped_ops.len()]);
        let mapped_exit = match &cblk.exit {
            Some(Exit::Jump(t)) => Some(Exit::Jump(MirBlock(t.0 + callee_blk_off))),
            Some(Exit::Branch {
                condition,
                yes,
                no,
            }) => Some(Exit::Branch {
                condition: Reg(condition.0 + reg_off),
                yes: MirBlock(yes.0 + callee_blk_off),
                no: MirBlock(no.0 + callee_blk_off),
            }),
            Some(Exit::Return(ret_r)) => {
                return_sources.push((MirBlock(mapped_idx), Reg(ret_r.0 + reg_off)));
                Some(Exit::Jump(MirBlock(after_blk_idx)))
            }
            Some(Exit::ReturnUnit) => {
                unit_returns += 1;
                Some(Exit::Jump(MirBlock(after_blk_off_target(after_blk_idx))))
            }
            Some(Exit::Trap) => Some(Exit::Trap),
            Some(Exit::ReturnCaptured { .. }) => return None,
            None => None,
        };
        let mapped_ft = match cblk.fault_target {
            Some(c_ft) => Some(MirBlock(c_ft.0 + callee_blk_off)),
            None => orig_ft,
        };
        caller.blocks.push(BasicBlock {
            operations: mapped_ops,
            exit: mapped_exit,
            fault_target: mapped_ft,
        });
        caller.locations.push(mapped_locs);
    }
    if let Some(ft) = orig_ft {
        let mut extra_ft_preds = vec![MirBlock(b_idx)];
        for ci in 0..callee.blocks.len() {
            let mi = callee_blk_off + ci;
            if caller.blocks[mi].fault_target == Some(ft) {
                extra_ft_preds.push(MirBlock(mi));
            }
        }
        for fop in &mut caller.blocks[ft.0].operations {
            if let Op::Phi { sources, .. } = fop {
                if let Some(&(_, sr)) = sources.iter().find(|&&(p, _)| p.0 == after_blk_idx) {
                    for &ep in &extra_ft_preds {
                        if !sources.iter().any(|&(p, _)| p == ep) {
                            sources.push((ep, sr));
                        }
                    }
                }
            }
        }
    }

    let mut final_after_ops = Vec::with_capacity(post_ops.len() + 1);
    let mut final_after_locs = Vec::with_capacity(post_locs.len() + 1);
    if return_sources.is_empty() && unit_returns == 0 {
        post_ops.clear();
        caller.blocks[after_blk_idx].exit = Some(Exit::Trap);
    } else if let Some(dest) = call_dest {
        if return_sources.is_empty() {
            return None;
        }
        if return_sources.len() == 1 {
            final_after_ops.push(Op::Clone {
                dest,
                source: return_sources[0].1,
            });
            final_after_locs.push(None);
        } else {
            final_after_ops.push(Op::Phi {
                dest,
                sources: return_sources,
            });
            final_after_locs.push(None);
        }
    }
    final_after_ops.append(&mut post_ops);
    final_after_locs.extend(post_locs.into_iter().take(final_after_ops.len()));
    caller.blocks[after_blk_idx].operations = final_after_ops;
    caller.locations[after_blk_idx] = final_after_locs;
    Some(())
}

#[inline]
fn after_blk_off_target(idx: usize) -> usize {
    idx
}

struct PureScalarConst {
    words: [u64; 2],
    len: u8,
}

fn try_encode_pure_const(shape: &ValueShape, val: &Value) -> Option<PureScalarConst> {
    match (shape, val) {
        (ValueShape::I64, Value::I64(v)) => Some(PureScalarConst {
            words: [*v as u64, 0],
            len: 1,
        }),
        (ValueShape::U64, Value::U64(v)) => Some(PureScalarConst {
            words: [*v, 0],
            len: 1,
        }),
        (ValueShape::Narrow(k), Value::I64(v)) if k.signed() && k.contains(i128::from(*v)) => {
            Some(PureScalarConst {
                words: [*v as u64, 0],
                len: 1,
            })
        }
        (ValueShape::Narrow(k), Value::U64(v)) if !k.signed() && k.contains(i128::from(*v)) => {
            Some(PureScalarConst {
                words: [*v, 0],
                len: 1,
            })
        }
        (ValueShape::Bool, Value::Bool(b)) => Some(PureScalarConst {
            words: [u64::from(*b), 0],
            len: 1,
        }),
        (ValueShape::Char, Value::Char(c)) => Some(PureScalarConst {
            words: [u64::from(*c as u32), 0],
            len: 1,
        }),
        (ValueShape::Atom, Value::Atom(a)) => Some(PureScalarConst {
            words: [a.raw(), 0],
            len: 1,
        }),
        (ValueShape::Float(FloatKind::F32), Value::Float(FloatValue::F32(bits))) => {
            Some(PureScalarConst {
                words: [u64::from(*bits), 0],
                len: 1,
            })
        }
        (ValueShape::Float(FloatKind::F64), Value::Float(FloatValue::F64(bits))) => {
            Some(PureScalarConst {
                words: [*bits, 0],
                len: 1,
            })
        }
        (ValueShape::Wide(WideInt::I128), Value::Wide(WideValue::I128(v))) => {
            let bits = *v as u128;
            Some(PureScalarConst {
                words: [bits as u64, (bits >> 64) as u64],
                len: 2,
            })
        }
        (ValueShape::Wide(WideInt::U128), Value::Wide(WideValue::U128(v))) => {
            Some(PureScalarConst {
                words: [*v as u64, (*v >> 64) as u64],
                len: 2,
            })
        }
        _ => None,
    }
}

struct LivenessResult {
    live_after_phis: Vec<Vec<Reg>>,
    live_after_op: Vec<Vec<Vec<Reg>>>,
}

fn compute_exact_liveness(func: &Function) -> LivenessResult {
    let nb = func.blocks.len();
    let nr = func.kinds.len();
    let mut phi_defs: Vec<Vec<bool>> = vec![vec![false; nr]; nb];
    let mut succs: Vec<Vec<usize>> = vec![Vec::new(); nb];

    for (bi, blk) in func.blocks.iter().enumerate() {
        for op in &blk.operations {
            if let Op::Phi { dest, .. } = op {
                phi_defs[bi][dest.0] = true;
            }
        }
        match &blk.exit {
            Some(Exit::Jump(t)) => succs[bi].push(t.0),
            Some(Exit::Branch { yes, no, .. }) => {
                succs[bi].push(yes.0);
                if no.0 != yes.0 {
                    succs[bi].push(no.0);
                }
            }
            _ => {}
        }
        if let Some(ft) = blk.fault_target {
            if !succs[bi].contains(&ft.0) {
                succs[bi].push(ft.0);
            }
        }
    }

    let mut live_after_phis_bits: Vec<Vec<bool>> = vec![vec![false; nr]; nb];
    let mut changed = true;
    while changed {
        changed = false;
        for bi in (0..nb).rev() {
            let blk = &func.blocks[bi];
            let mut live = vec![false; nr];
            for &si in &succs[bi] {
                for r in 0..nr {
                    if live_after_phis_bits[si][r] && !phi_defs[si][r] {
                        live[r] = true;
                    }
                }
                for op in &func.blocks[si].operations {
                    if let Op::Phi { dest, sources } = op {
                        if live_after_phis_bits[si][dest.0] {
                            for &(pred, src) in sources {
                                if pred.0 == bi {
                                    live[src.0] = true;
                                }
                            }
                        }
                    }
                }
            }
            match &blk.exit {
                Some(Exit::Return(r) | Exit::Branch { condition: r, .. }) => {
                    live[r.0] = true;
                }
                Some(Exit::ReturnCaptured { reply, values }) => {
                    for r in reply.iter().chain(values) {
                        live[r.0] = true;
                    }
                }
                _ => {}
            }
            for op in blk.operations.iter().rev() {
                if matches!(op, Op::Phi { .. }) {
                    continue;
                }
                for d in celc_mir::nested::defined_register_iter(op) {
                    live[d.0] = false;
                }
                for u in celc_mir::nested::operand_iter(op) {
                    live[u.0] = true;
                }
            }
            for r in 0..nr {
                if live[r] && !live_after_phis_bits[bi][r] {
                    live_after_phis_bits[bi][r] = true;
                    changed = true;
                }
            }
        }
    }

    let to_reg_vec = |bits: &[bool]| -> Vec<Reg> {
        bits.iter()
            .enumerate()
            .filter_map(|(i, &b)| b.then_some(Reg(i)))
            .collect()
    };

    let mut live_after_phis = Vec::with_capacity(nb);
    let mut live_after_op = Vec::with_capacity(nb);
    for (bi, blk) in func.blocks.iter().enumerate() {
        live_after_phis.push(to_reg_vec(&live_after_phis_bits[bi]));
        let mut live = vec![false; nr];
        for &si in &succs[bi] {
            for r in 0..nr {
                if live_after_phis_bits[si][r] && !phi_defs[si][r] {
                    live[r] = true;
                }
            }
            for op in &func.blocks[si].operations {
                if let Op::Phi { dest, sources } = op {
                    if live_after_phis_bits[si][dest.0] {
                        for &(pred, src) in sources {
                            if pred.0 == bi {
                                live[src.0] = true;
                            }
                        }
                    }
                }
            }
        }
        match &blk.exit {
            Some(Exit::Return(r) | Exit::Branch { condition: r, .. }) => {
                live[r.0] = true;
            }
            Some(Exit::ReturnCaptured { reply, values }) => {
                for r in reply.iter().chain(values) {
                    live[r.0] = true;
                }
            }
            _ => {}
        }
        let mut per_op: Vec<Vec<Reg>> = vec![Vec::new(); blk.operations.len()];
        for (oi, op) in blk.operations.iter().enumerate().rev() {
            per_op[oi] = to_reg_vec(&live);
            if matches!(op, Op::Phi { .. }) {
                continue;
            }
            for d in celc_mir::nested::defined_register_iter(op) {
                live[d.0] = false;
            }
            for u in celc_mir::nested::operand_iter(op) {
                live[u.0] = true;
            }
        }
        live_after_op.push(per_op);
    }

    LivenessResult {
        live_after_phis,
        live_after_op,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OpSiteKind {
    HostSuspend,
    SubCall,
}

struct CheckpointSite {
    site_id: u32,
    ckpt_regs: Vec<Reg>,
    const_regs: Vec<Reg>,
    ckpt_words: usize,
    root_ranges: Vec<(usize, usize, ValueShape)>,
}

struct SingleCompiledResult {
    tramp_id: FuncId,
    param_words: usize,
    max_ckpt_words: usize,
    stack_bytes: usize,
    sites: Vec<CompiledSiteMeta>,
    site_fault_resume: Box<[u16]>,
}

fn zero_clif_val(builder: &mut FunctionBuilder, ty: types::Type) -> ClifVal {
    match ty {
        types::I8 | types::I16 | types::I32 | types::I64 => builder.ins().iconst(ty, 0),
        types::F32 => builder.ins().f32const(0.0),
        types::F64 => builder.ins().f64const(0.0),
        _ => unreachable!("unsupported Cranelift slot type {ty:?}"),
    }
}

fn emit_rematerialized_const(
    builder: &mut FunctionBuilder,
    c: &PureScalarConst,
    slot_tys: &[types::Type],
    vars: &[Variable],
) {
    for (i, (&ty, &var)) in slot_tys.iter().zip(vars.iter()).enumerate() {
        let bits = c.words[i];
        let val = match ty {
            types::I64 => builder.ins().iconst(types::I64, bits as i64),
            types::I32 => builder.ins().iconst(types::I32, (bits as u32) as i64),
            types::I8 => builder.ins().iconst(types::I8, (bits as u8) as i64),
            types::F32 => builder.ins().f32const(f32::from_bits(bits as u32)),
            types::F64 => builder.ins().f64const(f64::from_bits(bits)),
            _ => unreachable!(),
        };
        builder.def_var(var, val);
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_ckpt_spill(
    builder: &mut FunctionBuilder,
    ptr_ty: types::Type,
    ctx_ptr: ClifVal,
    push_ckpt_ref: FuncRef,
    use_push_helper: bool,
    fn_id: u16,
    site: &CheckpointSite,
    reg_vars: &[Vec<Variable>],
    layouts: &[Vec<types::Type>],
) {
    if use_push_helper {
        let fn_v = builder.ins().iconst(types::I32, i64::from(fn_id));
        let sid_v = builder.ins().iconst(types::I32, i64::from(site.site_id));
        let len_v = builder.ins().iconst(types::I32, site.ckpt_words as i64);
        let call = builder
            .ins()
            .call(push_ckpt_ref, &[ctx_ptr, fn_v, sid_v, len_v]);
        let dst_ptr = builder.inst_results(call)[0];
        let mut off = 0i32;
        for &r in &site.ckpt_regs {
            for (&var, &ty) in reg_vars[r.0].iter().zip(layouts[r.0].iter()) {
                let v = builder.use_var(var);
                let raw = pack_slot_to_i64(builder, v, ty);
                builder
                    .ins()
                    .store(MemFlags::trusted(), raw, dst_ptr, off * 8);
                off += 1;
            }
        }
    } else {
        if site.ckpt_words > 0 {
            let ckpt_ptr =
                builder
                    .ins()
                    .load(ptr_ty, MemFlags::trusted(), ctx_ptr, OFF_PROC_CKPT_PTR);
            let mut off = 0i32;
            for &r in &site.ckpt_regs {
                for (&var, &ty) in reg_vars[r.0].iter().zip(layouts[r.0].iter()) {
                    let v = builder.use_var(var);
                    let raw = pack_slot_to_i64(builder, v, ty);
                    builder
                        .ins()
                        .store(MemFlags::trusted(), raw, ckpt_ptr, off * 8);
                    off += 1;
                }
            }
        }
        let len_v = builder.ins().iconst(types::I32, site.ckpt_words as i64);
        let sid_v = builder.ins().iconst(types::I32, i64::from(site.site_id));
        builder
            .ins()
            .store(MemFlags::trusted(), len_v, ctx_ptr, OFF_PROC_CKPT_LEN);
        builder
            .ins()
            .store(MemFlags::trusted(), sid_v, ctx_ptr, OFF_PROC_RESUME_SITE);
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn compile_stackless_fn(
    module: &mut JITModule,
    ctx: &mut Context,
    fn_ctx: &mut FunctionBuilderContext,
    fn_id: u16,
    is_root_fn: bool,
    predeclared_internal_id: Option<FuncId>,
    func: &Function,
    internal_ids: &HashMap<String, FuncId>,
    sub_fn_map: &HashMap<String, (u16, FuncId)>,
    helper_fns: &HashMap<&str, &Function>,
    helper_ids: &mut RuntimeHelperIds,
    const_texts: &mut Vec<String>,
    const_bytes: &mut Vec<Arc<[u8]>>,
    clone_shapes: &mut Vec<ValueShape>,
    host_heap_ops: &mut host_heap::Operations,
    host_calls: &mut host_call::Calls,
) -> Result<Option<SingleCompiledResult>, String> {
    let nr = func.kinds.len();
    let mut layouts: Vec<Vec<types::Type>> = Vec::with_capacity(nr);
    for shape in &func.kinds {
        let Some(l) = ShapeLayout::of(shape) else {
            return Ok(None);
        };
        layouts.push(l.slots);
    }

    let mut param_words = 0usize;
    for pshape in &func.signature.parameters {
        if !is_supported_stackless_shape(pshape) {
            return Ok(None);
        }
        param_words += slot_count(pshape).unwrap_or(0);
    }

    let mut def_counts = vec![0u32; nr];
    for &p in &func.parameters {
        def_counts[p.0] += 2;
    }
    for blk in &func.blocks {
        for op in &blk.operations {
            for d in celc_mir::nested::defined_register_iter(op) {
                def_counts[d.0] = def_counts[d.0].saturating_add(1);
            }
        }
    }
    let mut pure_consts: Vec<Option<PureScalarConst>> = (0..nr).map(|_| None).collect();
    let mut const_ints: Vec<Option<u64>> = vec![None; nr];
    for blk in &func.blocks {
        for op in &blk.operations {
            if let Op::Const { dest, value } = op {
                if def_counts[dest.0] == 1 {
                    if let Some(pc) = try_encode_pure_const(&func.kinds[dest.0], value) {
                        if pc.len as usize == layouts[dest.0].len() {
                            match value {
                                Value::U64(v) => const_ints[dest.0] = Some(*v),
                                Value::I64(v) => const_ints[dest.0] = Some(*v as u64),
                                Value::Bool(b) => const_ints[dest.0] = Some(u64::from(*b)),
                                _ => {}
                            }
                            pure_consts[dest.0] = Some(pc);
                        }
                    }
                }
            }
        }
    }

    let schedule = crate::jit_fuel::Schedule::new(func, crate::jit_fuel::ordinary(func));
    let liveness = compute_exact_liveness(func);

    let mut hdr_site_by_block: Vec<Option<usize>> = vec![None; func.blocks.len()];
    let mut op_site_map: HashMap<(usize, usize), (usize, OpSiteKind)> = HashMap::new();
    let mut fault_resume_by_block: HashMap<usize, Vec<(usize, usize)>> = HashMap::new();
    let mut sites: Vec<CheckpointSite> = Vec::new();
    let mut max_ckpt_words = 0usize;

    let build_site = |site_id: u32,
                      live_regs: &[Reg],
                      dest: Option<Reg>|
     -> Option<CheckpointSite> {
        if let Some(d) = dest {
            if !is_supported_stackless_shape(&func.kinds[d.0]) {
                return None;
            }
        }
        let mut ckpt_regs = Vec::new();
        let mut const_regs = Vec::new();
        let mut root_ranges = Vec::new();
        let mut ckpt_words = 0usize;
        for &r in live_regs {
            if Some(r) == dest {
                continue;
            }
            if pure_consts[r.0].is_some() {
                const_regs.push(r);
            } else {
                let rshape = &func.kinds[r.0];
                if !is_supported_stackless_shape(rshape) {
                    return None;
                }
                let w = layouts[r.0].len();
                if !is_self_contained_flat_shape(rshape) {
                    root_ranges.push((ckpt_words, w, rshape.clone()));
                }
                ckpt_words += w;
                ckpt_regs.push(r);
            }
        }
        Some(CheckpointSite {
            site_id,
            ckpt_regs,
            const_regs,
            ckpt_words,
            root_ranges,
        })
    };

    for &b_idx in &schedule.order {
        if (schedule.headers[b_idx] || b_idx == 0) && schedule.costs[b_idx] > 0 {
            let sid = (sites.len() + 1) as u32;
            let Some(site) = build_site(sid, &liveness.live_after_phis[b_idx], None) else {
                return Ok(None);
            };
            max_ckpt_words = max_ckpt_words.max(site.ckpt_words);
            hdr_site_by_block[b_idx] = Some(sites.len());
            sites.push(site);
        }
        for (oi, op) in func.blocks[b_idx].operations.iter().enumerate() {
            let (call_name, dest_opt) = match op {
                Op::Call { dest, name, .. } => (Some(name.as_str()), Some(*dest)),
                Op::CallUnit { name, .. } => (Some(name.as_str()), None),
                _ => (None, None),
            };
            let Some(cname) = call_name else {
                continue;
            };
            let kind_opt = if is_suspending_call_name(cname) {
                Some(OpSiteKind::HostSuspend)
            } else if sub_fn_map.contains_key(cname) {
                Some(OpSiteKind::SubCall)
            } else {
                None
            };
            if let Some(skind) = kind_opt {
                let sid = (sites.len() + 1) as u32;
                let Some(site) = build_site(sid, &liveness.live_after_op[b_idx][oi], dest_opt)
                else {
                    return Ok(None);
                };
                max_ckpt_words = max_ckpt_words.max(site.ckpt_words);
                let norm_idx = sites.len();
                op_site_map.insert((b_idx, oi), (norm_idx, skind));
                let fault_dup = if skind == OpSiteKind::SubCall && func.blocks[b_idx].fault_target.is_some() {
                    Some((
                        site.ckpt_regs.clone(),
                        site.const_regs.clone(),
                        site.ckpt_words,
                        site.root_ranges.clone(),
                    ))
                } else {
                    None
                };
                sites.push(site);
                if let Some((ckpt_regs, const_regs, ckpt_words, root_ranges)) = fault_dup {
                    let f_sid = (sites.len() + 1) as u32;
                    let f_idx = sites.len();
                    sites.push(CheckpointSite {
                        site_id: f_sid,
                        ckpt_regs,
                        const_regs,
                        ckpt_words,
                        root_ranges,
                    });
                    fault_resume_by_block
                        .entry(b_idx)
                        .or_default()
                        .push((norm_idx, f_idx));
                }
            }
        }
    }

    if sites.len() >= u16::MAX as usize {
        return Ok(None);
    }
    let mut site_fault_resume_vec = vec![u16::MAX; sites.len()];
    for pairs in fault_resume_by_block.values() {
        for &(norm_idx, f_idx) in pairs {
            site_fault_resume_vec[norm_idx] = (f_idx + 1) as u16;
        }
    }

    let ptr_ty = module.target_config().pointer_type();
    let mut fast_sig = Signature::new(CallConv::Fast);
    fast_sig.params.push(AbiParam::new(ptr_ty));
    fast_sig.params.push(AbiParam::new(types::I64));
    fast_sig.returns.push(AbiParam::new(types::I8));

    let internal_id = match predeclared_internal_id {
        Some(id) => id,
        None => module
            .declare_function(&format!("__cel_ps_fn_{fn_id}"), Linkage::Local, &fast_sig)
            .map_err(|e| format!("declare stackless fn {fn_id}: {e}"))?,
    };

    let mut tramp_sig = module.make_signature();
    tramp_sig.params.push(AbiParam::new(ptr_ty));
    tramp_sig.params.push(AbiParam::new(types::I64));
    tramp_sig.returns.push(AbiParam::new(types::I32));
    let tramp_id = module
        .declare_function(&format!("__cel_ps_tramp_{fn_id}"), Linkage::Local, &tramp_sig)
        .map_err(|e| format!("declare stackless tramp {fn_id}: {e}"))?;

    let mut push_ckpt_sig = module.make_signature();
    push_ckpt_sig.params.push(AbiParam::new(ptr_ty));
    push_ckpt_sig.params.push(AbiParam::new(types::I32));
    push_ckpt_sig.params.push(AbiParam::new(types::I32));
    push_ckpt_sig.params.push(AbiParam::new(types::I32));
    push_ckpt_sig.returns.push(AbiParam::new(ptr_ty));
    let push_ckpt_id = module
        .declare_function("cel_jit_proc_push_ckpt", Linkage::Import, &push_ckpt_sig)
        .map_err(|e| format!("declare cel_jit_proc_push_ckpt: {e}"))?;

    // 1. Define C-ABI trampoline preserving Cranelift's pinned fuel register.
    {
        module.clear_context(ctx);
        ctx.func.signature = tramp_sig;
        let internal_ref = module.declare_func_in_func(internal_id, &mut ctx.func);
        let mut builder = FunctionBuilder::new(&mut ctx.func, fn_ctx);
        let entry = builder.create_block();
        builder.append_block_params_for_function_params(entry);
        builder.switch_to_block(entry);
        builder.seal_block(entry);

        let ctx_ptr = builder.block_params(entry)[0];
        let init_rem = builder.block_params(entry)[1];
        let saved = fuel_register::enter(&mut builder, ctx_ptr);
        let call = builder.ins().call(internal_ref, &[ctx_ptr, init_rem]);
        fuel_register::leave(&mut builder, ctx_ptr, saved);
        let status = builder.inst_results(call)[0];
        let status_i32 = builder.ins().uextend(types::I32, status);
        builder.ins().return_(&[status_i32]);
        builder.finalize();

        module
            .define_function(tramp_id, ctx)
            .map_err(|e| format!("define stackless tramp {fn_id}: {e}"))?;
        module.clear_context(ctx);
    }

    // 2. Define stackless checkpoint/resume internal function.
    module.clear_context(ctx);
    ctx.func.signature = fast_sig;
    let fuel = Counter::Local;
    let vector_plan = VectorPlan::build(func, None);
    let elided_clones = super::lower::find_elided_clones(func, helper_fns);
    let (raw_fused_get_len_sites, raw_fused_get_len_bins) = super::lower::find_fused_get_len(func);
    // Only enable existence-only fused_get_len sites (`bin_r` absent) in stackless functions so
    // no live `ValueShape::Binary` register across suspension checkpoints ever carries a length word.
    let fused_get_len_sites: std::collections::HashSet<usize> = if raw_fused_get_len_bins.is_empty() {
        raw_fused_get_len_sites
    } else {
        std::collections::HashSet::new()
    };
    let guarded_indices = celc_mir::vector_liveness::guarded_indices(func);
    let resets = celc_mir::vector_liveness::private_vec_resets(func).unwrap_or_default();
    let copies = vector_plan
        .as_ref()
        .map(|plan| super::phi::copy_edges(func, plan, &resets))
        .unwrap_or_default();

    let push_ckpt_ref = module.declare_func_in_func(push_ckpt_id, &mut ctx.func);
    let mut callee_refs: HashMap<String, FuncRef> = HashMap::new();
    let mut sub_callee_refs: HashMap<String, FuncRef> = HashMap::new();
    let mut scalar_trees: HashSet<&str> = HashSet::new();
    for blk in &func.blocks {
        for op in &blk.operations {
            if let Op::Call { name, .. } | Op::CallUnit { name, .. } = op {
                if print_builtin_kind(name).is_some()
                    || classify_heap_intrinsic(name).is_some()
                    || codecs::operation(name).is_some()
                    || host_call::recognizes(name)
                    || celc_mir::nested::exc_intrinsic_signature(name).is_some()
                {
                    continue;
                }
                if let Some(&(_, sub_fid)) = sub_fn_map.get(name) {
                    sub_callee_refs
                        .entry(name.clone())
                        .or_insert_with(|| module.declare_func_in_func(sub_fid, &mut ctx.func));
                    continue;
                }
                if !callee_refs.contains_key(name) {
                    let cid = *internal_ids
                        .get(name)
                        .ok_or_else(|| format!("missing stackless helper {name}"))?;
                    callee_refs.insert(
                        name.clone(),
                        module.declare_func_in_func(cid, &mut ctx.func),
                    );
                    if helper_fns
                        .get(name.as_str())
                        .is_some_and(|f| scalar_self_recursion(f))
                    {
                        scalar_trees.insert(name.as_str());
                    }
                }
            }
        }
    }

    let mut used_regs = vec![false; nr];
    for blk in &func.blocks {
        for o in &blk.operations {
            match o {
                Op::Phi { sources, .. } => {
                    for &(_, r) in sources {
                        if r.0 < nr {
                            used_regs[r.0] = true;
                        }
                    }
                }
                _ => {
                    for r in celc_mir::nested::operand_iter(o) {
                        if r.0 < nr {
                            used_regs[r.0] = true;
                        }
                    }
                }
            }
        }
        match &blk.exit {
            Some(Exit::Return(r)) | Some(Exit::Branch { condition: r, .. }) => {
                if r.0 < nr {
                    used_regs[r.0] = true;
                }
            }
            Some(Exit::ReturnCaptured { reply, values }) => {
                for r in reply.iter().chain(values) {
                    if r.0 < nr {
                        used_regs[r.0] = true;
                    }
                }
            }
            _ => {}
        }
    }
    let dead_ok_results = super::shared_fast_ops::find_dead_ok_results(func, &used_regs);
    let ephemeral_pack_u64 = super::shared_fast_ops::find_ephemeral_pack_u64_filtered(func, true);
    let mut helpers = RuntimeHelperRefs::new(module, helper_ids, &mut ctx.func, fuel);
    let mut builder = FunctionBuilder::new(&mut ctx.func, fn_ctx);
    let (ephemeral_bin_slot0, ephemeral_bin_slot1) = if !ephemeral_pack_u64.is_empty() {
        let s0 = builder.create_sized_stack_slot(cranelift_codegen::ir::StackSlotData::new(
            cranelift_codegen::ir::StackSlotKind::ExplicitSlot,
            8,
            3,
        ));
        let s1 = builder.create_sized_stack_slot(cranelift_codegen::ir::StackSlotData::new(
            cranelift_codegen::ir::StackSlotKind::ExplicitSlot,
            8,
            3,
        ));
        (Some(s0), Some(s1))
    } else {
        (None, None)
    };

    let prologue = builder.create_block();
    builder.append_block_params_for_function_params(prologue);
    let fault_block = builder.create_block();
    builder.set_cold_block(fault_block);
    builder.append_block_param(fault_block, types::I8);

    let mut next_var_id = 16u32;
    let mut reg_vars: Vec<Vec<Variable>> = Vec::with_capacity(nr);
    for slot_tys in &layouts {
        let mut vars = Vec::with_capacity(slot_tys.len());
        for &ty in slot_tys {
            let v = Variable::from_u32(next_var_id);
            next_var_id += 1;
            builder.declare_var(v, ty);
            vars.push(v);
        }
        reg_vars.push(vars);
    }

    type BlockPhis = Vec<(Reg, Vec<(MirBlock, Reg)>)>;
    let mut block_phis: Vec<BlockPhis> = Vec::with_capacity(func.blocks.len());
    let mut mir_blocks: Vec<Block> = Vec::with_capacity(func.blocks.len());
    for blk in &func.blocks {
        let mut phis = Vec::new();
        let cb = builder.create_block();
        for op in &blk.operations {
            if let Op::Phi { dest, sources } = op {
                phis.push((*dest, sources.clone()));
                for &ty in &layouts[dest.0] {
                    builder.append_block_param(cb, ty);
                }
            }
        }
        block_phis.push(phis);
        mir_blocks.push(cb);
    }

    let resume_blks: Vec<Block> = (0..sites.len()).map(|_| builder.create_block()).collect();

    builder.switch_to_block(prologue);
    let ctx_ptr = builder.block_params(prologue)[0];
    let depth_rem = builder.block_params(prologue)[1];
    fuel.begin_frame(&mut builder, ctx_ptr);
    let next_rem = enter_frame(&mut builder, ctx_ptr, depth_rem, fault_block, false);
    reserve_frame(&mut builder, ctx_ptr, fault_block, func, false);

    for (r_idx, slot_tys) in layouts.iter().enumerate() {
        for (&ty, &var) in slot_tys.iter().zip(reg_vars[r_idx].iter()) {
            let z = zero_clif_val(&mut builder, ty);
            builder.def_var(var, z);
        }
    }

    let start_blk = builder.create_block();
    let resume_switch_blk = builder.create_block();
    let resume_site_val =
        builder
            .ins()
            .load(types::I32, MemFlags::trusted(), ctx_ptr, OFF_PROC_RESUME_SITE);
    let is_fresh = builder.ins().icmp_imm(IntCC::Equal, resume_site_val, 0);
    builder
        .ins()
        .brif(is_fresh, start_blk, &[], resume_switch_blk, &[]);

    // Fresh start (`proc_resume_site == 0`): load parameters from `ctx.arg_slots`.
    builder.switch_to_block(start_blk);
    let mut p_cursor = 0i32;
    for &preg in &func.parameters {
        for (&ty, &var) in layouts[preg.0].iter().zip(reg_vars[preg.0].iter()) {
            let raw = load_slot(&mut builder, ctx_ptr, OFF_ARG_SLOTS, p_cursor * 8);
            let unpacked = unpack_slot_from_i64(&mut builder, raw, ty);
            builder.def_var(var, unpacked);
            p_cursor += 1;
        }
    }
    builder.ins().jump(mir_blocks[0], &[]);

    // Resume dispatch (`proc_resume_site in 1..=S`).
    builder.switch_to_block(resume_switch_blk);
    let bad_resume_blk = builder.create_block();
    builder.set_cold_block(bad_resume_blk);
    if sites.is_empty() {
        builder.ins().jump(bad_resume_blk, &[]);
    } else {
        let mut sw = Switch::new();
        for (idx, site) in sites.iter().enumerate() {
            sw.set_entry(u128::from(site.site_id), resume_blks[idx]);
        }
        sw.emit(&mut builder, resume_site_val, bad_resume_blk);
    }
    builder.switch_to_block(bad_resume_blk);
    let inv_code = builder
        .ins()
        .iconst(types::I8, i64::from(FAULT_INVALID_VALUE));
    builder.ins().jump(fault_block, &[inv_code]);

    // Shared fault epilogue.
    builder.switch_to_block(fault_block);
    let fault_code = builder.block_params(fault_block)[0];
    fuel.write_abi(&mut builder, ctx_ptr);
    let fault_u32 = builder.ins().uextend(types::I32, fault_code);
    builder
        .ins()
        .store(MemFlags::trusted(), fault_u32, ctx_ptr, OFF_FAULT);
    builder.ins().return_(&[fault_code]);

    let mut regs_scratch: Vec<Vec<ClifVal>> = vec![Vec::new(); nr];

    for &b_idx in &schedule.order {
        let mir_block = &func.blocks[b_idx];
        builder.switch_to_block(mir_blocks[b_idx]);

        {
            let bparams: Vec<ClifVal> = builder.block_params(mir_blocks[b_idx]).to_vec();
            let mut p_off = 0usize;
            for (dest, _) in &block_phis[b_idx] {
                for &var in &reg_vars[dest.0] {
                    builder.def_var(var, bparams[p_off]);
                    p_off += 1;
                }
            }
        }

        if let Some(s_idx) = hdr_site_by_block[b_idx] {
            let site = &sites[s_idx];
            let block_cost = schedule.costs[b_idx];
            let sp_import: MeteredImport = helpers.safepoint;
            let new_slice = sp_import.counter.subtract(&mut builder, block_cost);
            let need_sp = builder.ins().icmp_imm(IntCC::SignedLessThan, new_slice, 0);
            let sp_blk = builder.create_block();
            let check_yield_blk = builder.create_block();
            let yield_park_blk = builder.create_block();
            let hdr_body_blk = builder.create_block();
            builder.set_cold_block(sp_blk);
            builder.set_cold_block(check_yield_blk);
            builder.set_cold_block(yield_park_blk);

            builder
                .ins()
                .brif(need_sp, sp_blk, &[], hdr_body_blk, &[]);

            builder.switch_to_block(sp_blk);
            let allow1 = builder.ins().iconst(types::I8, 1);
            builder
                .ins()
                .store(MemFlags::trusted(), allow1, ctx_ptr, OFF_PROC_ALLOW_YIELD);
            let sp_call = sp_import.call(&mut builder, &[ctx_ptr]);
            let allow0 = builder.ins().iconst(types::I8, 0);
            builder
                .ins()
                .store(MemFlags::trusted(), allow0, ctx_ptr, OFF_PROC_ALLOW_YIELD);
            let sp_status = builder.inst_results(sp_call)[0];
            let sp_nonzero = builder.ins().icmp_imm(IntCC::NotEqual, sp_status, 0);
            builder
                .ins()
                .brif(sp_nonzero, check_yield_blk, &[], hdr_body_blk, &[]);

            builder.switch_to_block(check_yield_blk);
            let is_yield =
                builder
                    .ins()
                    .icmp_imm(IntCC::Equal, sp_status, i64::from(STATUS_PROC_YIELDED));
            builder
                .ins()
                .brif(is_yield, yield_park_blk, &[], fault_block, &[sp_status]);

            builder.switch_to_block(yield_park_blk);
            fuel.write_abi(&mut builder, ctx_ptr);
            emit_ckpt_spill(
                &mut builder,
                ptr_ty,
                ctx_ptr,
                push_ckpt_ref,
                !is_root_fn,
                fn_id,
                site,
                &reg_vars,
                &layouts,
            );
            let ret_y = builder
                .ins()
                .iconst(types::I8, i64::from(STATUS_PROC_YIELDED));
            builder.ins().return_(&[ret_y]);

            builder.switch_to_block(resume_blks[s_idx]);
            for &cr in &site.const_regs {
                let pc = pure_consts[cr.0].as_ref().unwrap();
                emit_rematerialized_const(&mut builder, pc, &layouts[cr.0], &reg_vars[cr.0]);
            }
            if site.ckpt_words > 0 {
                let r_ckpt_ptr = builder.ins().load(
                    ptr_ty,
                    MemFlags::trusted(),
                    ctx_ptr,
                    OFF_PROC_CKPT_PTR,
                );
                let mut r_off = 0i32;
                for &r in &site.ckpt_regs {
                    for (&var, &ty) in reg_vars[r.0].iter().zip(layouts[r.0].iter()) {
                        let raw = builder.ins().load(
                            types::I64,
                            MemFlags::trusted(),
                            r_ckpt_ptr,
                            r_off * 8,
                        );
                        let unpacked = unpack_slot_from_i64(&mut builder, raw, ty);
                        builder.def_var(var, unpacked);
                        r_off += 1;
                    }
                }
            }
            builder.ins().jump(hdr_body_blk, &[]);

            builder.switch_to_block(hdr_body_blk);
        } else if schedule.headers[b_idx] && schedule.costs[b_idx] > 0 {
            let sp = helpers.safepoint;
            charge_block(&mut builder, ctx_ptr, schedule.costs[b_idx], sp, fault_block);
        } else if b_idx == 0 && schedule.costs[0] > 0 {
            let sp = helpers.safepoint;
            charge_block(&mut builder, ctx_ptr, schedule.costs[0], sp, fault_block);
        }

        let body_start_blk = builder.current_block().unwrap();
        let local_fb = mir_block.fault_target.map(|_| {
            let fb = builder.create_block();
            builder.set_cold_block(fb);
            builder.append_block_param(fb, types::I8);
            fb
        });
        let op_fault_block = local_fb.unwrap_or(fault_block);

        for (op_idx, op) in mir_block.operations.iter().enumerate() {
            if matches!(op, Op::Phi { .. }) {
                continue;
            }

            if let Some(&(s_idx, site_kind)) = op_site_map.get(&(b_idx, op_idx)) {
                let site = &sites[s_idx];
                let (name, args, dest) = match op {
                    Op::Call { dest, name, args } => (name.as_str(), args.as_slice(), Some(*dest)),
                    Op::CallUnit { name, args } => (name.as_str(), args.as_slice(), None),
                    _ => unreachable!(),
                };
                let spawn_closure_arg_idx = celc_async_mir::owned::inline_proc_callee(name)
                    .and_then(|c| match crate::owned_async::ProcFastOp::classify(c) {
                        crate::owned_async::ProcFastOp::SpawnFn
                        | crate::owned_async::ProcFastOp::SpawnLinkFn
                        | crate::owned_async::ProcFastOp::SpawnMonitorFn
                        | crate::owned_async::ProcFastOp::GsStartMonitor => Some(0usize),
                        crate::owned_async::ProcFastOp::GsStart => Some(1usize),
                        _ => None,
                    });
                let mut a_off = 0i32;
                for (arg_i, &arg) in args.iter().enumerate() {
                    let take_slots = if spawn_closure_arg_idx == Some(arg_i) {
                        known_variant_active_words(func, arg)
                            .unwrap_or(reg_vars[arg.0].len())
                            .min(reg_vars[arg.0].len())
                    } else {
                        reg_vars[arg.0].len()
                    };
                    for (&var, &ty) in reg_vars[arg.0]
                        .iter()
                        .zip(layouts[arg.0].iter())
                        .take(take_slots)
                    {
                        let v = builder.use_var(var);
                        let raw = pack_slot_to_i64(&mut builder, v, ty);
                        store_slot(&mut builder, ctx_ptr, OFF_ARG_SLOTS, a_off * 8, raw);
                        a_off += 1;
                    }
                }

                let status = match site_kind {
                    OpSiteKind::HostSuspend => {
                        let move_mask = vector_plan
                            .as_ref()
                            .map_or(0u64, |vp| vp.call_move_mask(b_idx, op_idx));
                        let call_id =
                            host_call::intern(host_calls, name, func, args, dest, move_mask)?;
                        let id_val = builder.ins().iconst(types::I32, i64::from(call_id));
                        let call_inst = helpers.call_host_call(&mut builder, &[ctx_ptr, id_val]);
                        builder.inst_results(call_inst)[0]
                    }
                    OpSiteKind::SubCall => {
                        let z32 = builder.ins().iconst(types::I32, 0);
                        builder.ins().store(
                            MemFlags::trusted(),
                            z32,
                            ctx_ptr,
                            OFF_PROC_RESUME_SITE,
                        );
                        fuel.write_abi(&mut builder, ctx_ptr);
                        let sub_ref = sub_callee_refs[name];
                        let call_inst = builder.ins().call(sub_ref, &[ctx_ptr, next_rem]);
                        fuel.reload_abi(&mut builder, ctx_ptr);
                        builder.inst_results(call_inst)[0]
                    }
                };

                let ready_blk = builder.create_block();
                let check_park_blk = builder.create_block();
                let park_blk = builder.create_block();
                let cont_blk = builder.create_block();
                builder.set_cold_block(check_park_blk);
                builder.set_cold_block(park_blk);
                builder.append_block_param(park_blk, types::I8);

                builder
                    .ins()
                    .brif(status, check_park_blk, &[], ready_blk, &[]);

                builder.switch_to_block(check_park_blk);
                let is_park =
                    builder
                        .ins()
                        .icmp_imm(IntCC::Equal, status, i64::from(STATUS_PROC_PARKED));
                if site_kind == OpSiteKind::SubCall {
                    let check_sub_yield_blk = builder.create_block();
                    builder.set_cold_block(check_sub_yield_blk);
                    builder.ins().brif(
                        is_park,
                        park_blk,
                        &[status],
                        check_sub_yield_blk,
                        &[],
                    );
                    builder.switch_to_block(check_sub_yield_blk);
                    let is_yield = builder.ins().icmp_imm(
                        IntCC::Equal,
                        status,
                        i64::from(STATUS_PROC_YIELDED),
                    );
                    builder.ins().brif(
                        is_yield,
                        park_blk,
                        &[status],
                        op_fault_block,
                        &[status],
                    );
                } else {
                    builder
                        .ins()
                        .brif(is_park, park_blk, &[status], op_fault_block, &[status]);
                }

                builder.switch_to_block(park_blk);
                let suspend_code = builder.block_params(park_blk)[0];
                fuel.write_abi(&mut builder, ctx_ptr);
                // Any sub-call unwind (`OpSiteKind::SubCall`) already has inner frames pushed on
                // `proc_ckpt_frames`, so callers MUST push onto `proc_ckpt_frames` as well.
                let use_push_helper = !is_root_fn || site_kind == OpSiteKind::SubCall;
                emit_ckpt_spill(
                    &mut builder,
                    ptr_ty,
                    ctx_ptr,
                    push_ckpt_ref,
                    use_push_helper,
                    fn_id,
                    site,
                    &reg_vars,
                    &layouts,
                );
                builder.ins().return_(&[suspend_code]);

                builder.switch_to_block(ready_blk);
                if let Some(d) = dest {
                    let ret_base = slot_base(&mut builder, ctx_ptr, OFF_RET_SLOTS);
                    for (i, (&ty, &var)) in
                        layouts[d.0].iter().zip(reg_vars[d.0].iter()).enumerate()
                    {
                        let raw = builder.ins().load(
                            types::I64,
                            MemFlags::trusted(),
                            ret_base,
                            (i as i32) * 8,
                        );
                        let unpacked = unpack_slot_from_i64(&mut builder, raw, ty);
                        builder.def_var(var, unpacked);
                    }
                }
                builder.ins().jump(cont_blk, &[]);

                builder.switch_to_block(resume_blks[s_idx]);
                for &cr in &site.const_regs {
                    let pc = pure_consts[cr.0].as_ref().unwrap();
                    emit_rematerialized_const(&mut builder, pc, &layouts[cr.0], &reg_vars[cr.0]);
                }
                if site.ckpt_words > 0 {
                    let r_ckpt_ptr = builder.ins().load(
                        ptr_ty,
                        MemFlags::trusted(),
                        ctx_ptr,
                        OFF_PROC_CKPT_PTR,
                    );
                    let mut r_off = 0i32;
                    for &r in &site.ckpt_regs {
                        for (&var, &ty) in reg_vars[r.0].iter().zip(layouts[r.0].iter()) {
                            let raw = builder.ins().load(
                                types::I64,
                                MemFlags::trusted(),
                                r_ckpt_ptr,
                                r_off * 8,
                            );
                            let unpacked = unpack_slot_from_i64(&mut builder, raw, ty);
                            builder.def_var(var, unpacked);
                            r_off += 1;
                        }
                    }
                }
                if let Some(d) = dest {
                    let ret_base = slot_base(&mut builder, ctx_ptr, OFF_RET_SLOTS);
                    for (i, (&ty, &var)) in
                        layouts[d.0].iter().zip(reg_vars[d.0].iter()).enumerate()
                    {
                        let raw = builder.ins().load(
                            types::I64,
                            MemFlags::trusted(),
                            ret_base,
                            (i as i32) * 8,
                        );
                        let unpacked = unpack_slot_from_i64(&mut builder, raw, ty);
                        builder.def_var(var, unpacked);
                    }
                }
                builder.ins().jump(cont_blk, &[]);

                builder.switch_to_block(cont_blk);
                continue;
            }

            match op {
                Op::Call { dest, name, .. }
                    if name == celc_mir::nested::EXC_CLASS_INTRINSIC =>
                {
                    let v = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, super::OFF_EXC_CLASS);
                    builder.def_var(reg_vars[dest.0][0], v);
                    continue;
                }
                Op::Call { dest, name, .. }
                    if name == celc_mir::nested::EXC_REASON_INTRINSIC =>
                {
                    let v = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, super::OFF_EXC_REASON_ATOM);
                    builder.def_var(reg_vars[dest.0][0], v);
                    continue;
                }
                Op::Call { dest, name, .. }
                    if name == celc_mir::nested::EXC_SAVED_TRACE_INTRINSIC =>
                {
                    let call = helpers.call_exc_saved_trace(&mut builder, &[ctx_ptr]);
                    let h = builder.inst_results(call)[0];
                    super::ops::check_ctx_fault(&mut builder, ctx_ptr, op_fault_block);
                    builder.def_var(reg_vars[dest.0][0], h);
                    continue;
                }
                Op::Call { dest, name, .. }
                    if name == celc_mir::nested::EXC_TRACE_INTRINSIC =>
                {
                    let call = helpers.call_exc_trace(&mut builder, &[ctx_ptr]);
                    let h = builder.inst_results(call)[0];
                    super::ops::check_ctx_fault(&mut builder, ctx_ptr, op_fault_block);
                    builder.def_var(reg_vars[dest.0][0], h);
                    continue;
                }
                Op::CallUnit { name, args }
                    if name == celc_mir::nested::EXC_RAISE_INTRINSIC =>
                {
                    let cls = builder.use_var(reg_vars[args[0].0][0]);
                    let rsn = builder.use_var(reg_vars[args[1].0][0]);
                    helpers.call_exc_raise(&mut builder, &[ctx_ptr, cls, rsn]);
                    let code = builder.ins().iconst(types::I8, i64::from(super::FAULT_USER_RAISE));
                    let dead = builder.create_block();
                    builder.ins().jump(op_fault_block, &[code]);
                    builder.switch_to_block(dead);
                    continue;
                }
                Op::CallUnit { name, .. }
                    if name == celc_mir::nested::EXC_RETHROW_INTRINSIC =>
                {
                    let code = builder.ins().iconst(types::I8, i64::from(super::FAULT_USER_RAISE));
                    let dead = builder.create_block();
                    builder.ins().jump(op_fault_block, &[code]);
                    builder.switch_to_block(dead);
                    continue;
                }
                Op::CallUnit { name, args }
                    if name == celc_mir::nested::EXC_RETHROW_SAVED_INTRINSIC =>
                {
                    let cls = builder.use_var(reg_vars[args[0].0][0]);
                    let rsn = builder.use_var(reg_vars[args[1].0][0]);
                    let tr_h = builder.use_var(reg_vars[args[2].0][0]);
                    helpers.call_exc_restore_saved(&mut builder, &[ctx_ptr, cls, rsn, tr_h]);
                    let code = builder.ins().iconst(types::I8, i64::from(super::FAULT_USER_RAISE));
                    let dead = builder.create_block();
                    builder.ins().jump(op_fault_block, &[code]);
                    builder.switch_to_block(dead);
                    continue;
                }
                Op::Call { name, args, .. } | Op::CallUnit { name, args }
                    if print_builtin_kind(name).is_some() =>
                {
                    let pkind = print_builtin_kind(name).unwrap();
                    let arg_reg = args[0];
                    let v0 = builder.use_var(reg_vars[arg_reg.0][0]);
                    let packed = pack_slot_to_i64(&mut builder, v0, layouts[arg_reg.0][0]);
                    let kv = builder.ins().iconst(types::I8, i64::from(pkind));
                    helpers.call_print(&mut builder, &[ctx_ptr, kv, packed]);
                    let fault = builder
                        .ins()
                        .load(types::I32, MemFlags::trusted(), ctx_ptr, OFF_FAULT);
                    let has_fault = builder.ins().icmp_imm(IntCC::NotEqual, fault, 0);
                    let cont = builder.create_block();
                    let fcode = builder.ins().ireduce(types::I8, fault);
                    builder
                        .ins()
                        .brif(has_fault, op_fault_block, &[fcode], cont, &[]);
                    builder.switch_to_block(cont);
                    if let Op::Call { dest, .. } = op {
                        for (&ty, &var) in layouts[dest.0].iter().zip(reg_vars[dest.0].iter()) {
                            let z = zero_clif_val(&mut builder, ty);
                            builder.def_var(var, z);
                        }
                    }
                }
                Op::Call { dest, .. } if ephemeral_pack_u64.contains_key(&dest.0) => {
                    for (&ty, &var) in layouts[dest.0].iter().zip(reg_vars[dest.0].iter()) {
                        let z = zero_clif_val(&mut builder, ty);
                        builder.def_var(var, z);
                    }
                    continue;
                }
                Op::Call { dest, name, args }
                    if classify_heap_intrinsic(name).is_some()
                        || codecs::operation(name).is_some() =>
                {
                    if let Some(hk) = classify_heap_intrinsic(name) {
                        if args.len() == 1 {
                            if let Some((op_id, shape_id, is_pack)) =
                                host_heap::intern_std_term_op(host_heap_ops, name)
                            {
                                let dest_slots = &layouts[dest.0];
                                if is_pack && reg_vars[args[0].0].len() == 3 && dest_slots.len() >= 2 {
                                    let v0 = builder.use_var(reg_vars[args[0].0][0]);
                                    let v1 = builder.use_var(reg_vars[args[0].0][1]);
                                    let v2 = builder.use_var(reg_vars[args[0].0][2]);
                                    let tag = pack_slot_to_i64(&mut builder, v0, layouts[args[0].0][0]);
                                    let w0 = pack_slot_to_i64(&mut builder, v1, layouts[args[0].0][1]);
                                    let w1 = pack_slot_to_i64(&mut builder, v2, layouts[args[0].0][2]);
                                    let sid = builder.ins().iconst(types::I32, i64::from(shape_id));
                                    let call = helpers.call_term_box_fast(&mut builder, &[ctx_ptr, sid, tag, w0, w1]);
                                    let h = builder.inst_results(call)[0];
                                    let failed = builder.ins().icmp_imm(IntCC::Equal, h, -1);
                                    let fault_tramp = builder.create_block();
                                    builder.set_cold_block(fault_tramp);
                                    let ok_blk = builder.create_block();
                                    builder.ins().brif(failed, fault_tramp, &[], ok_blk, &[]);
                                    builder.switch_to_block(fault_tramp);
                                    let raw_f = builder.ins().load(types::I32, MemFlags::trusted(), ctx_ptr, OFF_FAULT);
                                    let f8 = builder.ins().ireduce(types::I8, raw_f);
                                    builder.ins().jump(op_fault_block, &[f8]);
                                    builder.switch_to_block(ok_blk);
                                    let z0 = builder.ins().iconst(types::I64, 0);
                                    let d0 = unpack_slot_from_i64(&mut builder, z0, dest_slots[0]);
                                    let d1 = unpack_slot_from_i64(&mut builder, h, dest_slots[1]);
                                    builder.def_var(reg_vars[dest.0][0], d0);
                                    builder.def_var(reg_vars[dest.0][1], d1);
                                    for (&ty, &var) in dest_slots[2..].iter().zip(reg_vars[dest.0][2..].iter()) {
                                        let zp = builder.ins().iconst(types::I64, 0);
                                        let dv = unpack_slot_from_i64(&mut builder, zp, ty);
                                        builder.def_var(var, dv);
                                    }
                                    continue;
                                } else if !is_pack && reg_vars[args[0].0].len() == 1 && dest_slots.len() == 4 {
                                    let h_raw = builder.use_var(reg_vars[args[0].0][0]);
                                    let elide = dead_ok_results[dest.0] || elided_clones.contains(dest);
                                    let vals = super::lower::emit_inline_term_unbox(
                                        &mut builder,
                                        &mut helpers,
                                        ctx_ptr,
                                        op_fault_block,
                                        op_id,
                                        shape_id,
                                        h_raw,
                                        elide,
                                        dest_slots,
                                    );
                                    for (&var, v) in reg_vars[dest.0].iter().zip(vals) {
                                        builder.def_var(var, v);
                                    }
                                    continue;
                                }
                            }
                            if hk == heap_cells::HeapIntrinsic::HeapUnpack {
                                if let Some((op_id, shape_id, fast_len, compact_tag, needs_clone)) =
                                    host_heap::intern_fast_unpack_any(host_heap_ops, name)
                                {
                                    let elide = !needs_clone || dead_ok_results[dest.0] || elided_clones.contains(dest);
                                    let dest_slots = &layouts[dest.0];
                                    let n_payload = fast_len as usize;
                                    if elide && reg_vars[args[0].0].len() == 1 && dest_slots.len() == 1 + n_payload {
                                        let h_raw = builder.use_var(reg_vars[args[0].0][0]);
                                        let handle = pack_slot_to_i64(&mut builder, h_raw, layouts[args[0].0][0]);
                                        let expected_low = host_heap::expected_meta_low(shape_id, false, compact_tag) as i64;
                                        let cur_len = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, super::OFF_HOST_CELLS_LEN);
                                        let check_meta = builder.create_block();
                                        let fast_blk = builder.create_block();
                                        let slow_blk = builder.create_block();
                                        builder.set_cold_block(slow_blk);
                                        let done_blk = builder.create_block();
                                        for &ty in dest_slots {
                                            builder.append_block_param(done_blk, ty);
                                        }
                                        let in_bounds = builder.ins().icmp(IntCC::UnsignedLessThan, handle, cur_len);
                                        builder.ins().brif(in_bounds, check_meta, &[], slow_blk, &[]);

                                        builder.switch_to_block(check_meta);
                                        let cells_ptr = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, super::OFF_HOST_CELLS_PTR);
                                        let byte_off = builder.ins().ishl_imm(handle, 5);
                                        let cell_ptr = builder.ins().iadd(cells_ptr, byte_off);
                                        let low = builder.ins().uload32(MemFlags::trusted(), cell_ptr, 0);
                                        let meta_key = if compact_tag {
                                            builder.ins().band_imm(low, 0x00FF_FFFF)
                                        } else {
                                            low
                                        };
                                        let is_fast = builder.ins().icmp_imm(IntCC::Equal, meta_key, expected_low);
                                        builder.ins().brif(is_fast, fast_blk, &[], slow_blk, &[]);

                                        builder.switch_to_block(fast_blk);
                                        let mut fast_vals = Vec::with_capacity(dest_slots.len());
                                        let zero64 = builder.ins().iconst(types::I64, 0);
                                        fast_vals.push(unpack_slot_from_i64(&mut builder, zero64, dest_slots[0]));
                                        if compact_tag {
                                            let tag_raw = builder.ins().ushr_imm(low, 24);
                                            fast_vals.push(unpack_slot_from_i64(&mut builder, tag_raw, dest_slots[1]));
                                            for (i, &ty) in dest_slots[2..].iter().enumerate() {
                                                let raw = builder.ins().load(types::I64, MemFlags::trusted(), cell_ptr, 8 + (i as i32) * 8);
                                                fast_vals.push(unpack_slot_from_i64(&mut builder, raw, ty));
                                            }
                                        } else {
                                            for (i, &ty) in dest_slots[1..].iter().enumerate() {
                                                let raw = builder.ins().load(types::I64, MemFlags::trusted(), cell_ptr, 8 + (i as i32) * 8);
                                                fast_vals.push(unpack_slot_from_i64(&mut builder, raw, ty));
                                            }
                                        }
                                        builder.ins().jump(done_blk, &fast_vals);

                                        builder.switch_to_block(slow_blk);
                                        store_slot(&mut builder, ctx_ptr, OFF_ARG_SLOTS, 0, handle);
                                        let op_c = builder.ins().iconst(types::I32, i64::from(op_id));
                                        let call = helpers.call_host_heap(&mut builder, &[ctx_ptr, op_c]);
                                        let st_raw = builder.inst_results(call)[0];
                                        let st = call_fault(&mut builder, st_raw);
                                        let failed = builder.ins().icmp_imm(IntCC::NotEqual, st, 0);
                                        let slow_ok = builder.create_block();
                                        builder.set_cold_block(slow_ok);
                                        builder.ins().brif(failed, op_fault_block, &[st], slow_ok, &[]);
                                        builder.switch_to_block(slow_ok);
                                        let mut slow_vals = Vec::with_capacity(dest_slots.len());
                                        for (i, &ty) in dest_slots.iter().enumerate() {
                                            let raw = load_slot(&mut builder, ctx_ptr, OFF_RET_SLOTS, (i as i32) * 8);
                                            slow_vals.push(unpack_slot_from_i64(&mut builder, raw, ty));
                                        }
                                        builder.ins().jump(done_blk, &slow_vals);

                                        builder.switch_to_block(done_blk);
                                        for (&var, &v) in reg_vars[dest.0].iter().zip(builder.block_params(done_blk).to_vec().iter()) {
                                            builder.def_var(var, v);
                                        }
                                        continue;
                                    }
                                }
                            }
                        }
                    }
                    let host_op = if classify_heap_intrinsic(name).is_some() {
                        let id = host_heap::intern(host_heap_ops, name)?;
                        codecs::Codec::HostHeap(id)
                    } else {
                        codecs::operation(name).unwrap()
                    };
                    let call_inst = match host_op {
                        codecs::Codec::HostHeap(id) => {
                            let [arg] = args.as_slice() else {
                                return Err("invalid heap intrinsic arity".into());
                            };
                            for (index, (&var, &ty)) in
                                reg_vars[arg.0].iter().zip(layouts[arg.0].iter()).enumerate()
                            {
                                let val = builder.use_var(var);
                                let raw = pack_slot_to_i64(&mut builder, val, ty);
                                store_slot(&mut builder, ctx_ptr, OFF_ARG_SLOTS, (index as i32) * 8, raw);
                            }
                            let op_v = builder.ins().iconst(types::I32, i64::from(id));
                            helpers.call_host_heap(&mut builder, &[ctx_ptr, op_v])
                        }
                        codecs::Codec::Unary(id) => {
                            let [arg] = args.as_slice() else {
                                return Err("invalid codec arity".into());
                            };
                            let v0 = builder.use_var(reg_vars[arg.0][0]);
                            let raw0 = pack_slot_to_i64(&mut builder, v0, layouts[arg.0][0]);
                            let op_v = builder.ins().iconst(types::I32, i64::from(id));
                            helpers.call_codec(&mut builder, &[ctx_ptr, op_v, raw0])
                        }
                        codecs::Codec::Value(vop) => {
                            for (index, arg) in args.iter().enumerate() {
                                let [var] = reg_vars[arg.0].as_slice() else {
                                    return Err("unsupported value codec operand layout".into());
                                };
                                let val = builder.use_var(*var);
                                let raw = pack_slot_to_i64(&mut builder, val, layouts[arg.0][0]);
                                store_slot(&mut builder, ctx_ptr, OFF_ARG_SLOTS, (index as i32) * 8, raw);
                            }
                            let op_v = builder.ins().iconst(types::I32, i64::from(vop as u32));
                            helpers.call_value_codec(&mut builder, &[ctx_ptr, op_v])
                        }
                    };
                    let res: Vec<ClifVal> = builder.inst_results(call_inst).to_vec();
                    let st = call_fault(&mut builder, res[0]);
                    let failed = builder.ins().icmp_imm(IntCC::NotEqual, st, 0);
                    let cont = builder.create_block();
                    builder.ins().brif(failed, op_fault_block, &[st], cont, &[]);
                    builder.switch_to_block(cont);
                    let ret_base = slot_base(&mut builder, ctx_ptr, OFF_RET_SLOTS);
                    for (i, (&ty, &var)) in
                        layouts[dest.0].iter().zip(reg_vars[dest.0].iter()).enumerate()
                    {
                        let raw = builder.ins().load(
                            types::I64,
                            MemFlags::trusted(),
                            ret_base,
                            (i as i32) * 8,
                        );
                        let unpacked = unpack_slot_from_i64(&mut builder, raw, ty);
                        builder.def_var(var, unpacked);
                    }
                }
                Op::Call { name, args, .. } | Op::CallUnit { name, args }
                    if host_call::recognizes(name) =>
                {
                    let dest = match op {
                        Op::Call { dest, .. } => Some(*dest),
                        _ => None,
                    };
                    if let Some(dop) = host_call::direct_table_op(name) {
                        use host_call::DirectTableOp;
                        if matches!(
                            dop,
                            DirectTableOp::AtomicLoadU64
                                | DirectTableOp::AtomicStoreU64
                                | DirectTableOp::AtomicFetchAddU64
                                | DirectTableOp::AtomicArrayLoadU64
                                | DirectTableOp::AtomicArrayStoreU64
                                | DirectTableOp::AtomicArrayFetchAddU64
                        ) {
                            let is_array = matches!(
                                dop,
                                DirectTableOp::AtomicArrayLoadU64
                                    | DirectTableOp::AtomicArrayStoreU64
                                    | DirectTableOp::AtomicArrayFetchAddU64
                            );
                            let ptr_ty = builder.func.dfg.value_type(ctx_ptr);
                            let id = builder.use_var(reg_vars[args[0].0][0]);
                            let idx_val = if is_array {
                                builder.use_var(reg_vars[args[1].0][0])
                            } else {
                                builder.ins().iconst(types::I64, 0)
                            };
                            let arg_val = match dop {
                                DirectTableOp::AtomicLoadU64 | DirectTableOp::AtomicArrayLoadU64 => {
                                    builder.ins().iconst(types::I64, 0)
                                }
                                DirectTableOp::AtomicStoreU64 | DirectTableOp::AtomicFetchAddU64 => {
                                    builder.use_var(reg_vars[args[1].0][0])
                                }
                                DirectTableOp::AtomicArrayStoreU64
                                | DirectTableOp::AtomicArrayFetchAddU64 => {
                                    builder.use_var(reg_vars[args[2].0][0])
                                }
                                _ => unreachable!(),
                            };
                            let op_code: i64 = match dop {
                                DirectTableOp::AtomicLoadU64 | DirectTableOp::AtomicArrayLoadU64 => 0,
                                DirectTableOp::AtomicStoreU64 | DirectTableOp::AtomicArrayStoreU64 => 1,
                                DirectTableOp::AtomicFetchAddU64
                                | DirectTableOp::AtomicArrayFetchAddU64 => 2,
                                _ => unreachable!(),
                            };
                            let cache_base = builder.ins().load(ptr_ty, MemFlags::trusted(), ctx_ptr, super::OFF_ATOMIC_CACHE_PTR);
                            let cache_mask = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, super::OFF_ATOMIC_CACHE_MASK);
                            let slot_idx = builder.ins().band(id, cache_mask);
                            let slot_off = builder.ins().ishl_imm(slot_idx, 5);
                            let slot_ptr = builder.ins().iadd(cache_base, slot_off);
                            let cached_id = builder.ins().load(types::I64, MemFlags::trusted(), slot_ptr, 0);
                            let has_id = builder.ins().icmp_imm(IntCC::NotEqual, id, 0);
                            let id_eq = builder.ins().icmp(IntCC::Equal, cached_id, id);
                            let fast_ok = builder.ins().band(has_id, id_eq);
                            let check_slot_blk = builder.create_block();
                            let fast_op_blk = builder.create_block();
                            let slow_blk = builder.create_block();
                            builder.set_cold_block(slow_blk);
                            let slow_ok_blk = builder.create_block();
                            let done_blk = builder.create_block();
                            builder.append_block_param(done_blk, types::I8);
                            builder.append_block_param(done_blk, types::I64);
                            builder.ins().brif(fast_ok, check_slot_blk, &[], slow_blk, &[]);

                            builder.switch_to_block(check_slot_blk);
                            let closed_ptr = builder.ins().load(ptr_ty, MemFlags::trusted(), slot_ptr, 8);
                            let closed = builder.ins().load(types::I8, MemFlags::trusted(), closed_ptr, 0);
                            if !cfg!(target_arch = "x86_64") {
                                builder.ins().fence();
                            }
                            let is_open = builder.ins().icmp_imm(IntCC::Equal, closed, 0);
                            let cached_len = builder.ins().load(types::I64, MemFlags::trusted(), slot_ptr, 24);
                            let shape_ok = if is_array {
                                builder.ins().icmp(IntCC::UnsignedLessThan, idx_val, cached_len)
                            } else {
                                builder.ins().icmp_imm(IntCC::Equal, cached_len, 0)
                            };
                            let open_and_valid = builder.ins().band(is_open, shape_ok);
                            builder.ins().brif(open_and_valid, fast_op_blk, &[], slow_blk, &[]);

                            builder.switch_to_block(fast_op_blk);
                            let base_addr = builder.ins().load(ptr_ty, MemFlags::trusted(), slot_ptr, 16);
                            let val_addr = if is_array {
                                let elem_off = builder.ins().ishl_imm(idx_val, 3);
                                builder.ins().iadd(base_addr, elem_off)
                            } else {
                                base_addr
                            };
                            let zero_tag = builder.ins().iconst(types::I8, 0);
                            match op_code {
                                0 => {
                                    if !cfg!(target_arch = "x86_64") {
                                        builder.ins().fence();
                                    }
                                    let loaded = builder.ins().load(types::I64, MemFlags::trusted(), val_addr, 0);
                                    if !cfg!(target_arch = "x86_64") {
                                        builder.ins().fence();
                                    }
                                    builder.ins().jump(done_blk, &[zero_tag, loaded]);
                                }
                                1 => {
                                    let _ = builder.ins().atomic_rmw(
                                        types::I64,
                                        MemFlags::trusted(),
                                        cranelift_codegen::ir::AtomicRmwOp::Xchg,
                                        val_addr,
                                        arg_val,
                                    );
                                    let one = builder.ins().iconst(types::I64, 1);
                                    builder.ins().jump(done_blk, &[zero_tag, one]);
                                }
                                2 => {
                                    let cas_loop = builder.create_block();
                                    let cas_try = builder.create_block();
                                    builder.append_block_param(cas_loop, types::I64);
                                    let init_old = builder.ins().load(types::I64, MemFlags::trusted(), val_addr, 0);
                                    builder.ins().jump(cas_loop, &[init_old]);

                                    builder.switch_to_block(cas_loop);
                                    let old = builder.block_params(cas_loop)[0];
                                    let (sum, ovf) = builder.ins().uadd_overflow(old, arg_val);
                                    builder.ins().brif(ovf, slow_blk, &[], cas_try, &[]);

                                    builder.switch_to_block(cas_try);
                                    let got = builder.ins().atomic_cas(MemFlags::trusted(), val_addr, old, sum);
                                    let ok = builder.ins().icmp(IntCC::Equal, got, old);
                                    builder.ins().brif(ok, done_blk, &[zero_tag, old], cas_loop, &[got]);
                                }
                                _ => unreachable!(),
                            }

                            builder.switch_to_block(slow_blk);
                            let op_c = builder.ins().iconst(types::I8, op_code);
                            let call = if is_array {
                                helpers.call_atomic_array_u64(&mut builder, &[ctx_ptr, op_c, id, idx_val, arg_val])
                            } else {
                                helpers.call_atomic_u64(&mut builder, &[ctx_ptr, op_c, id, arg_val])
                            };
                            let status = builder.inst_results(call)[0];
                            builder.ins().brif(status, op_fault_block, &[status], slow_ok_blk, &[]);

                            builder.switch_to_block(slow_ok_blk);
                            let raw_tag = load_slot(&mut builder, ctx_ptr, OFF_RET_SLOTS, 0);
                            let slow_tag = builder.ins().ireduce(types::I8, raw_tag);
                            let slow_val = load_slot(&mut builder, ctx_ptr, OFF_RET_SLOTS, 8);
                            builder.ins().jump(done_blk, &[slow_tag, slow_val]);

                            builder.switch_to_block(done_blk);
                            let cur_f = fuel.get(&mut builder);
                            let next_f = builder.ins().iadd_imm(cur_f, -1);
                            fuel.set(&mut builder, next_f);
                            if let Some(d) = dest {
                                let d_tag = builder.block_params(done_blk)[0];
                                let d_val = builder.block_params(done_blk)[1];
                                for (i, (&ty, &var)) in layouts[d.0].iter().zip(reg_vars[d.0].iter()).enumerate() {
                                    let v = if i == 0 {
                                        if ty == types::I8 { d_tag } else { builder.ins().uextend(ty, d_tag) }
                                    } else if i == 1 {
                                        unpack_slot_from_i64(&mut builder, d_val, ty)
                                    } else {
                                        builder.ins().iconst(ty, 0)
                                    };
                                    builder.def_var(var, v);
                                }
                            }
                            continue;
                        } else {
                            let res_vals = super::shared_fast_ops::lower_non_atomic_direct_table_op(
                                &mut builder,
                                func,
                                dop,
                                args,
                                dest,
                                |b, r| b.use_var(reg_vars[r.0][0]),
                                &const_ints,
                                &ephemeral_pack_u64,
                                &dead_ok_results,
                                &fused_get_len_sites,
                                ephemeral_bin_slot0,
                                ephemeral_bin_slot1,
                                &mut helpers,
                                fuel,
                                ctx_ptr,
                                op_fault_block,
                            )?;
                            if let (Some(d), Some(vals)) = (dest, res_vals) {
                                for (&var, &v) in reg_vars[d.0].iter().zip(vals.iter()) {
                                    builder.def_var(var, v);
                                }
                            }
                            continue;
                        }
                    }
                    let move_mask = vector_plan
                        .as_ref()
                        .map_or(0u64, |vp| vp.call_move_mask(b_idx, op_idx));
                    let call_id =
                        host_call::intern(host_calls, name, func, args, dest, move_mask)?;
                    let spawn_closure_arg_idx = celc_async_mir::owned::inline_proc_callee(name)
                        .and_then(|c| match crate::owned_async::ProcFastOp::classify(c) {
                            crate::owned_async::ProcFastOp::SpawnFn
                            | crate::owned_async::ProcFastOp::SpawnLinkFn
                            | crate::owned_async::ProcFastOp::SpawnMonitorFn
                            | crate::owned_async::ProcFastOp::GsStartMonitor => Some(0usize),
                            crate::owned_async::ProcFastOp::GsStart => Some(1usize),
                            _ => None,
                        });
                    let mut a_off = 0i32;
                    for (arg_i, &arg) in args.iter().enumerate() {
                        let take_slots = if spawn_closure_arg_idx == Some(arg_i) {
                            known_variant_active_words(func, arg)
                                .unwrap_or(reg_vars[arg.0].len())
                                .min(reg_vars[arg.0].len())
                        } else {
                            reg_vars[arg.0].len()
                        };
                        for (&var, &ty) in reg_vars[arg.0]
                            .iter()
                            .zip(layouts[arg.0].iter())
                            .take(take_slots)
                        {
                            let v = builder.use_var(var);
                            let raw = pack_slot_to_i64(&mut builder, v, ty);
                            store_slot(&mut builder, ctx_ptr, OFF_ARG_SLOTS, a_off * 8, raw);
                            a_off += 1;
                        }
                    }
                    let id_val = builder.ins().iconst(types::I32, i64::from(call_id));
                    let call_inst = helpers.call_host_call(&mut builder, &[ctx_ptr, id_val]);
                    let status = builder.inst_results(call_inst)[0];
                    let next = builder.create_block();
                    builder.ins().brif(status, op_fault_block, &[status], next, &[]);
                    builder.switch_to_block(next);
                    if let Some(d) = dest {
                        let ret_base = slot_base(&mut builder, ctx_ptr, OFF_RET_SLOTS);
                        for (i, (&ty, &var)) in
                            layouts[d.0].iter().zip(reg_vars[d.0].iter()).enumerate()
                        {
                            let raw = builder.ins().load(
                                types::I64,
                                MemFlags::trusted(),
                                ret_base,
                                (i as i32) * 8,
                            );
                            let unpacked = unpack_slot_from_i64(&mut builder, raw, ty);
                            builder.def_var(var, unpacked);
                        }
                    }
                }
                Op::Call { dest, name, args } => {
                    if args.len() == 1 {
                        let term_fn = super::lower::strip_std_term_fn(name);
                        if let Some(tf) = term_fn {
                            let is_box = tf == "box_term" || tf.starts_with("box_term__");
                            let is_unbox = tf == "unbox_term" || tf.starts_with("unbox_term__");
                            if is_box || is_unbox {
                                let term_op_info = helper_fns.get(name.as_str()).and_then(|callee_fn| {
                                    callee_fn.blocks.iter().flat_map(|b| &b.operations).find_map(|cop| {
                                        if let Op::Call { name: cname, .. } = cop {
                                            if classify_heap_intrinsic(cname.as_str()).is_some() {
                                                return host_heap::intern_std_term_op(host_heap_ops, cname.as_str());
                                            }
                                        }
                                        None
                                    })
                                });
                                let dest_slots = &layouts[dest.0];
                                if let Some((_op_id, shape_id, true)) = term_op_info.filter(|_| is_box) {
                                    if reg_vars[args[0].0].len() == 3 && dest_slots.len() >= 2 {
                                        let v0 = builder.use_var(reg_vars[args[0].0][0]);
                                        let v1 = builder.use_var(reg_vars[args[0].0][1]);
                                        let v2 = builder.use_var(reg_vars[args[0].0][2]);
                                        let tag = pack_slot_to_i64(&mut builder, v0, layouts[args[0].0][0]);
                                        let w0 = pack_slot_to_i64(&mut builder, v1, layouts[args[0].0][1]);
                                        let w1 = pack_slot_to_i64(&mut builder, v2, layouts[args[0].0][2]);
                                        let sid = builder.ins().iconst(types::I32, i64::from(shape_id));
                                        let call = helpers.call_term_box_fast(&mut builder, &[ctx_ptr, sid, tag, w0, w1]);
                                        let h = builder.inst_results(call)[0];
                                        let failed = builder.ins().icmp_imm(IntCC::Equal, h, -1);
                                        let fault_tramp = builder.create_block();
                                        builder.set_cold_block(fault_tramp);
                                        let ok_blk = builder.create_block();
                                        builder.ins().brif(failed, fault_tramp, &[], ok_blk, &[]);
                                        builder.switch_to_block(fault_tramp);
                                        let raw_f = builder.ins().load(types::I32, MemFlags::trusted(), ctx_ptr, OFF_FAULT);
                                        let f8 = builder.ins().ireduce(types::I8, raw_f);
                                        builder.ins().jump(op_fault_block, &[f8]);
                                        builder.switch_to_block(ok_blk);
                                        let z0 = builder.ins().iconst(types::I64, 0);
                                        let d0 = unpack_slot_from_i64(&mut builder, z0, dest_slots[0]);
                                        let d1 = unpack_slot_from_i64(&mut builder, h, dest_slots[1]);
                                        builder.def_var(reg_vars[dest.0][0], d0);
                                        builder.def_var(reg_vars[dest.0][1], d1);
                                        for (&ty, &var) in dest_slots[2..].iter().zip(reg_vars[dest.0][2..].iter()) {
                                            let zp = builder.ins().iconst(types::I64, 0);
                                            let dv = unpack_slot_from_i64(&mut builder, zp, ty);
                                            builder.def_var(var, dv);
                                        }
                                        continue;
                                    }
                                }
                                if let Some((op_id, shape_id, false)) = term_op_info.filter(|_| is_unbox) {
                                    if reg_vars[args[0].0].len() == 1 && dest_slots.len() == 4 {
                                        let h_raw = builder.use_var(reg_vars[args[0].0][0]);
                                        let elide = dead_ok_results[dest.0] || elided_clones.contains(dest);
                                        let vals = super::lower::emit_inline_term_unbox(
                                            &mut builder,
                                            &mut helpers,
                                            ctx_ptr,
                                            op_fault_block,
                                            op_id,
                                            shape_id,
                                            h_raw,
                                            elide,
                                            dest_slots,
                                        );
                                        for (&var, v) in reg_vars[dest.0].iter().zip(vals) {
                                            builder.def_var(var, v);
                                        }
                                        continue;
                                    }
                                }
                            }
                        }
                    }
                    for &arg in args {
                        regs_scratch[arg.0].clear();
                        for &var in &reg_vars[arg.0] {
                            regs_scratch[arg.0].push(builder.use_var(var));
                        }
                    }
                    if scalar_trees.contains(name.as_str()) {
                        start_scalar_tree(&mut builder, ctx_ptr, next_rem);
                    }
                    let call_inst = call_function(
                        &mut builder,
                        fuel,
                        ctx_ptr,
                        next_rem,
                        callee_refs[name],
                        args,
                        &regs_scratch,
                    );
                    let res: Vec<ClifVal> = builder.inst_results(call_inst).to_vec();
                    let st = call_fault(&mut builder, res[0]);
                    let failed = builder.ins().icmp_imm(IntCC::NotEqual, st, 0);
                    let cont = builder.create_block();
                    builder.ins().brif(failed, op_fault_block, &[st], cont, &[]);
                    builder.switch_to_block(cont);

                    let dest_slots = &layouts[dest.0];
                    if builder.func.dfg.value_type(res[0]) == types::I16 {
                        let byte = builder.ins().ireduce(types::I8, res[0]);
                        builder.def_var(reg_vars[dest.0][0], byte);
                        builder.def_var(reg_vars[dest.0][1], res[1]);
                    } else if res.len() == 2
                        && dest_slots.len() == 1
                        && dest_slots[0] == types::I64
                    {
                        builder.def_var(reg_vars[dest.0][0], res[1]);
                    } else {
                        for (i, (&ty, &var)) in
                            dest_slots.iter().zip(reg_vars[dest.0].iter()).enumerate()
                        {
                            let raw =
                                load_slot(&mut builder, ctx_ptr, OFF_RET_SLOTS, (i as i32) * 8);
                            let unpacked = unpack_slot_from_i64(&mut builder, raw, ty);
                            builder.def_var(var, unpacked);
                        }
                    }
                }
                Op::CallUnit { name, args } => {
                    for &arg in args {
                        regs_scratch[arg.0].clear();
                        for &var in &reg_vars[arg.0] {
                            regs_scratch[arg.0].push(builder.use_var(var));
                        }
                    }
                    if scalar_trees.contains(name.as_str()) {
                        start_scalar_tree(&mut builder, ctx_ptr, next_rem);
                    }
                    let call_inst = call_function(
                        &mut builder,
                        fuel,
                        ctx_ptr,
                        next_rem,
                        callee_refs[name],
                        args,
                        &regs_scratch,
                    );
                    let ctrl = builder.inst_results(call_inst)[0];
                    let st = call_fault(&mut builder, ctrl);
                    let failed = builder.ins().icmp_imm(IntCC::NotEqual, st, 0);
                    let cont = builder.create_block();
                    builder.ins().brif(failed, op_fault_block, &[st], cont, &[]);
                    builder.switch_to_block(cont);
                }
                Op::Clone { dest, source }
                | Op::TextClone { dest, source }
                | Op::VecClone { dest, source }
                    if elided_clones.contains(dest) =>
                {
                    for (&dst_var, &src_var) in
                        reg_vars[dest.0].iter().zip(reg_vars[source.0].iter())
                    {
                        let v = builder.use_var(src_var);
                        builder.def_var(dst_var, v);
                    }
                }
                other => {
                    for u in celc_mir::nested::operand_iter(other) {
                        regs_scratch[u.0].clear();
                        for &var in &reg_vars[u.0] {
                            regs_scratch[u.0].push(builder.use_var(var));
                        }
                    }
                    let moved = vector_plan
                        .as_ref()
                        .is_some_and(|p| p.moves_update_source(b_idx, op_idx));
                    let index_read = match other {
                        Op::Index { dest, .. } => super::ops::IndexRead {
                            view: None,
                            guarded: guarded_indices.contains_key(dest),
                            same_elem_base: None,
                            elide_clone: elided_clones.contains(dest),
                            lens_in_place: false,
                            concat_key_pair: None,
                        },
                        Op::WithIndex { dest, .. } => super::ops::IndexRead {
                            view: None,
                            guarded: guarded_indices.contains_key(dest),
                            same_elem_base: None,
                            elide_clone: false,
                            lens_in_place: false,
                            concat_key_pair: None,
                        },
                        Op::MapGet { dest, .. } => super::ops::IndexRead {
                            elide_clone: elided_clones.contains(dest),
                            lens_in_place: false,
                            ..Default::default()
                        },
                        _ => super::ops::IndexRead::default(),
                    };
                    lower_op(
                        &mut builder,
                        func,
                        other,
                        &mut regs_scratch,
                        &const_ints,
                        ctx_ptr,
                        op_fault_block,
                        &mut helpers,
                        moved,
                        const_texts,
                        const_bytes,
                        clone_shapes,
                        index_read,
                    )?;
                    for d in celc_mir::nested::defined_register_iter(other) {
                        for (&var, &val) in reg_vars[d.0].iter().zip(regs_scratch[d.0].iter()) {
                            builder.def_var(var, val);
                        }
                    }
                }
            }
        }

        let emit_phi_args = |builder: &mut FunctionBuilder,
                             helpers: &mut RuntimeHelperRefs<'_>,
                             target: usize,
                             clone_shapes: &mut Vec<ValueShape>|
         -> Result<Vec<ClifVal>, String> {
            let mut out = Vec::new();
            let copy_dests = copies.get(&(b_idx, target));
            for (dest, sources) in &block_phis[target] {
                let src = sources
                    .iter()
                    .find(|(pred, _)| pred.0 == b_idx)
                    .map(|(_, r)| *r)
                    .ok_or_else(|| format!("missing phi source {b_idx} -> {target}"))?;
                let src_vals: Vec<ClifVal> =
                    reg_vars[src.0].iter().map(|&v| builder.use_var(v)).collect();
                if copy_dests.is_some_and(|dests| dests.contains(dest)) {
                    let cloned = lower_clone_value(
                        builder,
                        &func.kinds[dest.0],
                        &src_vals,
                        ctx_ptr,
                        fault_block,
                        helpers,
                        clone_shapes,
                    )?;
                    out.extend_from_slice(&cloned);
                } else {
                    out.extend_from_slice(&src_vals);
                }
            }
            Ok(out)
        };

        match &mir_block.exit {
            Some(Exit::Jump(target)) => {
                let args = emit_phi_args(&mut builder, &mut helpers, target.0, clone_shapes)?;
                builder.ins().jump(mir_blocks[target.0], &args);
            }
            Some(Exit::Branch {
                condition,
                yes,
                no,
            }) => {
                let cond = builder.use_var(reg_vars[condition.0][0]);
                if yes.0 == no.0 {
                    let args = emit_phi_args(&mut builder, &mut helpers, yes.0, clone_shapes)?;
                    builder.ins().jump(mir_blocks[yes.0], &args);
                } else {
                    let yes_args = emit_phi_args(&mut builder, &mut helpers, yes.0, clone_shapes)?;
                    let no_args = emit_phi_args(&mut builder, &mut helpers, no.0, clone_shapes)?;
                    builder.ins().brif(
                        cond,
                        mir_blocks[yes.0],
                        &yes_args,
                        mir_blocks[no.0],
                        &no_args,
                    );
                }
            }
            Some(Exit::Return(ret_r)) => {
                if func.signature.result.is_some() {
                    for (i, (&var, &ty)) in
                        reg_vars[ret_r.0].iter().zip(layouts[ret_r.0].iter()).enumerate()
                    {
                        let v = builder.use_var(var);
                        let raw = pack_slot_to_i64(&mut builder, v, ty);
                        store_slot(&mut builder, ctx_ptr, OFF_RET_SLOTS, (i as i32) * 8, raw);
                    }
                }
                fuel.write_abi(&mut builder, ctx_ptr);
                let ok = builder.ins().iconst(types::I8, 0);
                builder.ins().return_(&[ok]);
            }
            Some(Exit::ReturnUnit) => {
                fuel.write_abi(&mut builder, ctx_ptr);
                let ok = builder.ins().iconst(types::I8, 0);
                builder.ins().return_(&[ok]);
            }
            Some(Exit::Trap) | None => {
                let code = builder.ins().iconst(types::I8, i64::from(FAULT_TRAP));
                builder.ins().jump(op_fault_block, &[code]);
            }
            Some(Exit::ReturnCaptured { .. }) => {
                return Err("unexpected ReturnCaptured in stackless proc".into());
            }
        }

        if let (Some(fb), Some(ft_mir)) = (local_fb, mir_block.fault_target) {
            let mut fb_has_pred = false;
            let mut cur_scan = Some(body_start_blk);
            while let Some(scan_blk) = cur_scan {
                for inst in builder.func.layout.block_insts(scan_blk) {
                    if builder.func.dfg.insts[inst]
                        .branch_destination(&builder.func.dfg.jump_tables)
                        .iter()
                        .any(|bc| bc.block(&builder.func.dfg.value_lists) == fb)
                    {
                        fb_has_pred = true;
                        break;
                    }
                }
                if fb_has_pred {
                    break;
                }
                cur_scan = builder.func.layout.next_block(scan_blk);
            }
            if fb_has_pred {
                let catch_jump_blk = builder.create_block();
                builder.set_cold_block(catch_jump_blk);
                builder.switch_to_block(fb);
                let code = builder.block_params(fb)[0];
                let cls_call = helpers.call_classify_fault(&mut builder, &[ctx_ptr, code]);
                let catchable = builder.inst_results(cls_call)[0];
                builder.ins().brif(catchable, catch_jump_blk, &[], fault_block, &[code]);

                builder.switch_to_block(catch_jump_blk);
                let args = emit_phi_args(&mut builder, &mut helpers, ft_mir.0, clone_shapes)?;
                builder.ins().jump(mir_blocks[ft_mir.0], &args);
            }

            if let Some(pairs) = fault_resume_by_block.get(&b_idx) {
                for &(_norm_idx, f_idx) in pairs {
                    let f_site = &sites[f_idx];
                    builder.switch_to_block(resume_blks[f_idx]);
                    for &cr in &f_site.const_regs {
                        let pc = pure_consts[cr.0].as_ref().unwrap();
                        emit_rematerialized_const(&mut builder, pc, &layouts[cr.0], &reg_vars[cr.0]);
                    }
                    if f_site.ckpt_words > 0 {
                        let r_ckpt_ptr = builder.ins().load(
                            ptr_ty,
                            MemFlags::trusted(),
                            ctx_ptr,
                            OFF_PROC_CKPT_PTR,
                        );
                        let mut r_off = 0i32;
                        for &r in &f_site.ckpt_regs {
                            for (&var, &ty) in reg_vars[r.0].iter().zip(layouts[r.0].iter()) {
                                let raw = builder.ins().load(
                                    types::I64,
                                    MemFlags::trusted(),
                                    r_ckpt_ptr,
                                    r_off * 8,
                                );
                                let unpacked = unpack_slot_from_i64(&mut builder, raw, ty);
                                builder.def_var(var, unpacked);
                                r_off += 1;
                            }
                        }
                    }
                    let args = emit_phi_args(&mut builder, &mut helpers, ft_mir.0, clone_shapes)?;
                    builder.ins().jump(mir_blocks[ft_mir.0], &args);
                }
            }
        }
    }

    builder.seal_all_blocks();
    builder.finalize();

    module
        .define_function(internal_id, ctx)
        .map_err(|e| format!("define stackless fn {fn_id}: {e}"))?;
    let stack_bytes = (ctx
        .func
        .sized_stack_slots
        .values()
        .map(|s| s.size as usize)
        .sum::<usize>()
        + 512)
        .next_power_of_two();
    module.clear_context(ctx);

    let site_metas = sites
        .into_iter()
        .map(|s| CompiledSiteMeta {
            root_ranges: s.root_ranges,
        })
        .collect();

    Ok(Some(SingleCompiledResult {
        tramp_id,
        param_words,
        max_ckpt_words,
        stack_bytes,
        sites: site_metas,
        site_fault_resume: site_fault_resume_vec.into_boxed_slice(),
    }))
}

// ---------------------------------------------------------------------------
// Re-entrant Worker-TLS Warm `ProcJitRunner` & Multi-Frame Turn Driver
// ---------------------------------------------------------------------------

const TLS_PROC_RUNNER_POOL_CAP: usize = 4;

fn dummy_stack_plan() -> &'static stack::StackPlan {
    static DUMMY: std::sync::OnceLock<stack::StackPlan> = std::sync::OnceLock::new();
    DUMMY.get_or_init(|| {
        let mut frames = HashMap::new();
        frames.insert("proc", 1024usize);
        let mut plans = stack::StackPlan::for_entries(&HashMap::new(), &frames);
        plans.remove("proc").unwrap()
    })
}

struct ProcJitRunner {
    scratch_storage: Box<[u64]>,
    ckpt_storage: Box<[u64]>,
    pushed_ckpt: PushedCkptArena,
    bound_table_id: u64,
    ctx: JitContext<'static>,
}

impl ProcJitRunner {
    fn new(min_scratch_words: usize, min_ckpt_words: usize) -> Box<Self> {
        let scratch_len = min_scratch_words.max(256);
        let mut scratch_storage = vec![0u64; scratch_len].into_boxed_slice();
        let ckpt_len = min_ckpt_words.max(64);
        let mut ckpt_storage = vec![0u64; ckpt_len].into_boxed_slice();
        let ckpt_ptr = ckpt_storage.as_mut_ptr();

        let quarter = scratch_len / 4;
        let (a, r1) = scratch_storage.split_at_mut(quarter);
        let (b, r2) = r1.split_at_mut(quarter);
        let (c, d) = r2.split_at_mut(quarter);
        let arg_slots: slots::Slots<'static> =
            unsafe { std::mem::transmute::<slots::Slots<'_>, slots::Slots<'static>>(a.into()) };
        let ret_slots: slots::Slots<'static> =
            unsafe { std::mem::transmute::<slots::Slots<'_>, slots::Slots<'static>>(b.into()) };
        let vec_tmp: slots::Slots<'static> =
            unsafe { std::mem::transmute::<slots::Slots<'_>, slots::Slots<'static>>(c.into()) };
        let map_key_tmp: slots::Slots<'static> =
            unsafe { std::mem::transmute::<slots::Slots<'_>, slots::Slots<'static>>(d.into()) };

        let binaries = binary::BinaryPool::new();
        let binary_headers: Vec<vec::VecHeader<u8>> = Vec::new();
        let binary_headers_ptr = binary_headers.as_ptr();
        let binary_caps: Vec<u64> = Vec::new();
        let binary_caps_ptr = binary_caps.as_ptr();
        let vecs: Vec<vec::JitVec> = Vec::new();
        let vec_headers: Vec<vec::JitVecHeader> = Vec::new();
        let vec_headers_ptr = vec_headers.as_ptr();
        let maps: Vec<map::JitMap> = Vec::new();
        let map_scalar_headers: Vec<map::ScalarMapHeader> = Vec::new();
        let map_scalar_headers_ptr = map_scalar_headers.as_ptr();
        let heap_cells = heap_cells::Cells::empty();

        let ctx = JitContext {
            slice_fuel: 0,
            stack_floor: 0,
            peak_depth: 256,
            call_rem_depth: 256,
            fault: FAULT_NONE,
            _pad: 0,
            heap_bytes: 0,
            max_memory_bytes: usize::MAX,
            peak_heap_bytes: 0,
            scalar_next_depth: 0,
            scalar_peak_bytes: 0,
            atomic_cache_ptr: &super::EMPTY_ATOMIC_SLOT,
            atomic_cache_mask: 0,
            vec_headers_ptr,
            map_scalar_headers_ptr,
            binary_headers_ptr,
            binary_caps_ptr,
            heap_inline_ptr: std::ptr::null_mut(),
            heap_meta_ptr: std::ptr::null_mut(),
            heap_cells_len: 0,
            heap_cells_cap: 0,
            heap_pure_prefix: 0,
            heap_pure_cap: 0,
            heap_pure_base_len: 0,
            cons_cells_ptr: &super::heap_cells::EMPTY_CONS_SENTINEL as *const [u64; 2] as *mut [u64; 2],
            cons_bytes_len: 16,
            cons_bytes_cap: 0,
            cons_bytes_base: 16,
            host_cells_ptr: std::ptr::null_mut(),
            host_cells_len: 0,
            host_cells_cap: 0,
            text_fast_handle: u64::MAX,
            text_fast_ptr: std::ptr::null_mut(),
            text_fast_len: 0,
            text_fast_cap: 0,
            scratch_vec_handle: u64::MAX,
            scratch_vec_slots: 0,
            scratch_vec_slots2: 0,
            scratch_vec_handle2: u64::MAX,
            wide_tmp: [0; 2],
            arg_slots,
            ret_slots,
            vec_tmp,
            map_key_tmp,
            stack_plan: dummy_stack_plan(),
            max_depth: 256,
            fuel_used: 0,
            quantum_limit: 4000,
            slice_granted: 4000,
            cancel_ptr: std::ptr::null(),
            has_deadline: false,
            deadline: *DUMMY_DEADLINE.get_or_init(Instant::now),
            binaries,
            binary_headers,
            binary_caps,
            pinned_binary_buffers: Vec::new(),
            vecs,
            vec_headers,
            maps,
            map_scalar_headers,
            recycled_multi_map: None,
            recycled_vec: None,
            heap_cells,
            heap_cell_words: ArenaVec::new_in(Arena),
            host_cells: Vec::new(),
            host_vm_cells: HashMap::new(),
            term_nodes: ArenaVec::new_in(Arena),
            term_nodes_ptr: std::ptr::null(),
            term_nodes_len: 0,
            jsons: json_tape::JsonArena::new(),
            host_heap_ops: std::ptr::null(),
            host_calls: std::ptr::null(),
            const_texts: std::ptr::null(),
            const_bytes: std::ptr::null(),
            ephemeral_blob_bufs: [Vec::new(), Vec::new()],
            scratch_bin_handles: [u64::MAX, u64::MAX],
            clone_plans: std::ptr::null(),
            texts: text::TextArena::new(),
            borrowed_texts: [BorrowedText::EMPTY; 8],
            borrowed_texts_len: 0,
            allow_borrowed_entry_texts: false,
            map_strings: map::FastIndexSet::default(),
            string_key_cache: [None; map::KEY_CACHE_SIZE],
            text_map_ords: ArenaVec::new_in(Arena),
            last_text_clone: (u32::MAX, u32::MAX),
            output: Vec::new(),
            max_output_bytes: usize::MAX,
            codec_error: None,
            table_point_host: None,
            cached_table: None,
            cached_table_id: 0,
            table_slot_cell: None,
            pdict_cell: None,
            pdict_fast_ptr: std::ptr::null_mut(),
            pdict_slots_ptr: std::ptr::null_mut(),
            pdict_mask: 0,
            table_registry: None,
            atomic_cache_slots: Vec::new(),
            atomic_cache_pins: Vec::new(),
            atomic_cache_populated: 0,
            last_atomic_miss_id: 0,
            used_resumable_bridge: false,
            cancel: None,
            resumable_host: None,
            bridge_error: None,
            native_frames: Vec::new(),
            fiber_yielder: std::ptr::null(),
            last_yield_fuel: 0,
            in_fiber: false,
            runtime_clone_plans: Vec::new(),
            runtime_clone_shapes: Vec::new(),
            cached_mutex_scope: None,
            cached_mutex: None,
            io_invocation: 1,
            io_ordinal: 0,
            io_version: 1,
            io_release: [0u8; 32],
            io_read_bin_slots: [None; 4],
            proc_ckpt_ptr: ckpt_ptr,
            proc_ckpt_frames: std::ptr::null_mut(),
            proc_resume_site: 0,
            proc_ckpt_len: 0,
            stackless_proc_mode: true,
            proc_allow_yield: false,
            proc_hibernate_gc: false,
            string_key_cache_dirty: false,
            io_read_slots_dirty: false,
            vecs_len_dirty: false,
            bins_len_dirty: false,
            has_pending_host_maps: false,
            const_text_arcs: std::ptr::null(),
            const_static_strs: std::ptr::null(),
            const_text_index: std::ptr::null(),
            const_text_len_mask: 0,
            const_pool_id: 0,
            captured_slots: Vec::new(),
            captured_slots_ptr: std::ptr::null_mut(),
            recycled_single_bin0: None,
            exc_class: 0,
            exc_reason_atom: 0,
            exc_trace: String::new(),
            first_writable_bin: usize::MAX,
        };

        let mut boxed = Box::new(Self {
            scratch_storage,
            ckpt_storage,
            pushed_ckpt: PushedCkptArena::with_default_capacity(),
            bound_table_id: 0,
            ctx,
        });
        boxed.ctx.proc_ckpt_frames = &mut boxed.pushed_ckpt as *mut PushedCkptArena;
        boxed
    }

    #[inline(always)]
    fn unbind_table(&mut self) {
        self.bound_table_id = 0;
        self.ctx.host_heap_ops = std::ptr::null();
        self.ctx.host_calls = std::ptr::null();
        self.ctx.const_texts = std::ptr::null();
        self.ctx.const_text_arcs = std::ptr::null();
        self.ctx.const_static_strs = std::ptr::null();
        self.ctx.const_text_index = std::ptr::null();
        self.ctx.const_text_len_mask = 0;
        self.ctx.const_pool_id = 0;
        self.ctx.const_bytes = std::ptr::null();
        self.ctx.clone_plans = std::ptr::null();
    }

    #[inline]
    fn bind_table(&mut self, table: &StacklessProcTable, need_ckpt: usize) {
        if need_ckpt > self.ckpt_storage.len() {
            self.ckpt_storage = vec![0u64; need_ckpt.next_power_of_two()].into_boxed_slice();
            self.ctx.proc_ckpt_ptr = self.ckpt_storage.as_mut_ptr();
        }
        self.ctx.proc_ckpt_frames = &mut self.pushed_ckpt as *mut PushedCkptArena;
        let t_id = table.table_id;
        if self.bound_table_id == t_id {
            return;
        }
        let needed_scratch = table.scratch.words();
        if needed_scratch > self.scratch_storage.len() {
            self.scratch_storage =
                vec![0u64; needed_scratch.next_power_of_two()].into_boxed_slice();
        }
        let [a, b, c, d] = table
            .scratch
            .split(&mut self.scratch_storage[..needed_scratch]);
        self.ctx.arg_slots =
            unsafe { std::mem::transmute::<slots::Slots<'_>, slots::Slots<'static>>(a) };
        self.ctx.ret_slots =
            unsafe { std::mem::transmute::<slots::Slots<'_>, slots::Slots<'static>>(b) };
        self.ctx.vec_tmp =
            unsafe { std::mem::transmute::<slots::Slots<'_>, slots::Slots<'static>>(c) };
        self.ctx.map_key_tmp =
            unsafe { std::mem::transmute::<slots::Slots<'_>, slots::Slots<'static>>(d) };
        self.ctx.host_heap_ops = &table.host_heap_ops;
        self.ctx.host_calls = &table.host_calls;
        self.ctx.const_texts = &table.const_pool.texts;
        self.ctx.const_text_arcs = &table.const_pool.arcs;
        self.ctx.const_static_strs = &table.const_pool.static_strs;
        self.ctx.const_text_index = &table.const_pool.index;
        self.ctx.const_text_len_mask = table.const_pool.len_mask;
        self.ctx.const_pool_id = table.const_pool.pool_id;
        self.ctx.const_bytes = &table.const_bytes;
        self.ctx.clone_plans = &table.clone_plans;
        self.bound_table_id = t_id;
    }

    #[inline(always)]
    fn scrub_host_refs_only(&mut self) {
        self.pushed_ckpt.clear();
        self.ctx.proc_hibernate_gc = false;
        self.ctx.table_point_host = None;
        self.ctx.pdict_cell = None;
        self.ctx.clear_pdict_fast();
        self.ctx.table_slot_cell = None;
        self.ctx.table_registry = None;
        self.ctx.cancel_ptr = std::ptr::null();
        self.ctx.cancel = None;
        if self.ctx.cached_table_id != 0 || self.ctx.cached_table.is_some() {
            self.ctx.cached_table = None;
            self.ctx.cached_table_id = 0;
        }
        self.ctx.clear_atomic_cache();
        if self.ctx.cached_mutex.is_some() || self.ctx.cached_mutex_scope.is_some() {
            self.ctx.cached_mutex = None;
            self.ctx.cached_mutex_scope = None;
        }
        if self.ctx.heap_cells_len != 0 || self.ctx.cons_bytes_len != 16 {
            self.ctx.heap_cells.inline_data.clear();
            self.ctx.heap_cells.meta.clear();
            self.ctx.heap_cells.cons_data.truncate(1);
            self.ctx.heap_cells_len = 0;
            self.ctx.heap_pure_prefix = 0;
            self.ctx.heap_pure_base_len = 0;
            self.ctx.cons_bytes_len = 16;
            self.ctx.cons_bytes_base = 16;
        }
        self.ctx.max_memory_bytes = usize::MAX;
        self.ctx.fault = FAULT_NONE;
        self.ctx.exc_class = 0;
        self.ctx.exc_reason_atom = 0;
        if !self.ctx.exc_trace.is_empty() {
            self.ctx.exc_trace.clear();
        }
    }

    fn scrub_turn(&mut self) {
        self.pushed_ckpt.clear();
        self.ctx.proc_hibernate_gc = false;
        self.ctx.table_point_host = None;
        self.ctx.pdict_cell = None;
        self.ctx.clear_pdict_fast();
        self.ctx.table_slot_cell = None;
        self.ctx.table_registry = None;
        self.ctx.cancel_ptr = std::ptr::null();
        self.ctx.cancel = None;
        if self.ctx.cached_table_id != 0 || self.ctx.cached_table.is_some() {
            self.ctx.cached_table = None;
            self.ctx.cached_table_id = 0;
        }
        self.ctx.clear_atomic_cache();
        if self.ctx.cached_mutex.is_some() || self.ctx.cached_mutex_scope.is_some() {
            self.ctx.cached_mutex = None;
            self.ctx.cached_mutex_scope = None;
        }
        if !self.ctx.texts.is_empty() {
            self.ctx.sync_text_fast();
            self.ctx.texts.clear();
            self.ctx.text_fast_handle = u64::MAX;
            self.ctx.text_fast_ptr = std::ptr::null_mut();
            self.ctx.text_fast_len = 0;
            self.ctx.text_fast_cap = 0;
        }
        if self.ctx.binaries.len() != 0 {
            if self.ctx.binaries.capacity() > 64 {
                self.ctx.binaries = binary::BinaryPool::new();
            } else {
                self.ctx.binaries.clear();
            }
            self.ctx.binary_headers.clear();
            self.ctx.binary_caps.clear();
            self.ctx.binary_headers_ptr = self.ctx.binary_headers.as_ptr();
            self.ctx.binary_caps_ptr = self.ctx.binary_caps.as_ptr();
            self.ctx.first_writable_bin = usize::MAX;
            self.ctx.pinned_binary_buffers.clear();
        }
        self.ctx.clear_io_read_slots_if_dirty();
        if !self.ctx.vecs.is_empty() {
            self.ctx.vecs.clear();
            self.ctx.vec_headers.clear();
            self.ctx.vec_headers_ptr = self.ctx.vec_headers.as_ptr();
        }
        if !self.ctx.maps.is_empty() {
            self.ctx.maps.clear();
            self.ctx.map_scalar_headers.clear();
            self.ctx.map_scalar_headers_ptr = self.ctx.map_scalar_headers.as_ptr();
        }
        if !self.ctx.map_strings.is_empty() {
            self.ctx.map_strings.clear();
        }
        self.ctx.clear_string_key_cache_if_dirty();
        if self.ctx.host_cells_len != 0 || !self.ctx.host_cells.is_empty() {
            self.ctx.host_cells.clear();
            self.ctx.host_vm_cells.clear();
            self.ctx.host_cells_ptr = std::ptr::null_mut();
            self.ctx.host_cells_len = 0;
            self.ctx.host_cells_cap = 0;
        }
        if self.ctx.heap_cells_len != 0 || self.ctx.cons_bytes_len != 16 {
            self.ctx.heap_cells.inline_data.clear();
            self.ctx.heap_cells.meta.clear();
            self.ctx.heap_cells.cons_data.truncate(1);
            self.ctx.heap_cells_len = 0;
            self.ctx.heap_pure_prefix = 0;
            self.ctx.heap_pure_base_len = 0;
            self.ctx.cons_bytes_len = 16;
            self.ctx.cons_bytes_base = 16;
        }
        if !self.ctx.term_nodes.is_empty() {
            self.ctx.term_nodes.clear();
            self.ctx.sync_term_nodes_view();
        }
        if !self.ctx.jsons.is_empty() {
            self.ctx.jsons.clear();
        }
        if !self.ctx.runtime_clone_plans.is_empty() {
            self.ctx.runtime_clone_plans.clear();
            self.ctx.runtime_clone_shapes.clear();
        }
        self.ctx.heap_bytes = 0;
        self.ctx.max_memory_bytes = usize::MAX;
        self.ctx.fault = FAULT_NONE;
        self.ctx.exc_class = 0;
        self.ctx.exc_reason_atom = 0;
        if !self.ctx.exc_trace.is_empty() {
            self.ctx.exc_trace.clear();
        }
    }
}

fn known_variant_active_words(func: &Function, reg: Reg) -> Option<usize> {
    if func.parameters.contains(&reg) {
        return None;
    }
    let dest_shape = func.kinds.get(reg.0)?;
    if !matches!(
        dest_shape,
        ValueShape::Enum { .. } | ValueShape::Option(_) | ValueShape::Result(_, _)
    ) {
        return None;
    }
    let mut active: Option<usize> = None;
    for blk in &func.blocks {
        for op in &blk.operations {
            match op {
                Op::Make { dest, variant, .. } if *dest == reg => {
                    let (_, payload_shape) = ShapeLayout::variant_info(dest_shape, *variant)?;
                    let w = if super::is_niche_option(dest_shape) {
                        1
                    } else if let ValueShape::Enum { variants, .. } = dest_shape {
                        match payload_shape {
                            None => 1,
                            Some(ps) => 1 + super::enum_variant_inline_slots_in(variants, ps)?,
                        }
                    } else {
                        match payload_shape {
                            None => 1,
                            Some(ps) => 1 + slot_count(ps)?,
                        }
                    };
                    if active.is_some() {
                        return None;
                    }
                    active = Some(w);
                }
                _ => {
                    if celc_mir::nested::defined_register_iter(op).any(|d| d == reg) {
                        return None;
                    }
                }
            }
        }
    }
    active
}

thread_local! {
    #[allow(clippy::vec_box)]
    static TLS_PROC_JIT_RUNNERS: RefCell<Vec<Box<ProcJitRunner>>> = const { RefCell::new(Vec::new()) };
}

struct TlsFastRunners([std::cell::Cell<(u64, *mut ProcJitRunner)>; 4]);

impl TlsFastRunners {
    const fn new() -> Self {
        Self([
            std::cell::Cell::new((0, std::ptr::null_mut())),
            std::cell::Cell::new((0, std::ptr::null_mut())),
            std::cell::Cell::new((0, std::ptr::null_mut())),
            std::cell::Cell::new((0, std::ptr::null_mut())),
        ])
    }
}

impl Drop for TlsFastRunners {
    fn drop(&mut self) {
        for slot in &self.0 {
            let (_, p) = slot.replace((0, std::ptr::null_mut()));
            if !p.is_null() {
                unsafe { drop(Box::from_raw(p)) };
            }
        }
    }
}

thread_local! {
    static TLS_PRIMARY_RUNNER: TlsFastRunners = const { TlsFastRunners::new() };
}

#[inline(always)]
fn checkout_tls_runner(t_id: u64, scratch_words: usize, max_ckpt_words: usize) -> Box<ProcJitRunner> {
    if let Ok(Some(r)) = TLS_PRIMARY_RUNNER.try_with(|slots| {
        // 1. Exact `bound_table_id` hit (zero RefCell, zero re-bind even when main & spawn ping-pong!).
        for cell in &slots.0 {
            let (bt, p) = cell.get();
            if !p.is_null() && ((t_id != 0 && bt == t_id) || t_id == 0) {
                cell.set((0, std::ptr::null_mut()));
                return Some(unsafe { Box::from_raw(p) });
            }
        }
        None
    }) {
        return r;
    }
    if t_id != 0 {
        if let Ok(Some(r)) = TLS_PROC_JIT_RUNNERS.try_with(|pool| {
            let mut pool = pool.borrow_mut();
            pool.iter()
                .rposition(|r| r.bound_table_id == t_id)
                .map(|pos| pool.swap_remove(pos))
        }) {
            return r;
        }
    }
    if let Ok(Some(r)) = TLS_PRIMARY_RUNNER.try_with(|slots| {
        // Only pull an unbound slot (or full 4-slot eviction) so existing bound tables stay warm!
        let all_full = slots.0.iter().all(|c| !c.get().1.is_null());
        if all_full {
            let (_, p) = slots.0[3].replace((0, std::ptr::null_mut()));
            return Some(unsafe { Box::from_raw(p) });
        }
        None
    }) {
        return r;
    }
    TLS_PROC_JIT_RUNNERS
        .try_with(|pool| pool.borrow_mut().pop())
        .ok()
        .flatten()
        .unwrap_or_else(|| ProcJitRunner::new(scratch_words, max_ckpt_words))
}

struct RunnerCheckoutGuard {
    runner: Option<Box<ProcJitRunner>>,
    arenas_unmounted: bool,
}

impl Drop for RunnerCheckoutGuard {
    #[inline]
    fn drop(&mut self) {
        if let Some(mut runner) = self.runner.take() {
            if self.arenas_unmounted {
                runner.scrub_host_refs_only();
            } else {
                runner.scrub_turn();
            }
            if runner.bound_table_id == 0 {
                runner.unbind_table();
            }
            let bt = runner.bound_table_id;
            let leftover = TLS_PRIMARY_RUNNER
                .try_with(|slots| {
                    for cell in &slots.0 {
                        if cell.get().1.is_null() {
                            cell.set((bt, Box::into_raw(runner)));
                            return None;
                        }
                    }
                    Some(runner)
                })
                .unwrap_or(None);
            if let Some(runner) = leftover {
                let _ = TLS_PROC_JIT_RUNNERS.try_with(|pool| {
                    let mut pool = pool.borrow_mut();
                    if pool.len() < TLS_PROC_RUNNER_POOL_CAP {
                        pool.push(runner);
                    }
                });
            }
        }
    }
}

pub(crate) enum StacklessWakeup<'a> {
    None,
    Words(&'a [u64]),
    InlineSmallWords {
        slot_len: u8,
        active_len: u8,
        words: [u64; COMP_INLINE_WORDS],
        shape: &'a ValueShape,
        fast_plan: Option<FastMsgPlan>,
        slot_words: usize,
        prefix_tag: Option<u64>,
        total_words: usize,
    },
    UnboxedMsg {
        msg: UnboxedProcMsg,
        shape: &'a ValueShape,
        fast_plan: Option<FastMsgPlan>,
        slot_words: usize,
        prefix_tag: Option<u64>,
        total_words: usize,
    },
    ValueMsg {
        val: Value,
        shape: &'a ValueShape,
        prefix_tag: Option<u64>,
        total_words: usize,
    },
    GsCallServerExit {
        reason_text: String,
        total_words: usize,
    },
    IoBinaryOk {
        bytes: VmSharedBytes,
        #[allow(dead_code)]
        is_some_opt: bool,
    },
    IoBinVecOk {
        items: Vec<VmSharedBytes>,
    },
    IoUdpPacketOk {
        ip: String,
        port: u64,
        bytes: VmSharedBytes,
    },
    IoErr {
        err_text: String,
        total_words: usize,
    },
}

pub(crate) struct SingleFrameCkptIo<'a> {
    pub(crate) inline_words: &'a mut [u64],
    pub(crate) words_len: &'a mut u8,
    pub(crate) spill_words: &'a mut Vec<u64>,
}

impl SingleFrameCkptIo<'_> {
    #[inline]
    fn as_slice(&self) -> &[u64] {
        if *self.words_len == u8::MAX {
            self.spill_words.as_slice()
        } else {
            &self.inline_words[..*self.words_len as usize]
        }
    }

    #[inline]
    fn save(&mut self, ckpt: &[u64]) {
        if ckpt.len() <= self.inline_words.len() {
            self.inline_words[..ckpt.len()].copy_from_slice(ckpt);
            *self.words_len = ckpt.len() as u8;
            self.spill_words.clear();
        } else {
            self.spill_words.clear();
            self.spill_words.extend_from_slice(ckpt);
            *self.words_len = u8::MAX;
        }
    }
}

pub(crate) enum StacklessTurnExit {
    Completed(Option<Value>),
    Parked { resume_site: u16 },
    Yielded { resume_site: u16 },
    Failed(EvalError),
}

pub(crate) struct StacklessTurnReport {
    pub(crate) exit: StacklessTurnExit,
    pub(crate) fuel_used: u64,
    pub(crate) max_depth: usize,
    pub(crate) peak_memory_bytes: usize,
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(crate) fn run_stackless_proc_turn<FOut>(
    table: &StacklessProcTable,
    entry: &StacklessProcEntry,
    resume_site: u16,
    single_ckpt: &mut SingleFrameCkptIo<'_>,
    outer_multi_frames: &mut Vec<SavedCkptFrame>,
    actor_heap: &mut Option<Box<ActorJitHeap>>,
    wakeup: StacklessWakeup<'_>,
    quantum_budget: u64,
    max_depth: usize,
    max_memory_bytes: usize,
    max_output_bytes: usize,
    cancel: Option<&Arc<AtomicBool>>,
    deadline: Option<Instant>,
    host: &dyn DirectSendHost,
    take_output: FOut,
) -> StacklessTurnReport
where
    FOut: FnOnce(&[u8]),
{
    let runner_box =
        checkout_tls_runner(table.table_id, table.scratch.words(), entry.max_ckpt_words);
    let mut guard = RunnerCheckoutGuard { runner: Some(runner_box), arenas_unmounted: false };
    let runner = guard.runner.as_mut().unwrap();

    runner.bind_table(table, entry.max_ckpt_words);
    runner.pushed_ckpt.clear();

    // 1. Mount actor's persistent container heap in O(1) if present.
    if let Some(h) = actor_heap.as_mut() {
        h.mount_into_ctx(&mut runner.ctx);
    }

    let root_func = &table.funcs[entry.root_fn_id as usize];
    let depth_u64 = (max_depth.max(1)) as u64;
    let init_slice = quantum_budget.clamp(1, FUEL_SLICE as u64) as i64;
    {
        let ctx = &mut runner.ctx;
        ctx.proc_ckpt_len = 0;
        ctx.stackless_proc_mode = true;
        ctx.proc_allow_yield = false;
        ctx.proc_hibernate_gc = false;
        ctx.fault = FAULT_NONE;
        ctx.fuel_used = 0;
        ctx.quantum_limit = quantum_budget.max(1);
        ctx.slice_granted = init_slice;
        ctx.slice_fuel = init_slice;
        ctx.max_depth = depth_u64;
        ctx.peak_depth = depth_u64;
        ctx.call_rem_depth = depth_u64;
        ctx.scalar_next_depth = depth_u64;
        ctx.peak_heap_bytes = ctx.heap_bytes.max(root_func.frame_bytes);
        ctx.scalar_peak_bytes = 0;
        ctx.max_memory_bytes = max_memory_bytes;
        ctx.max_output_bytes = max_output_bytes;
        ctx.io_invocation = 1;
        ctx.io_ordinal = 0;

        ctx.table_point_host = Some(unsafe {
            std::mem::transmute::<&dyn DirectSendHost, &'static dyn DirectSendHost>(host)
        });
        if table.uses_pdict_or_tables {
            ctx.pdict_cell = host.pdict_cell().map(|c| unsafe {
                std::mem::transmute::<
                    &RefCell<Option<Box<crate::process_dict::Dictionary>>>,
                    &'static RefCell<Option<Box<crate::process_dict::Dictionary>>>,
                >(c)
            });
            ctx.sync_pdict_fast_ptr();
            ctx.table_slot_cell = host.table_slot_cell().map(|c| unsafe {
                std::mem::transmute::<
                    &RefCell<Option<crate::concurrent::TableSlot>>,
                    &'static RefCell<Option<crate::concurrent::TableSlot>>,
                >(c)
            });
            ctx.table_registry = host.table_registry_owner().map(|(owner, reg)| {
                (
                    owner,
                    unsafe {
                        std::mem::transmute::<
                            &crate::concurrent::Registry,
                            &'static crate::concurrent::Registry,
                        >(reg)
                    },
                )
            });
        }
        ctx.cancel_ptr = cancel.map_or(std::ptr::null(), |a| a.as_ref() as *const AtomicBool);
        ctx.has_deadline = deadline.is_some();
        if let Some(dl) = deadline {
            ctx.deadline = dl;
        }
    }

    // 2. Materialize wakeup reply payload directly into `runner.ctx.ret_slots` (using stack
    //    `[u64; 32]` buffer and the mounted `ActorJitHeap` so container messages do 0 mallocs!).
    let mut wakeup_err: Option<EvalError> = None;
    match wakeup {
        StacklessWakeup::None => {}
        StacklessWakeup::Words(rep) => {
            if !rep.is_empty() {
                runner.ctx.ret_slots[..rep.len()].copy_from_slice(rep);
            }
        }
        StacklessWakeup::InlineSmallWords {
            slot_len,
            active_len,
            ref words,
            shape,
            fast_plan,
            slot_words,
            prefix_tag,
            total_words,
        } => {
            let payload_off = match prefix_tag {
                Some(tag) => {
                    runner.ctx.ret_slots[0] = tag;
                    1
                }
                None => 0,
            };
            let pw_opt = if slot_words > 0 {
                Some(slot_words)
            } else {
                slot_count(shape)
            };
            if let Some(pw) = pw_opt {
                if payload_off + pw < total_words {
                    runner.ctx.ret_slots[payload_off + pw..total_words].fill(0);
                }
                let mut ret_buf = [0u64; COMP_INLINE_WORDS];
                let dst_ptr = runner.ctx.ret_slots.as_mut_ptr();
                if payload_off + pw <= runner.ctx.ret_slots.len() {
                    let dst_slice = unsafe {
                        std::slice::from_raw_parts_mut(dst_ptr.add(payload_off), pw)
                    };
                    if let Err(f) = unpack_inline_small_words_wakeup(
                        &mut runner.ctx,
                        fast_plan,
                        shape,
                        slot_len,
                        active_len,
                        words,
                        dst_slice,
                    ) {
                        wakeup_err = Some(f.into());
                    }
                } else if let Err(f) = unpack_inline_small_words_wakeup(
                    &mut runner.ctx,
                    fast_plan,
                    shape,
                    slot_len,
                    active_len,
                    words,
                    &mut ret_buf[..pw],
                ) {
                    wakeup_err = Some(f.into());
                }
            } else {
                wakeup_err = Some(EvalError::InvalidValue("invalid inline small wakeup shape".into()));
            }
        }
        StacklessWakeup::UnboxedMsg {
            msg,
            shape,
            fast_plan,
            slot_words,
            prefix_tag,
            total_words,
        } => {
            let payload_off = match prefix_tag {
                Some(tag) => {
                    runner.ctx.ret_slots[0] = tag;
                    1
                }
                None => 0,
            };
            let pw_opt = if slot_words > 0 {
                Some(slot_words)
            } else {
                slot_count(shape)
            };
            if let Some(pw) = pw_opt {
                if payload_off + pw < total_words {
                    runner.ctx.ret_slots[payload_off + pw..total_words].fill(0);
                }
                if let Some(plan) = fast_plan {
                    let mut tmp = [0u64; COMP_INLINE_WORDS];
                    if let Err(f) = runner.ctx.unpack_msg_fast(plan, msg, &mut tmp[..pw]) {
                        wakeup_err = Some(f.into());
                    } else {
                        runner.ctx.ret_slots[payload_off..payload_off + pw]
                            .copy_from_slice(&tmp[..pw]);
                    }
                } else if pw <= 32 {
                    let mut tmp = [0u64; 32];
                    if let Err(f) = runner.ctx.unpack_msg(shape, msg, &mut tmp[..pw]) {
                        wakeup_err = Some(f.into());
                    } else {
                        runner.ctx.ret_slots[payload_off..payload_off + pw]
                            .copy_from_slice(&tmp[..pw]);
                    }
                } else {
                    let mut tmp = vec![0u64; pw];
                    if let Err(f) = runner.ctx.unpack_msg(shape, msg, &mut tmp) {
                        wakeup_err = Some(f.into());
                    } else {
                        runner.ctx.ret_slots[payload_off..payload_off + pw].copy_from_slice(&tmp);
                    }
                }
            } else {
                wakeup_err = Some(EvalError::InvalidValue("invalid unboxed wakeup shape".into()));
            }
        }
        StacklessWakeup::ValueMsg {
            val,
            shape,
            prefix_tag,
            total_words,
        } => {
            runner.ctx.ret_slots[..total_words].fill(0);
            let payload_off = match prefix_tag {
                Some(tag) => {
                    runner.ctx.ret_slots[0] = tag;
                    1
                }
                None => 0,
            };
            if let Some(pw) = slot_count(shape) {
                if pw <= 32 {
                    let mut tmp = [0u64; 32];
                    if let Err(f) = runner.ctx.pack_value(shape, &val, &mut tmp[..pw]) {
                        wakeup_err = Some(f.into());
                    } else {
                        runner.ctx.ret_slots[payload_off..payload_off + pw]
                            .copy_from_slice(&tmp[..pw]);
                    }
                } else {
                    let mut tmp = vec![0u64; pw];
                    if let Err(f) = runner.ctx.pack_value(shape, &val, &mut tmp) {
                        wakeup_err = Some(f.into());
                    } else {
                        runner.ctx.ret_slots[payload_off..payload_off + pw].copy_from_slice(&tmp);
                    }
                }
            } else {
                wakeup_err = Some(EvalError::InvalidValue("invalid wakeup value shape".into()));
            }
        }
        StacklessWakeup::GsCallServerExit {
            reason_text,
            total_words,
        } => {
            runner.ctx.ret_slots[..total_words].fill(0);
            match runner.ctx.alloc_text(reason_text) {
                Ok(th) => {
                    runner.ctx.ret_slots[0] = 1;
                    runner.ctx.ret_slots[1] = 1;
                    runner.ctx.ret_slots[2] = th;
                }
                Err(f) => wakeup_err = Some(f.into()),
            }
        }
        StacklessWakeup::IoBinaryOk { bytes, is_some_opt: _ } => {
            match runner.ctx.alloc_binary(bytes) {
                Ok(bh) => {
                    runner.ctx.ret_slots[0] = 0;
                    runner.ctx.ret_slots[1] = bh;
                }
                Err(f) => wakeup_err = Some(f.into()),
            }
        }
        StacklessWakeup::IoBinVecOk { items } => {
            match runner.ctx.alloc_binary_vec(items) {
                Ok(vh) => {
                    runner.ctx.ret_slots[0] = 0;
                    runner.ctx.ret_slots[1] = vh;
                }
                Err(f) => wakeup_err = Some(f.into()),
            }
        }
        StacklessWakeup::IoUdpPacketOk { ip, port, bytes } => {
            match (runner.ctx.alloc_text(ip), runner.ctx.alloc_binary(bytes)) {
                (Ok(th), Ok(bh)) => {
                    runner.ctx.ret_slots[0] = 0;
                    runner.ctx.ret_slots[1] = th;
                    runner.ctx.ret_slots[2] = port;
                    runner.ctx.ret_slots[3] = bh;
                }
                (Err(f), _) | (_, Err(f)) => wakeup_err = Some(f.into()),
            }
        }
        StacklessWakeup::IoErr {
            err_text,
            total_words,
        } => {
            runner.ctx.ret_slots[..total_words].fill(0);
            match runner.ctx.alloc_text(err_text) {
                Ok(th) => {
                    runner.ctx.ret_slots[0] = 1;
                    runner.ctx.ret_slots[1] = th;
                }
                Err(f) => wakeup_err = Some(f.into()),
            }
        }
    }

    if let Some(err) = wakeup_err {
        if let Some(h) = actor_heap.as_mut() {
            h.unmount_from_ctx(&mut runner.ctx);
        }
        return StacklessTurnReport {
            exit: StacklessTurnExit::Failed(err),
            fuel_used: 1,
            max_depth: 1,
            peak_memory_bytes: root_func.frame_bytes,
        };
    }

    // 3. Prepare initial frame to run: pop innermost frame from `outer_multi_frames`
    //    (stored in true stack order `[outermost .. innermost]`), or load single-frame state.
    let (mut cur_fn_id, mut cur_site) = if let Some(inner) = outer_multi_frames.pop() {
        let s = inner.words.as_slice();
        let n = s.len();
        if n > runner.ckpt_storage.len() {
            runner.ckpt_storage = vec![0u64; n.next_power_of_two()].into_boxed_slice();
            runner.ctx.proc_ckpt_ptr = runner.ckpt_storage.as_mut_ptr();
        }
        if n > 0 {
            runner.ckpt_storage[..n].copy_from_slice(s);
        }
        (inner.fn_id, inner.site_id)
    } else {
        let saved_or_param_words = single_ckpt.as_slice();
        if resume_site == 0 {
            let n = saved_or_param_words.len();
            runner.ctx.arg_slots[..n].copy_from_slice(saved_or_param_words);
        } else {
            let n = saved_or_param_words.len();
            if n > 0 {
                runner.ckpt_storage[..n].copy_from_slice(saved_or_param_words);
            }
        }
        (entry.root_fn_id, resume_site)
    };

    // 4. Multi-Frame Continuation Driver Loop: executes innermost frame, and whenever an
    //    inner frame returns `0` (`Completed`) with its return value in `ret_slots`,
    //    immediately pops and resumes the waiting caller frame in the same turn!
    let raw_status = loop {
        let rem_depth = depth_u64.saturating_sub(outer_multi_frames.len() as u64);
        if rem_depth == 0 {
            runner.ctx.fault = FAULT_DEPTH;
            break FAULT_DEPTH as i32;
        }
        runner.ctx.max_depth = rem_depth;
        runner.ctx.peak_depth = runner.ctx.peak_depth.min(rem_depth);
        runner.ctx.call_rem_depth = rem_depth;
        runner.ctx.scalar_next_depth = rem_depth;
        let fn_meta = &table.funcs[cur_fn_id as usize];
        runner.ctx.proc_resume_site = u32::from(cur_site);
        runner.ctx.proc_ckpt_len = 0;
        runner.ctx.stack_plan = unsafe {
            std::mem::transmute::<&stack::StackPlan, &'static stack::StackPlan>(
                fn_meta.native_stack.as_ref(),
            )
        };
        let st = if fn_meta.acyclic_stack_ok {
            runner.ctx.stack_floor = 0;
            unsafe { (fn_meta.trampoline)(&mut runner.ctx, rem_depth) }
        } else {
            let avail = stacker::remaining_stack().unwrap_or(512 * 1024);
            fn_meta
                .native_stack
                .run(&mut runner.ctx, fn_meta.trampoline, avail)
        };
        if st == 0 && runner.ctx.fault == FAULT_NONE {
            if let Some(caller) = outer_multi_frames.pop() {
                let s = caller.words.as_slice();
                let n = s.len();
                if n > runner.ckpt_storage.len() {
                    runner.ckpt_storage = vec![0u64; n.next_power_of_two()].into_boxed_slice();
                    runner.ctx.proc_ckpt_ptr = runner.ckpt_storage.as_mut_ptr();
                }
                if n > 0 {
                    runner.ckpt_storage[..n].copy_from_slice(s);
                }
                cur_fn_id = caller.fn_id;
                cur_site = caller.site_id;
                continue;
            }
        } else {
            let st_u8 = st as u8;
            let is_suspend = (st_u8 == STATUS_PROC_PARKED || st_u8 == STATUS_PROC_YIELDED)
                && runner.ctx.fault == FAULT_NONE;
            if !is_suspend && !outer_multi_frames.is_empty() {
                let fcode = if runner.ctx.fault != FAULT_NONE {
                    runner.ctx.fault as u8
                } else {
                    st_u8
                };
                // First locate whether any outer continuation frame has a `site_fault_resume` handler
                // BEFORE mutating `runner.ctx` via `cel_jit_classify_fault`.
                let handler_pos = outer_multi_frames.iter().rposition(|caller| {
                    table
                        .funcs
                        .get(caller.fn_id as usize)
                        .and_then(|cm| cm.site_fault_resume.get((caller.site_id as usize).saturating_sub(1)))
                        .copied()
                        .unwrap_or(u16::MAX)
                        != u16::MAX
                });
                if let Some(pos) = handler_pos {
                    if super::cel_jit_classify_fault(&mut runner.ctx, fcode) != 0 {
                        outer_multi_frames.truncate(pos + 1);
                        let caller = outer_multi_frames.pop().unwrap();
                        let f_site = table.funcs[caller.fn_id as usize].site_fault_resume
                            [(caller.site_id as usize).saturating_sub(1)];
                        runner.pushed_ckpt.clear();
                        let s = caller.words.as_slice();
                        let n = s.len();
                        if n > runner.ckpt_storage.len() {
                            runner.ckpt_storage = vec![0u64; n.next_power_of_two()].into_boxed_slice();
                            runner.ctx.proc_ckpt_ptr = runner.ckpt_storage.as_mut_ptr();
                        }
                        if n > 0 {
                            runner.ckpt_storage[..n].copy_from_slice(s);
                        }
                        cur_fn_id = caller.fn_id;
                        cur_site = f_site;
                        continue;
                    }
                }
            }
        }
        break st;
    };

    let tail = (runner.ctx.slice_granted as i128 - runner.ctx.slice_fuel as i128).max(0) as u64;
    let fuel_used = runner.ctx.fuel_used.saturating_add(tail).max(1);
    let max_depth_used = depth_u64.saturating_sub(runner.ctx.peak_depth).max(1) as usize;
    let peak_memory_bytes = runner
        .ctx
        .peak_heap_bytes
        .max(runner.ctx.heap_bytes)
        .max(root_func.frame_bytes);

    if !runner.ctx.output.is_empty() {
        take_output(&runner.ctx.output);
        runner.ctx.output.clear();
    }

    let status_u8 = raw_status as u8;
    let is_parked = status_u8 == STATUS_PROC_PARKED && runner.ctx.fault == FAULT_NONE;
    let is_yielded = status_u8 == STATUS_PROC_YIELDED && runner.ctx.fault == FAULT_NONE;

    if is_parked || is_yielded {
        let single_site: u16;
        let single_len: usize;

        if runner.pushed_ckpt.frames.is_empty() && outer_multi_frames.is_empty() {
            // Fast single-frame root suspend (`depth == 1`, zero `SavedCkptFrame` allocation!).
            single_len = runner.ctx.proc_ckpt_len as usize;
            single_site = runner.ctx.proc_resume_site as u16;
        } else {
            single_len = 0;
            single_site = u16::MAX;
            if runner.pushed_ckpt.frames.is_empty() {
                let n = runner.ctx.proc_ckpt_len as usize;
                outer_multi_frames.push(SavedCkptFrame {
                    fn_id: cur_fn_id,
                    site_id: runner.ctx.proc_resume_site as u16,
                    words: CkptWords::from_slice(&runner.ckpt_storage[..n]),
                });
            } else {
                // `pushed_ckpt.frames` was recorded `[innermost .. outermost]` during unwind;
                // push in reverse onto `outer_multi_frames` so `outer_multi_frames` remains
                // `[outermost .. innermost]` in place without reallocating!
                for &(fid, sid, start, len) in runner.pushed_ckpt.frames.iter().rev() {
                    let s = start as usize;
                    let e = s + (len as usize);
                    outer_multi_frames.push(SavedCkptFrame {
                        fn_id: fid,
                        site_id: sid,
                        words: CkptWords::from_slice(&runner.pushed_ckpt.words[s..e]),
                    });
                }
                runner.pushed_ckpt.clear();
            }
        }

        // 5. Run Static-Root Watermark Mark-Compact GC if handle count crossed threshold
        //    or `erlang:hibernate` requested shrink-to-fit compaction!
        let force_shrink = runner.ctx.proc_hibernate_gc;
        runner.ctx.proc_hibernate_gc = false;
        let has_any_heap = ActorJitHeap::ctx_has_any_heap(&runner.ctx);
        let site_has_roots = |fid: u16, sid: u16| -> bool {
            table
                .funcs
                .get(fid as usize)
                .and_then(|fm| fm.sites.get((sid as usize).saturating_sub(1)))
                .is_some_and(|sm| !sm.root_ranges.is_empty())
        };
        let any_live_roots = if outer_multi_frames.is_empty() {
            site_has_roots(entry.root_fn_id, single_site)
        } else {
            outer_multi_frames
                .iter()
                .any(|f| site_has_roots(f.fn_id, f.site_id))
        };
        if has_any_heap && any_live_roots {
            let cur_handles = SlimActorHeap::ctx_total_handles(&runner.ctx);
            let thresh = actor_heap
                .as_ref()
                .map_or(INITIAL_GC_HANDLE_THRESHOLD, |h| h.gc_threshold() as usize);
            let first_park_compact =
                is_parked && !actor_heap.as_ref().is_some_and(|h| h.init_compacted());
            let do_shrink = force_shrink || first_park_compact;
            if do_shrink || cur_handles > thresh {
                let live_handles = if outer_multi_frames.is_empty() {
                    let root_slices = vec![(
                        entry.root_fn_id,
                        single_site,
                        &mut runner.ckpt_storage[..single_len],
                    )];
                    compact_ctx_from_frame_roots(&mut runner.ctx, table, root_slices, do_shrink)
                } else {
                    let root_slices: Vec<(u16, u16, &mut [u64])> = outer_multi_frames
                        .iter_mut()
                        .map(|f| (f.fn_id, f.site_id, f.words.as_mut_slice()))
                        .collect();
                    compact_ctx_from_frame_roots(&mut runner.ctx, table, root_slices, do_shrink)
                };
                let next_thresh =
                    (live_handles.saturating_mul(2)).clamp(INITIAL_GC_HANDLE_THRESHOLD, u32::MAX as usize) as u32;
                if SlimActorHeap::ctx_has_any_heap(&runner.ctx) {
                    let h = actor_heap.get_or_insert_with(|| Box::new(SlimActorHeap::new_empty()));
                    h.set_gc_threshold(next_thresh);
                    if force_shrink {
                        h.set_hot_active(false);
                    }
                    if is_parked {
                        h.set_init_compacted(true);
                    }
                    h.unmount_from_ctx(&mut runner.ctx);
                    guard.arenas_unmounted = true;
                } else {
                    *actor_heap = None;
                }
            } else {
                let h = actor_heap.get_or_insert_with(|| Box::new(SlimActorHeap::new_empty()));
                if !h.hot_active() && h.init_compacted() {
                    // First wake-up (e.g. 1-shot AOE burst) stays unpaired (0 mallocs); arm hot_active
                    // so the 2nd+ wake-up pairs O(1) headers for sub-700ns hot RTT loops!
                    h.set_hot_active(true);
                    let keep_prev = h.hot_active();
                    h.set_hot_active(false);
                    h.unmount_from_ctx(&mut runner.ctx);
                    h.set_hot_active(keep_prev);
                } else {
                    h.unmount_from_ctx(&mut runner.ctx);
                }
                guard.arenas_unmounted = true;
            }
        } else {
            *actor_heap = None;
        }

        if outer_multi_frames.is_empty() {
            single_ckpt.save(&runner.ckpt_storage[..single_len]);
            if force_shrink && *single_ckpt.words_len == u8::MAX {
                single_ckpt.spill_words.shrink_to_fit();
            }
        } else {
            *single_ckpt.words_len = 0;
            single_ckpt.spill_words.clear();
            if force_shrink {
                single_ckpt.spill_words.shrink_to_fit();
                outer_multi_frames.shrink_to_fit();
            }
        }

        let exit = if is_parked {
            StacklessTurnExit::Parked {
                resume_site: single_site,
            }
        } else {
            StacklessTurnExit::Yielded {
                resume_site: single_site,
            }
        };
        return StacklessTurnReport {
            exit,
            fuel_used,
            max_depth: max_depth_used,
            peak_memory_bytes,
        };
    }

    let exit = if raw_status == 0 && runner.ctx.fault == FAULT_NONE {
        let mut ret_err: Option<EvalError> = None;
        let ret_val = if let Some(res_shape) = &entry.result_shape {
            runner.ctx.sync_text_fast();
            if !runner.ctx.vecs.is_empty() {
                vec::sync_all_vec_lens(&mut runner.ctx);
            }
            if runner.ctx.binaries.len() > 0 {
                binary::sync_all_binary_lens(&mut runner.ctx);
            }
            match decode_entry_value(&runner.ctx, res_shape, &runner.ctx.ret_slots) {
                Some((v, _)) => Some(v),
                None => {
                    ret_err = Some(EvalError::InvalidValue(
                        "failed to decode stackless main result".into(),
                    ));
                    None
                }
            }
        } else {
            None
        };
        *actor_heap = None;
        outer_multi_frames.clear();
        match ret_err {
            Some(e) => StacklessTurnExit::Failed(e),
            None => StacklessTurnExit::Completed(ret_val),
        }
    } else {
        *actor_heap = None;
        outer_multi_frames.clear();
        let fault_code = if runner.ctx.fault != FAULT_NONE {
            runner.ctx.fault
        } else {
            raw_status as u32
        };
        let err = match fault_code {
            FAULT_ARITHMETIC => EvalError::Runtime(Fault::Arithmetic),
            FAULT_WRONG_VARIANT => EvalError::Runtime(Fault::WrongVariant),
            FAULT_TRAP => EvalError::Runtime(Fault::ExplicitTrap),
            FAULT_DEPTH => EvalError::DepthExceeded,
            FAULT_CANCELLED => EvalError::Cancelled,
            FAULT_DEADLINE => EvalError::DeadlineExceeded,
            FAULT_MEMORY => EvalError::MemoryExceeded,
            FAULT_BOUNDS => {
                EvalError::InvalidValue("sequence index out of bounds".into())
            }
            FAULT_INVALID_VALUE => {
                EvalError::InvalidValue("invalid value in stackless JIT process".into())
            }
            FAULT_EXIT | FAULT_THROW | FAULT_USER_RAISE => {
                let cls = celc_mir::atom::AtomId::from_raw(runner.ctx.exc_class)
                    .map_or("error", |a| a.as_str())
                    .to_owned();
                let rsn = celc_mir::atom::AtomId::from_raw(runner.ctx.exc_reason_atom)
                    .map_or("badarg", |a| a.as_str())
                    .to_owned();
                EvalError::Runtime(Fault::Exception { class: cls, reason: rsn }).normalize_uncaught_top_level()
            }
            FAULT_OUTPUT => EvalError::OutputExceeded,
            FAULT_CODEC => {
                EvalError::InvalidValue(runner.ctx.codec_error.take().unwrap_or_default())
            }
            FAULT_HOST_CALL => {
                EvalError::InvalidPlan(runner.ctx.codec_error.take().unwrap_or_default())
            }
            FAULT_BRIDGE => runner
                .ctx
                .bridge_error
                .take()
                .unwrap_or(EvalError::Runtime(Fault::ExplicitTrap)),
            _ => EvalError::Runtime(Fault::ExplicitTrap),
        };
        StacklessTurnExit::Failed(err)
    };

    StacklessTurnReport {
        exit,
        fuel_used,
        max_depth: max_depth_used,
        peak_memory_bytes,
    }
}

#[cfg(test)]
mod wave6_tests {
    use super::*;
    use crate::owned_async::DirectArgs;
    use celc_mir::ordered_map::OrderedMap;

    #[test]
    fn wave6a_6c_6d_slim_heap_128b_o1_mount_p0_9_and_flat_envelope_p0_10() {
        // 1. P1-1 physical layout checks
        assert_eq!(std::mem::size_of::<VecArena>(), 24);
        assert_eq!(std::mem::size_of::<MapArena>(), 24);
        assert!(std::mem::size_of::<SlimActorHeap>() <= 128);
        assert!(std::mem::size_of::<SlimDataArenas>() <= 96);

        // 2. TaggedColdPtr 4-tier lifecycle (00 -> 01 -> 11 & 00 -> 10 -> 00)
        let mut heap = SlimActorHeap::new_empty();
        assert_eq!(heap.cold.tag(), COLD_TAG_EMPTY);
        heap.set_overflow_words(&[101, 202, 303], false);
        assert_eq!(heap.cold.tag(), COLD_TAG_OVERFLOW_ONLY);
        assert_eq!(heap.overflow_words(), &[101, 202, 303]);
        heap.set_overflow_words(&[], true);
        assert_eq!(heap.cold.tag(), COLD_TAG_EMPTY);

        let mut bin_runner = checkout_tls_runner(0, 64, 64);
        bin_runner.ctx.max_memory_bytes = 64 * 1024 * 1024;
        let b0 = bin_runner
            .ctx
            .alloc_binary(VmSharedBytes::from(b"single-cold-bin".to_vec()))
            .unwrap();
        assert_eq!(b0, 0);
        heap.unmount_from_ctx(&mut bin_runner.ctx);
        assert_eq!(heap.cold.tag(), COLD_TAG_SINGLE_BIN0);
        heap.mount_into_ctx(&mut bin_runner.ctx);
        assert_eq!(bin_runner.ctx.binaries.len(), 1);
        assert_eq!(bin_runner.ctx.binaries[0].as_slice(), b"single-cold-bin");

        // 3. P0-9 share-transition write-cap zeroing on Text fast handle
        let th = bin_runner.ctx.alloc_text(String::from("hello")).unwrap();
        bin_runner.ctx.text_fast_handle = th;
        bin_runner.ctx.text_fast_len = 5;
        bin_runner.ctx.text_fast_cap = 32;
        let shared_arc = text::export_shared_arc(&mut bin_runner.ctx, th).unwrap();
        assert_eq!(shared_arc.as_str(), "hello");
        assert_eq!(
            bin_runner.ctx.text_fast_cap, 0,
            "P0-9: export_shared_arc must disarm text_fast_cap"
        );

        let mut sender_runner = checkout_tls_runner(0, 64, 64);
        sender_runner.ctx.max_memory_bytes = 64 * 1024 * 1024;
        let sender = &mut sender_runner.ctx;

        // 4. Dirty-bit O(1) mount/unmount & P0-10 FlatEnvelope single-slab zero-copy CoW isolation
        let elem_u64 = ValueShape::U64;
        let vec_shape = ValueShape::Vector(Box::new(elem_u64.clone()));
        let slice_shape = ValueShape::Slice(Box::new(elem_u64));
        let multi_val_shape = ValueShape::Struct {
            name: "Pair".into(),
            fields: vec![
                ("a".into(), ValueShape::U64),
                ("b".into(), ValueShape::U64),
            ],
        };
        let map_shape = ValueShape::Map(Box::new(ValueShape::Struct {
            name: "__cel_map_entry".into(),
            fields: vec![
                ("key".into(), ValueShape::U64),
                ("value".into(), multi_val_shape),
            ],
        }));
        let cold_payload_shape = ValueShape::Struct {
            name: "Wide6".into(),
            fields: (0..6)
                .map(|i| (format!("f{i}"), ValueShape::U64))
                .collect(),
        };
        let cold_enum_shape = ValueShape::Enum {
            name: "Asym".into(),
            variants: vec![
                ("Hot".into(), Some(ValueShape::U64)),
                ("Cold".into(), Some(cold_payload_shape)),
            ],
        };
        let msg_shape = ValueShape::Struct {
            name: "MixedEnvelope".into(),
            fields: vec![
                ("bin".into(), ValueShape::Binary),
                ("vec".into(), vec_shape),
                ("sl".into(), slice_shape),
                ("mp".into(), map_shape),
                ("en".into(), cold_enum_shape),
            ],
        };

        let mp_entries = OrderedMap::try_from_unique_iter(
            1000,
            (0..1000u64).map(|k| {
                Some((
                    Value::U64(k),
                    Value::Record(vec![Value::U64(k * 3), Value::U64(k * 7 + 1)]),
                ))
            }),
        )
        .expect("build 1000-entry OrderedMap");
        let wide_fields = (0..6u64).map(|i| Value::U64(900 + i)).collect::<Vec<_>>();
        let orig_val = Value::Record(vec![
            Value::bytes(b"payload-bytes".to_vec()),
            Value::Vector {
                elements: (0..16u64).map(Value::U64).collect(),
                capacity: 16,
            },
            Value::Slice(vec![Value::U64(11), Value::U64(22), Value::U64(33)]),
            Value::Map(mp_entries),
            Value::Variant {
                tag: 1,
                payload: Some(Box::new(Value::Record(wide_fields))),
            },
        ]);

        let n_slots = super::super::slot_count(&msg_shape).expect("MixedEnvelope slots");
        assert_eq!(n_slots, 7); // bin(1) + vec(1) + sl(2) + mp(1) + en(2)
        let mut slots = Vec::with_capacity(n_slots);
        super::super::encode_entry_value(sender, &msg_shape, &orig_val, &mut slots)
            .expect("encode MixedEnvelope");
        assert_eq!(slots.len(), n_slots);

        let mut actor_heap = SlimActorHeap::new_empty();
        actor_heap.unmount_from_ctx(sender);
        assert_eq!(actor_heap.vecs.len(), 3);
        assert_eq!(actor_heap.maps.len(), 1);
        actor_heap.mount_into_ctx(sender);

        // Export into single-slab FlatEnvelope via ProcJitWordCodec::pack_msg
        let env = sender
            .pack_msg(&msg_shape, &slots)
            .expect("export MixedEnvelope to FlatEnvelope");
        let UnboxedProcMsg::Composite(ref comp_handle) = env else {
            panic!("expected FlatEnvelope Composite");
        };
        assert_eq!(comp_handle.get().maps.len(), 1);
        assert!(
            matches!(comp_handle.get().maps[0], UnboxedMapData::SharedMulti { .. }),
            "1K flat Pair map must transfer via O(1) zero-copy SharedMulti without 2001 Vec allocs"
        );
        // P0-10: sender writable fast-caps on shared Vec and shared Multi map must now be 0!
        let vec_h = slots[1] as usize;
        let map_h = slots[4] as usize;
        assert_eq!(
            sender.vec_headers[vec_h].fast_cap, 0,
            "P0-10: sender vec_headers.fast_cap must be 0 after zero-copy FlatEnvelope share"
        );
        assert_eq!(
            sender.map_scalar_headers[map_h].writable_cap, 0,
            "P0-10: sender map writable_cap must be 0 after zero-copy FlatEnvelope share"
        );

        // Mutate sender's Vec and Map after sending — must CoW-detach and leave FlatEnvelope intact!
        vec::jit_vec_push1(sender, vec_h as u64, 999_999, 0);
        map::jit_map_put_1x2(sender, map_h as u64, 0, 0, 777_777, 888_888);

        // Also test FlatMsgDesc::Envelope / FlatJitPayload::pack + unpack_args_into_ctx + into_direct_args (#8)
        let mut flat_sender_runner = checkout_tls_runner(0, 64, 64);
        flat_sender_runner.ctx.max_memory_bytes = 64 * 1024 * 1024;
        let mut arg_vec = Vec::with_capacity(n_slots);
        super::super::encode_entry_value(
            &mut flat_sender_runner.ctx,
            &msg_shape,
            &orig_val,
            &mut arg_vec,
        )
        .expect("encode into arg_vec");
        flat_sender_runner.ctx.arg_slots[..n_slots].copy_from_slice(&arg_vec);
        let payload_args = vec![(msg_shape.clone(), 0..n_slots)];
        let fdesc = super::super::flat_msg::FlatMsgDesc::compile(&payload_args)
            .expect("FlatMsgDesc::compile must support MixedEnvelope via FlatDescKind::Envelope");
        assert!(matches!(
            fdesc.kind,
            super::super::flat_msg::FlatDescKind::Envelope { .. }
        ));
        let mut fpayload = super::super::flat_msg::FlatJitPayload::pack(
            &mut flat_sender_runner.ctx,
            &fdesc,
            &payload_args,
        )
        .expect("FlatJitPayload::pack Envelope");
        let mut flat_receiver_runner = checkout_tls_runner(0, 64, 64);
        flat_receiver_runner.ctx.max_memory_bytes = 64 * 1024 * 1024;
        flat_receiver_runner.ctx.arg_slots[..n_slots].fill(0);
        assert!(
            fpayload
                .envelope
                .as_mut()
                .expect("FlatKind::Envelope payload")
                .clone()
                .unpack_args_into_ctx(&mut flat_receiver_runner.ctx, &fdesc.arg_shapes, 0),
            "unpack FlatEnvelope into receiver JitContext"
        );
        let (flat_decoded, _) = super::super::decode_entry_value(
            &flat_receiver_runner.ctx,
            &msg_shape,
            &flat_receiver_runner.ctx.arg_slots[..n_slots],
        )
        .expect("decode FlatJitPayload Envelope");
        assert_eq!(flat_decoded, orig_val);
        let DirectArgs::One(direct_val) = (*fpayload).into_direct_args() else {
            panic!("expected DirectArgs::One from FlatJitPayload::into_direct_args");
        };
        assert_eq!(direct_val, orig_val);

        // Import FlatEnvelope into fresh receiver JitContext and verify 100% bit-exact value
        let mut recv_runner = checkout_tls_runner(0, 64, 64);
        recv_runner.ctx.max_memory_bytes = 64 * 1024 * 1024;
        let mut recv_slots = vec![0u64; n_slots];
        recv_runner
            .ctx
            .unpack_msg(&msg_shape, env, &mut recv_slots)
            .expect("unpack MixedEnvelope on receiver");
        let (decoded, used) =
            super::super::decode_entry_value(&recv_runner.ctx, &msg_shape, &recv_slots)
                .expect("decode MixedEnvelope on receiver");
        assert_eq!(used, n_slots);
        assert_eq!(decoded, orig_val);
    }
}
