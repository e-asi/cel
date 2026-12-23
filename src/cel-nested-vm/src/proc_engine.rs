//! Stackless Resumable & Native-Fiber Cranelift-JIT Execution Engine over `cel-proc` (`C1M` Process Runtime).
//!
//! Bridges compiled `owned_async::Executable` segments and direct Cranelift inline host calls onto
//! `cel-proc`'s 320-byte cache-isolated `ProcessSlot`s, dual per-worker timing wheels (`recv_wheel`
//! 32B/node + `biz_wheel` 96B/node), 4-state `call_epoch` Cache Line 0 fast sync-reply slot, and
//! decentralized Erlang 4-signal engine.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cel_code_lifetime::CodeImage;
use cel_proc::{
    CallPoll, Envelope, EnvelopeKind, ExitReason, MonitorRef, Pid, ProcConfig, ProcContext,
    ProcHandle, ProcRuntime, StepOutcome, Timeout, TimerRef, TIMEOUT_INFINITY,
};
use celc_actor::proc_lower as pl;
use celc_async_mir::builtins;
use celc_async_mir::owned::OwnedProgram;
use celc_mir::atom::AtomId;
use celc_mir::sum_layout::{
    FloatKind, FloatValue, NarrowInt, SharedBytes, SharedVec, Value, ValueShape,
};
use celc_parser::{proc_syntax as ps, Item, Program};

use crate::cranelift_jit::proc_stackless::{
    build_initial_heap_from_values, run_stackless_proc_turn, ActorJitHeap, FastMsgPlan,
    ProcJitWordCodec,
    SavedCkptFrame, SingleFrameCkptIo, StacklessProcTable, StacklessTurnExit, StacklessWakeup,
    UnboxedProcMsg,
};
use crate::owned_async::{
    self, AwaitTicket, DirectArgs, DirectSendHost, Executable, Frame, Options as FrameOptions,
    Poll, ProcFastOp, ProcInlineOutcome, ProcPolymorphicKind, ProcWordsOutcome,
};
use crate::Fault;

const BASE_TAG_MASK: u32 = 0x3FFF_FFFF;
const UNBOXED_TAG_BIT: u32 = 0x4000_0000;
const MANAGED_TAG_BIT: u32 = 0x8000_0000;
const ROOT_MAIN_ENTRY_IDX: u16 = u16::MAX;

static LAST_C1M_FALLBACK_SPAWNS: AtomicU64 = AtomicU64::new(0);
static LAST_C1M_FALLBACK_MESSAGES: AtomicU64 = AtomicU64::new(0);

/// Returns `(fallback_spawns, fallback_messages)` observed in the most recent `execute_prepared` run.
/// Commercial zero-fallback invariant: both counters MUST remain `0` across all supported `.cer` workloads.
pub fn last_c1m_fallback_counts() -> (u64, u64) {
    (
        LAST_C1M_FALLBACK_SPAWNS.load(Ordering::Acquire),
        LAST_C1M_FALLBACK_MESSAGES.load(Ordering::Acquire),
    )
}

/// 40-byte trivial-drop (`Copy`) inline message carrier stored directly in `Envelope.payload[0..40]`
/// with **0 heap allocations**.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct InlineWords40([u64; 5]);

/// 24-byte trivial-drop (`Copy`) inline sync-reply carrier stored directly in Cache Line 0's
/// `ProcessSlot.fast_reply: [u64; 3]` with **0 `MsgNode` and 0 heap allocations**.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct InlineReply24([u64; 3]);

#[derive(Clone, Debug)]
enum ProcOpMeta {
    Send {
        tag32: u32,
        fixed_words: Option<usize>,
        fast_plan: Option<FastMsgPlan>,
        slot_words: usize,
        shape: Arc<ValueShape>,
    },
    SendAfter {
        tag32: u32,
        fixed_words: Option<usize>,
        slot_words: usize,
        shape: Arc<ValueShape>,
    },
    RecvTryPeek {
        tag32: u32,
        fixed_words: Option<usize>,
        slot_words: usize,
        shape: Arc<ValueShape>,
    },
    RecvTake {
        tag32: u32,
        fixed_words: Option<usize>,
        slot_words: usize,
        shape: Arc<ValueShape>,
    },
    RecvWaitTake {
        tag32: u32,
        fixed_words: Option<usize>,
        slot_words: usize,
        is_opt: bool,
        wait_op_idx: u32,
        shape: Arc<ValueShape>,
    },
    GsCall {
        req_tag32: u32,
        req_fixed_words: Option<usize>,
        req_slot_words: usize,
        req_shape: Arc<ValueShape>,
        reply_tag32: u32,
        reply_fixed_words: Option<usize>,
        reply_slot_words: usize,
        reply_can_fast_24: bool,
        reply_shape: Arc<ValueShape>,
    },
    GsCast {
        tag32: u32,
        fixed_words: Option<usize>,
        slot_words: usize,
        shape: Arc<ValueShape>,
    },
    GsStageReply {
        tag32: u32,
        fixed_words: Option<usize>,
        slot_words: usize,
        shape: Arc<ValueShape>,
    },
    GsReplyTo {
        tag32: u32,
        fixed_words: Option<usize>,
        slot_words: usize,
        shape: Arc<ValueShape>,
    },
    GsTakeCall {
        tag32: u32,
        fixed_words: Option<usize>,
        slot_words: usize,
        req_shape: Arc<ValueShape>,
    },
    GsTakeCast {
        tag32: u32,
        fixed_words: Option<usize>,
        slot_words: usize,
        cast_shape: Arc<ValueShape>,
    },
    GsTakeInfoTerm {
        slot_words: usize,
        out_shape: Arc<ValueShape>,
    },
    GsTakeInfoTyped {
        tag32: u32,
        fixed_words: Option<usize>,
        slot_words: usize,
        info_shape: Arc<ValueShape>,
    },
}

struct FastOpSlot {
    digest: u64,
    kind: u8,
    occupied: bool,
    meta: Option<ProcOpMeta>,
}

struct FastOpTable {
    mask: usize,
    slots: Box<[FastOpSlot]>,
}

impl FastOpTable {
    fn from_op_meta(op_meta: &HashMap<String, ProcOpMeta>) -> Self {
        let cap = (op_meta.len().saturating_mul(2)).next_power_of_two().max(8);
        let mask = cap - 1;
        let mut slots: Vec<FastOpSlot> = (0..cap)
            .map(|_| FastOpSlot {
                digest: 0,
                kind: u8::MAX,
                occupied: false,
                meta: None,
            })
            .collect();
        for (name, meta) in op_meta {
            if let ProcFastOp::Polymorphic { kind, digest } = ProcFastOp::classify(name) {
                let k = kind as u8;
                let mut idx = (digest as usize) & mask;
                while slots[idx].occupied {
                    if slots[idx].digest == digest && slots[idx].kind == k {
                        break;
                    }
                    idx = (idx + 1) & mask;
                }
                slots[idx] = FastOpSlot {
                    digest,
                    kind: k,
                    occupied: true,
                    meta: Some(meta.clone()),
                };
            }
        }
        Self {
            mask,
            slots: slots.into_boxed_slice(),
        }
    }

    #[inline(always)]
    fn lookup(&self, kind: ProcPolymorphicKind, digest: u64) -> Option<&ProcOpMeta> {
        let k = kind as u8;
        let mut idx = (digest as usize) & self.mask;
        loop {
            let slot = unsafe { self.slots.get_unchecked(idx) };
            if !slot.occupied {
                return None;
            }
            if slot.digest == digest && slot.kind == k {
                return slot.meta.as_ref();
            }
            idx = (idx + 1) & self.mask;
        }
    }
}

#[derive(Clone)]
struct WaitTakeDesc {
    tag32: u32,
    fixed_words: Option<usize>,
    fast_plan: Option<FastMsgPlan>,
    slot_words: usize,
    is_opt: bool,
    shape: Arc<ValueShape>,
}

pub struct PreparedProcProgram {
    main_exec: Arc<Executable>,
    main_stackless_jit: Option<Arc<StacklessProcTable>>,
    spawn_exec: Option<Arc<Executable>>,
    spawn_oneshot_jit: Option<(Arc<crate::cranelift_jit::CompiledProgram>, Arc<str>)>,
    spawn_stackless_jit: Option<Arc<StacklessProcTable>>,
    result_shape: Option<ValueShape>,
    op_meta: Arc<HashMap<String, ProcOpMeta>>,
    fast_ops: Arc<FastOpTable>,
    wait_take_ops: Arc<Vec<WaitTakeDesc>>,
    image: Arc<CodeImage>,
}

impl PreparedProcProgram {
    pub fn result_shape(&self) -> Option<&ValueShape> {
        self.result_shape.as_ref()
    }

    pub fn compile(
        program: &Program,
        entry: &str,
        image: Arc<CodeImage>,
    ) -> Result<Self, String> {
        let mut ast = program.clone();
        let mut found_entry = false;
        for item in &mut ast.items {
            if let Item::Function(f) = item {
                if f.name == entry {
                    if !f.params.is_empty() || !f.type_params.is_empty() {
                        return Err("managed main must be parameterless and concrete".into());
                    }
                    f.is_async = true;
                    found_entry = true;
                }
            }
        }
        if !found_entry {
            return Err(format!("missing entry function `{entry}`"));
        }

        let main_owned =
            celc_async_mir::owned::lower_managed_program(&ast, entry).map_err(|e| e.0)?;
        validate_executable(&main_owned)?;
        let result_shape = main_owned.entry().result().cloned();
        let main_exec =
            Executable::prepare(Arc::new(main_owned)).map_err(|e| format!("{e:?}"))?;
        let main_stackless_jit = main_exec
            .entry_owned_plan()
            .and_then(|plan| StacklessProcTable::try_compile_main(plan));

        let has_spawn_entry = ast
            .items
            .iter()
            .any(|i| matches!(i, Item::Function(f) if f.name == pl::RUN_SPAWNED_ENTRY));
        let spawn_exec = if has_spawn_entry {
            let spawn_owned =
                celc_async_mir::owned::lower_managed_program(&ast, pl::RUN_SPAWNED_ENTRY)
                    .map_err(|e| e.0)?;
            validate_executable(&spawn_owned)?;
            Some(Executable::prepare(Arc::new(spawn_owned)).map_err(|e| format!("{e:?}"))?)
        } else {
            None
        };
        let spawn_oneshot_jit = spawn_exec
            .as_ref()
            .and_then(|exe| exe.direct_inline_host_acyclic_jit());
        let spawn_stackless_jit = spawn_exec
            .as_ref()
            .and_then(|exe| exe.entry_owned_plan())
            .and_then(|plan| StacklessProcTable::try_compile(plan));

        let mut recv_take_ty_by_hex: HashMap<&str, &celc_parser::Type> = HashMap::new();
        for item in &ast.items {
            if let Item::Function(f) = item {
                if let Some(hex) = f.name.strip_prefix(pl::RECV_TAKE_SPEC_PREFIX) {
                    if let Some(out) = &f.output {
                        recv_take_ty_by_hex.insert(hex, out);
                    }
                }
            }
        }
        let mut op_meta = HashMap::new();
        let mut wait_take_ops = Vec::new();
        for item in &ast.items {
            let Item::Function(f) = item else {
                continue;
            };
            if !ps::is_proc_intrinsic(&f.name) {
                continue;
            }
            if let Some(_hex) = f.name.strip_prefix(pl::SEND_SPEC_PREFIX) {
                if f.params.len() == 2 {
                    let shape = ValueShape::parse_with_defs(&f.params[1].ty, &ast.types)
                        .map_err(|e| e.0)?;
                    let slot_words = crate::cranelift_jit::slot_count(&shape).unwrap_or(0);
                    op_meta.insert(
                        f.name.clone(),
                        ProcOpMeta::Send {
                            tag32: shape_tag32(&shape),
                            fixed_words: fixed_word_len(&shape),
                            fast_plan: FastMsgPlan::analyze(&shape),
                            slot_words,
                            shape: Arc::new(shape),
                        },
                    );
                }
            } else if let Some(_hex) = f.name.strip_prefix(pl::SEND_AFTER_SPEC_PREFIX) {
                if f.params.len() == 3 {
                    let shape = ValueShape::parse_with_defs(&f.params[2].ty, &ast.types)
                        .map_err(|e| e.0)?;
                    let slot_words = crate::cranelift_jit::slot_count(&shape).unwrap_or(0);
                    op_meta.insert(
                        f.name.clone(),
                        ProcOpMeta::SendAfter {
                            tag32: shape_tag32(&shape),
                            fixed_words: fixed_word_len(&shape),
                            slot_words,
                            shape: Arc::new(shape),
                        },
                    );
                }
            } else if let Some(_hex) = f.name.strip_prefix(pl::RECV_TRY_PEEK_SPEC_PREFIX) {
                if let Some(out) = &f.output {
                    if let Some(inner_ty) = out.arguments.first() {
                        let shape = ValueShape::parse_with_defs(inner_ty, &ast.types)
                            .map_err(|e| e.0)?;
                        let slot_words = crate::cranelift_jit::slot_count(&shape).unwrap_or(0);
                        op_meta.insert(
                            f.name.clone(),
                            ProcOpMeta::RecvTryPeek {
                                tag32: shape_tag32(&shape),
                                fixed_words: fixed_word_len(&shape),
                                slot_words,
                                shape: Arc::new(shape),
                            },
                        );
                    }
                }
            } else if let Some(_hex) = f.name.strip_prefix(pl::RECV_TAKE_SPEC_PREFIX) {
                if let Some(out) = &f.output {
                    let shape =
                        ValueShape::parse_with_defs(out, &ast.types).map_err(|e| e.0)?;
                    let slot_words = crate::cranelift_jit::slot_count(&shape).unwrap_or(0);
                    op_meta.insert(
                        f.name.clone(),
                        ProcOpMeta::RecvTake {
                            tag32: shape_tag32(&shape),
                            fixed_words: fixed_word_len(&shape),
                            slot_words,
                            shape: Arc::new(shape),
                        },
                    );
                }
            } else if let Some(_hex) = f.name.strip_prefix(pl::RECV_WAIT_TAKE_SPEC_PREFIX) {
                if let Some(out) = &f.output {
                    let shape = Arc::new(
                        ValueShape::parse_with_defs(out, &ast.types).map_err(|e| e.0)?,
                    );
                    let tag32 = shape_tag32(&shape);
                    let fixed_words = fixed_word_len(&shape);
                    let slot_words = crate::cranelift_jit::slot_count(&shape).unwrap_or(0);
                    let wait_op_idx = wait_take_ops.len() as u32;
                    wait_take_ops.push(WaitTakeDesc {
                        tag32,
                        fixed_words,
                        fast_plan: FastMsgPlan::analyze(&shape),
                        slot_words,
                        is_opt: false,
                        shape: Arc::clone(&shape),
                    });
                    op_meta.insert(
                        f.name.clone(),
                        ProcOpMeta::RecvWaitTake {
                            tag32,
                            fixed_words,
                            slot_words,
                            is_opt: false,
                            wait_op_idx,
                            shape,
                        },
                    );
                }
            } else if let Some(hex) = f.name.strip_prefix(pl::RECV_WAIT_TAKE_OPT_SPEC_PREFIX) {
                let inner_opt = f
                    .output
                    .as_ref()
                    .and_then(|o| o.arguments.first())
                    .or_else(|| recv_take_ty_by_hex.get(hex).copied());
                if let Some(inner_ty) = inner_opt {
                    let shape = Arc::new(
                        ValueShape::parse_with_defs(inner_ty, &ast.types).map_err(|e| e.0)?,
                    );
                    let tag32 = shape_tag32(&shape);
                    let fixed_words = fixed_word_len(&shape);
                    let slot_words = crate::cranelift_jit::slot_count(&shape).unwrap_or(0);
                    let wait_op_idx = wait_take_ops.len() as u32;
                    wait_take_ops.push(WaitTakeDesc {
                        tag32,
                        fixed_words,
                        fast_plan: FastMsgPlan::analyze(&shape),
                        slot_words,
                        is_opt: true,
                        shape: Arc::clone(&shape),
                    });
                    op_meta.insert(
                        f.name.clone(),
                        ProcOpMeta::RecvWaitTake {
                            tag32,
                            fixed_words,
                            slot_words,
                            is_opt: true,
                            wait_op_idx,
                            shape,
                        },
                    );
                }
            } else if let Some(_hex) = f.name.strip_prefix(pl::GS_CALL_SPEC_PREFIX) {
                if f.params.len() == 3 {
                    if let Some(out) = &f.output {
                        if let Some(reply_ty) = out.arguments.first() {
                            let req_shape =
                                ValueShape::parse_with_defs(&f.params[1].ty, &ast.types)
                                    .map_err(|e| e.0)?;
                            let reply_shape =
                                ValueShape::parse_with_defs(reply_ty, &ast.types)
                                    .map_err(|e| e.0)?;
                            let req_fixed_words = fixed_word_len(&req_shape);
                            let req_slot_words =
                                crate::cranelift_jit::slot_count(&req_shape).unwrap_or(0);
                            let reply_fixed_words = fixed_word_len(&reply_shape);
                            let reply_slot_words =
                                crate::cranelift_jit::slot_count(&reply_shape).unwrap_or(0);
                            let reply_can_fast_24 =
                                reply_fixed_words.is_some_and(|n| n <= 3);
                            op_meta.insert(
                                f.name.clone(),
                                ProcOpMeta::GsCall {
                                    req_tag32: shape_tag32(&req_shape),
                                    req_fixed_words,
                                    req_slot_words,
                                    req_shape: Arc::new(req_shape),
                                    reply_tag32: shape_tag32(&reply_shape),
                                    reply_fixed_words,
                                    reply_slot_words,
                                    reply_can_fast_24,
                                    reply_shape: Arc::new(reply_shape),
                                },
                            );
                        }
                    }
                }
            } else if let Some(_hex) = f.name.strip_prefix(pl::GS_CAST_SPEC_PREFIX) {
                if f.params.len() == 2 {
                    let shape = ValueShape::parse_with_defs(&f.params[1].ty, &ast.types)
                        .map_err(|e| e.0)?;
                    let slot_words = crate::cranelift_jit::slot_count(&shape).unwrap_or(0);
                    op_meta.insert(
                        f.name.clone(),
                        ProcOpMeta::GsCast {
                            tag32: shape_tag32(&shape),
                            fixed_words: fixed_word_len(&shape),
                            slot_words,
                            shape: Arc::new(shape),
                        },
                    );
                }
            } else if let Some(_hex) = f.name.strip_prefix(pl::GS_STAGE_REPLY_SPEC_PREFIX) {
                if f.params.len() == 1 {
                    let shape = ValueShape::parse_with_defs(&f.params[0].ty, &ast.types)
                        .map_err(|e| e.0)?;
                    let slot_words = crate::cranelift_jit::slot_count(&shape).unwrap_or(0);
                    op_meta.insert(
                        f.name.clone(),
                        ProcOpMeta::GsStageReply {
                            tag32: shape_tag32(&shape),
                            fixed_words: fixed_word_len(&shape),
                            slot_words,
                            shape: Arc::new(shape),
                        },
                    );
                }
            } else if let Some(_hex) = f.name.strip_prefix(pl::GS_REPLY_TO_SPEC_PREFIX) {
                if f.params.len() == 3 {
                    let shape = ValueShape::parse_with_defs(&f.params[2].ty, &ast.types)
                        .map_err(|e| e.0)?;
                    let slot_words = crate::cranelift_jit::slot_count(&shape).unwrap_or(0);
                    op_meta.insert(
                        f.name.clone(),
                        ProcOpMeta::GsReplyTo {
                            tag32: shape_tag32(&shape),
                            fixed_words: fixed_word_len(&shape),
                            slot_words,
                            shape: Arc::new(shape),
                        },
                    );
                }
            } else if f.name.starts_with(pl::GS_TAKE_CALL_SPEC_PREFIX) {
                if let Some(out) = &f.output {
                    if let Some(req_ty) = out.arguments.first() {
                        let req_shape = ValueShape::parse_with_defs(req_ty, &ast.types)
                            .map_err(|e| e.0)?;
                        let slot_words = crate::cranelift_jit::slot_count(&req_shape).unwrap_or(0);
                        op_meta.insert(
                            f.name.clone(),
                            ProcOpMeta::GsTakeCall {
                                tag32: shape_tag32(&req_shape),
                                fixed_words: fixed_word_len(&req_shape),
                                slot_words,
                                req_shape: Arc::new(req_shape),
                            },
                        );
                    }
                }
            } else if f.name.starts_with(pl::GS_TAKE_CAST_SPEC_PREFIX) {
                if let Some(out) = &f.output {
                    let cast_shape =
                        ValueShape::parse_with_defs(out, &ast.types).map_err(|e| e.0)?;
                    let slot_words = crate::cranelift_jit::slot_count(&cast_shape).unwrap_or(0);
                    op_meta.insert(
                        f.name.clone(),
                        ProcOpMeta::GsTakeCast {
                            tag32: shape_tag32(&cast_shape),
                            fixed_words: fixed_word_len(&cast_shape),
                            slot_words,
                            cast_shape: Arc::new(cast_shape),
                        },
                    );
                }
            } else if f.name.starts_with(pl::GS_TAKE_INFO_TERM_SPEC_PREFIX) {
                let out_shape = match &f.output {
                    Some(out) => ValueShape::parse_with_defs(out, &ast.types).map_err(|e| e.0)?,
                    None => ValueShape::U64,
                };
                let slot_words = crate::cranelift_jit::slot_count(&out_shape).unwrap_or(2);
                op_meta.insert(
                    f.name.clone(),
                    ProcOpMeta::GsTakeInfoTerm {
                        slot_words,
                        out_shape: Arc::new(out_shape),
                    },
                );
            } else if let Some(hex) = f.name.strip_prefix(pl::GS_TAKE_INFO_TYPED_SPEC_PREFIX) {
                if let Some(out) = &f.output {
                    let _ = hex;
                    let info_shape =
                        ValueShape::parse_with_defs(out, &ast.types).map_err(|e| e.0)?;
                    let slot_words = crate::cranelift_jit::slot_count(&info_shape).unwrap_or(0);
                    op_meta.insert(
                        f.name.clone(),
                        ProcOpMeta::GsTakeInfoTyped {
                            tag32: shape_tag32(&info_shape),
                            fixed_words: fixed_word_len(&info_shape),
                            slot_words,
                            info_shape: Arc::new(info_shape),
                        },
                    );
                }
            }
        }

        let fast_ops = Arc::new(FastOpTable::from_op_meta(&op_meta));
        Ok(Self {
            main_exec,
            main_stackless_jit,
            spawn_exec,
            spawn_oneshot_jit,
            spawn_stackless_jit,
            result_shape,
            op_meta: Arc::new(op_meta),
            fast_ops,
            wait_take_ops: Arc::new(wait_take_ops),
            image,
        })
    }
}

fn validate_executable(prog: &OwnedProgram) -> Result<(), String> {
    for f in prog.functions().values() {
        for seg in f.segments() {
            if let celc_async_mir::owned::SegmentExit::Await { callee, .. } = &seg.exit {
                if !builtins::is_proc_intrinsic(callee)
                    && !builtins::is_builtin(callee)
                    && !matches!(
                        callee.as_str(),
                        "__cel_local_op_ref_ref_eq_0" | "__cel_local_op_ref_make_ref_0"
                    )
                    && !prog.functions().contains_key(callee)
                {
                    return Err(format!(
                        "C1M process runtime has no driver for async callee `{callee}`"
                    ));
                }
            }
        }
    }
    Ok(())
}

fn shape_tag32(shape: &ValueShape) -> u32 {
    use sha2::{Digest, Sha256};
    let repr = format!("{shape:?}");
    let d = Sha256::digest(repr.as_bytes());
    let raw = u32::from_le_bytes([d[0], d[1], d[2], d[3]]);
    (raw & BASE_TAG_MASK).max(1)
}

// ---------------------------------------------------------------------------
// Zero-Alloc Inline Word Codec (`<= 40B` Messages & `<= 24B` Fast Sync Replies)
// ---------------------------------------------------------------------------

fn fixed_word_len(shape: &ValueShape) -> Option<usize> {
    match shape {
        ValueShape::I64
        | ValueShape::U64
        | ValueShape::Narrow(_)
        | ValueShape::Float(_)
        | ValueShape::Bool
        | ValueShape::Char
        | ValueShape::Atom => Some(1),
        ValueShape::Struct { fields, .. } => {
            if crate::cranelift_jit::is_heap_carrier(shape) {
                return None;
            }
            let mut sum = 0usize;
            for (_, fshape) in fields {
                sum = sum.checked_add(fixed_word_len(fshape)?)?;
            }
            Some(sum)
        }
        ValueShape::Option(inner) => Some(1 + fixed_word_len(inner)?),
        ValueShape::Result(ok, err) => {
            let a = fixed_word_len(ok)?;
            let b = fixed_word_len(err)?;
            Some(1 + a.max(b))
        }
        ValueShape::Enum { variants, .. } => {
            let mut max_payload = 0usize;
            for (_, p) in variants {
                if let Some(ps) = p {
                    max_payload = max_payload.max(fixed_word_len(ps)?);
                }
            }
            Some(1 + max_payload)
        }
        _ => None,
    }
}

fn write_words(val: &Value, shape: &ValueShape, out: &mut [u64]) -> Option<usize> {
    match (val, shape) {
        (Value::I64(v), ValueShape::I64 | ValueShape::Narrow(_)) => {
            *out.first_mut()? = *v as u64;
            Some(1)
        }
        (Value::U64(v), ValueShape::U64 | ValueShape::Narrow(_)) => {
            *out.first_mut()? = *v;
            Some(1)
        }
        (Value::Bool(b), ValueShape::Bool) => {
            *out.first_mut()? = u64::from(*b);
            Some(1)
        }
        (Value::Char(c), ValueShape::Char) => {
            *out.first_mut()? = *c as u32 as u64;
            Some(1)
        }
        (Value::Atom(a), ValueShape::Atom) => {
            *out.first_mut()? = a.raw();
            Some(1)
        }
        (Value::Float(fv), ValueShape::Float(_)) => {
            *out.first_mut()? = match fv {
                FloatValue::F32(bits) => *bits as u64,
                FloatValue::F64(bits) => *bits,
            };
            Some(1)
        }
        (Value::Record(fields_val), ValueShape::Struct { fields, .. })
            if !crate::cranelift_jit::is_heap_carrier(shape) && fields_val.len() == fields.len() =>
        {
            let mut pos = 0usize;
            for (fv, (_, fs)) in fields_val.iter().zip(fields) {
                let used = write_words(fv, fs, out.get_mut(pos..)?)?;
                pos += used;
            }
            Some(pos)
        }
        (Value::None, ValueShape::Option(inner)) => {
            let total = 1 + fixed_word_len(inner)?;
            if out.len() < total {
                return None;
            }
            out[..total].fill(0);
            Some(total)
        }
        (Value::Some(inner_v), ValueShape::Option(inner_s)) => {
            let total = 1 + fixed_word_len(inner_s)?;
            if out.len() < total {
                return None;
            }
            out[..total].fill(0);
            out[0] = 1;
            write_words(inner_v, inner_s, &mut out[1..total])?;
            Some(total)
        }
        (Value::Ok(ok_v), ValueShape::Result(ok_s, err_s)) => {
            let total = 1 + fixed_word_len(ok_s)?.max(fixed_word_len(err_s)?);
            if out.len() < total {
                return None;
            }
            out[..total].fill(0);
            write_words(ok_v, ok_s, &mut out[1..total])?;
            Some(total)
        }
        (Value::Err(err_v), ValueShape::Result(ok_s, err_s)) => {
            let total = 1 + fixed_word_len(ok_s)?.max(fixed_word_len(err_s)?);
            if out.len() < total {
                return None;
            }
            out[..total].fill(0);
            out[0] = 1;
            write_words(err_v, err_s, &mut out[1..total])?;
            Some(total)
        }
        (Value::Variant { tag, payload }, ValueShape::Enum { variants, .. }) => {
            let total = fixed_word_len(shape)?;
            if out.len() < total {
                return None;
            }
            out[..total].fill(0);
            out[0] = *tag as u64;
            let (_, vshape_opt) = variants.get(*tag as usize)?;
            match (payload, vshape_opt) {
                (None, None) => Some(total),
                (Some(pv), Some(ps)) => {
                    write_words(pv, ps, &mut out[1..total])?;
                    Some(total)
                }
                _ => None,
            }
        }
        _ => None,
    }
}

fn read_words(words: &[u64], shape: &ValueShape) -> Option<(Value, usize)> {
    match shape {
        ValueShape::I64 => Some((Value::I64(*words.first()? as i64), 1)),
        ValueShape::U64 => Some((Value::U64(*words.first()?), 1)),
        ValueShape::Narrow(kind) => {
            let w = *words.first()?;
            let v = match kind {
                NarrowInt::I8 | NarrowInt::I16 | NarrowInt::I32 => Value::I64(w as i64),
                NarrowInt::U8 | NarrowInt::U16 | NarrowInt::U32 => Value::U64(w),
            };
            Some((v, 1))
        }
        ValueShape::Bool => Some((Value::Bool(*words.first()? != 0), 1)),
        ValueShape::Char => Some((Value::Char(char::from_u32(*words.first()? as u32)?), 1)),
        ValueShape::Atom => Some((Value::Atom(AtomId::from_raw(*words.first()?)?), 1)),
        ValueShape::Float(fk) => {
            let w = *words.first()?;
            let fv = match fk {
                FloatKind::F32 => FloatValue::F32(w as u32),
                FloatKind::F64 => FloatValue::F64(w),
            };
            Some((Value::Float(fv), 1))
        }
        ValueShape::Struct { fields, .. } => {
            if crate::cranelift_jit::is_heap_carrier(shape) {
                return None;
            }
            let mut pos = 0usize;
            let mut out = Vec::with_capacity(fields.len());
            for (_, fs) in fields {
                let (fv, used) = read_words(words.get(pos..)?, fs)?;
                pos += used;
                out.push(fv);
            }
            Some((Value::Record(out), pos))
        }
        ValueShape::Option(inner) => {
            let total = 1 + fixed_word_len(inner)?;
            if words.len() < total {
                return None;
            }
            if words[0] == 0 {
                Some((Value::None, total))
            } else {
                let (iv, _) = read_words(&words[1..total], inner)?;
                Some((Value::Some(Box::new(iv)), total))
            }
        }
        ValueShape::Result(ok_s, err_s) => {
            let total = 1 + fixed_word_len(ok_s)?.max(fixed_word_len(err_s)?);
            if words.len() < total {
                return None;
            }
            if words[0] == 0 {
                let (ov, _) = read_words(&words[1..total], ok_s)?;
                Some((Value::Ok(Box::new(ov)), total))
            } else {
                let (ev, _) = read_words(&words[1..total], err_s)?;
                Some((Value::Err(Box::new(ev)), total))
            }
        }
        ValueShape::Enum { variants, .. } => {
            let total = fixed_word_len(shape)?;
            if words.len() < total {
                return None;
            }
            let tag = words[0] as u32;
            let (_, ps_opt) = variants.get(tag as usize)?;
            let payload = match ps_opt {
                None => None,
                Some(ps) => Some(Box::new(read_words(&words[1..total], ps)?.0)),
            };
            Some((Value::Variant { tag, payload }, total))
        }
        _ => None,
    }
}

#[inline]
fn try_pack_40_known(
    val: &Value,
    fixed_words: Option<usize>,
    shape: &ValueShape,
) -> Option<InlineWords40> {
    let n = fixed_words?;
    if n > 5 {
        return None;
    }
    let mut buf = [0u64; 5];
    write_words(val, shape, &mut buf[..n])?;
    Some(InlineWords40(buf))
}

#[inline]
fn make_typed_envelope_known(
    kind: EnvelopeKind,
    sender: u64,
    reply_token: u64,
    base_tag32: u32,
    fixed_words: Option<usize>,
    shape: &ValueShape,
    val: Value,
) -> Envelope {
    let fast_tag = (base_tag32 & BASE_TAG_MASK).max(1);
    if let Some(w40) = try_pack_40_known(&val, fixed_words, shape) {
        Envelope::with_custom_tag(kind, 0, fast_tag, sender, reply_token, w40)
    } else if let Some(unboxed) = UnboxedProcMsg::from_value(&val, shape) {
        let unboxed_tag = fast_tag | UNBOXED_TAG_BIT;
        Envelope::with_custom_tag(kind, 0, unboxed_tag, sender, reply_token, unboxed)
    } else {
        LAST_C1M_FALLBACK_MESSAGES.fetch_add(1, Ordering::Relaxed);
        let managed_tag = fast_tag | MANAGED_TAG_BIT;
        Envelope::with_custom_tag(kind, 0, managed_tag, sender, reply_token, val)
    }
}

fn try_pack_24(val: &Value, shape: &ValueShape) -> Option<InlineReply24> {
    let n = fixed_word_len(shape)?;
    if n > 3 {
        return None;
    }
    let mut buf = [0u64; 3];
    write_words(val, shape, &mut buf[..n])?;
    Some(InlineReply24(buf))
}

fn make_typed_envelope(
    kind: EnvelopeKind,
    sender: u64,
    reply_token: u64,
    base_tag32: u32,
    shape: &ValueShape,
    val: Value,
) -> Envelope {
    make_typed_envelope_known(kind, sender, reply_token, base_tag32, fixed_word_len(shape), shape, val)
}

