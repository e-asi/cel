//! JIT bridges for the shared, bounded standard value primitives.
use std::mem::size_of;
use std::sync::OnceLock;

use celc_mir::nested::{value_intrinsic_signature, Signature};
use celc_mir::sum_layout::{Value, ValueShape};
use celc_parser::value_builtins::{ValueBuiltin, NAMES};

use super::{
    decode_entry_value, encode_entry_value, jit_safepoint, map::JitMap, text, JitContext,
    FAULT_CODEC, FAULT_INVALID_VALUE, FAULT_MEMORY,
};
use crate::eval::{value_call_budget};

const OPS: [ValueBuiltin; 19] = [
    ValueBuiltin::TextEncodeUtf8,
    ValueBuiltin::TextDecodeUtf8,
    ValueBuiltin::BinaryHexEncode,
    ValueBuiltin::BinaryHexDecode,
    ValueBuiltin::JsonParse,
    ValueBuiltin::BinaryBase64Encode,
    ValueBuiltin::BinaryBase64Decode,
    ValueBuiltin::BinaryBase64UrlEncode,
    ValueBuiltin::BinaryBase64UrlDecode,
    ValueBuiltin::TextTrim,
    ValueBuiltin::TextLowerAscii,
    ValueBuiltin::TextUpperAscii,
    ValueBuiltin::HttpEncodeChunked,
    ValueBuiltin::ZlibCompress,
    ValueBuiltin::ZlibUncompress,
    ValueBuiltin::ZlibGzip,
    ValueBuiltin::ZlibGunzip,
    ValueBuiltin::ZlibZip,
    ValueBuiltin::ZlibUnzip,
];

pub(super) enum Codec {
    Unary(u32),
    Value(ValueBuiltin),
    HostHeap(u32),
}

pub(super) fn operation(name: &str) -> Option<Codec> {
    let builtin = ValueBuiltin::from_name(name)?;
    Some(match OPS.iter().position(|&op| op == builtin) {
        Some(index) => Codec::Unary(index as u32),
        None => Codec::Value(builtin),
    })
}

pub(super) fn preflight(ctx: &mut JitContext, op: Option<ValueBuiltin>, bytes: usize, work: u64) -> Result<(), u8> {
    let (work, temporary) = value_call_budget(bytes, work).map_err(|_error| FAULT_MEMORY as u8)?;
    ctx.slice_fuel = ctx
        .slice_fuel
        .saturating_sub(i64::try_from(work).unwrap_or(i64::MAX));
    if ctx.slice_fuel <= 0 {
        let status = jit_safepoint(ctx);
        if status != 0 {
            return Err(status);
        }
    }
    let expanded = if op == Some(ValueBuiltin::TermDecodeTokens) {
        celc_mir::codecs::expanded_token_scratch(bytes)
    } else { 0 };
    let peak = ctx.heap_bytes.saturating_add(temporary).saturating_add(expanded);
    if peak > ctx.max_memory_bytes {
        return Err(FAULT_MEMORY as u8);
    }
    ctx.peak_heap_bytes = ctx.peak_heap_bytes.max(peak);
    Ok(())
}

pub(super) extern "C" fn jit_codec(ctx: *mut JitContext, id: u32, handle: u64) -> u8 {
    let ctx = unsafe { &mut *ctx };
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| jit_codec_inner(ctx, id, handle))) {
        Ok(status) => status,
        Err(_) => super::FAULT_TRAP as u8,
    }
}

