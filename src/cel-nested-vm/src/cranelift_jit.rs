//! In-process Tier 1 Cranelift JIT compiler for pure scalar/flat-struct/sum MIR.
//!
//! Compiles verified `celc_mir::nested::Function` graphs directly to native
//! machine code inside the process using Cranelift, with:
//! - Inlined reduction checks at function entries and charged loop headers.
//!   The native guest ABI carries the remaining slice between functions and
//!   synchronizes with `JitContext` at metered imports. `jit_safepoint` enforces
//!   exact fuel limits, cancellation (`AtomicBool`), and `Instant` deadlines.
//! - Guest call depth, peak depth and on-demand physical stack growth.
//! - Checked integer arithmetic (overflow, div-by-zero, shift >= 64) and
//!   checked sum extraction (`Fault::WrongVariant`) without UB or traps.
//! - In-process compilation without an external toolchain. Cached entries and
//!   their module owners live with the prepared program.

use std::collections::HashMap;
use std::mem::{offset_of, size_of};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use cranelift_codegen::ir::types;
use cranelift_codegen::settings::{self, Configurable};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{FuncId, Linkage, Module};
use celc_mir::nested::{BasicBlock, Binary, Exit, Function, Op, Unary};
use celc_mir::sum_layout::{FloatKind, FloatValue, SumVariant, Value, ValueShape, WideValue};
use celc_parser::wide::WideInt;

use crate::eval::{Error, Options, Outcome, Stats};
use crate::Fault;

mod arena;
use arena::{Arena, ArenaVec};
#[path = "cranelift_jit/binary.rs"]
pub(crate) mod binary;
#[path = "cranelift_jit/branches.rs"]
mod branches;
#[path = "cranelift_jit/codecs.rs"]
mod codecs;
#[path = "cranelift_jit/fiber.rs"]
pub(crate) mod fiber;
#[path = "cranelift_jit/proc_stackless.rs"]
pub(crate) mod proc_stackless;
mod shared_fast_ops;
#[path = "cranelift_jit/heap_cells.rs"]
mod heap_cells;
mod host_heap;
mod host_call;
#[path = "cranelift_jit/json_tape.rs"]
mod json_tape;
#[path = "cranelift_jit/term_arena.rs"]
mod term_arena;
pub(crate) fn is_host_call(name: &str) -> bool {
    !celc_async_mir::owned::is_direct_send(name)
        && (print_builtin_kind(name).is_some()
            || name == celc_mir::nested::STACKTRACE
            || name == celc_mir::nested::CODE_APPLY
            || host_call::recognizes(name))
}
mod slots;
mod stack;
#[path = "cranelift_jit/lower.rs"]
mod lower;
pub(crate) use lower::inline_scalar_leaf;
mod fuel_register;
#[path = "cranelift_jit/flat_msg.rs"]
pub(crate) mod flat_msg;
#[path = "cranelift_jit/map.rs"]
mod map;
#[path = "cranelift_jit/ops.rs"]
mod ops;
pub(crate) use ops::{lower_int_binary, lower_narrow_binary};
mod phi;
#[path = "cranelift_jit/text.rs"]
mod text;
#[path = "cranelift_jit/vec.rs"]
mod vec;
mod sequence_views;
mod fp_matmul;
mod linear_recursion;
mod reverse_scan;
mod scalar_subtrees;
#[cfg(test)]
#[path = "cranelift_jit/tests.rs"]
mod tests;

/// Fuel granted per safepoint slice (balances loop speed vs cancel latency).
const FUEL_SLICE: i64 = crate::MAX_SLICE_BUDGET as i64;

pub(super) const FAULT_NONE: u32 = 0;
pub(super) const FAULT_ARITHMETIC: u32 = 1;
pub(super) const FAULT_WRONG_VARIANT: u32 = 2;
pub(super) const FAULT_TRAP: u32 = 3;
pub(super) const FAULT_QUANTUM: u32 = 4;
pub(super) const FAULT_DEPTH: u32 = 5;
pub(super) const FAULT_CANCELLED: u32 = 6;
pub(super) const FAULT_DEADLINE: u32 = 7;
pub(super) const FAULT_MEMORY: u32 = 8;
pub(super) const FAULT_INVALID_VALUE: u32 = 9;
pub(super) const FAULT_OUTPUT: u32 = 10;
const FAULT_CODEC: u32 = 11;
const FAULT_HOST_CALL: u32 = 12;
pub(super) const FAULT_BRIDGE: u32 = 13;
pub(super) const FAULT_BOUNDS: u32 = 14;
pub(super) const FAULT_EXIT: u32 = 15;
pub(super) const FAULT_THROW: u32 = 16;
pub(super) const FAULT_USER_RAISE: u32 = 17;
pub(crate) const STATUS_PROC_PARKED: u8 = 250;
pub(crate) const STATUS_PROC_YIELDED: u8 = 251;

pub(crate) trait ResumableCalleeHost {
    fn call_resumable(
        &self,
        callee: &str,
        args: &[Value],
        options: Options,
        caller_frames: Vec<crate::owned_async::FrameLocation>,
    ) -> Outcome;
}

pub(super) fn print_builtin_kind(name: &str) -> Option<u8> {
    match name {
        "print" => Some(0),
        "print_i64" => Some(1),
        "print_u64" => Some(2),
        "print_bool" => Some(3),
        _ => None,
    }
}

/// Per-invocation runtime state passed to every JIT function as its first arg.
/// Hot/cold cache-line-grouped per-invocation runtime state passed to every JIT
/// function as its first arg (`r0` / `rdi`).
///
/// Layout discipline:
/// - Cache lines 0–1 (bytes 0..128, x86-64 `disp8` immediate range): prologue/loop
///   budget, stack/depth, fault, memory accounting, and atomic/container fast pointers.
/// - Cache lines 2–4 (bytes 128..320): remaining JIT-accessed inline pointers/lengths
///   (heap cells, cons cells, host cells, text fast buffer, scratch handles).
/// - Tail (cold): Rust-only pools, arenas, `IndexSet`/`HashMap`, caches, and error state.
#[repr(C)]
#[derive(Clone, Copy)]
pub(in crate::cranelift_jit) struct AtomicCacheSlot {
    pub id: u64,
    pub closed_ptr: *const u8,
    pub val_ptr: *const u64,
    pub _pad: u64,
}
const _: () = assert!(size_of::<AtomicCacheSlot>() == 32);
// SAFETY: Raw pointers inside `AtomicCacheSlot` are dereferenced only while the
// matching `TableSlot` (`Arc<SlotEntry<Resource>>`) is pinned in `atomic_cache_pins`
// on the owning single-threaded `JitContext`.
unsafe impl Send for AtomicCacheSlot {}
unsafe impl Sync for AtomicCacheSlot {}

pub(in crate::cranelift_jit) static EMPTY_ATOMIC_SLOT: AtomicCacheSlot = AtomicCacheSlot {
    id: 0,
    closed_ptr: std::ptr::null(),
    val_ptr: std::ptr::null(),
    _pad: 0,
};

#[repr(C)]
pub(super) struct JitContext<'a> {
    // --- Hot Tier 1 (bytes 0..128: single-byte disp8 in x86-64 JIT code) ---
    pub slice_fuel: i64,
    stack_floor: u64,
    pub peak_depth: u64,
    pub(in crate::cranelift_jit) call_rem_depth: u64,
    pub fault: u32,
    _pad: u32,
    /// Includes live logical guest frames, invocation arenas and ABI scratch.
    pub heap_bytes: usize,
    pub max_memory_bytes: usize,
    peak_heap_bytes: usize,
    // The currently executing scalar self-recursive tree cannot call out or
    // allocate. Its next new depth starts exactly one frame below its peak.
    scalar_next_depth: u64,
    scalar_peak_bytes: usize,
    pub(in crate::cranelift_jit) atomic_cache_ptr: *const AtomicCacheSlot,
    pub(in crate::cranelift_jit) atomic_cache_mask: u64,
    vec_headers_ptr: *const vec::JitVecHeader,
    map_scalar_headers_ptr: *const map::ScalarMapHeader,
    binary_headers_ptr: *const vec::VecHeader<u8>,

    // --- Hot Tier 2 (remaining JIT-dereferenced pointers, lengths, scratch) ---
    binary_caps_ptr: *const u64,
    pub(in crate::cranelift_jit) heap_inline_ptr: *mut [u64; 4],
    pub(in crate::cranelift_jit) heap_meta_ptr: *mut u8,
    pub(in crate::cranelift_jit) heap_cells_len: u64,
    pub(in crate::cranelift_jit) heap_cells_cap: u64,
    pub(in crate::cranelift_jit) heap_pure_prefix: u64,
    pub(in crate::cranelift_jit) heap_pure_cap: u64,
    pub(in crate::cranelift_jit) heap_pure_base_len: u64,
    pub(in crate::cranelift_jit) cons_cells_ptr: *mut [u64; 2],
    pub(in crate::cranelift_jit) cons_bytes_len: u64,
    pub(in crate::cranelift_jit) cons_bytes_cap: u64,
    pub(in crate::cranelift_jit) cons_bytes_base: u64,
    pub(in crate::cranelift_jit) host_cells_ptr: *mut host_heap::FastHostCell,
    pub(in crate::cranelift_jit) host_cells_len: usize,
    pub(in crate::cranelift_jit) host_cells_cap: usize,
    pub(in crate::cranelift_jit) text_fast_handle: u64,
    pub(in crate::cranelift_jit) text_fast_ptr: *mut u8,
    pub(in crate::cranelift_jit) text_fast_len: u64,
    pub(in crate::cranelift_jit) text_fast_cap: u64,
    pub(in crate::cranelift_jit) scratch_vec_handle: u64,
    pub(in crate::cranelift_jit) scratch_vec_slots: u32,
    pub(in crate::cranelift_jit) scratch_vec_slots2: u32,
    pub(in crate::cranelift_jit) scratch_vec_handle2: u64,
    pub wide_tmp: [u64; 2],

    // --- Warm/Cold Rust-side control, pools, and arenas ---
    arg_slots: slots::Slots<'a>,
    ret_slots: slots::Slots<'a>,
    vec_tmp: slots::Slots<'a>,
    map_key_tmp: slots::Slots<'a>,
    stack_plan: &'a stack::StackPlan,
    pub max_depth: u64,
    pub fuel_used: u64,
    pub quantum_limit: u64,
    pub slice_granted: i64,
    pub cancel_ptr: *const AtomicBool,
    pub has_deadline: bool,
    pub deadline: Instant,
    pub binaries: binary::BinaryPool,
    binary_headers: Vec<vec::VecHeader<u8>>,
    binary_caps: Vec<u64>,
    pub(in crate::cranelift_jit) pinned_binary_buffers: Vec<binary::SharedBytes>,
    pub(in crate::cranelift_jit) vecs: Vec<vec::JitVec>,
    pub(in crate::cranelift_jit) vec_headers: Vec<vec::JitVecHeader>,
    pub(in crate::cranelift_jit) maps: Vec<map::JitMap>,
    pub(in crate::cranelift_jit) map_scalar_headers: Vec<map::ScalarMapHeader>,
    pub(in crate::cranelift_jit) recycled_multi_map: Option<std::sync::Arc<map::MultiTable>>,
    pub(in crate::cranelift_jit) recycled_vec: Option<ArenaVec<u64>>,
    pub(in crate::cranelift_jit) heap_cells: heap_cells::Cells,
    heap_cell_words: ArenaVec<u64>,
    pub(in crate::cranelift_jit) host_cells: Vec<host_heap::FastHostCell>,
    pub(in crate::cranelift_jit) host_vm_cells: std::collections::HashMap<usize, Value>,
    pub(in crate::cranelift_jit) term_nodes: ArenaVec<u64>,
    pub(in crate::cranelift_jit) term_nodes_ptr: *const u64,
    pub(in crate::cranelift_jit) term_nodes_len: u64,
    pub(in crate::cranelift_jit) jsons: json_tape::JsonArena,
    host_heap_ops: *const host_heap::Operations,
    host_calls: *const host_call::Calls,
    pub const_texts: *const Vec<String>,
    pub const_bytes: *const Vec<std::sync::Arc<[u8]>>,
    pub(in crate::cranelift_jit) ephemeral_blob_bufs: [Vec<u8>; 2],
    pub(in crate::cranelift_jit) scratch_bin_handles: [u64; 2],
    clone_plans: *const Vec<ClonePlan>,
    pub texts: text::TextArena,
    pub(in crate::cranelift_jit) borrowed_texts: [BorrowedText; 8],
    pub(in crate::cranelift_jit) borrowed_texts_len: usize,
    pub(in crate::cranelift_jit) allow_borrowed_entry_texts: bool,
    // Append-only: maps and the lookup cache hold indices into this invocation's immutable keys.
    map_strings: map::FastIndexSet<map::MapString<'a>>,
    string_key_cache: [Option<(u64, u64)>; map::KEY_CACHE_SIZE],
    pub(in crate::cranelift_jit) text_map_ords: arena::ArenaVec<u32>,
    pub(in crate::cranelift_jit) last_text_clone: (u32, u32),
    pub output: Vec<u8>,
    pub max_output_bytes: usize,
    codec_error: Option<String>,
    pub(in crate::cranelift_jit) table_point_host: Option<&'a dyn crate::owned_async::DirectSendHost>,
    pub(in crate::cranelift_jit) cached_table: Option<crate::concurrent::TableSlot>,
    pub(in crate::cranelift_jit) cached_table_id: u64,
    pub(in crate::cranelift_jit) table_slot_cell: Option<&'a std::cell::RefCell<Option<crate::concurrent::TableSlot>>>,
    pub(in crate::cranelift_jit) pdict_cell: Option<&'a std::cell::RefCell<Option<Box<crate::process_dict::Dictionary>>>>,
    pub(in crate::cranelift_jit) pdict_fast_ptr: *mut crate::process_dict::PdictU64Fast,
    pub(in crate::cranelift_jit) pdict_slots_ptr: *mut (u64, u64),
    pub(in crate::cranelift_jit) pdict_mask: u64,
    pub(in crate::cranelift_jit) table_registry: Option<(u64, &'a crate::concurrent::Registry)>,
    pub(in crate::cranelift_jit) atomic_cache_slots: Vec<AtomicCacheSlot>,
    pub(in crate::cranelift_jit) atomic_cache_pins: Vec<Option<crate::concurrent::TableSlot>>,
    pub(in crate::cranelift_jit) atomic_cache_populated: usize,
    pub(in crate::cranelift_jit) last_atomic_miss_id: u64,
    pub(in crate::cranelift_jit) used_resumable_bridge: bool,
    pub(in crate::cranelift_jit) cancel: Option<&'a Arc<AtomicBool>>,
    pub(in crate::cranelift_jit) resumable_host: Option<&'a dyn ResumableCalleeHost>,
    pub(in crate::cranelift_jit) bridge_error: Option<Error>,
    pub(in crate::cranelift_jit) native_frames: Vec<crate::owned_async::FrameLocation>,
    pub(in crate::cranelift_jit) fiber_yielder: *const (),
    pub(in crate::cranelift_jit) last_yield_fuel: u64,
    pub(in crate::cranelift_jit) in_fiber: bool,
    pub(in crate::cranelift_jit) runtime_clone_plans: Vec<Arc<ClonePlan>>,
    pub(in crate::cranelift_jit) runtime_clone_shapes: Vec<ValueShape>,
    pub(in crate::cranelift_jit) cached_mutex_scope: Option<(std::sync::Weak<AtomicBool>, Arc<AtomicBool>)>,
    pub(in crate::cranelift_jit) cached_mutex: Option<(u64, Arc<crate::concurrent::ActorMutex>)>,
    pub(in crate::cranelift_jit) io_invocation: u64,
    pub(in crate::cranelift_jit) io_ordinal: u64,
    pub(in crate::cranelift_jit) io_version: u64,
    pub(in crate::cranelift_jit) io_release: [u8; 32],
    pub(in crate::cranelift_jit) io_read_bin_slots: [Option<usize>; 4],
    pub(in crate::cranelift_jit) proc_ckpt_ptr: *mut u64,
    pub(in crate::cranelift_jit) proc_ckpt_frames: *mut proc_stackless::PushedCkptArena,
    pub(in crate::cranelift_jit) proc_resume_site: u32,
    pub(in crate::cranelift_jit) proc_ckpt_len: u32,
    pub(in crate::cranelift_jit) stackless_proc_mode: bool,
    pub(in crate::cranelift_jit) proc_allow_yield: bool,
    pub(in crate::cranelift_jit) proc_hibernate_gc: bool,
    pub(in crate::cranelift_jit) string_key_cache_dirty: bool,
    pub(in crate::cranelift_jit) io_read_slots_dirty: bool,
    pub(in crate::cranelift_jit) vecs_len_dirty: bool,
    pub(in crate::cranelift_jit) bins_len_dirty: bool,
    pub(in crate::cranelift_jit) has_pending_host_maps: bool,
    pub(in crate::cranelift_jit) const_text_arcs: *const Vec<Arc<String>>,
    pub(in crate::cranelift_jit) const_static_strs: *const Vec<&'static str>,
    pub(in crate::cranelift_jit) const_text_index: *const map::FastIndexSet<Box<str>>,
    pub(in crate::cranelift_jit) const_text_len_mask: u64,
    pub(in crate::cranelift_jit) const_pool_id: u32,
    pub(in crate::cranelift_jit) captured_slots: Vec<u64>,
    pub(in crate::cranelift_jit) captured_slots_ptr: *mut u64,
    pub(in crate::cranelift_jit) recycled_single_bin0: Option<Box<binary::CowBinary>>,
    pub(in crate::cranelift_jit) exc_class: u64,
    pub(in crate::cranelift_jit) exc_reason_atom: u64,
    pub(in crate::cranelift_jit) exc_trace: String,
    pub(in crate::cranelift_jit) first_writable_bin: usize,
}