#[inline]
fn make_words_envelope(
    kind: EnvelopeKind,
    sender: u64,
    reply_token: u64,
    base_tag32: u32,
    fixed_words: Option<usize>,
    shape: &ValueShape,
    words: &[u64],
    codec: &mut dyn ProcJitWordCodec,
) -> Result<Envelope, Fault> {
    let fast_tag = (base_tag32 & BASE_TAG_MASK).max(1);
    if let Some(nw) = fixed_words.filter(|&n| n <= 5 && n == words.len()) {
        let mut w40 = InlineWords40([0u64; 5]);
        w40.0[..nw].copy_from_slice(words);
        Ok(Envelope::with_custom_tag(
            kind,
            0,
            fast_tag,
            sender,
            reply_token,
            w40,
        ))
    } else {
        let msg = codec.pack_msg(shape, words)?;
        let unboxed_tag = fast_tag | UNBOXED_TAG_BIT;
        Ok(Envelope::with_custom_tag(
            kind,
            0,
            unboxed_tag,
            sender,
            reply_token,
            msg,
        ))
    }
}

#[inline]
fn matches_typed_envelope_tag(env: &Envelope, base_tag32: u32) -> bool {
    let fast_tag = (base_tag32 & BASE_TAG_MASK).max(1);
    let t = env.type_tag_id;
    t == fast_tag || t == (fast_tag | UNBOXED_TAG_BIT) || t == (fast_tag | MANAGED_TAG_BIT)
}

fn unpack_typed_envelope_peek_words(
    env: &Envelope,
    base_tag32: u32,
    fixed_words: Option<usize>,
    shape: &ValueShape,
    codec: &mut dyn ProcJitWordCodec,
    out_words: &mut [u64],
) -> Result<bool, Fault> {
    let fast_tag = (base_tag32 & BASE_TAG_MASK).max(1);
    let unboxed_tag = fast_tag | UNBOXED_TAG_BIT;
    let managed_tag = fast_tag | MANAGED_TAG_BIT;
    if env.type_tag_id == fast_tag {
        if let Some(nw) = fixed_words.filter(|&n| n <= 5 && n == out_words.len()) {
            if let Some(w) = env.peek_with_tag::<InlineWords40>(fast_tag) {
                out_words.copy_from_slice(&w.0[..nw]);
                return Ok(true);
            }
        }
        Ok(false)
    } else if env.type_tag_id == unboxed_tag {
        let Some(msg) = env.peek_with_tag::<UnboxedProcMsg>(unboxed_tag) else {
            return Ok(false);
        };
        codec.unpack_msg_ref(shape, msg, out_words)?;
        Ok(true)
    } else if env.type_tag_id == managed_tag {
        let Some(val) = env.peek_with_tag::<Value>(managed_tag) else {
            return Ok(false);
        };
        codec.pack_value(shape, val, out_words)?;
        Ok(true)
    } else {
        Ok(false)
    }
}

fn unpack_typed_envelope_take_words(
    env: Envelope,
    base_tag32: u32,
    fixed_words: Option<usize>,
    shape: &ValueShape,
    codec: &mut dyn ProcJitWordCodec,
    out_words: &mut [u64],
) -> Result<(), Fault> {
    let fast_tag = (base_tag32 & BASE_TAG_MASK).max(1);
    let unboxed_tag = fast_tag | UNBOXED_TAG_BIT;
    let managed_tag = fast_tag | MANAGED_TAG_BIT;
    if env.type_tag_id == fast_tag {
        let nw = fixed_words
            .filter(|&n| n <= 5 && n == out_words.len())
            .ok_or_else(|| Fault::InvalidValue("inline fast envelope length mismatch".into()))?;
        let w = env
            .try_take_with_tag::<InlineWords40>(fast_tag)
            .map_err(|_| Fault::InvalidValue("inline fast envelope tag mismatch".into()))?;
        out_words.copy_from_slice(&w.0[..nw]);
        Ok(())
    } else if env.type_tag_id == unboxed_tag {
        let msg = env
            .try_take_with_tag::<UnboxedProcMsg>(unboxed_tag)
            .map_err(|_| Fault::InvalidValue("unboxed envelope tag mismatch".into()))?;
        codec.unpack_msg(shape, msg, out_words)
    } else if env.type_tag_id == managed_tag {
        let val = env
            .try_take_with_tag::<Value>(managed_tag)
            .map_err(|_| Fault::InvalidValue("managed envelope tag mismatch".into()))?;
        codec.pack_value(shape, &val, out_words)
    } else {
        Err(Fault::InvalidValue("envelope payload tag mismatch".into()))
    }
}

fn unpack_reply_envelope_words(
    env: Envelope,
    base_tag32: u32,
    fixed_words: Option<usize>,
    shape: &ValueShape,
    codec: &mut dyn ProcJitWordCodec,
    out_words: &mut [u64],
) -> Result<(), Fault> {
    let fast_tag = (base_tag32 & BASE_TAG_MASK).max(1);
    if env.type_tag_id == fast_tag {
        let nw = fixed_words
            .filter(|&n| n <= 3 && n == out_words.len())
            .ok_or_else(|| Fault::InvalidValue("inline fast reply length mismatch".into()))?;
        let w24 = env
            .try_take_with_tag::<InlineReply24>(fast_tag)
            .map_err(|_| Fault::InvalidValue("inline fast reply tag mismatch".into()))?;
        out_words.copy_from_slice(&w24.0[..nw]);
        Ok(())
    } else {
        unpack_typed_envelope_take_words(env, base_tag32, fixed_words, shape, codec, out_words)
    }
}

fn decode_typed_envelope_peek(
    env: &Envelope,
    base_tag32: u32,
    shape: &ValueShape,
) -> Option<Value> {
    let fast_tag = (base_tag32 & BASE_TAG_MASK).max(1);
    let unboxed_tag = fast_tag | UNBOXED_TAG_BIT;
    let managed_tag = fast_tag | MANAGED_TAG_BIT;
    if env.type_tag_id == fast_tag {
        let w = env.peek_with_tag::<InlineWords40>(fast_tag)?;
        Some(read_words(&w.0, shape)?.0)
    } else if env.type_tag_id == unboxed_tag {
        let msg = env.peek_with_tag::<UnboxedProcMsg>(unboxed_tag)?;
        msg.to_value(shape)
    } else if env.type_tag_id == managed_tag {
        env.peek_with_tag::<Value>(managed_tag).cloned()
    } else {
        None
    }
}