fn jit_codec_inner(ctx: &mut JitContext, id: u32, handle: u64) -> u8 {
    let Some(&op) = OPS.get(id as usize) else {
        return FAULT_INVALID_VALUE as u8;
    };
    static SIGNATURES: OnceLock<[Signature; OPS.len()]> = OnceLock::new();
    let signatures = SIGNATURES.get_or_init(|| {
        OPS.map(|op| {
            value_intrinsic_signature(NAMES[op as usize]).expect("registered codec signature")
        })
    });
    let signature = &signatures[id as usize];
    let input_shape = &signature.parameters[0];
    let sizes = match input_shape {
        ValueShape::Binary => super::binary::binary_slice(ctx, handle as usize).map(|b| (b.len(), b.len())),
        ValueShape::Text | ValueShape::HeapText => {
            text::resolve_len_and_cap(ctx, handle)
        }
        _ => None,
    };
    let Some((len, capacity)) = sizes else {
        return FAULT_INVALID_VALUE as u8;
    };
    if let Err(status) = preflight(ctx, Some(op), size_of::<Value>() + capacity, 1 + len as u64) {
        return status;
    }

    if op == ValueBuiltin::JsonParse {
        let Some(s) = text::resolve_str(ctx, handle) else { return FAULT_INVALID_VALUE as u8; };
        let (tag, out_text) = match celc_mir::codecs::parse_canonical(s) {
            Ok(canonical) => (0u64, canonical),
            Err(err) => (1u64, err),
        };
        if !super::map::check_mem(ctx, out_text.capacity()) {
            return FAULT_MEMORY as u8;
        }
        let id = ctx.texts.len() as u64;
        ctx.texts.push(out_text);
        ctx.ret_slots[0] = tag;
        ctx.ret_slots[1] = id;
        return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
    }
    let result_shape = signature.result.as_ref().expect("codec result");
    let value = match input_shape {
        ValueShape::Binary => {
            let Some(b) = super::binary::binary_slice(ctx, handle as usize) else { return FAULT_INVALID_VALUE as u8; }; celc_mir::codecs::execute_binary_codec(op, b)
        }
        _ => { let Some(t) = text::resolve_str(ctx, handle) else { return FAULT_INVALID_VALUE as u8; }; celc_mir::codecs::execute_text_codec(op, t) }
    }
    .and_then(|value| {
        result_shape.validate_value(&value).map_err(|e| e.0)?;
        Ok(value)
    });
    let Ok(value) = value.map_err(|message| ctx.codec_error = Some(message)) else {
        return FAULT_CODEC as u8;
    };
    // Unary codec signatures return a buffer, Result<buffer, String>, or
    // Result<Json, String> where Json is a single text field.
    let (slot, payload) = match value {
        Value::Ok(value) => {
            ctx.ret_slots[0] = 0;
            (1, *value)
        }
        Value::Err(value) => {
            ctx.ret_slots[0] = 1;
            (1, *value)
        }
        value => (0, value),
    };
    let buffer = match payload {
        Value::Record(mut fields) if fields.len() == 1 => fields.pop().unwrap(),
        value => value,
    };
    ctx.ret_slots[slot] = match buffer {
        Value::Bytes(bytes) => {
            if !super::map::check_mem(ctx, bytes.capacity()) {
                return FAULT_MEMORY as u8;
            }
            let Some(id) = super::binary::push_view(ctx, super::binary::CowBinary::from_shared(&bytes)) else {
                return FAULT_MEMORY as u8;
            };
            id
        }
        Value::Text(text) => {
            if !super::map::check_mem(ctx, text.capacity()) {
                return FAULT_MEMORY as u8;
            }
            let id = ctx.texts.len();
            ctx.texts.push(text);
            id as u64
        }
        _ => return FAULT_INVALID_VALUE as u8,
    };
    jit_safepoint(ctx)
}