const _: () = {
    assert!(offset_of!(JitContext<'_>, slice_fuel) < 128);
    assert!(offset_of!(JitContext<'_>, stack_floor) < 128);
    assert!(offset_of!(JitContext<'_>, peak_depth) < 128);
    assert!(offset_of!(JitContext<'_>, call_rem_depth) < 128);
    assert!(offset_of!(JitContext<'_>, fault) < 128);
    assert!(offset_of!(JitContext<'_>, heap_bytes) < 128);
    assert!(offset_of!(JitContext<'_>, max_memory_bytes) < 128);
    assert!(offset_of!(JitContext<'_>, atomic_cache_mask) < 128);
    assert!(offset_of!(JitContext<'_>, binary_headers_ptr) < 128);
};

impl JitContext<'_> {
    #[inline(always)]
    pub(in crate::cranelift_jit) fn clear_string_key_cache_if_dirty(&mut self) {
        self.last_text_clone = (u32::MAX, u32::MAX);
        if self.string_key_cache_dirty {
            self.string_key_cache = [None; map::KEY_CACHE_SIZE];
            self.text_map_ords.clear();
            self.string_key_cache_dirty = false;
        }
    }

    #[inline(always)]
    pub(in crate::cranelift_jit) fn get_cached_text_map_ord(&self, idx: usize) -> Option<u64> {
        let raw = *self.text_map_ords.get(idx)?;
        if raw == u32::MAX {
            None
        } else if (raw & 0x8000_0000) != 0 {
            Some(map::CONST_MAP_KEY_BIT | u64::from(raw & 0x7FFF_FFFF))
        } else {
            Some(u64::from(raw))
        }
    }

    #[inline(always)]
    pub(in crate::cranelift_jit) fn set_cached_text_map_ord(&mut self, idx: usize, ord: u64) {
        let enc = if (ord & map::CONST_MAP_KEY_BIT) != 0 {
            let cidx = ord & !map::CONST_MAP_KEY_BIT;
            if cidx >= 0x7FFF_FFFF {
                return;
            }
            0x8000_0000u32 | (cidx as u32)
        } else {
            if ord >= 0x7FFF_FFFF {
                return;
            }
            ord as u32
        };
        if idx >= self.text_map_ords.len() {
            let target = (idx + 1).max(self.texts.len());
            if self.text_map_ords.try_reserve(target - self.text_map_ords.len()).is_err() {
                return;
            }
            self.text_map_ords.resize(target, u32::MAX);
        }
        self.text_map_ords[idx] = enc;
        if self.last_text_clone.0 as usize == idx {
            let parent = self.last_text_clone.1 as usize;
            self.last_text_clone = (u32::MAX, u32::MAX);
            if parent < self.texts.len() {
                if parent >= self.text_map_ords.len() {
                    let target = (parent + 1).max(self.texts.len());
                    if self.text_map_ords.try_reserve(target - self.text_map_ords.len()).is_ok() {
                        self.text_map_ords.resize(target, u32::MAX);
                    }
                }
                if let Some(pslot) = self.text_map_ords.get_mut(parent) {
                    *pslot = enc;
                }
            }
        }
        self.string_key_cache_dirty = true;
    }

    #[inline(always)]
    pub(in crate::cranelift_jit) fn sync_term_nodes_view(&mut self) {
        self.term_nodes_len = self.term_nodes.len() as u64;
        self.term_nodes_ptr = if self.term_nodes_len == 0 {
            std::ptr::null()
        } else {
            self.term_nodes.as_ptr()
        };
    }

    #[inline(always)]
    pub(in crate::cranelift_jit) fn invalidate_text_map_ord(&mut self, idx: usize) {
        if self.last_text_clone.0 as usize == idx || self.last_text_clone.1 as usize == idx {
            self.last_text_clone = (u32::MAX, u32::MAX);
        }
        self.string_key_cache[idx % map::KEY_CACHE_SIZE] = None;
        if let Some(slot) = self.text_map_ords.get_mut(idx) {
            *slot = u32::MAX;
        }
    }

    #[inline(always)]
    pub(in crate::cranelift_jit) fn clear_io_read_slots_if_dirty(&mut self) {
        if self.io_read_slots_dirty {
            self.io_read_bin_slots = [None; 4];
            self.io_read_slots_dirty = false;
        }
    }

    #[inline(always)]
    pub(in crate::cranelift_jit) fn invalidate_atomic_cache_id(&mut self, id: u64) {
        if id != 0 && self.atomic_cache_populated != 0 && !self.atomic_cache_slots.is_empty() {
            let idx = (id as usize) & (self.atomic_cache_mask as usize);
            if self.atomic_cache_slots[idx].id == id {
                self.atomic_cache_slots[idx] = EMPTY_ATOMIC_SLOT;
                self.atomic_cache_pins[idx] = None;
                self.atomic_cache_populated -= 1;
            }
        }
    }

    #[inline(always)]
    pub(in crate::cranelift_jit) fn clear_pdict_fast(&mut self) {
        self.pdict_fast_ptr = std::ptr::null_mut();
        self.pdict_slots_ptr = std::ptr::null_mut();
        self.pdict_mask = 0;
    }

    #[inline(always)]
    pub(in crate::cranelift_jit) fn set_pdict_fast(
        &mut self,
        dict: Option<&mut crate::process_dict::Dictionary>,
    ) {
        if let Some(d) = dict {
            self.pdict_slots_ptr = d.fast.slots;
            self.pdict_mask = d.fast.mask;
            self.pdict_fast_ptr = &mut d.fast as *mut crate::process_dict::PdictU64Fast;
        } else {
            self.clear_pdict_fast();
        }
    }

    #[inline(always)]
    pub(in crate::cranelift_jit) fn sync_pdict_fast_ptr(&mut self) {
        let Some(cell) = self.pdict_cell else {
            self.clear_pdict_fast();
            return;
        };
        let Ok(mut g) = cell.try_borrow_mut() else {
            self.clear_pdict_fast();
            return;
        };
        self.set_pdict_fast(g.as_deref_mut());
    }

    #[inline(always)]
    pub(in crate::cranelift_jit) fn clear_atomic_cache(&mut self) {
        if self.atomic_cache_populated != 0 {
            for i in 0..self.atomic_cache_slots.len() {
                if self.atomic_cache_slots[i].id != 0 {
                    self.atomic_cache_slots[i] = EMPTY_ATOMIC_SLOT;
                    self.atomic_cache_pins[i] = None;
                }
            }
            self.atomic_cache_populated = 0;
        }
        self.last_atomic_miss_id = 0;
    }
}

pub(super) const OFF_SLICE_FUEL: i32 = offset_of!(JitContext, slice_fuel) as i32;
pub(super) const OFF_STACK_FLOOR: i32 = offset_of!(JitContext, stack_floor) as i32;
pub(super) const OFF_PEAK_DEPTH: i32 = offset_of!(JitContext, peak_depth) as i32;
pub(super) const OFF_ATOMIC_CACHE_PTR: i32 = offset_of!(JitContext, atomic_cache_ptr) as i32;
pub(super) const OFF_PDICT_FAST_PTR: i32 = offset_of!(JitContext, pdict_fast_ptr) as i32;
pub(super) const OFF_CTX_PDICT_SLOTS_PTR: i32 = offset_of!(JitContext, pdict_slots_ptr) as i32;
pub(super) const OFF_CTX_PDICT_MASK: i32 = offset_of!(JitContext, pdict_mask) as i32;
#[allow(dead_code)]
pub(super) const OFF_BINARIES_LEN: i32 = (offset_of!(JitContext, binaries) + offset_of!(binary::BinaryPool, len)) as i32;
#[allow(dead_code)]
pub(super) const OFF_TEXTS_LEN: i32 = (offset_of!(JitContext, texts) + offset_of!(text::TextArena, len_cached)) as i32;
pub(super) const OFF_ATOMIC_CACHE_MASK: i32 = offset_of!(JitContext, atomic_cache_mask) as i32;
pub(super) const OFF_CALL_REM_DEPTH: i32 = offset_of!(JitContext, call_rem_depth) as i32;
pub(super) const OFF_CAPTURED_SLOTS_PTR: i32 = offset_of!(JitContext, captured_slots_ptr) as i32;
impl Drop for JitContext<'_> {
    fn drop(&mut self) {
        if let Some(cell) = self.table_slot_cell {
            if let Some(slot) = self.cached_table.take() {
                *cell.borrow_mut() = Some(slot);
            }
        }
        if self.binaries.capacity() > 0 {
            binary::recycle_buffers(&mut self.binaries, &mut self.binary_headers, &mut self.binary_caps);
        }
        if self.vecs.capacity() > 0 || self.recycled_vec.is_some() {
            vec::recycle_vecs(&mut self.vecs, &mut self.vec_headers, &mut self.recycled_vec);
        }
        if self.maps.capacity() > 0 || self.recycled_multi_map.is_some() {
            map::recycle_maps(&mut self.maps, &mut self.map_scalar_headers, &mut self.recycled_multi_map);
        }
    }
}

impl JitContext<'_> {
    #[inline]
    pub(in crate::cranelift_jit) fn materialize_all_host_maps(&mut self) {
        if !self.has_pending_host_maps {
            return;
        }
        let mut map_cursor = 0;
        let mut any_left = false;
        while map_cursor < self.maps.len() {
            if matches!(self.maps.get(map_cursor), Some(map::JitMap::Host { .. })) {
                let _ = map::ensure_native_map(self, map_cursor);
                if matches!(self.maps.get(map_cursor), Some(map::JitMap::Host { .. })) {
                    any_left = true;
                }
            }
            map_cursor += 1;
        }
        self.has_pending_host_maps = any_left;
    }

    #[inline]
    pub(in crate::cranelift_jit) fn invalidate_lazy_host_vm_cells(&mut self, limit: usize) {
        if !self.host_vm_cells.is_empty() {
            for &k in self.host_vm_cells.keys() {
                if k < limit
                    && k < self.host_cells.len()
                    && (self.host_cells[k].meta >> 32) as u32 == u32::MAX
                {
                    self.host_cells[k] = host_heap::FastHostCell {
                        meta: 0,
                        words: [0; host_heap::FAST_MAX_WORDS],
                    };
                }
            }
        }
    }

    #[inline]
    pub(in crate::cranelift_jit) fn push_map(&mut self, map: map::JitMap) -> u64 {
        if matches!(&map, map::JitMap::Host { .. }) {
            self.has_pending_host_maps = true;
        }
        let len = self.maps.len();
        let cap = self.maps.capacity();
        if len == cap {
            let new_cap = if cap == 0 { 2 } else { cap.saturating_mul(2) };
            let add = new_cap.saturating_sub(len).max(1);
            let _ = self.maps.try_reserve_exact(add);
            let target = self.maps.capacity();
            if self.map_scalar_headers.capacity() < target {
                let _ = self.map_scalar_headers.try_reserve_exact(target - self.map_scalar_headers.len());
            }
        }
        let id = len as u64;
        let hdr = map.scalar_header();
        self.maps.push(map);
        self.map_scalar_headers.push(hdr);
        self.map_scalar_headers_ptr = self.map_scalar_headers.as_ptr();
        id
    }

    #[inline]
    pub(in crate::cranelift_jit) fn sync_map_header(&mut self, idx: usize) {
        if let Some(hdr) = self.map_scalar_headers.get_mut(idx) {
            *hdr = self.maps[idx].scalar_header();
        }
    }

    #[inline]
    pub(in crate::cranelift_jit) fn sync_text_fast(&mut self) {
        let handle = self.text_fast_handle;
        if handle != u64::MAX {
            self.text_fast_handle = u64::MAX;
            if let Some(dst) = self.texts.get_mut_unique(handle as usize) {
                let new_len = self.text_fast_len as usize;
                if dst.len() != new_len {
                    if self.last_text_clone.0 as u64 == handle || self.last_text_clone.1 as u64 == handle {
                        self.last_text_clone = (u32::MAX, u32::MAX);
                    }
                    let mask = self.string_key_cache.len() - 1; self.string_key_cache[(handle as usize) & mask] = None;
                    if let Some(slot) = self.text_map_ords.get_mut(handle as usize) {
                        *slot = u32::MAX;
                    }
                }
                debug_assert!(new_len <= dst.capacity());
                if new_len <= dst.capacity() {
                    unsafe {
                        dst.as_mut_vec().set_len(new_len);
                    }
                    debug_assert!(
                        std::str::from_utf8(dst.as_bytes()).is_ok(),
                        "sync_text_fast produced invalid UTF-8"
                    );
                } else {
                    self.fault = FAULT_INVALID_VALUE;
                }
            } else {
                debug_assert!(false, "sync_text_fast called on shared or invalid text handle");
                self.fault = FAULT_INVALID_VALUE;
            }
        }
    }

    pub(super) fn sync_pure_heap_bytes(&mut self) {
        let delta = self.heap_cells_len.saturating_sub(self.heap_pure_base_len);
        let cons_delta = self.cons_bytes_len.saturating_sub(self.cons_bytes_base);
        if delta != 0 || cons_delta != 0 {
            self.heap_bytes = self
                .heap_bytes
                .saturating_add((delta as usize).saturating_mul(33))
                .saturating_add(cons_delta as usize);
            self.heap_pure_base_len = self.heap_cells_len;
            self.cons_bytes_base = self.cons_bytes_len;
            if self.heap_pure_cap != 0 {
                let phys = self.heap_cells.inline_data.capacity().min(self.heap_cells.meta.capacity()) as u64;
                let mem_room = (self.max_memory_bytes.saturating_sub(self.heap_bytes).saturating_sub(65536) / 33) as u64;
                self.heap_pure_cap = phys.min(self.heap_cells_len.saturating_add(mem_room));
            }
            if self.heap_cells.cons_data.capacity() > 0 {
                let phys_bytes = (self.heap_cells.cons_data.capacity() as u64) << 4;
                let mem_room = (self.max_memory_bytes.saturating_sub(self.heap_bytes).saturating_sub(65536) as u64) & !15u64;
                self.cons_bytes_cap = phys_bytes.min(self.cons_bytes_len.saturating_add(mem_room));
            }
        }
    }
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(offset_of!(JitContext, binary_caps_ptr) <= 128);
    assert!(offset_of!(JitContext, arg_slots) <= 320);
};

pub(super) const OFF_LIVE_BYTES: i32 = offset_of!(JitContext, heap_bytes) as i32;
pub(super) const OFF_MEMORY_LIMIT: i32 = offset_of!(JitContext, max_memory_bytes) as i32;
pub(super) const OFF_MEMORY_PEAK: i32 = offset_of!(JitContext, peak_heap_bytes) as i32;
pub(super) const OFF_SCALAR_NEXT_DEPTH: i32 = offset_of!(JitContext, scalar_next_depth) as i32;
pub(super) const OFF_SCALAR_PEAK_BYTES: i32 = offset_of!(JitContext, scalar_peak_bytes) as i32;
pub(super) const OFF_FAULT: i32 = offset_of!(JitContext, fault) as i32;
pub(super) const OFF_ARG_SLOTS: i32 = offset_of!(JitContext, arg_slots) as i32;
pub(super) const OFF_RET_SLOTS: i32 = offset_of!(JitContext, ret_slots) as i32;
pub(super) const OFF_WIDE_TMP: i32 = offset_of!(JitContext, wide_tmp) as i32;
pub(super) const OFF_VEC_TMP: i32 = offset_of!(JitContext, vec_tmp) as i32;
pub(super) const OFF_MAP_KEY_TMP: i32 = offset_of!(JitContext, map_key_tmp) as i32;
pub(super) const OFF_BINARY_HEADERS_PTR: i32 = offset_of!(JitContext, binary_headers_ptr) as i32;
pub(super) const OFF_BINARY_CAPS_PTR: i32 = offset_of!(JitContext, binary_caps_ptr) as i32;
pub(super) const OFF_VECS_LEN_DIRTY: i32 = offset_of!(JitContext, vecs_len_dirty) as i32;
pub(super) const OFF_BINS_LEN_DIRTY: i32 = offset_of!(JitContext, bins_len_dirty) as i32;
pub(super) const OFF_VEC_HEADERS_PTR: i32 = offset_of!(JitContext, vec_headers_ptr) as i32;
pub(super) const OFF_MAP_SCALAR_HEADERS_PTR: i32 = offset_of!(JitContext, map_scalar_headers_ptr) as i32;
pub(super) const OFF_CONST_TEXT_INDEX: i32 = offset_of!(JitContext, const_text_index) as i32;
pub(super) const OFF_HEAP_INLINE_PTR: i32 = offset_of!(JitContext, heap_inline_ptr) as i32;
pub(super) const OFF_HEAP_META_PTR: i32 = offset_of!(JitContext, heap_meta_ptr) as i32;
pub(super) const OFF_HEAP_CELLS_LEN: i32 = offset_of!(JitContext, heap_cells_len) as i32;
pub(super) const OFF_HEAP_CELLS_CAP: i32 = offset_of!(JitContext, heap_cells_cap) as i32;
pub(super) const OFF_HEAP_PURE_PREFIX: i32 = offset_of!(JitContext, heap_pure_prefix) as i32;
pub(super) const OFF_HEAP_PURE_CAP: i32 = offset_of!(JitContext, heap_pure_cap) as i32;
pub(super) const OFF_HEAP_PURE_BASE_LEN: i32 = offset_of!(JitContext, heap_pure_base_len) as i32;
pub(super) const OFF_CONS_CELLS_PTR: i32 = offset_of!(JitContext, cons_cells_ptr) as i32;
pub(super) const OFF_CONS_BYTES_LEN: i32 = offset_of!(JitContext, cons_bytes_len) as i32;
pub(super) const OFF_CONS_BYTES_CAP: i32 = offset_of!(JitContext, cons_bytes_cap) as i32;
pub(super) const OFF_SCRATCH_VEC_HANDLE: i32 = offset_of!(JitContext, scratch_vec_handle) as i32;
pub(super) const OFF_SCRATCH_VEC_SLOTS: i32 = offset_of!(JitContext, scratch_vec_slots) as i32;
pub(super) const OFF_SCRATCH_VEC_HANDLE2: i32 = offset_of!(JitContext, scratch_vec_handle2) as i32;
pub(super) const OFF_SCRATCH_VEC_SLOTS2: i32 = offset_of!(JitContext, scratch_vec_slots2) as i32;
pub(super) const OFF_HOST_CELLS_PTR: i32 = offset_of!(JitContext, host_cells_ptr) as i32;
pub(super) const OFF_HOST_CELLS_LEN: i32 = offset_of!(JitContext, host_cells_len) as i32;
pub(in crate::cranelift_jit) const OFF_TERM_NODES_PTR: i32 = offset_of!(JitContext, term_nodes_ptr) as i32;
pub(in crate::cranelift_jit) const OFF_TERM_NODES_LEN: i32 = offset_of!(JitContext, term_nodes_len) as i32;
pub(super) const OFF_HOST_CELLS_CAP: i32 = offset_of!(JitContext, host_cells_cap) as i32;
pub(super) const OFF_TEXT_FAST_HANDLE: i32 = offset_of!(JitContext, text_fast_handle) as i32;
pub(super) const OFF_TEXT_FAST_PTR: i32 = offset_of!(JitContext, text_fast_ptr) as i32;
pub(super) const OFF_TEXT_FAST_LEN: i32 = offset_of!(JitContext, text_fast_len) as i32;
pub(super) const OFF_TEXT_FAST_CAP: i32 = offset_of!(JitContext, text_fast_cap) as i32;
pub(super) const OFF_BORROWED_TEXTS: i32 = offset_of!(JitContext, borrowed_texts) as i32;
pub(super) const OFF_BORROWED_TEXTS_LEN: i32 = offset_of!(JitContext, borrowed_texts_len) as i32;
pub(super) const OFF_PROC_CKPT_PTR: i32 = offset_of!(JitContext, proc_ckpt_ptr) as i32;
pub(super) const OFF_PROC_RESUME_SITE: i32 = offset_of!(JitContext, proc_resume_site) as i32;
pub(super) const OFF_PROC_CKPT_LEN: i32 = offset_of!(JitContext, proc_ckpt_len) as i32;
pub(super) const OFF_PROC_ALLOW_YIELD: i32 = offset_of!(JitContext, proc_allow_yield) as i32;
pub(super) const OFF_EXC_CLASS: i32 = offset_of!(JitContext, exc_class) as i32;
pub(super) const OFF_EXC_REASON_ATOM: i32 = offset_of!(JitContext, exc_reason_atom) as i32;

#[allow(dead_code)]
pub(in crate::cranelift_jit) struct BuiltinExcAtoms {
    pub error: u64,
    pub throw: u64,
    pub exit: u64,
    badarith: u64,
    case_clause: u64,
    assert_rsn: u64,
    bounds: u64,
    badarg: u64,
    system_limit: u64,
}

pub(in crate::cranelift_jit) fn builtin_exc_atoms() -> &'static BuiltinExcAtoms {
    static ATOMS: std::sync::OnceLock<BuiltinExcAtoms> = std::sync::OnceLock::new();
    ATOMS.get_or_init(|| {
        use celc_mir::atom::AtomId;
        BuiltinExcAtoms {
            error: AtomId::from("error").raw(),
            throw: AtomId::from("throw").raw(),
            exit: AtomId::from("exit").raw(),
            badarith: AtomId::from("badarith").raw(),
            case_clause: AtomId::from("case_clause").raw(),
            assert_rsn: AtomId::from("assert").raw(),
            bounds: AtomId::from("bounds").raw(),
            badarg: AtomId::from("badarg").raw(),
            system_limit: AtomId::from("system_limit").raw(),
        }
    })
}

pub(in crate::cranelift_jit) extern "C" fn cel_jit_exc_raise(
    ctx: *mut JitContext,
    cls: u64,
    rsn: u64,
) {
    let ctx = unsafe { &mut *ctx };
    ctx.exc_class = cls;
    ctx.exc_reason_atom = rsn;
    ctx.exc_trace.clear();
}

pub(in crate::cranelift_jit) extern "C" fn cel_jit_classify_fault(
    ctx: *mut JitContext,
    code: u8,
) -> u8 {
    let ctx = unsafe { &mut *ctx };
    let atoms = builtin_exc_atoms();
    match u32::from(code) {
        FAULT_ARITHMETIC => {
            ctx.exc_class = atoms.error;
            ctx.exc_reason_atom = atoms.badarith;
            ctx.exc_trace.clear();
            ctx.fault = FAULT_NONE;
            1
        }
        FAULT_WRONG_VARIANT => {
            ctx.exc_class = atoms.error;
            ctx.exc_reason_atom = atoms.case_clause;
            ctx.exc_trace.clear();
            ctx.fault = FAULT_NONE;
            1
        }
        FAULT_TRAP => {
            ctx.exc_class = atoms.error;
            ctx.exc_reason_atom = atoms.assert_rsn;
            ctx.exc_trace.clear();
            ctx.fault = FAULT_NONE;
            1
        }
        FAULT_DEPTH => {
            ctx.exc_class = atoms.error;
            ctx.exc_reason_atom = atoms.system_limit;
            ctx.exc_trace.clear();
            ctx.fault = FAULT_NONE;
            1
        }
        FAULT_INVALID_VALUE => {
            ctx.exc_class = atoms.error;
            ctx.exc_reason_atom = atoms.badarg;
            ctx.exc_trace.clear();
            ctx.fault = FAULT_NONE;
            1
        }
        FAULT_CODEC => {
            let is_oob = ctx
                .codec_error
                .take()
                .is_some_and(|m| m.contains("out of bounds") || m.contains("sequence index"));
            ctx.exc_class = atoms.error;
            ctx.exc_reason_atom = if is_oob { atoms.bounds } else { atoms.badarg };
            ctx.exc_trace.clear();
            ctx.fault = FAULT_NONE;
            1
        }
        FAULT_BOUNDS => {
            ctx.exc_class = atoms.error;
            ctx.exc_reason_atom = atoms.bounds;
            ctx.exc_trace.clear();
            ctx.fault = FAULT_NONE;
            1
        }
        FAULT_EXIT | FAULT_THROW | FAULT_USER_RAISE => {
            ctx.fault = FAULT_NONE;
            1
        }
        FAULT_BRIDGE => {
            use celc_mir::atom::AtomId;
            let mapped = match ctx.bridge_error.as_ref() {
                Some(Error::Runtime(Fault::Arithmetic)) => Some((atoms.error, atoms.badarith)),
                Some(Error::Runtime(Fault::WrongVariant)) => Some((atoms.error, atoms.case_clause)),
                Some(Error::Runtime(Fault::ExplicitTrap)) => Some((atoms.error, atoms.assert_rsn)),
                Some(Error::DepthExceeded) => Some((atoms.error, atoms.system_limit)),
                Some(Error::InvalidValue(msg)) => {
                    let r = if msg.contains("out of bounds") || msg.contains("sequence index") {
                        atoms.bounds
                    } else {
                        atoms.badarg
                    };
                    Some((atoms.error, r))
                }
                Some(Error::Runtime(Fault::Exception { class, reason })) => {
                    match (AtomId::try_intern(class), AtomId::try_intern(reason)) {
                        (Ok(ca), Ok(ra)) => Some((ca.raw(), ra.raw())),
                        _ => None,
                    }
                }
                _ => None,
            };
            if let Some((ca, ra)) = mapped {
                ctx.bridge_error = None;
                ctx.exc_class = ca;
                ctx.exc_reason_atom = ra;
                ctx.exc_trace.clear();
                ctx.fault = FAULT_NONE;
                1
            } else {
                0
            }
        }
        _ => 0,
    }
}

fn push_exc_trace_text(ctx: &mut JitContext) -> u64 {
    let tmp = std::mem::take(&mut ctx.exc_trace);
    let h = text::push_host_str_checked(ctx, &tmp);
    ctx.exc_trace = tmp;
    h
}

pub(in crate::cranelift_jit) extern "C" fn cel_jit_exc_saved_trace(ctx: *mut JitContext) -> u64 {
    let ctx = unsafe { &mut *ctx };
    push_exc_trace_text(ctx)
}

pub(in crate::cranelift_jit) extern "C" fn cel_jit_exc_trace(ctx: *mut JitContext) -> u64 {
    let ctx = unsafe { &mut *ctx };
    if ctx.exc_trace.is_empty() {
        if !ctx.native_frames.is_empty() {
            ctx.exc_trace = crate::owned_async::format_stacktrace(&ctx.native_frames);
        } else {
            ctx.exc_trace = "  at <jit>".to_owned();
        }
    }
    push_exc_trace_text(ctx)
}

pub(in crate::cranelift_jit) extern "C" fn cel_jit_exc_restore_saved(
    ctx: *mut JitContext,
    cls: u64,
    rsn: u64,
    tr_h: u64,
) {
    let ctx = unsafe { &mut *ctx };
    ctx.exc_class = cls;
    ctx.exc_reason_atom = rsn;
    if let Some(s) = text::resolve_str(ctx, tr_h) {
        if s.is_empty() {
            ctx.exc_trace.clear();
        } else {
            let owned = s.to_owned();
            ctx.exc_trace = owned;
        }
    } else {
        ctx.exc_trace.clear();
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(in crate::cranelift_jit) struct BorrowedText {
    pub ptr: *const u8,
    pub len: usize,
}

impl BorrowedText {
    pub(in crate::cranelift_jit) const EMPTY: Self = Self {
        ptr: std::ptr::null(),
        len: 0,
    };
}

pub(super) const WIDE_OP_ADD: u32 = 0;
pub(super) const WIDE_OP_SUB: u32 = 1;
pub(super) const WIDE_OP_MUL: u32 = 2;
pub(super) const WIDE_OP_DIV: u32 = 3;
pub(super) const WIDE_OP_REM: u32 = 4;
pub(super) const WIDE_OP_SHL: u32 = 5;
pub(super) const WIDE_OP_SHR: u32 = 6;
pub(super) const WIDE_OP_NEG: u32 = 7;
pub(super) const WIDE_OP_LT: u32 = 8;
pub(super) const WIDE_OP_LE: u32 = 9;
pub(super) const WIDE_OP_GT: u32 = 10;
pub(super) const WIDE_OP_GE: u32 = 11;
pub(super) const WIDE_OP_NE: u32 = 12;
pub(super) const WIDE_OP_SIGNED_FLAG: u32 = 1 << 8;

/// 128-bit integer runtime helper (result written to `ctx.wide_tmp`).
pub(super) extern "C" fn jit_wide_op(
    ctx: *mut JitContext,
    op_code: u32,
    a_lo: u64,
    a_hi: u64,
    b_lo: u64,
    b_hi: u64,
) -> u8 {
    let ctx = unsafe { &mut *ctx };
    let signed = (op_code & WIDE_OP_SIGNED_FLAG) != 0;
    let op = op_code & 0xFF;
    let a = u128::from(a_lo) | (u128::from(a_hi) << 64);
    let b = u128::from(b_lo) | (u128::from(b_hi) << 64);
    let store_u128 = |ctx: &mut JitContext, v: u128| {
        ctx.wide_tmp[0] = v as u64;
        ctx.wide_tmp[1] = (v >> 64) as u64;
    };
    let store_bool = |ctx: &mut JitContext, v: bool| {
        ctx.wide_tmp[0] = u64::from(v);
        ctx.wide_tmp[1] = 0;
    };
    if signed {
        let sa = a as i128;
        let sb = b as i128;
        match op {
            WIDE_OP_ADD => match sa.checked_add(sb) { Some(r) => store_u128(ctx, r as u128), None => return FAULT_ARITHMETIC as u8 },
            WIDE_OP_SUB => match sa.checked_sub(sb) { Some(r) => store_u128(ctx, r as u128), None => return FAULT_ARITHMETIC as u8 },
            WIDE_OP_MUL => match sa.checked_mul(sb) { Some(r) => store_u128(ctx, r as u128), None => return FAULT_ARITHMETIC as u8 },
            WIDE_OP_DIV => match sa.checked_div(sb) { Some(r) => store_u128(ctx, r as u128), None => return FAULT_ARITHMETIC as u8 },
            WIDE_OP_REM => match sa.checked_rem(sb) { Some(r) => store_u128(ctx, r as u128), None => return FAULT_ARITHMETIC as u8 },
            WIDE_OP_SHL => match u32::try_from(sb).ok().and_then(|c| sa.checked_shl(c)) { Some(r) => store_u128(ctx, r as u128), None => return FAULT_ARITHMETIC as u8 },
            WIDE_OP_SHR => match u32::try_from(sb).ok().and_then(|c| sa.checked_shr(c)) { Some(r) => store_u128(ctx, r as u128), None => return FAULT_ARITHMETIC as u8 },
            WIDE_OP_NEG => match sa.checked_neg() { Some(r) => store_u128(ctx, r as u128), None => return FAULT_ARITHMETIC as u8 },
            WIDE_OP_LT => store_bool(ctx, sa < sb),
            WIDE_OP_LE => store_bool(ctx, sa <= sb),
            WIDE_OP_GT => store_bool(ctx, sa > sb),
            WIDE_OP_GE => store_bool(ctx, sa >= sb),
            WIDE_OP_NE => store_bool(ctx, sa != sb),
            _ => return FAULT_ARITHMETIC as u8,
        }
    } else {
        match op {
            WIDE_OP_ADD => match a.checked_add(b) { Some(r) => store_u128(ctx, r), None => return FAULT_ARITHMETIC as u8 },
            WIDE_OP_SUB => match a.checked_sub(b) { Some(r) => store_u128(ctx, r), None => return FAULT_ARITHMETIC as u8 },
            WIDE_OP_MUL => match a.checked_mul(b) { Some(r) => store_u128(ctx, r), None => return FAULT_ARITHMETIC as u8 },
            WIDE_OP_DIV => match a.checked_div(b) { Some(r) => store_u128(ctx, r), None => return FAULT_ARITHMETIC as u8 },
            WIDE_OP_REM => match a.checked_rem(b) { Some(r) => store_u128(ctx, r), None => return FAULT_ARITHMETIC as u8 },
            WIDE_OP_SHL => match u32::try_from(b).ok().and_then(|c| a.checked_shl(c)) { Some(r) => store_u128(ctx, r), None => return FAULT_ARITHMETIC as u8 },
            WIDE_OP_SHR => match u32::try_from(b).ok().and_then(|c| a.checked_shr(c)) { Some(r) => store_u128(ctx, r), None => return FAULT_ARITHMETIC as u8 },
            WIDE_OP_LT => store_bool(ctx, a < b),
            WIDE_OP_LE => store_bool(ctx, a <= b),
            WIDE_OP_GT => store_bool(ctx, a > b),
            WIDE_OP_GE => store_bool(ctx, a >= b),
            WIDE_OP_NE => store_bool(ctx, a != b),
            _ => return FAULT_ARITHMETIC as u8,
        }
    }
    0
}

/// Called from JIT code whenever `slice_fuel < 0`.
pub(super) extern "C" fn jit_safepoint(ctx: *mut JitContext) -> u8 {
    let ctx = unsafe { &mut *ctx };
    let consumed = (ctx.slice_granted as i128 - ctx.slice_fuel as i128).max(0) as u64;
    ctx.slice_granted = 0;
    ctx.slice_fuel = 0;

    ctx.fuel_used = ctx.fuel_used.saturating_add(consumed);
    if ctx.stackless_proc_mode {
        if ctx
            .table_point_host
            .is_some_and(|host| host.is_force_exiting())
        {
            ctx.fault = FAULT_CANCELLED;
            return FAULT_CANCELLED as u8;
        }
        if !ctx.cancel_ptr.is_null() {
            let flag = unsafe { &*ctx.cancel_ptr };
            if flag.load(Ordering::Acquire) {
                ctx.fault = FAULT_CANCELLED;
                return FAULT_CANCELLED as u8;
            }
        }
        if ctx.has_deadline && Instant::now() >= ctx.deadline {
            ctx.fault = FAULT_DEADLINE;
            return FAULT_DEADLINE as u8;
        }
        if ctx.quantum_limit != u64::MAX && ctx.fuel_used >= ctx.quantum_limit {
            if ctx.proc_allow_yield {
                return STATUS_PROC_YIELDED;
            }
            ctx.slice_granted = FUEL_SLICE;
            ctx.slice_fuel = FUEL_SLICE;
            return 0;
        }
        let next_slice = if ctx.quantum_limit != u64::MAX {
            ctx.quantum_limit.saturating_sub(ctx.fuel_used).min(FUEL_SLICE as u64) as i64
        } else {
            FUEL_SLICE
        };
        ctx.slice_granted = next_slice;
        ctx.slice_fuel = next_slice;
        return 0;
    }
    if ctx.quantum_limit != u64::MAX && ctx.fuel_used >= ctx.quantum_limit {
        if !ctx.fiber_yielder.is_null() {
            return fiber::suspend_at_safepoint(ctx);
        }
        ctx.fault = FAULT_QUANTUM;
        return FAULT_QUANTUM as u8;
    }
    if !ctx.cancel_ptr.is_null() {
        let flag = unsafe { &*ctx.cancel_ptr };
        if flag.load(Ordering::Acquire) {
            ctx.fault = FAULT_CANCELLED;
            return FAULT_CANCELLED as u8;
        }
    }
    if ctx.has_deadline && Instant::now() >= ctx.deadline {
        ctx.fault = FAULT_DEADLINE;
        return FAULT_DEADLINE as u8;
    }
    let next_slice = if ctx.quantum_limit != u64::MAX {
        ctx.quantum_limit.saturating_sub(ctx.fuel_used).min(FUEL_SLICE as u64) as i64
    } else {
        FUEL_SLICE
    };
    ctx.slice_granted = next_slice;
    ctx.slice_fuel = next_slice;
    0
}

pub(super) extern "C" fn jit_frem_f32(a: f32, b: f32) -> f32 {
    a % b
}

pub(super) extern "C" fn jit_frem_f64(a: f64, b: f64) -> f64 {
    a % b
}

pub(super) extern "C" fn jit_print(ctx: *mut JitContext, kind: u8, val: u64) {
    let ctx = unsafe { &mut *ctx };
    // Borrow a text argument directly while growing the independent output buffer.
    let mut output = std::mem::take(&mut ctx.output);
    let previous = output.capacity();
    let result = (|| {
        let number;
        let chunk = match kind {
            0 => text::resolve_str(ctx, val).ok_or(FAULT_INVALID_VALUE)?,
            1 => { number = (val as i64).to_string(); &number }
            2 => { number = val.to_string(); &number }
            // Match the language print_bool ABI used by MIR, async capture and AOT.
            3 => if val != 0 { "1" } else { "0" },
            _ => return Err(FAULT_INVALID_VALUE),
        };
        let needed = output.len().checked_add(chunk.len()).ok_or(FAULT_OUTPUT)?;
        if needed > ctx.max_output_bytes { return Err(FAULT_OUTPUT); }
        if needed > previous {
            let room = ctx.max_memory_bytes.saturating_sub(ctx.heap_bytes);
            let maximum = previous.saturating_add(room).min(ctx.max_output_bytes);
            if needed > maximum { return Err(FAULT_MEMORY); }
            let target = previous.saturating_mul(2).max(8).max(needed).min(maximum);
            output.try_reserve_exact(target - output.len()).map_err(|_| FAULT_MEMORY)?;
            if output.capacity() - previous > room { return Err(FAULT_MEMORY); }
        }
        output.extend_from_slice(chunk.as_bytes());
        Ok(())
    })();
    match result {
        Ok(()) => ctx.heap_bytes += output.capacity() - previous,
        Err(code) => ctx.fault = code,
    }
    ctx.output = output;
}

/// Flattened Cranelift scalar slot layout for a supported `ValueShape`.
#[derive(Clone, Debug)]
pub(super) struct ShapeLayout {
    pub slots: Vec<types::Type>,
}

impl ShapeLayout {
    pub fn of(shape: &ValueShape) -> Option<Self> {
        let count = slot_count(shape)?;
        let mut slots = Vec::with_capacity(count);
        collect_slots(shape, &mut slots)?;
        Some(Self { slots })
    }

    pub fn field_range(shape: &ValueShape, field_index: usize) -> Option<(usize, usize)> {
        let ValueShape::Struct { fields, .. } = shape else {
            return None;
        };
        let mut offset = 0usize;
        for (i, (_, field_shape)) in fields.iter().enumerate() {
            let len = slot_count(field_shape)?;
            if i == field_index {
                return Some((offset, len));
            }
            offset += len;
        }
        None
    }

    pub fn variant_info(
        shape: &ValueShape,
        variant: SumVariant,
    ) -> Option<(u32, Option<&ValueShape>)> {
        match (shape, variant) {
            (ValueShape::Option(_), SumVariant::None) => Some((0, None)),
            (ValueShape::Option(inner), SumVariant::Some) => Some((1, Some(inner))),
            (ValueShape::Result(ok, _), SumVariant::Ok) => Some((0, Some(ok))),
            (ValueShape::Result(_, err), SumVariant::Err) => Some((1, Some(err))),
            (ValueShape::Enum { variants, .. }, SumVariant::Named(tag)) => {
                let (_, payload) = variants.get(tag as usize)?;
                Some((tag, payload.as_ref()))
            }
            _ => None,
        }
    }
}

/// The logical runtime and JIT now use the same registry. No string
/// lookup or refcount is needed when entering generated machine code.
pub(super) fn lookup_atom(id:u64)->Option<celc_mir::atom::AtomId>{
    celc_mir::atom::AtomId::from_raw(id)
}

pub(crate) const ENUM_COLD_VARIANT_SLOT_THRESHOLD: usize = 4;

/// Non-recursive `u64::MAX` (`!0u64`) niche predicate for single-slot `Option<T>`.
/// Returns `true` ONLY for direct non-null arena/table handles (`Text`, `HeapText`, `Binary`,
/// `Vector`, `Map`, non-inline `Array`, `Json` with `doc_id < u32::MAX`, and direct `Heap<T>` carriers).
/// Explicitly returns `false` for nested `Option<U>`, `Result`, inline `Array`, `Slice`, or `Enum` (`Term`),
/// so `Option<Option<String>>` stays 2 slots (`tag + inner`) and `Some(None)` never collides with `None`.
#[inline]
pub(crate) fn has_u64_max_niche(shape: &ValueShape) -> bool {
    match shape {
        ValueShape::Text
        | ValueShape::HeapText
        | ValueShape::Binary
        | ValueShape::Vector(_)
        | ValueShape::Map(_) => true,
        ValueShape::Array(elem, len) => !is_inline_array(elem, *len),
        ValueShape::Struct { .. } => is_json_shape(shape) || is_heap_carrier(shape),
        _ => false,
    }
}

/// Non-recursive single-slot `Option<bool>` predicate (`0 = Some(false), 1 = Some(true), 2 = None`;
/// `Option<Option<bool>>` stays 2 slots).
#[inline]
pub(crate) fn is_niche_bool_option_inner(inner: &ValueShape) -> bool {
    matches!(inner, ValueShape::Bool)
}

#[inline]
pub(crate) fn is_niche_option(shape: &ValueShape) -> bool {
    matches!(shape, ValueShape::Option(inner) if has_u64_max_niche(inner) || is_niche_bool_option_inner(inner))
}

/// True iff `variants` benefits from cold-variant `VecArena` outlining (`Wave 1C #3`):
/// requires at least one `> 4`-slot payload variant AND either true payload asymmetry
/// (at least one `1..=4`-slot hot payload variant, e.g. `Fast(u64) | Cold(Big6)`) or an
/// oversized `> 11`-word variant exceeding the inline 96B fast-envelope budget.
/// Enums where every payload-carrying variant is `5..=11` words (e.g. `Stop | Fast(6w) | Heavy(7w)`)
/// remain zero-heap flat inline enums so `FastMsgPlan` transfers them inline in `Envelope`!
#[inline]
pub(crate) fn enum_variants_use_cold_outlining(variants: &[(String, Option<ValueShape>)]) -> bool {
    let mut has_large = false;
    let mut has_small_payload = false;
    let mut max_words = 0usize;
    for (_, p_opt) in variants {
        if let Some(p) = p_opt {
            let Some(n) = slot_count(p) else {
                return false;
            };
            max_words = max_words.max(n);
            if n > ENUM_COLD_VARIANT_SLOT_THRESHOLD {
                has_large = true;
            } else if n >= 1 {
                has_small_payload = true;
            }
        }
    }
    has_large && (has_small_payload || max_words > 11)
}

#[inline]
pub(crate) fn is_enum_cold_payload_in(
    variants: &[(String, Option<ValueShape>)],
    payload_shape: &ValueShape,
) -> bool {
    enum_variants_use_cold_outlining(variants)
        && slot_count(payload_shape).is_some_and(|n| n > ENUM_COLD_VARIANT_SLOT_THRESHOLD)
}

#[inline]
pub(crate) fn is_enum_shape_cold_payload(
    enum_shape: &ValueShape,
    payload_shape: &ValueShape,
) -> bool {
    match enum_shape {
        ValueShape::Enum { variants, .. } => is_enum_cold_payload_in(variants, payload_shape),
        _ => false,
    }
}

#[inline]
pub(crate) fn enum_variant_inline_slots_in(
    variants: &[(String, Option<ValueShape>)],
    payload_shape: &ValueShape,
) -> Option<usize> {
    let n = slot_count(payload_shape)?;
    Some(
        if n > ENUM_COLD_VARIANT_SLOT_THRESHOLD && enum_variants_use_cold_outlining(variants) {
            1
        } else {
            n
        },
    )
}

#[inline]
pub(crate) fn pack_slice_meta(start: usize, len: usize) -> Option<u64> {
    let s32 = u32::try_from(start).ok()?;
    let l32 = u32::try_from(len).ok()?;
    Some((u64::from(s32) << 32) | u64::from(l32))
}

#[inline]
pub(crate) fn unpack_slice_meta(w1: u64) -> (usize, usize) {
    ((w1 >> 32) as usize, (w1 & 0xFFFF_FFFF) as usize)
}

#[inline]
pub(crate) fn slice_elem_byte_stride(elem: &ValueShape) -> Option<i64> {
    if let Some((stride, _)) = packed_stride_info(elem) {
        Some(i64::from(stride))
    } else {
        Some((slot_count(elem)? as i64) * 8)
    }
}

pub(crate) fn has_indirect_enum_variant(shape: &ValueShape) -> bool {
    match shape {
        ValueShape::Enum { variants, .. } => enum_variants_use_cold_outlining(variants),
        _ => false,
    }
}

#[inline]
pub(crate) fn is_inline_array(elem: &ValueShape, len: usize) -> bool {
    (1..=8).contains(&len)
        && slot_count(elem).is_some_and(|es| es >= 1 && len.saturating_mul(es) <= 8)
}

#[inline]
pub(crate) fn packed_stride_info(elem: &ValueShape) -> Option<(u8, bool)> {
    match elem {
        ValueShape::Narrow(k) => Some(((k.bits() as u8) / 8, k.signed())),
        ValueShape::Float(FloatKind::F32) | ValueShape::Char => Some((4, false)),
        _ => None,
    }
}

#[inline]
pub(crate) fn encode_vec_slots_arg(elem: &ValueShape) -> Option<u32> {
    if let Some((stride, signed)) = packed_stride_info(elem) {
        Some(
            (u32::from(stride) << vec::PACKED_STRIDE_SHIFT)
                | (if signed { vec::PACKED_SIGNED_BIT } else { 0 })
                | 1,
        )
    } else {
        Some(slot_count(elem)? as u32)
    }
}

pub(crate) fn slot_count(shape: &ValueShape) -> Option<usize> {
    Some(match shape {
        ValueShape::I64
        | ValueShape::U64
        | ValueShape::Narrow(_)
        | ValueShape::Atom
        | ValueShape::Char
        | ValueShape::Float(_)
        | ValueShape::Bool
        | ValueShape::Text
        | ValueShape::HeapText
        | ValueShape::Binary => 1,
        ValueShape::Array(elem, len) if is_inline_array(elem, *len) => {
            len.checked_mul(slot_count(elem)?)?
        }
        ValueShape::Slice(elem) => {
            slot_count(elem)?;
            2
        }
        ValueShape::Vector(elem) | ValueShape::Array(elem, _) => {
            slot_count(elem)?;
            1
        }
        ValueShape::Map(entry) => {
            slot_count(entry)?;
            1
        }
        ValueShape::Wide(_) => 2,
        ValueShape::Struct { fields, .. } => {
            let mut total = 0usize;
            for (_, field_shape) in fields {
                total = total.checked_add(slot_count(field_shape)?)?;
            }
            total
        }
        ValueShape::Option(inner) => {
            let inner_n = slot_count(inner)?;
            if has_u64_max_niche(inner) || is_niche_bool_option_inner(inner) {
                1
            } else {
                1usize.checked_add(inner_n)?
            }
        }
        ValueShape::Result(ok, err) => 1usize.checked_add(slot_count(ok)?.max(slot_count(err)?))?,
        ValueShape::Enum { variants, .. } => {
            let mut max_len = 0usize;
            for (_, payload) in variants {
                if let Some(p) = payload {
                    max_len = max_len.max(enum_variant_inline_slots_in(variants, p)?);
                }
            }
            1usize.checked_add(max_len)?
        }
    })
}

fn collect_slots(shape: &ValueShape, out: &mut Vec<types::Type>) -> Option<()> {
    match shape {
        ValueShape::I64
        | ValueShape::U64
        | ValueShape::Narrow(_)
        | ValueShape::Atom
        | ValueShape::Binary
        | ValueShape::Text
        | ValueShape::HeapText => out.push(types::I64),
        ValueShape::Array(elem, len) if is_inline_array(elem, *len) => {
            for _ in 0..*len {
                collect_slots(elem, out)?;
            }
        }
        ValueShape::Slice(elem) => {
            ShapeLayout::of(elem)?;
            out.push(types::I64);
            out.push(types::I64);
        }
        ValueShape::Vector(elem) | ValueShape::Array(elem, _) => {
            ShapeLayout::of(elem)?;
            out.push(types::I64);
        }
        ValueShape::Map(_) => {
            let (k, v) = shape.map_parts().ok()?;
            ShapeLayout::of(k)?;
            ShapeLayout::of(v)?;
            out.push(types::I64);
        }
        ValueShape::Wide(_) => {
            out.push(types::I64);
            out.push(types::I64);
        }
        ValueShape::Bool => out.push(types::I8),
        ValueShape::Char => out.push(types::I32),
        ValueShape::Float(FloatKind::F32) => out.push(types::F32),
        ValueShape::Float(FloatKind::F64) => out.push(types::F64),
        ValueShape::Struct { fields, .. } => {
            for (_, field) in fields {
                collect_slots(field, out)?;
            }
        }
        ValueShape::Option(inner) => {
            let inner_len = slot_count(inner)?;
            if has_u64_max_niche(inner) {
                out.push(types::I64);
            } else if is_niche_bool_option_inner(inner) {
                out.push(types::I8);
            } else {
                out.push(types::I8);
                for _ in 0..inner_len {
                    out.push(types::I64);
                }
            }
        }
        ValueShape::Result(ok, err) => {
            let ok_len = slot_count(ok)?;
            let err_len = slot_count(err)?;
            out.push(types::I8);
            for _ in 0..ok_len.max(err_len) {
                out.push(types::I64);
            }
        }
        ValueShape::Enum { variants, .. } => {
            let mut max_len = 0usize;
            for (_, payload) in variants {
                if let Some(p) = payload {
                    max_len = max_len.max(enum_variant_inline_slots_in(variants, p)?);
                }
            }
            out.push(if variants.len() > 256 { types::I32 } else { types::I8 });
            for _ in 0..max_len {
                out.push(types::I64);
            }
        }
    }
    Some(())
}

// Emit directly into the caller's scratch or into the final packed vector.
pub(super) trait SlotBuffer: std::ops::Deref<Target = [u64]> {
    fn push(&mut self, word: u64);
}

impl SlotBuffer for Vec<u64> {
    fn push(&mut self, word: u64) { Vec::push(self, word); }
}

impl SlotBuffer for ArenaVec<u64> {
    fn push(&mut self, word: u64) { ArenaVec::push(self, word); }
}

pub(super) struct StackSlotBuf {
    inline: [u64; 16],
    len: usize,
    spill: Vec<u64>,
}

impl StackSlotBuf {
    #[inline]
    pub(super) fn new() -> Self {
        Self { inline: [0; 16], len: 0, spill: Vec::new() }
    }
}

impl std::ops::Deref for StackSlotBuf {
    type Target = [u64];
    #[inline]
    fn deref(&self) -> &[u64] {
        if self.spill.is_empty() { &self.inline[..self.len] } else { &self.spill }
    }
}

impl SlotBuffer for StackSlotBuf {
    #[inline]
    fn push(&mut self, word: u64) {
        if self.spill.is_empty() && self.len < 16 {
            self.inline[self.len] = word;
            self.len += 1;
        } else {
            if self.spill.is_empty() {
                self.spill.reserve(self.len + 1);
                self.spill.extend_from_slice(&self.inline[..self.len]);
            }
            self.spill.push(word);
        }
    }
}

static DUMMY_DEADLINE: OnceLock<Instant> = OnceLock::new();

/// Encode a `Value` into flattened `u64` ABI slots (for entry arguments).
pub(super) fn encode_value(shape: &ValueShape, value: &Value, out: &mut impl SlotBuffer) -> Option<()> {
    match (shape, value) {
        (ValueShape::I64, Value::I64(v)) => out.push(*v as u64),
        (ValueShape::U64, Value::U64(v)) => out.push(*v),
        (ValueShape::Narrow(k), Value::I64(v)) if k.signed() && k.contains(i128::from(*v)) => {
            out.push(*v as u64);
        }
        (ValueShape::Narrow(k), Value::U64(v)) if !k.signed() && k.contains(i128::from(*v)) => {
            out.push(*v);
        }
        (ValueShape::Wide(WideInt::I128), Value::Wide(WideValue::I128(v))) => {
            let bits = *v as u128;
            out.push(bits as u64);
            out.push((bits >> 64) as u64);
        }
        (ValueShape::Wide(WideInt::U128), Value::Wide(WideValue::U128(v))) => {
            out.push(*v as u64);
            out.push((*v >> 64) as u64);
        }
        (ValueShape::Bool, Value::Bool(v)) => out.push(u64::from(*v)),
        (ValueShape::Char, Value::Char(v)) => out.push(u64::from(*v as u32)),
        (ValueShape::Atom, Value::Atom(name)) => out.push(name.raw()),
        (ValueShape::Float(FloatKind::F32), Value::Float(FloatValue::F32(b))) => {
            out.push(u64::from(*b))
        }
        (ValueShape::Float(FloatKind::F64), Value::Float(FloatValue::F64(b))) => out.push(*b),
        (ValueShape::Slice(elem), Value::Slice(values)) if values.is_empty() => {
            ShapeLayout::of(elem)?;
            out.push(u64::MAX);
            out.push(0);
        }
        (ValueShape::Array(elem, len), Value::Array(values))
            if is_inline_array(elem, *len) && values.len() == *len =>
        {
            for fv in values {
                encode_value(elem, fv, out)?;
            }
        }
        (ValueShape::Struct { fields, .. }, Value::Record(values))
            if fields.len() == values.len() =>
        {
            for ((_, fs), fv) in fields.iter().zip(values.iter()) {
                encode_value(fs, fv, out)?;
            }
        }
        (ValueShape::Option(inner), Value::None) => {
            let total = ShapeLayout::of(inner)?.slots.len();
            if has_u64_max_niche(inner) {
                out.push(u64::MAX);
            } else if is_niche_bool_option_inner(inner) {
                out.push(2);
            } else {
                out.push(0);
                for _ in 0..total {
                    out.push(0);
                }
            }
        }
        (ValueShape::Option(inner), Value::Some(v)) => {
            if has_u64_max_niche(inner) {
                encode_value(inner, v, out)?;
            } else if is_niche_bool_option_inner(inner) {
                let Value::Bool(b) = v.as_ref() else { return None };
                out.push(u64::from(*b));
            } else {
                out.push(1);
                encode_value(inner, v, out)?;
            }
        }
        (ValueShape::Result(ok, err), Value::Ok(v)) => {
            let max_p = ShapeLayout::of(ok)?.slots.len().max(ShapeLayout::of(err)?.slots.len());
            out.push(0);
            let start = out.len();
            encode_value(ok, v, out)?;
            while out.len() - start < max_p {
                out.push(0);
            }
        }
        (ValueShape::Result(ok, err), Value::Err(v)) => {
            let max_p = ShapeLayout::of(ok)?.slots.len().max(ShapeLayout::of(err)?.slots.len());
            out.push(1);
            let start = out.len();
            encode_value(err, v, out)?;
            while out.len() - start < max_p {
                out.push(0);
            }
        }
        (ValueShape::Enum { variants, .. }, Value::Variant { tag, payload }) => {
            let layout = ShapeLayout::of(shape)?;
            let max_p = layout.slots.len() - 1;
            let (_, p_shape) = variants.get(*tag as usize)?;
            out.push(u64::from(*tag));
            let start = out.len();
            match (p_shape, payload) {
                (Some(ps), Some(pv)) => {
                    if is_enum_cold_payload_in(variants, ps) {
                        return None;
                    }
                    encode_value(ps, pv, out)?;
                }
                (None, None) => {}
                _ => return None,
            }
            while out.len() - start < max_p {
                out.push(0);
            }
        }
        _ => return None,
    }
    Some(())
}

/// Decode flattened `u64` ABI slots back into a `Value` (for entry return).
pub(super) fn decode_value(shape: &ValueShape, slots: &[u64]) -> Option<(Value, usize)> {
    match shape {
        ValueShape::I64 => Some((Value::I64(*slots.first()? as i64), 1)),
        ValueShape::U64 => Some((Value::U64(*slots.first()?), 1)),
        ValueShape::Narrow(k) if k.signed() => Some((Value::I64(*slots.first()? as i64), 1)),
        ValueShape::Narrow(_) => Some((Value::U64(*slots.first()?), 1)),
        ValueShape::Wide(WideInt::I128) => {
            let bits = u128::from(*slots.first()?) | (u128::from(*slots.get(1)?) << 64);
            Some((Value::Wide(WideValue::I128(bits as i128)), 2))
        }
        ValueShape::Wide(WideInt::U128) => {
            let bits = u128::from(*slots.first()?) | (u128::from(*slots.get(1)?) << 64);
            Some((Value::Wide(WideValue::U128(bits)), 2))
        }
        ValueShape::Bool => Some((Value::Bool(*slots.first()? != 0), 1)),
        ValueShape::Char => Some((Value::Char(char::from_u32(*slots.first()? as u32)?), 1)),
        ValueShape::Atom => Some((Value::Atom(lookup_atom(*slots.first()?)?), 1)),
        ValueShape::Float(FloatKind::F32) => {
            Some((Value::Float(FloatValue::F32(*slots.first()? as u32)), 1))
        }
        ValueShape::Float(FloatKind::F64) => {
            Some((Value::Float(FloatValue::F64(*slots.first()?)), 1))
        }
        ValueShape::Array(elem, len) if is_inline_array(elem, *len) => {
            let mut cursor = 0;
            let mut vals = Vec::with_capacity(*len);
            for _ in 0..*len {
                let (v, used) = decode_value(elem, &slots[cursor..])?;
                vals.push(v);
                cursor += used;
            }
            Some((Value::Array(vals), cursor))
        }
        ValueShape::Struct { fields, .. } => {
            let mut cursor = 0;
            let mut vals = Vec::with_capacity(fields.len());
            for (_, fs) in fields {
                let (v, used) = decode_value(fs, &slots[cursor..])?;
                vals.push(v);
                cursor += used;
            }
            Some((Value::Record(vals), cursor))
        }
        ValueShape::Option(inner) => {
            let layout = ShapeLayout::of(shape)?;
            if has_u64_max_niche(inner) {
                let raw = *slots.first()?;
                if raw == u64::MAX {
                    return Some((Value::None, 1));
                }
                let (inner_v, _) = decode_value(inner, &slots[..1])?;
                return Some((Value::Some(Box::new(inner_v)), 1));
            }
            if is_niche_bool_option_inner(inner) {
                let raw = *slots.first()? as u8;
                let val = match raw {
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
                let (inner_v, _) = decode_value(inner, &slots[1..])?;
                Value::Some(Box::new(inner_v))
            };
            Some((val, layout.slots.len()))
        }
        ValueShape::Result(ok, err) => {
            let layout = ShapeLayout::of(shape)?;
            let tag = *slots.first()? as u8;
            let val = if tag == 0 {
                let (v, _) = decode_value(ok, &slots[1..])?;
                Value::Ok(Box::new(v))
            } else {
                let (v, _) = decode_value(err, &slots[1..])?;
                Value::Err(Box::new(v))
            };
            Some((val, layout.slots.len()))
        }
        ValueShape::Enum { variants, .. } => {
            let layout = ShapeLayout::of(shape)?;
            let tag = u32::try_from(*slots.first()?).ok()?;
            let (_, p_shape) = variants.get(tag as usize)?;
            let payload = match p_shape {
                Some(ps) => {
                    if is_enum_cold_payload_in(variants, ps) {
                        return None;
                    }
                    let (v, _) = decode_value(ps, &slots[1..])?;
                    Some(Box::new(v))
                }
                None => None,
            };
            Some((Value::Variant { tag, payload }, layout.slots.len()))
        }
        _ => None,
    }
}

#[inline]
pub(crate) fn is_json_shape(shape: &ValueShape) -> bool {
    matches!(
        shape,
        ValueShape::Struct { name, fields }
            if name == "Json"
                && fields.len() == 1
                && fields[0].0 == "__encoded_json"
                && fields[0].1 == ValueShape::HeapText
    )
}

pub(crate) fn is_heap_carrier(shape: &ValueShape) -> bool {
    let ValueShape::Struct { name, fields } = shape else { return false };
    let [(field, ty)] = fields.as_slice() else { return false };
    field == "__cel_heap_bytes" && match ty {
        ValueShape::Binary => name.starts_with("__cel_heap_"),
        ValueShape::U64 => name.starts_with("__cel_owned_"),
        _ => false,
    }
}

pub(super) fn needs_deep_clone(shape: &ValueShape) -> bool {
    match shape {
        ValueShape::Array(elem, len) if is_inline_array(elem, *len) => needs_deep_clone(elem),
        ValueShape::Text
        | ValueShape::HeapText
        | ValueShape::Vector(_)
        | ValueShape::Array(_, _)
        | ValueShape::Slice(_)
        | ValueShape::Map(_) => true,
        ValueShape::Struct { fields, .. } => {
            !is_heap_carrier(shape) && !is_json_shape(shape) && fields.iter().any(|(_, f)| needs_deep_clone(f))
        }
        ValueShape::Option(inner) => needs_deep_clone(inner),
        ValueShape::Result(ok, err) => needs_deep_clone(ok) || needs_deep_clone(err),
        ValueShape::Enum { variants, .. } => {
            has_indirect_enum_variant(shape)
                || variants
                    .iter()
                    .any(|(_, p)| p.as_ref().is_some_and(needs_deep_clone))
        }
        _ => false,
    }
}

pub(super) fn intern_clone_shape(shapes: &mut Vec<ValueShape>, shape: &ValueShape) -> u32 {
    if let Some(pos) = shapes.iter().position(|s| s == shape) {
        return pos as u32;
    }
    let id = shapes.len() as u32;
    shapes.push(shape.clone());
    id
}

pub(super) struct ClonePlan {
    width: usize,
    action: CloneAction,
    eq_action: EqAction,
}

enum VariantClone {
    Inline(ClonePlan),
    IndirectVec(ClonePlan),
}

enum CloneAction {
    Copy,
    Binary,
    Text,
    Sequence(Box<ClonePlan>),
    Slice(Box<ClonePlan>),
    Map(Box<ClonePlan>),
    Fields(Vec<(usize, ClonePlan)>),
    NicheOption(Box<ClonePlan>),
    Variants(Vec<Option<VariantClone>>),
}

#[derive(Clone)]
pub(super) enum VariantEq {
    Inline(usize, EqAction),
    IndirectVec(usize, EqAction),
}

#[derive(Clone)]
pub(super) enum EqAction {
    Bits,
    Float32,
    Float64,
    Binary,
    Text,
    Json,
    Sequence(Box<EqAction>),
    Slice(Box<EqAction>),
    Map(Box<EqAction>),
    Fields(Vec<(usize, usize, EqAction)>),
    NicheOption(Box<EqAction>),
    Variants(Vec<Option<VariantEq>>),
}

impl EqAction {
    fn build(shape: &ValueShape) -> Option<Self> {
        if is_json_shape(shape) {
            return Some(Self::Json);
        }
        match shape {
            ValueShape::Float(FloatKind::F32) => Some(Self::Float32),
            ValueShape::Float(FloatKind::F64) => Some(Self::Float64),
            ValueShape::Binary => Some(Self::Binary),
            ValueShape::Text | ValueShape::HeapText => Some(Self::Text),
            ValueShape::Array(el, len) if is_inline_array(el, *len) => {
                let w = ShapeLayout::of(el)?.slots.len();
                let sub = Self::build(el)?;
                if matches!(sub, Self::Bits) {
                    Some(Self::Bits)
                } else {
                    let mut list = Vec::with_capacity(*len);
                    for i in 0..*len {
                        list.push((i * w, w, sub.clone()));
                    }
                    Some(Self::Fields(list))
                }
            }
            ValueShape::Slice(el) => {
                Some(Self::Slice(Box::new(Self::build(el)?)))
            }
            ValueShape::Vector(el) | ValueShape::Array(el, _) => {
                Some(Self::Sequence(Box::new(Self::build(el)?)))
            }
            ValueShape::Map(_) => {
                let (_, vs) = shape.map_parts().ok()?;
                Some(Self::Map(Box::new(Self::build(vs)?)))
            }
            ValueShape::Struct { fields, .. } if !is_heap_carrier(shape) => {
                let mut list = Vec::with_capacity(fields.len());
                let mut offset = 0usize;
                let mut any_special = false;
                for (_, fs) in fields {
                    let w = ShapeLayout::of(fs)?.slots.len();
                    let sub = Self::build(fs)?;
                    if !matches!(sub, Self::Bits) {
                        any_special = true;
                    }
                    list.push((offset, w, sub));
                    offset += w;
                }
                Some(if any_special { Self::Fields(list) } else { Self::Bits })
            }
            ValueShape::Option(inner) => {
                if has_u64_max_niche(inner) {
                    let sub = Self::build(inner)?;
                    return Some(if matches!(sub, Self::Bits) {
                        Self::Bits
                    } else {
                        Self::NicheOption(Box::new(sub))
                    });
                }
                if is_niche_bool_option_inner(inner) {
                    return Some(Self::Bits);
                }
                let w = ShapeLayout::of(inner)?.slots.len();
                let sub = Self::build(inner)?;
                Some(Self::Variants(vec![None, Some(VariantEq::Inline(w, sub))]))
            }
            ValueShape::Result(ok, err) => {
                let wok = ShapeLayout::of(ok)?.slots.len();
                let werr = ShapeLayout::of(err)?.slots.len();
                Some(Self::Variants(vec![
                    Some(VariantEq::Inline(wok, Self::build(ok)?)),
                    Some(VariantEq::Inline(werr, Self::build(err)?)),
                ]))
            }
            ValueShape::Enum { variants, .. } => {
                let mut list = Vec::with_capacity(variants.len());
                for (_, p) in variants {
                    match p {
                        Some(ps) => {
                            let w = ShapeLayout::of(ps)?.slots.len();
                            let sub = Self::build(ps)?;
                            if w > ENUM_COLD_VARIANT_SLOT_THRESHOLD && enum_variants_use_cold_outlining(variants) {
                                list.push(Some(VariantEq::IndirectVec(w, sub)));
                            } else {
                                list.push(Some(VariantEq::Inline(w, sub)));
                            }
                        }
                        None => list.push(None),
                    }
                }
                Some(Self::Variants(list))
            }
            _ => Some(Self::Bits),
        }
    }
}

impl ClonePlan {
    fn new(shape: &ValueShape) -> Option<Self> {
        let width = ShapeLayout::of(shape)?.slots.len();
        let eq_action = EqAction::build(shape)?;
        let action = if !needs_deep_clone(shape) {
            CloneAction::Copy
        } else {
            match shape {
                ValueShape::Binary => CloneAction::Binary,
                ValueShape::Text | ValueShape::HeapText => CloneAction::Text,
                ValueShape::Array(el, len) if is_inline_array(el, *len) => {
                    let plan = Self::new(el)?;
                    let w = plan.width;
                    let mut managed = Vec::with_capacity(*len);
                    for i in 0..*len {
                        managed.push((i * w, ClonePlan::new(el)?));
                    }
                    CloneAction::Fields(managed)
                }
                ValueShape::Slice(el) =>
                    CloneAction::Slice(Box::new(Self::new(el)?)),
                ValueShape::Vector(el) | ValueShape::Array(el, _) =>
                    CloneAction::Sequence(Box::new(Self::new(el)?)),
                ValueShape::Map(_) => CloneAction::Map(Box::new(Self::new(shape.map_parts().ok()?.1)?)),
                ValueShape::Struct { fields, .. } => {
                    let mut managed = Vec::new();
                    let mut offset = 0;
                    for (_, field) in fields {
                        let plan = Self::new(field)?;
                        let next = offset + plan.width;
                        if !matches!(plan.action, CloneAction::Copy) { managed.push((offset, plan)); }
                        offset = next;
                    }
                    CloneAction::Fields(managed)
                }
                ValueShape::Option(inner) => {
                    if has_u64_max_niche(inner) {
                        CloneAction::NicheOption(Box::new(Self::new(inner)?))
                    } else {
                        CloneAction::Variants(vec![None, Some(VariantClone::Inline(Self::new(inner)?))])
                    }
                }
                ValueShape::Result(ok, err) => CloneAction::Variants(vec![
                    Some(VariantClone::Inline(Self::new(ok)?)),
                    Some(VariantClone::Inline(Self::new(err)?)),
                ]),
                ValueShape::Enum { variants, .. } => {
                    let mut plans = Vec::with_capacity(variants.len());
                    for (_, payload) in variants {
                        plans.push(match payload {
                            Some(p) => {
                                let cp = Self::new(p)?;
                                if cp.width > ENUM_COLD_VARIANT_SLOT_THRESHOLD && enum_variants_use_cold_outlining(variants) {
                                    Some(VariantClone::IndirectVec(cp))
                                } else {
                                    Some(VariantClone::Inline(cp))
                                }
                            }
                            None => None,
                        });
                    }
                    CloneAction::Variants(plans)
                }
                _ => return None,
            }
        };
        Some(Self { width, action, eq_action })
    }
}

fn deep_clone_slots(ctx: &mut JitContext, plan: &ClonePlan, slots: &mut [u64]) -> bool {
    match &plan.action {
        CloneAction::Copy => true,
        CloneAction::Binary => {
            let new_h = binary::jit_binary_clone(ctx as *mut JitContext, slots[0]);
            if ctx.fault != FAULT_NONE {
                return false;
            }
            slots[0] = new_h;
            true
        }
        CloneAction::Text => {
            let new_h = text::jit_text_clone(ctx as *mut JitContext, slots[0]);
            if ctx.fault != FAULT_NONE {
                return false;
            }
            slots[0] = new_h;
            true
        }
        CloneAction::Sequence(elem) => {
            let new_h = vec::jit_vec_clone(ctx as *mut JitContext, slots[0]);
            if ctx.fault != FAULT_NONE {
                return false;
            }
            if !matches!(elem.action, CloneAction::Copy) {
                let idx = new_h as usize;
                vec::sync_vec_len(ctx, idx);
                // When `words > 16`, `jit_vec_clone` returns a `VecStorage::Shared` CoW view
                // whose `elem_shape_id` detaches and deep-clones children lazily on write/pop;
                // only inline `VecStorage::Owned` clones (`words <= 16`) need child cloning here.
                if !ctx.vecs[idx].data.is_shared() {
                    let elem_slots = ctx.vecs[idx].elem_slots;
                    let Some(mut data) = ctx.vecs[idx].data.take_owned() else {
                        ctx.fault = FAULT_INVALID_VALUE;
                        return false;
                    };
                    let count = data.len() / elem_slots;
                    for i in 0..count {
                        let start = i * elem_slots;
                        if !deep_clone_slots(ctx, elem, &mut data[start..start + elem_slots]) {
                            ctx.vecs[idx].data = vec::VecStorage::Owned(data);
                            vec::sync_vec_header(ctx, idx);
                            return false;
                        }
                    }
                    ctx.vecs[idx].data = vec::VecStorage::Owned(data);
                    vec::sync_vec_header(ctx, idx);
                }
            }
            slots[0] = new_h;
            true
        }
        CloneAction::Slice(elem) => {
            let (start, slen) = unpack_slice_meta(slots[1]);
            if slen == 0 || slots[0] == u64::MAX {
                slots[0] = u64::MAX;
                slots[1] = 0;
            } else {
                let idx = slots[0] as usize;
                if let Some(hdr) = ctx.vec_headers.get_mut(idx) {
                    hdr.fast_cap = 0;
                }
                if !matches!(elem.action, CloneAction::Copy) {
                    if let Some((eslots, words)) = ctx.vecs.get(idx).and_then(|v| {
                        let es = v.elem_slots;
                        let s = start.checked_mul(es)?;
                        let e = s.checked_add(slen.checked_mul(es)?)?;
                        Some((es, v.data.as_slice().get(s..e)?.to_vec()))
                    }) {
                        for chunk in words.chunks_exact(eslots) {
                            demote_plan_caps(ctx, elem, chunk);
                        }
                    }
                }
            }
            true
        }
        CloneAction::Map(_) => {
            let new_h = map::jit_map_clone(ctx as *mut JitContext, slots[0]);
            if ctx.fault != FAULT_NONE {
                return false;
            }
            slots[0] = new_h;
            true
        }
        CloneAction::Fields(fields) => fields.iter().all(|(offset, child)| {
            deep_clone_slots(ctx, child, &mut slots[*offset..*offset + child.width])
        }),
        CloneAction::NicheOption(inner) => {
            if slots[0] == u64::MAX {
                true
            } else {
                deep_clone_slots(ctx, inner, &mut slots[..1])
            }
        }
        CloneAction::Variants(variants) => {
            let Some(payload) = variants.get(slots[0] as usize) else {
                ctx.fault = FAULT_INVALID_VALUE;
                return false;
            };
            match payload {
                None => true,
                Some(VariantClone::Inline(child)) => {
                    deep_clone_slots(ctx, child, &mut slots[1..1 + child.width])
                }
                Some(VariantClone::IndirectVec(child)) => {
                    let new_h = vec::jit_vec_clone(ctx as *mut JitContext, slots[1]);
                    if ctx.fault != FAULT_NONE {
                        return false;
                    }
                    if !matches!(child.action, CloneAction::Copy) {
                        let idx = new_h as usize;
                        vec::sync_vec_len(ctx, idx);
                        if !ctx.vecs[idx].data.is_shared() {
                            let Some(mut data) = ctx.vecs[idx].data.take_owned() else {
                                ctx.fault = FAULT_INVALID_VALUE;
                                return false;
                            };
                            if data.len() < child.width || !deep_clone_slots(ctx, child, &mut data[..child.width]) {
                                ctx.vecs[idx].data = vec::VecStorage::Owned(data);
                                vec::sync_vec_header(ctx, idx);
                                return false;
                            }
                            ctx.vecs[idx].data = vec::VecStorage::Owned(data);
                            vec::sync_vec_header(ctx, idx);
                        }
                    }
                    slots[1] = new_h;
                    true
                }
            }
        }
    }
}

pub(super) const BINARY_PAIR_PLAN_ID: u32 = u32::MAX - 1;
pub(super) const BINARY_SINGLE_PLAN_ID: u32 = u32::MAX - 2;
pub(super) const BINARY_F64_PAIR_PLAN_ID: u32 = u32::MAX - 3;
pub(super) const TEXT_SINGLE_PLAN_ID: u32 = u32::MAX - 4;
pub(super) const RUNTIME_PLAN_TAG: u32 = 1u32 << 31;

pub(super) fn register_runtime_clone_plan(ctx: &mut JitContext, shape: &ValueShape) -> u32 {
    if !needs_deep_clone(shape) {
        return u32::MAX;
    }
    if let Some(pos) = ctx.runtime_clone_shapes.iter().position(|s| s == shape) {
        return RUNTIME_PLAN_TAG | (pos as u32);
    }
    let Some(plan) = ClonePlan::new(shape) else {
        return u32::MAX;
    };
    debug_assert_eq!(ctx.runtime_clone_plans.len(), ctx.runtime_clone_shapes.len());
    let idx = ctx.runtime_clone_plans.len();
    ctx.runtime_clone_plans.push(Arc::new(plan));
    ctx.runtime_clone_shapes.push(shape.clone());
    RUNTIME_PLAN_TAG | (idx as u32)
}

pub(super) fn register_prebuilt_runtime_clone_plan(
    ctx: &mut JitContext,
    plan: &Arc<ClonePlan>,
) -> u32 {
    if let Some(pos) = ctx
        .runtime_clone_plans
        .iter()
        .position(|existing| Arc::ptr_eq(existing, plan))
    {
        return RUNTIME_PLAN_TAG | (pos as u32);
    }
    debug_assert_eq!(ctx.runtime_clone_plans.len(), ctx.runtime_clone_shapes.len());
    let idx = ctx.runtime_clone_plans.len();
    ctx.runtime_clone_plans.push(Arc::clone(plan));
    ctx.runtime_clone_shapes.push(ValueShape::Bool);
    RUNTIME_PLAN_TAG | (idx as u32)
}

#[inline]
fn clone_binary_pair(ctx: &mut JitContext, slots: &mut [u64]) -> bool {
    if slots.len() < 2 {
        ctx.fault = FAULT_INVALID_VALUE;
        return false;
    }
    let h0 = binary::jit_binary_clone(ctx as *mut JitContext, slots[0]);
    if ctx.fault != FAULT_NONE {
        return false;
    }
    let h1 = binary::jit_binary_clone(ctx as *mut JitContext, slots[1]);
    if ctx.fault != FAULT_NONE {
        return false;
    }
    slots[0] = h0;
    slots[1] = h1;
    true
}

pub(in crate::cranelift_jit) fn prepare_owned_slots_for_pack(
    ctx: &mut JitContext,
    plan: &ClonePlan,
    slots: &mut [u64],
) -> bool {
    match &plan.action {
        CloneAction::Copy => true,
        CloneAction::Binary => {
            let idx = slots[0] as usize;
            if idx >= ctx.binaries.len() {
                ctx.fault = FAULT_INVALID_VALUE;
                return false;
            }
            binary::invalidate_binary_cap(ctx, idx);
            true
        }
        CloneAction::Text => {
            let h = slots[0];
            if (h & text::BORROWED_TEXT_TAG) != 0 {
                let nh = text::jit_text_clone(ctx as *mut JitContext, h);
                if ctx.fault != FAULT_NONE {
                    return false;
                }
                slots[0] = nh;
                return true;
            }
            if ctx.text_fast_handle == h {
                ctx.sync_text_fast();
                ctx.text_fast_cap = 0;
            }
            if (h & text::CONST_TEXT_TAG) == 0 && (h as usize) >= ctx.texts.len() {
                ctx.fault = FAULT_INVALID_VALUE;
                return false;
            }
            true
        }
        CloneAction::Sequence(elem) => {
            let idx = slots[0] as usize;
            if idx >= ctx.vecs.len() {
                ctx.fault = FAULT_INVALID_VALUE;
                return false;
            }
            vec::sync_vec_len(ctx, idx);
            if let Some(hdr) = ctx.vec_headers.get_mut(idx) {
                hdr.fast_cap = 0;
            }
            if !matches!(elem.action, CloneAction::Copy) {
                demote_plan_caps(ctx, plan, slots);
            }
            true
        }
        CloneAction::Slice(_) | CloneAction::Map(_) => {
            demote_plan_caps(ctx, plan, slots);
            true
        }
        CloneAction::Fields(fields) => {
            for (offset, child) in fields {
                if *offset + child.width <= slots.len()
                    && !prepare_owned_slots_for_pack(ctx, child, &mut slots[*offset..*offset + child.width])
                {
                    return false;
                }
            }
            true
        }
        CloneAction::NicheOption(inner) => {
            if slots[0] != u64::MAX {
                prepare_owned_slots_for_pack(ctx, inner, &mut slots[..1])
            } else {
                true
            }
        }
        CloneAction::Variants(variants) => match variants.get(slots[0] as usize) {
            Some(Some(VariantClone::Inline(child))) => {
                if child.width < slots.len() {
                    prepare_owned_slots_for_pack(ctx, child, &mut slots[1..1 + child.width])
                } else {
                    true
                }
            }
            Some(Some(VariantClone::IndirectVec(child))) => {
                if slots.len() >= 2 {
                    let idx = slots[1] as usize;
                    if idx >= ctx.vecs.len() {
                        ctx.fault = FAULT_INVALID_VALUE;
                        return false;
                    }
                    vec::sync_vec_len(ctx, idx);
                    if let Some(hdr) = ctx.vec_headers.get_mut(idx) {
                        hdr.fast_cap = 0;
                    }
                    if !matches!(child.action, CloneAction::Copy) {
                        demote_plan_caps(ctx, plan, slots);
                    }
                }
                true
            }
            _ => true,
        },
    }
}

fn demote_plan_caps(ctx: &mut JitContext, plan: &ClonePlan, slots: &[u64]) {
    match &plan.action {
        CloneAction::Copy => {}
        CloneAction::Binary => {
            if let Some(cap) = ctx.binary_caps.get_mut(slots[0] as usize) {
                *cap = 0;
            }
        }
        CloneAction::Text => {
            if ctx.text_fast_handle == slots[0] {
                ctx.sync_text_fast();
                ctx.text_fast_cap = 0;
            }
        }
        CloneAction::Sequence(elem) => {
            let idx = slots[0] as usize;
            if let Some(hdr) = ctx.vec_headers.get_mut(idx) {
                hdr.fast_cap = 0;
            }
            if !matches!(elem.action, CloneAction::Copy) {
                if let Some(data_copy) = ctx.vecs.get(idx).map(|v| (v.elem_slots, v.data.as_slice().to_vec())) {
                    let (eslots, words) = data_copy;
                    for chunk in words.chunks_exact(eslots) {
                        demote_plan_caps(ctx, elem, chunk);
                    }
                }
            }
        }
        CloneAction::Slice(elem) => {
            let (start, slen) = unpack_slice_meta(slots[1]);
            if slen == 0 || slots[0] == u64::MAX {
                return;
            }
            let idx = slots[0] as usize;
            if let Some(hdr) = ctx.vec_headers.get_mut(idx) {
                hdr.fast_cap = 0;
            }
            if !matches!(elem.action, CloneAction::Copy) {
                if let Some((eslots, words)) = ctx.vecs.get(idx).and_then(|v| {
                    let es = v.elem_slots;
                    let s = start.checked_mul(es)?;
                    let e = s.checked_add(slen.checked_mul(es)?)?;
                    Some((es, v.data.as_slice().get(s..e)?.to_vec()))
                }) {
                    for chunk in words.chunks_exact(eslots) {
                        demote_plan_caps(ctx, elem, chunk);
                    }
                }
            }
        }
        CloneAction::Map(v_plan) => {
            let idx = slots[0] as usize;
            if let Some(hdr) = ctx.map_scalar_headers.get_mut(idx) {
                hdr.writable_cap = 0;
            }
            if !matches!(v_plan.action, CloneAction::Copy) {
                let vals: Vec<Vec<u64>> = match ctx.maps.get(idx) {
                    Some(map::JitMap::Scalar { entries, .. }) => entries.iter().map(|(_, &v)| vec![v]).collect(),
                    Some(map::JitMap::Multi { entries, .. }) => entries.iter().map(|(_, v)| v.to_vec()).collect(),
                    _ => Vec::new(),
                };
                for v in &vals {
                    demote_plan_caps(ctx, v_plan, v);
                }
            }
        }
        CloneAction::Fields(fields) => {
            for (offset, child) in fields {
                if *offset + child.width <= slots.len() {
                    demote_plan_caps(ctx, child, &slots[*offset..*offset + child.width]);
                }
            }
        }
        CloneAction::NicheOption(inner) => {
            if slots[0] != u64::MAX {
                demote_plan_caps(ctx, inner, &slots[..1]);
            }
        }
        CloneAction::Variants(variants) => {
            match variants.get(slots[0] as usize) {
                Some(Some(VariantClone::Inline(child))) => {
                    if child.width < slots.len() {
                        demote_plan_caps(ctx, child, &slots[1..1 + child.width]);
                    }
                }
                Some(Some(VariantClone::IndirectVec(child))) if slots.len() >= 2 => {
                    {
                        let idx = slots[1] as usize;
                        if let Some(hdr) = ctx.vec_headers.get_mut(idx) {
                            hdr.fast_cap = 0;
                        }
                        if !matches!(child.action, CloneAction::Copy) {
                            if let Some(words) = ctx.vecs.get(idx).map(|v| v.data.as_slice().to_vec()) {
                                if words.len() >= child.width {
                                    demote_plan_caps(ctx, child, &words[..child.width]);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

/// P0-5 Demote-on-Extract: recursively zero write caps (`fast_cap / writable_cap / binary_caps`)
/// on child handles extracted from a shared parent container so inline fast paths always enter CoW check.
pub(super) fn demote_shared_child_caps_vec_tmp(
    ctx: &mut JitContext,
    shape_id: u32,
    range: std::ops::Range<usize>,
) {
    if shape_id == u32::MAX || range.is_empty() {
        return;
    }
    let len = range.len();
    if len <= 8 {
        let mut buf = [0u64; 8];
        buf[..len].copy_from_slice(&ctx.vec_tmp[range]);
        demote_shared_child_caps(ctx, shape_id, &buf[..len]);
    } else {
        let buf = ctx.vec_tmp[range].to_vec();
        demote_shared_child_caps(ctx, shape_id, &buf);
    }
}

pub(super) fn demote_shared_child_caps(ctx: &mut JitContext, shape_id: u32, slots: &[u64]) {
    if shape_id == u32::MAX || slots.is_empty() {
        return;
    }
    if shape_id == BINARY_PAIR_PLAN_ID {
        for &h in slots.iter().take(2) {
            if let Some(cap) = ctx.binary_caps.get_mut(h as usize) { *cap = 0; }
        }
        return;
    }
    if shape_id == BINARY_SINGLE_PLAN_ID || shape_id == BINARY_F64_PAIR_PLAN_ID {
        if let Some(cap) = ctx.binary_caps.get_mut(slots[0] as usize) { *cap = 0; }
        return;
    }
    if shape_id == TEXT_SINGLE_PLAN_ID {
        if ctx.text_fast_handle == slots[0] {
            ctx.sync_text_fast();
            ctx.text_fast_cap = 0;
        }
        return;
    }
    let plan: Option<Arc<ClonePlan>> = if (shape_id & RUNTIME_PLAN_TAG) != 0 {
        ctx.runtime_clone_plans.get((shape_id & !RUNTIME_PLAN_TAG) as usize).cloned()
    } else {
        None
    };
    if let Some(p) = plan {
        demote_plan_caps(ctx, &p, slots);
    } else if !ctx.clone_plans.is_null() {
        let plans = unsafe { &*ctx.clone_plans };
        if let Some(p) = plans.get(shape_id as usize) {
            let p_ptr = p as *const ClonePlan;
            demote_plan_caps(ctx, unsafe { &*p_ptr }, slots);
        }
    }
}

pub(super) fn deep_clone_by_id(ctx: &mut JitContext, shape_id: u32, slots: &mut [u64]) -> bool {
    if shape_id == u32::MAX {
        return true;
    }
    if shape_id == BINARY_PAIR_PLAN_ID {
        return clone_binary_pair(ctx, slots);
    }
    if shape_id == BINARY_SINGLE_PLAN_ID || shape_id == BINARY_F64_PAIR_PLAN_ID {
        let h0 = binary::jit_binary_clone(ctx as *mut JitContext, slots[0]);
        if ctx.fault != FAULT_NONE {
            return false;
        }
        slots[0] = h0;
        return true;
    }
    if shape_id == TEXT_SINGLE_PLAN_ID {
        let h0 = text::jit_text_clone(ctx as *mut JitContext, slots[0]);
        if ctx.fault != FAULT_NONE {
            return false;
        }
        slots[0] = h0;
        return true;
    }
    if (shape_id & RUNTIME_PLAN_TAG) != 0 {
        let idx = (shape_id & !RUNTIME_PLAN_TAG) as usize;
        let Some(plan) = ctx.runtime_clone_plans.get(idx).cloned() else {
            ctx.fault = FAULT_INVALID_VALUE;
            return false;
        };
        return deep_clone_slots(ctx, &plan, slots);
    }
    let shapes_ptr = ctx.clone_plans;
    if shapes_ptr.is_null() {
        ctx.fault = FAULT_INVALID_VALUE;
        return false;
    }
    let Some(plan) = (unsafe { &*shapes_ptr }).get(shape_id as usize) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return false;
    };
    deep_clone_slots(ctx, plan, slots)
}

pub(super) fn eval_eq_action(ctx: &mut JitContext, action: &EqAction, left: &[u64], right: &[u64]) -> bool {
    if left == right && !matches!(action, EqAction::Float32 | EqAction::Float64) {
        return true;
    }
    match action {
        EqAction::Bits => left == right,
        EqAction::Float32 => f32::from_bits(left[0] as u32) == f32::from_bits(right[0] as u32),
        EqAction::Float64 => f64::from_bits(left[0]) == f64::from_bits(right[0]),
        EqAction::Binary => binary::jit_binary_eq(ctx as *mut JitContext, left[0], right[0]) != 0,
        EqAction::Text => text::jit_text_eq(ctx as *mut JitContext, left[0], right[0]) != 0,
        EqAction::Json => json_tape::jit_json_eq(ctx as *mut JitContext, left[0], right[0]) != 0,
        EqAction::Sequence(sub) => {
            if matches!(**sub, EqAction::Bits) {
                return vec::jit_vec_eq(ctx as *mut JitContext, left[0], right[0], u32::MAX) != 0;
            }
            let (li, ri) = (left[0] as usize, right[0] as usize);
            vec::sync_vec_len(ctx, li);
            vec::sync_vec_len(ctx, ri);
            let (Some(a), Some(b)) = (ctx.vecs.get(li), ctx.vecs.get(ri)) else { return false; };
            if a.elem_slots != b.elem_slots || a.len() != b.len() {
                return false;
            }
            if a.data.is_packed() || b.data.is_packed() {
                let n = a.len();
                let mut pairs = Vec::with_capacity(n);
                for i in 0..n {
                    let wa = if a.data.is_packed() { a.data.read_packed_elem(i) } else { a.data.as_slice().get(i).copied() };
                    let wb = if b.data.is_packed() { b.data.read_packed_elem(i) } else { b.data.as_slice().get(i).copied() };
                    let (Some(wa), Some(wb)) = (wa, wb) else { return false };
                    pairs.push((wa, wb));
                }
                return pairs.into_iter().all(|(wa, wb)| eval_eq_action(ctx, sub, &[wa], &[wb]));
            }
            let es = a.elem_slots;
            let total = a.len() * es;
            let sa: Vec<u64> = a.data.as_slice()[..total].to_vec();
            let sb: Vec<u64> = b.data.as_slice()[..total].to_vec();
            sa.chunks_exact(es)
                .zip(sb.chunks_exact(es))
                .all(|(ca, cb)| eval_eq_action(ctx, sub, ca, cb))
        }
        EqAction::Slice(sub) => {
            if matches!(**sub, EqAction::Bits) {
                return vec::jit_slice_eq(
                    ctx as *mut JitContext,
                    left[0],
                    left[1],
                    right[0],
                    right[1],
                    u32::MAX,
                ) != 0;
            }
            let (ls, llen) = unpack_slice_meta(left[1]);
            let (rs, rlen) = unpack_slice_meta(right[1]);
            if llen != rlen {
                return false;
            }
            if llen == 0 {
                return true;
            }
            if left[0] == right[0] && ls == rs {
                return true;
            }
            if left[0] == u64::MAX || right[0] == u64::MAX {
                return false;
            }
            let (li, ri) = (left[0] as usize, right[0] as usize);
            vec::sync_vec_len(ctx, li);
            vec::sync_vec_len(ctx, ri);
            let (Some(a), Some(b)) = (ctx.vecs.get(li), ctx.vecs.get(ri)) else { return false };
            if a.elem_slots != b.elem_slots || ls + llen > a.len() || rs + rlen > b.len() {
                return false;
            }
            if a.data.is_packed() || b.data.is_packed() {
                let mut pairs = Vec::with_capacity(llen);
                for i in 0..llen {
                    let wa = if a.data.is_packed() { a.data.read_packed_elem(ls + i) } else { a.data.as_slice().get(ls + i).copied() };
                    let wb = if b.data.is_packed() { b.data.read_packed_elem(rs + i) } else { b.data.as_slice().get(rs + i).copied() };
                    let (Some(wa), Some(wb)) = (wa, wb) else { return false };
                    pairs.push((wa, wb));
                }
                return pairs.into_iter().all(|(wa, wb)| eval_eq_action(ctx, sub, &[wa], &[wb]));
            }
            let es = a.elem_slots;
            let sa = a.data.as_slice()[ls * es..(ls + llen) * es].to_vec();
            let sb = b.data.as_slice()[rs * es..(rs + rlen) * es].to_vec();
            sa.chunks_exact(es)
                .zip(sb.chunks_exact(es))
                .all(|(ca, cb)| eval_eq_action(ctx, sub, ca, cb))
        }
        EqAction::Map(sub) => {
            if matches!(**sub, EqAction::Bits) {
                return map::jit_map_eq(ctx as *mut JitContext, left[0], right[0], u32::MAX) != 0;
            }
            map::map_eq_with_action(ctx, left[0], right[0], sub)
        }
        EqAction::Fields(fields) => fields.iter().all(|(off, w, sub)| {
            eval_eq_action(ctx, sub, &left[*off..*off + *w], &right[*off..*off + *w])
        }),
        EqAction::NicheOption(sub) => {
            if left[0] == u64::MAX || right[0] == u64::MAX {
                left[0] == right[0]
            } else {
                eval_eq_action(ctx, sub, &left[..1], &right[..1])
            }
        }
        EqAction::Variants(variants) => {
            if left[0] != right[0] {
                return false;
            }
            match variants.get(left[0] as usize) {
                Some(Some(VariantEq::Inline(w, sub))) => {
                    eval_eq_action(ctx, sub, &left[1..1 + *w], &right[1..1 + *w])
                }
                Some(Some(VariantEq::IndirectVec(w, sub))) => {
                    if matches!(sub, EqAction::Bits) {
                        return vec::jit_vec_eq(ctx as *mut JitContext, left[1], right[1], u32::MAX) != 0;
                    }
                    let (li, ri) = (left[1] as usize, right[1] as usize);
                    vec::sync_vec_len(ctx, li);
                    vec::sync_vec_len(ctx, ri);
                    let (Some(a), Some(b)) = (ctx.vecs.get(li), ctx.vecs.get(ri)) else { return false };
                    if a.data.as_slice().len() < *w || b.data.as_slice().len() < *w {
                        return false;
                    }
                    let sa = a.data.as_slice()[..*w].to_vec();
                    let sb = b.data.as_slice()[..*w].to_vec();
                    eval_eq_action(ctx, sub, &sa, &sb)
                }
                Some(None) => true,
                None => false,
            }
        }
    }
}

pub(super) fn slots_equal_by_id(ctx: &mut JitContext, shape_id: u32, left: &[u64], right: &[u64]) -> bool {
    if shape_id == u32::MAX {
        return left == right;
    }
    if shape_id == TEXT_SINGLE_PLAN_ID {
        return text::jit_text_eq(ctx as *mut JitContext, left[0], right[0]) != 0;
    }
    if shape_id == BINARY_SINGLE_PLAN_ID {
        return binary::jit_binary_eq(ctx as *mut JitContext, left[0], right[0]) != 0;
    }
    if (shape_id & RUNTIME_PLAN_TAG) != 0 {
        let idx = (shape_id & !RUNTIME_PLAN_TAG) as usize;
        let Some(plan) = ctx.runtime_clone_plans.get(idx).cloned() else {
            return false;
        };
        return eval_eq_action(ctx, &plan.eq_action, left, right);
    }
    let shapes_ptr = ctx.clone_plans;
    if shapes_ptr.is_null() {
        return left == right;
    }
    let eq_act = match (unsafe { &*shapes_ptr }).get(shape_id as usize) {
        Some(plan) => plan.eq_action.clone(),
        None => return false,
    };
    eval_eq_action(ctx, &eq_act, left, right)
}

pub(super) fn deep_clone_slice_by_id(
    ctx: &mut JitContext,
    shape_id: u32,
    data: &mut [u64],
    elem_slots: usize,
) -> bool {
    if shape_id == u32::MAX || data.is_empty() {
        return true;
    }
    if shape_id == BINARY_PAIR_PLAN_ID {
        for element in data.chunks_exact_mut(elem_slots) {
            if !clone_binary_pair(ctx, element) {
                return false;
            }
        }
        return true;
    }
    if shape_id == BINARY_SINGLE_PLAN_ID || shape_id == BINARY_F64_PAIR_PLAN_ID {
        for element in data.chunks_exact_mut(elem_slots) {
            let h0 = binary::jit_binary_clone(ctx as *mut JitContext, element[0]);
            if ctx.fault != FAULT_NONE {
                return false;
            }
            element[0] = h0;
        }
        return true;
    }
    if shape_id == TEXT_SINGLE_PLAN_ID {
        for element in data.chunks_exact_mut(elem_slots) {
            let h0 = text::jit_text_clone(ctx as *mut JitContext, element[0]);
            if ctx.fault != FAULT_NONE {
                return false;
            }
            element[0] = h0;
        }
        return true;
    }
    if (shape_id & RUNTIME_PLAN_TAG) != 0 {
        let idx = (shape_id & !RUNTIME_PLAN_TAG) as usize;
        let Some(plan) = ctx.runtime_clone_plans.get(idx).cloned() else {
            ctx.fault = FAULT_INVALID_VALUE;
            return false;
        };
        for element in data.chunks_exact_mut(elem_slots) {
            if !deep_clone_slots(ctx, &plan, element) {
                return false;
            }
        }
        return true;
    }
    let shapes_ptr = ctx.clone_plans;
    if shapes_ptr.is_null() {
        ctx.fault = FAULT_INVALID_VALUE;
        return false;
    }
    let Some(plan) = (unsafe { &*shapes_ptr }).get(shape_id as usize) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return false;
    };
    for element in data.chunks_exact_mut(elem_slots) {
        if !deep_clone_slots(ctx, plan, element) {
            return false;
        }
    }
    true
}

pub(in crate::cranelift_jit) fn deep_clone_map_values(
    ctx: &mut JitContext,
    val_shape_id: u32,
    rebuilt: &mut map::JitMap,
) -> bool {
    if val_shape_id == u32::MAX {
        return true;
    }
    let runtime_plan;
    let plan: &ClonePlan = if (val_shape_id & RUNTIME_PLAN_TAG) != 0 {
        let idx = (val_shape_id & !RUNTIME_PLAN_TAG) as usize;
        let Some(p) = ctx.runtime_clone_plans.get(idx).cloned() else {
            ctx.fault = FAULT_INVALID_VALUE;
            return false;
        };
        runtime_plan = p;
        &runtime_plan
    } else {
        let shapes_ptr = ctx.clone_plans;
        if shapes_ptr.is_null() {
            ctx.fault = FAULT_INVALID_VALUE;
            return false;
        }
        let Some(p) = (unsafe { &*shapes_ptr }).get(val_shape_id as usize) else {
            ctx.fault = FAULT_INVALID_VALUE;
            return false;
        };
        p
    };
    match rebuilt {
        map::JitMap::Scalar { entries, .. } => {
            let st = Arc::get_mut(entries).expect("budgeted_clone returns unique Arc");
            st.for_each_val_mut(|value| deep_clone_slots(ctx, plan, std::slice::from_mut(value)))
        }
        map::JitMap::Multi { entries, .. } => Arc::get_mut(entries)
            .expect("budgeted_clone returns unique Arc")
            .for_each_val_mut(|value| deep_clone_slots(ctx, plan, value)),
        map::JitMap::ScalarPersistent { .. } | map::JitMap::Host { .. } => true,
    }
}

pub(super) extern "C" fn jit_deep_clone(ctx: *mut JitContext, shape_id: u32) {
    let ctx = unsafe { &mut *ctx };
    let shapes_ptr = ctx.clone_plans;
    if shapes_ptr.is_null() {
        ctx.fault = FAULT_INVALID_VALUE;
        return;
    }
    let Some(shape) = (unsafe { &*shapes_ptr }).get(shape_id as usize) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return;
    };
    let mut tmp = std::mem::replace(&mut ctx.vec_tmp, slots::Slots::from(&mut [][..]));
    deep_clone_slots(ctx, shape, &mut tmp[..shape.width]);
    ctx.vec_tmp = tmp;
}

pub(crate) fn contains_carrier(shape: &ValueShape) -> bool {
    match shape {
        ValueShape::Struct { fields, .. } => {
            is_heap_carrier(shape) || fields.iter().any(|(_, f)| contains_carrier(f))
        }
        ValueShape::Option(inner)
        | ValueShape::Vector(inner)
        | ValueShape::Array(inner, _)
        | ValueShape::Slice(inner) => contains_carrier(inner),
        ValueShape::Result(ok, err) => contains_carrier(ok) || contains_carrier(err),
        ValueShape::Enum { variants, .. } => variants
            .iter()
            .any(|(_, p)| p.as_ref().is_some_and(contains_carrier)),
        ValueShape::Map(_) => shape
            .map_parts()
            .is_ok_and(|(k, v)| contains_carrier(k) || contains_carrier(v)),
        _ => false,
    }
}

pub(super) fn has_carrier_abi(func: &Function) -> bool {
    func.signature.parameters.iter().any(contains_carrier)
        || func.signature.result.as_ref().is_some_and(contains_carrier)
}

fn is_unhandled_intrinsic(name: &str) -> bool {
    if name.starts_with(crate::nif::NIF_PREFIX) {
        return true;
    }
    if heap_cells::classify_heap_intrinsic(name).is_some() {
        return false;
    }
    celc_mir::heap_codec::is_builtin(name)
        || celc_parser::value_builtins::ValueBuiltin::from_name(name).is_some()
}

/// Check whether a single function's own types and instructions are Tier-1
/// eligible, and return the ordinary callees to visit from this function.
pub(super) fn function_locally_eligible(func: &Function) -> Option<Vec<String>> {
    if func.blocks.is_empty()
        || celc_mir::heap_codec::is_builtin(&func.name)
        || celc_parser::value_builtins::ValueBuiltin::from_name(&func.name).is_some()
    {
        return None;
    }
    for kind in &func.kinds {
        ShapeLayout::of(kind)?;
    }
    for cap in &func.captures {
        ShapeLayout::of(cap)?;
    }

    let mut callees = Vec::new();
    for block in &func.blocks {
        check_block(func, block, &mut callees)?;
    }
    Some(callees)
}

#[inline]
pub(super) fn shape_is_int_index(shape: &ValueShape) -> bool {
    matches!(shape, ValueShape::I64 | ValueShape::U64 | ValueShape::Narrow(_))
}

#[inline]
pub(super) fn shape_is_signed_int(shape: &ValueShape) -> bool {
    matches!(shape, ValueShape::I64)
        || matches!(shape, ValueShape::Narrow(k) if k.signed())
}

pub(super) fn intrinsic_payload_shape(name: &str) -> Option<ValueShape> {
    celc_mir::heap_codec::prepared(name).ok().map(|p| p.shape().clone())
}

#[inline]
fn heap_carrier_key(shape: &ValueShape) -> Option<&str> {
    if is_heap_carrier(shape) {
        if let ValueShape::Struct { name, .. } = shape {
            return Some(name.as_str());
        }
    }
    None
}

pub(super) fn collect_carrier_shapes(shape: &ValueShape, out: &mut std::collections::HashSet<String>) {
    if let Some(key) = heap_carrier_key(shape) {
        if !out.contains(key) {
            out.insert(key.to_owned());
        }
    }
    match shape {
        ValueShape::Vector(e) | ValueShape::Array(e, _) | ValueShape::Slice(e) => {
            collect_carrier_shapes(e, out);
        }
        ValueShape::Map(_) => {
            if let Ok((k, v)) = shape.map_parts() {
                collect_carrier_shapes(k, out);
                collect_carrier_shapes(v, out);
            }
        }
        ValueShape::Struct { fields, .. } => {
            for (_, f) in fields {
                collect_carrier_shapes(f, out);
            }
        }
        ValueShape::Option(inner) => collect_carrier_shapes(inner, out),
        ValueShape::Result(ok, err) => {
            collect_carrier_shapes(ok, out);
            collect_carrier_shapes(err, out);
        }
        ValueShape::Enum { variants, .. } => {
            for (_, p) in variants {
                if let Some(ps) = p {
                    collect_carrier_shapes(ps, out);
                }
            }
        }
        _ => {}
    }
}

pub(super) fn shape_mentions_any_carrier(
    shape: &ValueShape,
    set: &std::collections::HashSet<String>,
) -> bool {
    if set.is_empty() {
        return false;
    }
    if let Some(key) = heap_carrier_key(shape) {
        if set.contains(key) {
            return true;
        }
    }
    match shape {
        ValueShape::Vector(e) | ValueShape::Array(e, _) | ValueShape::Slice(e) => {
            shape_mentions_any_carrier(e, set)
        }
        ValueShape::Map(_) => shape
            .map_parts()
            .is_ok_and(|(k, v)| shape_mentions_any_carrier(k, set) || shape_mentions_any_carrier(v, set)),
        ValueShape::Struct { fields, .. } => {
            fields.iter().any(|(_, f)| shape_mentions_any_carrier(f, set))
        }
        ValueShape::Option(inner) => shape_mentions_any_carrier(inner, set),
        ValueShape::Result(ok, err) => {
            shape_mentions_any_carrier(ok, set) || shape_mentions_any_carrier(err, set)
        }
        ValueShape::Enum { variants, .. } => variants
            .iter()
            .any(|(_, p)| p.as_ref().is_some_and(|ps| shape_mentions_any_carrier(ps, set))),
        _ => false,
    }
}

fn check_block(func: &Function, block: &BasicBlock, callees: &mut Vec<String>) -> Option<()> {
    for op in &block.operations {
        match op {
            Op::Const { dest, value } => {
                if !matches!(
                    (&func.kinds[dest.0], value),
                    (ValueShape::Text | ValueShape::HeapText, Value::Text(_))
                        | (ValueShape::Binary, Value::Bytes(_))
                ) {
                    let mut tmp = Vec::new();
                    encode_value(&func.kinds[dest.0], value, &mut tmp)?;
                }
            }
            Op::Phi { .. }
            | Op::Clone { .. }
            | Op::Record { .. }
            | Op::Field { .. }
            | Op::WithField { .. }
            | Op::Make { .. }
            | Op::Test { .. }
            | Op::Extract { .. }
            | Op::BinaryNew { .. }
            | Op::BinaryConcat { .. } => {}
            Op::BinaryPush { value, .. } => {
                if !matches!(
                    func.kinds[value.0],
                    ValueShape::I64
                        | ValueShape::U64
                        | ValueShape::Narrow(_)
                        | ValueShape::Wide(_)
                        | ValueShape::Float(_)
                ) {
                    return None;
                }
            }
            Op::Len { source, .. } => {
                if !matches!(
                    func.kinds[source.0],
                    ValueShape::Binary
                        | ValueShape::Vector(_)
                        | ValueShape::Array(_, _)
                        | ValueShape::Slice(_)
                        | ValueShape::Map(_)
                        | ValueShape::Text
                        | ValueShape::HeapText
                ) {
                    return None;
                }
            }
            Op::TextConcat { .. } | Op::TextClone { .. } | Op::TextQuery { .. } => {}
            Op::TextSplice { start, end, .. } => {
                if !shape_is_int_index(&func.kinds[start.0])
                    || !shape_is_int_index(&func.kinds[end.0])
                {
                    return None;
                }
            }
            Op::TextTruncate { length, .. } => {
                if !shape_is_int_index(&func.kinds[length.0]) {
                    return None;
                }
            }
            Op::MapNew { dest } => {
                if !matches!(func.kinds[dest.0], ValueShape::Map(_)) {
                    return None;
                }
            }
            Op::MapPut { source, .. } | Op::MapGet { source, .. } | Op::MapRemove { source, .. } => {
                if !matches!(func.kinds[source.0], ValueShape::Map(_)) {
                    return None;
                }
            }
            Op::Capacity { source, .. } => {
                if !matches!(func.kinds[source.0], ValueShape::Vector(_)) {
                    return None;
                }
            }
            Op::Index { source, index, .. } => {
                let idx_ok = if matches!(func.kinds[source.0], ValueShape::Map(_)) {
                    matches!(func.kinds[index.0], ValueShape::I64 | ValueShape::U64)
                } else {
                    shape_is_int_index(&func.kinds[index.0])
                };
                if !matches!(
                    func.kinds[source.0],
                    ValueShape::Binary
                        | ValueShape::Map(_)
                        | ValueShape::Vector(_)
                        | ValueShape::Array(_, _)
                        | ValueShape::Slice(_)
                ) || !idx_ok
                {
                    return None;
                }
            }
            Op::WithIndex { source, index, .. } => {
                if !matches!(
                    func.kinds[source.0],
                    ValueShape::Vector(_) | ValueShape::Array(_, _) | ValueShape::Slice(_)
                ) || !shape_is_int_index(&func.kinds[index.0])
                {
                    return None;
                }
            }
            Op::Array { dest, .. } => {
                if !matches!(func.kinds[dest.0], ValueShape::Array(_, _)) {
                    return None;
                }
            }
            Op::Slice { source, start, end, .. } => {
                if !matches!(
                    func.kinds[source.0],
                    ValueShape::Binary
                        | ValueShape::Vector(_)
                        | ValueShape::Array(_, _)
                        | ValueShape::Slice(_)
                        | ValueShape::Text
                        | ValueShape::HeapText
                ) || !shape_is_int_index(&func.kinds[start.0])
                    || !shape_is_int_index(&func.kinds[end.0])
                {
                    return None;
                }
            }
            Op::VecNew { capacity, .. } => {
                if !shape_is_int_index(&func.kinds[capacity.0]) {
                    return None;
                }
            }
            Op::VecFrom { source, .. } => {
                if !matches!(func.kinds[source.0], ValueShape::Array(_, _) | ValueShape::Slice(_)) {
                    return None;
                }
            }
            Op::VecPush { source, .. }
            | Op::VecClone { source, .. }
            | Op::VecClear { source, .. }
            | Op::VecReverse { source, .. }
            | Op::VecPop { source, .. } => {
                if !matches!(func.kinds[source.0], ValueShape::Vector(_)) {
                    return None;
                }
            }
            Op::VecExtend { source, other, .. } => {
                if !matches!(func.kinds[source.0], ValueShape::Vector(_))
                    || !matches!(func.kinds[other.0], ValueShape::Vector(_))
                {
                    return None;
                }
            }
            Op::VecReserve { source, additional, .. } => {
                if !matches!(func.kinds[source.0], ValueShape::Vector(_))
                    || !shape_is_int_index(&func.kinds[additional.0])
                {
                    return None;
                }
            }
            Op::VecTruncate { source, length, .. } => {
                if !matches!(func.kinds[source.0], ValueShape::Vector(_))
                    || !shape_is_int_index(&func.kinds[length.0])
                {
                    return None;
                }
            }
            Op::VecSwap { source, left, right, .. } => {
                if !matches!(func.kinds[source.0], ValueShape::Vector(_))
                    || !shape_is_int_index(&func.kinds[left.0])
                    || !shape_is_int_index(&func.kinds[right.0])
                {
                    return None;
                }
            }
            Op::VecInsert { source, index, .. } | Op::VecRemove { source, index, .. } => {
                if !matches!(func.kinds[source.0], ValueShape::Vector(_))
                    || !shape_is_int_index(&func.kinds[index.0])
                {
                    return None;
                }
            }
            Op::Equal { left, .. } => {
                // Support scalars, flat structs, and sums without nested floats.
                let shape = &func.kinds[left.0];
                if !supports_equal(shape) {
                    return None;
                }
            }
            Op::Binary { op, left, .. } => {
                let shape = &func.kinds[left.0];
                match shape {
                    ValueShape::I64
                    | ValueShape::U64
                    | ValueShape::Narrow(_)
                    | ValueShape::Wide(_) => {}
                    ValueShape::Float(FloatKind::F32 | FloatKind::F64) => {
                        if matches!(op, Binary::Bits(_)) {
                            return None;
                        }
                    }
                    ValueShape::Char => {
                        if !matches!(
                            op,
                            Binary::Less
                                | Binary::LessEqual
                                | Binary::Greater
                                | Binary::GreaterEqual
                                | Binary::NotEqual
                        ) {
                            return None;
                        }
                    }
                    ValueShape::Bool | ValueShape::Atom | ValueShape::Text | ValueShape::HeapText
                        if *op == Binary::NotEqual => {}
                    _ => return None,
                }
            }
            Op::Unary { dest, op, value } => {
                let shape = &func.kinds[value.0];
                let dst_shape = &func.kinds[dest.0];
                match (op, shape) {
                    (
                        Unary::IntCast,
                        ValueShape::I64 | ValueShape::U64 | ValueShape::Narrow(_) | ValueShape::Wide(_),
                    ) if matches!(
                        dst_shape,
                        ValueShape::I64 | ValueShape::U64 | ValueShape::Narrow(_) | ValueShape::Wide(_)
                    ) => {}
                    (
                        Unary::ToU64Bits,
                        ValueShape::I64 | ValueShape::U64 | ValueShape::Narrow(_) | ValueShape::Wide(_),
                    ) if *dst_shape == ValueShape::U64 => {}
                    (Unary::Neg, ValueShape::I64 | ValueShape::Float(_)) => {}
                    (Unary::Neg, ValueShape::Narrow(k)) if k.signed() => {}
                    (Unary::Neg, ValueShape::Wide(WideInt::I128)) => {}
                    (Unary::Not, ValueShape::Bool) => {}
                    (
                        Unary::BitNot,
                        ValueShape::I64
                        | ValueShape::U64
                        | ValueShape::Narrow(_)
                        | ValueShape::Wide(_),
                    ) => {}
                    _ => return None,
                }
            }
            Op::Call { name, .. } => {
                if celc_mir::nested::exc_intrinsic_signature(name).is_some()
                    || codecs::operation(name).is_some()
                    || host_call::recognizes(name)
                {
                    continue;
                }
                if name == celc_mir::nested::STACKTRACE || name == celc_mir::nested::CODE_APPLY || is_unhandled_intrinsic(name) {
                    return None;
                }
                if heap_cells::classify_heap_intrinsic(name).is_none() {
                    callees.push(name.clone());
                }
            }
            Op::CallUnit { name, .. } => {
                if celc_mir::nested::exc_intrinsic_signature(name).is_some()
                    || host_call::recognizes(name)
                {
                    continue;
                }
                if name == celc_mir::nested::STACKTRACE || name == celc_mir::nested::CODE_APPLY || is_unhandled_intrinsic(name) {
                    return None;
                }
                if print_builtin_kind(name).is_none() {
                    callees.push(name.clone());
                }
            }
        }
    }
    match &block.exit {
        Some(
            Exit::Return(_)
            | Exit::ReturnUnit
            | Exit::Jump(_)
            | Exit::Branch { .. }
            | Exit::Trap,
        ) => Some(()),
        Some(Exit::ReturnCaptured { values, .. }) if values.len() == func.captures.len() => Some(()),
        _ => None,
    }
}

/// Cold compile-time diagnostic helper: explains why `function_locally_eligible`
/// rejected a function from the `native-stack` Cranelift fast path.
pub(crate) fn explain_ineligible(func: &Function) -> String {
    if func.blocks.is_empty() {
        return "empty blocks".into();
    }
    if celc_mir::heap_codec::is_builtin(&func.name) {
        return format!("heap_codec builtin {}", func.name);
    }
    if celc_parser::value_builtins::ValueBuiltin::from_name(&func.name).is_some() {
        return format!("value builtin {}", func.name);
    }
    for (i, kind) in func.kinds.iter().enumerate() {
        if ShapeLayout::of(kind).is_none() {
            return format!("unsupported register shape r{i}: {kind:?}");
        }
    }
    let mut callees = Vec::new();
    for (b, block) in func.blocks.iter().enumerate() {
        if check_block(func, block, &mut callees).is_none() {
            for (op_idx, op) in block.operations.iter().enumerate() {
                let probe = BasicBlock {
                    operations: vec![op.clone()],
                    exit: Some(Exit::ReturnUnit),
                    fault_target: None,
                };
                if check_block(func, &probe, &mut Vec::new()).is_none() {
                    let detail = match op {
                        Op::Call { name, .. } | Op::CallUnit { name, .. } => {
                            format!("unhandled call `{name}`")
                        }
                        _ => format!("{op:?}"),
                    };
                    return format!("block {b} op {op_idx}: {detail}");
                }
            }
            return format!("block {b} unsupported exit {:?}", block.exit);
        }
    }
    "unknown reason".into()
}

fn supports_equal(shape: &ValueShape) -> bool {
    match shape {
        ValueShape::I64
        | ValueShape::U64
        | ValueShape::Narrow(_)
        | ValueShape::Wide(_)
        | ValueShape::Bool
        | ValueShape::Char
        | ValueShape::Atom
        | ValueShape::Float(_)
        | ValueShape::Binary
        | ValueShape::Text
        | ValueShape::HeapText => true,
        ValueShape::Struct { fields, .. } => fields.iter().all(|(_, f)| supports_equal_field(f)),
        ValueShape::Option(inner) => supports_equal_field(inner),
        ValueShape::Result(ok, err) => supports_equal_field(ok) && supports_equal_field(err),
        ValueShape::Enum { variants, .. } => variants
            .iter()
            .all(|(_, p)| p.as_ref().is_none_or(supports_equal_field)),
        ValueShape::Vector(elem) | ValueShape::Array(elem, _) | ValueShape::Slice(elem) => {
            supports_equal_no_float(elem)
        }
        ValueShape::Map(_) => shape
            .map_parts()
            .is_ok_and(|(k, v)| supports_equal_no_float(k) && supports_equal_no_float(v)),
    }
}

pub(super) fn supports_equal_field(shape: &ValueShape) -> bool {
    match shape {
        ValueShape::Binary | ValueShape::Text | ValueShape::HeapText => true,
        ValueShape::Struct { fields, .. } => fields.iter().all(|(_, f)| supports_equal_field(f)),
        ValueShape::Option(inner) => supports_equal_field(inner),
        ValueShape::Result(ok, err) => supports_equal_field(ok) && supports_equal_field(err),
        ValueShape::Enum { variants, .. } => variants
            .iter()
            .all(|(_, p)| p.as_ref().is_none_or(supports_equal_field)),
        ValueShape::Vector(elem) | ValueShape::Array(elem, _) | ValueShape::Slice(elem) => {
            supports_equal_no_float(elem)
        }
        ValueShape::Map(_) => shape
            .map_parts()
            .is_ok_and(|(k, v)| supports_equal_no_float(k) && supports_equal_no_float(v)),
        _ => supports_equal_no_float(shape),
    }
}

fn supports_equal_no_float(shape: &ValueShape) -> bool {
    match shape {
        ValueShape::I64
        | ValueShape::U64
        | ValueShape::Narrow(_)
        | ValueShape::Wide(_)
        | ValueShape::Bool
        | ValueShape::Char
        | ValueShape::Atom
        | ValueShape::Float(_) => true,
        ValueShape::Struct { fields, .. } => fields.iter().all(|(_, f)| supports_equal_no_float(f)),
        ValueShape::Option(inner) => supports_equal_no_float(inner),
        ValueShape::Result(ok, err) => {
            supports_equal_no_float(ok) && supports_equal_no_float(err)
        }
        ValueShape::Enum { variants, .. } => variants
            .iter()
            .all(|(_, p)| p.as_ref().is_none_or(supports_equal_no_float)),
        _ => false,
    }
}

type EntryTrampoline = unsafe extern "C" fn(*mut JitContext, u64) -> i32;

struct HostMapParam {
    shapes: std::sync::Arc<(ValueShape, ValueShape)>,
    key_slots: usize,
    val_slots: usize,
    max_len: usize,
    val_clone_plan: Option<Arc<ClonePlan>>,
}

struct VecParamMeta {
    elem_slots: usize,
    packed: Option<(u8, bool)>,
    max_len: Option<usize>,
    clone_plan: Option<Arc<ClonePlan>>,
}

enum EntryParams<'a> {
    ReadOnly(&'a [Value]),
    InPlaceState(&'a mut [Value]),
    InPlaceStateWithReply(&'a mut [Value]),
    SlimState(&'a mut proc_stackless::NativeSlimState),
    SlimStateWithReply(&'a mut proc_stackless::NativeSlimState),
}

impl EntryParams<'_> {
    #[inline]
    fn head_count(&self) -> usize {
        match self {
            Self::ReadOnly(s) => s.len(),
            Self::InPlaceState(s) | Self::InPlaceStateWithReply(s) => s.len(),
            Self::SlimState(slim) | Self::SlimStateWithReply(slim) => slim.shapes.len(),
        }
    }
    #[inline]
    fn as_slice(&self) -> &[Value] {
        match self {
            Self::ReadOnly(s) => s,
            Self::InPlaceState(s) | Self::InPlaceStateWithReply(s) => s,
            Self::SlimState(_) | Self::SlimStateWithReply(_) => &[],
        }
    }
    #[inline]
    fn is_in_place(&self) -> bool {
        !matches!(self, Self::ReadOnly(_))
    }
    #[inline]
    fn is_slim(&self) -> bool {
        matches!(self, Self::SlimState(_) | Self::SlimStateWithReply(_))
    }
}

struct EntryInfo {
    trampoline: EntryTrampoline,
    param_shapes: Vec<ValueShape>,
    param_shape_hashes: Vec<u64>,
    param_host_maps: Vec<Option<HostMapParam>>,
    param_vecs: Vec<Option<VecParamMeta>>,
    result_shape: Option<ValueShape>,
    capture_shapes: Vec<ValueShape>,
    capture_total_slots: usize,
    frame_bytes: usize,
    native_stack: stack::StackPlan,
    uses_binaries: bool,
    uses_vecs: bool,
    uses_maps: bool,
    uses_heap_cells: bool,
}

// Trampolines never escape their module. Request explicit cleanup even on a
// partial build.
pub(crate) struct CodeMemory(pub(crate) Option<JITModule>);

impl Drop for CodeMemory {
    fn drop(&mut self) {
        if let Some(module) = self.0.take() {
            // Every callable entry requires a live borrow of its owning code.
            unsafe { module.free_memory() }
        }
    }
}

/// Native code for a reachable group of functions.
pub(crate) struct CompiledProgram {
    scratch: slots::ScratchLayout,
    _module: CodeMemory,
    single_entry: Option<(String, EntryInfo)>,
    entries: HashMap<String, EntryInfo>,
    const_texts: Vec<String>,
    const_text_index: map::FastIndexSet<Box<str>>,
    const_text_len_mask: u64,
    const_bytes: Vec<std::sync::Arc<[u8]>>,
    #[allow(clippy::vec_box)]
    _dispatch_tables: Vec<Box<branches::DispatchTable>>,
    clone_plans: Vec<ClonePlan>,
    host_heap_ops: host_heap::Operations,
    host_calls: host_call::Calls,
    carrier_abi: bool,
}

fn scan_shape_pools(shape: &ValueShape, bin: &mut bool, vec: &mut bool, map: &mut bool, heap: &mut bool) {
    if !*heap && is_heap_carrier(shape) {
        *heap = true;
    }
    match shape {
        ValueShape::Binary => *bin = true,
        ValueShape::Array(e, len) if is_inline_array(e, *len) => {
            scan_shape_pools(e, bin, vec, map, heap);
        }
        ValueShape::Vector(e) | ValueShape::Array(e, _) | ValueShape::Slice(e) => {
            *vec = true;
            scan_shape_pools(e, bin, vec, map, heap);
        }
        ValueShape::Map(_) => {
            *map = true;
            if let Ok((k, v)) = shape.map_parts() {
                scan_shape_pools(k, bin, vec, map, heap);
                scan_shape_pools(v, bin, vec, map, heap);
            }
        }
        ValueShape::Struct { fields, .. } => {
            for (_, f) in fields {
                scan_shape_pools(f, bin, vec, map, heap);
            }
        }
        ValueShape::Option(inner) => scan_shape_pools(inner, bin, vec, map, heap),
        ValueShape::Result(ok, err) => {
            scan_shape_pools(ok, bin, vec, map, heap);
            scan_shape_pools(err, bin, vec, map, heap);
        }
        ValueShape::Enum { variants, .. } => {
            for (_, p) in variants {
                if let Some(ps) = p {
                    if is_enum_cold_payload_in(variants, ps) {
                        *vec = true;
                    }
                    scan_shape_pools(ps, bin, vec, map, heap);
                }
            }
        }
        _ => {}
    }
}

// Safety: After `finalize_definitions()`, the executable pages in `JITModule`
// are immutable and read-only; each call uses its own stack-allocated `JitContext`.
unsafe impl Send for CompiledProgram {}
unsafe impl Sync for CompiledProgram {}

/// Each published entry shares the module and its constant/clone tables with
/// its callees. Only a cold cache miss takes the compiler lock.
pub(crate) struct EntryCache {
    entries: Vec<OnceLock<Result<Arc<CompiledProgram>, CompileFailure>>>,
    compiler: Mutex<()>,
    allow_resumable_bridge: bool,
}

#[derive(Debug, Clone)]
pub(crate) enum CompileFailure {
    NeedsResumable,
    Invalid(String),
}

impl From<String> for CompileFailure {
    fn from(message: String) -> Self { Self::Invalid(message) }
}

impl EntryCache {
    pub(crate) fn new(count: usize) -> Self {
        Self::new_with_bridge(count, false)
    }

    pub(crate) fn new_with_bridge(count: usize, allow_resumable_bridge: bool) -> Self {
        Self {
            entries: (0..count).map(|_| OnceLock::new()).collect(),
            compiler: Mutex::new(()),
            allow_resumable_bridge,
        }
    }

    pub(crate) fn is_compiled(&self) -> bool {
        self.entries.iter().any(|slot| slot.get().is_some_and(Result::is_ok))
    }

    pub(crate) fn require<'a>(
        &self, entry: &str, lookup: impl Fn(&str) -> Option<(usize, &'a Function)>,
    ) -> Result<&CompiledProgram, CompileFailure> {
        let (id, root) = lookup(entry).ok_or_else(|| format!("unknown JIT entry {entry}"))?;
        let slot = &self.entries[id];
        if let Some(cached) = slot.get() { return cached.as_deref().map_err(Clone::clone); }
        let _guard = self.compiler.lock().unwrap_or_else(|e| e.into_inner());
        if slot.get().is_none() {
            match CompiledProgram::compile_with_bridge(
                root,
                |name| lookup(name).map(|(_, f)| f),
                self.allow_resumable_bridge,
            ) {
                Ok(compiled) if compiled.supports(entry) => {
                    let program = Arc::new(compiled);
                    if let Some((name, _)) = &program.single_entry {
                        let (callee, _) = lookup(name).expect("compiled function in verified program");
                        let _ = self.entries[callee].set(Ok(Arc::clone(&program)));
                    } else {
                        for name in program.entries.keys() {
                            let (callee, _) = lookup(name).expect("compiled function in verified program");
                            let _ = self.entries[callee].set(Ok(Arc::clone(&program)));
                        }
                    }
                }
                Ok(_) => { let _ = slot.set(Err(CompileFailure::Invalid(format!("missing compiled trampoline for {entry}")))); }
                Err(reason) => { let _ = slot.set(Err(reason)); }
            }
        }
        slot.get().expect("initialized under compiler lock").as_deref().map_err(Clone::clone)
    }

    pub(crate) fn require_arc<'a>(
        &self, entry: &str, lookup: impl Fn(&str) -> Option<(usize, &'a Function)>,
    ) -> Result<Arc<CompiledProgram>, CompileFailure> {
        let _ = self.require(entry, &lookup)?;
        let (id, _) = lookup(entry).ok_or_else(|| format!("unknown JIT entry {entry}"))?;
        self.entries[id].get().expect("initialized").clone()
    }
}

fn can_bridge_signature(func: &Function) -> bool {
    func.captures.is_empty()
        && func.signature.parameters.iter().all(|s| ShapeLayout::of(s).is_some())
        && func.signature.result.as_ref().is_none_or(|s| ShapeLayout::of(s).is_some())
}

pub(super) fn create_jit_module() -> Result<CodeMemory, String> {
        static HOST_ISA: std::sync::OnceLock<Result<Arc<dyn cranelift_codegen::isa::TargetIsa>, String>> = std::sync::OnceLock::new();
        let isa = HOST_ISA
            .get_or_init(|| {
                let mut flag_builder = settings::builder();
                let opt_level = match std::env::var("CEL_JIT_OPT_LEVEL").as_deref() {
                    Ok("none") => "none",
                    Ok("speed_and_size") => "speed_and_size",
                    _ => "speed",
                };
                flag_builder
                    .set("opt_level", opt_level)
                    .map_err(|e| format!("cranelift flag error: {e}"))?;
                flag_builder
                    .set("use_colocated_libcalls", "false")
                    .map_err(|e| format!("cranelift flag error: {e}"))?;
                flag_builder
                    .set("is_pic", "true")
                    .map_err(|e| format!("cranelift flag error: {e}"))?;
                if fuel_register::ENABLED {
                    flag_builder.enable("enable_pinned_reg").map_err(|e| e.to_string())?;
                }
                let isa_builder = cranelift_native::builder()
                    .map_err(|e| format!("cranelift host ISA error: {e}"))?;
                isa_builder
                    .finish(settings::Flags::new(flag_builder))
                    .map_err(|e| format!("cranelift ISA finish error: {e}"))
            })
            .clone()?;

        let mut builder = JITBuilder::with_isa(isa, cranelift_module::default_libcall_names());
        builder.symbol_lookup_fn(Box::new(|name: &str| -> Option<*const u8> {
            match name {
                "cel_jit_safepoint" => Some(jit_safepoint as *const u8),
                "cel_jit_proc_push_ckpt" => Some(proc_stackless::jit_proc_push_ckpt as *const u8),
                "cel_jit_grow_stack" => Some(stack::grow as *const u8),
                "cel_jit_codec" => Some(codecs::jit_codec as *const u8),
                "cel_jit_value_codec" => Some(codecs::jit_value_codec as *const u8),
                "cel_jit_frem_f32" => Some(jit_frem_f32 as *const u8),
                "cel_jit_frem_f64" => Some(jit_frem_f64 as *const u8),
                "cel_jit_print" => Some(jit_print as *const u8),
                "cel_jit_wide_op" => Some(jit_wide_op as *const u8),
                "cel_jit_binary_new" => Some(binary::jit_binary_new as *const u8),
                "cel_jit_binary_clone" => Some(binary::jit_binary_clone as *const u8),
                "cel_jit_binary_push" => Some(binary::jit_binary_push as *const u8),
                "cel_jit_binary_push_wide" => Some(binary::jit_binary_push_wide as *const u8),
                "cel_jit_binary_push_float" => Some(binary::jit_binary_push_float as *const u8),
                "cel_jit_binary_push_pair" => Some(binary::jit_binary_push_pair as *const u8),
                "cel_jit_binary_from_u64" => Some(binary::jit_binary_from_u64 as *const u8),
                "cel_jit_binary_from_u64_concat" => Some(binary::jit_binary_from_u64_concat as *const u8),
                "cel_jit_binary_from_u64_scratch" => Some(binary::jit_binary_from_u64_scratch as *const u8),
                "cel_jit_binary_from_u64_concat_const" => Some(binary::jit_binary_from_u64_concat_const as *const u8),
                "cel_jit_binary_push_u64" => Some(binary::jit_binary_push_u64 as *const u8),
                "cel_jit_dispatch_lookup" => Some(branches::jit_dispatch_lookup as *const u8),
                "cel_jit_dispatch_lookup_params" => Some(branches::jit_dispatch_lookup_params as *const u8),
                "cel_jit_binary_concat" => Some(binary::jit_binary_concat as *const u8),
                "cel_jit_binary_eq" => Some(binary::jit_binary_eq as *const u8),
                "cel_jit_binary_slice" => Some(binary::jit_binary_slice as *const u8),
                "cel_jit_binary_slice_u64_moved" => Some(binary::jit_binary_slice_u64_moved as *const u8),
                "cel_jit_binary_pack_u64" => Some(binary::jit_binary_pack_u64 as *const u8),
                "cel_jit_binary_from_const" => Some(binary::jit_binary_from_const as *const u8),
                "cel_jit_binary_concat_const" => Some(binary::jit_binary_concat_const as *const u8),
                "cel_jit_binary_pack_u64_concat_const" => Some(binary::jit_binary_pack_u64_concat_const as *const u8),
                "cel_jit_fill_ephemeral_blob" => Some(binary::jit_fill_ephemeral_blob as *const u8),
                "cel_jit_binary_pack_u64_scratch" => Some(binary::jit_binary_pack_u64_scratch as *const u8),
                "cel_jit_vec_new" => Some(vec::jit_vec_new as *const u8),
                "cel_jit_vec_new_splat" => Some(vec::jit_vec_new_splat as *const u8),
                "cel_jit_vec_clone" => Some(vec::jit_vec_clone as *const u8),
                "cel_jit_vec_len" => Some(vec::jit_vec_len as *const u8),
                "cel_jit_vec_cap" => Some(vec::jit_vec_cap as *const u8),
                "cel_jit_vec_push1" => Some(vec::jit_vec_push1 as *const u8),
                "cel_jit_vec_push2" => Some(vec::jit_vec_push2 as *const u8),
                "cel_jit_vec_push_tmp" => Some(vec::jit_vec_push_tmp as *const u8),
                "cel_jit_vec_push_tmp_len" => Some(vec::jit_vec_push_tmp_len as *const u8),
                "cel_jit_vec_set1" => Some(vec::jit_vec_set1 as *const u8),
                "cel_jit_vec_set_tmp" => Some(vec::jit_vec_set_tmp as *const u8),
                "cel_jit_vec_insert1" => Some(vec::jit_vec_insert1 as *const u8),
                "cel_jit_vec_insert_tmp" => Some(vec::jit_vec_insert_tmp as *const u8),
                "cel_jit_vec_eq" => Some(vec::jit_vec_eq as *const u8),
                "cel_jit_json_eq" => Some(json_tape::jit_json_eq as *const u8),
                "cel_jit_vec_slice" => Some(vec::jit_vec_slice as *const u8),
                "cel_jit_slice_from_vec" => Some(vec::jit_slice_from_vec as *const u8),
                "cel_jit_slice_eq" => Some(vec::jit_slice_eq as *const u8),
                "cel_jit_vec_from" => Some(vec::jit_vec_from as *const u8),
                "cel_jit_vec_from_slice" => Some(vec::jit_vec_from_slice as *const u8),
                "cel_jit_vec_from_inline_tmp" => Some(vec::jit_vec_from_inline_tmp as *const u8),
                "cel_jit_vec_clear" => Some(vec::jit_vec_clear as *const u8),
                "cel_jit_vec_reserve" => Some(vec::jit_vec_reserve as *const u8),
                "cel_jit_vec_extend" => Some(vec::jit_vec_extend as *const u8),
                "cel_jit_vec_extend_slice" => Some(vec::jit_vec_extend_slice as *const u8),
                "cel_jit_vec_truncate" => Some(vec::jit_vec_truncate as *const u8),
                "cel_jit_vec_reverse" => Some(vec::jit_vec_reverse as *const u8),
                "cel_jit_vec_swap" => Some(vec::jit_vec_swap as *const u8),
                "cel_jit_vec_pop" => Some(vec::jit_vec_pop as *const u8),
                "cel_jit_vec_remove" => Some(vec::jit_vec_remove as *const u8),
                "cel_jit_map_new" => Some(map::jit_map_new as *const u8),
                "cel_jit_map_string_key" => Some(map::jit_map_string_key as *const u8),
                "cel_jit_map_key_to_text" => Some(map::jit_map_key_to_text as *const u8),
                "cel_jit_map_clone" => Some(map::jit_map_clone as *const u8),
                "cel_jit_map_len" => Some(map::jit_map_len as *const u8),
                "cel_jit_map_at" => Some(map::jit_map_at as *const u8),
                "cel_jit_map_put1" => Some(map::jit_map_put1 as *const u8),
                "cel_jit_map_get1" => Some(map::jit_map_get1 as *const u8),
                "cel_jit_map_get_text1" => Some(map::jit_map_get_text1 as *const u8),
                "cel_jit_map_get_text_tmp" => Some(map::jit_map_get_text_tmp as *const u8),
                "cel_jit_map_get_concat_text1" => Some(map::jit_map_get_concat_text1 as *const u8),
                "cel_jit_map_get_concat_text_tmp" => Some(map::jit_map_get_concat_text_tmp as *const u8),
                "cel_jit_map_remove1" => Some(map::jit_map_remove1 as *const u8),
                "cel_jit_map_remove_text1" => Some(map::jit_map_remove_text1 as *const u8),
                "cel_jit_map_remove_text_tmp" => Some(map::jit_map_remove_text_tmp as *const u8),
                "cel_jit_map_put_1x2" => Some(map::jit_map_put_1x2 as *const u8),
                "cel_jit_map_put_tmp" => Some(map::jit_map_put_tmp as *const u8),
                "cel_jit_map_get_tmp" => Some(map::jit_map_get_tmp as *const u8),
                "cel_jit_map_remove_tmp" => Some(map::jit_map_remove_tmp as *const u8),
                "cel_jit_map_eq" => Some(map::jit_map_eq as *const u8),
                "cel_jit_text_clone" => Some(text::jit_text_clone as *const u8),
                "cel_jit_text_len" => Some(text::jit_text_len as *const u8),
                "cel_jit_text_eq" => Some(text::jit_text_eq as *const u8),
                "cel_jit_text_concat" => Some(text::jit_text_concat as *const u8),
                "cel_jit_text_append_word" => Some(text::jit_text_append_word as *const u8),
                "cel_jit_text_reserve_loop" => Some(text::jit_text_reserve_loop as *const u8),
                "cel_jit_text_slice" => Some(text::jit_text_slice as *const u8),
                "cel_jit_text_splice" => Some(text::jit_text_splice as *const u8),
                "cel_jit_text_truncate" => Some(text::jit_text_truncate as *const u8),
                "cel_jit_text_query" => Some(text::jit_text_query as *const u8),
                "cel_jit_heap_pack" => Some(heap_cells::jit_heap_pack as *const u8),
                "cel_jit_heap_rewind" => Some(heap_cells::jit_heap_rewind as *const u8),
                "cel_jit_binary_mark" => Some(binary::jit_binary_mark as *const u8),
                "cel_jit_vec_map_mark" => Some(binary::jit_vec_map_mark as *const u8),
                "cel_jit_binary_rewind" => Some(binary::jit_binary_rewind as *const u8),
                "cel_jit_text_mark" => Some(text::jit_text_mark as *const u8),
                "cel_jit_text_rewind" => Some(text::jit_text_rewind as *const u8),
                "cel_jit_loop_arena_rewind" => Some(binary::jit_loop_arena_rewind as *const u8),
                "cel_jit_loop_arena_mark8" => Some(binary::jit_loop_arena_mark8 as *const u8),
                "cel_jit_loop_arena_rewind8" => Some(binary::jit_loop_arena_rewind8 as *const u8),
                "cel_jit_func_arena_rewind8" => Some(binary::jit_func_arena_rewind8 as *const u8),
                "cel_jit_vec_ensure_owned_inplace" => Some(vec::jit_vec_ensure_owned_inplace as *const u8),
                "cel_jit_host_heap" => Some(host_heap::jit_host_heap as *const u8),
                "cel_jit_host_call" => Some(host_call::invoke as *const u8),
                "cel_jit_pdict_get_bytes" => Some(host_call::jit_pdict_get_bytes as *const u8),
                "cel_jit_pdict_put_bytes" => Some(host_call::jit_pdict_put_bytes as *const u8),
                "cel_jit_pdict_erase_bytes" => Some(host_call::jit_pdict_erase_bytes as *const u8),
                "cel_jit_table_get_bytes" => Some(host_call::jit_table_get_bytes as *const u8),
                "cel_jit_table_put_bytes" => Some(host_call::jit_table_put_bytes as *const u8),
                "cel_jit_table_remove_bytes" => Some(host_call::jit_table_remove_bytes as *const u8),
                "cel_jit_ordered_first_bytes" => Some(host_call::jit_ordered_first_bytes as *const u8),
                "cel_jit_ordered_next_bytes" => Some(host_call::jit_ordered_next_bytes as *const u8),
                "cel_jit_ordered_walk_u64_bytes" => Some(host_call::jit_ordered_walk_u64_bytes as *const u8),
                "cel_jit_atomic_u64" => Some(host_call::jit_atomic_u64 as *const u8),
                "cel_jit_ets_insert_u64_4" => Some(host_call::jit_ets_insert_u64_4 as *const u8),
                "cel_jit_ets_lookup_element_u64" => Some(host_call::jit_ets_lookup_element_u64 as *const u8),
                "cel_jit_ets_update_counter_u64" => Some(host_call::jit_ets_update_counter_u64 as *const u8),
                "cel_jit_ets_update_element_u64" => Some(host_call::jit_ets_update_element_u64 as *const u8),
                "cel_jit_ets_member_u64" => Some(host_call::jit_ets_member_u64 as *const u8),
                "cel_jit_ets_delete_u64" => Some(host_call::jit_ets_delete_u64 as *const u8),
                "cel_jit_pterm_get_bytes" => Some(host_call::jit_pterm_get_bytes as *const u8),
                "cel_jit_pterm_get_len_bytes" => Some(host_call::jit_pterm_get_len_bytes as *const u8),
                "cel_jit_pterm_get_u64_bytes" => Some(host_call::jit_pterm_get_u64_bytes as *const u8),
                "cel_jit_term_box_fast" => Some(host_heap::jit_term_box_fast as *const u8),
                "cel_jit_term_unbox_fast" => Some(host_heap::jit_term_unbox_fast as *const u8),
                "cel_jit_pterm_put_bytes" => Some(host_call::jit_pterm_put_bytes as *const u8),
                "cel_jit_pterm_erase_bytes" => Some(host_call::jit_pterm_erase_bytes as *const u8),
                "cel_jit_atomic_array_u64" => Some(host_call::jit_atomic_array_u64 as *const u8),
                "cel_jit_pdict_get_u64_bytes" => Some(host_call::jit_pdict_get_u64_bytes as *const u8),
                "cel_jit_pdict_get_k8_u64" => Some(host_call::jit_pdict_get_k8_u64 as *const u8),
                "cel_jit_pdict_put_k8_v8_discard" => Some(host_call::jit_pdict_put_k8_v8_discard as *const u8),
                "cel_jit_pdict_erase_k8_discard" => Some(host_call::jit_pdict_erase_k8_discard as *const u8),
                "cel_jit_table_get_u64_bytes" => Some(host_call::jit_table_get_u64_bytes as *const u8),
                "cel_jit_table_get_len_bytes" => Some(host_call::jit_table_get_len_bytes as *const u8),
                "cel_jit_cache_get_bytes" => Some(host_call::jit_cache_get_bytes as *const u8),
                "cel_jit_cache_get_u64_bytes" => Some(host_call::jit_cache_get_u64_bytes as *const u8),
                "cel_jit_cache_put_bytes" => Some(host_call::jit_cache_put_bytes as *const u8),
                "cel_jit_cache_key_op_bytes" => Some(host_call::jit_cache_key_op_bytes as *const u8),
                "cel_jit_bag_kv_bytes" => Some(host_call::jit_bag_kv_bytes as *const u8),
                "cel_jit_zset_score_bytes" => Some(host_call::jit_zset_score_bytes as *const u8),
                "cel_jit_zset_member_bytes" => Some(host_call::jit_zset_member_bytes as *const u8),
                "cel_jit_cons_pack" => Some(heap_cells::jit_cons_pack as *const u8),
                "cel_jit_heap_unpack" => Some(heap_cells::jit_heap_unpack as *const u8),
                "cel_jit_deep_clone" => Some(jit_deep_clone as *const u8),
                "cel_jit_exc_raise" => Some(cel_jit_exc_raise as *const u8),
                "cel_jit_classify_fault" => Some(cel_jit_classify_fault as *const u8),
                "cel_jit_exc_saved_trace" => Some(cel_jit_exc_saved_trace as *const u8),
                "cel_jit_exc_trace" => Some(cel_jit_exc_trace as *const u8),
                "cel_jit_exc_restore_saved" => Some(cel_jit_exc_restore_saved as *const u8),
                _ => None,
            }
        }));
        Ok(CodeMemory(Some(JITModule::new(builder))))
}

impl CompiledProgram {
    #[cfg(test)]
    fn compile<'a>(root: &'a Function, lookup: impl Fn(&str) -> Option<&'a Function>) -> Result<Self, CompileFailure> {
        Self::compile_with_bridge(root, lookup, false)
    }

    fn compile_with_bridge<'a>(
        root: &'a Function,
        lookup: impl Fn(&str) -> Option<&'a Function>,
        allow_resumable_bridge: bool,
    ) -> Result<Self, CompileFailure> {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            Self::compile_with_bridge_inner(root, lookup, allow_resumable_bridge)
        })) {
            Ok(result) => result,
            Err(payload) => {
                let msg = payload
                    .downcast_ref::<&str>()
                    .copied()
                    .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                    .unwrap_or("unknown compiler panic");
                Err(CompileFailure::Invalid(format!(
                    "cranelift internal compiler error: {msg}"
                )))
            }
        }
    }

    fn compile_with_bridge_inner<'a>(
        root: &'a Function,
        lookup: impl Fn(&str) -> Option<&'a Function>,
        allow_resumable_bridge: bool,
    ) -> Result<Self, CompileFailure> {
        let mut by_name = HashMap::new();
        let mut edges: HashMap<&str, Vec<String>> = HashMap::new();
        let mut bridged_callees: std::collections::HashSet<&str> = std::collections::HashSet::new();
        let mut pending = vec![root];
        while let Some(func) = pending.pop() {
            let fname = func.name.as_str();
            if by_name.contains_key(fname) || bridged_callees.contains(fname) {
                continue;
            }
            let callees = match (fname == root.name.as_str() || func.captures.is_empty()).then(|| function_locally_eligible(func)).flatten() {
                Some(callees) => callees,
                None => {
                    if allow_resumable_bridge && fname != root.name.as_str() && can_bridge_signature(func) {
                        if crate::jit_fuel::diag_enabled() {
                            eprintln!(
                                "[cel-jit-diag] native-stack bridged root={} fn={}: {}",
                                root.name,
                                func.name,
                                explain_ineligible(func)
                            );
                        }
                        bridged_callees.insert(fname);
                        continue;
                    }
                    if crate::jit_fuel::diag_enabled() {
                        eprintln!(
                            "[cel-jit-diag] native-stack skipped root={} fn={}: {}",
                            root.name,
                            func.name,
                            explain_ineligible(func)
                        );
                    }
                    return Err(CompileFailure::NeedsResumable);
                }
            };
            by_name.insert(fname, func);
            for name in &callees {
                pending.push(lookup(name).ok_or_else(|| format!("missing callee {name}"))?);
            }
            edges.insert(fname, callees);
        }
        let mut reaches_bridge: std::collections::HashSet<&str> = std::collections::HashSet::new();
        if !bridged_callees.is_empty() {
            let mut changed = true;
            while changed {
                changed = false;
                for (&fname, callees) in &edges {
                    if !reaches_bridge.contains(fname)
                        && callees.iter().any(|c| {
                            bridged_callees.contains(c.as_str())
                                || reaches_bridge.contains(c.as_str())
                        })
                    {
                        reaches_bridge.insert(fname);
                        changed = true;
                    }
                }
            }
            for callees in edges.values_mut() {
                callees.retain(|name| !bridged_callees.contains(name.as_str()));
            }
        }

        let mut memory = create_jit_module()?;
        let module = memory.0.as_mut().unwrap();

        let ptr_ty = module.target_config().pointer_type();
        let mut helpers = lower::RuntimeHelperIds::new(ptr_ty);
        let mut fn_ctx = cranelift_frontend::FunctionBuilderContext::new();

        // Simplify multi-block CFGs (jump-threading boolean Phi chains, binary const-index CSE)
        // before Cranelift lowering so inlining and bounds-check elision see tight dominator chains.
        let mut simplified_storage: HashMap<&str, Function> = HashMap::new();
        let mut guarded_safe_map: HashMap<&str, std::collections::HashSet<celc_mir::nested::Reg>> = HashMap::new();
        let any_has_clone = by_name.values().any(|orig| {
            orig.blocks.iter().any(|b| {
                b.operations.iter().any(|op| {
                    matches!(
                        op,
                        celc_mir::nested::Op::Clone { .. }
                            | celc_mir::nested::Op::VecClone { .. }
                            | celc_mir::nested::Op::TextClone { .. }
                    )
                })
            })
        });
        let mut all_working: Vec<(&str, Function, bool)> = Vec::new();
        for (&fname, &orig) in &by_name {
            if orig.blocks.len() >= 3 || any_has_clone {
                let mut cloned = orig.clone();
                let changed = if orig.blocks.len() >= 3 {
                    celc_mir::simplify_cfg::simplify_acyclic_for_jit(&mut cloned)
                } else {
                    false
                };
                all_working.push((fname, cloned, changed));
            }
        }
        if any_has_clone && !all_working.is_empty() {
            let mut fn_vec: Vec<Function> = all_working.iter().map(|(_, f, _)| f.clone()).collect();
            if celc_mir::clone_elision::elide_readonly_borrow_clones(&mut fn_vec).total() > 0 {
                for ((_, dst, ch), src) in all_working.iter_mut().zip(fn_vec) {
                    *dst = src;
                    *ch = true;
                }
            }
        }
        for (fname, mut cloned, mut changed) in all_working {
            if cloned.blocks.len() >= 8 {
                for _ in 0..4 {
                    if !celc_mir::simplify_cfg::fuse_vec_producer_consumer_for_jit(
                        &mut cloned,
                        &|callee| {
                            callee != fname
                                && by_name
                                    .get(callee)
                                    .is_some_and(|f| lower::inline_scalar_leaf(f) || lower::is_pure_copy_leaf(f))
                        },
                    ) {
                        break;
                    }
                    changed = true;
                }
            }
            let guarded = branches::version_u64_overflow_guarded_loops(&mut cloned, &by_name);
            if !guarded.is_empty() {
                changed = true;
                guarded_safe_map.insert(fname, guarded);
            }
            if changed {
                simplified_storage.insert(fname, cloned);
            }
        }
        let by_name: HashMap<&str, &Function> = by_name
            .into_iter()
            .map(|(k, v)| (k, simplified_storage.get(k).unwrap_or(v)))
            .collect();

        // Sort eligible function names for deterministic compilation.
        let mut names: Vec<&str> = by_name.keys().copied().collect();
        names.sort_unstable();

        // 1. Declare all internal functions first (for recursion & mutual recursion).
        let mut internal_ids: HashMap<String, FuncId> = HashMap::with_capacity(names.len());
        for &name in &names {
            let func = by_name[name];
            let sig = lower::internal_signature(module, func)?;
            let id = module
                .declare_function(&format!("__cel_jit_fn_{name}"), Linkage::Local, &sig)
                .map_err(|e| format!("declare {name}: {e}"))?;
            internal_ids.insert(name.to_string(), id);
        }

        // 2. Define internal functions and C-ABI entry trampolines.
        let mut trampoline_ids: Vec<(String, FuncId, &Function)> = Vec::with_capacity(names.len());
        let mut ctx = module.make_context();
        let mut const_texts = Vec::new();
        let mut const_bytes = Vec::new();
        let mut dispatch_tables = Vec::new();
        let mut clone_shapes: Vec<ValueShape> = Vec::new();
        let carrier_abi = has_carrier_abi(root);
        let mut host_escaping_carriers: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        if !carrier_abi {
            for function in by_name.values() {
                for block in &function.blocks {
                    for op in &block.operations {
                        match op {
                            Op::Call { dest, name, args }
                                if host_call::recognizes(name)
                                    || bridged_callees.contains(name.as_str()) =>
                            {
                                for arg in args {
                                    collect_carrier_shapes(
                                        &function.kinds[arg.0],
                                        &mut host_escaping_carriers,
                                    );
                                }
                                collect_carrier_shapes(
                                    &function.kinds[dest.0],
                                    &mut host_escaping_carriers,
                                );
                            }
                            Op::CallUnit { name, args }
                                if host_call::recognizes(name)
                                    || bridged_callees.contains(name.as_str()) =>
                            {
                                for arg in args {
                                    collect_carrier_shapes(
                                        &function.kinds[arg.0],
                                        &mut host_escaping_carriers,
                                    );
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            // Transitively close: if carrier `Heap<T>` / `Owned<T>` escapes to host, any carrier
            // mentioned inside payload `T` (revealed via `heap_codec::prepared(name).shape()`) also escapes!
            if !host_escaping_carriers.is_empty() {
                let mut payloads: Vec<(bool, ValueShape)> = Vec::new();
                for function in by_name.values() {
                    for block in &function.blocks {
                        for op in &block.operations {
                            if let Op::Call { name, .. } = op {
                                if let Some(hk) = heap_cells::classify_heap_intrinsic(name) {
                                    if let Some(p_shape) = intrinsic_payload_shape(name) {
                                        let is_owned = matches!(
                                            hk,
                                            heap_cells::HeapIntrinsic::OwnedPack
                                                | heap_cells::HeapIntrinsic::OwnedUnpack
                                        );
                                        payloads.push((is_owned, p_shape));
                                    }
                                }
                            }
                        }
                    }
                }
                loop {
                    let before = host_escaping_carriers.len();
                    for (is_owned, p_shape) in &payloads {
                        // A Heap<T> struct has struct name `std::mem::Heap<...>` / `Heap<...>` while its
                        // payload `T` may itself contain carriers or be matched by `p_shape`.
                        // Check if any carrier in `host_escaping_carriers` wraps `p_shape` by checking
                        // any function creating `Record` of a carrier struct around this intrinsic, OR
                        // conservatively check if `shape_mentions_any_carrier(p_shape)` or carrier struct
                        // in the same function is in `host_escaping_carriers`.
                        let _ = is_owned;
                        if shape_mentions_any_carrier(p_shape, &host_escaping_carriers) {
                            collect_carrier_shapes(p_shape, &mut host_escaping_carriers);
                        }
                    }
                    for function in by_name.values() {
                        let fn_mentions_escaping = function
                            .kinds
                            .iter()
                            .any(|k| shape_mentions_any_carrier(k, &host_escaping_carriers));
                        if fn_mentions_escaping {
                            for k in &function.kinds {
                                collect_carrier_shapes(k, &mut host_escaping_carriers);
                            }
                        }
                    }
                    if host_escaping_carriers.len() == before {
                        break;
                    }
                }
            }
        }
        let use_host_cells = carrier_abi || !host_escaping_carriers.is_empty();
        let mut frame_sizes = HashMap::new();
        let mut fn_host_call_ranges: HashMap<&str, std::ops::Range<usize>> = HashMap::with_capacity(names.len());
        let mut host_calls = host_call::Calls::default();
        let mut host_heap_ops = host_heap::Operations::default();
        for &name in &names {
            let func = by_name[name];
            let id = internal_ids[name];
            let hc_start = host_calls.len();
            let needs_trampoline = name == root.name.as_str()
                || edges.get(name).is_some_and(|e| !e.is_empty());
            let tramp_id = if needs_trampoline {
                Some(lower::compile_trampoline(module, &mut ctx, func, id)?)
            } else {
                None
            };
            let frame_bytes = lower::compile_function(
                module,
                &mut ctx,
                func,
                id,
                tramp_id,
                &internal_ids,
                &by_name,
                &bridged_callees,
                &reaches_bridge,
                &mut helpers,
                &mut fn_ctx,
                &mut const_texts,
                &mut const_bytes,
                &mut dispatch_tables,
                &mut clone_shapes,
                use_host_cells.then_some(&mut host_heap_ops),
                (!carrier_abi).then_some(&host_escaping_carriers),
                &mut host_calls,
                guarded_safe_map.get(name),
            )?;
            fn_host_call_ranges.insert(name, hc_start..host_calls.len());
            frame_sizes.insert(name, frame_bytes);
            // Both ABIs use one slot per carrier, but only the host ABI retains
            // VM values. Publish each entry from its matching specialization.
            if let Some(tramp_id) = tramp_id {
                if has_carrier_abi(func) == carrier_abi {
                    trampoline_ids.push((name.to_string(), tramp_id, func));
                }
            }
        }

        if use_host_cells {
            host_call::bind_uct_term_shapes(&mut host_calls, &mut host_heap_ops);
        }

        module
            .finalize_definitions()
            .map_err(|e| format!("finalize cranelift module: {e}"))?;

        let mut stack_plans = stack::StackPlan::for_entries(&edges, &frame_sizes);
        // Derive exact per-function pool usage from MIR shapes + actual lowered host_calls.
        let mut fn_pools: HashMap<&str, (bool, bool, bool, bool)> = HashMap::with_capacity(by_name.len());
        for (&fname, &f) in &by_name {
            let (mut b, mut v, mut m, mut h) = (false, false, false, carrier_abi);
            for s in &f.kinds {
                scan_shape_pools(s, &mut b, &mut v, &mut m, &mut h);
            }
            for s in &f.signature.parameters {
                scan_shape_pools(s, &mut b, &mut v, &mut m, &mut h);
            }
            if let Some(s) = &f.signature.result {
                scan_shape_pools(s, &mut b, &mut v, &mut m, &mut h);
            }
            if let Some(range) = fn_host_call_ranges.get(fname) {
                for call in &host_calls[range.clone()] {
                    host_call::scan_call_pools(call, &mut b, &mut v, &mut m, &mut h);
                }
            }
            fn_pools.insert(fname, (b, v, m, h));
        }
        let mut entries = HashMap::with_capacity(trampoline_ids.len());
        for (name, tramp_id, func) in trampoline_ids {
            let code_ptr = module.get_finalized_function(tramp_id);
            let trampoline: EntryTrampoline = unsafe { std::mem::transmute(code_ptr) };
            let frame_bytes = logical_frame_bytes(func);
            // Compute transitive pool usage across all functions reachable from this entry.
            let (mut e_bin, mut e_vec, mut e_map, mut e_heap) = (false, false, false, carrier_abi);
            let mut visited = std::collections::HashSet::new();
            let mut stack_dfs = vec![name.as_str()];
            while let Some(cur) = stack_dfs.pop() {
                if !visited.insert(cur) { continue; }
                if let Some(&(b, v, m, h)) = fn_pools.get(cur) {
                    e_bin |= b;
                    e_vec |= v;
                    e_map |= m;
                    e_heap |= h;
                }
                if let Some(callees) = edges.get(cur) {
                    for callee in callees {
                        if !visited.contains(callee.as_str()) {
                            stack_dfs.push(callee.as_str());
                        }
                    }
                }
            }
            entries.insert(
                name,
                EntryInfo {
                    uses_binaries: e_bin,
                    uses_vecs: e_vec,
                    uses_maps: e_map,
                    uses_heap_cells: e_heap,
                    trampoline,
                    param_host_maps: func.signature.parameters.iter().map(|shape| {
                        if let ValueShape::Map(_) = shape {
                            let (k_shape, v_shape) = shape.map_parts().ok()?;
                            let key_slots = slot_count(k_shape)?;
                            let val_slots = slot_count(v_shape)?;
                            if key_slots == 1 {
                                let max_len = shape.sequence_capacity().unwrap_or_else(|_| celc_mir::sum_layout::max_container_items());
                                let val_clone_plan = if needs_deep_clone(v_shape) {
                                    ClonePlan::new(v_shape).map(Arc::new)
                                } else {
                                    None
                                };
                                return Some(HostMapParam {
                                    shapes: std::sync::Arc::new((k_shape.clone(), v_shape.clone())),
                                    key_slots,
                                    val_slots,
                                    max_len,
                                    val_clone_plan,
                                });
                            }
                        }
                        None
                    }).collect(),
                    param_vecs: func.signature.parameters.iter().map(|shape| {
                        if let ValueShape::Vector(elem) = shape {
                            let elem_slots = slot_count(elem)?;
                            let packed = packed_stride_info(elem);
                            let max_len = shape.sequence_capacity_verified().ok();
                            let clone_plan = if needs_deep_clone(elem) {
                                ClonePlan::new(elem).map(Arc::new)
                            } else {
                                None
                            };
                            return Some(VecParamMeta { elem_slots, packed, max_len, clone_plan });
                        }
                        None
                    }).collect(),
                    param_shape_hashes: func.signature.parameters.iter().map(flat_msg::shape_fingerprint).collect(),
                    param_shapes: func.signature.parameters.clone(),
                    result_shape: func.signature.result.clone(),
                    capture_total_slots: func
                        .captures
                        .iter()
                        .map(|c| slot_count(c).unwrap_or(0))
                        .sum(),
                    capture_shapes: func.captures.clone(),
                    frame_bytes,
                    native_stack: stack_plans.remove(func.name.as_str()).expect("compiled stack plan"),
                },
            );
        }


        let single_entry = if entries.len() == 1 {
            entries.drain().next()
        } else {
            None
        };
        Ok(Self {
            _module: memory,
            scratch: slots::ScratchLayout::for_functions(by_name.values().copied())?,
            carrier_abi,

            host_heap_ops,
            host_calls,
            single_entry,
            entries,
            const_text_index: const_texts.iter().map(|s| Box::<str>::from(s.as_str())).collect(),
            const_text_len_mask: const_texts.iter().fold(0u64, |acc, s| acc | (1u64 << s.len().min(63))),
            const_texts,
            const_bytes,
            _dispatch_tables: dispatch_tables,
            clone_plans: clone_shapes.iter().map(ClonePlan::new).collect::<Option<_>>().ok_or_else(|| "unsupported clone layout".to_owned())?,
        })
    }

    #[inline]
    fn get_entry(&self, entry: &str) -> Option<&EntryInfo> {
        if let Some((k, v)) = &self.single_entry {
            return (k == entry).then_some(v);
        }
        self.entries.get(entry)
    }

    pub(crate) fn supports(&self, entry: &str) -> bool {
        self.get_entry(entry).is_some()
    }

    #[cfg(test)]
    pub(crate) fn run(
        &self,
        entry: &str,
        parameters: &[Value],
        options: &Options,
        run_stackless: impl FnOnce() -> Outcome,
    ) -> Option<Outcome> {
        self.run_with_hosts(entry, parameters, options, None, None, true, None, run_stackless)
    }

    pub(crate) fn run_with_resumable_host(
        &self,
        entry: &str,
        parameters: &[Value],
        options: &Options,
        resumable_host: Option<&dyn ResumableCalleeHost>,
        run_stackless: impl FnOnce() -> Outcome,
    ) -> Option<Outcome> {
        self.run_with_hosts(entry, parameters, options, None, resumable_host, true, None, run_stackless)
    }

    pub(crate) fn run_with_host(
        &self,
        entry: &str,
        parameters: &[Value],
        options: &Options,
        table_point_host: Option<&dyn crate::owned_async::DirectSendHost>,
        charge_entry_copy: bool,
        quantum_limit: Option<u64>,
        run_stackless: impl FnOnce() -> Outcome,
    ) -> Option<Outcome> {
        self.run_with_hosts(entry, parameters, options, table_point_host, None, charge_entry_copy, quantum_limit, run_stackless)
    }

    pub(crate) fn run_with_host_split(
        &self,
        entry: &str,
        state: &[Value],
        args: &[Value],
        options: &Options,
        table_point_host: Option<&dyn crate::owned_async::DirectSendHost>,
        charge_entry_copy: bool,
        quantum_limit: Option<u64>,
        run_stackless: impl FnOnce() -> Outcome,
    ) -> Option<Outcome> {
        let Some(available_stack) = stacker::remaining_stack() else { return Some(run_stackless()) };
        self.run_with_hosts_inner(
            entry,
            EntryParams::ReadOnly(state),
            args,
            options,
            table_point_host,
            None,
            charge_entry_copy,
            quantum_limit,
            None,
            available_stack,
        )
    }

    #[allow(dead_code)]
    pub(crate) fn run_captured(
        &self,
        entry: &str,
        state: &mut [Value],
        args: &[Value],
        options: &Options,
        table_point_host: Option<&dyn crate::owned_async::DirectSendHost>,
        charge_entry_copy: bool,
        quantum_limit: Option<u64>,
        run_stackless: impl FnOnce() -> Outcome,
    ) -> Option<Outcome> {
        let Some(available_stack) = stacker::remaining_stack() else { return Some(run_stackless()) };
        let has_reply = self.get_entry(entry).is_some_and(|i| i.result_shape.is_some());
        let params = if has_reply {
            EntryParams::InPlaceStateWithReply(state)
        } else {
            EntryParams::InPlaceState(state)
        };
        self.run_with_hosts_inner(
            entry,
            params,
            args,
            options,
            table_point_host,
            None,
            charge_entry_copy,
            quantum_limit,
            None,
            available_stack,
        )
    }

    pub(crate) fn run_direct_state_update(
        &self,
        entry: &str,
        state: &mut [Value],
        args: &[Value],
        options: &Options,
        quantum_limit: Option<u64>,
    ) -> Option<Outcome> {
        let available_stack = stacker::remaining_stack()?;
        self.run_with_hosts_inner(
            entry,
            EntryParams::InPlaceState(state),
            args,
            options,
            None,
            None,
            false,
            quantum_limit,
            None,
            available_stack,
        )
    }

    pub(crate) fn run_direct_sync_reply(
        &self,
        entry: &str,
        state: &mut [Value],
        args: &[Value],
        options: &Options,
        table_point_host: Option<&dyn crate::owned_async::DirectSendHost>,
        quantum_limit: Option<u64>,
    ) -> Option<Outcome> {
        let available_stack = stacker::remaining_stack()?;
        self.run_with_hosts_inner(
            entry,
            EntryParams::InPlaceStateWithReply(state),
            args,
            options,
            table_point_host,
            None,
            false,
            quantum_limit,
            None,
            available_stack,
        )
    }

    pub(crate) fn run_direct_slim_state(
        &self,
        entry: &str,
        slim: &mut proc_stackless::NativeSlimState,
        args: &[Value],
        options: &Options,
        quantum_limit: Option<u64>,
    ) -> Option<Outcome> {
        let available_stack = stacker::remaining_stack()?;
        self.run_with_hosts_inner(
            entry,
            EntryParams::SlimState(slim),
            args,
            options,
            None,
            None,
            false,
            quantum_limit,
            None,
            available_stack,
        )
    }

    pub(crate) fn run_direct_slim_sync_reply(
        &self,
        entry: &str,
        slim: &mut proc_stackless::NativeSlimState,
        args: &[Value],
        options: &Options,
        table_point_host: Option<&dyn crate::owned_async::DirectSendHost>,
        quantum_limit: Option<u64>,
    ) -> Option<Outcome> {
        let available_stack = stacker::remaining_stack()?;
        self.run_with_hosts_inner(
            entry,
            EntryParams::SlimStateWithReply(slim),
            args,
            options,
            table_point_host,
            None,
            false,
            quantum_limit,
            None,
            available_stack,
        )
    }

    #[allow(clippy::type_complexity)]
    pub(crate) fn run_direct_flat_batch(
        &self,
        entry: &str,
        state: &mut [Value],
        first: Box<flat_msg::FlatJitPayload>,
        options: &Options,
        quantum_limit: Option<u64>,
        max_batch: u32,
        mut next_payload: impl FnMut() -> Option<Box<flat_msg::FlatJitPayload>>,
        mut recycle_payload: impl FnMut(Box<flat_msg::FlatJitPayload>),
    ) -> Result<(u32, Stats, Option<Box<flat_msg::FlatJitPayload>>), Box<flat_msg::FlatJitPayload>> {
        let Some(info) = self.get_entry(entry) else {
            return Err(first);
        };
        let state_len = state.len();
        let arg_count = first.desc.arg_hashes.len();
        if state_len + arg_count != info.param_shapes.len()
            || info.param_shape_hashes[state_len..] != first.desc.arg_hashes[..]
        {
            return Err(first);
        }
        let Some(result_shape @ ValueShape::Struct { fields: res_fields, .. }) = &info.result_shape else {
            return Err(first);
        };
        if is_heap_carrier(result_shape) || is_json_shape(result_shape) || res_fields.len() != state_len {
            return Err(first);
        }
        let Some(available_stack) = stacker::remaining_stack() else {
            return Err(first);
        };
        let effective_cancel_ptr = options
            .cancel
            .as_ref()
            .map_or(std::ptr::null(), |arc| arc.as_ref() as *const AtomicBool);
        if !effective_cancel_ptr.is_null() && unsafe { &*effective_cancel_ptr }.load(Ordering::Acquire) {
            return Err(first);
        }
        if let Some(deadline) = options.deadline {
            if Instant::now() >= deadline {
                return Err(first);
            }
        }
        if options.max_depth == 0 || info.frame_bytes > options.max_memory_bytes {
            return Err(first);
        }
        let words = self.scratch.words();
        let extra = if words > slots::INLINE_WORDS { words * size_of::<u64>() } else { 0 };
        if extra > options.max_memory_bytes - info.frame_bytes {
            return Err(first);
        }
        let mut inline = [0; slots::INLINE_WORDS];
        let mut overflow;
        let storage = if words <= inline.len() {
            &mut inline[..words]
        } else {
            overflow = Vec::new();
            if overflow.try_reserve_exact(words).is_err() {
                return Err(first);
            }
            overflow.resize(words, 0);
            &mut overflow
        };
        let [arg_slots, ret_slots, vec_tmp, map_key_tmp] = self.scratch.split(storage);
        let q_limit = quantum_limit.unwrap_or(u64::MAX);
        let initial_slice = q_limit.min(FUEL_SLICE as u64) as i64;
        let (init_binaries, init_binary_headers, init_binary_caps) = if info.uses_binaries {
            binary::take_pooled_buffers()
        } else {
            (binary::BinaryPool::new(), Vec::new(), Vec::new())
        };
        let (pooled_vecs, pooled_vec_hdrs, pooled_spare_vec) = if info.uses_vecs {
            vec::take_pooled_vecs()
        } else {
            (Vec::new(), Vec::new(), None)
        };
        let (pooled_maps, pooled_map_hdrs, pooled_multi_map) = if info.uses_maps {
            map::take_pooled_maps()
        } else {
            (Vec::new(), Vec::new(), None)
        };
        let init_vec_hdrs_ptr = pooled_vec_hdrs.as_ptr();
        let init_map_hdrs_ptr = if pooled_map_hdrs.capacity() > 0 {
            pooled_map_hdrs.as_ptr()
        } else {
            std::ptr::null()
        };
        let init_binary_headers_ptr = if init_binary_headers.capacity() > 0 {
            init_binary_headers.as_ptr()
        } else {
            std::ptr::null()
        };
        let init_binary_caps_ptr = if init_binary_caps.capacity() > 0 {
            init_binary_caps.as_ptr()
        } else {
            std::ptr::null()
        };
        let mut init_heap_cells = if info.uses_heap_cells {
            heap_cells::Cells::new()
        } else {
            heap_cells::Cells::empty()
        };
        let init_heap_cap = init_heap_cells
            .inline_data
            .capacity()
            .min(init_heap_cells.meta.capacity()) as u64;
        let init_heap_inline_ptr = if init_heap_cap > 0 {
            init_heap_cells.inline_data.as_mut_ptr()
        } else {
            std::ptr::null_mut()
        };
        let init_heap_meta_ptr = if init_heap_cap > 0 {
            init_heap_cells.meta.as_mut_ptr()
        } else {
            std::ptr::null_mut()
        };
        let init_mem_room = (options.max_memory_bytes.saturating_sub(65536) / 33) as u64;
        let init_heap_pure_cap = init_heap_cap.min(init_mem_room);
        let (init_cons_ptr, init_cons_cap_bytes) = if init_heap_cells.cons_data.capacity() > 0 {
            init_heap_cells.cons_data.push([0, 0]);
            let phys_bytes = (init_heap_cells.cons_data.capacity() as u64) << 4;
            let cons_mem_room = (options.max_memory_bytes.saturating_sub(65536) as u64) & !15u64;
            (
                init_heap_cells.cons_data.as_mut_ptr(),
                phys_bytes.min(16u64.saturating_add(cons_mem_room)),
            )
        } else {
            (
                &heap_cells::EMPTY_CONS_SENTINEL as *const [u64; 2] as *mut [u64; 2],
                16u64,
            )
        };
        let mut ctx = JitContext {
            slice_fuel: initial_slice,
            stack_floor: 0,
            stack_plan: &info.native_stack,
            max_depth: options.max_depth as u64,
            peak_depth: options.max_depth as u64,
            fault: FAULT_NONE,
            _pad: 0,
            fuel_used: 0,
            quantum_limit: q_limit,
            slice_granted: initial_slice,
            cancel_ptr: effective_cancel_ptr,
            has_deadline: options.deadline.is_some(),
            deadline: options.deadline.unwrap_or_else(|| *DUMMY_DEADLINE.get_or_init(Instant::now)),
            arg_slots,
            ret_slots,
            wide_tmp: [0; 2],
            vec_tmp,
            map_key_tmp,
            binaries: init_binaries,
            binary_headers: init_binary_headers,
            binary_headers_ptr: init_binary_headers_ptr,
            binary_caps: init_binary_caps,
            binary_caps_ptr: init_binary_caps_ptr,
            pinned_binary_buffers: Vec::new(),
            vecs: pooled_vecs,
            vec_headers: pooled_vec_hdrs,
            vec_headers_ptr: init_vec_hdrs_ptr,
            maps: pooled_maps,
            map_scalar_headers: pooled_map_hdrs,
            map_scalar_headers_ptr: init_map_hdrs_ptr,
            recycled_multi_map: pooled_multi_map,
            recycled_vec: pooled_spare_vec,
            heap_cells: init_heap_cells,
            heap_inline_ptr: init_heap_inline_ptr,
            heap_meta_ptr: init_heap_meta_ptr,
            heap_cells_len: 0,
            heap_cells_cap: init_heap_cap,
            heap_pure_prefix: 0,
            heap_pure_cap: init_heap_pure_cap,
            heap_pure_base_len: 0,
            cons_cells_ptr: init_cons_ptr,
            cons_bytes_len: 16,
            cons_bytes_cap: init_cons_cap_bytes,
            cons_bytes_base: 16,
            scratch_vec_handle: u64::MAX,
            scratch_vec_slots: 0,
            scratch_vec_handle2: u64::MAX,
            scratch_vec_slots2: 0,
            heap_cell_words: ArenaVec::new_in(Arena),
            host_cells: Vec::new(),
            host_vm_cells: std::collections::HashMap::new(),
            term_nodes: ArenaVec::new_in(Arena),
            term_nodes_ptr: std::ptr::null(),
            term_nodes_len: 0,
            jsons: json_tape::JsonArena::new(),
            host_cells_ptr: std::ptr::null_mut(),
            host_cells_len: 0,
            host_cells_cap: 0,
            host_heap_ops: &self.host_heap_ops,
            host_calls: &self.host_calls,
            const_texts: &self.const_texts,
            const_bytes: &self.const_bytes,
            ephemeral_blob_bufs: [Vec::new(), Vec::new()],
            scratch_bin_handles: [u64::MAX, u64::MAX],
            clone_plans: &self.clone_plans,
            texts: text::TextArena::new(),
            borrowed_texts: [BorrowedText::EMPTY; 8],
            borrowed_texts_len: 0,
            allow_borrowed_entry_texts: false,
            text_fast_handle: u64::MAX,
            text_fast_ptr: std::ptr::null_mut(),
            text_fast_len: 0,
            text_fast_cap: 0,
            map_strings: map::FastIndexSet::default(),
            string_key_cache: [None; map::KEY_CACHE_SIZE],
            text_map_ords: arena::ArenaVec::new_in(arena::Arena),
            last_text_clone: (u32::MAX, u32::MAX),
            output: Vec::new(),
            max_output_bytes: options.max_output_bytes,
            heap_bytes: extra + info.frame_bytes,
            max_memory_bytes: options.max_memory_bytes,
            codec_error: None,
            peak_heap_bytes: 0,
            scalar_next_depth: 0,
            scalar_peak_bytes: 0,
            table_point_host: None,
            cached_table: None,
            cached_table_id: 0,
            table_slot_cell: None,
            pdict_cell: None,
            pdict_fast_ptr: std::ptr::null_mut(),
            pdict_slots_ptr: std::ptr::null_mut(),
            pdict_mask: 0,
            table_registry: None,
            atomic_cache_ptr: &EMPTY_ATOMIC_SLOT,
            atomic_cache_mask: 0,
            atomic_cache_slots: Vec::new(),
            atomic_cache_pins: Vec::new(),
            atomic_cache_populated: 0,
            last_atomic_miss_id: 0,
            call_rem_depth: options.max_depth as u64,
            used_resumable_bridge: false,
            cancel: options.cancel.as_ref(),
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
            io_invocation: 0,
            io_ordinal: 0,
            io_version: 0,
            io_release: [0u8; 32],
            io_read_bin_slots: [None; 4],
            proc_ckpt_ptr: std::ptr::null_mut(),
            proc_ckpt_frames: std::ptr::null_mut(),
            proc_resume_site: 0,
            proc_ckpt_len: 0,
            stackless_proc_mode: false,
            proc_allow_yield: false,
            proc_hibernate_gc: false,
            string_key_cache_dirty: false,
            io_read_slots_dirty: false,
            vecs_len_dirty: false,
            bins_len_dirty: false,
            has_pending_host_maps: false,
            const_text_arcs: std::ptr::null(),
            const_static_strs: std::ptr::null(),
            const_text_index: &self.const_text_index,
            const_text_len_mask: self.const_text_len_mask,
            const_pool_id: 0,
            captured_slots: Vec::new(),
            captured_slots_ptr: std::ptr::null_mut(),
            recycled_single_bin0: None,
            exc_class: 0,
            exc_reason_atom: 0,
            exc_trace: String::new(),
            first_writable_bin: usize::MAX,
        };
        let mut encoded = StackSlotBuf::new();
        for (shape, val) in info.param_shapes[..state_len].iter().zip(state.iter()) {
            if encode_entry_value(&mut ctx, shape, val, &mut encoded).is_none() {
                return Err(first);
            }
        }
        let state_slots = encoded.len();
        if state_slots > ctx.arg_slots.len() {
            return Err(first);
        }
        ctx.arg_slots[..state_slots].copy_from_slice(&encoded);
        let base_heap_bytes = ctx.heap_bytes;
        let base_vecs_len = ctx.vecs.len();
        let base_maps_len = ctx.maps.len();
        let can_batch = max_batch > 1
            && !matches!(first.kind, flat_msg::FlatKind::Envelope)
            && !info.uses_heap_cells
            && !info.uses_binaries
            && info.param_shapes[..state_len]
                .iter()
                .zip(res_fields.iter())
                .all(|(p, (_, r))| p == r && flat_msg::is_pure_scalar_shape(p));

        let mut processed = 0u32;
        let mut current = first;
        let mut leftover: Option<Box<flat_msg::FlatJitPayload>> = None;
        let mut deferred_recycle: Option<Box<flat_msg::FlatJitPayload>> = None;

        loop {
            let tlen = current.texts_len as usize;
            for i in 0..tlen {
                let s = current.texts[i].as_str();
                ctx.borrowed_texts[i] = BorrowedText { ptr: s.as_ptr(), len: s.len() };
            }
            ctx.borrowed_texts_len = tlen;
            ctx.heap_bytes = base_heap_bytes;

            let pwords = current.words_slice();
            let load_ok = match current.kind {
                flat_msg::FlatKind::Envelope => {
                    if let Some(env) = current.envelope.as_ref() {
                        env.unpack_args_into_ctx(&mut ctx, &current.desc.arg_shapes, state_slots)
                    } else {
                        false
                    }
                }
                flat_msg::FlatKind::Slots => {
                    if state_slots + pwords.len() <= ctx.arg_slots.len() {
                        ctx.arg_slots[state_slots..state_slots + pwords.len()].copy_from_slice(pwords);
                        true
                    } else {
                        false
                    }
                }
                flat_msg::FlatKind::Vec { elem_slots, len, capacity } => {
                    if let Some(vm) = info.param_vecs.get(state_len).and_then(Option::as_ref) {
                        if vm.elem_slots == elem_slots as usize && state_slots < ctx.arg_slots.len() {
                            let max_len = vm.max_len.unwrap_or_else(|| (len as usize).max(1));
                            let logical_cap = (capacity as usize).max(len as usize);
                            if let Some((stride, signed)) = vm.packed {
                                ctx.vecs.truncate(base_vecs_len);
                                ctx.vec_headers.truncate(base_vecs_len);
                                if let Some(storage) = vec::alloc_packed_from_words(&mut ctx, pwords, stride, signed) {
                                    let id = vec::push_vec(
                                        &mut ctx,
                                        vec::JitVec {
                                            elem_slots: 1,
                                            elem_shape_id: u32::MAX,
                                            max_len,
                                            capacity: logical_cap,
                                            data: storage,
                                        },
                                    );
                                    ctx.arg_slots[state_slots] = id;
                                    true
                                } else {
                                    false
                                }
                            } else if base_vecs_len == 0
                                && ctx.vecs.len() == 1
                                && ctx.vecs[0].elem_slots == vm.elem_slots
                                && !ctx.vecs[0].data.is_shared()
                                && !ctx.vecs[0].data.is_packed()
                            {
                                let elem_shape_id = if let Some(plan) = &vm.clone_plan {
                                    register_prebuilt_runtime_clone_plan(&mut ctx, plan)
                                } else {
                                    u32::MAX
                                };
                                let v = &mut ctx.vecs[0];
                                let need_bytes = pwords.len().max(v.data.owned_capacity()).saturating_mul(8);
                                if ctx.heap_bytes.saturating_add(need_bytes) <= ctx.max_memory_bytes {
                                    ctx.heap_bytes = ctx.heap_bytes.saturating_add(need_bytes);
                                    if let Some(buf) = v.data.as_owned_mut() {
                                        buf.clear();
                                        buf.extend_from_slice(pwords);
                                    }
                                    v.elem_shape_id = elem_shape_id;
                                    v.max_len = max_len;
                                    v.capacity = logical_cap;
                                    vec::sync_vec_header(&mut ctx, 0);
                                    ctx.arg_slots[state_slots] = 0;
                                    true
                                } else {
                                    false
                                }
                            } else {
                                ctx.vecs.truncate(base_vecs_len);
                                ctx.vec_headers.truncate(base_vecs_len);
                                if let Some(mut data) = vec::try_alloc_words(&mut ctx, pwords.len()) {
                                    data.extend_from_slice(pwords);
                                    let elem_shape_id = if let Some(plan) = &vm.clone_plan {
                                        register_prebuilt_runtime_clone_plan(&mut ctx, plan)
                                    } else {
                                        u32::MAX
                                    };
                                    let id = vec::push_vec(
                                        &mut ctx,
                                        vec::JitVec {
                                            elem_slots: vm.elem_slots,
                                            elem_shape_id,
                                            max_len,
                                            capacity: logical_cap,
                                            data: vec::VecStorage::Owned(data),
                                        },
                                    );
                                    ctx.arg_slots[state_slots] = id;
                                    true
                                } else {
                                    false
                                }
                            }
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                }
                flat_msg::FlatKind::Map { val_slots, len } => {
                    if let Some(hm) = info.param_host_maps.get(state_len).and_then(Option::as_ref) {
                        if hm.val_slots == val_slots as usize && hm.key_slots == 1 && state_slots < ctx.arg_slots.len() {
                            let vs = val_slots as usize;
                            let stride = 1 + vs;
                            let owned_words = 2usize.saturating_add(vs);
                            let use_flat1x2 = vs == 2 && (len as usize) <= 8;
                            let val_shape_id_for_map = if let Some(plan) = &hm.val_clone_plan {
                                register_prebuilt_runtime_clone_plan(&mut ctx, plan)
                            } else {
                                u32::MAX
                            };
                            let reused_in_place = if base_maps_len == 0 && ctx.maps.len() == 1 {
                                if let map::JitMap::Multi { key_slots: 1, val_slots: mvs, val_shape_id: mvsid, entries, .. } = &mut ctx.maps[0] {
                                    *mvsid = val_shape_id_for_map;
                                    if *mvs == vs {
                                        let mt = Arc::make_mut(entries);
                                        if use_flat1x2 {
                                            let cost = (len as usize).saturating_mul(24);
                                            if cost <= ctx.max_memory_bytes.saturating_sub(ctx.heap_bytes) {
                                                ctx.heap_bytes += cost;
                                                mt.set_mode(true);
                                                for (i, chunk) in pwords.as_chunks::<3>().0.iter().enumerate() {
                                                    mt.flat1x2[i] = *chunk;
                                                }
                                                mt.flat1x2_len = len as u8;
                                                ctx.arg_slots[state_slots] = 0;
                                                Some(true)
                                            } else {
                                                Some(false)
                                            }
                                        } else {
                                            mt.set_mode(false);
                                            let ok = mt.table.reserve_slots(len as usize, owned_words, &mut ctx.heap_bytes, ctx.max_memory_bytes);
                                            if ok {
                                                for chunk in pwords.chunks_exact(stride) {
                                                    mt.table.push_new_unchecked(
                                                        map::SmallSlots::from_slice(&chunk[..1]),
                                                        map::SmallSlots::from_slice(&chunk[1..]),
                                                    );
                                                }
                                                ctx.arg_slots[state_slots] = 0;
                                            }
                                            Some(ok)
                                        }
                                    } else {
                                        None
                                    }
                                } else {
                                    None
                                }
                            } else {
                                None
                            };
                            if let Some(ok) = reused_in_place {
                                ctx.sync_map_header(0);
                                ok
                            } else {
                                ctx.maps.truncate(base_maps_len);
                                ctx.map_scalar_headers.truncate(base_maps_len);
                                let mut arc_table = ctx
                                    .recycled_multi_map
                                    .take()
                                    .unwrap_or_else(|| Arc::new(if use_flat1x2 { map::MultiTable::new_flat1x2() } else { map::MultiTable::new_general() }));
                                let mt = Arc::make_mut(&mut arc_table);
                                let ok = if use_flat1x2 {
                                    let cost = (len as usize).saturating_mul(24);
                                    if cost <= ctx.max_memory_bytes.saturating_sub(ctx.heap_bytes) {
                                        ctx.heap_bytes += cost;
                                        mt.set_mode(true);
                                        for (i, chunk) in pwords.as_chunks::<3>().0.iter().enumerate() {
                                            mt.flat1x2[i] = *chunk;
                                        }
                                        mt.flat1x2_len = len as u8;
                                        true
                                    } else {
                                        false
                                    }
                                } else {
                                    mt.set_mode(false);
                                    if mt.table.reserve_slots(len as usize, owned_words, &mut ctx.heap_bytes, ctx.max_memory_bytes) {
                                        for chunk in pwords.chunks_exact(stride) {
                                            mt.table.push_new_unchecked(
                                                map::SmallSlots::from_slice(&chunk[..1]),
                                                map::SmallSlots::from_slice(&chunk[1..]),
                                            );
                                        }
                                        true
                                    } else {
                                        false
                                    }
                                };
                                if ok {
                                    let val_shape_id = val_shape_id_for_map;
                                    let id = ctx.push_map(map::JitMap::Multi {
                                        key_slots: 1,
                                        val_slots: vs,
                                        max_len: hm.max_len,
                                        val_shape_id,
                                        entries: arc_table,
                                    });
                                    ctx.arg_slots[state_slots] = id;
                                    true
                                } else {
                                    false
                                }
                            }
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                }
            };

            if !load_ok || ctx.fault != FAULT_NONE || ctx.heap_bytes > ctx.max_memory_bytes {
                if processed == 0 {
                    return Err(current);
                }
                leftover = Some(current);
                break;
            }

            let rem_budget = q_limit.saturating_sub(ctx.fuel_used);
            let slice_now = rem_budget.min(FUEL_SLICE as u64) as i64;
            ctx.slice_fuel = slice_now;
            ctx.slice_granted = slice_now;
            ctx.peak_heap_bytes = ctx.peak_heap_bytes.max(ctx.heap_bytes);
            ctx.heap_bytes -= info.frame_bytes;
            ctx.scalar_next_depth = ctx.max_depth;
            ctx.scalar_peak_bytes = ctx.heap_bytes;

            let status = info.native_stack.run(&mut ctx, info.trampoline, available_stack);
            ctx.sync_text_fast();
            if info.uses_heap_cells {
                ctx.sync_pure_heap_bytes();
            } else {
                debug_assert_eq!(ctx.heap_cells_len, 0, "entry marked !uses_heap_cells allocated heap cells");
            }
            if !info.uses_binaries {
                debug_assert_eq!(ctx.binaries.len(), 0, "entry marked !uses_binaries allocated binaries");
            }
            if !info.uses_vecs {
                debug_assert!(ctx.vecs.is_empty(), "entry marked !uses_vecs allocated vecs");
            }
            if !info.uses_maps {
                debug_assert!(ctx.maps.is_empty(), "entry marked !uses_maps allocated maps");
            }
            ctx.heap_bytes += info.frame_bytes;

            if status != 0 || ctx.fault != FAULT_NONE || !ctx.output.is_empty() {
                if processed == 0 {
                    return Err(current);
                }
                leftover = Some(current);
                break;
            }

            let tail = (ctx.slice_granted as i128 - ctx.slice_fuel as i128).max(0) as u64;
            ctx.fuel_used = ctx.fuel_used.saturating_add(tail);
            ctx.peak_heap_bytes = ctx.peak_heap_bytes.max(ctx.heap_bytes);
            processed += 1;

            if can_batch {
                ctx.arg_slots[..state_slots].copy_from_slice(&ctx.ret_slots[..state_slots]);
            }

            if !can_batch
                || processed >= max_batch
                || ctx.fuel_used >= q_limit
                || (!effective_cancel_ptr.is_null() && unsafe { &*effective_cancel_ptr }.load(Ordering::Acquire))
                || (ctx.has_deadline && Instant::now() >= ctx.deadline)
            {
                deferred_recycle = Some(current);
                break;
            }
            ctx.borrowed_texts_len = 0;
            recycle_payload(current);

            // Reset any ephemeral containers created during the handler before next message.
            if !ctx.texts.is_empty() {
                ctx.texts.clear();
                ctx.text_fast_handle = u64::MAX;
            }
            if !ctx.map_strings.is_empty() {
                ctx.map_strings.clear();
                if ctx.map_strings.capacity() > 64 {
                    ctx.map_strings.shrink_to(16);
                }
                ctx.string_key_cache = [None; map::KEY_CACHE_SIZE];
                ctx.text_map_ords.clear();
                ctx.last_text_clone = (u32::MAX, u32::MAX);
            }
            if ctx.vecs.len() > 1 {
                ctx.vecs.truncate(1);
                ctx.vec_headers.truncate(1);
                ctx.vec_headers_ptr = ctx.vec_headers.as_ptr();
            }
            if ctx.maps.len() > 1 {
                ctx.maps.truncate(1);
                ctx.map_scalar_headers.truncate(1);
                ctx.map_scalar_headers_ptr = ctx.map_scalar_headers.as_ptr();
            }

            let Some(next) = next_payload() else {
                break;
            };
            if info.param_shape_hashes[state_len..] != next.desc.arg_hashes[..] {
                leftover = Some(next);
                break;
            }
            current = next;
        }

        let actual_peak_depth = ctx.max_depth.saturating_sub(ctx.peak_depth);
        let peak_memory_bytes = ctx.peak_heap_bytes.max(ctx.heap_bytes);
        let stats = Stats {
            fuel_used: ctx.fuel_used,
            steps: ctx.fuel_used,
            max_depth: actual_peak_depth as usize,
            peak_memory_bytes,
            jit_unaccounted: false,
            backend: "cranelift-jit",
            jit_frames: "native-stack",
        };
        vec::sync_all_vec_lens(&mut ctx);
        if !ctx.binary_caps.is_empty() {
            binary::sync_all_binary_lens(&mut ctx);
        }
        let src_slots = if can_batch { &ctx.arg_slots[..state_slots] } else { &ctx.ret_slots[..] };
        let mut decoded: [Option<Value>; 8] = Default::default();
        let mut cursor = 0;
        for (i, (_, fs)) in res_fields.iter().enumerate() {
            let (v, used) = decode_entry_value(&ctx, fs, &src_slots[cursor..]).expect("state decode");
            cursor += used;
            decoded[i] = Some(v);
        }
        ctx.borrowed_texts_len = 0;
        if let Some(cur) = deferred_recycle {
            recycle_payload(cur);
        }
        for (dst, src) in state.iter_mut().zip(decoded.iter_mut()) {
            *dst = src.take().unwrap();
        }
        Ok((processed, stats, leftover))
    }

    pub(super) fn run_inside_fiber(
        &self,
        entry: &str,
        parameters: &[Value],
        base_options: &Options,
        charge_entry_copy: bool,
        io_ticket_base: Option<(u64, u64, u64, [u8; 32])>,
        first_resume: fiber::FiberResume,
        yielder: &corosensei::Yielder<fiber::FiberResume, fiber::FiberYield>,
    ) -> Outcome {
        if first_resume.force_fault != 0 {
            return Outcome {
                reply: None,
                output: Vec::new(),
                stats: Stats { backend: "cranelift-jit", jit_frames: "native-stack", ..Stats::default() },
                error: Some(Error::Cancelled),
            };
        }
        let table_point_host = first_resume.table_point_host.map(|p| unsafe { &*p });
        let mut turn_opts = base_options.clone();
        turn_opts.deadline = first_resume.has_deadline.then_some(first_resume.deadline);
        turn_opts.max_output_bytes = first_resume.max_output_bytes;
        self.run_with_hosts_inner(
            entry,
            EntryParams::ReadOnly(parameters),
            &[],
            &turn_opts,
            table_point_host,
            None,
            charge_entry_copy,
            Some(first_resume.quantum_limit),
            Some((yielder as *const _ as *const (), first_resume.cancel_ptr, io_ticket_base)),
            fiber::FIBER_USABLE_STACK_BYTES,
        )
        .unwrap_or_else(|| Outcome {
            reply: None,
            output: Vec::new(),
            stats: Stats { backend: "cranelift-jit", ..Stats::default() },
            error: Some(Error::InvalidPlan("missing JIT entry in fiber".into())),
        })
    }

    pub(crate) fn run_with_hosts(
        &self,
        entry: &str,
        parameters: &[Value],
        options: &Options,
        table_point_host: Option<&dyn crate::owned_async::DirectSendHost>,
        resumable_host: Option<&dyn ResumableCalleeHost>,
        charge_entry_copy: bool,
        quantum_limit: Option<u64>,
        run_stackless: impl FnOnce() -> Outcome,
    ) -> Option<Outcome> {
        let Some(available_stack) = stacker::remaining_stack() else { return Some(run_stackless()) };
        self.run_with_hosts_inner(
            entry,
            EntryParams::ReadOnly(parameters),
            &[],
            options,
            table_point_host,
            resumable_host,
            charge_entry_copy,
            quantum_limit,
            None,
            available_stack,
        )
    }

    #[allow(clippy::type_complexity)]
    fn run_with_hosts_inner(
        &self,
        entry: &str,
        mut parameters: EntryParams<'_>,
        params_tail: &[Value],
        options: &Options,
        table_point_host: Option<&dyn crate::owned_async::DirectSendHost>,
        resumable_host: Option<&dyn ResumableCalleeHost>,
        charge_entry_copy: bool,
        quantum_limit: Option<u64>,
        fiber_cfg: Option<(*const (), *const AtomicBool, Option<(u64, u64, u64, [u8; 32])>)>,
        available_stack: usize,
    ) -> Option<Outcome> {
        let info = self.get_entry(entry)?;
        let make_outcome = |reply, stats, error| Outcome {
            reply,
            output: Vec::new(),
            stats,
            error,
        };
        let entry_error = |error| Some(make_outcome(
            None, Stats { backend: "cranelift-jit", ..Stats::default() }, Some(error),
        ));
        if parameters.head_count() + params_tail.len() != info.param_shapes.len() {
            return entry_error(Error::InvalidValue("entry parameter count mismatch".into()));
        }

        // Pre-entry control checks.
        let io_ticket_base = fiber_cfg.and_then(|(_, _, base)| base);
        let effective_cancel_ptr = match fiber_cfg {
            Some((_, ptr, _)) => ptr,
            None => options
                .cancel
                .as_ref()
                .map_or(std::ptr::null(), |arc| arc.as_ref() as *const AtomicBool),
        };
        if !effective_cancel_ptr.is_null() && unsafe { &*effective_cancel_ptr }.load(Ordering::Acquire) {
            return Some(make_outcome(
                None,
                Stats {
                    backend: "cranelift-jit",
                    ..Stats::default()
                },
                Some(Error::Cancelled),
            ));
        }
        if let Some(deadline) = options.deadline {
            if Instant::now() >= deadline {
                return Some(make_outcome(
                    None,
                    Stats {
                        backend: "cranelift-jit",
                        ..Stats::default()
                    },
                    Some(Error::DeadlineExceeded),
                ));
            }
        }
        if options.max_depth == 0 {
            return Some(make_outcome(
                None,
                Stats {
                    backend: "cranelift-jit",
                    ..Stats::default()
                },
                Some(Error::DepthExceeded),
            ));
        }
        if info.frame_bytes > options.max_memory_bytes {
            return Some(make_outcome(
                None,
                Stats {
                    backend: "cranelift-jit",
                    ..Stats::default()
                },
                Some(Error::MemoryExceeded),
            ));
        }

        let words = self.scratch.words();
        let extra = if words > slots::INLINE_WORDS { words * size_of::<u64>() } else { 0 };
        if extra > options.max_memory_bytes - info.frame_bytes {
            return entry_error(Error::MemoryExceeded);
        }
        let mut inline = [0; slots::INLINE_WORDS];
        let mut overflow;
        let storage = if words <= inline.len() { &mut inline[..words] } else {
            overflow = Vec::new();
            if overflow.try_reserve_exact(words).is_err() { return entry_error(Error::MemoryExceeded); }
            overflow.resize(words, 0);
            &mut overflow
        };
        let [arg_slots, ret_slots, vec_tmp, map_key_tmp] = self.scratch.split(storage);
        let q_limit = quantum_limit.unwrap_or(u64::MAX);
        let initial_slice = q_limit.min(FUEL_SLICE as u64) as i64;
        let is_slim_params = parameters.is_slim();
        if let EntryParams::SlimState(slim) | EntryParams::SlimStateWithReply(slim) = &mut parameters {
            let cur_slim_bytes = slim.heap.get_mut().map_or(0, |h| h.heap_bytes());
            if cur_slim_bytes.saturating_add(info.frame_bytes).saturating_add(extra) > options.max_memory_bytes {
                return entry_error(Error::MemoryExceeded);
            }
        }
        let (init_binaries, init_binary_headers, init_binary_caps) = if !is_slim_params && info.uses_binaries {
            binary::take_pooled_buffers()
        } else {
            (binary::BinaryPool::new(), Vec::new(), Vec::new())
        };
        let (pooled_vecs, pooled_vec_hdrs, pooled_spare_vec) = if !is_slim_params && info.uses_vecs {
            vec::take_pooled_vecs()
        } else {
            (Vec::new(), Vec::new(), None)
        };
        let (pooled_maps, pooled_map_hdrs, pooled_multi_map) = if !is_slim_params && info.uses_maps {
            map::take_pooled_maps()
        } else {
            (Vec::new(), Vec::new(), None)
        };
        let init_vec_hdrs_ptr = pooled_vec_hdrs.as_ptr();
        let init_map_hdrs_ptr = if pooled_map_hdrs.capacity() > 0 {
            pooled_map_hdrs.as_ptr()
        } else {
            std::ptr::null()
        };
        let table_reg_owner = table_point_host.and_then(|h| h.table_registry_owner());
        let table_slot_cell = table_point_host.and_then(|h| h.table_slot_cell());
        let init_cached_table = table_slot_cell.and_then(|c| c.borrow_mut().take());
        let init_binary_headers_ptr = if init_binary_headers.capacity() > 0 {
            init_binary_headers.as_ptr()
        } else {
            std::ptr::null()
        };
        let init_binary_caps_ptr = if init_binary_caps.capacity() > 0 {
            init_binary_caps.as_ptr()
        } else {
            std::ptr::null()
        };
        let mut init_heap_cells = if info.uses_heap_cells {
            heap_cells::Cells::new()
        } else {
            heap_cells::Cells::empty()
        };
        let init_heap_cap = init_heap_cells
            .inline_data
            .capacity()
            .min(init_heap_cells.meta.capacity()) as u64;
        let init_heap_inline_ptr = if init_heap_cap > 0 {
            init_heap_cells.inline_data.as_mut_ptr()
        } else {
            std::ptr::null_mut()
        };
        let init_heap_meta_ptr = if init_heap_cap > 0 {
            init_heap_cells.meta.as_mut_ptr()
        } else {
            std::ptr::null_mut()
        };
        let init_mem_room = (options.max_memory_bytes.saturating_sub(65536) / 33) as u64;
        let init_heap_pure_cap = init_heap_cap.min(init_mem_room);
        let (init_cons_ptr, init_cons_cap_bytes) = if init_heap_cells.cons_data.capacity() > 0 {
            init_heap_cells.cons_data.push([0, 0]);
            let phys_bytes = (init_heap_cells.cons_data.capacity() as u64) << 4;
            let cons_mem_room = (options.max_memory_bytes.saturating_sub(65536) as u64) & !15u64;
            (
                init_heap_cells.cons_data.as_mut_ptr(),
                phys_bytes.min(16u64.saturating_add(cons_mem_room)),
            )
        } else {
            (
                &heap_cells::EMPTY_CONS_SENTINEL as *const [u64; 2] as *mut [u64; 2],
                16u64,
            )
        };
        let mut ctx = JitContext {
            slice_fuel: initial_slice,
            stack_floor: 0,
            stack_plan: &info.native_stack,
            max_depth: options.max_depth as u64,
            // Tracks minimum remaining depth (`max_depth - peak_depth`) during JIT execution.
            peak_depth: options.max_depth as u64,
            fault: FAULT_NONE,
            _pad: 0,
            fuel_used: 0,
            quantum_limit: q_limit,
            slice_granted: initial_slice,
            cancel_ptr: effective_cancel_ptr,
            has_deadline: options.deadline.is_some(),
            deadline: options.deadline.unwrap_or_else(|| *DUMMY_DEADLINE.get_or_init(Instant::now)),
            arg_slots,
            ret_slots,
            wide_tmp: [0; 2],
            vec_tmp,
            map_key_tmp,
            binaries: init_binaries,
            binary_headers: init_binary_headers,
            binary_headers_ptr: init_binary_headers_ptr,
            binary_caps: init_binary_caps,
            binary_caps_ptr: init_binary_caps_ptr,
            pinned_binary_buffers: Vec::new(),
            vecs: pooled_vecs,
            vec_headers: pooled_vec_hdrs,
            vec_headers_ptr: init_vec_hdrs_ptr,
            maps: pooled_maps,
            map_scalar_headers: pooled_map_hdrs,
            map_scalar_headers_ptr: init_map_hdrs_ptr,
            recycled_multi_map: pooled_multi_map,
            recycled_vec: pooled_spare_vec,
            heap_cells: init_heap_cells,
            heap_inline_ptr: init_heap_inline_ptr,
            heap_meta_ptr: init_heap_meta_ptr,
            heap_cells_len: 0,
            heap_cells_cap: init_heap_cap,
            heap_pure_prefix: 0,
            heap_pure_cap: init_heap_pure_cap,
            heap_pure_base_len: 0,
            cons_cells_ptr: init_cons_ptr,
            cons_bytes_len: 16,
            cons_bytes_cap: init_cons_cap_bytes,
            cons_bytes_base: 16,
            scratch_vec_handle: u64::MAX,
            scratch_vec_slots: 0,
            scratch_vec_handle2: u64::MAX,
            scratch_vec_slots2: 0,
            heap_cell_words: ArenaVec::new_in(Arena),
            host_cells: Vec::new(),
            host_vm_cells: std::collections::HashMap::new(),
            term_nodes: ArenaVec::new_in(Arena),
            term_nodes_ptr: std::ptr::null(),
            term_nodes_len: 0,
            jsons: json_tape::JsonArena::new(),
            host_cells_ptr: std::ptr::null_mut(),
            host_cells_len: 0,
            host_cells_cap: 0,
            host_heap_ops: &self.host_heap_ops,
            host_calls: &self.host_calls,
            const_texts: &self.const_texts,
            const_bytes: &self.const_bytes,
            ephemeral_blob_bufs: [Vec::new(), Vec::new()],
            scratch_bin_handles: [u64::MAX, u64::MAX],
            clone_plans: &self.clone_plans,
            texts: text::TextArena::new(),
            borrowed_texts: [BorrowedText::EMPTY; 8],
            borrowed_texts_len: 0,
            allow_borrowed_entry_texts: false,
            text_fast_handle: u64::MAX,
            text_fast_ptr: std::ptr::null_mut(),
            text_fast_len: 0,
            text_fast_cap: 0,
            map_strings: map::FastIndexSet::default(),
            string_key_cache: [None; map::KEY_CACHE_SIZE],
            text_map_ords: arena::ArenaVec::new_in(arena::Arena),
            last_text_clone: (u32::MAX, u32::MAX),
            output: Vec::new(),
            max_output_bytes: options.max_output_bytes,
            heap_bytes: extra + info.frame_bytes,
            max_memory_bytes: options.max_memory_bytes,
            codec_error: None,
            peak_heap_bytes: 0,
            scalar_next_depth: 0,
            scalar_peak_bytes: 0,
            table_point_host,
            cached_table: init_cached_table,
            cached_table_id: 0,
            table_slot_cell,
            pdict_cell: table_point_host.and_then(|h| h.pdict_cell()),
            pdict_fast_ptr: std::ptr::null_mut(),
            pdict_slots_ptr: std::ptr::null_mut(),
            pdict_mask: 0,
            table_registry: table_reg_owner,
            atomic_cache_ptr: &EMPTY_ATOMIC_SLOT,
            atomic_cache_mask: 0,
            atomic_cache_slots: Vec::new(),
            atomic_cache_pins: Vec::new(),
            atomic_cache_populated: 0,
            last_atomic_miss_id: 0,
            call_rem_depth: options.max_depth as u64,
            used_resumable_bridge: false,
            cancel: options.cancel.as_ref(),
            resumable_host,
            bridge_error: None,
            native_frames: Vec::new(),
            fiber_yielder: fiber_cfg.map_or(std::ptr::null(), |(y, _, _)| y),
            last_yield_fuel: 0,
            in_fiber: fiber_cfg.is_some(),
            runtime_clone_plans: Vec::new(),
            runtime_clone_shapes: Vec::new(),
            cached_mutex_scope: None,
            cached_mutex: None,
            io_invocation: io_ticket_base.map_or(0, |t| t.0),
            io_ordinal: io_ticket_base.map_or(0, |t| t.1),
            io_version: io_ticket_base.map_or(0, |t| t.2),
            io_release: io_ticket_base.map_or([0u8; 32], |t| t.3),
            io_read_bin_slots: [None; 4],
            proc_ckpt_ptr: std::ptr::null_mut(),
            proc_ckpt_frames: std::ptr::null_mut(),
            proc_resume_site: 0,
            proc_ckpt_len: 0,
            stackless_proc_mode: false,
            proc_allow_yield: false,
            proc_hibernate_gc: false,
            string_key_cache_dirty: false,
            io_read_slots_dirty: false,
            vecs_len_dirty: false,
            bins_len_dirty: false,
            has_pending_host_maps: false,
            const_text_arcs: std::ptr::null(),
            const_static_strs: std::ptr::null(),
            const_text_index: &self.const_text_index,
            const_text_len_mask: self.const_text_len_mask,
            const_pool_id: 0,
            captured_slots: Vec::new(),
            captured_slots_ptr: std::ptr::null_mut(),
            recycled_single_bin0: None,
            exc_class: 0,
            exc_reason_atom: 0,
            exc_trace: String::new(),
            first_writable_bin: usize::MAX,
        };
        ctx.sync_pdict_fast_ptr();
        struct SlimCtxMountGuard<'ctx> {
            slim: *mut proc_stackless::NativeSlimState,
            ctx: *mut JitContext<'ctx>,
            extra_bytes: usize,
        }
        impl Drop for SlimCtxMountGuard<'_> {
            fn drop(&mut self) {
                if !self.slim.is_null() {
                    let slim = unsafe { &mut *self.slim };
                    self.slim = std::ptr::null_mut();
                    if let Ok(heap) = slim.heap.get_mut() {
                        let ctx = unsafe { &mut *self.ctx };
                        ctx.heap_bytes = ctx.heap_bytes.saturating_sub(self.extra_bytes);
                        heap.unmount_from_ctx(ctx);
                    }
                }
            }
        }
        let mut encoded = StackSlotBuf::new();
        let head_len = parameters.head_count();
        let in_place_state = parameters.is_in_place();
        let want_slim_reply = matches!(parameters, EntryParams::SlimStateWithReply(_));
        let mut can_borrow_texts = fiber_cfg.is_none();
        let param_skip = if is_slim_params { head_len } else { 0 };
        let mut slim_guard = SlimCtxMountGuard {
            slim: std::ptr::null_mut(),
            ctx: &mut ctx as *mut JitContext<'_>,
            extra_bytes: extra + info.frame_bytes,
        };
        if let EntryParams::SlimState(slim) | EntryParams::SlimStateWithReply(slim) = &mut parameters {
            if slim.has_text {
                can_borrow_texts = false;
            }
            for &w in &slim.slots { encoded.push(w); }
            if let Ok(heap) = slim.heap.get_mut() {
                heap.mount_into_ctx(&mut ctx);
                ctx.heap_bytes = ctx.heap_bytes.saturating_add(extra + info.frame_bytes);
                slim_guard.slim = (*slim) as *mut proc_stackless::NativeSlimState;
            } else {
                return None;
            }
        }
        for (rel_idx, (((shape, host_map), vec_meta), val)) in info
            .param_shapes[param_skip..]
            .iter()
            .zip(info.param_host_maps[param_skip..].iter())
            .zip(info.param_vecs[param_skip..].iter())
            .zip(parameters.as_slice().iter().chain(params_tail.iter()))
            .enumerate()
        {
            let param_idx = param_skip + rel_idx;
            // Invalid host values need the same diagnostics as interpreted entry calls.
            // Internal VM callers (charge_entry_copy == false) already validated arguments.
            let defer_prim_vec_validate = matches!(
                (vec_meta, shape, val),
                (
                    Some(vm),
                    ValueShape::Vector(elem),
                    Value::Vector { elements, capacity }
                ) if matches!(
                    elem.as_ref(),
                    ValueShape::U64
                        | ValueShape::I64
                        | ValueShape::Bool
                        | ValueShape::Char
                        | ValueShape::Float(FloatKind::F64 | FloatKind::F32)
                ) && elements.len() <= *capacity
                    && *capacity <= celc_mir::sum_layout::max_container_items()
                    && vm.max_len.is_none_or(|max_len| *capacity <= max_len)
                    && (*capacity)
                        .checked_mul(size_of::<Value>())
                        .is_some_and(|bytes| bytes <= celc_mir::sum_layout::max_heap_bytes())
            );
            if charge_entry_copy && !defer_prim_vec_validate {
                if let Err(error) = shape.validate_value(val) {
                    return entry_error(Error::InvalidValue(error.0));
                }
            }
            let skip_cost = !charge_entry_copy
                && ctx.max_memory_bytes.saturating_sub(ctx.heap_bytes) >= (1024 * 1024)
                && match val {
                    Value::I64(_) | Value::U64(_) | Value::Bool(_) | Value::Char(_) | Value::Atom(_) | Value::Float(_) | Value::None => true,
                    Value::Text(s) => s.len() <= 4096,
                    Value::Bytes(b) => b.len() <= 512 * 1024,
                    Value::Record(fs) => fs.len() <= 16,
                    Value::Vector { elements, .. } => elements.len() <= 32,
                    Value::Map(m) => m.len() <= 32,
                    _ => false,
                };
            if !skip_cost {
                let (size, work) = match crate::eval::entry_copy_cost(val, shape) {
                    Ok(cost) => cost,
                    Err(error) => return entry_error(error),
                };
                if size > ctx.max_memory_bytes.saturating_sub(ctx.heap_bytes) {
                    return entry_error(Error::MemoryExceeded);
                }
                if charge_entry_copy {
                    ctx.slice_fuel = ctx.slice_fuel.saturating_sub(i64::try_from(work).unwrap_or(i64::MAX));
                    if ctx.slice_fuel < 0 {
                        match u32::from(jit_safepoint(&mut ctx)) {
                            FAULT_NONE => {},
                            FAULT_DEADLINE => return entry_error(Error::DeadlineExceeded),
                            FAULT_CANCELLED => return entry_error(Error::Cancelled),
                            FAULT_QUANTUM => return None,
                            _ => return None,
                        }
                    }
                }
            }
            ctx.allow_borrowed_entry_texts = can_borrow_texts && (!in_place_state || param_idx >= head_len);
            let encoded_arg = if let (Some(hm), Value::Map(entries)) = (host_map, val) {
                if !entries.is_empty() {
                    let map = map::JitMap::Host {
                        shapes: std::sync::Arc::clone(&hm.shapes),
                        key_slots: hm.key_slots,
                        val_slots: hm.val_slots,
                        max_len: hm.max_len,
                        entries: Box::new(entries.clone()),
                    };
                    encoded.push(ctx.push_map(map));
                    Some(())
                } else {
                    encode_entry_value(&mut ctx, shape, val, &mut encoded)
                }
            } else if let (Some(vm), ValueShape::Vector(elem), Value::Vector { elements, capacity }) = (vec_meta, shape, val) {
                let storage_opt = if let Some((stride, signed)) = vm.packed {
                    vec::alloc_packed_from_values(&mut ctx, elem, stride, signed, elements)
                } else {
                    encode_sequence_with_width(&mut ctx, elem, vm.elem_slots, elements).map(vec::VecStorage::Owned)
                };
                if let Some(storage) = storage_opt {
                    let elem_shape_id = if let Some(plan) = &vm.clone_plan {
                        register_prebuilt_runtime_clone_plan(&mut ctx, plan)
                    } else {
                        u32::MAX
                    };
                    let max_len = vm.max_len.unwrap_or_else(|| elements.len().max(1));
                    let logical_cap = (*capacity).max(elements.len());
                    let id = vec::push_vec(
                        &mut ctx,
                        vec::JitVec {
                            elem_slots: vm.elem_slots,
                            elem_shape_id,
                            max_len,
                            capacity: logical_cap,
                            data: storage,
                        },
                    );
                    encoded.push(id);
                    Some(())
                } else {
                    None
                }
            } else {
                encode_entry_value(&mut ctx, shape, val, &mut encoded)
            };
            if ctx.fault == FAULT_MEMORY || ctx.heap_bytes > ctx.max_memory_bytes {
                return entry_error(Error::MemoryExceeded);
            }
            if encoded_arg.is_none() {
                if charge_entry_copy && defer_prim_vec_validate {
                    if let Err(error) = shape.validate_value(val) {
                        return entry_error(Error::InvalidValue(error.0));
                    }
                }
                return entry_error(Error::InvalidValue("unsupported host argument representation".into()));
            }
        }
        ctx.allow_borrowed_entry_texts = false;
        if encoded.len() > ctx.arg_slots.len() {
            return entry_error(Error::InvalidPlan("JIT argument area is smaller than the encoded call".into()));
        }
        ctx.arg_slots[..encoded.len()].copy_from_slice(&encoded);

        // The root is live while importing arguments and exporting its reply.
        // Guest prologues charge it themselves during machine-code execution.
        ctx.peak_heap_bytes = ctx.peak_heap_bytes.max(ctx.heap_bytes);
        ctx.heap_bytes -= info.frame_bytes;
        slim_guard.extra_bytes = extra;
        ctx.scalar_next_depth = ctx.max_depth;
        ctx.scalar_peak_bytes = ctx.heap_bytes;
        if info.capture_total_slots > 0 {
            ctx.captured_slots.resize(info.capture_total_slots, 0);
            ctx.captured_slots_ptr = ctx.captured_slots.as_mut_ptr();
        }
        let status = info.native_stack.run(&mut ctx, info.trampoline, available_stack);
        ctx.sync_text_fast();
        ctx.sync_pure_heap_bytes();
        if status == 0 && ctx.fault == FAULT_NONE {
            ctx.heap_bytes += info.frame_bytes;
            slim_guard.extra_bytes = extra + info.frame_bytes;
            // The exported Value tree can be much larger than its packed slots.
            // A scalar reply has no host-side child allocation.
            if is_slim_params {
                if ctx.vecs_len_dirty && !ctx.vecs.is_empty() {
                    vec::sync_all_vec_lens(&mut ctx);
                }
                if ctx.bins_len_dirty && !ctx.binary_caps.is_empty() {
                    binary::sync_all_binary_lens(&mut ctx);
                }
                if want_slim_reply {
                    if !info.capture_shapes.is_empty() {
                        if let Some(rshape) = info.result_shape.as_ref().filter(|s| s.contains_heap()) {
                            if let Err(fault) = host_heap::check_result(&mut ctx, rshape) {
                                ctx.fault = fault;
                            }
                        }
                    } else if let Some(ValueShape::Struct { fields, .. }) = &info.result_shape {
                        if let Some((_, rshape)) = fields.first() {
                            if rshape.contains_heap() {
                                if let Err(fault) = host_heap::check_result(&mut ctx, rshape) {
                                    ctx.fault = fault;
                                }
                            }
                        }
                    }
                }
            } else {
                if !info.capture_shapes.is_empty() {
                    if !ctx.vecs.is_empty() {
                        vec::sync_all_vec_lens(&mut ctx);
                    }
                    if !ctx.binary_caps.is_empty() {
                        binary::sync_all_binary_lens(&mut ctx);
                    }
                }
                if let Some(shape) = info.result_shape.as_ref().filter(|shape| self.carrier_abi ||
                    !matches!(shape, ValueShape::I64 | ValueShape::U64 | ValueShape::Wide(_)
                        | ValueShape::Narrow(_) | ValueShape::Float(_) | ValueShape::Char
                        | ValueShape::Bool | ValueShape::Atom)) {
                    if !ctx.vecs.is_empty() {
                        vec::sync_all_vec_lens(&mut ctx);
                    }
                    if !ctx.binary_caps.is_empty() {
                        binary::sync_all_binary_lens(&mut ctx);
                    }
                    if self.carrier_abi || shape.contains_heap() || needs_deep_clone(shape) {
                        if let Err(fault) = host_heap::check_result(&mut ctx, shape) {
                            ctx.fault = fault;
                        }
                    }
                }
            }
        }

        let tail = (ctx.slice_granted as i128 - ctx.slice_fuel as i128).max(0) as u64;
        ctx.fuel_used = ctx.fuel_used.saturating_add(tail);

        let actual_peak_depth = ctx.max_depth.saturating_sub(ctx.peak_depth);
        let peak_memory_bytes = ctx.peak_heap_bytes.max(ctx.heap_bytes);
        let stats = Stats {
            fuel_used: ctx.fuel_used,
            steps: ctx.fuel_used,
            max_depth: actual_peak_depth as usize,
            peak_memory_bytes,
            jit_unaccounted: false,
            backend: "cranelift-jit",
            jit_frames: if ctx.used_resumable_bridge { "mixed" } else { "native-stack" },
        };
        let output = std::mem::take(&mut ctx.output);

        if status != 0 || ctx.fault != FAULT_NONE {
            let fault_code = if ctx.fault != FAULT_NONE {
                ctx.fault
            } else {
                status as u32
            };
            if fault_code == FAULT_QUANTUM {
                return None;
            }
            let error = match fault_code {
                FAULT_ARITHMETIC => Error::Runtime(Fault::Arithmetic),
                FAULT_WRONG_VARIANT => Error::Runtime(Fault::WrongVariant),
                FAULT_TRAP => Error::Runtime(Fault::ExplicitTrap),
                FAULT_DEPTH => Error::DepthExceeded,
                FAULT_CANCELLED => Error::Cancelled,
                FAULT_DEADLINE => Error::DeadlineExceeded,
                FAULT_MEMORY => Error::MemoryExceeded,
                FAULT_BOUNDS => Error::InvalidValue("sequence index out of bounds".into()),
                FAULT_INVALID_VALUE => Error::InvalidValue("invalid value in JIT operation".into()),
                FAULT_OUTPUT => Error::OutputExceeded,
                FAULT_CODEC => Error::InvalidValue(ctx.codec_error.take().unwrap_or_default()),
                FAULT_HOST_CALL => Error::InvalidPlan(ctx.codec_error.take().unwrap_or_default()),
                FAULT_BRIDGE => ctx.bridge_error.take().unwrap_or(Error::Runtime(Fault::ExplicitTrap)),
                FAULT_EXIT | FAULT_THROW | FAULT_USER_RAISE => {
                    let cls = celc_mir::atom::AtomId::from_raw(ctx.exc_class)
                        .map_or("error", |a| a.as_str())
                        .to_owned();
                    let rsn = celc_mir::atom::AtomId::from_raw(ctx.exc_reason_atom)
                        .map_or("badarg", |a| a.as_str())
                        .to_owned();
                    Error::Runtime(Fault::Exception { class: cls, reason: rsn })
                }
                _ => Error::Runtime(Fault::ExplicitTrap),
            };
            return Some(Outcome {
                reply: None,
                output,
                stats,
                error: Some(error),
            });
        }

        if is_slim_params {
            vec::sync_all_vec_lens(&mut ctx);
            if !ctx.binary_caps.is_empty() {
                binary::sync_all_binary_lens(&mut ctx);
            }
            let want_reply = want_slim_reply;
            if !slim_guard.slim.is_null() {
                let slim = unsafe { &mut *slim_guard.slim };
                slim_guard.slim = std::ptr::null_mut();
                let state_len = slim.shapes.len();
                let state_words = slim.slots.len();
                let mut reply_val = None;
                let mut ok_copy = false;
                if !want_reply {
                    if !info.capture_shapes.is_empty()
                        && info.capture_shapes.len() == state_len
                        && ctx.captured_slots.len() >= state_words
                    {
                        slim.slots.copy_from_slice(&ctx.captured_slots[..state_words]);
                        ok_copy = true;
                    } else if let Some(shape @ ValueShape::Struct { fields, .. }) = &info.result_shape {
                        if !is_heap_carrier(shape)
                            && !is_json_shape(shape)
                            && fields.len() == state_len
                            && ctx.ret_slots.len() >= state_words
                        {
                            slim.slots.copy_from_slice(&ctx.ret_slots[..state_words]);
                            ok_copy = true;
                        }
                    }
                } else if !info.capture_shapes.is_empty()
                    && info.capture_shapes.len() == state_len
                    && ctx.captured_slots.len() >= state_words
                {
                    let r_ok = if let Some(rshape) = &info.result_shape {
                        match decode_entry_value(&ctx, rshape, &ctx.ret_slots[..]) {
                            Some((rv, _)) => {
                                reply_val = Some(rv);
                                true
                            }
                            None => false,
                        }
                    } else {
                        true
                    };
                    if r_ok {
                        slim.slots.copy_from_slice(&ctx.captured_slots[..state_words]);
                        ok_copy = true;
                    }
                } else if let Some(shape @ ValueShape::Struct { fields, .. }) = &info.result_shape {
                    if !is_heap_carrier(shape)
                        && !is_json_shape(shape)
                        && fields.len() == state_len + 1
                    {
                        if let Some((rv, reply_words)) =
                            decode_entry_value(&ctx, &fields[0].1, &ctx.ret_slots[..])
                        {
                            if reply_words + state_words <= ctx.ret_slots.len() {
                                reply_val = Some(rv);
                                slim.slots.copy_from_slice(
                                    &ctx.ret_slots[reply_words..reply_words + state_words],
                                );
                                ok_copy = true;
                            }
                        }
                    }
                }
                if !ok_copy {
                    if let Ok(heap) = slim.heap.get_mut() {
                        ctx.heap_bytes = ctx.heap_bytes.saturating_sub(extra + info.frame_bytes);
                        heap.unmount_from_ctx(&mut ctx);
                    }
                    return Some(Outcome {
                        reply: None,
                        output,
                        stats,
                        error: Some(Error::InvalidValue("invalid JIT slim state at host boundary".into())),
                    });
                }
                ctx.heap_bytes = ctx.heap_bytes.saturating_sub(extra + info.frame_bytes);
                if !self.const_texts.is_empty() && slim.has_text {
                    proc_stackless::detach_const_texts_in_ctx(&mut ctx, &slim.shapes, &mut slim.slots);
                }
                if let Ok(heap) = slim.heap.get_mut() {
                    let cur_handles = proc_stackless::SlimActorHeap::ctx_total_handles(&ctx);
                    if cur_handles > heap.gc_threshold() as usize {
                        let live = proc_stackless::compact_ctx_from_shape_roots(
                            &mut ctx,
                            &self.host_heap_ops,
                            &slim.shapes,
                            &mut slim.slots,
                            false,
                        );
                        heap.set_gc_threshold(((live.saturating_mul(2)).max(64)).min(u32::MAX as usize) as u32);
                    }
                    heap.unmount_from_ctx(&mut ctx);
                }
                return Some(Outcome {
                    reply: reply_val,
                    output,
                    stats,
                    error: None,
                });
            }
        }
        if let EntryParams::InPlaceState(state_mut) = &mut parameters {
            if !info.capture_shapes.is_empty() && info.capture_shapes.len() == state_mut.len() {
                let mut decoded = Vec::with_capacity(state_mut.len());
                let mut cursor = 0;
                for cs in &info.capture_shapes {
                    let Some((v, used)) = decode_entry_value(&ctx, cs, &ctx.captured_slots[cursor..]) else {
                        return Some(Outcome {
                            reply: None,
                            output,
                            stats,
                            error: Some(Error::InvalidValue("invalid JIT captured state at host boundary".into())),
                        });
                    };
                    cursor += used;
                    decoded.push(v);
                }
                for (dst, v) in state_mut.iter_mut().zip(decoded) {
                    *dst = v;
                }
                return Some(Outcome {
                    reply: None,
                    output,
                    stats,
                    error: None,
                });
            }
            if let Some(shape @ ValueShape::Struct { fields, .. }) = &info.result_shape {
                if !is_heap_carrier(shape) && !is_json_shape(shape) && fields.len() == state_mut.len() {
                    let mut decoded = Vec::with_capacity(fields.len());
                    let mut cursor = 0;
                    for (_, fs) in fields.iter() {
                        let Some((v, used)) = decode_entry_value(&ctx, fs, &ctx.ret_slots[cursor..]) else {
                            return Some(Outcome {
                                reply: None,
                                output,
                                stats,
                                error: Some(Error::InvalidValue("invalid JIT result at host boundary".into())),
                            });
                        };
                        cursor += used;
                        decoded.push(v);
                    }
                    for (dst, v) in state_mut.iter_mut().zip(decoded) {
                        *dst = v;
                    }
                    return Some(Outcome {
                        reply: None,
                        output,
                        stats,
                        error: None,
                    });
                }
            }
        }
        if let EntryParams::InPlaceStateWithReply(state_mut) = &mut parameters {
            if !info.capture_shapes.is_empty() && info.capture_shapes.len() == state_mut.len() {
                let reply_val = if let Some(rshape) = &info.result_shape {
                    let Some((rv, _)) = decode_entry_value(&ctx, rshape, &ctx.ret_slots[..]) else {
                        return Some(Outcome {
                            reply: None,
                            output,
                            stats,
                            error: Some(Error::InvalidValue("invalid JIT reply at host boundary".into())),
                        });
                    };
                    Some(rv)
                } else {
                    None
                };
                let mut decoded = Vec::with_capacity(state_mut.len());
                let mut cursor = 0;
                for cs in &info.capture_shapes {
                    let Some((v, used)) = decode_entry_value(&ctx, cs, &ctx.captured_slots[cursor..]) else {
                        return Some(Outcome {
                            reply: None,
                            output,
                            stats,
                            error: Some(Error::InvalidValue("invalid JIT captured state at host boundary".into())),
                        });
                    };
                    cursor += used;
                    decoded.push(v);
                }
                for (dst, v) in state_mut.iter_mut().zip(decoded) {
                    *dst = v;
                }
                return Some(Outcome {
                    reply: reply_val,
                    output,
                    stats,
                    error: None,
                });
            }
            if let Some(shape @ ValueShape::Struct { fields, .. }) = &info.result_shape {
                if !is_heap_carrier(shape)
                    && !is_json_shape(shape)
                    && fields.len() == state_mut.len() + 1
                {
                    let Some((reply_val, mut cursor)) =
                        decode_entry_value(&ctx, &fields[0].1, &ctx.ret_slots[..])
                    else {
                        return Some(Outcome {
                            reply: None,
                            output,
                            stats,
                            error: Some(Error::InvalidValue("invalid JIT result at host boundary".into())),
                        });
                    };
                    let mut decoded = Vec::with_capacity(state_mut.len());
                    for (_, fs) in fields[1..].iter() {
                        let Some((v, used)) = decode_entry_value(&ctx, fs, &ctx.ret_slots[cursor..]) else {
                            return Some(Outcome {
                                reply: None,
                                output,
                                stats,
                                error: Some(Error::InvalidValue("invalid JIT result at host boundary".into())),
                            });
                        };
                        cursor += used;
                        decoded.push(v);
                    }
                    for (dst, v) in state_mut.iter_mut().zip(decoded) {
                        *dst = v;
                    }
                    return Some(Outcome {
                        reply: Some(reply_val),
                        output,
                        stats,
                        error: None,
                    });
                }
            }
            if state_mut.is_empty() {
                let reply = match &info.result_shape {
                    Some(shape) => match decode_entry_value(&ctx, shape, &ctx.ret_slots) {
                        Some((Value::Record(mut fields), _)) if fields.len() == 1 => fields.pop(),
                        Some((value, _)) => Some(value),
                        None => return Some(Outcome {
                            reply: None,
                            output,
                            stats,
                            error: Some(Error::InvalidValue("invalid JIT result at host boundary".into())),
                        }),
                    },
                    None => None,
                };
                return Some(Outcome {
                    reply,
                    output,
                    stats,
                    error: None,
                });
            }
            return None;
        }
        let reply = match &info.result_shape {
            Some(shape) => {
                match decode_entry_value(&ctx, shape, &ctx.ret_slots) {
                    Some((value, _)) => Some(value),
                    None => return Some(Outcome { reply: None, output, stats,
                        error: Some(Error::InvalidValue("invalid JIT result at host boundary".into())) }),
                }
            }
            None => None,
        };
        Some(Outcome {
            reply,
            output,
            stats,
            error: None,
        })
    }
}

pub(super) fn logical_frame_bytes(function: &Function) -> usize {
    function.kinds.len() * size_of::<Value>()
}

fn encode_sequence(ctx: &mut JitContext, elem: &ValueShape, elements: &[Value]) -> Option<(usize, ArenaVec<u64>)> {
    let width = slot_count(elem)?;
    let data = encode_sequence_with_width(ctx, elem, width, elements)?;
    Some((width, data))
}

fn encode_sequence_with_width(ctx: &mut JitContext, elem: &ValueShape, width: usize, elements: &[Value]) -> Option<ArenaVec<u64>> {
    let words = elements.len().checked_mul(width).or_else(|| { ctx.fault = FAULT_MEMORY; None })?;
    let mut data = vec::try_alloc_words(ctx, words)?;
    match elem {
        ValueShape::U64 => for item in elements {
            let Value::U64(v) = item else { return None };
            data.push(*v);
        },
        ValueShape::I64 => for item in elements {
            let Value::I64(v) = item else { return None };
            data.push(*v as u64);
        },
        ValueShape::Bool => for item in elements {
            let Value::Bool(v) = item else { return None };
            data.push(u64::from(*v));
        },
        ValueShape::Char => for item in elements {
            let Value::Char(v) = item else { return None };
            data.push(u64::from(*v as u32));
        },
        ValueShape::Float(FloatKind::F64) => for item in elements {
            let Value::Float(FloatValue::F64(bits)) = item else { return None };
            data.push(*bits);
        },
        ValueShape::Float(FloatKind::F32) => for item in elements {
            let Value::Float(FloatValue::F32(bits)) = item else { return None };
            data.push(u64::from(*bits));
        },
        ValueShape::Atom => for item in elements {
            let Value::Atom(atom) = item else { return None };
            data.push(atom.raw());
        },
        ValueShape::Narrow(kind) if kind.signed() => for item in elements {
            let Value::I64(v) = item else { return None };
            if !kind.contains(i128::from(*v)) { return None; }
            data.push(*v as u64);
        },
        ValueShape::Narrow(kind) => for item in elements {
            let Value::U64(v) = item else { return None };
            if !kind.contains(i128::from(*v)) { return None; }
            data.push(*v);
        },
        _ => for item in elements { encode_entry_value(ctx, elem, item, &mut data)?; },
    }
    Some(data)
}

fn encode_entry_value(
    ctx: &mut JitContext,
    shape: &ValueShape,
    value: &Value,
    out: &mut impl SlotBuffer,
) -> Option<()> {
    match (shape, value) {
        (ValueShape::Binary, Value::Bytes(bytes)) => {
            if !map::check_mem(ctx, bytes.len()) { return None; }
            out.push(binary::push_view(ctx, binary::CowBinary::from_shared(bytes))?);
            Some(())
        }
        (ValueShape::Text | ValueShape::HeapText, Value::Text(s)) => {
            if !map::check_mem(ctx, s.len()) { return None; }
            if ctx.allow_borrowed_entry_texts && ctx.borrowed_texts_len < ctx.borrowed_texts.len() {
                let idx = ctx.borrowed_texts_len;
                ctx.borrowed_texts[idx] = BorrowedText { ptr: s.as_ptr(), len: s.len() };
                ctx.borrowed_texts_len = idx + 1;
                out.push(text::BORROWED_TEXT_TAG | (idx as u64));
                return Some(());
            }
            let id = ctx.texts.push_str_slice(s);
            out.push(id);
            Some(())
        }
        (ValueShape::Vector(elem), Value::Vector { elements, capacity }) => {
            let (elem_slots, storage) = if let Some((stride, signed)) = packed_stride_info(elem) {
                (1usize, vec::alloc_packed_from_values(ctx, elem, stride, signed, elements)?)
            } else {
                let (es, data) = encode_sequence(ctx, elem, elements)?;
                (es, vec::VecStorage::Owned(data))
            };
            let elem_shape_id = register_runtime_clone_plan(ctx, elem);
            let max_len = shape.sequence_capacity_verified().unwrap_or(elements.len().max(1));
            let logical_cap = (*capacity).max(elements.len());
            let id = vec::push_vec(
                ctx,
                vec::JitVec {
                    elem_slots,
                    elem_shape_id,
                    max_len,
                    capacity: logical_cap,
                    data: storage,
                },
            );
            out.push(id);
            Some(())
        }
        (ValueShape::Array(elem, len), Value::Array(elements)) if is_inline_array(elem, *len) => {
            if elements.len() != *len {
                return None;
            }
            for item in elements {
                encode_entry_value(ctx, elem, item, out)?;
            }
            Some(())
        }
        (ValueShape::Slice(elem), Value::Slice(elements)) => {
            if elements.is_empty() {
                out.push(u64::MAX);
                out.push(0);
                return Some(());
            }
            let meta = pack_slice_meta(0, elements.len())?;
            let (elem_slots, storage) = if let Some((stride, signed)) = packed_stride_info(elem) {
                let st = vec::alloc_packed_from_values(ctx, elem, stride, signed, elements)?;
                let frozen = match st {
                    vec::VecStorage::PackedOwned { buf, elem_len, stride, signed } => {
                        vec::VecStorage::PackedShared {
                            buf: std::sync::Arc::new(buf),
                            start_elem: 0,
                            end_elem: elem_len,
                            stride,
                            signed,
                        }
                    }
                    other => other,
                };
                (1usize, frozen)
            } else {
                let (es, data) = encode_sequence(ctx, elem, elements)?;
                let total_w = data.len();
                (
                    es,
                    vec::VecStorage::Shared {
                        buf: std::sync::Arc::new(data),
                        start: 0,
                        end: total_w,
                    },
                )
            };
            let elem_shape_id = register_runtime_clone_plan(ctx, elem);
            let max_len = shape.sequence_capacity_verified().unwrap_or(elements.len().max(1));
            let id = vec::push_vec(
                ctx,
                vec::JitVec {
                    elem_slots,
                    elem_shape_id,
                    max_len,
                    capacity: elements.len(),
                    data: storage,
                },
            );
            out.push(id);
            out.push(meta);
            Some(())
        }
        (ValueShape::Array(elem, _), Value::Array(elements)) => {
            let (elem_slots, storage) = if let Some((stride, signed)) = packed_stride_info(elem) {
                (1usize, vec::alloc_packed_from_values(ctx, elem, stride, signed, elements)?)
            } else {
                let (es, data) = encode_sequence(ctx, elem, elements)?;
                (es, vec::VecStorage::Owned(data))
            };
            let elem_shape_id = register_runtime_clone_plan(ctx, elem);
            let max_len = shape.sequence_capacity_verified().unwrap_or(elements.len().max(1));
            let id = vec::push_vec(
                ctx,
                vec::JitVec {
                    elem_slots,
                    elem_shape_id,
                    max_len,
                    capacity: elements.len(),
                    data: storage,
                },
            );
            out.push(id);
            Some(())
        }
        (ValueShape::Map(_), Value::Map(entries)) => {
            let (k_shape, v_shape) = shape.map_parts().ok()?;
            let k_slots = slot_count(k_shape)?;
            let v_slots = slot_count(v_shape)?;
            let max_len = shape.sequence_capacity_verified().unwrap_or_else(|_| celc_mir::sum_layout::max_container_items());
            let map = if !entries.is_empty() && k_slots == 1 {
                map::JitMap::Host {
                    shapes: std::sync::Arc::new((k_shape.clone(), v_shape.clone())),
                    key_slots: k_slots,
                    val_slots: v_slots,
                    max_len,
                    entries: Box::new(entries.clone()),
                }
            } else {
                materialize_host_map(ctx, k_shape, v_shape, k_slots, v_slots, max_len, entries)?
            };
            // Encoding the values may already have appended their nested maps.
            out.push(ctx.push_map(map));
            Some(())
        }
        (ValueShape::Struct { .. }, Value::Record(vals)) if is_json_shape(shape) => {
            let [Value::Text(s)] = vals.as_slice() else { return None };
            if !map::check_mem(ctx, s.len()) {
                return None;
            }
            let doc = json_tape::JsonTapeDoc::from_trusted_or_raw(s);
            if !map::check_mem(ctx, doc.approx_bytes().saturating_sub(s.len())) {
                return None;
            }
            out.push(ctx.jsons.push_handle(doc, 0)?);
            Some(())
        }
        (ValueShape::Struct { .. }, Value::Record(vals)) if is_heap_carrier(shape) => {
            let [field] = vals.as_slice() else { return None };
            out.push(host_heap::import(ctx, field)?);
            Some(())
        }
        (ValueShape::Struct { fields, .. }, Value::Record(vals)) => {
            if fields.len() != vals.len() {
                return None;
            }
            for ((_, fs), fv) in fields.iter().zip(vals.iter()) {
                encode_entry_value(ctx, fs, fv, out)?;
            }
            Some(())
        }
        (ValueShape::Option(inner), Value::None) => {
            let total_payload = slot_count(inner)?;
            if has_u64_max_niche(inner) {
                out.push(u64::MAX);
            } else if is_niche_bool_option_inner(inner) {
                out.push(2);
            } else {
                out.push(0);
                for _ in 0..total_payload { out.push(0); }
            }
            Some(())
        }
        (ValueShape::Option(inner), Value::Some(v)) => {
            if has_u64_max_niche(inner) {
                encode_entry_value(ctx, inner, v, out)?;
            } else if is_niche_bool_option_inner(inner) {
                let Value::Bool(b) = v.as_ref() else { return None };
                out.push(u64::from(*b));
            } else {
                out.push(1);
                encode_entry_value(ctx, inner, v, out)?;
            }
            Some(())
        }
        (ValueShape::Result(ok, err), Value::Ok(v)) => {
            let max_payload = slot_count(ok)?.max(slot_count(err)?);
            out.push(0);
            let start = out.len();
            encode_entry_value(ctx, ok, v, out)?;
            while out.len() - start < max_payload { out.push(0); }
            Some(())
        }
        (ValueShape::Result(ok, err), Value::Err(v)) => {
            let max_payload = slot_count(ok)?.max(slot_count(err)?);
            out.push(1);
            let start = out.len();
            encode_entry_value(ctx, err, v, out)?;
            while out.len() - start < max_payload { out.push(0); }
            Some(())
        }
        (ValueShape::Enum { variants, .. }, Value::Variant { tag, payload }) => {
            let max_payload = slot_count(shape)? - 1;
            let (_, payload_shape) = variants.get(*tag as usize)?;
            out.push(u64::from(*tag));
            let start = out.len();
            match (payload_shape, payload) {
                (Some(ps), Some(pv)) => {
                    if is_enum_cold_payload_in(variants, ps) {
                        let w = slot_count(ps)?;
                        let mut data = vec::try_alloc_words(ctx, w)?;
                        encode_entry_value(ctx, ps, pv, &mut data)?;
                        if data.len() != w {
                            return None;
                        }
                        let elem_shape_id = register_runtime_clone_plan(ctx, ps);
                        let id = vec::push_vec(
                            ctx,
                            vec::JitVec {
                                elem_slots: w,
                                elem_shape_id,
                                max_len: 1,
                                capacity: 1,
                                data: vec::VecStorage::Owned(data),
                            },
                        );
                        out.push(id);
                    } else {
                        encode_entry_value(ctx, ps, pv, out)?;
                    }
                }
                (None, None) => {}
                _ => return None,
            }
            while out.len() - start < max_payload { out.push(0); }
            Some(())
        }
        _ => encode_value(shape, value, out),
    }
}


fn encode_pure_scalar(shape: &ValueShape, value: &Value) -> Option<u64> {
    match (shape, value) {
        (ValueShape::I64, Value::I64(v)) => Some(*v as u64),
        (ValueShape::U64, Value::U64(v)) => Some(*v),
        (ValueShape::Narrow(k), Value::I64(v)) if k.signed() && k.contains(i128::from(*v)) => Some(*v as u64),
        (ValueShape::Narrow(k), Value::U64(v)) if !k.signed() && k.contains(i128::from(*v)) => Some(*v),
        (ValueShape::Bool, Value::Bool(v)) => Some(u64::from(*v)),
        (ValueShape::Char, Value::Char(v)) => Some(u64::from(*v as u32)),
        (ValueShape::Atom, Value::Atom(name)) => Some(name.raw()),
        (ValueShape::Float(FloatKind::F32), Value::Float(FloatValue::F32(b))) => Some(u64::from(*b)),
        (ValueShape::Float(FloatKind::F64), Value::Float(FloatValue::F64(b))) => Some(*b),
        _ => None,
    }
}

#[allow(dead_code)]
fn decode_scalar_key(shape: &ValueShape, slot: u64) -> Option<Value> {
    match shape {
        ValueShape::I64 => Some(Value::I64(slot as i64)),
        ValueShape::U64 => Some(Value::U64(slot)),
        ValueShape::Narrow(k) if k.signed() => {
            let v = slot as i64;
            k.contains(i128::from(v)).then_some(Value::I64(v))
        }
        ValueShape::Narrow(k) => k.contains(i128::from(slot)).then_some(Value::U64(slot)),
        ValueShape::Bool => Some(Value::Bool(slot != 0)),
        ValueShape::Char => char::from_u32(u32::try_from(slot).ok()?).map(Value::Char),
        ValueShape::Atom => Some(Value::Atom(lookup_atom(slot)?)),
        ValueShape::Float(FloatKind::F32) => Some(Value::Float(FloatValue::F32(slot as u32))),
        ValueShape::Float(FloatKind::F64) => Some(Value::Float(FloatValue::F64(slot))),
        _ => None,
    }
}

fn materialize_host_map(
    ctx: &mut JitContext,
    k_shape: &ValueShape,
    v_shape: &ValueShape,
    k_slots: usize,
    v_slots: usize,
    max_len: usize,
    entries: &celc_mir::ordered_map::OrderedMap,
) -> Option<map::JitMap> {
    if k_slots == 1 && v_slots == 1 {
        let mut hm = map::ScalarTable::new();
        if !hm.reserve_slots(entries.len(), 0, &mut ctx.heap_bytes, ctx.max_memory_bytes) {
            ctx.fault = FAULT_MEMORY;
            return None;
        }
        let mut ks = Vec::with_capacity(1);
        let mut vs = Vec::with_capacity(1);
        for (k, v) in entries {
            let k_slot = if let Some(s) = encode_pure_scalar(k_shape, k) {
                s
            } else {
                ks.clear();
                encode_map_key(ctx, k_shape, k, &mut ks)?;
                ks[0]
            };
            let v_slot = if let Some(s) = encode_pure_scalar(v_shape, v) {
                s
            } else {
                vs.clear();
                encode_entry_value(ctx, v_shape, v, &mut vs)?;
                vs[0]
            };
            hm.insert(k_slot, v_slot);
        }
        hm.sync_flat();
        let val_shape_id = register_runtime_clone_plan(ctx, v_shape);
        Some(map::JitMap::Scalar { max_len, val_shape_id, entries: std::sync::Arc::new(hm) })
    } else {
        let mut hm = map::OrderedTable::new();
        let owned_words = k_slots.saturating_mul(2).saturating_add(v_slots);
        if !hm.reserve_slots(entries.len(), owned_words, &mut ctx.heap_bytes, ctx.max_memory_bytes) {
            ctx.fault = FAULT_MEMORY;
            return None;
        }
        let mut val_pool = ArenaVec::new_in(Arena);
        if v_slots > 4 && val_pool.try_reserve(entries.len().saturating_mul(v_slots)).is_err() {
            ctx.fault = FAULT_MEMORY;
            return None;
        }
        for (k, v) in entries {
            let (mut ks, mut vs) = (Vec::with_capacity(k_slots), Vec::with_capacity(v_slots));
            encode_map_key(ctx, k_shape, k, &mut ks)?;
            encode_entry_value(ctx, v_shape, v, &mut vs)?;
            let v_slot = map::SmallSlots::from_slice_in_pool(&vs, &mut val_pool);
            hm.insert(map::SmallSlots::from_slice(&ks), v_slot);
        }
        let val_shape_id = register_runtime_clone_plan(ctx, v_shape);
        Some(map::JitMap::Multi {
            key_slots: k_slots,
            val_slots: v_slots,
            max_len,
            val_shape_id,
            entries: std::sync::Arc::new(map::MultiTable::from_table_with_pool(hm, val_pool, v_slots)),
        })
    }
}

fn encode_map_key(ctx: &mut JitContext, shape: &ValueShape, key: &Value, out: &mut Vec<u64>) -> Option<()> {
    match (shape, key) {
        (ValueShape::HeapText, Value::Text(s)) => {
            let handle = map::string_key_id(ctx, map::KeySource::Host(s), true)?;
            out.push(handle);
            Some(())
        }
        (ValueShape::Array(elem, len), Value::Array(values))
            if is_inline_array(elem, *len) && values.len() == *len =>
        {
            for v in values {
                encode_map_key(ctx, elem, v, out)?;
            }
            Some(())
        }
        (ValueShape::Struct { fields, .. }, Value::Record(values)) if fields.len() == values.len() => {
            for ((_, fs), v) in fields.iter().zip(values.iter()) {
                encode_map_key(ctx, fs, v, out)?;
            }
            Some(())
        }
        _ => encode_value(shape, key, out),
    }
}

fn decode_map_key_with_len(ctx: &JitContext, shape: &ValueShape, slots: &[u64]) -> Option<(Value, usize)> {
    match shape {
        ValueShape::HeapText => {
            let s = map::resolve_map_key_str(ctx, *slots.first()?)?;
            Some((Value::Text(s.to_owned()), 1))
        }
        ValueShape::Array(elem, len) if is_inline_array(elem, *len) => {
            let mut cursor = 0usize;
            let mut out = Vec::with_capacity(*len);
            for _ in 0..*len {
                let (v, used) = decode_map_key_with_len(ctx, elem, &slots[cursor..])?;
                cursor += used;
                out.push(v);
            }
            Some((Value::Array(out), cursor))
        }
        ValueShape::Struct { fields, .. } => {
            let mut cursor = 0usize;
            let mut out = Vec::with_capacity(fields.len());
            for (_, fs) in fields {
                let (v, used) = decode_map_key_with_len(ctx, fs, &slots[cursor..])?;
                cursor += used;
                out.push(v);
            }
            Some((Value::Record(out), cursor))
        }
        _ => decode_entry_value(ctx, shape, slots),
    }
}

fn decode_map_key(ctx: &JitContext, shape: &ValueShape, slots: &[u64]) -> Option<Value> {
    decode_map_key_with_len(ctx, shape, slots).map(|(key, _)| key)
}

fn decode_entry_value(
    ctx: &JitContext,
    shape: &ValueShape,
    slots: &[u64],
) -> Option<(Value, usize)> {
    celc_mir::perf_telemetry::record_decode_entry_value("host_top_level_entry");
    match shape {
        ValueShape::Struct { .. } if is_json_shape(shape) => {
            let sub = json_tape::resolve_raw(ctx, *slots.first()?)?;
            Some((Value::Record(vec![Value::Text(sub.to_owned())]), 1))
        }
        ValueShape::Struct { .. } if is_heap_carrier(shape) => {
            let field = host_heap::export(ctx, *slots.first()?)?;
            Some((Value::Record(vec![field]), 1))
        }
        ValueShape::Binary => {
            let idx = *slots.first()? as usize;
            let bin = ctx.binaries.get(idx)?;
            let bytes = match (bin, ctx.binary_headers.get(idx)) {
                (binary::CowBinary::Inline { buf, .. }, Some(hdr))
                    if (hdr.len as usize) <= binary::INLINE_BIN_CAP =>
                {
                    celc_mir::sum_layout::SharedBytes::from(unsafe {
                        buf.as_slice(hdr.len as usize)
                    })
                }
                _ => bin.to_shared_bytes(),
            };
            Some((Value::Bytes(bytes), 1))
        }
        ValueShape::Text | ValueShape::HeapText => {
            let s = text::resolve_str(ctx, *slots.first()?)?.to_owned();
            Some((Value::Text(s), 1))
        }
        ValueShape::Array(elem, len) if is_inline_array(elem, *len) => {
            let mut cursor = 0usize;
            let mut out = Vec::with_capacity(*len);
            for _ in 0..*len {
                let (v, used) = decode_entry_value(ctx, elem, &slots[cursor..])?;
                cursor += used;
                out.push(v);
            }
            Some((Value::Array(out), cursor))
        }
        ValueShape::Slice(elem) => {
            let w0 = *slots.first()?;
            let w1 = *slots.get(1)?;
            let (start, slen) = unpack_slice_meta(w1);
            if slen == 0 {
                return Some((Value::Slice(Vec::new()), 2));
            }
            if w0 == u64::MAX {
                return None;
            }
            let idx = usize::try_from(w0).ok()?;
            let v = ctx.vecs.get(idx)?;
            let vlen = ctx.vec_headers.get(idx).map_or(v.len(), |h| h.len as usize);
            let end = start.checked_add(slen)?;
            if end > vlen {
                return None;
            }
            let elements: Vec<Value> = if v.data.is_packed() {
                if end > v.data.readable_cap() {
                    return None;
                }
                let mut result = Vec::with_capacity(slen);
                match elem.as_ref() {
                    ValueShape::Narrow(kind) if kind.signed() => {
                        for i in start..end {
                            result.push(Value::I64(v.data.read_packed_elem(i)? as i64));
                        }
                    }
                    ValueShape::Narrow(_) => {
                        for i in start..end {
                            result.push(Value::U64(v.data.read_packed_elem(i)?));
                        }
                    }
                    ValueShape::Float(FloatKind::F32) => {
                        for i in start..end {
                            result.push(Value::Float(FloatValue::F32(v.data.read_packed_elem(i)? as u32)));
                        }
                    }
                    ValueShape::Char => {
                        for i in start..end {
                            result.push(Value::Char(char::from_u32(v.data.read_packed_elem(i)? as u32)?));
                        }
                    }
                    _ => return None,
                }
                result
            } else {
                let end_words = end.checked_mul(v.elem_slots)?;
                let start_words = start.checked_mul(v.elem_slots)?;
                if end_words > v.data.readable_cap() {
                    return None;
                }
                let all_words = unsafe { std::slice::from_raw_parts(v.data.as_ptr(), end_words) };
                let words = &all_words[start_words..end_words];
                let mut result = Vec::with_capacity(slen);
                for child in words.chunks_exact(v.elem_slots) {
                    result.push(decode_entry_value(ctx, elem, child)?.0);
                }
                result
            };
            Some((Value::Slice(elements), 2))
        }
        ValueShape::Vector(elem) | ValueShape::Array(elem, _) => {
            let idx = *slots.first()? as usize;
            let v = ctx.vecs.get(idx)?;
            let vlen = ctx.vec_headers.get(idx).map_or(v.len(), |h| h.len as usize);
            let elements: Vec<Value> = if v.data.is_packed() {
                if vlen > v.data.readable_cap() {
                    return None;
                }
                let mut result = Vec::with_capacity(vlen);
                match elem.as_ref() {
                    ValueShape::Narrow(kind) if kind.signed() => {
                        for i in 0..vlen {
                            result.push(Value::I64(v.data.read_packed_elem(i)? as i64));
                        }
                    }
                    ValueShape::Narrow(_) => {
                        for i in 0..vlen {
                            result.push(Value::U64(v.data.read_packed_elem(i)?));
                        }
                    }
                    ValueShape::Float(FloatKind::F32) => {
                        for i in 0..vlen {
                            result.push(Value::Float(FloatValue::F32(v.data.read_packed_elem(i)? as u32)));
                        }
                    }
                    ValueShape::Char => {
                        for i in 0..vlen {
                            result.push(Value::Char(char::from_u32(v.data.read_packed_elem(i)? as u32)?));
                        }
                    }
                    _ => return None,
                }
                result
            } else {
                let total_words = vlen.checked_mul(v.elem_slots)?;
                if total_words > v.data.readable_cap() {
                    return None;
                }
                let words = unsafe { std::slice::from_raw_parts(v.data.as_ptr(), total_words) };
                match elem.as_ref() {
                    ValueShape::U64 => words.iter().copied().map(Value::U64).collect(),
                    ValueShape::I64 => words.iter().map(|&n| Value::I64(n as i64)).collect(),
                    ValueShape::Bool => words.iter().map(|&n| Value::Bool(n != 0)).collect(),
                    ValueShape::Float(FloatKind::F64) => words.iter().map(|&n| Value::Float(FloatValue::F64(n))).collect(),
                    ValueShape::Float(FloatKind::F32) => words.iter().map(|&n| Value::Float(FloatValue::F32(n as u32))).collect(),
                    ValueShape::Char => {
                        let mut result = Vec::with_capacity(vlen);
                        for &n in words {
                            result.push(Value::Char(char::from_u32(u32::try_from(n).ok()?)?));
                        }
                        result
                    }
                    ValueShape::Atom => {
                        let mut result = Vec::with_capacity(vlen);
                        for &n in words {
                            result.push(Value::Atom(lookup_atom(n)?));
                        }
                        result
                    }
                    ValueShape::Narrow(kind) if kind.signed() => words.iter().map(|&n| Value::I64(n as i64)).collect(),
                    ValueShape::Narrow(_) => words.iter().copied().map(Value::U64).collect(),
                    _ => {
                        let mut result = Vec::with_capacity(vlen);
                        for child in words.chunks_exact(v.elem_slots) {
                            result.push(decode_entry_value(ctx, elem, child)?.0);
                        }
                        result
                    }
                }
            };
            let value = match shape {
                ValueShape::Vector(_) => Value::Vector { capacity: v.cap_elems().max(elements.len()), elements: elements.into() },
                ValueShape::Array(..) => Value::Array(elements),
                _ => Value::Slice(elements),
            };
            Some((value, 1))
        }
        ValueShape::Map(_) => {
            let (k_shape, v_shape) = shape.map_parts().ok()?;
            let m = ctx.maps.get(*slots.first()? as usize)?;
            match m {
                map::JitMap::Host { entries, .. } => Some((Value::Map((**entries).clone()), 1)),
                map::JitMap::Scalar { entries: hm, .. } => {
                    let map = celc_mir::ordered_map::OrderedMap::try_from_unique_iter(
                        hm.len(),
                        hm.iter().map(|(k, v)| {
                            let kv = decode_map_key(ctx, k_shape, &[*k])?;
                            let (vv, _) = decode_entry_value(ctx, v_shape, &[*v])?;
                            Some((kv, vv))
                        }),
                    )?;
                    Some((Value::Map(map), 1))
                }
                map::JitMap::ScalarPersistent { entries: hm, .. } => {
                    let map = celc_mir::ordered_map::OrderedMap::try_from_unique_iter(
                        hm.len(),
                        hm.iter().map(|(k, v)| {
                            let kv = decode_map_key(ctx, k_shape, &[*k])?;
                            let (vv, _) = decode_entry_value(ctx, v_shape, &[*v])?;
                            Some((kv, vv))
                        }),
                    )?;
                    Some((Value::Map(map), 1))
                }
                map::JitMap::Multi { entries: hm, .. } => {
                    let map = celc_mir::ordered_map::OrderedMap::try_from_unique_iter(
                        hm.len(),
                        hm.iter().map(|(k, v)| {
                            let kv = decode_map_key(ctx, k_shape, k)?;
                            let (vv, _) = decode_entry_value(ctx, v_shape, v)?;
                            Some((kv, vv))
                        }),
                    )?;
                    Some((Value::Map(map), 1))
                }
            }
        }
        ValueShape::Struct { fields, .. } => {
            let mut cursor = 0;
            let mut out = Vec::with_capacity(fields.len());
            for (_, fs) in fields {
                let (v, used) = decode_entry_value(ctx, fs, &slots[cursor..])?;
                cursor += used;
                out.push(v);
            }
            Some((Value::Record(out), cursor))
        }
        ValueShape::Option(inner) => {
            let width = slot_count(shape)?;
            if has_u64_max_niche(inner) {
                let raw = *slots.first()?;
                if raw == u64::MAX {
                    return Some((Value::None, 1));
                }
                let (v, _) = decode_entry_value(ctx, inner, &slots[..1])?;
                return Some((Value::Some(Box::new(v)), 1));
            }
            if is_niche_bool_option_inner(inner) {
                let raw = *slots.first()? as u8;
                let val = match raw {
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
                let (v, _) = decode_entry_value(ctx, inner, &slots[1..])?;
                Value::Some(Box::new(v))
            };
            Some((val, width))
        }
        ValueShape::Result(ok, err) => {
            let width = slot_count(shape)?;
            let tag = *slots.first()? as u8;
            let val = if tag == 0 {
                let (v, _) = decode_entry_value(ctx, ok, &slots[1..])?;
                Value::Ok(Box::new(v))
            } else {
                let (v, _) = decode_entry_value(ctx, err, &slots[1..])?;
                Value::Err(Box::new(v))
            };
            Some((val, width))
        }
        ValueShape::Enum { variants, .. } => {
            let width = slot_count(shape)?;
            let tag = u32::try_from(*slots.first()?).ok()?;
            let (_, pshape) = variants.get(tag as usize)?;
            let payload = match pshape {
                Some(ps) => {
                    if is_enum_cold_payload_in(variants, ps) {
                        let idx = *slots.get(1)? as usize;
                        let v = ctx.vecs.get(idx)?;
                        let w = slot_count(ps)?;
                        if w > v.data.readable_cap() {
                            return None;
                        }
                        let words = unsafe { std::slice::from_raw_parts(v.data.as_ptr(), w) };
                        Some(Box::new(decode_entry_value(ctx, ps, words)?.0))
                    } else {
                        Some(Box::new(decode_entry_value(ctx, ps, &slots[1..])?.0))
                    }
                }
                None => None,
            };
            Some((Value::Variant { tag, payload }, width))
        }
        _ => decode_value(shape, slots),
    }
}

#[cfg(test)]
pub(crate) fn with_test_ctx<R>(f: impl FnOnce(&mut JitContext<'_>) -> R) -> R {
    let mut frames = HashMap::new();
    frames.insert("test", 4096usize);
    let stack_plans = stack::StackPlan::for_entries(&HashMap::new(), &frames);
    let stack_plan = &stack_plans["test"];
    let cancel = AtomicBool::new(false);
    let mut arg_slots = vec![0u64; 16];
    let mut ret_slots = vec![0u64; 16];
    let mut vec_tmp = vec![0u64; 16];
    let mut map_key_tmp = vec![0u64; 16];
    let binaries = binary::BinaryPool::new();
    let mut binary_headers = Vec::new();
    let mut binary_caps = Vec::new();
    let vecs = Vec::new();
    let mut vec_headers = Vec::new();
    let maps = Vec::new();
    let mut map_scalar_headers = Vec::new();
    let heap_cells = heap_cells::Cells::new();
    let mut ctx = JitContext {
        slice_fuel: 1_000_000,
        stack_floor: 0,
        stack_plan,
        max_depth: 256,
        peak_depth: 256,
        fault: FAULT_NONE,
        _pad: 0,
        fuel_used: 0,
        quantum_limit: 1_000_000,
        slice_granted: 1_000_000,
        cancel_ptr: &cancel as *const AtomicBool,
        has_deadline: false,
        deadline: Instant::now(),
        arg_slots: slots::Slots::from(arg_slots.as_mut_slice()),
        ret_slots: slots::Slots::from(ret_slots.as_mut_slice()),
        wide_tmp: [0; 2],
        vec_tmp: slots::Slots::from(vec_tmp.as_mut_slice()),
        map_key_tmp: slots::Slots::from(map_key_tmp.as_mut_slice()),
        binaries,
        binary_headers_ptr: binary_headers.as_mut_ptr(),
        binary_headers,
        binary_caps_ptr: binary_caps.as_mut_ptr(),
        binary_caps,
        pinned_binary_buffers: Vec::new(),
        vec_headers_ptr: vec_headers.as_mut_ptr(),
        vecs,
        vec_headers,
        map_scalar_headers_ptr: map_scalar_headers.as_mut_ptr(),
        maps,
        map_scalar_headers,
        recycled_multi_map: None,
        recycled_vec: None,
        heap_inline_ptr: std::ptr::null_mut(),
        heap_meta_ptr: std::ptr::null_mut(),
        heap_cells_cap: 0,
        heap_pure_cap: 0,
        heap_cells,
        heap_cells_len: 0,
        heap_pure_prefix: 0,
        heap_pure_base_len: 0,
        cons_cells_ptr: &heap_cells::EMPTY_CONS_SENTINEL as *const [u64; 2] as *mut [u64; 2],
        cons_bytes_len: 16,
        cons_bytes_cap: 0,
        cons_bytes_base: 16,
        scratch_vec_handle: u64::MAX,
        scratch_vec_slots: 0,
        scratch_vec_handle2: u64::MAX,
        scratch_vec_slots2: 0,
        heap_cell_words: ArenaVec::new_in(Arena),
        host_cells: Vec::new(),
        host_vm_cells: std::collections::HashMap::new(),
            term_nodes: ArenaVec::new_in(Arena),
            term_nodes_ptr: std::ptr::null(),
            term_nodes_len: 0,
            jsons: json_tape::JsonArena::new(),
        host_cells_ptr: std::ptr::null_mut(),
        host_cells_len: 0,
        host_cells_cap: 0,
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
        text_fast_handle: u64::MAX,
        text_fast_ptr: std::ptr::null_mut(),
        text_fast_len: 0,
        text_fast_cap: 0,
        map_strings: map::FastIndexSet::default(),
        string_key_cache: [None; map::KEY_CACHE_SIZE],
            text_map_ords: arena::ArenaVec::new_in(arena::Arena),
            last_text_clone: (u32::MAX, u32::MAX),
        output: Vec::new(),
        max_output_bytes: 16 * 1024 * 1024,
        heap_bytes: 0,
        max_memory_bytes: 64 * 1024 * 1024,
        codec_error: None,
        peak_heap_bytes: 0,
        scalar_next_depth: 0,
        scalar_peak_bytes: 0,
        table_point_host: None,
        cached_table: None,
        cached_table_id: 0,
        table_slot_cell: None,
        pdict_cell: None,
        pdict_fast_ptr: std::ptr::null_mut(),
        pdict_slots_ptr: std::ptr::null_mut(),
        pdict_mask: 0,
        table_registry: None,
        atomic_cache_ptr: &EMPTY_ATOMIC_SLOT,
        atomic_cache_mask: 0,
        atomic_cache_slots: Vec::new(),
        atomic_cache_pins: Vec::new(),
        atomic_cache_populated: 0,
        last_atomic_miss_id: 0,
        call_rem_depth: 256,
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
        io_invocation: 0,
        io_ordinal: 0,
        io_version: 0,
        io_release: [0u8; 32],
        io_read_bin_slots: [None; 4],
        proc_ckpt_ptr: std::ptr::null_mut(),
        proc_ckpt_frames: std::ptr::null_mut(),
        proc_resume_site: 0,
        proc_ckpt_len: 0,
        stackless_proc_mode: false,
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
    f(&mut ctx)
}

#[cfg(test)]
pub(crate) fn compile_for_slim_test(prog: &[celc_mir::nested::Function], entry: &str) -> CompiledProgram {
    let root = prog.iter().find(|f| f.name == entry).expect("entry fn");
    CompiledProgram::compile(root, |name| prog.iter().find(|f| f.name == name)).expect("compile_for_slim_test")
}