fn decode_typed_envelope_take(
    env: Envelope,
    base_tag32: u32,
    shape: &ValueShape,
) -> Option<Value> {
    let fast_tag = (base_tag32 & BASE_TAG_MASK).max(1);
    let unboxed_tag = fast_tag | UNBOXED_TAG_BIT;
    let managed_tag = fast_tag | MANAGED_TAG_BIT;
    if env.type_tag_id == fast_tag {
        let w = env.try_take_with_tag::<InlineWords40>(fast_tag).ok()?;
        Some(read_words(&w.0, shape)?.0)
    } else if env.type_tag_id == unboxed_tag {
        let msg = env.try_take_with_tag::<UnboxedProcMsg>(unboxed_tag).ok()?;
        msg.to_value(shape)
    } else if env.type_tag_id == managed_tag {
        env.try_take_with_tag::<Value>(managed_tag).ok()
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Value <-> `cel-proc` Scalar / Enum / Signal Conversions
// ---------------------------------------------------------------------------

#[inline]
fn encode_pid(pid: Pid) -> Value {
    Value::Record(vec![Value::U64(pid.raw())])
}

#[inline]
fn decode_pid(val: &Value) -> Option<Pid> {
    match val {
        Value::Record(fields) if fields.len() == 1 => match fields[0] {
            Value::U64(raw) => Some(Pid::from_raw(raw)),
            _ => None,
        },
        Value::U64(raw) => Some(Pid::from_raw(*raw)),
        _ => None,
    }
}

#[inline]
fn encode_mref(mref: MonitorRef) -> Value {
    Value::Record(vec![Value::U64(mref.raw())])
}

#[inline]
fn decode_mref(val: &Value) -> Option<MonitorRef> {
    let raw = match val {
        Value::Record(fields) if fields.len() == 1 => match fields[0] {
            Value::U64(r) => r,
            _ => return None,
        },
        Value::U64(r) => *r,
        _ => return None,
    };
    MonitorRef::from_raw(raw)
}

#[inline]
fn encode_tref(tref: TimerRef) -> Value {
    Value::Record(vec![Value::U64(tref.raw())])
}

#[inline]
fn decode_tref(val: &Value) -> Option<TimerRef> {
    let raw = match val {
        Value::Record(fields) if fields.len() == 1 => match fields[0] {
            Value::U64(r) => r,
            _ => return None,
        },
        Value::U64(r) => *r,
        _ => return None,
    };
    TimerRef::from_raw(raw)
}

#[inline]
fn atom_key_u32(atom: AtomId) -> u32 {
    (atom.raw() & 0xFFFF_FFFF) as u32
}

fn exit_reason_atom_str(r: &ExitReason) -> &str {
    match r {
        ExitReason::Normal => "normal",
        ExitReason::Shutdown | ExitReason::ShutdownWith(_) => "shutdown",
        ExitReason::Kill => "kill",
        ExitReason::Killed => "killed",
        ExitReason::Noproc => "noproc",
        ExitReason::MailboxOverflow => "mailbox_overflow",
        ExitReason::Custom(s) => s.as_ref(),
        ExitReason::Atom(_) => "custom",
    }
}

fn encode_exit_reason_enum(r: &ExitReason) -> Value {
    match r {
        ExitReason::Normal => Value::Variant {
            tag: 0,
            payload: None,
        },
        ExitReason::Shutdown | ExitReason::ShutdownWith(_) => Value::Variant {
            tag: 1,
            payload: None,
        },
        ExitReason::Kill => Value::Variant {
            tag: 2,
            payload: None,
        },
        ExitReason::Killed => Value::Variant {
            tag: 3,
            payload: None,
        },
        ExitReason::MailboxOverflow => Value::Variant {
            tag: 4,
            payload: None,
        },
        ExitReason::Noproc => Value::Variant {
            tag: 5,
            payload: Some(Box::new(
                Value::atom("noproc").unwrap_or(Value::Atom(AtomId::from("noproc"))),
            )),
        },
        ExitReason::Custom(s) => {
            let atom_val =
                Value::atom(s.as_ref()).unwrap_or_else(|_| Value::Atom(AtomId::from("error")));
            Value::Variant {
                tag: 5,
                payload: Some(Box::new(atom_val)),
            }
        }
        ExitReason::Atom(id) => {
            let atom_val = AtomId::from_raw(u64::from(*id))
                .map(Value::Atom)
                .unwrap_or_else(|| Value::Atom(AtomId::from("custom")));
            Value::Variant {
                tag: 5,
                payload: Some(Box::new(atom_val)),
            }
        }
    }
}

fn format_exit_reason_for_call_error(reason: &ExitReason) -> String {
    match reason {
        ExitReason::Normal => "normal".into(),
        ExitReason::Kill => "kill".into(),
        ExitReason::Killed => "killed".into(),
        ExitReason::Shutdown => "shutdown".into(),
        ExitReason::ShutdownWith(code) => format!("shutdown:{code}"),
        ExitReason::Noproc => "noproc".into(),
        ExitReason::MailboxOverflow => "mailbox_overflow".into(),
        ExitReason::Atom(id) => AtomId::from_raw(u64::from(*id))
            .map(|a| a.as_str().to_owned())
            .unwrap_or_else(|| format!("atom:{id}")),
        ExitReason::Custom(s) => s.to_string(),
    }
}

#[inline]
fn encode_call_error_exit(reason: &ExitReason) -> Value {
    Value::Variant {
        tag: 1, // std_gen_server::CallError::Exit(String)
        payload: Some(Box::new(Value::Text(format_exit_reason_for_call_error(
            reason,
        )))),
    }
}

fn encode_exit_reason_as(r: &ExitReason, target_shape: &ValueShape) -> Value {
    if matches!(target_shape, ValueShape::Atom) {
        let s = exit_reason_atom_str(r);
        Value::atom(s).unwrap_or_else(|_| Value::Atom(AtomId::from("error")))
    } else {
        encode_exit_reason_enum(r)
    }
}

fn decode_exit_reason(val: &Value) -> ExitReason {
    match val {
        Value::Variant { tag: 0, .. } => ExitReason::Normal,
        Value::Variant { tag: 1, .. } => ExitReason::Shutdown,
        Value::Variant { tag: 2, .. } => ExitReason::Kill,
        Value::Variant { tag: 3, .. } => ExitReason::Killed,
        Value::Variant { tag: 4, .. } => ExitReason::MailboxOverflow,
        Value::Variant {
            tag: 5,
            payload: Some(p),
        } => {
            if let Value::Atom(a) = p.as_ref() {
                match a.as_str() {
                    "normal" => ExitReason::Normal,
                    "shutdown" => ExitReason::Shutdown,
                    "kill" => ExitReason::Kill,
                    "killed" => ExitReason::Killed,
                    "noproc" => ExitReason::Noproc,
                    "mailbox_overflow" => ExitReason::MailboxOverflow,
                    other => ExitReason::Custom(Arc::from(other)),
                }
            } else {
                ExitReason::Custom(Arc::from("custom"))
            }
        }
        Value::Atom(a) => match a.as_str() {
            "normal" => ExitReason::Normal,
            "shutdown" => ExitReason::Shutdown,
            "kill" => ExitReason::Kill,
            "killed" => ExitReason::Killed,
            "noproc" => ExitReason::Noproc,
            "mailbox_overflow" => ExitReason::MailboxOverflow,
            other => ExitReason::Custom(Arc::from(other)),
        },
        _ => ExitReason::Custom(Arc::from("exit")),
    }
}

/// Match `EnvelopeKind::SysExit` (`{'EXIT', Pid, atom_or_ExitReason}`) or `EnvelopeKind::SysDown`
/// (`{'DOWN', MonitorRef, Pid, atom_or_ExitReason}`) against a selective `receive` arm's `ValueShape`.
fn try_synthesize_signal_tuple(env: &Envelope, shape: &ValueShape) -> Option<Value> {
    let ValueShape::Struct { fields, .. } = shape else {
        return None;
    };
    if env.kind == (EnvelopeKind::SysExit as u8) && fields.len() == 3 {
        if fields[0].1 != ValueShape::Atom {
            return None;
        }
        let reason = env.peek::<ExitReason>()?;
        let tag_atom = Value::Atom(AtomId::from("EXIT"));
        let pid_val = encode_pid(Pid::from_raw(env.sender_or_mref));
        let reason_val = encode_exit_reason_as(reason, &fields[2].1);
        return Some(Value::Record(vec![tag_atom, pid_val, reason_val]));
    }
    if env.kind == (EnvelopeKind::SysDown as u8) && fields.len() == 4 {
        if fields[0].1 != ValueShape::Atom {
            return None;
        }
        let reason = env.peek::<ExitReason>()?;
        let mref = MonitorRef::from_raw(env.sender_or_mref)?;
        let tag_atom = Value::Atom(AtomId::from("DOWN"));
        let mref_val = encode_mref(mref);
        let pid_val = encode_pid(Pid::from_raw(env.reply_token));
        let reason_val = encode_exit_reason_as(reason, &fields[3].1);
        return Some(Value::Record(vec![tag_atom, mref_val, pid_val, reason_val]));
    }
    None
}

#[inline]
fn encode_exit_reason_enum_words(r: &ExitReason) -> [u64; 2] {
    match r {
        ExitReason::Normal => [0, 0],
        ExitReason::Shutdown | ExitReason::ShutdownWith(_) => [1, 0],
        ExitReason::Kill => [2, 0],
        ExitReason::Killed => [3, 0],
        ExitReason::MailboxOverflow => [4, 0],
        ExitReason::Noproc => [5, AtomId::from("noproc").raw()],
        ExitReason::Custom(s) => {
            let atom_id = Value::atom(s.as_ref())
                .ok()
                .and_then(|v| match v {
                    Value::Atom(a) => Some(a),
                    _ => None,
                })
                .unwrap_or_else(|| AtomId::from("error"));
            [5, atom_id.raw()]
        }
        ExitReason::Atom(id) => {
            let atom_id =
                AtomId::from_raw(u64::from(*id)).unwrap_or_else(|| AtomId::from("custom"));
            [5, atom_id.raw()]
        }
    }
}

fn encode_exit_reason_words_as(
    r: &ExitReason,
    target_shape: &ValueShape,
    out: &mut [u64],
) -> Option<usize> {
    if matches!(target_shape, ValueShape::Atom) {
        if out.is_empty() {
            return None;
        }
        let s = exit_reason_atom_str(r);
        let atom_id = Value::atom(s)
            .ok()
            .and_then(|v| match v {
                Value::Atom(a) => Some(a),
                _ => None,
            })
            .unwrap_or_else(|| AtomId::from("error"));
        out[0] = atom_id.raw();
        Some(1)
    } else if matches!(target_shape, ValueShape::Enum { .. }) {
        if out.len() < 2 {
            return None;
        }
        let pair = encode_exit_reason_enum_words(r);
        out[0] = pair[0];
        out[1] = pair[1];
        Some(2)
    } else {
        None
    }
}

fn decode_exit_reason_words(words: &[u64]) -> ExitReason {
    let parse_atom_raw = |raw: u64, fallback: &'static str| -> ExitReason {
        match AtomId::from_raw(raw).map(|a| a.as_str()) {
            Some("normal") => ExitReason::Normal,
            Some("shutdown") => ExitReason::Shutdown,
            Some("kill") => ExitReason::Kill,
            Some("killed") => ExitReason::Killed,
            Some("noproc") => ExitReason::Noproc,
            Some("mailbox_overflow") => ExitReason::MailboxOverflow,
            Some(other) => ExitReason::Custom(Arc::from(other)),
            None => ExitReason::Custom(Arc::from(fallback)),
        }
    };
    match words {
        [atom_raw] => parse_atom_raw(*atom_raw, "exit"),
        [tag, pay, ..] => match *tag {
            0 => ExitReason::Normal,
            1 => ExitReason::Shutdown,
            2 => ExitReason::Kill,
            3 => ExitReason::Killed,
            4 => ExitReason::MailboxOverflow,
            5 => parse_atom_raw(*pay, "custom"),
            _ => ExitReason::Custom(Arc::from("exit")),
        },
        _ => ExitReason::Custom(Arc::from("exit")),
    }
}

fn try_synthesize_signal_words(
    env: &Envelope,
    shape: &ValueShape,
    out: &mut [u64],
) -> Option<usize> {
    let ValueShape::Struct { fields, .. } = shape else {
        return None;
    };
    if env.kind == (EnvelopeKind::SysExit as u8) && fields.len() == 3 {
        if fields[0].1 != ValueShape::Atom
            || crate::cranelift_jit::slot_count(&fields[1].1) != Some(1)
        {
            return None;
        }
        let reason = env.peek::<ExitReason>()?;
        if out.len() < 3 {
            return None;
        }
        out[0] = AtomId::from("EXIT").raw();
        out[1] = env.sender_or_mref;
        let used = encode_exit_reason_words_as(reason, &fields[2].1, &mut out[2..])?;
        return Some(2 + used);
    }
    if env.kind == (EnvelopeKind::SysDown as u8) && fields.len() == 4 {
        if fields[0].1 != ValueShape::Atom
            || crate::cranelift_jit::slot_count(&fields[1].1) != Some(1)
            || crate::cranelift_jit::slot_count(&fields[2].1) != Some(1)
        {
            return None;
        }
        let reason = env.peek::<ExitReason>()?;
        let mref = MonitorRef::from_raw(env.sender_or_mref)?;
        if out.len() < 4 {
            return None;
        }
        out[0] = AtomId::from("DOWN").raw();
        out[1] = mref.raw();
        out[2] = env.reply_token;
        let used = encode_exit_reason_words_as(reason, &fields[3].1, &mut out[3..])?;
        return Some(3 + used);
    }
    None
}

/// Convert an arbitrary `UserInfo` envelope into `gen_server::InfoPayload`:
/// `0=Atom(atom), 1=Int(i64), 2=UInt(u64), 3=Bool(bool), 4=Text(String), 5=Bytes(Binary), 6=PidVal(Pid), 7=Raw(Binary)`.
fn decode_info_payload_enum(env: Envelope) -> Value {
    let tag_id = env.type_tag_id;
    if (tag_id & UNBOXED_TAG_BIT) != 0 {
        if let Ok(unboxed) = env.try_take_with_tag::<UnboxedProcMsg>(tag_id) {
            return match unboxed {
                UnboxedProcMsg::Text(s) => Value::Variant {
                    tag: 4,
                    payload: Some(Box::new(Value::Text(Arc::unwrap_or_clone(s)))),
                },
                _ => Value::Variant {
                    tag: 7,
                    payload: Some(Box::new(Value::Bytes(SharedBytes::default()))),
                },
            };
        }
        return Value::Variant {
            tag: 7,
            payload: Some(Box::new(Value::Bytes(SharedBytes::default()))),
        };
    }
    if (tag_id & MANAGED_TAG_BIT) != 0 {
        if let Ok(val) = env.try_take_with_tag::<Value>(tag_id) {
            return value_to_info_payload(val);
        }
        return Value::Variant {
            tag: 7,
            payload: Some(Box::new(Value::Bytes(SharedBytes::default()))),
        };
    }
    let mut raw = Vec::with_capacity(env.inline_len as usize);
    let len = (env.inline_len as usize).min(40);
    raw.extend_from_slice(&env.payload[..len]);
    if len == 40 {
        let mut w0_bytes = [0u8; 8];
        w0_bytes.copy_from_slice(&env.payload[0..8]);
        let w0 = u64::from_ne_bytes(w0_bytes);
        if let Some(atom_id) = AtomId::from_raw(w0) {
            if env.payload[8..40].iter().all(|&b| b == 0) {
                return Value::Variant {
                    tag: 0,
                    payload: Some(Box::new(Value::Atom(atom_id))),
                };
            }
        }
    }
    Value::Variant {
        tag: 7,
        payload: Some(Box::new(Value::Bytes(SharedBytes::from(raw)))),
    }
}

fn value_to_info_payload(val: Value) -> Value {
    match val {
        Value::Atom(a) => Value::Variant {
            tag: 0,
            payload: Some(Box::new(Value::Atom(a))),
        },
        Value::I64(n) => Value::Variant {
            tag: 1,
            payload: Some(Box::new(Value::I64(n))),
        },
        Value::U64(n) => Value::Variant {
            tag: 2,
            payload: Some(Box::new(Value::U64(n))),
        },
        Value::Bool(b) => Value::Variant {
            tag: 3,
            payload: Some(Box::new(Value::Bool(b))),
        },
        Value::Text(s) => Value::Variant {
            tag: 4,
            payload: Some(Box::new(Value::Text(s))),
        },
        Value::Bytes(b) => Value::Variant {
            tag: 5,
            payload: Some(Box::new(Value::Bytes(b))),
        },
        _ => Value::Variant {
            tag: 7,
            payload: Some(Box::new(Value::Bytes(SharedBytes::default()))),
        },
    }
}

// ---------------------------------------------------------------------------
// Shared Runtime & Per-Process State Machine
// ---------------------------------------------------------------------------

struct RootSignal {
    done: Mutex<Option<Result<Option<Value>, crate::eval::Error>>>,
    cv: Condvar,
}

impl RootSignal {
    fn new() -> Self {
        Self {
            done: Mutex::new(None),
            cv: Condvar::new(),
        }
    }

    fn complete(&self, res: Result<Option<Value>, crate::eval::Error>) {
        let mut g = self.done.lock().unwrap_or_else(|e| e.into_inner());
        if g.is_none() {
            *g = Some(res);
            self.cv.notify_all();
        }
    }
}

struct GsInitAck {
    starter: Pid,
    state: Mutex<(Option<(Pid, Option<MonitorRef>)>, Option<Result<(), ExitReason>>)>,
    handle: ProcHandle,
}

impl GsInitAck {
    fn set_child(&self, cpid: Pid, cmref: Option<MonitorRef>) -> Option<Result<(), ExitReason>> {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        g.0 = Some((cpid, cmref));
        g.1.clone()
    }

    fn poll_ready(&self) -> Option<((Pid, Option<MonitorRef>), Result<(), ExitReason>)> {
        let g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match (g.0, g.1.clone()) {
            (Some(child), Some(out)) => Some((child, out)),
            _ => None,
        }
    }

    fn resolve(&self, res: Result<(), ExitReason>) {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if g.1.is_none() {
            g.1 = Some(res);
            drop(g);
            let _ = self.handle.wake_pid(self.starter);
        }
    }
}

static ACTIVE_CONCURRENT_REG: AtomicPtr<crate::concurrent::Registry> =
    AtomicPtr::new(std::ptr::null_mut());

fn cleanup_concurrent_owner(_res_id: u64, dead_pid: Pid, _reason: &ExitReason) {
    let ptr = ACTIVE_CONCURRENT_REG.load(Ordering::Acquire);
    if !ptr.is_null() {
        // SAFETY: `ACTIVE_CONCURRENT_REG` stays valid until `runtime.shutdown()` joins all workers!
        unsafe { (&*ptr).retire(dead_pid.raw()) };
    }
}

struct EngineShared {
    handle: ProcHandle,
    code: Arc<CodeImage>,
    main_stackless_jit: Option<Arc<StacklessProcTable>>,
    spawn_exec: Option<Arc<Executable>>,
    spawn_oneshot_jit: Option<(Arc<crate::cranelift_jit::CompiledProgram>, Arc<str>)>,
    spawn_stackless_jit: Option<Arc<StacklessProcTable>>,
    op_meta: Arc<HashMap<String, ProcOpMeta>>,
    fast_ops: Arc<FastOpTable>,
    wait_take_ops: Arc<Vec<WaitTakeDesc>>,
    concurrent: Box<crate::concurrent::Registry>,
    frame_opts: FrameOptions,
    start_instant: Instant,
    output: Mutex<Vec<u8>>,
    total_fuel: AtomicU64,
    peak_memory_bytes: AtomicUsize,
    max_depth: AtomicUsize,
    fallback_spawns: AtomicU64,
    root_signal: Arc<RootSignal>,
}

impl EngineShared {
    fn flush_frame_telemetry(&self, frame: &mut Frame) {
        let bytes = frame.take_output();
        if !bytes.is_empty() {
            self.output
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend_from_slice(&bytes);
        }
        let st = frame.statistics();
        self.peak_memory_bytes
            .fetch_max(st.peak_memory_bytes, Ordering::Relaxed);
        self.max_depth.fetch_max(st.max_depth, Ordering::Relaxed);
    }

    fn record_final_stats(&self, frame: &mut Frame, prev_fuel_accounted: &mut u64) {
        self.flush_frame_telemetry(frame);
        let st = frame.statistics();
        let delta = st.fuel_used.saturating_sub(*prev_fuel_accounted);
        *prev_fuel_accounted = st.fuel_used;
        if delta > 0 {
            self.total_fuel.fetch_add(delta, Ordering::Relaxed);
        }
    }
}

enum PendingWait {
    None,
    Recv {
        ticket: AwaitTicket,
        timeout_ms: u64,
    },
    RecvWaitTake {
        ticket: AwaitTicket,
        wait_op_idx: u32,
        timeout_ms: u64,
    },
    GsEvent {
        ticket: AwaitTicket,
        timeout_ms: u64,
    },
    GsCall {
        ticket: AwaitTicket,
        reply_token: u64,
        call_monitor: Option<MonitorRef>,
        reply_tag32: u32,
        reply_fixed_words: Option<usize>,
        reply_slot_words: usize,
        reply_can_fast_24: bool,
        reply_shape: Option<Arc<ValueShape>>,
        timeout_ms: u64,
    },
    GsStart {
        ticket: AwaitTicket,
        ack: Arc<GsInitAck>,
        with_monitor: bool,
    },
    Sleep {
        ticket: AwaitTicket,
        deadline: Instant,
    },
}

enum StagedGsReply {
    None,
    Fast24(u32, InlineReply24),
    Unboxed(u32, UnboxedProcMsg),
    Value(u32, Arc<ValueShape>, Value),
}

struct VmProcessState {
    frame: Frame,
    shared: Arc<EngineShared>,
    is_root: bool,
    pooled_inactive: bool,
    fuel_accounted: u64,
    active_mark_ref: Option<u64>,
    recv_deadline: Option<Instant>,
    pending: PendingWait,
    pending_self_exit: Option<ExitReason>,
    last_inline_call_exit: Option<ExitReason>,
    hibernate_requested: bool,
    current_gs_from: Option<(Pid, u64)>,
    staged_gs_reply: StagedGsReply,
    gs_init_ack: Option<Arc<GsInitAck>>,
    process_dict: RefCell<Option<Box<crate::process_dict::Dictionary>>>,
    table_slot: RefCell<Option<crate::concurrent::TableSlot>>,
    owns_resources: bool,
    lifetime: OnceLock<Arc<AtomicBool>>,
}

impl Drop for VmProcessState {
    fn drop(&mut self) {
        if let Some(lt) = self.lifetime.get() {
            lt.store(false, Ordering::Release);
        }
        if !self.pooled_inactive {
            self.shared
                .record_final_stats(&mut self.frame, &mut self.fuel_accounted);
        }
        self.frame.recycle_all_buffers();
        if let Some(ack) = self.gs_init_ack.take() {
            ack.resolve(Err(ExitReason::Killed));
        }
        if self.is_root && !self.pooled_inactive {
            self.shared.root_signal.complete(Err(
                crate::eval::Error::InvalidValue("root process exited unexpectedly".into()),
            ));
        }
    }
}

struct ProcTurnBorrow<'a, 'b> {
    ctx: &'a mut ProcContext<'b>,
    active_mark_ref: &'a mut Option<u64>,
    recv_deadline: &'a mut Option<Instant>,
    pending: &'a mut PendingWait,
    pending_self_exit: &'a mut Option<ExitReason>,
    last_inline_call_exit: &'a mut Option<ExitReason>,
    hibernate_requested: &'a mut bool,
    current_gs_from: &'a mut Option<(Pid, u64)>,
    staged_gs_reply: &'a mut StagedGsReply,
    gs_init_ack: &'a mut Option<Arc<GsInitAck>>,
    owns_resources: &'a mut bool,
}

struct ProcDirectHost<'a, 'b> {
    shared: &'a Arc<EngineShared>,
    self_pid: Pid,
    process_dict: &'a RefCell<Option<Box<crate::process_dict::Dictionary>>>,
    table_slot: &'a RefCell<Option<crate::concurrent::TableSlot>>,
    lifetime: &'a OnceLock<Arc<AtomicBool>>,
    turn: RefCell<ProcTurnBorrow<'a, 'b>>,
}

impl DirectSendHost for ProcDirectHost<'_, '_> {
    fn send_inline(
        &self,
        _callee: &str,
        _domain: u64,
        _slot: u64,
        _arguments: DirectArgs,
        _options: &FrameOptions,
    ) -> Result<(), Fault> {
        Err(Fault::InvalidValue(
            "legacy actor send unsupported inside C1M process runtime".into(),
        ))
    }

    fn monotonic_raw(&self, op: &str) -> Option<u64> {
        let elapsed = self.shared.start_instant.elapsed();
        match op {
            "monotonic_ns" => Some(elapsed.as_nanos() as u64),
            "monotonic_us" => Some(elapsed.as_micros() as u64),
            "monotonic_ms" => Some(elapsed.as_millis() as u64),
            _ => None,
        }
    }

    fn atomic_registry(&self) -> Option<&crate::concurrent::Registry> {
        Some(&self.shared.concurrent)
    }

    fn pdict_cell(&self) -> Option<&RefCell<Option<Box<crate::process_dict::Dictionary>>>> {
        Some(self.process_dict)
    }

    fn table_slot_cell(&self) -> Option<&RefCell<Option<crate::concurrent::TableSlot>>> {
        Some(self.table_slot)
    }

    fn table_registry_owner(&self) -> Option<(u64, &crate::concurrent::Registry)> {
        Some((self.self_pid.raw(), &self.shared.concurrent))
    }

    fn mutex_scope(&self) -> Option<std::sync::Weak<AtomicBool>> {
        let arc = self
            .lifetime
            .get_or_init(|| Arc::new(AtomicBool::new(true)));
        Some(Arc::downgrade(arc))
    }

    fn table_point(
        &self,
        name: &str,
        args: &mut [Value],
        result: Option<&ValueShape>,
    ) -> Result<Option<Value>, Fault> {
        match name {
            builtins::MONOTONIC_MS => {
                let v = self.shared.start_instant.elapsed().as_millis() as u64;
                return Ok(Some(Value::U64(v)));
            }
            builtins::MONOTONIC_US => {
                let v = self.shared.start_instant.elapsed().as_micros() as u64;
                return Ok(Some(Value::U64(v)));
            }
            builtins::MONOTONIC_NS => {
                let v = self.shared.start_instant.elapsed().as_nanos() as u64;
                return Ok(Some(Value::U64(v)));
            }
            builtins::UNIX_MS => {
                let v = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0);
                return Ok(Some(Value::I64(v)));
            }
            builtins::SHUTDOWN_REQUESTED | builtins::REQUEST_SHUTDOWN => {
                return Ok(Some(Value::Bool(false)));
            }
            builtins::PROCESS_ARGS => {
                return Ok(Some(Value::Vector {
                    elements: SharedVec::new(),
                    capacity: 0,
                }));
            }
            _ => {}
        }
        let Some((module, op, output)) = builtins::concurrent_operation(name) else {
            return Ok(None);
        };
        if module == "process_dict" {
            let mut pdict = self.process_dict.borrow_mut();
            let reply = match crate::process_dict::execute(&mut pdict, op, args) {
                Ok(v) => Value::Ok(Box::new(v)),
                Err(e) => Value::Err(Box::new(Value::Text(e))),
            };
            return Ok(Some(reply));
        }
        if module == "pg" {
            let reply = match execute_proc_pg(&self.shared.handle, self.self_pid, op, args) {
                Ok(v) => Value::Ok(Box::new(v)),
                Err(e) => Value::Err(Box::new(Value::Text(e))),
            };
            return Ok(Some(reply));
        }
        let arc = self
            .lifetime
            .get_or_init(|| Arc::new(AtomicBool::new(true)));
        let weak_scope = Arc::downgrade(arc);
        let expected_shape = result.and_then(|res| match res {
            ValueShape::Result(ok, _) => Some(ok.as_ref()),
            _ => Some(res),
        }).or_else(|| {
            matches!(
                output,
                "Option<Term>"
                    | "Vec<Term>"
                    | "Option<{u64, Term}>"
                    | "{Vec<Term>, Option<u64>}"
            )
            .then(crate::concurrent::ets_bridge::default_term_shape)
        });
        let mut turn = self.turn.borrow_mut();
        let was_owning = *turn.owns_resources;
        let res = self.shared.concurrent.execute_with_shape(
            self.self_pid.raw(),
            &weak_scope,
            module,
            op,
            args,
            turn.owns_resources,
            expected_shape,
        );
        if !was_owning && *turn.owns_resources {
            let _ = self.shared.handle.attach_owned_resource(
                self.self_pid,
                self.self_pid.raw(),
                cleanup_concurrent_owner,
            );
        }
        let reply = match res {
            Ok(crate::concurrent::Action::Reply(v)) => Value::Ok(Box::new(v)),
            Ok(crate::concurrent::Action::Wait) => Value::Err(Box::new(Value::Text(
                "blocking actor mutex wait unsupported in C1M process; use message passing or try_lock"
                    .into(),
            ))),
            Err(e) => Value::Err(Box::new(Value::Text(e))),
        };
        Ok(Some(reply))
    }

    fn proc_sleep_park_inline(
        &self,
        ms: u64,
        ticket_fn: &mut dyn FnMut() -> Option<AwaitTicket>,
    ) -> Result<(), Fault> {
        let Some(ticket) = ticket_fn() else {
            return Err(Fault::InvalidValue("await ticket exhausted".into()));
        };
        let mut turn = self.turn.borrow_mut();
        let _ = turn.ctx.take_timeout_fired();
        *turn.pending = PendingWait::Sleep {
            ticket,
            deadline: Instant::now() + Duration::from_millis(ms),
        };
        Ok(())
    }

    fn proc_op_words_inline(
        &self,
        fast_op: ProcFastOp,
        callee: &str,
        arg_words: &[u64],
        ret_words: &mut [u64],
        codec: &mut dyn ProcJitWordCodec,
        ticket_fn: &mut dyn FnMut() -> Option<AwaitTicket>,
    ) -> Result<ProcWordsOutcome, Fault> {
        match fast_op {
            ProcFastOp::Polymorphic { kind, digest } => {
                let Some(meta) = self.shared.fast_ops.lookup(kind, digest) else {
                    return Ok(ProcWordsOutcome::UseValuePath);
                };
                let mut turn = self.turn.borrow_mut();
                match meta {
                    ProcOpMeta::Send {
                        tag32,
                        fixed_words,
                        fast_plan,
                        slot_words,
                        shape,
                    } if arg_words.len() == 1 + *slot_words => {
                        let payload_words = &arg_words[1..1 + *slot_words];
                        let fast_tag = (*tag32 & BASE_TAG_MASK).max(1);
                        let env = if let Some(nw) =
                            fixed_words.filter(|&n| n <= 5 && n == payload_words.len())
                        {
                            let mut w40 = InlineWords40([0u64; 5]);
                            w40.0[..nw].copy_from_slice(payload_words);
                            Envelope::with_custom_tag(
                                EnvelopeKind::UserInfo,
                                0,
                                fast_tag,
                                self.self_pid.raw(),
                                0,
                                w40,
                            )
                        } else {
                            let msg = match fast_plan {
                                Some(plan) => codec.pack_msg_fast(*plan, payload_words)?,
                                None => codec.pack_msg(shape, payload_words)?,
                            };
                            Envelope::with_custom_tag(
                                EnvelopeKind::UserInfo,
                                0,
                                fast_tag | UNBOXED_TAG_BIT,
                                self.self_pid.raw(),
                                0,
                                msg,
                            )
                        };
                        turn.ctx.send_envelope(Pid::from_raw(arg_words[0]), env);
                        let force_safepoint =
                            turn.ctx.reds_left() <= 0 || turn.ctx.is_force_exiting();
                        Ok(ProcWordsOutcome::Ready { force_safepoint })
                    }
                    ProcOpMeta::SendAfter {
                        tag32,
                        fixed_words,
                        slot_words,
                        shape,
                    } if arg_words.len() == 2 + *slot_words && ret_words.len() == 1 => {
                        let env = make_words_envelope(
                            EnvelopeKind::UserInfo,
                            self.self_pid.raw(),
                            0,
                            *tag32,
                            *fixed_words,
                            shape,
                            &arg_words[2..2 + *slot_words],
                            codec,
                        )?;
                        let tref = turn
                            .ctx
                            .send_envelope_after(arg_words[0], Pid::from_raw(arg_words[1]), env)
                            .unwrap_or_else(|_| TimerRef::encode(0, 0, 0));
                        ret_words[0] = tref.raw();
                        Ok(ProcWordsOutcome::Ready {
                            force_safepoint: false,
                        })
                    }
                    ProcOpMeta::RecvTryPeek {
                        tag32,
                        fixed_words,
                        slot_words,
                        shape,
                    } if ret_words.len() == 1 + *slot_words => {
                        ret_words.fill(0);
                        match turn.ctx.cursor_peek() {
                            Some(env) if env.kind == (EnvelopeKind::UserInfo as u8) => {
                                if unpack_typed_envelope_peek_words(
                                    env,
                                    *tag32,
                                    *fixed_words,
                                    shape,
                                    codec,
                                    &mut ret_words[1..1 + *slot_words],
                                )? {
                                    ret_words[0] = 1;
                                }
                                Ok(ProcWordsOutcome::Ready {
                                    force_safepoint: false,
                                })
                            }
                            Some(env)
                                if matches!(
                                    EnvelopeKind::from_u8(env.kind),
                                    Some(EnvelopeKind::SysExit | EnvelopeKind::SysDown)
                                ) =>
                            {
                                if try_synthesize_signal_words(
                                    env,
                                    shape,
                                    &mut ret_words[1..1 + *slot_words],
                                ) == Some(*slot_words)
                                {
                                    ret_words[0] = 1;
                                } else {
                                    ret_words.fill(0);
                                }
                                Ok(ProcWordsOutcome::Ready {
                                    force_safepoint: false,
                                })
                            }
                            _ => Ok(ProcWordsOutcome::Ready {
                                force_safepoint: false,
                            }),
                        }
                    }
                    ProcOpMeta::RecvWaitTake {
                        tag32,
                        fixed_words,
                        slot_words,
                        is_opt,
                        wait_op_idx,
                        shape,
                    } if (*is_opt && ret_words.len() == 1 + *slot_words)
                        || (!*is_opt && ret_words.len() == *slot_words) =>
                    {
                        let sw = *slot_words;
                        *turn.active_mark_ref = None;
                        turn.ctx.cursor_rewind(None);
                        loop {
                            match turn.ctx.cursor_peek() {
                                Some(env) if env.kind == (EnvelopeKind::UserInfo as u8) => {
                                    if matches_typed_envelope_tag(env, *tag32) {
                                        *turn.recv_deadline = None;
                                        let taken = turn.ctx.cursor_take(None).ok_or_else(|| {
                                            Fault::InvalidValue(
                                                "missing cursor envelope in recv_wait_take".into(),
                                            )
                                        })?;
                                        ret_words.fill(0);
                                        if *is_opt {
                                            ret_words[0] = 1;
                                            unpack_typed_envelope_take_words(
                                                taken,
                                                *tag32,
                                                *fixed_words,
                                                shape,
                                                codec,
                                                &mut ret_words[1..1 + sw],
                                            )?;
                                        } else {
                                            unpack_typed_envelope_take_words(
                                                taken,
                                                *tag32,
                                                *fixed_words,
                                                shape,
                                                codec,
                                                &mut ret_words[..sw],
                                            )?;
                                        }
                                        return Ok(ProcWordsOutcome::Ready {
                                            force_safepoint: false,
                                        });
                                    }
                                    turn.ctx.cursor_skip();
                                }
                                Some(env)
                                    if matches!(
                                        EnvelopeKind::from_u8(env.kind),
                                        Some(EnvelopeKind::SysExit | EnvelopeKind::SysDown)
                                    ) =>
                                {
                                    let mut sig_buf = [0u64; 8];
                                    if sw <= sig_buf.len()
                                        && try_synthesize_signal_words(env, shape, &mut sig_buf[..sw])
                                            == Some(sw)
                                    {
                                        *turn.recv_deadline = None;
                                        let _ = turn.ctx.cursor_take(None);
                                        ret_words.fill(0);
                                        if *is_opt {
                                            ret_words[0] = 1;
                                            ret_words[1..1 + sw].copy_from_slice(&sig_buf[..sw]);
                                        } else {
                                            ret_words[..sw].copy_from_slice(&sig_buf[..sw]);
                                        }
                                        return Ok(ProcWordsOutcome::Ready {
                                            force_safepoint: false,
                                        });
                                    }
                                    turn.ctx.cursor_skip();
                                }
                                Some(_) => {
                                    turn.ctx.cursor_skip();
                                }
                                None => break,
                            }
                        }
                        let timeout_ms = if *is_opt {
                            arg_words.first().copied().unwrap_or(TIMEOUT_INFINITY)
                        } else {
                            TIMEOUT_INFINITY
                        };
                        let rem_ms = if timeout_ms == TIMEOUT_INFINITY {
                            *turn.recv_deadline = None;
                            TIMEOUT_INFINITY
                        } else if timeout_ms == 0 {
                            *turn.recv_deadline = None;
                            turn.ctx.cursor_rewind(None);
                            ret_words.fill(0);
                            return Ok(ProcWordsOutcome::Ready {
                                force_safepoint: false,
                            });
                        } else {
                            let now = Instant::now();
                            let dl = *turn
                                .recv_deadline
                                .get_or_insert_with(|| now + Duration::from_millis(timeout_ms));
                            if turn.ctx.take_timeout_fired() || now >= dl {
                                *turn.recv_deadline = None;
                                turn.ctx.cursor_rewind(None);
                                ret_words.fill(0);
                                return Ok(ProcWordsOutcome::Ready {
                                    force_safepoint: false,
                                });
                            }
                            dl.saturating_duration_since(now)
                                .as_millis()
                                .clamp(1, (TIMEOUT_INFINITY - 1) as u128)
                                as u64
                        };
                        let _ = turn.ctx.take_timeout_fired();
                        let Some(ticket) = ticket_fn() else {
                            return Err(Fault::InvalidValue("await ticket exhausted".into()));
                        };
                        *turn.pending = PendingWait::RecvWaitTake {
                            ticket,
                            wait_op_idx: *wait_op_idx,
                            timeout_ms: rem_ms,
                        };
                        Ok(ProcWordsOutcome::Parked { ticket })
                    }
                    ProcOpMeta::RecvTake {
                        tag32,
                        fixed_words,
                        slot_words,
                        shape,
                    } if ret_words.len() == *slot_words => {
                        *turn.recv_deadline = None;
                        let clear_mark = turn.active_mark_ref.take();
                        let env = turn.ctx.cursor_take(clear_mark).ok_or_else(|| {
                            Fault::InvalidValue("missing cursor envelope in recv_take".into())
                        })?;
                        if env.kind == (EnvelopeKind::UserInfo as u8) {
                            unpack_typed_envelope_take_words(
                                env,
                                *tag32,
                                *fixed_words,
                                shape,
                                codec,
                                ret_words,
                            )?;
                        } else if try_synthesize_signal_words(&env, shape, ret_words)
                            != Some(*slot_words)
                        {
                            return Err(Fault::InvalidValue(
                                "signal tuple mismatch in recv_take".into(),
                            ));
                        }
                        Ok(ProcWordsOutcome::Ready {
                            force_safepoint: false,
                        })
                    }
                    ProcOpMeta::GsCall {
                        req_tag32,
                        req_fixed_words,
                        req_slot_words,
                        req_shape,
                        reply_tag32,
                        reply_fixed_words,
                        reply_slot_words,
                        reply_can_fast_24,
                        reply_shape,
                    } if arg_words.len() == 2 + *req_slot_words
                        && ret_words.len() == 1 + (*reply_slot_words).max(2) =>
                    {
                        let server = Pid::from_raw(arg_words[0]);
                        let timeout_ms = arg_words[1 + *req_slot_words];
                        let env = make_words_envelope(
                            EnvelopeKind::GenCall,
                            self.self_pid.raw(),
                            0,
                            *req_tag32,
                            *req_fixed_words,
                            req_shape,
                            &arg_words[1..1 + *req_slot_words],
                            codec,
                        )?;
                        let write_exit_err = |ret: &mut [u64],
                                              codec: &mut dyn ProcJitWordCodec,
                                              reason: &ExitReason|
                         -> Result<(), Fault> {
                            ret.fill(0);
                            let th = codec.alloc_text(format_exit_reason_for_call_error(reason))?;
                            ret[0] = 1;
                            ret[1] = 1;
                            ret[2] = th;
                            Ok(())
                        };

                        if *reply_can_fast_24 {
                            let rep_nw = reply_fixed_words.unwrap_or(*reply_slot_words);
                            match turn
                                .ctx
                                .call_gen_server_fast::<InlineReply24>(server, env, timeout_ms)
                            {
                                Ok(Ok(w24)) => {
                                    ret_words.fill(0);
                                    ret_words[1..1 + rep_nw].copy_from_slice(&w24.0[..rep_nw]);
                                    let force_safepoint =
                                        turn.ctx.reds_left() <= 0 || turn.ctx.is_force_exiting();
                                    Ok(ProcWordsOutcome::Ready { force_safepoint })
                                }
                                Ok(Err((reply_token, mut call_monitor))) => {
                                    if timeout_ms == 0 {
                                        let rep_fast_tag = (*reply_tag32 & BASE_TAG_MASK).max(1);
                                        match turn.ctx.poll_gen_call_with_tag::<InlineReply24, InlineReply24>(
                                            reply_token,
                                            &mut call_monitor,
                                            rep_fast_tag,
                                            Timeout::Ms(0),
                                            true,
                                            |w24| w24,
                                        ) {
                                            CallPoll::Ready(w24) => {
                                                ret_words.fill(0);
                                                ret_words[1..1 + rep_nw]
                                                    .copy_from_slice(&w24.0[..rep_nw]);
                                            }
                                            CallPoll::ServerExited(reason) => {
                                                write_exit_err(ret_words, codec, &reason)?;
                                            }
                                            _ => {
                                                ret_words.fill(0);
                                                ret_words[0] = 1;
                                            }
                                        }
                                        return Ok(ProcWordsOutcome::Ready {
                                            force_safepoint: false,
                                        });
                                    }
                                    let Some(ticket) = ticket_fn() else {
                                        if let Some(mref) = call_monitor {
                                            turn.ctx.demonitor(mref, true);
                                        }
                                        return Err(Fault::InvalidValue(
                                            "await ticket exhausted".into(),
                                        ));
                                    };
                                    *turn.pending = PendingWait::GsCall {
                                        ticket,
                                        reply_token,
                                        call_monitor,
                                        reply_tag32: *reply_tag32,
                                        reply_fixed_words: Some(rep_nw),
                                        reply_slot_words: *reply_slot_words,
                                        reply_can_fast_24: true,
                                        reply_shape: Some(Arc::clone(reply_shape)),
                                        timeout_ms,
                                    };
                                    Ok(ProcWordsOutcome::Parked { ticket })
                                }
                                Err(reason) => {
                                    write_exit_err(ret_words, codec, &reason)?;
                                    Ok(ProcWordsOutcome::Ready {
                                        force_safepoint: false,
                                    })
                                }
                            }
                        } else {
                            let rep_sw = *reply_slot_words;
                            match turn.ctx.call_gen_server_envelope(server, env, timeout_ms) {
                                Ok(Ok(rep_env)) => {
                                    ret_words.fill(0);
                                    unpack_reply_envelope_words(
                                        rep_env,
                                        *reply_tag32,
                                        *reply_fixed_words,
                                        reply_shape,
                                        codec,
                                        &mut ret_words[1..1 + rep_sw],
                                    )?;
                                    let force_safepoint =
                                        turn.ctx.reds_left() <= 0 || turn.ctx.is_force_exiting();
                                    Ok(ProcWordsOutcome::Ready { force_safepoint })
                                }
                                Ok(Err((reply_token, mut call_monitor))) => {
                                    if timeout_ms == 0 {
                                        match turn.ctx.poll_gen_call_envelope(
                                            reply_token,
                                            &mut call_monitor,
                                            Timeout::Ms(0),
                                        ) {
                                            CallPoll::Ready(rep_env) => {
                                                ret_words.fill(0);
                                                unpack_reply_envelope_words(
                                                    rep_env,
                                                    *reply_tag32,
                                                    *reply_fixed_words,
                                                    reply_shape,
                                                    codec,
                                                    &mut ret_words[1..1 + rep_sw],
                                                )?;
                                            }
                                            CallPoll::ServerExited(reason) => {
                                                write_exit_err(ret_words, codec, &reason)?;
                                            }
                                            _ => {
                                                ret_words.fill(0);
                                                ret_words[0] = 1;
                                            }
                                        }
                                        return Ok(ProcWordsOutcome::Ready {
                                            force_safepoint: false,
                                        });
                                    }
                                    let Some(ticket) = ticket_fn() else {
                                        if let Some(mref) = call_monitor {
                                            turn.ctx.demonitor(mref, true);
                                        }
                                        return Err(Fault::InvalidValue(
                                            "await ticket exhausted".into(),
                                        ));
                                    };
                                    *turn.pending = PendingWait::GsCall {
                                        ticket,
                                        reply_token,
                                        call_monitor,
                                        reply_tag32: *reply_tag32,
                                        reply_fixed_words: *reply_fixed_words,
                                        reply_slot_words: rep_sw,
                                        reply_can_fast_24: false,
                                        reply_shape: Some(Arc::clone(reply_shape)),
                                        timeout_ms,
                                    };
                                    Ok(ProcWordsOutcome::Parked { ticket })
                                }
                                Err(reason) => {
                                    write_exit_err(ret_words, codec, &reason)?;
                                    Ok(ProcWordsOutcome::Ready {
                                        force_safepoint: false,
                                    })
                                }
                            }
                        }
                    }
                    ProcOpMeta::GsCast {
                        tag32,
                        fixed_words,
                        slot_words,
                        shape,
                    } if arg_words.len() == 1 + *slot_words => {
                        let env = make_words_envelope(
                            EnvelopeKind::GenCast,
                            self.self_pid.raw(),
                            0,
                            *tag32,
                            *fixed_words,
                            shape,
                            &arg_words[1..1 + *slot_words],
                            codec,
                        )?;
                        turn.ctx.send_envelope(Pid::from_raw(arg_words[0]), env);
                        let force_safepoint =
                            turn.ctx.reds_left() <= 0 || turn.ctx.is_force_exiting();
                        Ok(ProcWordsOutcome::Ready { force_safepoint })
                    }
                    ProcOpMeta::GsStageReply {
                        tag32,
                        fixed_words,
                        slot_words,
                        shape,
                    } if arg_words.len() == *slot_words => {
                        if let Some(nw) = fixed_words.filter(|&n| n <= 3 && n == arg_words.len()) {
                            let mut w24 = InlineReply24([0u64; 3]);
                            w24.0[..nw].copy_from_slice(arg_words);
                            *turn.staged_gs_reply = StagedGsReply::Fast24(*tag32, w24);
                        } else {
                            let msg = codec.pack_msg(shape, arg_words)?;
                            *turn.staged_gs_reply = StagedGsReply::Unboxed(*tag32, msg);
                        }
                        Ok(ProcWordsOutcome::Ready {
                            force_safepoint: false,
                        })
                    }
                    ProcOpMeta::GsReplyTo {
                        tag32,
                        fixed_words,
                        slot_words,
                        shape,
                    } if arg_words.len() == 2 + *slot_words && ret_words.len() == 1 => {
                        let caller = Pid::from_raw(arg_words[0]);
                        let token = arg_words[1];
                        let payload_words = &arg_words[2..2 + *slot_words];
                        let fast_tag = (*tag32 & BASE_TAG_MASK).max(1);
                        let ok = if let Some(nw) =
                            fixed_words.filter(|&n| n <= 3 && n == payload_words.len())
                        {
                            let mut w24 = InlineReply24([0u64; 3]);
                            w24.0[..nw].copy_from_slice(payload_words);
                            let w24_copy = w24;
                            turn.ctx.reply_to_fast_or_env(
                                caller,
                                token,
                                Some(w24),
                                move || {
                                    Envelope::with_custom_tag(
                                        EnvelopeKind::GenReply,
                                        0,
                                        fast_tag,
                                        0,
                                        token,
                                        w24_copy,
                                    )
                                },
                            )
                        } else {
                            let msg = codec.pack_msg(shape, payload_words)?;
                            let unboxed_tag = fast_tag | UNBOXED_TAG_BIT;
                            turn.ctx.reply_to_fast_or_env::<InlineReply24>(
                                caller,
                                token,
                                None,
                                move || {
                                    Envelope::with_custom_tag(
                                        EnvelopeKind::GenReply,
                                        0,
                                        unboxed_tag,
                                        0,
                                        token,
                                        msg,
                                    )
                                },
                            )
                        };
                        ret_words[0] = u64::from(ok);
                        Ok(ProcWordsOutcome::Ready {
                            force_safepoint: false,
                        })
                    }
                    ProcOpMeta::GsTakeCall {
                        tag32,
                        fixed_words,
                        slot_words,
                        req_shape,
                    } if ret_words.len() == *slot_words + 2 => {
                        let env = turn.ctx.cursor_take(None).ok_or_else(|| {
                            Fault::InvalidValue("missing front GenCall envelope".into())
                        })?;
                        let caller = Pid::from_raw(env.sender_or_mref);
                        let reply_token = env.reply_token;
                        *turn.current_gs_from = Some((caller, reply_token));
                        unpack_typed_envelope_take_words(
                            env,
                            *tag32,
                            *fixed_words,
                            req_shape,
                            codec,
                            &mut ret_words[..*slot_words],
                        )?;
                        ret_words[*slot_words] = caller.raw();
                        ret_words[*slot_words + 1] = reply_token;
                        Ok(ProcWordsOutcome::Ready {
                            force_safepoint: false,
                        })
                    }
                    ProcOpMeta::GsTakeCast {
                        tag32,
                        fixed_words,
                        slot_words,
                        cast_shape,
                    } if ret_words.len() == *slot_words => {
                        let env = turn.ctx.cursor_take(None).ok_or_else(|| {
                            Fault::InvalidValue("missing front GenCast envelope".into())
                        })?;
                        unpack_typed_envelope_take_words(
                            env,
                            *tag32,
                            *fixed_words,
                            cast_shape,
                            codec,
                            ret_words,
                        )?;
                        Ok(ProcWordsOutcome::Ready {
                            force_safepoint: false,
                        })
                    }
                    ProcOpMeta::GsTakeInfoTerm {
                        slot_words,
                        out_shape,
                    } if ret_words.len() == *slot_words => {
                        let env = turn.ctx.cursor_take(None).ok_or_else(|| {
                            Fault::InvalidValue("missing front UserInfo envelope".into())
                        })?;
                        let val = decode_info_payload_enum(env);
                        codec.pack_value(out_shape, &val, ret_words)?;
                        Ok(ProcWordsOutcome::Ready {
                            force_safepoint: false,
                        })
                    }
                    ProcOpMeta::GsTakeInfoTyped {
                        tag32,
                        fixed_words,
                        slot_words,
                        info_shape,
                    } if ret_words.len() == *slot_words => {
                        let env = turn.ctx.cursor_take(None).ok_or_else(|| {
                            Fault::InvalidValue("missing front typed Info envelope".into())
                        })?;
                        unpack_typed_envelope_take_words(
                            env,
                            *tag32,
                            *fixed_words,
                            info_shape,
                            codec,
                            ret_words,
                        )?;
                        Ok(ProcWordsOutcome::Ready {
                            force_safepoint: false,
                        })
                    }
                    _ => Ok(ProcWordsOutcome::UseValuePath),
                }
            }
            ProcFastOp::SelfPid if ret_words.len() == 1 => {
                ret_words[0] = self.self_pid.raw();
                Ok(ProcWordsOutcome::Ready {
                    force_safepoint: false,
                })
            }
            ProcFastOp::SpawnFn | ProcFastOp::SpawnLinkFn | ProcFastOp::SpawnMonitorFn => {
                let is_link = matches!(fast_op, ProcFastOp::SpawnLinkFn);
                let is_mon = matches!(fast_op, ProcFastOp::SpawnMonitorFn);
                let expect_ret = if is_mon { 2 } else { 1 };
                if ret_words.len() != expect_ret
                    || self
                        .shared
                        .frame_opts
                        .shared
                        .as_ref()
                        .is_some_and(|b| b.is_control())
                {
                    return Ok(ProcWordsOutcome::UseValuePath);
                }
                let Some(table) = self.shared.spawn_stackless_jit.as_ref() else {
                    return Ok(ProcWordsOutcome::UseValuePath);
                };
                if table.closure_total_words != Some(arg_words.len()) || arg_words.is_empty() {
                    return Ok(ProcWordsOutcome::UseValuePath);
                }
                let tag = arg_words[0] as u32;
                let Some(entry) = table.entry_for_variant(tag) else {
                    return Ok(ProcWordsOutcome::UseValuePath);
                };
                let raw_pwords = if entry.uses_general_closure {
                    if entry.param_words > arg_words.len() {
                        return Ok(ProcWordsOutcome::UseValuePath);
                    }
                    &arg_words[..entry.param_words]
                } else {
                    if 1 + entry.param_words > arg_words.len() {
                        return Ok(ProcWordsOutcome::UseValuePath);
                    }
                    &arg_words[1..1 + entry.param_words]
                };
                let child_proc = if entry.params_have_heap {
                    let (exported, child_heap) =
                        codec.export_child_heap(&entry.param_shapes, raw_pwords)?;
                    CompactVmProc::Jit(ColdJitProc::new_unstarted(
                        Arc::clone(self.shared),
                        tag as u16,
                        &exported,
                        None,
                        child_heap,
                    ))
                } else {
                    CompactVmProc::Jit(ColdJitProc::new_unstarted(
                        Arc::clone(self.shared),
                        tag as u16,
                        raw_pwords,
                        None,
                        None,
                    ))
                };
                if is_mon {
                    let (pid, mref) = self
                        .shared
                        .handle
                        .spawn_monitor(self.self_pid, child_proc, compact_vm_proc_step)
                        .unwrap_or_else(|_| (Pid::INVALID, MonitorRef::from_raw(1).unwrap()));
                    ret_words[0] = pid.raw();
                    ret_words[1] = mref.raw();
                } else if is_link {
                    let pid = self
                        .shared
                        .handle
                        .spawn_link(self.self_pid, child_proc, compact_vm_proc_step)
                        .unwrap_or(Pid::INVALID);
                    ret_words[0] = pid.raw();
                } else {
                    let pid = self
                        .shared
                        .handle
                        .spawn_stateful(child_proc, compact_vm_proc_step)
                        .unwrap_or(Pid::INVALID);
                    ret_words[0] = pid.raw();
                }
                Ok(ProcWordsOutcome::Ready {
                    force_safepoint: false,
                })
            }
            ProcFastOp::GsStart | ProcFastOp::GsStartMonitor => {
                let is_monitor = matches!(fast_op, ProcFastOp::GsStartMonitor);
                if ret_words.len() != 3
                    || self
                        .shared
                        .frame_opts
                        .shared
                        .as_ref()
                        .is_some_and(|b| b.is_control())
                {
                    return Ok(ProcWordsOutcome::UseValuePath);
                }
                let Some(table) = self.shared.spawn_stackless_jit.as_ref() else {
                    return Ok(ProcWordsOutcome::UseValuePath);
                };
                let (link, closure_words) = if is_monitor {
                    (false, arg_words)
                } else {
                    if arg_words.is_empty() {
                        return Ok(ProcWordsOutcome::UseValuePath);
                    }
                    (arg_words[0] == 1, &arg_words[1..])
                };
                if table.closure_total_words != Some(closure_words.len())
                    || closure_words.is_empty()
                {
                    return Ok(ProcWordsOutcome::UseValuePath);
                }
                let tag = closure_words[0] as u32;
                let Some(entry) = table.entry_for_variant(tag) else {
                    return Ok(ProcWordsOutcome::UseValuePath);
                };
                let raw_pwords = if entry.uses_general_closure {
                    if entry.param_words > closure_words.len() {
                        return Ok(ProcWordsOutcome::UseValuePath);
                    }
                    &closure_words[..entry.param_words]
                } else {
                    if 1 + entry.param_words > closure_words.len() {
                        return Ok(ProcWordsOutcome::UseValuePath);
                    }
                    &closure_words[1..1 + entry.param_words]
                };
                let ack = Arc::new(GsInitAck {
                    starter: self.self_pid,
                    state: Mutex::new((None, None)),
                    handle: self.shared.handle.clone(),
                });
                let child_proc = if entry.params_have_heap {
                    let (exported, child_heap) =
                        codec.export_child_heap(&entry.param_shapes, raw_pwords)?;
                    CompactVmProc::Jit(ColdJitProc::new_unstarted(
                        Arc::clone(self.shared),
                        tag as u16,
                        &exported,
                        Some(Arc::clone(&ack)),
                        child_heap,
                    ))
                } else {
                    CompactVmProc::Jit(ColdJitProc::new_unstarted(
                        Arc::clone(self.shared),
                        tag as u16,
                        raw_pwords,
                        Some(Arc::clone(&ack)),
                        None,
                    ))
                };
                match self.shared.handle.spawn_gs_stateful(
                    Some(self.self_pid),
                    link,
                    is_monitor,
                    child_proc,
                    compact_vm_proc_step,
                ) {
                    Ok((cpid, cmref)) => {
                        if let Some(res) = ack.set_child(cpid, cmref) {
                            ret_words.fill(0);
                            match res {
                                Ok(()) => {
                                    ret_words[0] = 0;
                                    ret_words[1] = cpid.raw();
                                    if is_monitor {
                                        ret_words[2] = cmref.expect("monitor ref").raw();
                                    }
                                }
                                Err(reason) => {
                                    let r_w = encode_exit_reason_enum_words(&reason);
                                    ret_words[0] = 1;
                                    ret_words[1] = r_w[0];
                                    ret_words[2] = r_w[1];
                                }
                            }
                            return Ok(ProcWordsOutcome::Ready {
                                force_safepoint: false,
                            });
                        }
                        let Some(ticket) = ticket_fn() else {
                            return Err(Fault::InvalidValue("await ticket exhausted".into()));
                        };
                        let mut turn = self.turn.borrow_mut();
                        *turn.pending = PendingWait::GsStart {
                            ticket,
                            ack,
                            with_monitor: is_monitor,
                        };
                        Ok(ProcWordsOutcome::Parked { ticket })
                    }
                    Err(_) => {
                        ret_words.fill(0);
                        let r_w = encode_exit_reason_enum_words(&ExitReason::Noproc);
                        ret_words[0] = 1;
                        ret_words[1] = r_w[0];
                        ret_words[2] = r_w[1];
                        Ok(ProcWordsOutcome::Ready {
                            force_safepoint: false,
                        })
                    }
                }
            }
            ProcFastOp::RecvRewind => {
                let mut turn = self.turn.borrow_mut();
                let serial = arg_words.first().copied().filter(|&s| s != 0);
                *turn.active_mark_ref = serial;
                *turn.recv_deadline = None;
                turn.ctx.cursor_rewind(serial);
                Ok(ProcWordsOutcome::Ready {
                    force_safepoint: false,
                })
            }
            ProcFastOp::RecvWait if ret_words.len() == 1 => {
                let mut turn = self.turn.borrow_mut();
                let timeout_ms = arg_words.first().copied().unwrap_or(TIMEOUT_INFINITY);
                if let Some(env) = turn.ctx.cursor_peek() {
                    let tag = ((env.kind as u64) << 32) | (env.type_tag_id as u64);
                    ret_words[0] = tag.max(1);
                    return Ok(ProcWordsOutcome::Ready {
                        force_safepoint: false,
                    });
                }
                let rem_ms = if timeout_ms == TIMEOUT_INFINITY {
                    *turn.recv_deadline = None;
                    TIMEOUT_INFINITY
                } else if timeout_ms == 0 {
                    *turn.recv_deadline = None;
                    0
                } else {
                    let now = Instant::now();
                    let dl = *turn
                        .recv_deadline
                        .get_or_insert_with(|| now + Duration::from_millis(timeout_ms));
                    if now >= dl {
                        0
                    } else {
                        dl.saturating_duration_since(now)
                            .as_millis()
                            .clamp(1, (TIMEOUT_INFINITY - 1) as u128) as u64
                    }
                };
                if rem_ms == 0 {
                    *turn.recv_deadline = None;
                    let _ = turn.ctx.take_timeout_fired();
                    turn.ctx.cursor_rewind(None);
                    ret_words[0] = 0;
                    return Ok(ProcWordsOutcome::Ready {
                        force_safepoint: false,
                    });
                }
                let _ = turn.ctx.take_timeout_fired();
                let Some(ticket) = ticket_fn() else {
                    return Err(Fault::InvalidValue("await ticket exhausted".into()));
                };
                *turn.pending = PendingWait::Recv {
                    ticket,
                    timeout_ms: rem_ms,
                };
                Ok(ProcWordsOutcome::Parked { ticket })
            }
            ProcFastOp::RecvSkip => {
                let mut turn = self.turn.borrow_mut();
                turn.ctx.cursor_skip();
                Ok(ProcWordsOutcome::Ready {
                    force_safepoint: false,
                })
            }
            ProcFastOp::RecvDrop => {
                let mut turn = self.turn.borrow_mut();
                *turn.recv_deadline = None;
                let clear_mark = turn.active_mark_ref.take();
                let _ = turn.ctx.cursor_take(clear_mark);
                Ok(ProcWordsOutcome::Ready {
                    force_safepoint: false,
                })
            }
            ProcFastOp::GsWaitEvent if ret_words.len() == 1 => {
                let mut turn = self.turn.borrow_mut();
                let timeout_ms = arg_words.first().copied().unwrap_or(TIMEOUT_INFINITY);
                if let Some(ev_code) = poll_gs_front_event(turn.ctx) {
                    ret_words[0] = ev_code;
                    return Ok(ProcWordsOutcome::Ready {
                        force_safepoint: false,
                    });
                }
                if timeout_ms == 0 {
                    let _ = turn.ctx.take_timeout_fired();
                    ret_words[0] = 2;
                    return Ok(ProcWordsOutcome::Ready {
                        force_safepoint: false,
                    });
                }
                let _ = turn.ctx.take_timeout_fired();
                let Some(ticket) = ticket_fn() else {
                    return Err(Fault::InvalidValue("await ticket exhausted".into()));
                };
                *turn.pending = PendingWait::GsEvent { ticket, timeout_ms };
                Ok(ProcWordsOutcome::Parked { ticket })
            }
            ProcFastOp::GsTakeExit if ret_words.len() == 3 => {
                let mut turn = self.turn.borrow_mut();
                let env = turn.ctx.cursor_take(None).ok_or_else(|| {
                    Fault::InvalidValue("missing front SysExit/SysControl envelope".into())
                })?;
                let from_pid = Pid::from_raw(env.sender_or_mref);
                let reason = env.try_take::<ExitReason>().unwrap_or(ExitReason::Shutdown);
                let r_w = encode_exit_reason_enum_words(&reason);
                ret_words[0] = from_pid.raw();
                ret_words[1] = r_w[0];
                ret_words[2] = r_w[1];
                Ok(ProcWordsOutcome::Ready {
                    force_safepoint: false,
                })
            }
            ProcFastOp::GsTakeDown if ret_words.len() == 4 => {
                let mut turn = self.turn.borrow_mut();
                let env = turn.ctx.cursor_take(None).ok_or_else(|| {
                    Fault::InvalidValue("missing front SysDown envelope".into())
                })?;
                let mref = MonitorRef::from_raw(env.sender_or_mref)
                    .unwrap_or_else(|| MonitorRef::from_raw(1).unwrap());
                let dead_pid = Pid::from_raw(env.reply_token);
                let reason = env.try_take::<ExitReason>().unwrap_or(ExitReason::Normal);
                let r_w = encode_exit_reason_enum_words(&reason);
                ret_words[0] = mref.raw();
                ret_words[1] = dead_pid.raw();
                ret_words[2] = r_w[0];
                ret_words[3] = r_w[1];
                Ok(ProcWordsOutcome::Ready {
                    force_safepoint: false,
                })
            }
            ProcFastOp::GsCommitReply => {
                let mut turn = self.turn.borrow_mut();
                let staged = std::mem::replace(turn.staged_gs_reply, StagedGsReply::None);
                if let Some((caller, token)) = turn.current_gs_from.take() {
                    match staged {
                        StagedGsReply::Fast24(tag32, w24) => {
                            let fast_tag = (tag32 & BASE_TAG_MASK).max(1);
                            let w24_copy = w24;
                            let _ = turn.ctx.reply_to_fast_or_env(
                                caller,
                                token,
                                Some(w24),
                                move || {
                                    Envelope::with_custom_tag(
                                        EnvelopeKind::GenReply,
                                        0,
                                        fast_tag,
                                        0,
                                        token,
                                        w24_copy,
                                    )
                                },
                            );
                        }
                        StagedGsReply::Unboxed(tag32, msg) => {
                            let unboxed_tag = ((tag32 & BASE_TAG_MASK).max(1)) | UNBOXED_TAG_BIT;
                            let _ = turn.ctx.reply_to_fast_or_env::<InlineReply24>(
                                caller,
                                token,
                                None,
                                move || {
                                    Envelope::with_custom_tag(
                                        EnvelopeKind::GenReply,
                                        0,
                                        unboxed_tag,
                                        0,
                                        token,
                                        msg,
                                    )
                                },
                            );
                        }
                        StagedGsReply::Value(tag32, shape, resp) => {
                            let _ = deliver_gs_reply(turn.ctx, caller, token, tag32, &shape, resp);
                        }
                        StagedGsReply::None => {}
                    }
                }
                Ok(ProcWordsOutcome::Ready {
                    force_safepoint: false,
                })
            }
            ProcFastOp::GsDiscardFront => {
                let mut turn = self.turn.borrow_mut();
                let _ = turn.ctx.cursor_take(None);
                Ok(ProcWordsOutcome::Ready {
                    force_safepoint: false,
                })
            }
            ProcFastOp::GsIsParent if arg_words.len() == 1 && ret_words.len() == 1 => {
                let turn = self.turn.borrow();
                let is_p = turn.ctx.parent_pid() == Some(Pid::from_raw(arg_words[0]));
                ret_words[0] = u64::from(is_p);
                Ok(ProcWordsOutcome::Ready {
                    force_safepoint: false,
                })
            }
            ProcFastOp::GsInitAckOk => {
                let mut turn = self.turn.borrow_mut();
                if let Some(ack) = turn.gs_init_ack.take() {
                    ack.resolve(Ok(()));
                }
                Ok(ProcWordsOutcome::Ready {
                    force_safepoint: false,
                })
            }
            ProcFastOp::GsInitAckErr if !arg_words.is_empty() => {
                let reason = decode_exit_reason_words(arg_words);
                let mut turn = self.turn.borrow_mut();
                if let Some(ack) = turn.gs_init_ack.take() {
                    ack.resolve(Err(reason));
                }
                Ok(ProcWordsOutcome::Ready {
                    force_safepoint: false,
                })
            }
            ProcFastOp::ExitSignal if arg_words.len() >= 2 && ret_words.len() == 1 => {
                let target = Pid::from_raw(arg_words[0]);
                let reason = decode_exit_reason_words(&arg_words[1..]);
                let mut turn = self.turn.borrow_mut();
                if target == self.self_pid {
                    let Some(ticket) = ticket_fn() else {
                        return Err(Fault::InvalidValue("await ticket exhausted".into()));
                    };
                    *turn.pending_self_exit = Some(reason);
                    return Ok(ProcWordsOutcome::Parked { ticket });
                }
                ret_words[0] = u64::from(turn.ctx.exit_signal(target, reason));
                Ok(ProcWordsOutcome::Ready {
                    force_safepoint: false,
                })
            }
            ProcFastOp::ExitSelf if !arg_words.is_empty() => {
                let reason = decode_exit_reason_words(arg_words);
                let Some(ticket) = ticket_fn() else {
                    return Err(Fault::InvalidValue("await ticket exhausted".into()));
                };
                let mut turn = self.turn.borrow_mut();
                *turn.pending_self_exit = Some(reason);
                Ok(ProcWordsOutcome::Parked { ticket })
            }
            ProcFastOp::Hibernate => {
                let mut turn = self.turn.borrow_mut();
                *turn.hibernate_requested = true;
                turn.ctx.hibernate_shrink_now();
                codec.request_hibernate_gc();
                Ok(ProcWordsOutcome::Ready {
                    force_safepoint: false,
                })
            }
            ProcFastOp::ProcInfo if arg_words.len() == 1 && ret_words.len() == 6 => {
                let mut turn = self.turn.borrow_mut();
                ret_words.fill(0);
                if let Some(info) = turn.ctx.process_info(Pid::from_raw(arg_words[0])) {
                    let mem_bytes = 320u64 + (info.approx_qlen as u64) * 72;
                    ret_words[0] = 1;
                    ret_words[1] = 1;
                    ret_words[2] = info.approx_qlen as u64;
                    ret_words[3] = info.reductions_total;
                    ret_words[4] = u64::from(info.trap_exit);
                    ret_words[5] = mem_bytes;
                }
                Ok(ProcWordsOutcome::Ready {
                    force_safepoint: false,
                })
            }
            ProcFastOp::MakeRef if ret_words.len() == 3 => {
                let mut turn = self.turn.borrow_mut();
                let serial = turn.ctx.make_ref();
                ret_words[0] = 1;
                ret_words[1] = self.self_pid.raw();
                ret_words[2] = serial;
                Ok(ProcWordsOutcome::Ready {
                    force_safepoint: false,
                })
            }
            ProcFastOp::RefEq if arg_words.len() == 6 && ret_words.len() == 1 => {
                ret_words[0] = u64::from(arg_words[..3] == arg_words[3..6]);
                Ok(ProcWordsOutcome::Ready {
                    force_safepoint: false,
                })
            }
            ProcFastOp::Link if arg_words.len() == 1 && ret_words.len() == 1 => {
                let mut turn = self.turn.borrow_mut();
                ret_words[0] = u64::from(turn.ctx.link(Pid::from_raw(arg_words[0])));
                Ok(ProcWordsOutcome::Ready {
                    force_safepoint: false,
                })
            }
            ProcFastOp::Unlink if arg_words.len() == 1 => {
                let mut turn = self.turn.borrow_mut();
                turn.ctx.unlink(Pid::from_raw(arg_words[0]));
                Ok(ProcWordsOutcome::Ready {
                    force_safepoint: false,
                })
            }
            ProcFastOp::TrapExit if arg_words.len() == 1 && ret_words.len() == 1 => {
                let mut turn = self.turn.borrow_mut();
                ret_words[0] = u64::from(turn.ctx.trap_exit(arg_words[0] != 0));
                Ok(ProcWordsOutcome::Ready {
                    force_safepoint: false,
                })
            }
            ProcFastOp::Monitor if arg_words.len() == 1 && ret_words.len() == 1 => {
                let mut turn = self.turn.borrow_mut();
                ret_words[0] = turn.ctx.monitor(Pid::from_raw(arg_words[0])).raw();
                Ok(ProcWordsOutcome::Ready {
                    force_safepoint: false,
                })
            }
            ProcFastOp::Demonitor if arg_words.len() == 2 && ret_words.len() == 1 => {
                let mut turn = self.turn.borrow_mut();
                let ok = MonitorRef::from_raw(arg_words[0])
                    .is_some_and(|m| turn.ctx.demonitor(m, arg_words[1] != 0));
                ret_words[0] = u64::from(ok);
                Ok(ProcWordsOutcome::Ready {
                    force_safepoint: false,
                })
            }
            ProcFastOp::Register if arg_words.len() == 2 && ret_words.len() == 1 => {
                let mut turn = self.turn.borrow_mut();
                let ok = AtomId::from_raw(arg_words[0]).is_some_and(|a| {
                    turn.ctx
                        .register(atom_key_u32(a), Pid::from_raw(arg_words[1]))
                });
                ret_words[0] = u64::from(ok);
                Ok(ProcWordsOutcome::Ready {
                    force_safepoint: false,
                })
            }
            ProcFastOp::Unregister if arg_words.len() == 1 && ret_words.len() == 1 => {
                let mut turn = self.turn.borrow_mut();
                let ok = AtomId::from_raw(arg_words[0])
                    .is_some_and(|a| turn.ctx.unregister(atom_key_u32(a)));
                ret_words[0] = u64::from(ok);
                Ok(ProcWordsOutcome::Ready {
                    force_safepoint: false,
                })
            }
            ProcFastOp::Whereis if arg_words.len() == 1 && ret_words.len() == 2 => {
                let mut turn = self.turn.borrow_mut();
                match AtomId::from_raw(arg_words[0])
                    .and_then(|a| turn.ctx.whereis(atom_key_u32(a)))
                {
                    Some(pid) => {
                        ret_words[0] = 1;
                        ret_words[1] = pid.raw();
                    }
                    None => {
                        ret_words[0] = 0;
                        ret_words[1] = 0;
                    }
                }
                Ok(ProcWordsOutcome::Ready {
                    force_safepoint: false,
                })
            }
            ProcFastOp::IsAlive if arg_words.len() == 1 && ret_words.len() == 1 => {
                let mut turn = self.turn.borrow_mut();
                ret_words[0] = u64::from(turn.ctx.is_alive(Pid::from_raw(arg_words[0])));
                Ok(ProcWordsOutcome::Ready {
                    force_safepoint: false,
                })
            }
            ProcFastOp::CancelTimer if arg_words.len() == 1 && ret_words.len() == 1 => {
                let mut turn = self.turn.borrow_mut();
                let ok = TimerRef::from_raw(arg_words[0])
                    .is_some_and(|t| turn.ctx.cancel_timer(t));
                ret_words[0] = u64::from(ok);
                Ok(ProcWordsOutcome::Ready {
                    force_safepoint: false,
                })
            }
            ProcFastOp::TimeoutI64 if arg_words.len() == 1 && ret_words.len() == 1 => {
                let n = arg_words[0] as i64;
                if n < 0 {
                    return Err(Fault::InvalidValue(
                        "timeout milliseconds cannot be negative".into(),
                    ));
                }
                ret_words[0] = (n as u64).min(TIMEOUT_INFINITY - 1);
                Ok(ProcWordsOutcome::Ready {
                    force_safepoint: false,
                })
            }
            ProcFastOp::TimeoutAtom if arg_words.len() == 1 && ret_words.len() == 1 => {
                if AtomId::from_raw(arg_words[0]).is_some_and(|a| a.as_str() == "infinity") {
                    ret_words[0] = TIMEOUT_INFINITY;
                    Ok(ProcWordsOutcome::Ready {
                        force_safepoint: false,
                    })
                } else {
                    Err(Fault::InvalidValue(
                        "timeout atom must be `'infinity'`".into(),
                    ))
                }
            }
            _ => {
                let _ = callee;
                Ok(ProcWordsOutcome::UseValuePath)
            }
        }
    }

    #[inline]
    fn proc_op_inline(
        &self,
        callee: &str,
        args: &mut [Value],
        result_shape: Option<&ValueShape>,
        ticket_fn: &mut dyn FnMut() -> Option<AwaitTicket>,
    ) -> Result<ProcInlineOutcome, Fault> {
        self.proc_op_inline_fast(
            ProcFastOp::classify(callee),
            callee,
            args,
            result_shape,
            ticket_fn,
        )
    }

    fn proc_op_inline_fast(
        &self,
        fast_op: ProcFastOp,
        callee: &str,
        args: &mut [Value],
        result_shape: Option<&ValueShape>,
        ticket_fn: &mut dyn FnMut() -> Option<AwaitTicket>,
    ) -> Result<ProcInlineOutcome, Fault> {
        // 0. Zero-string-compare fast path for `self()` and pre-classified polymorphic ops!
        if matches!(fast_op, ProcFastOp::SelfPid) {
            return Ok(ProcInlineOutcome::Ready(Some(encode_pid(self.self_pid))));
        }
        // 1. Specialized polymorphic C1M operations (`<PREFIX>__<16-hex-digest>`) via O(1) FastOpTable
        let poly_meta = match fast_op {
            ProcFastOp::Polymorphic { kind, digest } => self.shared.fast_ops.lookup(kind, digest),
            _ => None,
        };
        if poly_meta.is_some()
            || (callee.len() > 20
                && callee.as_bytes()[callee.len() - 17] == b'_'
                && callee.as_bytes()[callee.len() - 18] == b'_')
        {
            if let Some(meta) = poly_meta.or_else(|| self.shared.op_meta.get(callee)) {
                let mut turn = self.turn.borrow_mut();
                match meta {
                    ProcOpMeta::Send {
                        tag32,
                        fixed_words,
                        shape,
                        ..
                    } => {
                        let target = decode_pid(&args[0]).unwrap_or(Pid::INVALID);
                        let msg = std::mem::replace(&mut args[1], Value::None);
                        let env = make_typed_envelope_known(
                            EnvelopeKind::UserInfo,
                            self.self_pid.raw(),
                            0,
                            *tag32,
                            *fixed_words,
                            shape,
                            msg,
                        );
                        turn.ctx.send_envelope(target, env);
                        return Ok(ProcInlineOutcome::Ready(None));
                    }
                    ProcOpMeta::SendAfter { tag32, shape, .. } => {
                        let ms = match args[0] {
                            Value::U64(v) => v,
                            Value::I64(v) => v.max(0) as u64,
                            _ => 0,
                        };
                        let target = decode_pid(&args[1]).unwrap_or(Pid::INVALID);
                        let msg = std::mem::replace(&mut args[2], Value::None);
                        let env = make_typed_envelope(
                            EnvelopeKind::UserInfo,
                            self.self_pid.raw(),
                            0,
                            *tag32,
                            shape,
                            msg,
                        );
                        let tref = turn
                            .ctx
                            .send_envelope_after(ms, target, env)
                            .unwrap_or_else(|_| TimerRef::encode(0, 0, 0));
                        return Ok(ProcInlineOutcome::Ready(Some(encode_tref(tref))));
                    }
                    ProcOpMeta::RecvTryPeek { tag32, shape, .. } => {
                        let matched = turn.ctx.cursor_peek().and_then(|env| {
                            if env.kind == (EnvelopeKind::UserInfo as u8) {
                                decode_typed_envelope_peek(env, *tag32, shape)
                            } else if matches!(
                                EnvelopeKind::from_u8(env.kind),
                                Some(EnvelopeKind::SysExit | EnvelopeKind::SysDown)
                            ) {
                                try_synthesize_signal_tuple(env, shape)
                            } else {
                                None
                            }
                        });
                        let reply = match matched {
                            Some(v) => Value::Some(Box::new(v)),
                            None => Value::None,
                        };
                        return Ok(ProcInlineOutcome::Ready(Some(reply)));
                    }
                    ProcOpMeta::RecvWaitTake {
                        tag32,
                        is_opt,
                        wait_op_idx,
                        shape,
                        ..
                    } => {
                        *turn.active_mark_ref = None;
                        turn.ctx.cursor_rewind(None);
                        while let Some(env) = turn.ctx.cursor_peek() {
                            let matched_kind = if env.kind == (EnvelopeKind::UserInfo as u8) {
                                matches_typed_envelope_tag(env, *tag32)
                                    && decode_typed_envelope_peek(env, *tag32, shape).is_some()
                            } else if matches!(
                                EnvelopeKind::from_u8(env.kind),
                                Some(EnvelopeKind::SysExit | EnvelopeKind::SysDown)
                            ) {
                                try_synthesize_signal_tuple(env, shape).is_some()
                            } else {
                                false
                            };
                            if matched_kind {
                                *turn.recv_deadline = None;
                                let taken = turn
                                    .ctx
                                    .cursor_take(None)
                                    .expect("verified cursor envelope");
                                let val = if taken.kind == (EnvelopeKind::UserInfo as u8) {
                                    decode_typed_envelope_take(taken, *tag32, shape)
                                        .expect("verified typed envelope")
                                } else {
                                    try_synthesize_signal_tuple(&taken, shape)
                                        .expect("verified signal tuple")
                                };
                                let out_val = if *is_opt {
                                    Value::Some(Box::new(val))
                                } else {
                                    val
                                };
                                return Ok(ProcInlineOutcome::Ready(Some(out_val)));
                            }
                            turn.ctx.cursor_skip();
                        }
                        let timeout_ms = if *is_opt {
                            match args.first() {
                                Some(Value::U64(v)) => *v,
                                Some(Value::I64(v)) => (*v).max(0) as u64,
                                _ => TIMEOUT_INFINITY,
                            }
                        } else {
                            TIMEOUT_INFINITY
                        };
                        let rem_ms = if timeout_ms == TIMEOUT_INFINITY {
                            *turn.recv_deadline = None;
                            TIMEOUT_INFINITY
                        } else if timeout_ms == 0 {
                            *turn.recv_deadline = None;
                            turn.ctx.cursor_rewind(None);
                            return Ok(ProcInlineOutcome::Ready(Some(Value::None)));
                        } else {
                            let now = Instant::now();
                            let dl = *turn
                                .recv_deadline
                                .get_or_insert_with(|| now + Duration::from_millis(timeout_ms));
                            if turn.ctx.take_timeout_fired() || now >= dl {
                                *turn.recv_deadline = None;
                                turn.ctx.cursor_rewind(None);
                                return Ok(ProcInlineOutcome::Ready(Some(Value::None)));
                            }
                            dl.saturating_duration_since(now)
                                .as_millis()
                                .clamp(1, (TIMEOUT_INFINITY - 1) as u128)
                                as u64
                        };
                        let _ = turn.ctx.take_timeout_fired();
                        let Some(ticket) = ticket_fn() else {
                            return Err(Fault::InvalidValue("await ticket exhausted".into()));
                        };
                        *turn.pending = PendingWait::RecvWaitTake {
                            ticket,
                            wait_op_idx: *wait_op_idx,
                            timeout_ms: rem_ms,
                        };
                        return Ok(ProcInlineOutcome::Parked { ticket });
                    }
                    ProcOpMeta::RecvTake { tag32, shape, .. } => {
                        *turn.recv_deadline = None;
                        let clear_mark = turn.active_mark_ref.take();
                        let env = turn
                            .ctx
                            .cursor_take(clear_mark)
                            .expect("verified receive arm must have cursor envelope");
                        let val = if env.kind == (EnvelopeKind::UserInfo as u8) {
                            decode_typed_envelope_take(env, *tag32, shape)
                                .expect("verified receive take payload matches peeked shape")
                        } else {
                            try_synthesize_signal_tuple(&env, shape)
                                .expect("verified signal tuple matches peeked shape")
                        };
                        return Ok(ProcInlineOutcome::Ready(Some(val)));
                    }
                    ProcOpMeta::GsCall {
                        req_tag32,
                        req_shape,
                        reply_tag32,
                        reply_fixed_words,
                        reply_slot_words,
                        reply_can_fast_24,
                        reply_shape,
                        ..
                    } => {
                        if let Some(early_exit) = turn.last_inline_call_exit.take() {
                            return Ok(ProcInlineOutcome::Ready(Some(Value::Err(Box::new(
                                encode_call_error_exit(&early_exit),
                            )))));
                        }
                        let timeout_ms = match args[2] {
                            Value::U64(v) => v,
                            Value::I64(v) => v.max(0) as u64,
                            _ => 5000,
                        };
                        let server = decode_pid(&args[0]).unwrap_or(Pid::INVALID);
                        let req_val = std::mem::replace(&mut args[1], Value::None);
                        let env = make_typed_envelope(
                            EnvelopeKind::GenCall,
                            self.self_pid.raw(),
                            0,
                            *req_tag32,
                            req_shape,
                            req_val,
                        );
                        let (reply_token, mut call_monitor) =
                            match turn.ctx.start_gen_call_envelope(server, env) {
                                Ok(pair) => pair,
                                Err(reason) => {
                                    return Ok(ProcInlineOutcome::Ready(Some(Value::Err(
                                        Box::new(encode_call_error_exit(&reason)),
                                    ))));
                                }
                            };
                        let timeout = if timeout_ms == TIMEOUT_INFINITY {
                            Timeout::Infinity
                        } else {
                            Timeout::Ms(timeout_ms)
                        };
                        let fast_tag = (*reply_tag32 & BASE_TAG_MASK).max(1);
                        let poll: CallPoll<Value> = if *reply_can_fast_24 {
                            let shape_clone = Arc::clone(reply_shape);
                            turn.ctx.poll_gen_call_with_tag::<InlineReply24, Value>(
                                reply_token,
                                &mut call_monitor,
                                fast_tag,
                                timeout,
                                true,
                                move |w24| {
                                    read_words(&w24.0, &shape_clone)
                                        .map(|(v, _)| v)
                                        .unwrap_or(Value::None)
                                },
                            )
                        } else {
                            match turn.ctx.poll_gen_call_envelope(
                                reply_token,
                                &mut call_monitor,
                                timeout,
                            ) {
                                CallPoll::Ready(rep_env) => CallPoll::Ready(
                                    decode_typed_envelope_take(rep_env, *reply_tag32, reply_shape)
                                        .unwrap_or(Value::None),
                                ),
                                CallPoll::TimedOut => CallPoll::TimedOut,
                                CallPoll::ServerExited(r) => CallPoll::ServerExited(r),
                                CallPoll::Park(ms) => CallPoll::Park(ms),
                            }
                        };
                        match poll {
                            CallPoll::Ready(resp_val) => {
                                return Ok(ProcInlineOutcome::Ready(Some(Value::Ok(Box::new(
                                    resp_val,
                                )))));
                            }
                            CallPoll::TimedOut => {
                                let err_val = Value::Variant {
                                    tag: 0, // CallError::Timeout
                                    payload: None,
                                };
                                return Ok(ProcInlineOutcome::Ready(Some(Value::Err(Box::new(
                                    err_val,
                                )))));
                            }
                            CallPoll::ServerExited(reason) => {
                                return Ok(ProcInlineOutcome::Ready(Some(Value::Err(Box::new(
                                    encode_call_error_exit(&reason),
                                )))));
                            }
                            CallPoll::Park(park_ms) => {
                                let Some(ticket) = ticket_fn() else {
                                    if let Some(mref) = call_monitor {
                                        turn.ctx.demonitor(mref, true);
                                    }
                                    return Err(Fault::InvalidValue(
                                        "await ticket exhausted".into(),
                                    ));
                                };
                                *turn.pending = PendingWait::GsCall {
                                    ticket,
                                    reply_token,
                                    call_monitor,
                                    reply_tag32: *reply_tag32,
                                    reply_fixed_words: *reply_fixed_words,
                                    reply_slot_words: *reply_slot_words,
                                    reply_can_fast_24: *reply_can_fast_24,
                                    reply_shape: Some(Arc::clone(reply_shape)),
                                    timeout_ms: park_ms,
                                };
                                return Ok(ProcInlineOutcome::Parked { ticket });
                            }
                        }
                    }
                    ProcOpMeta::GsCast { tag32, shape, .. } => {
                        let server = decode_pid(&args[0]).unwrap_or(Pid::INVALID);
                        let msg = std::mem::replace(&mut args[1], Value::None);
                        let env = make_typed_envelope(
                            EnvelopeKind::GenCast,
                            self.self_pid.raw(),
                            0,
                            *tag32,
                            shape,
                            msg,
                        );
                        turn.ctx.send_envelope(server, env);
                        return Ok(ProcInlineOutcome::Ready(None));
                    }
                    ProcOpMeta::GsStageReply { tag32, shape, .. } => {
                        let resp = std::mem::replace(&mut args[0], Value::None);
                        *turn.staged_gs_reply =
                            StagedGsReply::Value(*tag32, Arc::clone(shape), resp);
                        return Ok(ProcInlineOutcome::Ready(None));
                    }
                    ProcOpMeta::GsReplyTo { tag32, shape, .. } => {
                        let caller = decode_pid(&args[0]).unwrap_or(Pid::INVALID);
                        let token = match args[1] {
                            Value::U64(v) => v,
                            _ => 0,
                        };
                        let resp = std::mem::replace(&mut args[2], Value::None);
                        let ok = deliver_gs_reply(turn.ctx, caller, token, *tag32, shape, resp);
                        return Ok(ProcInlineOutcome::Ready(Some(Value::Bool(ok))));
                    }
                    ProcOpMeta::GsTakeCall {
                        tag32, req_shape, ..
                    } => {
                        let env = turn.ctx.cursor_take(None).expect("front GenCall envelope");
                        let caller = Pid::from_raw(env.sender_or_mref);
                        let reply_token = env.reply_token;
                        *turn.current_gs_from = Some((caller, reply_token));
                        let req_val = decode_typed_envelope_take(env, *tag32, req_shape)
                            .expect("GenCall payload matches Call enum shape");
                        let from_any =
                            Value::Record(vec![encode_pid(caller), Value::U64(reply_token)]);
                        let pair = Value::Record(vec![req_val, from_any]);
                        return Ok(ProcInlineOutcome::Ready(Some(pair)));
                    }
                    ProcOpMeta::GsTakeCast {
                        tag32, cast_shape, ..
                    } => {
                        let env = turn.ctx.cursor_take(None).expect("front GenCast envelope");
                        let cast_val = decode_typed_envelope_take(env, *tag32, cast_shape)
                            .expect("GenCast payload matches Cast enum shape");
                        return Ok(ProcInlineOutcome::Ready(Some(cast_val)));
                    }
                    ProcOpMeta::GsTakeInfoTerm { .. } => {
                        let env = turn.ctx.cursor_take(None).expect("front UserInfo envelope");
                        return Ok(ProcInlineOutcome::Ready(Some(decode_info_payload_enum(env))));
                    }
                    ProcOpMeta::GsTakeInfoTyped {
                        tag32, info_shape, ..
                    } => {
                        let env = turn
                            .ctx
                            .cursor_take(None)
                            .expect("front typed Info envelope");
                        let val = decode_typed_envelope_take(env, *tag32, info_shape)
                            .expect("typed handle_info payload matches Info parameter type");
                        return Ok(ProcInlineOutcome::Ready(Some(val)));
                    }
                }
            }
        }

        // 2. Fixed-signature C1M Process & GenServer operations
        match callee {
            ps::PROC_SELF => Ok(ProcInlineOutcome::Ready(Some(encode_pid(self.self_pid)))),
            ps::PROC_SPAWN_FN => {
                let closure_val = std::mem::replace(&mut args[0], Value::None);
                let pid =
                    spawn_child_vm_shared(self.shared, self.self_pid, closure_val, false, false, None)
                        .map(|(p, _)| p)
                        .unwrap_or(Pid::INVALID);
                Ok(ProcInlineOutcome::Ready(Some(encode_pid(pid))))
            }
            ps::PROC_SPAWN_LINK_FN => {
                let closure_val = std::mem::replace(&mut args[0], Value::None);
                let pid =
                    spawn_child_vm_shared(self.shared, self.self_pid, closure_val, true, false, None)
                        .map(|(p, _)| p)
                        .unwrap_or(Pid::INVALID);
                Ok(ProcInlineOutcome::Ready(Some(encode_pid(pid))))
            }
            ps::PROC_SPAWN_MONITOR_FN => {
                let closure_val = std::mem::replace(&mut args[0], Value::None);
                let (pid, mref) =
                    spawn_child_vm_shared(self.shared, self.self_pid, closure_val, false, true, None)
                        .map(|(p, m)| (p, m.unwrap()))
                        .unwrap_or_else(|_| (Pid::INVALID, MonitorRef::from_raw(1).unwrap()));
                Ok(ProcInlineOutcome::Ready(Some(Value::Record(vec![
                    encode_pid(pid),
                    encode_mref(mref),
                ]))))
            }
            ps::PROC_GS_START | ps::PROC_GS_START_MONITOR => {
                let is_monitor = callee == ps::PROC_GS_START_MONITOR;
                let (link, closure_val) = if is_monitor {
                    (false, std::mem::replace(&mut args[0], Value::None))
                } else {
                    let lnk = matches!(args.first(), Some(Value::U64(1)));
                    (lnk, std::mem::replace(&mut args[1], Value::None))
                };
                let ack = Arc::new(GsInitAck {
                    starter: self.self_pid,
                    state: Mutex::new((None, None)),
                    handle: self.shared.handle.clone(),
                });
                match spawn_child_vm_shared(
                    self.shared,
                    self.self_pid,
                    closure_val,
                    link,
                    is_monitor,
                    Some(Arc::clone(&ack)),
                ) {
                    Ok((cpid, cmref)) => {
                        if let Some(res) = ack.set_child(cpid, cmref) {
                            let reply_val = match res {
                                Ok(()) => {
                                    let ok_inner = if is_monitor {
                                        Value::Record(vec![
                                            encode_pid(cpid),
                                            encode_mref(cmref.expect("monitor ref")),
                                        ])
                                    } else {
                                        encode_pid(cpid)
                                    };
                                    Value::Ok(Box::new(ok_inner))
                                }
                                Err(reason) => {
                                    Value::Err(Box::new(encode_exit_reason_enum(&reason)))
                                }
                            };
                            return Ok(ProcInlineOutcome::Ready(Some(reply_val)));
                        }
                        let Some(ticket) = ticket_fn() else {
                            return Err(Fault::InvalidValue("await ticket exhausted".into()));
                        };
                        let mut turn = self.turn.borrow_mut();
                        *turn.pending = PendingWait::GsStart {
                            ticket,
                            ack,
                            with_monitor: is_monitor,
                        };
                        Ok(ProcInlineOutcome::Parked { ticket })
                    }
                    Err(reason) => Ok(ProcInlineOutcome::Ready(Some(Value::Err(Box::new(
                        encode_exit_reason_enum(&reason),
                    ))))),
                }
            }
            ps::PROC_GS_INIT_ACK_OK => {
                let mut turn = self.turn.borrow_mut();
                if let Some(ack) = turn.gs_init_ack.take() {
                    ack.resolve(Ok(()));
                }
                Ok(ProcInlineOutcome::Ready(None))
            }
            ps::PROC_GS_INIT_ACK_ERR => {
                let reason = decode_exit_reason(&args[0]);
                let mut turn = self.turn.borrow_mut();
                if let Some(ack) = turn.gs_init_ack.take() {
                    ack.resolve(Err(reason));
                }
                Ok(ProcInlineOutcome::Ready(None))
            }
            ps::PROC_RECV_REWIND => {
                let serial = match args.first() {
                    Some(Value::U64(s)) if *s != 0 => Some(*s),
                    _ => None,
                };
                let mut turn = self.turn.borrow_mut();
                *turn.active_mark_ref = serial;
                *turn.recv_deadline = None;
                turn.ctx.cursor_rewind(serial);
                Ok(ProcInlineOutcome::Ready(None))
            }
            ps::PROC_RECV_WAIT => {
                let timeout_ms = match args.first() {
                    Some(Value::U64(v)) => *v,
                    _ => TIMEOUT_INFINITY,
                };
                let mut turn = self.turn.borrow_mut();
                if let Some(env) = turn.ctx.cursor_peek() {
                    let tag = ((env.kind as u64) << 32) | (env.type_tag_id as u64);
                    return Ok(ProcInlineOutcome::Ready(Some(Value::U64(tag.max(1)))));
                }
                let rem_ms = if timeout_ms == TIMEOUT_INFINITY {
                    *turn.recv_deadline = None;
                    TIMEOUT_INFINITY
                } else if timeout_ms == 0 {
                    *turn.recv_deadline = None;
                    0
                } else {
                    let now = Instant::now();
                    let dl = *turn
                        .recv_deadline
                        .get_or_insert_with(|| now + Duration::from_millis(timeout_ms));
                    if now >= dl {
                        0
                    } else {
                        dl.saturating_duration_since(now)
                            .as_millis()
                            .clamp(1, (TIMEOUT_INFINITY - 1) as u128) as u64
                    }
                };
                if rem_ms == 0 {
                    *turn.recv_deadline = None;
                    let _ = turn.ctx.take_timeout_fired();
                    turn.ctx.cursor_rewind(None);
                    return Ok(ProcInlineOutcome::Ready(Some(Value::U64(0))));
                }
                let _ = turn.ctx.take_timeout_fired();
                let Some(ticket) = ticket_fn() else {
                    return Err(Fault::InvalidValue("await ticket exhausted".into()));
                };
                *turn.pending = PendingWait::Recv {
                    ticket,
                    timeout_ms: rem_ms,
                };
                Ok(ProcInlineOutcome::Parked { ticket })
            }
            ps::PROC_RECV_DROP => {
                let mut turn = self.turn.borrow_mut();
                *turn.recv_deadline = None;
                let clear_mark = turn.active_mark_ref.take();
                let _ = turn.ctx.cursor_take(clear_mark);
                Ok(ProcInlineOutcome::Ready(None))
            }
            ps::PROC_RECV_SKIP => {
                let mut turn = self.turn.borrow_mut();
                turn.ctx.cursor_skip();
                Ok(ProcInlineOutcome::Ready(None))
            }
            ps::PROC_GS_WAIT_EVENT => {
                let timeout_ms = match args.first() {
                    Some(Value::U64(v)) => *v,
                    _ => TIMEOUT_INFINITY,
                };
                let mut turn = self.turn.borrow_mut();
                if let Some(ev_code) = poll_gs_front_event(turn.ctx) {
                    return Ok(ProcInlineOutcome::Ready(Some(Value::U64(ev_code))));
                }
                if timeout_ms == 0 {
                    let _ = turn.ctx.take_timeout_fired();
                    return Ok(ProcInlineOutcome::Ready(Some(Value::U64(2))));
                }
                let _ = turn.ctx.take_timeout_fired();
                let Some(ticket) = ticket_fn() else {
                    return Err(Fault::InvalidValue("await ticket exhausted".into()));
                };
                *turn.pending = PendingWait::GsEvent { ticket, timeout_ms };
                Ok(ProcInlineOutcome::Parked { ticket })
            }
            ps::PROC_GS_TAKE_EXIT => {
                let mut turn = self.turn.borrow_mut();
                let env = turn
                    .ctx
                    .cursor_take(None)
                    .expect("front SysExit/SysControl envelope");
                let from_pid = Pid::from_raw(env.sender_or_mref);
                let reason = env.try_take::<ExitReason>().unwrap_or(ExitReason::Shutdown);
                let pair = Value::Record(vec![
                    encode_pid(from_pid),
                    encode_exit_reason_enum(&reason),
                ]);
                Ok(ProcInlineOutcome::Ready(Some(pair)))
            }
            ps::PROC_GS_TAKE_DOWN => {
                let mut turn = self.turn.borrow_mut();
                let env = turn.ctx.cursor_take(None).expect("front SysDown envelope");
                let mref = MonitorRef::from_raw(env.sender_or_mref)
                    .unwrap_or_else(|| MonitorRef::from_raw(1).unwrap());
                let dead_pid = Pid::from_raw(env.reply_token);
                let reason = env.try_take::<ExitReason>().unwrap_or(ExitReason::Normal);
                let tup = Value::Record(vec![
                    encode_mref(mref),
                    encode_pid(dead_pid),
                    encode_exit_reason_enum(&reason),
                ]);
                Ok(ProcInlineOutcome::Ready(Some(tup)))
            }
            ps::PROC_GS_DISCARD_FRONT => {
                let mut turn = self.turn.borrow_mut();
                let _ = turn.ctx.cursor_take(None);
                Ok(ProcInlineOutcome::Ready(None))
            }
            ps::PROC_GS_COMMIT_REPLY => {
                let mut turn = self.turn.borrow_mut();
                let staged = std::mem::replace(turn.staged_gs_reply, StagedGsReply::None);
                if let Some((caller, token)) = turn.current_gs_from.take() {
                    match staged {
                        StagedGsReply::Fast24(tag32, w24) => {
                            let fast_tag = (tag32 & BASE_TAG_MASK).max(1);
                            let w24_copy = w24;
                            let _ = turn.ctx.reply_to_fast_or_env(
                                caller,
                                token,
                                Some(w24),
                                move || {
                                    Envelope::with_custom_tag(
                                        EnvelopeKind::GenReply,
                                        0,
                                        fast_tag,
                                        0,
                                        token,
                                        w24_copy,
                                    )
                                },
                            );
                        }
                        StagedGsReply::Unboxed(tag32, msg) => {
                            let unboxed_tag = ((tag32 & BASE_TAG_MASK).max(1)) | UNBOXED_TAG_BIT;
                            let _ = turn.ctx.reply_to_fast_or_env::<InlineReply24>(
                                caller,
                                token,
                                None,
                                move || {
                                    Envelope::with_custom_tag(
                                        EnvelopeKind::GenReply,
                                        0,
                                        unboxed_tag,
                                        0,
                                        token,
                                        msg,
                                    )
                                },
                            );
                        }
                        StagedGsReply::Value(tag32, shape, resp) => {
                            let _ = deliver_gs_reply(turn.ctx, caller, token, tag32, &shape, resp);
                        }
                        StagedGsReply::None => {}
                    }
                }
                Ok(ProcInlineOutcome::Ready(None))
            }
            ps::PROC_GS_IS_PARENT => {
                let candidate = decode_pid(&args[0]).unwrap_or(Pid::INVALID);
                let turn = self.turn.borrow();
                let is_p = turn.ctx.parent_pid() == Some(candidate);
                Ok(ProcInlineOutcome::Ready(Some(Value::Bool(is_p))))
            }
            ps::PROC_LINK => {
                let target = decode_pid(&args[0]).unwrap_or(Pid::INVALID);
                let mut turn = self.turn.borrow_mut();
                let ok = turn.ctx.link(target);
                Ok(ProcInlineOutcome::Ready(Some(Value::Bool(ok))))
            }
            ps::PROC_UNLINK => {
                let target = decode_pid(&args[0]).unwrap_or(Pid::INVALID);
                let mut turn = self.turn.borrow_mut();
                turn.ctx.unlink(target);
                Ok(ProcInlineOutcome::Ready(None))
            }
            ps::PROC_TRAP_EXIT => {
                let enable = matches!(args.first(), Some(Value::Bool(true)));
                let mut turn = self.turn.borrow_mut();
                let prev = turn.ctx.trap_exit(enable);
                Ok(ProcInlineOutcome::Ready(Some(Value::Bool(prev))))
            }
            ps::PROC_EXIT_SIGNAL => {
                let target = decode_pid(&args[0]).unwrap_or(Pid::INVALID);
                let reason = decode_exit_reason(&args[1]);
                let mut turn = self.turn.borrow_mut();
                if target == self.self_pid {
                    let Some(ticket) = ticket_fn() else {
                        return Err(Fault::InvalidValue("await ticket exhausted".into()));
                    };
                    *turn.pending_self_exit = Some(reason);
                    return Ok(ProcInlineOutcome::Parked { ticket });
                }
                let ok = turn.ctx.exit_signal(target, reason);
                Ok(ProcInlineOutcome::Ready(Some(Value::Bool(ok))))
            }
            ps::PROC_EXIT_SELF => {
                let reason = decode_exit_reason(&args[0]);
                let Some(ticket) = ticket_fn() else {
                    return Err(Fault::InvalidValue("await ticket exhausted".into()));
                };
                let mut turn = self.turn.borrow_mut();
                *turn.pending_self_exit = Some(reason);
                Ok(ProcInlineOutcome::Parked { ticket })
            }
            ps::PROC_MONITOR => {
                let target = decode_pid(&args[0]).unwrap_or(Pid::INVALID);
                let mut turn = self.turn.borrow_mut();
                let mref = turn.ctx.monitor(target);
                Ok(ProcInlineOutcome::Ready(Some(encode_mref(mref))))
            }
            ps::PROC_DEMONITOR => {
                let flush = matches!(args.get(1), Some(Value::Bool(true)));
                let mut turn = self.turn.borrow_mut();
                let ok = decode_mref(&args[0])
                    .map(|mref| turn.ctx.demonitor(mref, flush))
                    .unwrap_or(false);
                Ok(ProcInlineOutcome::Ready(Some(Value::Bool(ok))))
            }
            ps::PROC_REGISTER => {
                let mut turn = self.turn.borrow_mut();
                let ok = match (&args[0], decode_pid(&args[1])) {
                    (Value::Atom(a), Some(pid)) => turn.ctx.register(atom_key_u32(*a), pid),
                    _ => false,
                };
                Ok(ProcInlineOutcome::Ready(Some(Value::Bool(ok))))
            }
            ps::PROC_UNREGISTER => {
                let mut turn = self.turn.borrow_mut();
                let ok = match &args[0] {
                    Value::Atom(a) => turn.ctx.unregister(atom_key_u32(*a)),
                    _ => false,
                };
                Ok(ProcInlineOutcome::Ready(Some(Value::Bool(ok))))
            }
            ps::PROC_WHEREIS => {
                let mut turn = self.turn.borrow_mut();
                let found = match &args[0] {
                    Value::Atom(a) => turn.ctx.whereis(atom_key_u32(*a)),
                    _ => None,
                };
                let val = match found {
                    Some(pid) => Value::Some(Box::new(encode_pid(pid))),
                    None => Value::None,
                };
                Ok(ProcInlineOutcome::Ready(Some(val)))
            }
            ps::PROC_IS_ALIVE => {
                let mut turn = self.turn.borrow_mut();
                let alive = decode_pid(&args[0])
                    .map(|p| turn.ctx.is_alive(p))
                    .unwrap_or(false);
                Ok(ProcInlineOutcome::Ready(Some(Value::Bool(alive))))
            }
            ps::PROC_HIBERNATE => {
                let mut turn = self.turn.borrow_mut();
                *turn.hibernate_requested = true;
                turn.ctx.hibernate_shrink_now();
                Ok(ProcInlineOutcome::Ready(None))
            }
            ps::PROC_INFO => {
                let mut turn = self.turn.borrow_mut();
                let info_opt = decode_pid(&args[0]).and_then(|p| turn.ctx.process_info(p));
                let val = match info_opt {
                    Some(info) => {
                        let mem_bytes = 320u64 + (info.approx_qlen as u64) * 72;
                        Value::Some(Box::new(Value::Record(vec![
                            Value::Bool(true),
                            Value::U64(info.approx_qlen as u64),
                            Value::U64(info.reductions_total),
                            Value::Bool(info.trap_exit),
                            Value::U64(mem_bytes),
                        ])))
                    }
                    None => Value::None,
                };
                Ok(ProcInlineOutcome::Ready(Some(val)))
            }
            "__cel_local_op_ref_ref_eq_0" => {
                let eq = args.first() == args.get(1);
                Ok(ProcInlineOutcome::Ready(Some(Value::Bool(eq))))
            }
            ps::PROC_MAKE_REF | "__cel_local_op_ref_make_ref_0" => {
                let mut turn = self.turn.borrow_mut();
                let serial = turn.ctx.make_ref();
                Ok(ProcInlineOutcome::Ready(Some(Value::Record(vec![
                    Value::U64(1),
                    Value::U64(self.self_pid.raw()),
                    Value::U64(serial),
                ]))))
            }
            ps::PROC_CANCEL_TIMER => {
                let mut turn = self.turn.borrow_mut();
                let ok = decode_tref(&args[0])
                    .map(|t| turn.ctx.cancel_timer(t))
                    .unwrap_or(false);
                Ok(ProcInlineOutcome::Ready(Some(Value::Bool(ok))))
            }
            "__cel_proc_timeout_i64" => match args.first() {
                Some(Value::I64(n)) if *n >= 0 => {
                    let ms = (*n as u64).min(TIMEOUT_INFINITY - 1);
                    Ok(ProcInlineOutcome::Ready(Some(Value::U64(ms))))
                }
                _ => Err(Fault::InvalidValue(
                    "timeout milliseconds cannot be negative".into(),
                )),
            },
            "__cel_proc_timeout_atom" => match args.first() {
                Some(Value::Atom(a)) if a.as_str() == "infinity" => {
                    Ok(ProcInlineOutcome::Ready(Some(Value::U64(TIMEOUT_INFINITY))))
                }
                _ => Err(Fault::InvalidValue(
                    "timeout atom must be `'infinity'`".into(),
                )),
            },
            _ => {
                if let Some(reply) = self.table_point(callee, args, result_shape)? {
                    return Ok(ProcInlineOutcome::Ready(Some(reply)));
                }
                match ticket_fn() {
                    Some(ticket) => Ok(ProcInlineOutcome::Fallback { ticket }),
                    None => Err(Fault::InvalidValue("await ticket exhausted".into())),
                }
            }
        }
    }
}