/// Bound reads and temporary allocation before materializing codec arguments.
/// Every child is counted even if handles repeat. Aggregate elements occupy
/// consecutive slots in the vector arena.
pub(super) fn measure(ctx: &JitContext, shape: &ValueShape, slots: &[u64]) -> Option<(usize, u64)> {
    let slot = slots.first().copied().unwrap_or(0); // Empty structs use zero slots.
    let mut bytes = size_of::<Value>();
    let mut work = 1u64;
    let mut add = |size: usize, cost: u64| {
        bytes = bytes.saturating_add(size);
        work = work.saturating_add(cost);
    };
    match shape {
        ValueShape::Binary => {
            let buffer = super::binary::binary_slice(ctx, slot as usize)?;
            add(buffer.len(), buffer.len() as u64);
        }
        ValueShape::Text | ValueShape::HeapText => {
            let (len, cap) = text::resolve_len_and_cap(ctx, slot)?;
            add(cap, len as u64);
        }
        ValueShape::Struct { .. } if super::is_heap_carrier(shape) => {
            let size = super::host_heap::cell_bytes(ctx, slot)?;
            add(size, size as u64);
        }
        ValueShape::Struct { fields, .. } => {
            let mut rest = slots;
            for (_, field) in fields {
                let width = match field {
                    ValueShape::Wide(_) => 2,
                    ValueShape::Struct { .. } | ValueShape::Result(_, _) | ValueShape::Option(_)
                        | ValueShape::Enum { .. } => super::ShapeLayout::of(field)?.slots.len(),
                    _ => 1,
                };
                let (child, next) = rest.split_at_checked(width)?;
                let (size, cost) = measure(ctx, field, child)?;
                add(size, cost);
                rest = next;
            }
        }
        ValueShape::Vector(elem) | ValueShape::Array(elem, _) | ValueShape::Slice(elem) => {
            let idx = slot as usize;
            let vector = ctx.vecs.get(idx)?;
            let vlen = ctx.vec_headers.get(idx).map_or(vector.len(), |h| h.len as usize);
            add(
                vector
                    .capacity
                    .saturating_sub(vlen)
                    .saturating_mul(size_of::<Value>()),
                0,
            );
            if crate::eval::fixed_scalar(elem) {
                add(vlen.saturating_mul(size_of::<Value>()), vlen as u64);
            } else {
                let words = unsafe { std::slice::from_raw_parts(vector.data.as_ptr(), vlen * vector.elem_slots) };
                for child in words.chunks_exact(vector.elem_slots) {
                    let (size, cost) = measure(ctx, elem, child)?;
                    add(size, cost);
                }
            }
        }
        ValueShape::Map(_) => {
            let (key, value) = shape.map_parts().ok()?;
            let entries = ctx.maps.get(slot as usize)?;
            let mut entry = |keys: &[u64], values: &[u64]| -> Option<()> {
                if *key == ValueShape::HeapText {
                    let text = super::map::resolve_map_key_str(ctx, *keys.first()?)?;
                    add(size_of::<Value>() + text.len(), 1 + text.len() as u64);
                } else {
                    let (size, cost) = measure(ctx, key, keys)?;
                    add(size, cost);
                }
                let (size, cost) = measure(ctx, value, values)?;
                add(size, cost);
                Some(())
            };
            match entries {
                JitMap::Scalar { entries, .. } => for (k, v) in entries.iter() {
                    entry(std::slice::from_ref(k), std::slice::from_ref(v))?;
                },
                JitMap::ScalarPersistent { entries, .. } => for (k, v) in entries.iter() {
                    entry(std::slice::from_ref(k), std::slice::from_ref(v))?;
                },
                JitMap::Multi { entries, .. } => for (k, v) in entries.iter() { entry(k, v)?; },
                JitMap::Host { entries, .. } => {
                    let (size, work) = crate::eval::entry_copy_cost(&Value::Map(entries.clone()), shape).ok()?;
                    add(size, work / 4);
                }
            }
        }
        ValueShape::Option(inner) => match slot {
            0 => {},
            1 => { let (size, cost) = measure(ctx, inner, slots.get(1..)?)?; add(size, cost); }
            _ => return None,
        },
        ValueShape::Enum { variants, .. } => {
            if let Some(payload) = &variants.get(slot as usize)?.1 {
                let (size, cost) = measure(ctx, payload, slots.get(1..)?)?;
                add(size, cost);
            }
        }
        ValueShape::Result(ok, err) => {
            let payload = match slot { 0 => ok, 1 => err, _ => return None };
            let (size, cost) = measure(ctx, payload, slots.get(1..)?)?;
            add(size, cost);
        }
        ValueShape::U64 | ValueShape::I64 | ValueShape::Narrow(_) | ValueShape::Wide(_)
            | ValueShape::Float(_) | ValueShape::Bool | ValueShape::Char => {}
        ValueShape::Atom => {
            let name = super::lookup_atom(slot)?;
            add(name.len(), name.len() as u64);
        }
    }
    Some((bytes, work))
}

