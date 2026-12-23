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

use crate::owned_async::{
    self, AwaitTicket, DirectArgs, DirectSendHost, Executable, Frame, Options as FrameOptions,
    Poll, ProcFastOp, ProcInlineOutcome, ProcPolymorphicKind, ProcWordsOutcome,
};
use crate::Fault;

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
        shape: Arc<ValueShape>,
    },
    SendAfter {
        tag32: u32,
        fixed_words: Option<usize>,
        shape: Arc<ValueShape>,
    },
    RecvTryPeek {
        tag32: u32,
        fixed_words: Option<usize>,
        shape: Arc<ValueShape>,
    },
    RecvTake {
        tag32: u32,
        fixed_words: Option<usize>,
        shape: Arc<ValueShape>,
    },
    GsCall {
        req_tag32: u32,
        req_fixed_words: Option<usize>,
        req_shape: Arc<ValueShape>,
        reply_tag32: u32,
        reply_fixed_words: Option<usize>,
        reply_can_fast_24: bool,
        reply_shape: Arc<ValueShape>,
    },
    GsCast {
        tag32: u32,
        fixed_words: Option<usize>,
        shape: Arc<ValueShape>,
    },
    GsStageReply {
        tag32: u32,
        fixed_words: Option<usize>,
        shape: Arc<ValueShape>,
    },
    GsReplyTo {
        tag32: u32,
        fixed_words: Option<usize>,
        shape: Arc<ValueShape>,
    },
    GsTakeCall {
        tag32: u32,
        fixed_words: Option<usize>,
        req_shape: Arc<ValueShape>,
    },
    GsTakeCast {
        tag32: u32,
        fixed_words: Option<usize>,
        cast_shape: Arc<ValueShape>,
    },
    GsTakeInfoTerm,
    GsTakeInfoTyped {
        tag32: u32,
        fixed_words: Option<usize>,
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

pub struct PreparedProcProgram {
    main_exec: Arc<Executable>,
    spawn_exec: Option<Arc<Executable>>,
    result_shape: Option<ValueShape>,
    op_meta: Arc<HashMap<String, ProcOpMeta>>,
    fast_ops: Arc<FastOpTable>,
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

        let mut op_meta = HashMap::new();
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
                    op_meta.insert(
                        f.name.clone(),
                        ProcOpMeta::Send {
                            tag32: shape_tag32(&shape),
                            fixed_words: fixed_word_len(&shape),
                            shape: Arc::new(shape),
                        },
                    );
                }
            } else if let Some(_hex) = f.name.strip_prefix(pl::SEND_AFTER_SPEC_PREFIX) {
                if f.params.len() == 3 {
                    let shape = ValueShape::parse_with_defs(&f.params[2].ty, &ast.types)
                        .map_err(|e| e.0)?;
                    op_meta.insert(
                        f.name.clone(),
                        ProcOpMeta::SendAfter {
                            tag32: shape_tag32(&shape),
                            fixed_words: fixed_word_len(&shape),
                            shape: Arc::new(shape),
                        },
                    );
                }
            } else if let Some(_hex) = f.name.strip_prefix(pl::RECV_TRY_PEEK_SPEC_PREFIX) {
                if let Some(out) = &f.output {
                    if let Some(inner_ty) = out.arguments.first() {
                        let shape = ValueShape::parse_with_defs(inner_ty, &ast.types)
                            .map_err(|e| e.0)?;
                        op_meta.insert(
                            f.name.clone(),
                            ProcOpMeta::RecvTryPeek {
                                tag32: shape_tag32(&shape),
                                fixed_words: fixed_word_len(&shape),
                                shape: Arc::new(shape),
                            },
                        );
                    }
                }
            } else if let Some(_hex) = f.name.strip_prefix(pl::RECV_TAKE_SPEC_PREFIX) {
                if let Some(out) = &f.output {
                    let shape =
                        ValueShape::parse_with_defs(out, &ast.types).map_err(|e| e.0)?;
                    op_meta.insert(
                        f.name.clone(),
                        ProcOpMeta::RecvTake {
                            tag32: shape_tag32(&shape),
                            fixed_words: fixed_word_len(&shape),
                            shape: Arc::new(shape),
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
                            let reply_fixed_words = fixed_word_len(&reply_shape);
                            let reply_can_fast_24 =
                                reply_fixed_words.is_some_and(|n| n <= 3);
                            op_meta.insert(
                                f.name.clone(),
                                ProcOpMeta::GsCall {
                                    req_tag32: shape_tag32(&req_shape),
                                    req_fixed_words,
                                    req_shape: Arc::new(req_shape),
                                    reply_tag32: shape_tag32(&reply_shape),
                                    reply_fixed_words,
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
                    op_meta.insert(
                        f.name.clone(),
                        ProcOpMeta::GsCast {
                            tag32: shape_tag32(&shape),
                            fixed_words: fixed_word_len(&shape),
                            shape: Arc::new(shape),
                        },
                    );
                }
            } else if let Some(_hex) = f.name.strip_prefix(pl::GS_STAGE_REPLY_SPEC_PREFIX) {
                if f.params.len() == 1 {
                    let shape = ValueShape::parse_with_defs(&f.params[0].ty, &ast.types)
                        .map_err(|e| e.0)?;
                    op_meta.insert(
                        f.name.clone(),
                        ProcOpMeta::GsStageReply {
                            tag32: shape_tag32(&shape),
                            fixed_words: fixed_word_len(&shape),
                            shape: Arc::new(shape),
                        },
                    );
                }
            } else if let Some(_hex) = f.name.strip_prefix(pl::GS_REPLY_TO_SPEC_PREFIX) {
                if f.params.len() == 3 {
                    let shape = ValueShape::parse_with_defs(&f.params[2].ty, &ast.types)
                        .map_err(|e| e.0)?;
                    op_meta.insert(
                        f.name.clone(),
                        ProcOpMeta::GsReplyTo {
                            tag32: shape_tag32(&shape),
                            fixed_words: fixed_word_len(&shape),
                            shape: Arc::new(shape),
                        },
                    );
                }
            } else if f.name.starts_with(pl::GS_TAKE_CALL_SPEC_PREFIX) {
                if let Some(out) = &f.output {
                    if let Some(req_ty) = out.arguments.first() {
                        let req_shape = ValueShape::parse_with_defs(req_ty, &ast.types)
                            .map_err(|e| e.0)?;
                        op_meta.insert(
                            f.name.clone(),
                            ProcOpMeta::GsTakeCall {
                                tag32: shape_tag32(&req_shape),
                                fixed_words: fixed_word_len(&req_shape),
                                req_shape: Arc::new(req_shape),
                            },
                        );
                    }
                }
            } else if f.name.starts_with(pl::GS_TAKE_CAST_SPEC_PREFIX) {
                if let Some(out) = &f.output {
                    let cast_shape =
                        ValueShape::parse_with_defs(out, &ast.types).map_err(|e| e.0)?;
                    op_meta.insert(
                        f.name.clone(),
                        ProcOpMeta::GsTakeCast {
                            tag32: shape_tag32(&cast_shape),
                            fixed_words: fixed_word_len(&cast_shape),
                            cast_shape: Arc::new(cast_shape),
                        },
                    );
                }
            } else if f.name.starts_with(pl::GS_TAKE_INFO_TERM_SPEC_PREFIX) {
                op_meta.insert(f.name.clone(), ProcOpMeta::GsTakeInfoTerm);
            } else if let Some(hex) = f.name.strip_prefix(pl::GS_TAKE_INFO_TYPED_SPEC_PREFIX) {
                if let Some(out) = &f.output {
                    let _ = hex;
                    let info_shape =
                        ValueShape::parse_with_defs(out, &ast.types).map_err(|e| e.0)?;
                    op_meta.insert(
                        f.name.clone(),
                        ProcOpMeta::GsTakeInfoTyped {
                            tag32: shape_tag32(&info_shape),
                            fixed_words: fixed_word_len(&info_shape),
                            info_shape: Arc::new(info_shape),
                        },
                    );
                }
            }
        }

        let fast_ops = Arc::new(FastOpTable::from_op_meta(&op_meta));
        Ok(Self {
            main_exec,
            spawn_exec,
            result_shape,
            op_meta: Arc::new(op_meta),
            fast_ops,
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
    (raw & 0x7FFF_FFFF).max(1)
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

fn try_pack_40(val: &Value, shape: &ValueShape) -> Option<InlineWords40> {
    let n = fixed_word_len(shape)?;
    if n > 5 {
        return None;
    }
    let mut buf = [0u64; 5];
    write_words(val, shape, &mut buf[..n])?;
    Some(InlineWords40(buf))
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
    let fast_tag = (base_tag32 & 0x7FFF_FFFF).max(1);
    if let Some(w40) = try_pack_40(&val, shape) {
        Envelope::with_custom_tag(kind, 0, fast_tag, sender, reply_token, w40)
    } else {
        let managed_tag = fast_tag | 0x8000_0000;
        Envelope::with_custom_tag(kind, 0, managed_tag, sender, reply_token, val)
    }
}

fn decode_typed_envelope_peek(
    env: &Envelope,
    base_tag32: u32,
    shape: &ValueShape,
) -> Option<Value> {
    let fast_tag = (base_tag32 & 0x7FFF_FFFF).max(1);
    let managed_tag = fast_tag | 0x8000_0000;
    if env.type_tag_id == fast_tag {
        let w = env.peek_with_tag::<InlineWords40>(fast_tag)?;
        Some(read_words(&w.0, shape)?.0)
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
    let fast_tag = (base_tag32 & 0x7FFF_FFFF).max(1);
    let managed_tag = fast_tag | 0x8000_0000;
    if env.type_tag_id == fast_tag {
        let w = env.try_take_with_tag::<InlineWords40>(fast_tag).ok()?;
        Some(read_words(&w.0, shape)?.0)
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
        ExitReason::Atom(_) => Value::Variant {
            tag: 5,
            payload: Some(Box::new(Value::Atom(AtomId::from("custom")))),
        },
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

/// Convert an arbitrary `UserInfo` envelope into `gen_server::InfoPayload`:
/// `0=Atom(atom), 1=Int(i64), 2=UInt(u64), 3=Bool(bool), 4=Text(String), 5=Bytes(Binary), 6=PidVal(Pid), 7=Raw(Binary)`.
fn decode_info_payload_enum(env: Envelope) -> Value {
    let tag_id = env.type_tag_id;
    if (tag_id & 0x8000_0000) != 0 {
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
    spawn_exec: Option<Arc<Executable>>,
    op_meta: Arc<HashMap<String, ProcOpMeta>>,
    fast_ops: Arc<FastOpTable>,
    concurrent: Box<crate::concurrent::Registry>,
    frame_opts: FrameOptions,
    start_instant: Instant,
    output: Mutex<Vec<u8>>,
    total_fuel: AtomicU64,
    peak_memory_bytes: AtomicUsize,
    max_depth: AtomicUsize,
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
    GsEvent {
        ticket: AwaitTicket,
        timeout_ms: u64,
    },
    GsCall {
        ticket: AwaitTicket,
        reply_token: u64,
        reply_tag32: u32,
        reply_fixed_words: Option<usize>,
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
    Value(u32, Arc<ValueShape>, Value),
}

struct VmProcessState {
    frame: Frame,
    shared: Arc<EngineShared>,
    is_root: bool,
    fuel_accounted: u64,
    active_mark_ref: Option<u64>,
    recv_deadline: Option<Instant>,
    pending: PendingWait,
    pending_self_exit: Option<ExitReason>,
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
        self.shared
            .record_final_stats(&mut self.frame, &mut self.fuel_accounted);
        self.frame.park_idle();
        if let Some(bufs) = self.frame.take_spare_buffers() {
            bufs.recycle();
        }
        if let Some(ack) = self.gs_init_ack.take() {
            ack.resolve(Err(ExitReason::Killed));
        }
        if self.is_root {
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

    fn proc_op_words_inline(
        &self,
        fast_op: ProcFastOp,
        callee: &str,
        arg_words: &[u64],
        ret_words: &mut [u64],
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
                        fixed_words: Some(nw),
                        ..
                    } if *nw <= 5 && arg_words.len() == 1 + *nw => {
                        let mut w40 = InlineWords40([0u64; 5]);
                        w40.0[..*nw].copy_from_slice(&arg_words[1..1 + *nw]);
                        let fast_tag = (*tag32 & 0x7FFF_FFFF).max(1);
                        let env = Envelope::with_custom_tag(
                            EnvelopeKind::UserInfo,
                            0,
                            fast_tag,
                            self.self_pid.raw(),
                            0,
                            w40,
                        );
                        turn.ctx.send_envelope(Pid::from_raw(arg_words[0]), env);
                        let force_safepoint =
                            turn.ctx.reds_left() <= 0 || turn.ctx.is_force_exiting();
                        Ok(ProcWordsOutcome::Ready { force_safepoint })
                    }
                    ProcOpMeta::SendAfter {
                        tag32,
                        fixed_words: Some(nw),
                        ..
                    } if *nw <= 5 && arg_words.len() == 2 + *nw && ret_words.len() == 1 => {
                        let mut w40 = InlineWords40([0u64; 5]);
                        w40.0[..*nw].copy_from_slice(&arg_words[2..2 + *nw]);
                        let fast_tag = (*tag32 & 0x7FFF_FFFF).max(1);
                        let env = Envelope::with_custom_tag(
                            EnvelopeKind::UserInfo,
                            0,
                            fast_tag,
                            self.self_pid.raw(),
                            0,
                            w40,
                        );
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
                        fixed_words: Some(nw),
                        ..
                    } if *nw <= 5 && ret_words.len() == 1 + *nw => {
                        let fast_tag = (*tag32 & 0x7FFF_FFFF).max(1);
                        match turn.ctx.cursor_peek() {
                            Some(env) if env.kind == (EnvelopeKind::UserInfo as u8) => {
                                if env.type_tag_id == fast_tag {
                                    if let Some(w) = env.peek_with_tag::<InlineWords40>(fast_tag) {
                                        ret_words[0] = 1;
                                        ret_words[1..1 + *nw].copy_from_slice(&w.0[..*nw]);
                                        return Ok(ProcWordsOutcome::Ready {
                                            force_safepoint: false,
                                        });
                                    }
                                }
                                ret_words.fill(0);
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
                                Ok(ProcWordsOutcome::UseValuePath)
                            }
                            _ => {
                                ret_words.fill(0);
                                Ok(ProcWordsOutcome::Ready {
                                    force_safepoint: false,
                                })
                            }
                        }
                    }
                    ProcOpMeta::RecvTake {
                        tag32,
                        fixed_words: Some(nw),
                        ..
                    } if *nw <= 5 && ret_words.len() == *nw => {
                        let is_signal = turn
                            .ctx
                            .cursor_peek()
                            .is_some_and(|env| env.kind != (EnvelopeKind::UserInfo as u8));
                        if is_signal {
                            return Ok(ProcWordsOutcome::UseValuePath);
                        }
                        *turn.recv_deadline = None;
                        let clear_mark = turn.active_mark_ref.take();
                        let env = turn.ctx.cursor_take(clear_mark).ok_or_else(|| {
                            Fault::InvalidValue("missing cursor envelope in recv_take".into())
                        })?;
                        let fast_tag = (*tag32 & 0x7FFF_FFFF).max(1);
                        let w = env
                            .try_take_with_tag::<InlineWords40>(fast_tag)
                            .map_err(|_| {
                                Fault::InvalidValue("recv_take payload tag mismatch".into())
                            })?;
                        ret_words[..*nw].copy_from_slice(&w.0[..*nw]);
                        Ok(ProcWordsOutcome::Ready {
                            force_safepoint: false,
                        })
                    }
                    ProcOpMeta::GsCall {
                        req_tag32,
                        req_fixed_words: Some(req_nw),
                        reply_tag32,
                        reply_fixed_words: Some(rep_nw),
                        reply_can_fast_24: true,
                        ..
                    } if *req_nw <= 5
                        && *rep_nw <= 3
                        && arg_words.len() == 2 + *req_nw
                        && ret_words.len() == 1 + (*rep_nw).max(2) =>
                    {
                        let server = Pid::from_raw(arg_words[0]);
                        let timeout_ms = arg_words[1 + *req_nw];
                        let mut w40 = InlineWords40([0u64; 5]);
                        w40.0[..*req_nw].copy_from_slice(&arg_words[1..1 + *req_nw]);
                        let req_fast_tag = (*req_tag32 & 0x7FFF_FFFF).max(1);
                        let env = Envelope::with_custom_tag(
                            EnvelopeKind::GenCall,
                            0,
                            req_fast_tag,
                            self.self_pid.raw(),
                            0,
                            w40,
                        );
                        match turn
                            .ctx
                            .call_gen_server_fast::<InlineReply24>(server, env, timeout_ms)
                        {
                            Ok(Ok(w24)) => {
                                ret_words.fill(0);
                                ret_words[1..1 + *rep_nw].copy_from_slice(&w24.0[..*rep_nw]);
                                let force_safepoint =
                                    turn.ctx.reds_left() <= 0 || turn.ctx.is_force_exiting();
                                Ok(ProcWordsOutcome::Ready { force_safepoint })
                            }
                            Ok(Err(reply_token)) => {
                                if timeout_ms == 0 {
                                    let rep_fast_tag = (*reply_tag32 & 0x7FFF_FFFF).max(1);
                                    match turn
                                        .ctx
                                        .poll_gen_call_with_tag::<InlineReply24, InlineReply24>(
                                            reply_token,
                                            rep_fast_tag,
                                            Timeout::Ms(0),
                                            true,
                                            |w24| w24,
                                        ) {
                                        CallPoll::Ready(w24) => {
                                            ret_words.fill(0);
                                            ret_words[1..1 + *rep_nw]
                                                .copy_from_slice(&w24.0[..*rep_nw]);
                                            return Ok(ProcWordsOutcome::Ready {
                                                force_safepoint: false,
                                            });
                                        }
                                        _ => {
                                            ret_words.fill(0);
                                            ret_words[0] = 1;
                                            return Ok(ProcWordsOutcome::Ready {
                                                force_safepoint: false,
                                            });
                                        }
                                    }
                                }
                                let Some(ticket) = ticket_fn() else {
                                    return Err(Fault::InvalidValue(
                                        "await ticket exhausted".into(),
                                    ));
                                };
                                *turn.pending = PendingWait::GsCall {
                                    ticket,
                                    reply_token,
                                    reply_tag32: *reply_tag32,
                                    reply_fixed_words: Some(*rep_nw),
                                    reply_can_fast_24: true,
                                    reply_shape: None,
                                    timeout_ms,
                                };
                                Ok(ProcWordsOutcome::Parked { ticket })
                            }
                            Err(()) => Ok(ProcWordsOutcome::UseValuePath),
                        }
                    }
                    ProcOpMeta::GsCast {
                        tag32,
                        fixed_words: Some(nw),
                        ..
                    } if *nw <= 5 && arg_words.len() == 1 + *nw => {
                        let mut w40 = InlineWords40([0u64; 5]);
                        w40.0[..*nw].copy_from_slice(&arg_words[1..1 + *nw]);
                        let fast_tag = (*tag32 & 0x7FFF_FFFF).max(1);
                        let env = Envelope::with_custom_tag(
                            EnvelopeKind::GenCast,
                            0,
                            fast_tag,
                            self.self_pid.raw(),
                            0,
                            w40,
                        );
                        turn.ctx.send_envelope(Pid::from_raw(arg_words[0]), env);
                        let force_safepoint =
                            turn.ctx.reds_left() <= 0 || turn.ctx.is_force_exiting();
                        Ok(ProcWordsOutcome::Ready { force_safepoint })
                    }
                    ProcOpMeta::GsStageReply {
                        tag32,
                        fixed_words: Some(nw),
                        ..
                    } if *nw <= 3 && arg_words.len() == *nw => {
                        let mut w24 = InlineReply24([0u64; 3]);
                        w24.0[..*nw].copy_from_slice(&arg_words[..*nw]);
                        *turn.staged_gs_reply = StagedGsReply::Fast24(*tag32, w24);
                        Ok(ProcWordsOutcome::Ready {
                            force_safepoint: false,
                        })
                    }
                    ProcOpMeta::GsReplyTo {
                        tag32,
                        fixed_words: Some(nw),
                        ..
                    } if *nw <= 3 && arg_words.len() == 2 + *nw && ret_words.len() == 1 => {
                        let caller = Pid::from_raw(arg_words[0]);
                        let token = arg_words[1];
                        let mut w24 = InlineReply24([0u64; 3]);
                        w24.0[..*nw].copy_from_slice(&arg_words[2..2 + *nw]);
                        let fast_tag = (*tag32 & 0x7FFF_FFFF).max(1);
                        let w24_copy = w24;
                        let ok = turn.ctx.reply_to_fast_or_env(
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
                        ret_words[0] = u64::from(ok);
                        Ok(ProcWordsOutcome::Ready {
                            force_safepoint: false,
                        })
                    }
                    ProcOpMeta::GsTakeCall {
                        tag32,
                        fixed_words: Some(nw),
                        ..
                    } if *nw <= 5 && ret_words.len() == *nw + 2 => {
                        let env = turn.ctx.cursor_take(None).ok_or_else(|| {
                            Fault::InvalidValue("missing front GenCall envelope".into())
                        })?;
                        let caller = Pid::from_raw(env.sender_or_mref);
                        let reply_token = env.reply_token;
                        *turn.current_gs_from = Some((caller, reply_token));
                        let fast_tag = (*tag32 & 0x7FFF_FFFF).max(1);
                        let w = env
                            .try_take_with_tag::<InlineWords40>(fast_tag)
                            .map_err(|_| {
                                Fault::InvalidValue("GenCall payload tag mismatch".into())
                            })?;
                        ret_words[..*nw].copy_from_slice(&w.0[..*nw]);
                        ret_words[*nw] = caller.raw();
                        ret_words[*nw + 1] = reply_token;
                        Ok(ProcWordsOutcome::Ready {
                            force_safepoint: false,
                        })
                    }
                    ProcOpMeta::GsTakeCast {
                        tag32,
                        fixed_words: Some(nw),
                        ..
                    } if *nw <= 5 && ret_words.len() == *nw => {
                        let env = turn.ctx.cursor_take(None).ok_or_else(|| {
                            Fault::InvalidValue("missing front GenCast envelope".into())
                        })?;
                        let fast_tag = (*tag32 & 0x7FFF_FFFF).max(1);
                        let w = env
                            .try_take_with_tag::<InlineWords40>(fast_tag)
                            .map_err(|_| {
                                Fault::InvalidValue("GenCast payload tag mismatch".into())
                            })?;
                        ret_words[..*nw].copy_from_slice(&w.0[..*nw]);
                        Ok(ProcWordsOutcome::Ready {
                            force_safepoint: false,
                        })
                    }
                    ProcOpMeta::GsTakeInfoTyped {
                        tag32,
                        fixed_words: Some(nw),
                        ..
                    } if *nw <= 5 && ret_words.len() == *nw => {
                        let env = turn.ctx.cursor_take(None).ok_or_else(|| {
                            Fault::InvalidValue("missing front typed Info envelope".into())
                        })?;
                        let fast_tag = (*tag32 & 0x7FFF_FFFF).max(1);
                        let w = env
                            .try_take_with_tag::<InlineWords40>(fast_tag)
                            .map_err(|_| {
                                Fault::InvalidValue("typed Info payload tag mismatch".into())
                            })?;
                        ret_words[..*nw].copy_from_slice(&w.0[..*nw]);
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
            ProcFastOp::GsCommitReply => {
                let mut turn = self.turn.borrow_mut();
                let staged = std::mem::replace(turn.staged_gs_reply, StagedGsReply::None);
                if let Some((caller, token)) = turn.current_gs_from.take() {
                    match staged {
                        StagedGsReply::Fast24(tag32, w24) => {
                            let fast_tag = (tag32 & 0x7FFF_FFFF).max(1);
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

    fn proc_op_inline(
        &self,
        callee: &str,
        args: &mut [Value],
        result_shape: Option<&ValueShape>,
        ticket_fn: &mut dyn FnMut() -> Option<AwaitTicket>,
    ) -> Result<ProcInlineOutcome, Fault> {
        // 1. Specialized polymorphic C1M operations (`<PREFIX>__<16-hex-digest>`)
        if callee.len() > 20
            && callee.as_bytes()[callee.len() - 17] == b'_'
            && callee.as_bytes()[callee.len() - 18] == b'_'
        {
            if let Some(meta) = self.shared.op_meta.get(callee) {
                let mut turn = self.turn.borrow_mut();
                match meta {
                    ProcOpMeta::Send { tag32, shape, .. } => {
                        let target = decode_pid(&args[0]).unwrap_or(Pid::INVALID);
                        let msg = std::mem::replace(&mut args[1], Value::None);
                        let env = make_typed_envelope(
                            EnvelopeKind::UserInfo,
                            self.self_pid.raw(),
                            0,
                            *tag32,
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
                        reply_can_fast_24,
                        reply_shape,
                        ..
                    } => {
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
                        let Some(reply_token) = turn.ctx.start_gen_call_envelope(server, env)
                        else {
                            let noproc = Value::Variant {
                                tag: 1, // CallError::Exit("noproc")
                                payload: Some(Box::new(Value::Text("noproc".into()))),
                            };
                            return Ok(ProcInlineOutcome::Ready(Some(Value::Err(Box::new(
                                noproc,
                            )))));
                        };
                        let timeout = if timeout_ms == TIMEOUT_INFINITY {
                            Timeout::Infinity
                        } else {
                            Timeout::Ms(timeout_ms)
                        };
                        let fast_tag = (*reply_tag32 & 0x7FFF_FFFF).max(1);
                        let poll = if *reply_can_fast_24 {
                            let shape_clone = Arc::clone(reply_shape);
                            turn.ctx.poll_gen_call_with_tag::<InlineReply24, Value>(
                                reply_token,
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
                            let managed_tag = fast_tag | 0x8000_0000;
                            turn.ctx.poll_gen_call_with_tag::<InlineReply24, Value>(
                                reply_token,
                                managed_tag,
                                timeout,
                                false,
                                |_| unreachable!(),
                            )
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
                            CallPoll::Park(park_ms) => {
                                let Some(ticket) = ticket_fn() else {
                                    return Err(Fault::InvalidValue(
                                        "await ticket exhausted".into(),
                                    ));
                                };
                                *turn.pending = PendingWait::GsCall {
                                    ticket,
                                    reply_token,
                                    reply_tag32: *reply_tag32,
                                    reply_fixed_words: *reply_fixed_words,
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
                    ProcOpMeta::GsTakeInfoTerm => {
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
                            let fast_tag = (tag32 & 0x7FFF_FFFF).max(1);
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
            fuel_accounted: 0,
            active_mark_ref: None,
            recv_deadline: None,
            pending: PendingWait::None,
            pending_self_exit: None,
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
                reply_tag32,
                reply_fixed_words,
                reply_can_fast_24,
                reply_shape,
                timeout_ms,
            } => {
                if let Some(park_ms) = self.try_complete_gs_call(
                    ctx,
                    ticket,
                    reply_token,
                    reply_tag32,
                    reply_fixed_words,
                    reply_can_fast_24,
                    reply_shape.as_deref(),
                    timeout_ms,
                ) {
                    self.pending = PendingWait::GsCall {
                        ticket,
                        reply_token,
                        reply_tag32,
                        reply_fixed_words,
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
        let fast_tag = (reply_tag32 & 0x7FFF_FFFF).max(1);
        if can_fast_24 {
            if let Some(rep_nw) = reply_fixed_words.filter(|&n| n <= 3) {
                let total_ret_len = 1 + rep_nw.max(2);
                match ctx.poll_gen_call_with_tag::<InlineReply24, InlineReply24>(
                    reply_token,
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
                    CallPoll::Park(ms) => return Some(ms),
                }
            }
        }

        let managed_tag = fast_tag | 0x8000_0000;
        let poll = ctx.poll_gen_call_with_tag::<InlineReply24, Value>(
            reply_token,
            managed_tag,
            timeout,
            false,
            |_| unreachable!(),
        );
        match poll {
            CallPoll::Ready(resp_val) => {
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

#[allow(clippy::too_many_arguments)]
fn spawn_child_vm_shared(
    shared: &Arc<EngineShared>,
    parent: Pid,
    closure_val: Value,
    link: bool,
    monitor: bool,
    gs_ack: Option<Arc<GsInitAck>>,
) -> Result<(Pid, Option<MonitorRef>), ExitReason> {
    let Some(spawn_exec) = &shared.spawn_exec else {
        return Err(ExitReason::Noproc);
    };
    let child_frame = Frame::with_executable_owned_reusing(
        Arc::clone(&shared.code),
        Arc::clone(spawn_exec),
        vec![closure_val],
        shared.frame_opts.clone(),
        crate::RegisterBuffers::default(),
    )
    .map_err(|(e, _)| ExitReason::Custom(Arc::from(format!("{e:?}"))))?;
    let is_gs = gs_ack.is_some();
    let child_state = VmProcessState::new(child_frame, Arc::clone(shared), false, gs_ack);

    if is_gs {
        shared
            .handle
            .spawn_gs_stateful(Some(parent), link, monitor, child_state, |st, c| st.step(c))
            .map_err(|_| ExitReason::Noproc)
    } else if link {
        shared
            .handle
            .spawn_link(parent, child_state, |st, c| st.step(c))
            .map(|p| (p, None))
            .map_err(|_| ExitReason::Noproc)
    } else if monitor {
        shared
            .handle
            .spawn_monitor(parent, child_state, |st, c| st.step(c))
            .map(|(p, m)| (p, Some(m)))
            .map_err(|_| ExitReason::Noproc)
    } else {
        shared
            .handle
            .spawn_stateful(child_state, |st, c| st.step(c))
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
    let fast_tag = (base_tag32 & 0x7FFF_FFFF).max(1);
    if let Some(w24) = try_pack_24(&resp, shape) {
        let w24_copy = w24;
        ctx.reply_to_fast_or_env(caller, reply_token, Some(w24), move || {
            Envelope::with_custom_tag(EnvelopeKind::GenReply, 0, fast_tag, 0, reply_token, w24_copy)
        })
    } else {
        let managed_tag = fast_tag | 0x8000_0000;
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

    let mut proc_rt = ProcRuntime::start(ProcConfig {
        workers: workers.max(1),
        max_processes: max_processes.max(64),
        max_biz_timers: max_processes.max(65_536),
        save_queue_warn_threshold: 4_096,
    });
    let handle = proc_rt.handle();

    let shared = Arc::new(EngineShared {
        handle: handle.clone(),
        code: Arc::clone(&prepared.image),
        spawn_exec: prepared.spawn_exec.clone(),
        op_meta: Arc::clone(&prepared.op_meta),
        fast_ops: Arc::clone(&prepared.fast_ops),
        concurrent: Box::new(crate::concurrent::Registry::default()),
        frame_opts: frame_opts.clone(),
        start_instant: Instant::now(),
        output: Mutex::new(Vec::new()),
        total_fuel: AtomicU64::new(0),
        peak_memory_bytes: AtomicUsize::new(0),
        max_depth: AtomicUsize::new(1),
        root_signal: Arc::new(RootSignal::new()),
    });

    let prev_reg = ACTIVE_CONCURRENT_REG.swap(
        (&*shared.concurrent as *const crate::concurrent::Registry).cast_mut(),
        Ordering::AcqRel,
    );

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

    let root_state = VmProcessState::new(root_frame, Arc::clone(&shared), true, None);
    if let Err(e) = handle.spawn_stateful(root_state, |st, ctx| st.step(ctx)) {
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