impl VmProcessState {
    fn new(
        mut frame: Frame,
        shared: Arc<EngineShared>,
        is_root: bool,
        gs_init_ack: Option<Arc<GsInitAck>>,
    ) -> Self {
        frame.set_reusable(true);
        frame.set_keep_machine_across_await(true);
        Self {
            frame,
            shared,
            is_root,
            pooled_inactive: false,
            fuel_accounted: 0,
            active_mark_ref: None,
            recv_deadline: None,
            pending: PendingWait::None,
            pending_self_exit: None,
            last_inline_call_exit: None,
            hibernate_requested: false,
            current_gs_from: None,
            staged_gs_reply: StagedGsReply::None,
            gs_init_ack,
            process_dict: RefCell::new(None),
            table_slot: RefCell::new(None),
            owns_resources: false,
            lifetime: OnceLock::new(),
        }
    }

    fn reset_for_pool(&mut self) {
        if let Some(lt) = self.lifetime.take() {
            lt.store(false, Ordering::Release);
        }
        self.frame.recycle_all_buffers();
        self.pooled_inactive = true;
        self.is_root = false;
        self.fuel_accounted = 0;
        self.active_mark_ref = None;
        self.recv_deadline = None;
        self.pending = PendingWait::None;
        self.pending_self_exit = None;
        self.last_inline_call_exit = None;
        self.hibernate_requested = false;
        self.current_gs_from = None;
        self.staged_gs_reply = StagedGsReply::None;
        self.gs_init_ack = None;
        *self.process_dict.borrow_mut() = None;
        *self.table_slot.borrow_mut() = None;
        self.owns_resources = false;
    }