/// Execute a registered value primitive from generated machine code.
pub(super) extern "C" fn jit_value_codec(raw: *mut JitContext, id: u32) -> u8 {
    let ctx = unsafe { &mut *raw };
    static SIGNATURES: OnceLock<Vec<Option<(ValueBuiltin, Signature)>>> = OnceLock::new();
    let signatures = SIGNATURES.get_or_init(|| {
        NAMES
            .iter()
            .map(|name| Some((ValueBuiltin::from_name(name)?, value_intrinsic_signature(name)?)))
            .collect()
    });
    let Some(Some((op, signature))) = signatures.get(id as usize) else {
        return FAULT_INVALID_VALUE as u8;
    };
    if signature.parameters.len() > ctx.arg_slots.len() {
        return FAULT_INVALID_VALUE as u8;
    }

    // Zero-copy fast path for fixed-width / single-codepoint readers: borrow the
    // CowBinary view directly and charge only the bytes actually read (<= 8 bytes)
    // instead of billing 44x the entire parent buffer and materializing a Vec<u8>.
    match *op {
        ValueBuiltin::BinaryPackU64 | ValueBuiltin::BinaryPackI64 => {
            let word = ctx.arg_slots[0];
            let bytes = if ctx.arg_slots[1] != 0 { word.to_le_bytes() } else { word.to_be_bytes() };
            let Some(handle) = super::binary::push_slice(ctx, &bytes) else {
                return FAULT_MEMORY as u8;
            };
            ctx.ret_slots[0] = handle;
            ctx.slice_fuel -= 1;
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::BinaryUnpackU64 => {
            let Some(bin) = super::binary::binary_slice(ctx, ctx.arg_slots[0] as usize) else { return FAULT_INVALID_VALUE as u8; };
            let Ok(word) = <[u8; 8]>::try_from(bin) else {
                ctx.codec_error = Some("unpack_u64 requires exactly eight bytes".into());
                return FAULT_CODEC as u8;
            };
            ctx.ret_slots[0] = if ctx.arg_slots[1] != 0 { u64::from_le_bytes(word) } else { u64::from_be_bytes(word) };
            ctx.slice_fuel -= 1;
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::BinaryReadI64 => {
            if let Err(status) = preflight(ctx, Some(*op), 8, 8) {
                return status;
            }
            let Some(bin) = super::binary::binary_slice(ctx, ctx.arg_slots[0] as usize) else {
                return FAULT_INVALID_VALUE as u8;
            };
            let offset = ctx.arg_slots[1];
            let bits = ctx.arg_slots[2];
            let little = ctx.arg_slots[3] != 0;
            let Some(val) = celc_mir::codecs::read_signed_bytes(bin, offset, bits, little) else {
                ctx.codec_error = Some("binary read_i64 out of bounds or invalid bit width".into());
                return FAULT_CODEC as u8;
            };
            ctx.ret_slots[0] = val as u64;
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::BinaryReadF64 => {
            if let Err(status) = preflight(ctx, Some(*op), 8, 8) {
                return status;
            }
            let Some(bin) = super::binary::binary_slice(ctx, ctx.arg_slots[0] as usize) else {
                return FAULT_INVALID_VALUE as u8;
            };
            let offset = ctx.arg_slots[1];
            let bits = ctx.arg_slots[2];
            let little = ctx.arg_slots[3] != 0;
            let rest = usize::try_from(offset).ok().and_then(|off| bin.get(off..));
            let val = match bits {
                32 => rest.and_then(|s| s.get(..4)).map(|s| {
                    let arr = [s[0], s[1], s[2], s[3]];
                    (if little { f32::from_le_bytes(arr) } else { f32::from_be_bytes(arr) }) as f64
                }),
                64 => rest.and_then(|s| s.get(..8)).map(|s| {
                    let arr = [s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]];
                    if little { f64::from_le_bytes(arr) } else { f64::from_be_bytes(arr) }
                }),
                _ => None,
            };
            let Some(val) = val else {
                ctx.codec_error = Some("binary read_f64 out of bounds or invalid bit width".into());
                return FAULT_CODEC as u8;
            };
            ctx.ret_slots[0] = val.to_bits();
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::BinaryReadUtf8Char => {
            if let Err(status) = preflight(ctx, Some(*op), 4, 4) {
                return status;
            }
            let Some(bin) = super::binary::binary_slice(ctx, ctx.arg_slots[0] as usize) else {
                return FAULT_INVALID_VALUE as u8;
            };
            let offset = ctx.arg_slots[1];
            let decoded = usize::try_from(offset)
                .ok()
                .and_then(|off| bin.get(off..))
                .and_then(|rest| {
                    let first = *rest.first()?;
                    let width = if first < 0x80 {
                        1
                    } else if first & 0xE0 == 0xC0 {
                        2
                    } else if first & 0xF0 == 0xE0 {
                        3
                    } else if first & 0xF8 == 0xF0 {
                        4
                    } else {
                        return None;
                    };
                    let slice = rest.get(..width)?;
                    let s = std::str::from_utf8(slice).ok()?;
                    let ch = s.chars().next()?;
                    if ch.len_utf8() != width {
                        return None;
                    }
                    Some((ch as u64, width as u64))
                });
            match decoded {
                Some((cp, width)) => {
                    ctx.ret_slots[0] = 1;
                    ctx.ret_slots[1] = cp;
                    ctx.ret_slots[2] = width;
                }
                None => {
                    ctx.ret_slots[0] = 0;
                    ctx.ret_slots[1] = 0;
                    ctx.ret_slots[2] = 0;
                }
            }
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::BinaryReadUtf16Char | ValueBuiltin::BinaryReadUtf32Char => {
            if let Err(status) = preflight(ctx, Some(*op), 4, 4) {
                return status;
            }
            let Some(bin) = super::binary::binary_slice(ctx, ctx.arg_slots[0] as usize) else {
                return FAULT_INVALID_VALUE as u8;
            };
            let offset = ctx.arg_slots[1];
            let little = ctx.arg_slots[2] != 0;
            let decoded = if *op == ValueBuiltin::BinaryReadUtf16Char {
                celc_mir::codecs::decode_utf16_char(bin, offset, little)
            } else {
                celc_mir::codecs::decode_utf32_char(bin, offset, little)
            };
            match decoded {
                Some((cp, width)) => {
                    ctx.ret_slots[0] = 1;
                    ctx.ret_slots[1] = cp;
                    ctx.ret_slots[2] = width;
                }
                None => {
                    ctx.ret_slots[0] = 0;
                    ctx.ret_slots[1] = 0;
                    ctx.ret_slots[2] = 0;
                }
            }
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::JsonStringify => {
            let Some(len) = text::resolve_str(ctx, ctx.arg_slots[0]).map(str::len) else {
                return FAULT_INVALID_VALUE as u8;
            };
            if len > celc_mir::codecs::max_codec_bytes() {
                ctx.codec_error = Some("JSON exceeds codec byte budget".into());
                return FAULT_CODEC as u8;
            }
            if let Err(status) = preflight(ctx, Some(*op), size_of::<Value>() + len, 1 + len as u64) {
                return status;
            }
            let Some(out) = text::resolve_str(ctx, ctx.arg_slots[0]).map(str::to_owned) else { return FAULT_INVALID_VALUE as u8; };
            if !super::map::check_mem(ctx, out.capacity()) {
                return FAULT_MEMORY as u8;
            }
            let id = ctx.texts.len() as u64;
            ctx.texts.push(out);
            ctx.ret_slots[0] = id;
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::JsonGet => {
            let (Some(raw_len), Some(key_len)) = (
                text::resolve_str(ctx, ctx.arg_slots[0]).map(str::len),
                text::resolve_str(ctx, ctx.arg_slots[1]).map(str::len),
            ) else {
                return FAULT_INVALID_VALUE as u8;
            };
            let max_b = celc_mir::codecs::max_codec_bytes();
            if raw_len > max_b || key_len > max_b {
                ctx.codec_error = Some("JSON exceeds codec byte budget".into());
                return FAULT_CODEC as u8;
            }
            let work = 1 + raw_len as u64 + key_len as u64;
            if let Err(status) = preflight(ctx, Some(*op), size_of::<Value>() + raw_len, work) {
                return status;
            }
            let Some(raw) = text::resolve_str(ctx, ctx.arg_slots[0]) else { return FAULT_INVALID_VALUE as u8; };
            let Some(key) = text::resolve_str(ctx, ctx.arg_slots[1]) else { return FAULT_INVALID_VALUE as u8; };
            let found = celc_mir::codecs::json_get_raw(raw, key).map(str::to_owned);
            match found {
                Some(slice) => {
                    if !super::map::check_mem(ctx, slice.capacity()) {
                        return FAULT_MEMORY as u8;
                    }
                    let id = ctx.texts.len() as u64;
                    ctx.texts.push(slice);
                    ctx.ret_slots[0] = 1;
                    ctx.ret_slots[1] = id;
                }
                None => {
                    ctx.ret_slots[0] = 0;
                    ctx.ret_slots[1] = 0;
                }
            }
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::JsonAsU64 => {
            let Some(len) = text::resolve_str(ctx, ctx.arg_slots[0]).map(str::len) else {
                return FAULT_INVALID_VALUE as u8;
            };
            if let Err(status) = preflight(ctx, Some(*op), size_of::<Value>() + len, 1 + len as u64) {
                return status;
            }
            let Some(raw) = text::resolve_str(ctx, ctx.arg_slots[0]) else { return FAULT_INVALID_VALUE as u8; };
            let val = celc_mir::codecs::json_as_u64_raw(raw);
            match val {
                Some(v) => { ctx.ret_slots[0] = 1; ctx.ret_slots[1] = v; }
                None => { ctx.ret_slots[0] = 0; ctx.ret_slots[1] = 0; }
            }
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::JsonAsI64 => {
            let Some(len) = text::resolve_str(ctx, ctx.arg_slots[0]).map(str::len) else {
                return FAULT_INVALID_VALUE as u8;
            };
            if let Err(status) = preflight(ctx, Some(*op), size_of::<Value>() + len, 1 + len as u64) {
                return status;
            }
            let Some(raw) = text::resolve_str(ctx, ctx.arg_slots[0]) else { return FAULT_INVALID_VALUE as u8; };
            let val = celc_mir::codecs::json_as_i64_raw(raw);
            match val {
                Some(v) => { ctx.ret_slots[0] = 1; ctx.ret_slots[1] = v as u64; }
                None => { ctx.ret_slots[0] = 0; ctx.ret_slots[1] = 0; }
            }
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::JsonAsBool => {
            let Some(len) = text::resolve_str(ctx, ctx.arg_slots[0]).map(str::len) else {
                return FAULT_INVALID_VALUE as u8;
            };
            if let Err(status) = preflight(ctx, Some(*op), size_of::<Value>() + len, 1 + len as u64) {
                return status;
            }
            let Some(raw) = text::resolve_str(ctx, ctx.arg_slots[0]) else { return FAULT_INVALID_VALUE as u8; };
            let val = celc_mir::codecs::json_as_bool_raw(raw);
            match val {
                Some(v) => { ctx.ret_slots[0] = 1; ctx.ret_slots[1] = u64::from(v); }
                None => { ctx.ret_slots[0] = 0; ctx.ret_slots[1] = 0; }
            }
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::JsonIsNull => {
            let Some(len) = text::resolve_str(ctx, ctx.arg_slots[0]).map(str::len) else {
                return FAULT_INVALID_VALUE as u8;
            };
            if let Err(status) = preflight(ctx, Some(*op), size_of::<Value>() + len, 1 + len as u64) {
                return status;
            }
            let Some(raw) = text::resolve_str(ctx, ctx.arg_slots[0]) else { return FAULT_INVALID_VALUE as u8; };
            ctx.ret_slots[0] = u64::from(celc_mir::codecs::json_is_null_raw(raw));
            return 0;
        }
        ValueBuiltin::JsonAsString => {
            let Some(len) = text::resolve_str(ctx, ctx.arg_slots[0]).map(str::len) else {
                return FAULT_INVALID_VALUE as u8;
            };
            if let Err(status) = preflight(ctx, Some(*op), size_of::<Value>() + len, 1 + len as u64) {
                return status;
            }
            let Some(raw) = text::resolve_str(ctx, ctx.arg_slots[0]) else { return FAULT_INVALID_VALUE as u8; };
            let val = celc_mir::codecs::json_as_str_raw(raw).map(|c| c.into_owned());
            match val {
                Some(s) => {
                    if !super::map::check_mem(ctx, s.capacity()) {
                        return FAULT_MEMORY as u8;
                    }
                    let id = ctx.texts.len() as u64;
                    ctx.texts.push(s);
                    ctx.ret_slots[0] = 1;
                    ctx.ret_slots[1] = id;
                }
                None => {
                    ctx.ret_slots[0] = 0;
                    ctx.ret_slots[1] = 0;
                }
            }
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::JsonKeys => {
            let Some(len) = text::resolve_str(ctx, ctx.arg_slots[0]).map(str::len) else {
                return FAULT_INVALID_VALUE as u8;
            };
            if len > celc_mir::codecs::max_codec_bytes() {
                ctx.codec_error = Some("JSON exceeds codec byte budget".into());
                return FAULT_CODEC as u8;
            }
            if let Err(status) = preflight(ctx, Some(*op), size_of::<Value>() + len, 1 + len as u64) {
                return status;
            }
            let Some(raw) = text::resolve_str(ctx, ctx.arg_slots[0]) else { return FAULT_INVALID_VALUE as u8; };
            match celc_mir::codecs::json_keys_raw(raw) {
                Some(keys) => {
                    let count = keys.len();
                    let mut total_bytes = count.saturating_mul(size_of::<u64>());
                    for k in &keys {
                        total_bytes = total_bytes.saturating_add(k.capacity());
                    }
                    if total_bytes > 0 && !super::map::check_mem(ctx, total_bytes) {
                        return FAULT_MEMORY as u8;
                    }
                    let mut data = super::arena::ArenaVec::with_capacity_in(count, super::arena::Arena);
                    for k in keys {
                        let id = ctx.texts.len() as u64;
                        ctx.texts.push(k);
                        data.push(id);
                    }
                    let max_len = celc_mir::sum_layout::max_container_items().max(count);
                    let vec_id = super::vec::push_vec(
                        ctx,
                        super::vec::JitVec {
                            elem_slots: 1,
                            elem_shape_id: super::TEXT_SINGLE_PLAN_ID,
                            max_len,
                            capacity: count,
                            data: super::vec::VecStorage::Owned(data),
                        },
                    );
                    ctx.ret_slots[0] = 1;
                    ctx.ret_slots[1] = vec_id;
                }
                None => {
                    ctx.ret_slots[0] = 0;
                    ctx.ret_slots[1] = 0;
                }
            }
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::JsonLen => {
            let Some(len) = text::resolve_str(ctx, ctx.arg_slots[0]).map(str::len) else {
                return FAULT_INVALID_VALUE as u8;
            };
            if len > celc_mir::codecs::max_codec_bytes() {
                ctx.codec_error = Some("JSON exceeds codec byte budget".into());
                return FAULT_CODEC as u8;
            }
            if let Err(status) = preflight(ctx, Some(*op), size_of::<Value>() + len, 1 + len as u64) {
                return status;
            }
            let Some(raw) = text::resolve_str(ctx, ctx.arg_slots[0]) else { return FAULT_INVALID_VALUE as u8; };
            match celc_mir::codecs::json_len_raw(raw) {
                Some(n) => {
                    ctx.ret_slots[0] = 1;
                    ctx.ret_slots[1] = n;
                }
                None => {
                    ctx.ret_slots[0] = 0;
                    ctx.ret_slots[1] = 0;
                }
            }
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        _ => {}
    }

    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| jit_value_codec_slow(ctx, *op, signature))) {
        Ok(status) => status,
        Err(_) => super::FAULT_TRAP as u8,
    }
}

fn jit_value_codec_slow(ctx: &mut JitContext, op: ValueBuiltin, signature: &Signature) -> u8 {
    let op = &op;
    let mut bytes = 0usize;
    let mut work = 0u64;
    for (shape, &slot) in signature.parameters.iter().zip(ctx.arg_slots.iter()) {
        let Some((size, cost)) = measure(ctx, shape, std::slice::from_ref(&slot)) else {
            return FAULT_INVALID_VALUE as u8;
        };
        bytes = bytes.saturating_add(size);
        work = work.saturating_add(cost);
    }
    if let Err(status) = preflight(ctx, Some(*op), bytes, work) {
        return status;
    }

    if matches!(op, ValueBuiltin::BinaryPackI64 | ValueBuiltin::BinaryPackU64) {
        let little = match ctx.arg_slots[1] {
            0 => false,
            1 => true,
            _ => return FAULT_INVALID_VALUE as u8,
        };
        let bytes = match celc_mir::codecs::pack_word(ctx.arg_slots[0], little) {
            Ok(bytes) => bytes,
            Err(message) => {
                ctx.codec_error = Some(message);
                return FAULT_CODEC as u8;
            }
        };
        if !super::map::check_mem(ctx, bytes.len()) { return FAULT_MEMORY as u8; }
        let Some(handle) = super::binary::push_buffer(ctx, bytes.to_vec()) else {
            return FAULT_MEMORY as u8;
        };
        ctx.ret_slots[0] = handle;
        return jit_safepoint(ctx);
    }

    if *op == ValueBuiltin::BinaryConcat {
        let Some(left) = super::binary::binary_slice(ctx, ctx.arg_slots[0] as usize) else { return FAULT_INVALID_VALUE as u8; };
        let Some(right) = super::binary::binary_slice(ctx, ctx.arg_slots[1] as usize) else { return FAULT_INVALID_VALUE as u8; };
        return match celc_mir::codecs::concat_binary(left, right) {
            Ok(bytes) => {
                if !super::map::check_mem(ctx, bytes.capacity()) {
                    return FAULT_MEMORY as u8;
                }
                let Some(handle) = super::binary::push_buffer(ctx, bytes) else {
                    return FAULT_MEMORY as u8;
                };
                ctx.ret_slots[0] = 0;
                ctx.ret_slots[1] = handle;
                jit_safepoint(ctx)
            }
            Err(message) => {
                ctx.codec_error = Some(message);
                FAULT_CODEC as u8
            }
        };
    }

    let computed = if matches!(op, ValueBuiltin::BinaryFind | ValueBuiltin::BinaryStartsWith | ValueBuiltin::BinaryEndsWith) {
        let Some(left) = super::binary::binary_slice(ctx, ctx.arg_slots[0] as usize) else { return FAULT_INVALID_VALUE as u8; };
        let Some(right) = super::binary::binary_slice(ctx, ctx.arg_slots[1] as usize) else { return FAULT_INVALID_VALUE as u8; };
        celc_mir::codecs::binary_match(*op, left, right)
    } else {
        super::binary::sync_all_binary_lens(ctx);
        let mut values = Vec::with_capacity(signature.parameters.len());
        for (shape, slot) in signature.parameters.iter().zip(ctx.arg_slots.iter()) {
            let Some((value, _)) = decode_entry_value(ctx, shape, std::slice::from_ref(slot)) else {
                super::binary::refresh_shared_write_caps(ctx);
                return FAULT_INVALID_VALUE as u8;
            };
            values.push(value);
        }
        super::binary::refresh_shared_write_caps(ctx);
        let values: Vec<_> = values.iter().collect();
        celc_mir::codecs::execute_builtin(*op, &values)
    };
    let result_shape = signature.result.as_ref().expect("codec result");
    let value = computed.and_then(|value| {
        result_shape.validate_value(&value).map_err(|e| e.0)?;
        Ok(value)
    });
    let value = match value {
        Ok(value) => value,
        Err(message) => {
            ctx.codec_error = Some(message);
            return FAULT_CODEC as u8;
        }
    };
    let mut result = Vec::new();
    let encoded = encode_entry_value(ctx, result_shape, &value, &mut result);
    if ctx.heap_bytes > ctx.max_memory_bytes || ctx.fault == FAULT_MEMORY {
        return FAULT_MEMORY as u8;
    }
    if encoded.is_none() {
        return FAULT_INVALID_VALUE as u8;
    }
    let Some(slots) = ctx.ret_slots.get_mut(..result.len()) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return FAULT_INVALID_VALUE as u8;
    };
    slots.copy_from_slice(&result);
    jit_safepoint(ctx)
}