    fn step(&mut self, ctx: &mut ProcContext<'_>) -> StepOutcome {
        if ctx.is_force_exiting() {
            let reason = ctx.take_forced_exit_reason();
            self.shared
                .record_final_stats(&mut self.frame, &mut self.fuel_accounted);
            if let Some(ack) = self.gs_init_ack.take() {
                ack.resolve(Err(reason.clone()));
            }
            if self.is_root {
                self.shared
                    .root_signal
                    .complete(Err(crate::eval::Error::InvalidValue(format!(
                        "root process exited: {reason:?}"
                    ))));
            }
            return StepOutcome::Exited {
                reason,
                reds_used: ctx.reds_used(),
            };
        }

        // 1. Resume any parked wait before polling Cranelift/MIR frame!
        match std::mem::replace(&mut self.pending, PendingWait::None) {
            PendingWait::None => {}
            PendingWait::RecvWaitTake {
                ticket,
                wait_op_idx,
                timeout_ms,
            } => {
                let (desc_tag32, desc_fixed_words, desc_is_opt) = {
                    let d = &self.shared.wait_take_ops[wait_op_idx as usize];
                    (d.tag32, d.fixed_words, d.is_opt)
                };
                let fast_tag = (desc_tag32 & BASE_TAG_MASK).max(1);
                let mut resumed = false;
                while let Some((env_kind, env_tag)) =
                    ctx.cursor_peek().map(|e| (e.kind, e.type_tag_id))
                {
                    if env_kind == (EnvelopeKind::UserInfo as u8) {
                        if let Some(nw) = desc_fixed_words.filter(|&n| n <= 5) {
                            if env_tag == fast_tag {
                                self.recv_deadline = None;
                                let taken = ctx.cursor_take(None).expect("cursor_peek envelope");
                                if let Ok(w) = taken.try_take_with_tag::<InlineWords40>(fast_tag) {
                                    let resumed_inline = if desc_is_opt {
                                        let mut opt_w = [0u64; 6];
                                        opt_w[0] = 1;
                                        opt_w[1..1 + nw].copy_from_slice(&w.0[..nw]);
                                        self.frame.resume_inline_words(ticket, &opt_w[..1 + nw])
                                    } else {
                                        self.frame.resume_inline_words(ticket, &w.0[..nw])
                                    };
                                    if !resumed_inline {
                                        let val_opt = {
                                            let shape = &self.shared.wait_take_ops[wait_op_idx as usize].shape;
                                            read_words(&w.0, shape).map(|(v, _)| v)
                                        };
                                        if let Some(val) = val_opt {
                                            let out_v = if desc_is_opt {
                                                Value::Some(Box::new(val))
                                            } else {
                                                val
                                            };
                                            let _ = self.frame.resume_trusted(ticket, Some(out_v));
                                        }
                                    }
                                    resumed = true;
                                    break;
                                }
                            }
                        }
                        let matches_typed = {
                            let shape = &self.shared.wait_take_ops[wait_op_idx as usize].shape;
                            ctx.cursor_peek().is_some_and(|e| {
                                decode_typed_envelope_peek(e, desc_tag32, shape).is_some()
                            })
                        };
                        if matches_typed {
                            self.recv_deadline = None;
                            let taken = ctx.cursor_take(None).expect("cursor_peek envelope");
                            let val_opt = {
                                let shape = &self.shared.wait_take_ops[wait_op_idx as usize].shape;
                                decode_typed_envelope_take(taken, desc_tag32, shape)
                            };
                            if let Some(val) = val_opt {
                                let out_v = if desc_is_opt {
                                    Value::Some(Box::new(val))
                                } else {
                                    val
                                };
                                let _ = self.frame.resume_trusted(ticket, Some(out_v));
                                resumed = true;
                                break;
                            }
                        }
                        ctx.cursor_skip();
                    } else if matches!(
                        EnvelopeKind::from_u8(env_kind),
                        Some(EnvelopeKind::SysExit | EnvelopeKind::SysDown)
                    ) && {
                        let shape = &self.shared.wait_take_ops[wait_op_idx as usize].shape;
                        ctx.cursor_peek()
                            .is_some_and(|e| try_synthesize_signal_tuple(e, shape).is_some())
                    } {
                        self.recv_deadline = None;
                        let taken = ctx.cursor_take(None).expect("cursor_peek signal");
                        let val_opt = {
                            let shape = &self.shared.wait_take_ops[wait_op_idx as usize].shape;
                            try_synthesize_signal_tuple(&taken, shape)
                        };
                        if let Some(val) = val_opt {
                            let out_v = if desc_is_opt {
                                Value::Some(Box::new(val))
                            } else {
                                val
                            };
                            let _ = self.frame.resume_trusted(ticket, Some(out_v));
                            resumed = true;
                            break;
                        }
                    } else {
                        ctx.cursor_skip();
                    }
                }
                if !resumed {
                    let now = Instant::now();
                    let expired = desc_is_opt
                        && (timeout_ms == 0
                            || (timeout_ms != TIMEOUT_INFINITY
                                && (ctx.take_timeout_fired()
                                    || self.recv_deadline.is_some_and(|dl| now >= dl))));
                    if expired {
                        self.recv_deadline = None;
                        ctx.cursor_rewind(None);
                        let resumed_inline = desc_fixed_words
                            .filter(|&n| n <= 5)
                            .is_some_and(|nw| {
                                let zeros = [0u64; 6];
                                self.frame.resume_inline_words(ticket, &zeros[..1 + nw])
                            });
                        if !resumed_inline {
                            let _ = self.frame.resume_trusted(ticket, Some(Value::None));
                        }
                    } else {
                        let rem_ms = match self.recv_deadline {
                            Some(dl) if timeout_ms != TIMEOUT_INFINITY => dl
                                .saturating_duration_since(now)
                                .as_millis()
                                .clamp(1, (TIMEOUT_INFINITY - 1) as u128)
                                as u64,
                            _ => timeout_ms,
                        };
                        self.pending = PendingWait::RecvWaitTake {
                            ticket,
                            wait_op_idx,
                            timeout_ms: rem_ms,
                        };
                        return StepOutcome::WaitReceive {
                            timeout_ms: rem_ms,
                            reds_used: ctx.reds_used(),
                        };
                    }
                }
            }
            PendingWait::Recv { ticket, timeout_ms } => {
                if let Some(env) = ctx.cursor_peek() {
                    let tag = (((env.kind as u64) << 32) | (env.type_tag_id as u64)).max(1);
                    if !self.frame.resume_inline_words(ticket, &[tag]) {
                        let _ = self.frame.resume_trusted(ticket, Some(Value::U64(tag)));
                    }
                } else {
                    let now = Instant::now();
                    let expired = timeout_ms == 0
                        || (timeout_ms != TIMEOUT_INFINITY
                            && (ctx.take_timeout_fired()
                                || self.recv_deadline.is_some_and(|dl| now >= dl)));
                    if expired {
                        self.recv_deadline = None;
                        ctx.cursor_rewind(None);
                        if !self.frame.resume_inline_words(ticket, &[0]) {
                            let _ = self.frame.resume_trusted(ticket, Some(Value::U64(0)));
                        }
                    } else {
                        let rem_ms = match self.recv_deadline {
                            Some(dl) if timeout_ms != TIMEOUT_INFINITY => dl
                                .saturating_duration_since(now)
                                .as_millis()
                                .clamp(1, (TIMEOUT_INFINITY - 1) as u128)
                                as u64,
                            _ => timeout_ms,
                        };
                        self.pending = PendingWait::Recv {
                            ticket,
                            timeout_ms: rem_ms,
                        };
                        return StepOutcome::WaitReceive {
                            timeout_ms: rem_ms,
                            reds_used: ctx.reds_used(),
                        };
                    }
                }
            }
            PendingWait::GsEvent { ticket, timeout_ms } => {
                match poll_gs_front_event(ctx) {
                    Some(ev_code) => {
                        if !self.frame.resume_inline_words(ticket, &[ev_code]) {
                            let _ =
                                self.frame.resume_trusted(ticket, Some(Value::U64(ev_code)));
                        }
                    }
                    None => {
                        if timeout_ms == 0
                            || (timeout_ms != TIMEOUT_INFINITY && ctx.take_timeout_fired())
                        {
                            if !self.frame.resume_inline_words(ticket, &[2]) {
                                let _ = self.frame.resume_trusted(ticket, Some(Value::U64(2)));
                            }
                        } else {
                            self.pending = PendingWait::GsEvent { ticket, timeout_ms };
                            return StepOutcome::WaitReceive {
                                timeout_ms,
                                reds_used: ctx.reds_used(),
                            };
                        }
                    }
                }
            }
            PendingWait::GsCall {
                ticket,
                reply_token,
                mut call_monitor,
                reply_tag32,
                reply_fixed_words,
                reply_slot_words,
                reply_can_fast_24,
                reply_shape,
                timeout_ms,
            } => {
                if let Some(park_ms) = self.try_complete_gs_call(
                    ctx,
                    ticket,
                    reply_token,
                    &mut call_monitor,
                    reply_tag32,
                    reply_fixed_words,
                    reply_can_fast_24,
                    reply_shape.as_deref(),
                    timeout_ms,
                ) {
                    self.pending = PendingWait::GsCall {
                        ticket,
                        reply_token,
                        call_monitor,
                        reply_tag32,
                        reply_fixed_words,
                        reply_slot_words,
                        reply_can_fast_24,
                        reply_shape,
                        timeout_ms,
                    };
                    return StepOutcome::WaitCall {
                        timeout_ms: park_ms,
                        reds_used: ctx.reds_used(),
                    };
                }
            }
            PendingWait::GsStart {
                ticket,
                ack,
                with_monitor,
            } => {
                if let Some(((cpid, cmref), res)) = ack.poll_ready() {
                    let reply_val = match res {
                        Ok(()) => {
                            let ok_inner = if with_monitor {
                                Value::Record(vec![
                                    encode_pid(cpid),
                                    encode_mref(cmref.expect("monitor ref")),
                                ])
                            } else {
                                encode_pid(cpid)
                            };
                            Value::Ok(Box::new(ok_inner))
                        }
                        Err(reason) => Value::Err(Box::new(encode_exit_reason_enum(&reason))),
                    };
                    let _ = self.frame.resume_trusted(ticket, Some(reply_val));
                } else {
                    self.pending = PendingWait::GsStart {
                        ticket,
                        ack,
                        with_monitor,
                    };
                    return StepOutcome::WaitReceive {
                        timeout_ms: TIMEOUT_INFINITY,
                        reds_used: ctx.reds_used(),
                    };
                }
            }
            PendingWait::Sleep { ticket, deadline } => {
                let now = Instant::now();
                if now >= deadline {
                    let _ = ctx.take_timeout_fired();
                    let _ = self.frame.resume_trusted(ticket, None);
                } else {
                    let rem_ms = deadline
                        .saturating_duration_since(now)
                        .as_millis()
                        .clamp(1, (TIMEOUT_INFINITY - 1) as u128)
                        as u64;
                    self.pending = PendingWait::Sleep { ticket, deadline };
                    return StepOutcome::WaitReceive {
                        timeout_ms: rem_ms,
                        reds_used: ctx.reds_used(),
                    };
                }
            }
        }

        // 2. Cooperative 4000-Reductions Execution Slice Loop
        loop {
            if ctx.is_force_exiting() {
                let reason = ctx.take_forced_exit_reason();
                self.shared
                    .record_final_stats(&mut self.frame, &mut self.fuel_accounted);
                if let Some(ack) = self.gs_init_ack.take() {
                    ack.resolve(Err(reason.clone()));
                }
                if self.is_root {
                    self.shared
                        .root_signal
                        .complete(Err(crate::eval::Error::InvalidValue(format!(
                            "root process exited: {reason:?}"
                        ))));
                }
                return StepOutcome::Exited {
                    reason,
                    reds_used: ctx.reds_used(),
                };
            }
            if ctx.reds_left() <= 0 {
                return StepOutcome::Yielded {
                    reds_used: ctx.reds_used(),
                };
            }

            let slice_budget = (ctx.reds_left().clamp(1, 4000)) as u32;
            let fuel_before = self.frame.statistics().fuel_used;
            let self_pid = ctx.self_pid();
            let poll = {
                let direct_host = ProcDirectHost {
                    shared: &self.shared,
                    self_pid,
                    process_dict: &self.process_dict,
                    table_slot: &self.table_slot,
                    lifetime: &self.lifetime,
                    turn: RefCell::new(ProcTurnBorrow {
                        ctx,
                        active_mark_ref: &mut self.active_mark_ref,
                        recv_deadline: &mut self.recv_deadline,
                        pending: &mut self.pending,
                        pending_self_exit: &mut self.pending_self_exit,
                        last_inline_call_exit: &mut self.last_inline_call_exit,
                        hibernate_requested: &mut self.hibernate_requested,
                        current_gs_from: &mut self.current_gs_from,
                        staged_gs_reply: &mut self.staged_gs_reply,
                        gs_init_ack: &mut self.gs_init_ack,
                        owns_resources: &mut self.owns_resources,
                    }),
                };
                self.frame.poll_with_send(slice_budget, Some(&direct_host))
            };
            let fuel_after = self.frame.statistics().fuel_used;
            let spent = (fuel_after.saturating_sub(fuel_before)).max(1) as i64;
            let _ = ctx.charge_reds(spent);

            if self.hibernate_requested {
                self.hibernate_requested = false;
                if let Some(bufs) = self.frame.take_spare_buffers() {
                    bufs.recycle();
                }
            }

            match poll {
                Poll::Yielded => {
                    if ctx.reds_left() <= 0 {
                        return StepOutcome::Yielded {
                            reds_used: ctx.reds_used(),
                        };
                    }
                }
                Poll::Complete(reply) => {
                    self.shared
                        .record_final_stats(&mut self.frame, &mut self.fuel_accounted);
                    if let Some(ack) = self.gs_init_ack.take() {
                        ack.resolve(Err(ExitReason::Normal));
                    }
                    if self.is_root {
                        self.shared.root_signal.complete(Ok(reply));
                    }
                    return StepOutcome::Exited {
                        reason: ExitReason::Normal,
                        reds_used: ctx.reds_used(),
                    };
                }
                Poll::Failed(err) => {
                    self.shared
                        .record_final_stats(&mut self.frame, &mut self.fuel_accounted);
                    let eval_err = map_frame_error(err);
                    let reason = ExitReason::Custom(Arc::from(format!("{eval_err:?}")));
                    if let Some(ack) = self.gs_init_ack.take() {
                        ack.resolve(Err(reason.clone()));
                    }
                    if self.is_root {
                        self.shared.root_signal.complete(Err(eval_err));
                    }
                    return StepOutcome::Exited {
                        reason,
                        reds_used: ctx.reds_used(),
                    };
                }
                Poll::Awaiting(_ticket) => {
                    if let Some(reason) = self.pending_self_exit.take() {
                        self.shared
                            .record_final_stats(&mut self.frame, &mut self.fuel_accounted);
                        if let Some(ack) = self.gs_init_ack.take() {
                            ack.resolve(Err(reason.clone()));
                        }
                        if self.is_root && !matches!(reason, ExitReason::Normal) {
                            self.shared
                                .root_signal
                                .complete(Err(crate::eval::Error::InvalidValue(format!(
                                    "process exited: {reason:?}"
                                ))));
                        } else if self.is_root {
                            self.shared.root_signal.complete(Ok(None));
                        }
                        return StepOutcome::Exited {
                            reason,
                            reds_used: ctx.reds_used(),
                        };
                    }
                    match &self.pending {
                        PendingWait::Recv { timeout_ms, .. }
                        | PendingWait::RecvWaitTake { timeout_ms, .. }
                        | PendingWait::GsEvent { timeout_ms, .. } => {
                            return StepOutcome::WaitReceive {
                                timeout_ms: *timeout_ms,
                                reds_used: ctx.reds_used(),
                            };
                        }
                        PendingWait::GsCall { timeout_ms, .. } => {
                            return StepOutcome::WaitCall {
                                timeout_ms: *timeout_ms,
                                reds_used: ctx.reds_used(),
                            };
                        }
                        PendingWait::GsStart { .. } => {
                            return StepOutcome::WaitReceive {
                                timeout_ms: TIMEOUT_INFINITY,
                                reds_used: ctx.reds_used(),
                            };
                        }
                        PendingWait::Sleep { deadline, .. } => {
                            let rem_ms = deadline
                                .saturating_duration_since(Instant::now())
                                .as_millis()
                                .clamp(1, (TIMEOUT_INFINITY - 1) as u128)
                                as u64;
                            return StepOutcome::WaitReceive {
                                timeout_ms: rem_ms,
                                reds_used: ctx.reds_used(),
                            };
                        }
                        PendingWait::None => {}
                    }
                    let Some(req) = self.frame.take_request() else {
                        continue;
                    };
                    if let Some(outcome) = self.handle_await_intent(ctx, req) {
                        return outcome;
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn try_complete_gs_call(
        &mut self,
        ctx: &mut ProcContext<'_>,
        ticket: AwaitTicket,
        reply_token: u64,
        call_monitor: &mut Option<MonitorRef>,
        reply_tag32: u32,
        reply_fixed_words: Option<usize>,
        can_fast_24: bool,
        reply_shape: Option<&ValueShape>,
        timeout_ms: u64,
    ) -> Option<u64> {
        let timeout = if timeout_ms == TIMEOUT_INFINITY {
            Timeout::Infinity
        } else {
            Timeout::Ms(timeout_ms)
        };
        let fast_tag = (reply_tag32 & BASE_TAG_MASK).max(1);
        if can_fast_24 {
            if let Some(rep_nw) = reply_fixed_words.filter(|&n| n <= 3) {
                let total_ret_len = 1 + rep_nw.max(2);
                match ctx.poll_gen_call_with_tag::<InlineReply24, InlineReply24>(
                    reply_token,
                    call_monitor,
                    fast_tag,
                    timeout,
                    true,
                    |w24| w24,
                ) {
                    CallPoll::Ready(w24) => {
                        let mut words = [0u64; 4];
                        words[1..1 + rep_nw].copy_from_slice(&w24.0[..rep_nw]);
                        if !self.frame.resume_inline_words(ticket, &words[..total_ret_len]) {
                            if let Some(shape) = reply_shape {
                                let resp_val = read_words(&w24.0, shape)
                                    .map(|(v, _)| v)
                                    .unwrap_or(Value::None);
                                let _ = self
                                    .frame
                                    .resume_trusted(ticket, Some(Value::Ok(Box::new(resp_val))));
                            }
                        }
                        return None;
                    }
                    CallPoll::TimedOut => {
                        let words = [1u64, 0, 0, 0];
                        if !self.frame.resume_inline_words(ticket, &words[..total_ret_len]) {
                            let err_val = Value::Variant {
                                tag: 0,
                                payload: None,
                            };
                            let _ = self
                                .frame
                                .resume_trusted(ticket, Some(Value::Err(Box::new(err_val))));
                        }
                        return None;
                    }
                    CallPoll::ServerExited(reason) => {
                        let err_val = encode_call_error_exit(&reason);
                        let _ = self
                            .frame
                            .resume_trusted(ticket, Some(Value::Err(Box::new(err_val))));
                        return None;
                    }
                    CallPoll::Park(ms) => return Some(ms),
                }
            }
        }

        match ctx.poll_gen_call_envelope(reply_token, call_monitor, timeout) {
            CallPoll::Ready(rep_env) => {
                let resp_val = reply_shape
                    .and_then(|sh| decode_typed_envelope_take(rep_env, reply_tag32, sh))
                    .unwrap_or(Value::None);
                let _ = self
                    .frame
                    .resume_trusted(ticket, Some(Value::Ok(Box::new(resp_val))));
                None
            }
            CallPoll::TimedOut => {
                let err_val = Value::Variant {
                    tag: 0, // CallError::Timeout
                    payload: None,
                };
                let _ = self
                    .frame
                    .resume_trusted(ticket, Some(Value::Err(Box::new(err_val))));
                None
            }
            CallPoll::ServerExited(reason) => {
                let err_val = encode_call_error_exit(&reason);
                let _ = self
                    .frame
                    .resume_trusted(ticket, Some(Value::Err(Box::new(err_val))));
                None
            }
            CallPoll::Park(ms) => Some(ms),
        }
    }

    fn handle_await_intent(
        &mut self,
        ctx: &mut ProcContext<'_>,
        mut req: owned_async::AwaitRequest,
    ) -> Option<StepOutcome> {
        let ticket = req.ticket;
        let callee = req.callee.as_str();

        if callee == builtins::SLEEP_MS {
            let ms = match req.arguments.first() {
                Some(Value::U64(v)) => *v,
                Some(Value::I64(v)) => (*v).max(0) as u64,
                _ => 0,
            };
            if ms == 0 {
                let _ = self.frame.resume_trusted(ticket, None);
                return None;
            }
            let deadline = Instant::now() + Duration::from_millis(ms);
            let _ = ctx.take_timeout_fired();
            self.pending = PendingWait::Sleep { ticket, deadline };
            return Some(StepOutcome::WaitReceive {
                timeout_ms: ms.min(TIMEOUT_INFINITY - 1),
                reds_used: ctx.reds_used(),
            });
        }

        // Delegate any remaining non-inlined operations through `ProcDirectHost::proc_op_inline`
        // so there is a single authoritative implementation for every C1M semantic operation.
        let self_pid = ctx.self_pid();
        let outcome = {
            let direct_host = ProcDirectHost {
                shared: &self.shared,
                self_pid,
                process_dict: &self.process_dict,
                table_slot: &self.table_slot,
                lifetime: &self.lifetime,
                turn: RefCell::new(ProcTurnBorrow {
                    ctx,
                    active_mark_ref: &mut self.active_mark_ref,
                    recv_deadline: &mut self.recv_deadline,
                    pending: &mut self.pending,
                    pending_self_exit: &mut self.pending_self_exit,
                    last_inline_call_exit: &mut self.last_inline_call_exit,
                    hibernate_requested: &mut self.hibernate_requested,
                    current_gs_from: &mut self.current_gs_from,
                    staged_gs_reply: &mut self.staged_gs_reply,
                    gs_init_ack: &mut self.gs_init_ack,
                    owns_resources: &mut self.owns_resources,
                }),
            };
            let mut reuse_ticket = || Some(ticket);
            direct_host.proc_op_inline(
                callee,
                &mut req.arguments,
                req.result_shape.as_deref(),
                &mut reuse_ticket,
            )
        };

        match outcome {
            Ok(ProcInlineOutcome::Ready(reply)) => {
                let _ = self.frame.resume_trusted(ticket, reply);
                None
            }
            Ok(ProcInlineOutcome::Parked { .. }) => {
                if let Some(reason) = self.pending_self_exit.take() {
                    self.shared
                        .record_final_stats(&mut self.frame, &mut self.fuel_accounted);
                    if let Some(ack) = self.gs_init_ack.take() {
                        ack.resolve(Err(reason.clone()));
                    }
                    if self.is_root && !matches!(reason, ExitReason::Normal) {
                        self.shared
                            .root_signal
                            .complete(Err(crate::eval::Error::InvalidValue(format!(
                                "process exited: {reason:?}"
                            ))));
                    } else if self.is_root {
                        self.shared.root_signal.complete(Ok(None));
                    }
                    return Some(StepOutcome::Exited {
                        reason,
                        reds_used: ctx.reds_used(),
                    });
                }
                match &self.pending {
                    PendingWait::Recv { timeout_ms, .. }
                    | PendingWait::RecvWaitTake { timeout_ms, .. }
                    | PendingWait::GsEvent { timeout_ms, .. } => Some(StepOutcome::WaitReceive {
                        timeout_ms: *timeout_ms,
                        reds_used: ctx.reds_used(),
                    }),
                    PendingWait::GsCall { timeout_ms, .. } => Some(StepOutcome::WaitCall {
                        timeout_ms: *timeout_ms,
                        reds_used: ctx.reds_used(),
                    }),
                    PendingWait::GsStart { .. } => Some(StepOutcome::WaitReceive {
                        timeout_ms: TIMEOUT_INFINITY,
                        reds_used: ctx.reds_used(),
                    }),
                    PendingWait::Sleep { deadline, .. } => {
                        let rem_ms = deadline
                            .saturating_duration_since(Instant::now())
                            .as_millis()
                            .clamp(1, (TIMEOUT_INFINITY - 1) as u128)
                            as u64;
                        Some(StepOutcome::WaitReceive {
                            timeout_ms: rem_ms,
                            reds_used: ctx.reds_used(),
                        })
                    }
                    PendingWait::None => None,
                }
            }
            Ok(ProcInlineOutcome::Fallback { .. }) => {
                Some(self.fail_process(ctx, &format!("unsupported async operation `{callee}`")))
            }
            Err(fault) => Some(self.fail_process(ctx, &format!("{fault:?}"))),
        }
    }

    fn fail_process(&mut self, ctx: &mut ProcContext<'_>, msg: &str) -> StepOutcome {
        let err = crate::eval::Error::InvalidValue(msg.to_owned());
        let reason = ExitReason::Custom(Arc::from(msg));
        if let Some(ack) = self.gs_init_ack.take() {
            ack.resolve(Err(reason.clone()));
        }
        if self.is_root {
            self.shared.root_signal.complete(Err(err));
        }
        StepOutcome::Exited {
            reason,
            reds_used: ctx.reds_used(),
        }
    }
}

const TLS_VM_STATE_POOL_CAP: usize = 256;

thread_local! {
    #[allow(clippy::vec_box)]
    static TLS_VM_STATE_POOL: RefCell<Vec<Box<VmProcessState>>> = const { RefCell::new(Vec::new()) };
    static TLS_DROP_OFFLOAD_ARMED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[inline(always)]
fn ensure_worker_drop_offload_armed() {
    let _ = TLS_DROP_OFFLOAD_ARMED.try_with(|c| {
        if !c.get() {
            c.set(true);
            celc_mir::sum_layout::set_worker_async_drop_offload(true);
        }
    });
}

fn recycle_vm_state_box(mut st: Box<VmProcessState>) {
    st.shared.record_final_stats(&mut st.frame, &mut st.fuel_accounted);
    st.reset_for_pool();
    let _ = TLS_VM_STATE_POOL.try_with(|pool| {
        let mut pool = pool.borrow_mut();
        if pool.len() < TLS_VM_STATE_POOL_CAP {
            pool.push(st);
        }
    });
}

fn acquire_vm_state_for_spawn(
    shared: Arc<EngineShared>,
    closure_val: Value,
    gs_init_ack: Option<Arc<GsInitAck>>,
) -> Result<Box<VmProcessState>, ExitReason> {
    let Some(spawn_exec) = &shared.spawn_exec else {
        return Err(ExitReason::Noproc);
    };
    let live_hint = shared.handle.live_processes();
    let pooled_opt = TLS_VM_STATE_POOL
        .try_with(|pool| pool.borrow_mut().pop())
        .ok()
        .flatten();
    if let Some(mut st) = pooled_opt {
        st.frame
            .reinit_proc_direct(
                Arc::clone(&shared.code),
                Arc::clone(spawn_exec),
                vec![closure_val],
                shared.frame_opts.clone(),
                live_hint,
            )
            .map_err(|(e, _)| ExitReason::Custom(Arc::from(format!("{e:?}"))))?;
        st.shared = shared;
        st.is_root = false;
        st.pooled_inactive = false;
        st.gs_init_ack = gs_init_ack;
        return Ok(st);
    }
    let child_frame = Frame::with_executable_proc_direct(
        Arc::clone(&shared.code),
        Arc::clone(spawn_exec),
        vec![closure_val],
        shared.frame_opts.clone(),
        live_hint,
    )
    .map_err(|(e, _)| ExitReason::Custom(Arc::from(format!("{e:?}"))))?;
    Ok(Box::new(VmProcessState::new(
        child_frame,
        shared,
        false,
        gs_init_ack,
    )))
}

/// `align(8)` unaligned inline wrapper for `Value` so `CompactVmProc` maintains `align_of <= 8`
/// and fits directly inside `PCB.inline_frame: [u64; 16]` (`128 Bytes`, 0 heap box on spawn!).
#[repr(C, align(8))]
struct PackedValue8 {
    bytes: [std::mem::MaybeUninit<u8>; std::mem::size_of::<Value>()],
}

impl PackedValue8 {
    #[inline(always)]
    fn new(v: Value) -> Self {
        let mut bytes = [std::mem::MaybeUninit::uninit(); std::mem::size_of::<Value>()];
        unsafe {
            std::ptr::write_unaligned(bytes.as_mut_ptr().cast::<Value>(), v);
        }
        Self { bytes }
    }

    #[inline(always)]
    fn into_inner(self) -> Value {
        let v = unsafe { std::ptr::read_unaligned(self.bytes.as_ptr().cast::<Value>()) };
        std::mem::forget(self);
        v
    }
}

impl Drop for PackedValue8 {
    #[inline]
    fn drop(&mut self) {
        let v = unsafe { std::ptr::read_unaligned(self.bytes.as_ptr().cast::<Value>()) };
        celc_mir::sum_layout::drop_value_iterative(v);
    }
}

struct UnstartedVmProc {
    shared: Arc<EngineShared>,
    closure_val: PackedValue8,
    gs_init_ack: Option<Arc<GsInitAck>>,
}

impl Drop for UnstartedVmProc {
    fn drop(&mut self) {
        if let Some(ack) = self.gs_init_ack.take() {
            ack.resolve(Err(ExitReason::Killed));
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum ColdWaitKind {
    Recv = 0,
    RecvWaitTake = 1,
    GsEvent = 2,
    Sleep = 3,
}

struct ColdSpill {
    frames_overflow: Vec<crate::call_stack::CompactFrameMeta>,
    heap_regs: Vec<(u8, u16, Value)>,
}

impl Drop for ColdSpill {
    fn drop(&mut self) {
        for (_, _, v) in self.heap_regs.drain(..) {
            celc_mir::sum_layout::drop_value_iterative(v);
        }
    }
}

const COLD_INLINE_SCALARS: usize = 2;
const INLINE_VAL_PRESENT_BIT: u32 = 1 << 31;

/// Ultra-compact (`112 Bytes`, `align(8)`) stackless state stored directly inside `PCB.inline_frame`!
/// Holds up to 2 8-byte call-stack frames, 2 unboxed 64-bit scalar registers, AND 1 zero-copy
/// `PackedValue8` (`32 Bytes`, preserving `Pid`, tuples, `gen_server` `State` structs, or `Vec`/`Map`
/// across parks with **0 `malloc`/`free` churn**)!
struct ColdParkedVm {
    shared: Arc<EngineShared>,
    spill: Option<Box<ColdSpill>>,
    frames_inline: [crate::call_stack::CompactFrameMeta; 2],
    inline_val: std::mem::MaybeUninit<PackedValue8>,
    inline_bits: [u64; COLD_INLINE_SCALARS],
    inline_meta: [u32; COLD_INLINE_SCALARS],
    inline_val_meta: u32,
    timeout_ms_enc: u32,
    deadline_ms_p1: u32,
    wait_op_idx: u32,
    segment: u16,
    frame_count: u8,
    inline_reg_count: u8,
    wait_kind: ColdWaitKind,
}

impl Drop for ColdParkedVm {
    #[inline]
    fn drop(&mut self) {
        if self.inline_val_meta != 0 {
            unsafe {
                self.inline_val.assume_init_drop();
            }
            self.inline_val_meta = 0;
        }
    }
}

impl ColdParkedVm {
    const TAG_U64: u8 = 1;
    const TAG_I64: u8 = 2;
    const TAG_BOOL: u8 = 3;
    const TAG_ATOM: u8 = 4;
    const TAG_CHAR: u8 = 5;
    const TAG_F64: u8 = 6;
    const TAG_F32: u8 = 7;
    const TAG_RECORD1_U64: u8 = 8;
    const TAG_RECORD1_I64: u8 = 9;
    const TAG_NONE: u8 = 10;
    const TAG_EMPTY_RECORD: u8 = 11;
    const TAG_VARIANT_UNIT: u8 = 12;
    const TAG_SOME_U64: u8 = 13;
    const TAG_SOME_RECORD1_U64: u8 = 14;

    #[inline]
    fn encode_timeout(ms: u64) -> u32 {
        if ms == TIMEOUT_INFINITY {
            u32::MAX
        } else {
            ms.min((u32::MAX - 1) as u64) as u32
        }
    }

    #[inline]
    fn timeout_ms(&self) -> u64 {
        if self.timeout_ms_enc == u32::MAX {
            TIMEOUT_INFINITY
        } else {
            u64::from(self.timeout_ms_enc)
        }
    }

    #[inline]
    fn set_timeout_ms(&mut self, ms: u64) {
        self.timeout_ms_enc = Self::encode_timeout(ms);
    }

    #[inline]
    fn encode_deadline(start: Instant, dl: Option<Instant>) -> u32 {
        match dl {
            None => 0,
            Some(inst) => {
                let off = inst
                    .saturating_duration_since(start)
                    .as_millis()
                    .min((u32::MAX - 1) as u128) as u32;
                off + 1
            }
        }
    }

    #[inline]
    fn recv_deadline(&self) -> Option<Instant> {
        if self.deadline_ms_p1 == 0 {
            None
        } else {
            Some(
                self.shared.start_instant
                    + Duration::from_millis(u64::from(self.deadline_ms_p1 - 1)),
            )
        }
    }

    /// True zero-allocation unboxed scalars (never allocate on decode!).
    #[inline]
    fn try_encode_pure_scalar(v: &Value) -> Option<(u8, u64)> {
        match v {
            Value::U64(x) => Some((Self::TAG_U64, *x)),
            Value::I64(x) => Some((Self::TAG_I64, *x as u64)),
            Value::Bool(b) => Some((Self::TAG_BOOL, u64::from(*b))),
            Value::Atom(a) => Some((Self::TAG_ATOM, a.raw())),
            Value::Char(c) => Some((Self::TAG_CHAR, u64::from(*c as u32))),
            Value::Float(FloatValue::F64(bits)) => Some((Self::TAG_F64, *bits)),
            Value::Float(FloatValue::F32(bits)) => Some((Self::TAG_F32, u64::from(*bits))),
            Value::None => Some((Self::TAG_NONE, 0)),
            Value::Record(fields) if fields.is_empty() => Some((Self::TAG_EMPTY_RECORD, 0)),
            Value::Variant { tag, payload: None } => {
                Some((Self::TAG_VARIANT_UNIT, u64::from(*tag)))
            }
            _ => None,
        }
    }

    /// Secondary compact encoding when `inline_val` is already occupied.
    #[inline]
    fn try_encode_boxed_scalar(v: &Value) -> Option<(u8, u64)> {
        match v {
            Value::Record(fields) if fields.len() == 1 => match &fields[0] {
                Value::U64(x) => Some((Self::TAG_RECORD1_U64, *x)),
                Value::I64(x) => Some((Self::TAG_RECORD1_I64, *x as u64)),
                _ => None,
            },
            Value::Some(inner) => match inner.as_ref() {
                Value::U64(x) => Some((Self::TAG_SOME_U64, *x)),
                Value::Record(fields) if fields.len() == 1 => match &fields[0] {
                    Value::U64(x) => Some((Self::TAG_SOME_RECORD1_U64, *x)),
                    _ => None,
                },
                _ => None,
            },
            _ => None,
        }
    }

    #[inline]
    fn decode_scalar(tag: u8, bits: u64) -> Option<Value> {
        match tag {
            Self::TAG_U64 => Some(Value::U64(bits)),
            Self::TAG_I64 => Some(Value::I64(bits as i64)),
            Self::TAG_BOOL => Some(Value::Bool(bits != 0)),
            Self::TAG_ATOM => AtomId::from_raw(bits).map(Value::Atom),
            Self::TAG_CHAR => char::from_u32(bits as u32).map(Value::Char),
            Self::TAG_F64 => Some(Value::Float(FloatValue::F64(bits))),
            Self::TAG_F32 => Some(Value::Float(FloatValue::F32(bits as u32))),
            Self::TAG_RECORD1_U64 => Some(Value::Record(vec![Value::U64(bits)])),
            Self::TAG_RECORD1_I64 => Some(Value::Record(vec![Value::I64(bits as i64)])),
            Self::TAG_NONE => Some(Value::None),
            Self::TAG_EMPTY_RECORD => Some(Value::Record(Vec::new())),
            Self::TAG_VARIANT_UNIT => Some(Value::Variant {
                tag: bits as u32,
                payload: None,
            }),
            Self::TAG_SOME_U64 => Some(Value::Some(Box::new(Value::U64(bits)))),
            Self::TAG_SOME_RECORD1_U64 => Some(Value::Some(Box::new(Value::Record(vec![
                Value::U64(bits),
            ])))),
            _ => None,
        }
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn pack_reg(
        fi: u8,
        ri: u16,
        val: Value,
        inline_bits: &mut [u64; COLD_INLINE_SCALARS],
        inline_meta: &mut [u32; COLD_INLINE_SCALARS],
        inline_reg_count: &mut usize,
        inline_val: &mut std::mem::MaybeUninit<PackedValue8>,
        inline_val_meta: &mut u32,
        spill_regs: &mut Vec<(u8, u16, Value)>,
    ) {
        if *inline_reg_count < COLD_INLINE_SCALARS {
            if let Some((stag, bits)) = Self::try_encode_pure_scalar(&val) {
                inline_bits[*inline_reg_count] = bits;
                inline_meta[*inline_reg_count] =
                    ((fi as u32) << 24) | ((stag as u32) << 16) | (ri as u32);
                *inline_reg_count += 1;
                return;
            }
        }
        if *inline_val_meta == 0 {
            inline_val.write(PackedValue8::new(val));
            *inline_val_meta = INLINE_VAL_PRESENT_BIT | ((fi as u32) << 16) | (ri as u32);
            return;
        }
        if *inline_reg_count < COLD_INLINE_SCALARS {
            if let Some((stag, bits)) = Self::try_encode_boxed_scalar(&val) {
                celc_mir::sum_layout::drop_value_iterative(val);
                inline_bits[*inline_reg_count] = bits;
                inline_meta[*inline_reg_count] =
                    ((fi as u32) << 24) | ((stag as u32) << 16) | (ri as u32);
                *inline_reg_count += 1;
                return;
            }
        }
        spill_regs.push((fi, ri, val));
    }

    fn from_dehydrated(
        shared: Arc<EngineShared>,
        wait_kind: ColdWaitKind,
        wait_op_idx: u32,
        timeout_ms: u64,
        recv_deadline: Option<Instant>,
        segment: u16,
        dm: crate::call_stack::DehydratedMachine,
    ) -> Self {
        let mut inline_bits = [0u64; COLD_INLINE_SCALARS];
        let mut inline_meta = [0u32; COLD_INLINE_SCALARS];
        let mut inline_reg_count = 0usize;
        let mut inline_val = std::mem::MaybeUninit::uninit();
        let mut inline_val_meta = 0u32;
        let mut heap_regs = Vec::new();
        for (fi, ri, val) in dm.live_regs {
            Self::pack_reg(
                fi,
                ri,
                val,
                &mut inline_bits,
                &mut inline_meta,
                &mut inline_reg_count,
                &mut inline_val,
                &mut inline_val_meta,
                &mut heap_regs,
            );
        }
        let spill = if dm.frames_overflow.is_empty() && heap_regs.is_empty() {
            None
        } else {
            Some(Box::new(ColdSpill {
                frames_overflow: dm.frames_overflow,
                heap_regs,
            }))
        };
        let timeout_ms_enc = Self::encode_timeout(timeout_ms);
        let deadline_ms_p1 = Self::encode_deadline(shared.start_instant, recv_deadline);
        Self {
            shared,
            spill,
            frames_inline: dm.frames_inline,
            inline_val,
            inline_bits,
            inline_meta,
            inline_val_meta,
            timeout_ms_enc,
            deadline_ms_p1,
            wait_op_idx,
            segment,
            frame_count: dm.frame_count,
            inline_reg_count: inline_reg_count as u8,
            wait_kind,
        }
    }

    fn mount_into_runner(
        mut self,
        runner: &mut MountedStacklessRunner,
    ) -> Result<(Arc<EngineShared>, Option<Box<ColdSpill>>), ExitReason> {
        let Some(spawn_exec) = self.shared.spawn_exec.as_ref() else {
            return Err(ExitReason::Noproc);
        };
        let dl = self.recv_deadline();
        let t_ms = self.timeout_ms();
        let wait_kind = self.wait_kind;
        let wait_op_idx = self.wait_op_idx;
        let segment = self.segment;
        let frame_count = self.frame_count;
        let frames_inline = self.frames_inline;
        let n_inline = self.inline_reg_count as usize;
        let inline_bits = self.inline_bits;
        let inline_meta = self.inline_meta;
        let inline_val_taken = if self.inline_val_meta != 0 {
            let m = self.inline_val_meta;
            let fi = ((m >> 16) & 0xFF) as u8;
            let ri = (m & 0xFFFF) as u16;
            let v = unsafe { self.inline_val.assume_init_read() }.into_inner();
            self.inline_val_meta = 0;
            Some((fi, ri, v))
        } else {
            None
        };
        let mut salvaged_spill = self.spill.take();
        let mut spill_regs = match salvaged_spill.as_mut() {
            Some(sp) => std::mem::take(&mut sp.heap_regs),
            None => Vec::new(),
        };
        let overflow_slice: &[crate::call_stack::CompactFrameMeta] = match salvaged_spill.as_ref() {
            Some(sp) => sp.frames_overflow.as_slice(),
            None => &[],
        };

        let ticket = runner
            .vm
            .frame
            .mount_parked_proc_in_place(
                &self.shared.code,
                spawn_exec,
                &self.shared.frame_opts,
                segment,
                &frames_inline,
                frame_count,
                overflow_slice,
                &mut runner.clean_leaf,
                |emit| {
                    for i in 0..n_inline {
                        let meta = inline_meta[i];
                        let fi = ((meta >> 24) & 0xFF) as u8;
                        let stag = ((meta >> 16) & 0xFF) as u8;
                        let ri = (meta & 0xFFFF) as u16;
                        if let Some(val) = Self::decode_scalar(stag, inline_bits[i]) {
                            emit(fi, ri, val)?;
                        }
                    }
                    if let Some((fi, ri, val)) = inline_val_taken {
                        emit(fi, ri, val)?;
                    }
                    for (fi, ri, val) in spill_regs.drain(..) {
                        emit(fi, ri, val)?;
                    }
                    Ok(())
                },
            )
            .map_err(|e| ExitReason::Custom(Arc::from(format!("{e:?}"))))?;

        if let Some(sp) = salvaged_spill.as_mut() {
            sp.frames_overflow.clear();
            sp.heap_regs = spill_regs;
        }

        if !Arc::ptr_eq(&runner.vm.shared, &self.shared) {
            runner.vm.shared = Arc::clone(&self.shared);
        }
        let salvaged_shared = unsafe { std::ptr::read(&self.shared) };
        std::mem::forget(self);
        runner.vm.is_root = false;
        runner.vm.pooled_inactive = false;
        runner.vm.fuel_accounted = 0;
        runner.vm.recv_deadline = dl;
        runner.vm.pending = match wait_kind {
            ColdWaitKind::Recv => PendingWait::Recv {
                ticket,
                timeout_ms: t_ms,
            },
            ColdWaitKind::RecvWaitTake => PendingWait::RecvWaitTake {
                ticket,
                wait_op_idx,
                timeout_ms: t_ms,
            },
            ColdWaitKind::GsEvent => PendingWait::GsEvent {
                ticket,
                timeout_ms: t_ms,
            },
            ColdWaitKind::Sleep => PendingWait::Sleep {
                ticket,
                deadline: dl.unwrap_or_else(|| Instant::now() + Duration::from_millis(t_ms)),
            },
        };
        Ok((salvaged_shared, salvaged_spill))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum JitWaitKind {
    Unstarted = 0,
    Yielded = 1,
    RecvWaitTake = 2,
    Recv = 3,
    GsEvent = 4,
    Sleep = 5,
    GsStart = 6,
    GsCall = 7,
}

struct GsCallWaitState {
    reply_token: u64,
    call_monitor: Option<MonitorRef>,
    reply_tag32: u32,
    reply_fixed_words: Option<usize>,
    reply_slot_words: usize,
    reply_can_fast_24: bool,
    reply_shape: Option<Arc<ValueShape>>,
}

const COLD_JIT_INLINE_WORDS: usize = 10;

struct ColdJitAux {
    heap: Option<Box<ActorJitHeap>>,
    multi_frames: Vec<SavedCkptFrame>,
    spill_words: Vec<u64>,
    active_mark_ref: Option<u64>,
    current_gs_from: Option<(Pid, u64)>,
    staged_gs_reply: StagedGsReply,
    gs_init_ack: Option<Arc<GsInitAck>>,
    gs_start_wait: Option<(Arc<GsInitAck>, bool)>,
    gs_call_wait: Option<GsCallWaitState>,
    process_dict: RefCell<Option<Box<crate::process_dict::Dictionary>>>,
    table_slot: RefCell<Option<crate::concurrent::TableSlot>>,
    owns_resources: bool,
    lifetime: OnceLock<Arc<AtomicBool>>,
}

impl ColdJitAux {
    fn new_empty() -> Self {
        Self {
            heap: None,
            multi_frames: Vec::new(),
            spill_words: Vec::new(),
            active_mark_ref: None,
            current_gs_from: None,
            staged_gs_reply: StagedGsReply::None,
            gs_init_ack: None,
            gs_start_wait: None,
            gs_call_wait: None,
            process_dict: RefCell::new(None),
            table_slot: RefCell::new(None),
            owns_resources: false,
            lifetime: OnceLock::new(),
        }
    }

    #[inline]
    fn is_clean_and_unused(&self) -> bool {
        self.heap.is_none()
            && self.multi_frames.is_empty()
            && self.spill_words.is_empty()
            && self.active_mark_ref.is_none()
            && self.current_gs_from.is_none()
            && matches!(self.staged_gs_reply, StagedGsReply::None)
            && self.gs_init_ack.is_none()
            && self.gs_start_wait.is_none()
            && self.gs_call_wait.is_none()
            && !self.owns_resources
            && self.lifetime.get().is_none()
            && self.process_dict.borrow().is_none()
            && self.table_slot.borrow().is_none()
    }
}

impl Drop for ColdJitAux {
    fn drop(&mut self) {
        if let Some(ack) = self.gs_init_ack.take() {
            ack.resolve(Err(ExitReason::Killed));
        }
        if let Some(lt) = self.lifetime.take() {
            lt.store(false, Ordering::Release);
        }
    }
}

/// Ultra-compact (`112 Bytes`, `align(8)`) unboxed Cranelift stackless process state
/// stored directly inside `PCB.inline_frame` (`0` heap allocations for `<= 10` live `u64` words!).
///
/// NOTE: `aux` MUST be declared before `shared` so `ActorJitHeap.map_strings` (`MapString::Const`)
/// always drops before `StacklessProcTable::const_texts` inside `shared`.
struct ColdJitProc {
    aux: Option<Box<ColdJitAux>>,
    shared: Arc<EngineShared>,
    inline_words: [u64; COLD_JIT_INLINE_WORDS],
    timeout_ms_enc: u32,
    deadline_ms_p1: u32,
    entry_idx: u16,
    resume_site: u16,
    wait_op_idx: u16,
    words_len: u8,
    wait_kind: JitWaitKind,
}

const _: () = assert!(
    std::mem::size_of::<ColdJitProc>() == 112 && std::mem::align_of::<ColdJitProc>() == 8
);

impl ColdJitProc {
    #[inline]
    fn new_unstarted(
        shared: Arc<EngineShared>,
        entry_idx: u16,
        param_words: &[u64],
        gs_init_ack: Option<Arc<GsInitAck>>,
        initial_heap: Option<Box<ActorJitHeap>>,
    ) -> Self {
        let mut inline_words = [0u64; COLD_JIT_INLINE_WORDS];
        let mut aux = if gs_init_ack.is_some() || initial_heap.is_some() {
            let mut a = Box::new(ColdJitAux::new_empty());
            a.gs_init_ack = gs_init_ack;
            a.heap = initial_heap;
            Some(a)
        } else {
            None
        };
        let words_len = if param_words.len() <= COLD_JIT_INLINE_WORDS {
            inline_words[..param_words.len()].copy_from_slice(param_words);
            param_words.len() as u8
        } else {
            let a = aux.get_or_insert_with(|| Box::new(ColdJitAux::new_empty()));
            a.spill_words.extend_from_slice(param_words);
            u8::MAX
        };
        Self {
            aux,
            shared,
            inline_words,
            timeout_ms_enc: u32::MAX,
            deadline_ms_p1: 0,
            entry_idx,
            resume_site: 0,
            wait_op_idx: 0,
            words_len,
            wait_kind: JitWaitKind::Unstarted,
        }
    }

    #[inline]
    fn timeout_ms(&self) -> u64 {
        if self.timeout_ms_enc == u32::MAX {
            TIMEOUT_INFINITY
        } else {
            u64::from(self.timeout_ms_enc)
        }
    }

    #[inline]
    fn set_timeout_ms(&mut self, ms: u64) {
        self.timeout_ms_enc = ColdParkedVm::encode_timeout(ms);
    }

    #[inline]
    fn recv_deadline(&self) -> Option<Instant> {
        if self.deadline_ms_p1 == 0 {
            None
        } else {
            Some(
                self.shared.start_instant
                    + Duration::from_millis(u64::from(self.deadline_ms_p1 - 1)),
            )
        }
    }
}

enum CompactVmProc {
    Empty,
    Unstarted(UnstartedVmProc),
    Hot(Box<VmProcessState>),
    Cold(ColdParkedVm),
    Jit(ColdJitProc),
}

const _: () = assert!(
    std::mem::size_of::<CompactVmProc>() <= 128 && std::mem::align_of::<CompactVmProc>() <= 8
);

struct MountedStacklessRunner {
    vm: Box<VmProcessState>,
    clean_leaf: bool,
    overflow_scratch: Vec<crate::call_stack::CompactFrameMeta>,
}

thread_local! {
    static TLS_MOUNTED_RUNNER: RefCell<Option<MountedStacklessRunner>> = const { RefCell::new(None) };
}

fn checkout_mounted_runner(shared: &Arc<EngineShared>) -> Result<MountedStacklessRunner, ExitReason> {
    if let Some(r) = TLS_MOUNTED_RUNNER
        .try_with(|cell| cell.borrow_mut().take())
        .ok()
        .flatten()
    {
        return Ok(r);
    }
    let Some(spawn_exec) = &shared.spawn_exec else {
        return Err(ExitReason::Noproc);
    };
    let placeholder = Frame::with_executable_owned_reusing(
        Arc::clone(&shared.code),
        Arc::clone(spawn_exec),
        vec![Value::None],
        shared.frame_opts.clone(),
        crate::RegisterBuffers::default(),
    )
    .map_err(|(e, _)| ExitReason::Custom(Arc::from(format!("{e:?}"))))?;
    let mut vm = Box::new(VmProcessState::new(
        placeholder,
        Arc::clone(shared),
        false,
        None,
    ));
    vm.pooled_inactive = true;
    Ok(MountedStacklessRunner {
        vm,
        clean_leaf: false,
        overflow_scratch: Vec::new(),
    })
}

#[inline]
fn checkin_mounted_runner(mut runner: MountedStacklessRunner) {
    runner.vm.pooled_inactive = true;
    runner.vm.pending = PendingWait::None;
    runner.vm.recv_deadline = None;
    runner.vm.fuel_accounted = 0;
    let _ = TLS_MOUNTED_RUNNER.try_with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            *slot = Some(runner);
        }
    });
}

impl VmProcessState {
    #[inline]
    fn can_dehydrate_shell(&self) -> bool {
        !self.is_root
            && !self.frame.has_native_fiber()
            && !self.owns_resources
            && self.gs_init_ack.is_none()
            && self.active_mark_ref.is_none()
            && self.current_gs_from.is_none()
            && matches!(self.staged_gs_reply, StagedGsReply::None)
            && self.process_dict.borrow().is_none()
            && self.table_slot.borrow().is_none()
    }

    #[inline]
    fn pending_cold_desc(&self) -> Option<(ColdWaitKind, u32, u64, Option<Instant>)> {
        match self.pending {
            PendingWait::Recv { timeout_ms, .. } => {
                Some((ColdWaitKind::Recv, 0, timeout_ms, self.recv_deadline))
            }
            PendingWait::RecvWaitTake {
                wait_op_idx,
                timeout_ms,
                ..
            } => Some((
                ColdWaitKind::RecvWaitTake,
                wait_op_idx,
                timeout_ms,
                self.recv_deadline,
            )),
            PendingWait::GsEvent { timeout_ms, .. } => {
                Some((ColdWaitKind::GsEvent, 0, timeout_ms, None))
            }
            PendingWait::Sleep { deadline, .. } => {
                let rem = deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis()
                    .clamp(1, (TIMEOUT_INFINITY - 1) as u128) as u64;
                Some((ColdWaitKind::Sleep, 0, rem, Some(deadline)))
            }
            _ => None,
        }
    }

    #[inline]
    fn flush_mounted_fuel(&mut self) {
        self.shared.flush_frame_telemetry(&mut self.frame);
        let cur_fuel = self.frame.statistics().fuel_used;
        let delta = cur_fuel.saturating_sub(self.fuel_accounted);
        if delta > 0 {
            self.shared.total_fuel.fetch_add(delta, Ordering::Relaxed);
            self.fuel_accounted = cur_fuel;
        }
    }

    fn extract_to_cold_in_place(
        &mut self,
        salvaged_shared: Option<Arc<EngineShared>>,
        mut salvaged_spill: Option<Box<ColdSpill>>,
        clean_leaf: &mut bool,
        overflow_scratch: &mut Vec<crate::call_stack::CompactFrameMeta>,
    ) -> Option<ColdParkedVm> {
        if !self.can_dehydrate_shell() {
            return None;
        }
        let (wait_kind, wait_op_idx, timeout_ms, deadline_opt) = self.pending_cold_desc()?;
        self.flush_mounted_fuel();

        let mut frames_inline = [crate::call_stack::CompactFrameMeta::default(); 2];
        let mut inline_bits = [0u64; COLD_INLINE_SCALARS];
        let mut inline_meta = [0u32; COLD_INLINE_SCALARS];
        let mut inline_reg_count = 0usize;
        let mut inline_val = std::mem::MaybeUninit::uninit();
        let mut inline_val_meta = 0u32;
        let mut spill_regs = match salvaged_spill.as_mut() {
            Some(sp) => {
                sp.heap_regs.clear();
                std::mem::take(&mut sp.heap_regs)
            }
            None => Vec::new(),
        };

        let Some((seg_u16, frame_count)) = self.frame.extract_parked_proc_in_place(
            &mut frames_inline,
            overflow_scratch,
            clean_leaf,
            |fi, ri, val| {
                ColdParkedVm::pack_reg(
                    fi,
                    ri,
                    val,
                    &mut inline_bits,
                    &mut inline_meta,
                    &mut inline_reg_count,
                    &mut inline_val,
                    &mut inline_val_meta,
                    &mut spill_regs,
                );
            },
        ) else {
            if inline_val_meta != 0 {
                unsafe {
                    inline_val.assume_init_drop();
                }
            }
            for (_, _, v) in spill_regs {
                celc_mir::sum_layout::drop_value_iterative(v);
            }
            return None;
        };

        self.pending = PendingWait::None;
        self.pooled_inactive = true;

        let spill = if overflow_scratch.is_empty() && spill_regs.is_empty() {
            None
        } else {
            let mut sp = salvaged_spill.unwrap_or_else(|| {
                Box::new(ColdSpill {
                    frames_overflow: Vec::new(),
                    heap_regs: Vec::new(),
                })
            });
            sp.frames_overflow.clear();
            sp.frames_overflow.extend_from_slice(overflow_scratch);
            overflow_scratch.clear();
            sp.heap_regs = spill_regs;
            Some(sp)
        };

        let timeout_ms_enc = ColdParkedVm::encode_timeout(timeout_ms);
        let deadline_ms_p1 = ColdParkedVm::encode_deadline(self.shared.start_instant, deadline_opt);
        let shared = salvaged_shared.unwrap_or_else(|| Arc::clone(&self.shared));
        Some(ColdParkedVm {
            shared,
            spill,
            frames_inline,
            inline_val,
            inline_bits,
            inline_meta,
            inline_val_meta,
            timeout_ms_enc,
            deadline_ms_p1,
            wait_op_idx,
            segment: seg_u16,
            frame_count,
            inline_reg_count: inline_reg_count as u8,
            wait_kind,
        })
    }

    fn try_dehydrate_to_cold(&mut self) -> Option<ColdParkedVm> {
        if !self.can_dehydrate_shell() {
            return None;
        }
        let (wait_kind, wait_op_idx, timeout_ms, deadline_opt) = self.pending_cold_desc()?;
        self.flush_mounted_fuel();
        let (seg_u16, dm) = self.frame.try_dehydrate_parked_proc()?;
        self.pending = PendingWait::None;
        self.pooled_inactive = true;
        Some(ColdParkedVm::from_dehydrated(
            Arc::clone(&self.shared),
            wait_kind,
            wait_op_idx,
            timeout_ms,
            deadline_opt,
            seg_u16,
            dm,
        ))
    }
}

fn finish_mounted_step(
    mut runner: MountedStacklessRunner,
    outcome: StepOutcome,
    salvaged_shared: Option<Arc<EngineShared>>,
    salvaged_spill: Option<Box<ColdSpill>>,
    proc_cell: &mut CompactVmProc,
) -> StepOutcome {
    match &outcome {
        StepOutcome::Exited { .. } => {
            runner.vm.flush_mounted_fuel();
            if let Some(lt) = runner.vm.lifetime.take() {
                lt.store(false, Ordering::Release);
            }
            runner.vm.active_mark_ref = None;
            runner.vm.pending_self_exit = None;
            runner.vm.last_inline_call_exit = None;
            runner.vm.hibernate_requested = false;
            runner.vm.current_gs_from = None;
            runner.vm.staged_gs_reply = StagedGsReply::None;
            runner.vm.gs_init_ack = None;
            *runner.vm.process_dict.borrow_mut() = None;
            *runner.vm.table_slot.borrow_mut() = None;
            runner.vm.owns_resources = false;
            runner.vm.frame.scrub_mounted_proc(&mut runner.clean_leaf);
            checkin_mounted_runner(runner);
            *proc_cell = CompactVmProc::Empty;
        }
        StepOutcome::WaitReceive { .. } | StepOutcome::Hibernate { .. } => {
            let mut overflow_scratch = std::mem::take(&mut runner.overflow_scratch);
            if let Some(cold) = runner.vm.extract_to_cold_in_place(
                salvaged_shared,
                salvaged_spill,
                &mut runner.clean_leaf,
                &mut overflow_scratch,
            ) {
                runner.overflow_scratch = overflow_scratch;
                checkin_mounted_runner(runner);
                *proc_cell = CompactVmProc::Cold(cold);
            } else {
                *proc_cell = CompactVmProc::Hot(runner.vm);
            }
        }
        _ => {
            *proc_cell = CompactVmProc::Hot(runner.vm);
        }
    }
    outcome
}

fn try_make_cold_jit_proc_from_closure(
    shared: &Arc<EngineShared>,
    closure_val: &Value,
    gs_ack: Option<&Arc<GsInitAck>>,
) -> Option<ColdJitProc> {
    if shared
        .frame_opts
        .shared
        .as_ref()
        .is_some_and(|b| b.is_control())
    {
        return None;
    }
    let table = shared.spawn_stackless_jit.as_ref()?;
    let Value::Variant { tag, payload } = closure_val else {
        return None;
    };
    let entry = table.entry_for_variant(*tag)?;
    if entry.uses_general_closure {
        let (pwords, child_heap) =
            build_initial_heap_from_values(&entry.param_shapes, std::slice::from_ref(closure_val))?;
        return Some(ColdJitProc::new_unstarted(
            Arc::clone(shared),
            *tag as u16,
            &pwords,
            gs_ack.cloned(),
            child_heap,
        ));
    }
    if entry.param_shapes.is_empty() {
        if payload.is_some() {
            return None;
        }
        return Some(ColdJitProc::new_unstarted(
            Arc::clone(shared),
            *tag as u16,
            &[],
            gs_ack.cloned(),
            None,
        ));
    }
    let p_box = payload.as_ref()?;
    let Value::Record(fields) = p_box.as_ref() else {
        return None;
    };
    if fields.len() != entry.param_shapes.len() {
        return None;
    }
    if !entry.params_have_heap {
        let mut stack_words = [0u64; 32];
        let mut heap_words: Vec<u64> = Vec::new();
        let dst: &mut [u64] = if entry.param_words <= stack_words.len() {
            &mut stack_words[..entry.param_words]
        } else {
            heap_words.resize(entry.param_words, 0);
            heap_words.as_mut_slice()
        };
        let mut cursor = 0usize;
        let mut all_flat_ok = true;
        for (fval, fshape) in fields.iter().zip(entry.param_shapes.iter()) {
            if let Some(used) = dst
                .get_mut(cursor..)
                .and_then(|s| write_words(fval, fshape, s))
            {
                cursor += used;
            } else {
                all_flat_ok = false;
                break;
            }
        }
        if all_flat_ok && cursor == entry.param_words {
            return Some(ColdJitProc::new_unstarted(
                Arc::clone(shared),
                *tag as u16,
                dst,
                gs_ack.cloned(),
                None,
            ));
        }
    }
    let (pwords, child_heap) = build_initial_heap_from_values(&entry.param_shapes, fields)?;
    Some(ColdJitProc::new_unstarted(
        Arc::clone(shared),
        *tag as u16,
        &pwords,
        gs_ack.cloned(),
        child_heap,
    ))
}

enum WakeupShape<'a> {
    Borrowed(&'a ValueShape),
    Owned(Arc<ValueShape>),
}

impl WakeupShape<'_> {
    #[inline]
    fn as_shape(&self) -> &ValueShape {
        match self {
            Self::Borrowed(s) => s,
            Self::Owned(a) => a.as_ref(),
        }
    }
}

enum OwnedWakeup<'a> {
    None,
    WordsInline {
        buf: [u64; 8],
        len: usize,
    },
    WordsHeap(Vec<u64>),
    UnboxedMsg {
        msg: UnboxedProcMsg,
        shape: WakeupShape<'a>,
        fast_plan: Option<FastMsgPlan>,
        slot_words: usize,
        prefix_tag: Option<u64>,
        total_words: usize,
    },
    ValueMsg {
        val: Value,
        shape: WakeupShape<'a>,
        prefix_tag: Option<u64>,
        total_words: usize,
    },
    GsCallServerExit {
        reason_text: String,
        total_words: usize,
    },
}

#[allow(clippy::too_many_lines)]
fn step_cold_jit_proc(
    cold: &mut ColdJitProc,
    ctx: &mut ProcContext<'_>,
) -> Result<StepOutcome, ExitReason> {
    let is_root = cold.entry_idx == ROOT_MAIN_ENTRY_IDX;
    if ctx.is_force_exiting() {
        let reason = ctx.take_forced_exit_reason();
        if let Some(aux) = cold.aux.as_mut() {
            if let Some(ack) = aux.gs_init_ack.take() {
                ack.resolve(Err(reason.clone()));
            }
        }
        if is_root {
            cold.shared
                .root_signal
                .complete(Err(crate::eval::Error::InvalidValue(format!(
                    "root process exited: {reason:?}"
                ))));
        }
        return Err(reason);
    }

    let mut owned_wakeup = OwnedWakeup::None;

    match cold.wait_kind {
        JitWaitKind::Unstarted => {
            ctx.set_code_epoch((cold.shared.code.version as u32).max(1));
        }
        JitWaitKind::Yielded => {}
        JitWaitKind::RecvWaitTake => {
            let d = &cold.shared.wait_take_ops[cold.wait_op_idx as usize];
            let desc_tag32 = d.tag32;
            let nw = d.fixed_words.unwrap_or(0);
            let sw = d.slot_words;
            let desc_is_opt = d.is_opt;
            let fast_tag = (desc_tag32 & BASE_TAG_MASK).max(1);
            let unboxed_tag = fast_tag | UNBOXED_TAG_BIT;
            let managed_tag = fast_tag | MANAGED_TAG_BIT;
            let total_rep = if desc_is_opt { 1 + sw } else { sw };
            let prefix_tag = desc_is_opt.then_some(1u64);
            let mut resumed = false;

            while let Some((env_kind, env_tag)) =
                ctx.cursor_peek().map(|e| (e.kind, e.type_tag_id))
            {
                if env_kind == (EnvelopeKind::UserInfo as u8) {
                    if d.fixed_words.is_some_and(|n| n <= 5) && env_tag == fast_tag {
                        cold.deadline_ms_p1 = 0;
                        let taken = ctx.cursor_take(None).expect("cursor_peek envelope");
                        if let Ok(w) = taken.try_take_with_tag::<InlineWords40>(fast_tag) {
                            let mut buf = [0u64; 8];
                            if desc_is_opt {
                                buf[0] = 1;
                                buf[1..1 + nw].copy_from_slice(&w.0[..nw]);
                            } else {
                                buf[..nw].copy_from_slice(&w.0[..nw]);
                            }
                            owned_wakeup = OwnedWakeup::WordsInline {
                                buf,
                                len: total_rep,
                            };
                            resumed = true;
                            break;
                        }
                    } else if env_tag == unboxed_tag {
                        cold.deadline_ms_p1 = 0;
                        let taken = ctx.cursor_take(None).expect("cursor_peek envelope");
                        if let Ok(msg) = taken.try_take_with_tag::<UnboxedProcMsg>(unboxed_tag) {
                            owned_wakeup = OwnedWakeup::UnboxedMsg {
                                msg,
                                shape: WakeupShape::Borrowed(&d.shape),
                                fast_plan: d.fast_plan,
                                slot_words: sw,
                                prefix_tag,
                                total_words: total_rep,
                            };
                            resumed = true;
                            break;
                        }
                    } else if env_tag == managed_tag {
                        cold.deadline_ms_p1 = 0;
                        let taken = ctx.cursor_take(None).expect("cursor_peek envelope");
                        if let Ok(val) = taken.try_take_with_tag::<Value>(managed_tag) {
                            owned_wakeup = OwnedWakeup::ValueMsg {
                                val,
                                shape: WakeupShape::Borrowed(&d.shape),
                                prefix_tag,
                                total_words: total_rep,
                            };
                            resumed = true;
                            break;
                        }
                    }
                    ctx.cursor_skip();
                } else if matches!(
                    EnvelopeKind::from_u8(env_kind),
                    Some(EnvelopeKind::SysExit | EnvelopeKind::SysDown)
                ) {
                    let mut sig_buf = [0u64; 8];
                    let matched_sig = sw <= sig_buf.len()
                        && ctx.cursor_peek().is_some_and(|e| {
                            try_synthesize_signal_words(e, &d.shape, &mut sig_buf[..sw]) == Some(sw)
                        });
                    if matched_sig {
                        cold.deadline_ms_p1 = 0;
                        let _ = ctx.cursor_take(None);
                        if total_rep <= 8 {
                            let mut buf = [0u64; 8];
                            if desc_is_opt {
                                buf[0] = 1;
                                buf[1..1 + sw].copy_from_slice(&sig_buf[..sw]);
                            } else {
                                buf[..sw].copy_from_slice(&sig_buf[..sw]);
                            }
                            owned_wakeup = OwnedWakeup::WordsInline {
                                buf,
                                len: total_rep,
                            };
                        } else {
                            let mut hv = vec![0u64; total_rep];
                            if desc_is_opt {
                                hv[0] = 1;
                                hv[1..1 + sw].copy_from_slice(&sig_buf[..sw]);
                            } else {
                                hv[..sw].copy_from_slice(&sig_buf[..sw]);
                            }
                            owned_wakeup = OwnedWakeup::WordsHeap(hv);
                        }
                        resumed = true;
                        break;
                    }
                    ctx.cursor_skip();
                } else {
                    ctx.cursor_skip();
                }
            }

            if !resumed {
                let cur_timeout = cold.timeout_ms();
                let cur_dl = cold.recv_deadline();
                let now = Instant::now();
                let expired = desc_is_opt
                    && (cur_timeout == 0
                        || (cur_timeout != TIMEOUT_INFINITY
                            && (ctx.take_timeout_fired() || cur_dl.is_some_and(|dl| now >= dl))));
                if expired {
                    cold.deadline_ms_p1 = 0;
                    ctx.cursor_rewind(None);
                    if total_rep <= 8 {
                        owned_wakeup = OwnedWakeup::WordsInline {
                            buf: [0u64; 8],
                            len: total_rep,
                        };
                    } else {
                        owned_wakeup = OwnedWakeup::WordsHeap(vec![0u64; total_rep]);
                    }
                } else {
                    let rem_ms = match cur_dl {
                        Some(dl) if cur_timeout != TIMEOUT_INFINITY => dl
                            .saturating_duration_since(now)
                            .as_millis()
                            .clamp(1, (TIMEOUT_INFINITY - 1) as u128)
                            as u64,
                        _ => cur_timeout,
                    };
                    cold.set_timeout_ms(rem_ms);
                    return Ok(StepOutcome::WaitReceive {
                        timeout_ms: rem_ms,
                        reds_used: ctx.reds_used(),
                    });
                }
            }
        }
        JitWaitKind::Recv => {
            if let Some(env) = ctx.cursor_peek() {
                let tag = (((env.kind as u64) << 32) | (env.type_tag_id as u64)).max(1);
                let mut buf = [0u64; 8];
                buf[0] = tag;
                owned_wakeup = OwnedWakeup::WordsInline { buf, len: 1 };
            } else {
                let cur_timeout = cold.timeout_ms();
                let cur_dl = cold.recv_deadline();
                let now = Instant::now();
                let expired = cur_timeout == 0
                    || (cur_timeout != TIMEOUT_INFINITY
                        && (ctx.take_timeout_fired() || cur_dl.is_some_and(|dl| now >= dl)));
                if expired {
                    cold.deadline_ms_p1 = 0;
                    ctx.cursor_rewind(None);
                    owned_wakeup = OwnedWakeup::WordsInline {
                        buf: [0u64; 8],
                        len: 1,
                    };
                } else {
                    let rem_ms = match cur_dl {
                        Some(dl) if cur_timeout != TIMEOUT_INFINITY => dl
                            .saturating_duration_since(now)
                            .as_millis()
                            .clamp(1, (TIMEOUT_INFINITY - 1) as u128)
                            as u64,
                        _ => cur_timeout,
                    };
                    cold.set_timeout_ms(rem_ms);
                    return Ok(StepOutcome::WaitReceive {
                        timeout_ms: rem_ms,
                        reds_used: ctx.reds_used(),
                    });
                }
            }
        }
        JitWaitKind::GsEvent => {
            if let Some(ev_code) = poll_gs_front_event(ctx) {
                let mut buf = [0u64; 8];
                buf[0] = ev_code;
                owned_wakeup = OwnedWakeup::WordsInline { buf, len: 1 };
            } else {
                let cur_timeout = cold.timeout_ms();
                if cur_timeout == 0
                    || (cur_timeout != TIMEOUT_INFINITY && ctx.take_timeout_fired())
                {
                    let mut buf = [0u64; 8];
                    buf[0] = 2;
                    owned_wakeup = OwnedWakeup::WordsInline { buf, len: 1 };
                } else {
                    return Ok(StepOutcome::WaitReceive {
                        timeout_ms: cur_timeout,
                        reds_used: ctx.reds_used(),
                    });
                }
            }
        }
        JitWaitKind::Sleep => {
            let now = Instant::now();
            let cur_dl = cold.recv_deadline();
            if cur_dl.is_none_or(|dl| now >= dl) {
                let _ = ctx.take_timeout_fired();
                cold.deadline_ms_p1 = 0;
                owned_wakeup = OwnedWakeup::WordsInline {
                    buf: [0u64; 8],
                    len: 0,
                };
            } else {
                let rem_ms = cur_dl
                    .unwrap()
                    .saturating_duration_since(now)
                    .as_millis()
                    .clamp(1, (TIMEOUT_INFINITY - 1) as u128) as u64;
                cold.set_timeout_ms(rem_ms);
                return Ok(StepOutcome::WaitReceive {
                    timeout_ms: rem_ms,
                    reds_used: ctx.reds_used(),
                });
            }
        }
        JitWaitKind::GsStart => {
            let ready_opt = cold
                .aux
                .as_ref()
                .and_then(|a| a.gs_start_wait.as_ref())
                .and_then(|(ack, wm)| ack.poll_ready().map(|r| (r, *wm)));
            if let Some((((cpid, cmref), res), with_monitor)) = ready_opt {
                if let Some(a) = cold.aux.as_mut() {
                    a.gs_start_wait = None;
                }
                let mut buf = [0u64; 8];
                match res {
                    Ok(()) => {
                        buf[0] = 0;
                        buf[1] = cpid.raw();
                        if with_monitor {
                            buf[2] = cmref.expect("monitor ref").raw();
                        }
                    }
                    Err(reason) => {
                        let r_w = encode_exit_reason_enum_words(&reason);
                        buf[0] = 1;
                        buf[1] = r_w[0];
                        buf[2] = r_w[1];
                    }
                }
                owned_wakeup = OwnedWakeup::WordsInline { buf, len: 3 };
            } else {
                return Ok(StepOutcome::WaitReceive {
                    timeout_ms: TIMEOUT_INFINITY,
                    reds_used: ctx.reds_used(),
                });
            }
        }
        JitWaitKind::GsCall => {
            let cur_timeout = cold.timeout_ms();
            let timeout = if cur_timeout == TIMEOUT_INFINITY {
                Timeout::Infinity
            } else {
                Timeout::Ms(cur_timeout)
            };
            let Some(aux_mut) = cold.aux.as_mut() else {
                return Err(ExitReason::Custom(Arc::from("missing GsCall aux state")));
            };
            let Some(mut cw) = aux_mut.gs_call_wait.take() else {
                return Err(ExitReason::Custom(Arc::from("missing GsCall wait state")));
            };
            let fast_tag = (cw.reply_tag32 & BASE_TAG_MASK).max(1);
            let total_ret = 1 + cw.reply_slot_words.max(2);

            if cw.reply_can_fast_24 {
                let rep_nw = cw.reply_fixed_words.unwrap_or(cw.reply_slot_words).min(3);
                match ctx.poll_gen_call_with_tag::<InlineReply24, InlineReply24>(
                    cw.reply_token,
                    &mut cw.call_monitor,
                    fast_tag,
                    timeout,
                    true,
                    |w24| w24,
                ) {
                    CallPoll::Ready(w24) => {
                        let mut buf = [0u64; 8];
                        buf[1..1 + rep_nw].copy_from_slice(&w24.0[..rep_nw]);
                        owned_wakeup = OwnedWakeup::WordsInline {
                            buf,
                            len: total_ret,
                        };
                    }
                    CallPoll::TimedOut => {
                        let mut buf = [0u64; 8];
                        buf[0] = 1;
                        owned_wakeup = OwnedWakeup::WordsInline {
                            buf,
                            len: total_ret,
                        };
                    }
                    CallPoll::ServerExited(reason) => {
                        owned_wakeup = OwnedWakeup::GsCallServerExit {
                            reason_text: format_exit_reason_for_call_error(&reason),
                            total_words: total_ret,
                        };
                    }
                    CallPoll::Park(park_ms) => {
                        aux_mut.gs_call_wait = Some(cw);
                        cold.set_timeout_ms(park_ms);
                        return Ok(StepOutcome::WaitCall {
                            timeout_ms: park_ms,
                            reds_used: ctx.reds_used(),
                        });
                    }
                }
            } else {
                let unboxed_tag = fast_tag | UNBOXED_TAG_BIT;
                let managed_tag = fast_tag | MANAGED_TAG_BIT;
                match ctx.poll_gen_call_envelope(cw.reply_token, &mut cw.call_monitor, timeout) {
                    CallPoll::Ready(rep_env) => {
                        let Some(shape) = cw.reply_shape.take() else {
                            return Err(ExitReason::Custom(Arc::from("missing GsCall reply shape")));
                        };
                        if rep_env.type_tag_id == unboxed_tag {
                            let msg = rep_env
                                .try_take_with_tag::<UnboxedProcMsg>(unboxed_tag)
                                .map_err(|_| {
                                    ExitReason::Custom(Arc::from("GsCall unboxed reply mismatch"))
                                })?;
                            owned_wakeup = OwnedWakeup::UnboxedMsg {
                                msg,
                                shape: WakeupShape::Owned(shape),
                                fast_plan: None,
                                slot_words: cw.reply_slot_words,
                                prefix_tag: Some(0),
                                total_words: total_ret,
                            };
                        } else if rep_env.type_tag_id == managed_tag {
                            let val = rep_env
                                .try_take_with_tag::<Value>(managed_tag)
                                .map_err(|_| {
                                    ExitReason::Custom(Arc::from("GsCall managed reply mismatch"))
                                })?;
                            owned_wakeup = OwnedWakeup::ValueMsg {
                                val,
                                shape: WakeupShape::Owned(shape),
                                prefix_tag: Some(0),
                                total_words: total_ret,
                            };
                        } else if rep_env.type_tag_id == fast_tag {
                            let w24 = rep_env
                                .try_take_with_tag::<InlineReply24>(fast_tag)
                                .map_err(|_| {
                                    ExitReason::Custom(Arc::from("GsCall fast reply mismatch"))
                                })?;
                            let rep_nw = cw.reply_slot_words.min(3);
                            let mut buf = [0u64; 8];
                            buf[1..1 + rep_nw].copy_from_slice(&w24.0[..rep_nw]);
                            owned_wakeup = OwnedWakeup::WordsInline {
                                buf,
                                len: total_ret,
                            };
                        } else {
                            return Err(ExitReason::Custom(Arc::from(
                                "GsCall unexpected reply envelope tag",
                            )));
                        }
                    }
                    CallPoll::TimedOut => {
                        if total_ret <= 8 {
                            let mut buf = [0u64; 8];
                            buf[0] = 1;
                            owned_wakeup = OwnedWakeup::WordsInline {
                                buf,
                                len: total_ret,
                            };
                        } else {
                            let mut hv = vec![0u64; total_ret];
                            hv[0] = 1;
                            owned_wakeup = OwnedWakeup::WordsHeap(hv);
                        }
                    }
                    CallPoll::ServerExited(reason) => {
                        owned_wakeup = OwnedWakeup::GsCallServerExit {
                            reason_text: format_exit_reason_for_call_error(&reason),
                            total_words: total_ret,
                        };
                    }
                    CallPoll::Park(park_ms) => {
                        aux_mut.gs_call_wait = Some(cw);
                        cold.set_timeout_ms(park_ms);
                        return Ok(StepOutcome::WaitCall {
                            timeout_ms: park_ms,
                            reds_used: ctx.reds_used(),
                        });
                    }
                }
            }
        }
    }

    if ctx.reds_left() <= 0 {
        return Ok(StepOutcome::Yielded {
            reds_used: ctx.reds_used(),
        });
    }

    let mut existing_aux = cold.aux.take();
    let local_pdict = RefCell::new(None);
    let local_tslot = RefCell::new(None);
    let local_lifetime = OnceLock::new();

    let (
        mut actor_heap,
        mut outer_multi_frames,
        mut spill_words,
        mut active_mark_ref,
        mut current_gs_from,
        mut staged_gs_reply,
        mut gs_init_ack,
        mut owns_resources,
    ) = match existing_aux.as_mut() {
        Some(a) => (
            a.heap.take(),
            std::mem::take(&mut a.multi_frames),
            std::mem::take(&mut a.spill_words),
            a.active_mark_ref.take(),
            a.current_gs_from.take(),
            std::mem::replace(&mut a.staged_gs_reply, StagedGsReply::None),
            a.gs_init_ack.take(),
            a.owns_resources,
        ),
        None => (
            None,
            Vec::new(),
            Vec::new(),
            None,
            None,
            StagedGsReply::None,
            None,
            false,
        ),
    };

    let mut recv_deadline = cold.recv_deadline();
    let mut pending = PendingWait::None;
    let mut pending_self_exit: Option<ExitReason> = None;
    let mut last_inline_call_exit: Option<ExitReason> = None;
    let mut hibernate_requested = false;

    let slice_budget = (ctx.reds_left().clamp(1, 4000)) as u64;
    let self_pid = ctx.self_pid();
    let max_out = cold.shared.frame_opts.available_output(0);
    let mut output_overflow = false;

    let shared_arc = Arc::clone(&cold.shared);
    let (table, entry) = if is_root {
        let Some(t) = shared_arc.main_stackless_jit.as_ref() else {
            return Err(ExitReason::Noproc);
        };
        let Some(e) = t.main_entry() else {
            return Err(ExitReason::Noproc);
        };
        (t.as_ref(), e)
    } else {
        let Some(t) = shared_arc.spawn_stackless_jit.as_ref() else {
            return Err(ExitReason::Noproc);
        };
        let Some(e) = t.entry_for_variant(u32::from(cold.entry_idx)) else {
            return Err(ExitReason::Noproc);
        };
        (t.as_ref(), e)
    };

    let wakeup = match owned_wakeup {
        OwnedWakeup::None => StacklessWakeup::None,
        OwnedWakeup::WordsInline { ref buf, len } => StacklessWakeup::Words(&buf[..len]),
        OwnedWakeup::WordsHeap(ref v) => StacklessWakeup::Words(v.as_slice()),
        OwnedWakeup::UnboxedMsg {
            msg,
            ref shape,
            fast_plan,
            slot_words,
            prefix_tag,
            total_words,
        } => StacklessWakeup::UnboxedMsg {
            msg,
            shape: shape.as_shape(),
            fast_plan,
            slot_words,
            prefix_tag,
            total_words,
        },
        OwnedWakeup::ValueMsg {
            val,
            ref shape,
            prefix_tag,
            total_words,
        } => StacklessWakeup::ValueMsg {
            val,
            shape: shape.as_shape(),
            prefix_tag,
            total_words,
        },
        OwnedWakeup::GsCallServerExit {
            reason_text,
            total_words,
        } => StacklessWakeup::GsCallServerExit {
            reason_text,
            total_words,
        },
    };

    let shared_ref = &shared_arc;
    let resume_site_in = cold.resume_site;
    let mut single_ckpt = SingleFrameCkptIo {
        inline_words: &mut cold.inline_words,
        words_len: &mut cold.words_len,
        spill_words: &mut spill_words,
    };

    let report = {
        let (pdict_ref, tslot_ref, lt_ref) = match existing_aux.as_ref() {
            Some(a) => (&a.process_dict, &a.table_slot, &a.lifetime),
            None => (&local_pdict, &local_tslot, &local_lifetime),
        };
        let direct_host = ProcDirectHost {
            shared: shared_ref,
            self_pid,
            process_dict: pdict_ref,
            table_slot: tslot_ref,
            lifetime: lt_ref,
            turn: RefCell::new(ProcTurnBorrow {
                ctx,
                active_mark_ref: &mut active_mark_ref,
                recv_deadline: &mut recv_deadline,
                pending: &mut pending,
                pending_self_exit: &mut pending_self_exit,
                last_inline_call_exit: &mut last_inline_call_exit,
                hibernate_requested: &mut hibernate_requested,
                current_gs_from: &mut current_gs_from,
                staged_gs_reply: &mut staged_gs_reply,
                gs_init_ack: &mut gs_init_ack,
                owns_resources: &mut owns_resources,
            }),
        };
        run_stackless_proc_turn(
            table,
            entry,
            resume_site_in,
            &mut single_ckpt,
            &mut outer_multi_frames,
            &mut actor_heap,
            wakeup,
            slice_budget,
            shared_ref.frame_opts.max_depth,
            shared_ref.frame_opts.max_memory_bytes,
            max_out,
            shared_ref.frame_opts.cancel.as_ref(),
            shared_ref.frame_opts.deadline,
            &direct_host,
            |out_bytes| {
                if shared_ref.frame_opts.charge_output(out_bytes.len()).is_err() {
                    shared_ref.frame_opts.fail_output_exceeded();
                    output_overflow = true;
                } else {
                    shared_ref
                        .output
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .extend_from_slice(out_bytes);
                }
            },
        )
    };

    cold.shared
        .total_fuel
        .fetch_add(report.fuel_used, Ordering::Relaxed);
    if report.peak_memory_bytes > cold.shared.peak_memory_bytes.load(Ordering::Relaxed) {
        cold.shared
            .peak_memory_bytes
            .fetch_max(report.peak_memory_bytes, Ordering::Relaxed);
    }
    if report.max_depth > cold.shared.max_depth.load(Ordering::Relaxed) {
        cold.shared
            .max_depth
            .fetch_max(report.max_depth, Ordering::Relaxed);
    }
    let _ = ctx.charge_reds(report.fuel_used as i64);

    if output_overflow {
        let reason = ExitReason::Custom(Arc::from("OutputExceeded"));
        if let Some(ack) = gs_init_ack.take() {
            ack.resolve(Err(reason.clone()));
        }
        if is_root {
            cold.shared
                .root_signal
                .complete(Err(crate::eval::Error::OutputExceeded));
        }
        return Err(reason);
    }

    let cleanup_terminal = |existing_aux: &mut Option<Box<ColdJitAux>>,
                            local_lt: &OnceLock<Arc<AtomicBool>>,
                            gs_init_ack: &mut Option<Arc<GsInitAck>>,
                            reason: &ExitReason| {
        if let Some(ack) = gs_init_ack.take() {
            ack.resolve(Err(reason.clone()));
        }
        if let Some(lt) = local_lt.get() {
            lt.store(false, Ordering::Release);
        }
        if let Some(mut a) = existing_aux.take() {
            if let Some(lt) = a.lifetime.take() {
                lt.store(false, Ordering::Release);
            }
        }
    };

    match report.exit {
        StacklessTurnExit::Completed(ret_val) => {
            let reason = pending_self_exit.unwrap_or(ExitReason::Normal);
            cleanup_terminal(&mut existing_aux, &local_lifetime, &mut gs_init_ack, &reason);
            if is_root {
                if matches!(reason, ExitReason::Normal) {
                    cold.shared.root_signal.complete(Ok(ret_val));
                } else {
                    cold.shared.root_signal.complete(Err(
                        crate::eval::Error::InvalidValue(format!("process exited: {reason:?}")),
                    ));
                }
            }
            Err(reason)
        }
        StacklessTurnExit::Failed(eval_err) => {
            let reason = ExitReason::Custom(Arc::from(format!("{eval_err:?}")));
            cleanup_terminal(&mut existing_aux, &local_lifetime, &mut gs_init_ack, &reason);
            if is_root {
                cold.shared.root_signal.complete(Err(eval_err));
            }
            Err(reason)
        }
        StacklessTurnExit::Yielded { resume_site } => {
            cold.resume_site = resume_site;
            cold.wait_kind = JitWaitKind::Yielded;
            cold.deadline_ms_p1 =
                ColdParkedVm::encode_deadline(cold.shared.start_instant, recv_deadline);

            let local_has_state = local_pdict.borrow().is_some()
                || local_tslot.borrow().is_some()
                || local_lifetime.get().is_some();
            if existing_aux.is_some()
                || local_has_state
                || actor_heap.is_some()
                || !outer_multi_frames.is_empty()
                || !spill_words.is_empty()
                || active_mark_ref.is_some()
                || current_gs_from.is_some()
                || !matches!(staged_gs_reply, StagedGsReply::None)
                || gs_init_ack.is_some()
                || owns_resources
            {
                let mut a = existing_aux.unwrap_or_else(|| {
                    let mut fresh = Box::new(ColdJitAux::new_empty());
                    fresh.process_dict = local_pdict;
                    fresh.table_slot = local_tslot;
                    if let Some(lt) = local_lifetime.get() {
                        let _ = fresh.lifetime.set(Arc::clone(lt));
                    }
                    fresh
                });
                a.heap = actor_heap;
                a.multi_frames = outer_multi_frames;
                a.spill_words = spill_words;
                a.active_mark_ref = active_mark_ref;
                a.current_gs_from = current_gs_from;
                a.staged_gs_reply = staged_gs_reply;
                a.gs_init_ack = gs_init_ack;
                a.owns_resources = owns_resources;
                if !a.is_clean_and_unused() {
                    cold.aux = Some(a);
                }
            }
            Ok(StepOutcome::Yielded {
                reds_used: ctx.reds_used(),
            })
        }
        StacklessTurnExit::Parked { resume_site } => {
            if let Some(reason) = pending_self_exit.take() {
                cleanup_terminal(&mut existing_aux, &local_lifetime, &mut gs_init_ack, &reason);
                if is_root {
                    if matches!(reason, ExitReason::Normal) {
                        cold.shared.root_signal.complete(Ok(None));
                    } else {
                        cold.shared.root_signal.complete(Err(
                            crate::eval::Error::InvalidValue(format!(
                                "process exited: {reason:?}"
                            )),
                        ));
                    }
                }
                return Err(reason);
            }
            cold.resume_site = resume_site;

            let mut gs_start_wait: Option<(Arc<GsInitAck>, bool)> = None;
            let mut gs_call_wait: Option<GsCallWaitState> = None;
            let mut is_wait_call = false;
            let wait_timeout_ms = match pending {
                PendingWait::RecvWaitTake {
                    wait_op_idx,
                    timeout_ms,
                    ..
                } => {
                    cold.wait_kind = JitWaitKind::RecvWaitTake;
                    cold.wait_op_idx = wait_op_idx as u16;
                    cold.set_timeout_ms(timeout_ms);
                    cold.deadline_ms_p1 =
                        ColdParkedVm::encode_deadline(cold.shared.start_instant, recv_deadline);
                    timeout_ms
                }
                PendingWait::Recv { timeout_ms, .. } => {
                    cold.wait_kind = JitWaitKind::Recv;
                    cold.set_timeout_ms(timeout_ms);
                    cold.deadline_ms_p1 =
                        ColdParkedVm::encode_deadline(cold.shared.start_instant, recv_deadline);
                    timeout_ms
                }
                PendingWait::GsEvent { timeout_ms, .. } => {
                    cold.wait_kind = JitWaitKind::GsEvent;
                    cold.set_timeout_ms(timeout_ms);
                    cold.deadline_ms_p1 = 0;
                    timeout_ms
                }
                PendingWait::Sleep { deadline, .. } => {
                    let rem_ms = deadline
                        .saturating_duration_since(Instant::now())
                        .as_millis()
                        .clamp(1, (TIMEOUT_INFINITY - 1) as u128)
                        as u64;
                    cold.wait_kind = JitWaitKind::Sleep;
                    cold.set_timeout_ms(rem_ms);
                    cold.deadline_ms_p1 = ColdParkedVm::encode_deadline(
                        cold.shared.start_instant,
                        Some(deadline),
                    );
                    rem_ms
                }
                PendingWait::GsStart {
                    ack, with_monitor, ..
                } => {
                    cold.wait_kind = JitWaitKind::GsStart;
                    cold.set_timeout_ms(TIMEOUT_INFINITY);
                    cold.deadline_ms_p1 = 0;
                    gs_start_wait = Some((ack, with_monitor));
                    TIMEOUT_INFINITY
                }
                PendingWait::GsCall {
                    reply_token,
                    call_monitor,
                    reply_tag32,
                    reply_fixed_words,
                    reply_slot_words,
                    reply_can_fast_24,
                    reply_shape,
                    timeout_ms,
                    ..
                } => {
                    cold.wait_kind = JitWaitKind::GsCall;
                    cold.set_timeout_ms(timeout_ms);
                    cold.deadline_ms_p1 = 0;
                    is_wait_call = true;
                    gs_call_wait = Some(GsCallWaitState {
                        reply_token,
                        call_monitor,
                        reply_tag32,
                        reply_fixed_words,
                        reply_slot_words,
                        reply_can_fast_24,
                        reply_shape,
                    });
                    timeout_ms
                }
                PendingWait::None => {
                    let reason = ExitReason::Custom(Arc::from("unexpected stackless park state"));
                    cleanup_terminal(&mut existing_aux, &local_lifetime, &mut gs_init_ack, &reason);
                    if is_root {
                        cold.shared.root_signal.complete(Err(
                            crate::eval::Error::InvalidValue(
                                "unexpected stackless park state".into(),
                            ),
                        ));
                    }
                    return Err(reason);
                }
            };

            let local_has_state = local_pdict.borrow().is_some()
                || local_tslot.borrow().is_some()
                || local_lifetime.get().is_some();
            if existing_aux.is_some()
                || local_has_state
                || actor_heap.is_some()
                || !outer_multi_frames.is_empty()
                || !spill_words.is_empty()
                || active_mark_ref.is_some()
                || current_gs_from.is_some()
                || !matches!(staged_gs_reply, StagedGsReply::None)
                || gs_init_ack.is_some()
                || gs_start_wait.is_some()
                || gs_call_wait.is_some()
                || owns_resources
            {
                let mut a = existing_aux.unwrap_or_else(|| {
                    let mut fresh = Box::new(ColdJitAux::new_empty());
                    fresh.process_dict = local_pdict;
                    fresh.table_slot = local_tslot;
                    if let Some(lt) = local_lifetime.get() {
                        let _ = fresh.lifetime.set(Arc::clone(lt));
                    }
                    fresh
                });
                a.heap = actor_heap;
                a.multi_frames = outer_multi_frames;
                a.spill_words = spill_words;
                a.active_mark_ref = active_mark_ref;
                a.current_gs_from = current_gs_from;
                a.staged_gs_reply = staged_gs_reply;
                a.gs_init_ack = gs_init_ack;
                a.gs_start_wait = gs_start_wait;
                a.gs_call_wait = gs_call_wait;
                a.owns_resources = owns_resources;
                if !a.is_clean_and_unused() {
                    cold.aux = Some(a);
                }
            }

            if is_wait_call {
                Ok(StepOutcome::WaitCall {
                    timeout_ms: wait_timeout_ms,
                    reds_used: ctx.reds_used(),
                })
            } else if hibernate_requested && wait_timeout_ms == TIMEOUT_INFINITY {
                Ok(StepOutcome::Hibernate {
                    reds_used: ctx.reds_used(),
                })
            } else {
                Ok(StepOutcome::WaitReceive {
                    timeout_ms: wait_timeout_ms,
                    reds_used: ctx.reds_used(),
                })
            }
        }
    }
}

fn compact_vm_proc_step(proc_cell: &mut CompactVmProc, ctx: &mut ProcContext<'_>) -> StepOutcome {
    ensure_worker_drop_offload_armed();

    match proc_cell {
        CompactVmProc::Empty => {
            return StepOutcome::Exited {
                reason: ExitReason::Normal,
                reds_used: 1,
            };
        }
        CompactVmProc::Unstarted(_) => {
            if ctx.is_force_exiting() {
                let reason = ctx.take_forced_exit_reason();
                if let CompactVmProc::Unstarted(mut u) =
                    std::mem::replace(proc_cell, CompactVmProc::Empty)
                {
                    if let Some(ack) = u.gs_init_ack.take() {
                        ack.resolve(Err(reason.clone()));
                    }
                }
                return StepOutcome::Exited {
                    reason,
                    reds_used: 1,
                };
            }
            let CompactVmProc::Unstarted(mut u) =
                std::mem::replace(proc_cell, CompactVmProc::Empty)
            else {
                unreachable!()
            };
            ctx.set_code_epoch((u.shared.code.version as u32).max(1));
            let ack = u.gs_init_ack.take();
            let shared = Arc::clone(&u.shared);
            let closure_val = unsafe { std::ptr::read(&u.closure_val).into_inner() };
            unsafe {
                std::ptr::drop_in_place(&mut u.shared);
                std::ptr::drop_in_place(&mut u.gs_init_ack);
            }
            std::mem::forget(u);
            if ack.is_none()
                && !shared
                    .frame_opts
                    .shared
                    .as_ref()
                    .is_some_and(|b| b.is_control())
            {
                if let Some((compiled, seg_name)) = &shared.spawn_oneshot_jit {
                    let jit_opts = crate::eval::Options {
                        max_depth: shared.frame_opts.max_depth,
                        max_memory_bytes: shared.frame_opts.max_memory_bytes,
                        max_output_bytes: shared.frame_opts.available_output(0),
                        cancel: shared.frame_opts.cancel.clone(),
                        deadline: shared.frame_opts.deadline,
                    };
                    let process_dict = RefCell::new(None);
                    let table_slot = RefCell::new(None);
                    let lifetime = OnceLock::new();
                    let mut active_mark_ref = None;
                    let mut recv_deadline = None;
                    let mut pending = PendingWait::None;
                    let mut pending_self_exit = None;
                    let mut last_inline_call_exit = None;
                    let mut hibernate_requested = false;
                    let mut current_gs_from = None;
                    let mut staged_gs_reply = StagedGsReply::None;
                    let mut gs_init_ack_none = None;
                    let mut owns_resources = false;
                    let self_pid = ctx.self_pid();
                    let out_opt = {
                        let direct_host = ProcDirectHost {
                            shared: &shared,
                            self_pid,
                            process_dict: &process_dict,
                            table_slot: &table_slot,
                            lifetime: &lifetime,
                            turn: RefCell::new(ProcTurnBorrow {
                                ctx,
                                active_mark_ref: &mut active_mark_ref,
                                recv_deadline: &mut recv_deadline,
                                pending: &mut pending,
                                pending_self_exit: &mut pending_self_exit,
                                last_inline_call_exit: &mut last_inline_call_exit,
                                hibernate_requested: &mut hibernate_requested,
                                current_gs_from: &mut current_gs_from,
                                staged_gs_reply: &mut staged_gs_reply,
                                gs_init_ack: &mut gs_init_ack_none,
                                owns_resources: &mut owns_resources,
                            }),
                        };
                        compiled.run_with_host(
                            seg_name,
                            std::slice::from_ref(&closure_val),
                            &jit_opts,
                            Some(&direct_host),
                            false,
                            None,
                            || crate::eval::Outcome {
                                reply: None,
                                output: Vec::new(),
                                stats: crate::eval::Stats::default(),
                                error: Some(crate::eval::Error::InvalidPlan(
                                    "oneshot fallback".into(),
                                )),
                            },
                        )
                    };
                    let fallback = matches!(
                        out_opt.as_ref().and_then(|o| o.error.as_ref()),
                        Some(crate::eval::Error::InvalidPlan(_))
                    );
                    if let Some(outcome) = out_opt.filter(|_| !fallback) {
                        drop(closure_val);
                        if !outcome.output.is_empty() {
                            shared
                                .output
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .extend_from_slice(&outcome.output);
                        }
                        let fuel = outcome.stats.fuel_used.max(1);
                        shared.total_fuel.fetch_add(fuel, Ordering::Relaxed);
                        shared
                            .peak_memory_bytes
                            .fetch_max(outcome.stats.peak_memory_bytes, Ordering::Relaxed);
                        shared
                            .max_depth
                            .fetch_max(outcome.stats.max_depth, Ordering::Relaxed);
                        let _ = ctx.charge_reds(fuel as i64);
                        let reason = match outcome.error {
                            None => pending_self_exit.unwrap_or(ExitReason::Normal),
                            Some(err) => ExitReason::Custom(Arc::from(format!("{err:?}"))),
                        };
                        return StepOutcome::Exited {
                            reason,
                            reds_used: ctx.reds_used(),
                        };
                    }
                }

                // Zero-alloc stackless mounted spawn fast path when hot fiber pool is full!
                let live_hint = shared.handle.live_processes();
                if !crate::cranelift_jit::fiber::can_acquire_proc_fiber(live_hint) {
                    if let Some(spawn_exec) = &shared.spawn_exec {
                        if let Ok(mut runner) = checkout_mounted_runner(&shared) {
                            if !Arc::ptr_eq(&runner.vm.shared, &shared) {
                                runner.vm.shared = Arc::clone(&shared);
                            }
                            runner.vm.is_root = false;
                            runner.vm.pooled_inactive = false;
                            runner.vm.fuel_accounted = 0;
                            runner.vm.recv_deadline = None;
                            runner.vm.pending = PendingWait::None;
                            if let Err(err) = runner.vm.frame.reset_mounted_proc_spawn(
                                &shared.code,
                                spawn_exec,
                                closure_val,
                                &shared.frame_opts,
                                &mut runner.clean_leaf,
                            ) {
                                checkin_mounted_runner(runner);
                                return StepOutcome::Exited {
                                    reason: ExitReason::Custom(Arc::from(format!("{err:?}"))),
                                    reds_used: 1,
                                };
                            }
                            let outcome = runner.vm.step(ctx);
                            return finish_mounted_step(runner, outcome, Some(shared), None, proc_cell);
                        }
                    }
                }
            }
            match acquire_vm_state_for_spawn(shared, closure_val, ack.clone()) {
                Ok(st) => {
                    *proc_cell = CompactVmProc::Hot(st);
                }
                Err(reason) => {
                    if let Some(a) = ack {
                        a.resolve(Err(reason.clone()));
                    }
                    return StepOutcome::Exited {
                        reason,
                        reds_used: 1,
                    };
                }
            }
        }
        CompactVmProc::Cold(cold) => {
            if ctx.is_force_exiting() {
                let reason = ctx.take_forced_exit_reason();
                *proc_cell = CompactVmProc::Empty;
                return StepOutcome::Exited {
                    reason,
                    reds_used: 1,
                };
            }
            let cur_timeout = cold.timeout_ms();
            let cur_dl = cold.recv_deadline();
            let ready = match cold.wait_kind {
                ColdWaitKind::Recv | ColdWaitKind::RecvWaitTake => {
                    if ctx.cursor_peek().is_some() || cur_timeout == 0 {
                        true
                    } else if cur_timeout != TIMEOUT_INFINITY {
                        let now = Instant::now();
                        if ctx.take_timeout_fired() || cur_dl.is_some_and(|dl| now >= dl) {
                            cold.set_timeout_ms(0);
                            true
                        } else {
                            if let Some(dl) = cur_dl {
                                cold.set_timeout_ms(
                                    dl.saturating_duration_since(now)
                                        .as_millis()
                                        .clamp(1, (TIMEOUT_INFINITY - 1) as u128)
                                        as u64,
                                );
                            }
                            false
                        }
                    } else {
                        false
                    }
                }
                ColdWaitKind::GsEvent => {
                    if poll_gs_front_event(ctx).is_some() {
                        true
                    } else if cur_timeout == 0
                        || (cur_timeout != TIMEOUT_INFINITY && ctx.take_timeout_fired())
                    {
                        cold.set_timeout_ms(0);
                        true
                    } else {
                        false
                    }
                }
                ColdWaitKind::Sleep => {
                    let now = Instant::now();
                    if cur_dl.is_none_or(|dl| now >= dl) {
                        true
                    } else {
                        cold.set_timeout_ms(
                            cur_dl
                                .unwrap()
                                .saturating_duration_since(now)
                                .as_millis()
                                .clamp(1, (TIMEOUT_INFINITY - 1) as u128)
                                as u64,
                        );
                        false
                    }
                }
            };
            if !ready {
                return StepOutcome::WaitReceive {
                    timeout_ms: cold.timeout_ms(),
                    reds_used: ctx.reds_used(),
                };
            }
            let CompactVmProc::Cold(taken_cold) =
                std::mem::replace(proc_cell, CompactVmProc::Empty)
            else {
                unreachable!()
            };
            let mut runner = match checkout_mounted_runner(&taken_cold.shared) {
                Ok(r) => r,
                Err(reason) => {
                    return StepOutcome::Exited {
                        reason,
                        reds_used: ctx.reds_used(),
                    };
                }
            };
            let (salvaged_shared, salvaged_spill) = match taken_cold.mount_into_runner(&mut runner) {
                Ok(pair) => pair,
                Err(reason) => {
                    runner.vm.frame.scrub_mounted_proc(&mut runner.clean_leaf);
                    checkin_mounted_runner(runner);
                    return StepOutcome::Exited {
                        reason,
                        reds_used: ctx.reds_used(),
                    };
                }
            };
            let outcome = runner.vm.step(ctx);
            return finish_mounted_step(runner, outcome, Some(salvaged_shared), salvaged_spill, proc_cell);
        }
        CompactVmProc::Jit(cold_jit) => {
            return match step_cold_jit_proc(cold_jit, ctx) {
                Ok(outcome) => outcome,
                Err(reason) => {
                    *proc_cell = CompactVmProc::Empty;
                    StepOutcome::Exited {
                        reason,
                        reds_used: ctx.reds_used().max(1),
                    }
                }
            };
        }
        CompactVmProc::Hot(_) => {}
    }

    let CompactVmProc::Hot(st) = proc_cell else {
        unreachable!()
    };
    let outcome = st.step(ctx);
    match &outcome {
        StepOutcome::Exited { .. } => {
            if let CompactVmProc::Hot(done_box) =
                std::mem::replace(proc_cell, CompactVmProc::Empty)
            {
                recycle_vm_state_box(done_box);
            }
        }
        StepOutcome::WaitReceive { .. } | StepOutcome::Hibernate { .. }
            if !st.frame.has_native_fiber() =>
        {
            if let Some(cold) = st.try_dehydrate_to_cold() {
                if let CompactVmProc::Hot(mut cold_box) =
                    std::mem::replace(proc_cell, CompactVmProc::Cold(cold))
                {
                    cold_box.reset_for_pool();
                    let _ = TLS_VM_STATE_POOL.try_with(|pool| {
                        let mut pool = pool.borrow_mut();
                        if pool.len() < TLS_VM_STATE_POOL_CAP {
                            pool.push(cold_box);
                        }
                    });
                }
            }
        }
        _ => {}
    }
    outcome
}

#[allow(clippy::too_many_arguments)]
fn spawn_child_vm_shared(
    shared: &Arc<EngineShared>,
    parent: Pid,
    closure_val: Value,
    link: bool,
    monitor: bool,
    gs_ack: Option<Arc<GsInitAck>>,
) -> Result<(Pid, Option<MonitorRef>), ExitReason> {
    if shared.spawn_exec.is_none() {
        return Err(ExitReason::Noproc);
    }
    let is_gs = gs_ack.is_some();
    let child_proc = if let Some(jit_proc) =
        try_make_cold_jit_proc_from_closure(shared, &closure_val, gs_ack.as_ref())
    {
        drop(closure_val);
        CompactVmProc::Jit(jit_proc)
    } else {
        shared.fallback_spawns.fetch_add(1, Ordering::Relaxed);
        CompactVmProc::Unstarted(UnstartedVmProc {
            shared: Arc::clone(shared),
            closure_val: PackedValue8::new(closure_val),
            gs_init_ack: gs_ack,
        })
    };

    if is_gs {
        shared
            .handle
            .spawn_gs_stateful(
                Some(parent),
                link,
                monitor,
                child_proc,
                compact_vm_proc_step,
            )
            .map_err(|_| ExitReason::Noproc)
    } else if link {
        shared
            .handle
            .spawn_link(parent, child_proc, compact_vm_proc_step)
            .map(|p| (p, None))
            .map_err(|_| ExitReason::Noproc)
    } else if monitor {
        shared
            .handle
            .spawn_monitor(parent, child_proc, compact_vm_proc_step)
            .map(|(p, m)| (p, Some(m)))
            .map_err(|_| ExitReason::Noproc)
    } else {
        shared
            .handle
            .spawn_stateful(child_proc, compact_vm_proc_step)
            .map(|p| (p, None))
            .map_err(|_| ExitReason::Noproc)
    }
}

/// Peek front mailbox envelope for `__cel_gs_loop`, discarding any late stale `GenReply` envelopes!
/// Event codes (aligned 1-to-1 with `celc_parser::proc_syntax`):
/// `0=GenCall, 1=GenCast, 2=Timeout, 3=SysExit/ParentShutdown, 4=SysDown, 5=UserInfo`.
fn poll_gs_front_event(ctx: &mut ProcContext<'_>) -> Option<u64> {
    ctx.cursor_rewind(None);
    loop {
        let env = ctx.cursor_peek()?;
        match EnvelopeKind::from_u8(env.kind) {
            Some(EnvelopeKind::GenReply) => {
                // Late reply from a previously timed-out outgoing `gen_server:call`: discard silently.
                let _ = ctx.cursor_take(None);
                continue;
            }
            Some(EnvelopeKind::GenCall) => return Some(0),
            Some(EnvelopeKind::GenCast) => return Some(1),
            Some(EnvelopeKind::SysControl) if env.variant_tag == 1 => return Some(3),
            Some(EnvelopeKind::SysExit) => return Some(3),
            Some(EnvelopeKind::SysDown) => return Some(4),
            Some(EnvelopeKind::UserInfo | EnvelopeKind::SysControl) => return Some(5),
            None => {
                let _ = ctx.cursor_take(None);
            }
        }
    }
}

fn deliver_gs_reply(
    ctx: &mut ProcContext<'_>,
    caller: Pid,
    reply_token: u64,
    base_tag32: u32,
    shape: &ValueShape,
    resp: Value,
) -> bool {
    let fast_tag = (base_tag32 & BASE_TAG_MASK).max(1);
    if let Some(w24) = try_pack_24(&resp, shape) {
        let w24_copy = w24;
        ctx.reply_to_fast_or_env(caller, reply_token, Some(w24), move || {
            Envelope::with_custom_tag(EnvelopeKind::GenReply, 0, fast_tag, 0, reply_token, w24_copy)
        })
    } else if let Some(unboxed) = UnboxedProcMsg::from_value(&resp, shape) {
        let unboxed_tag = fast_tag | UNBOXED_TAG_BIT;
        ctx.reply_to_fast_or_env::<InlineReply24>(caller, reply_token, None, move || {
            Envelope::with_custom_tag(
                EnvelopeKind::GenReply,
                0,
                unboxed_tag,
                0,
                reply_token,
                unboxed,
            )
        })
    } else {
        LAST_C1M_FALLBACK_MESSAGES.fetch_add(1, Ordering::Relaxed);
        let managed_tag = fast_tag | MANAGED_TAG_BIT;
        ctx.reply_to_fast_or_env::<InlineReply24>(caller, reply_token, None, move || {
            Envelope::with_custom_tag(EnvelopeKind::GenReply, 0, managed_tag, 0, reply_token, resp)
        })
    }
}

fn execute_proc_pg(
    handle: &ProcHandle,
    self_pid: Pid,
    op: &str,
    args: &[Value],
) -> Result<Value, String> {
    let local_node = || Value::Text("local".into());
    match op {
        "self_pid" => Ok(Value::Record(vec![
            local_node(),
            Value::U64(1),
            Value::U64(self_pid.raw()),
        ])),
        "start" => Ok(Value::Bool(true)),
        "join" => {
            let (
                Some(Value::Atom(scope)),
                Some(Value::Text(group)),
                Some(Value::Vector { elements, .. }),
            ) = (args.first(), args.get(1), args.get(2))
            else {
                return Err("invalid pg:join arguments".into());
            };
            let skey = atom_key_u32(*scope);
            let mut joined_any = false;
            for v in elements.as_slice() {
                if let Value::U64(raw) = v {
                    if handle.pg_join(skey, group.clone(), Pid::from_raw(*raw)) {
                        joined_any = true;
                    }
                }
            }
            Ok(Value::Bool(joined_any))
        }
        "leave" => {
            let (
                Some(Value::Atom(scope)),
                Some(Value::Text(group)),
                Some(Value::Vector { elements, .. }),
            ) = (args.first(), args.get(1), args.get(2))
            else {
                return Err("invalid pg:leave arguments".into());
            };
            let skey = atom_key_u32(*scope);
            let mut left_any = false;
            for v in elements.as_slice() {
                if let Value::U64(raw) = v {
                    if handle.pg_leave(skey, group, Pid::from_raw(*raw)) {
                        left_any = true;
                    }
                }
            }
            Ok(Value::Bool(left_any))
        }
        "members" => {
            let (Some(Value::Atom(scope)), Some(Value::Text(group))) = (args.first(), args.get(1))
            else {
                return Err("invalid pg:members arguments".into());
            };
            let pids = handle.pg_members(atom_key_u32(*scope), group);
            let items: Vec<Value> = pids
                .iter()
                .map(|p| Value::Record(vec![local_node(), Value::U64(1), Value::U64(p.raw())]))
                .collect();
            let cap = items.len();
            Ok(Value::Vector {
                elements: SharedVec::from_vec(items),
                capacity: cap,
            })
        }
        "local_members" => {
            let (Some(Value::Atom(scope)), Some(Value::Text(group))) = (args.first(), args.get(1))
            else {
                return Err("invalid pg:local_members arguments".into());
            };
            let pids = handle.pg_members(atom_key_u32(*scope), group);
            let items: Vec<Value> = pids.iter().map(|p| Value::U64(p.raw())).collect();
            let cap = items.len();
            Ok(Value::Vector {
                elements: SharedVec::from_vec(items),
                capacity: cap,
            })
        }
        "groups" | "local_groups" => {
            let Some(Value::Atom(scope)) = args.first() else {
                return Err("invalid pg:groups scope".into());
            };
            let groups = handle.pg_which_groups(atom_key_u32(*scope));
            let items: Vec<Value> = groups.into_iter().map(Value::Text).collect();
            let cap = items.len();
            Ok(Value::Vector {
                elements: SharedVec::from_vec(items),
                capacity: cap,
            })
        }
        _ => Err(format!("pg operation `{op}` not supported in local C1M mode")),
    }
}

fn map_frame_error(err: owned_async::Error) -> crate::eval::Error {
    match err {
        owned_async::Error::Machine(fault) => fault.into(),
        owned_async::Error::Cancelled => crate::eval::Error::Cancelled,
        owned_async::Error::DeadlineExceeded => crate::eval::Error::DeadlineExceeded,
        owned_async::Error::DepthExceeded => crate::eval::Error::DepthExceeded,
        owned_async::Error::MemoryExceeded => crate::eval::Error::MemoryExceeded,
        owned_async::Error::OutputExceeded => crate::eval::Error::OutputExceeded,
        other => crate::eval::Error::InvalidValue(format!("{other:?}")),
    }
}

pub fn execute_prepared(
    prepared: &PreparedProcProgram,
    workers: usize,
    max_processes: usize,
    frame_opts: FrameOptions,
    mut control: impl FnMut() -> Option<crate::eval::Error>,
) -> (
    Option<Value>,
    Vec<u8>,
    crate::eval::Stats,
    Option<crate::eval::Error>,
) {
    if let Some(err) = control() {
        return (None, Vec::new(), Default::default(), Some(err));
    }

    LAST_C1M_FALLBACK_SPAWNS.store(0, Ordering::Release);
    LAST_C1M_FALLBACK_MESSAGES.store(0, Ordering::Release);

    let mut proc_rt = ProcRuntime::start(ProcConfig {
        workers: workers.max(1),
        max_processes: max_processes.max(64),
        max_biz_timers: max_processes.max(65_536),
        save_queue_warn_threshold: 4_096,
    });
    let handle = proc_rt.handle();

    let is_control_mode = frame_opts
        .shared
        .as_ref()
        .is_some_and(|b| b.is_control());

    let shared = Arc::new(EngineShared {
        handle: handle.clone(),
        code: Arc::clone(&prepared.image),
        main_stackless_jit: prepared.main_stackless_jit.clone(),
        spawn_exec: prepared.spawn_exec.clone(),
        spawn_oneshot_jit: prepared.spawn_oneshot_jit.clone(),
        spawn_stackless_jit: prepared.spawn_stackless_jit.clone(),
        op_meta: Arc::clone(&prepared.op_meta),
        fast_ops: Arc::clone(&prepared.fast_ops),
        wait_take_ops: Arc::clone(&prepared.wait_take_ops),
        concurrent: Box::new(crate::concurrent::Registry::default()),
        frame_opts: frame_opts.clone(),
        start_instant: Instant::now(),
        output: Mutex::new(Vec::new()),
        total_fuel: AtomicU64::new(0),
        peak_memory_bytes: AtomicUsize::new(0),
        max_depth: AtomicUsize::new(1),
        fallback_spawns: AtomicU64::new(0),
        root_signal: Arc::new(RootSignal::new()),
    });

    let prev_reg = ACTIVE_CONCURRENT_REG.swap(
        (&*shared.concurrent as *const crate::concurrent::Registry).cast_mut(),
        Ordering::AcqRel,
    );

    let root_proc = if !is_control_mode && prepared.main_stackless_jit.is_some() {
        CompactVmProc::Jit(ColdJitProc::new_unstarted(
            Arc::clone(&shared),
            ROOT_MAIN_ENTRY_IDX,
            &[],
            None,
            None,
        ))
    } else {
        if !is_control_mode {
            shared.fallback_spawns.fetch_add(1, Ordering::Relaxed);
        }
        let root_frame = match Frame::with_executable_owned_reusing(
            Arc::clone(&prepared.image),
            Arc::clone(&prepared.main_exec),
            Vec::new(),
            frame_opts,
            crate::RegisterBuffers::default(),
        ) {
            Ok(f) => f,
            Err((e, _)) => {
                ACTIVE_CONCURRENT_REG.store(prev_reg, Ordering::Release);
                proc_rt.shutdown();
                return (None, Vec::new(), Default::default(), Some(map_frame_error(e)));
            }
        };
        CompactVmProc::Hot(Box::new(VmProcessState::new(
            root_frame,
            Arc::clone(&shared),
            true,
            None,
        )))
    };
    if let Err(e) = handle.spawn_stateful(root_proc, compact_vm_proc_step) {
        ACTIVE_CONCURRENT_REG.store(prev_reg, Ordering::Release);
        proc_rt.shutdown();
        return (
            None,
            Vec::new(),
            Default::default(),
            Some(crate::eval::Error::InvalidValue(format!("spawn root failed: {e:?}"))),
        );
    }

    let final_res = {
        let mut guard = shared
            .root_signal
            .done
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(res) = guard.take() {
                break res;
            }
            if let Some(ctrl_err) = control() {
                break Err(ctrl_err);
            }
            let (next_g, _) = shared
                .root_signal
                .cv
                .wait_timeout(guard, Duration::from_millis(2))
                .unwrap_or_else(|e| e.into_inner());
            guard = next_g;
        }
    };

    proc_rt.shutdown();
    ACTIVE_CONCURRENT_REG.store(prev_reg, Ordering::Release);
    LAST_C1M_FALLBACK_SPAWNS.store(
        shared.fallback_spawns.load(Ordering::Relaxed),
        Ordering::Release,
    );

    let output = std::mem::take(
        &mut *shared
            .output
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
    );
    let total_fuel = shared.total_fuel.load(Ordering::Relaxed);
    let stats = crate::eval::Stats {
        fuel_used: total_fuel,
        steps: total_fuel,
        max_depth: shared.max_depth.load(Ordering::Relaxed),
        peak_memory_bytes: shared.peak_memory_bytes.load(Ordering::Relaxed),
        backend: "cranelift-jit",
        jit_frames: "c1m-proc",
        ..Default::default()
    };

    match final_res {
        Ok(val) => (val, output, stats, None),
        Err(err) => (None, output, stats, Some(err)),
    }
}
