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

const OPS: [ValueBuiltin; 23] = [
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
    ValueBuiltin::BinaryBase64EncodeBytes,
    ValueBuiltin::BinaryBase64DecodeBytes,
    ValueBuiltin::UriPercentEncode,
    ValueBuiltin::UriPercentDecode,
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
        let res = {
            let Some(s) = text::resolve_str(ctx, handle) else {
                return FAULT_INVALID_VALUE as u8;
            };
            super::json_tape::JsonTapeDoc::parse_canonical(s)
        };
        match res {
            Ok(doc) => {
                if !super::map::check_mem(ctx, doc.approx_bytes()) {
                    return FAULT_MEMORY as u8;
                }
                let Some(jh) = ctx.jsons.push_handle(doc, 0) else {
                    return FAULT_MEMORY as u8;
                };
                ctx.ret_slots[0] = 0;
                ctx.ret_slots[1] = jh;
            }
            Err(err) => {
                if !super::map::check_mem(ctx, err.capacity()) {
                    return FAULT_MEMORY as u8;
                }
                let id = ctx.texts.push_str_slice(&err);
                ctx.ret_slots[0] = 1;
                ctx.ret_slots[1] = id;
            }
        }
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
    let is_ok_json = match result_shape {
        ValueShape::Result(ok, _) => super::is_json_shape(ok) && slot == 1 && ctx.ret_slots[0] == 0,
        other => super::is_json_shape(other),
    };
    if is_ok_json {
        let Value::Record(mut fields) = payload else {
            return FAULT_INVALID_VALUE as u8;
        };
        let Some(Value::Text(s)) = fields.pop() else {
            return FAULT_INVALID_VALUE as u8;
        };
        let doc = super::json_tape::JsonTapeDoc::from_trusted_or_raw(&s);
        if !super::map::check_mem(ctx, doc.approx_bytes()) {
            return FAULT_MEMORY as u8;
        }
        let Some(jh) = ctx.jsons.push_handle(doc, 0) else {
            return FAULT_MEMORY as u8;
        };
        ctx.ret_slots[slot] = jh;
        return jit_safepoint(ctx);
    }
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
        ValueShape::Struct { .. } if super::is_json_shape(shape) => {
            let len = super::json_tape::resolve_len(ctx, slot)?;
            add(len, len as u64);
        }
        ValueShape::Struct { fields, .. } => {
            let mut rest = slots;
            for (_, field) in fields {
                let width = super::slot_count(field)?;
                let (child, next) = rest.split_at_checked(width)?;
                let (size, cost) = measure(ctx, field, child)?;
                add(size, cost);
                rest = next;
            }
        }
        ValueShape::Array(elem, len) if super::is_inline_array(elem, *len) => {
            add(size_of::<Value>(), 1);
            let width = super::slot_count(elem)?;
            let mut rest = slots;
            for _ in 0..*len {
                let (child, next) = rest.split_at_checked(width)?;
                let (size, cost) = measure(ctx, elem, child)?;
                add(size, cost);
                rest = next;
            }
        }
        ValueShape::Slice(elem) => {
            let (start, slen) = super::unpack_slice_meta(*slots.get(1)?);
            if slen == 0 {
                return Some((bytes, work));
            }
            if slot == u64::MAX {
                return None;
            }
            let idx = usize::try_from(slot).ok()?;
            let vector = ctx.vecs.get(idx)?;
            let vlen = ctx.vec_headers.get(idx).map_or(vector.len(), |h| h.len as usize);
            if start.checked_add(slen)? > vlen {
                return None;
            }
            if crate::eval::fixed_scalar(elem) {
                add(slen.saturating_mul(size_of::<Value>()), slen as u64);
            } else {
                if vector.data.is_packed() || vector.elem_slots == 0 {
                    return None;
                }
                let s_w = start.checked_mul(vector.elem_slots)?;
                let e_w = (start + slen).checked_mul(vector.elem_slots)?;
                if e_w > vector.data.readable_cap() {
                    return None;
                }
                let all_words = unsafe { std::slice::from_raw_parts(vector.data.as_ptr(), e_w) };
                for child in all_words[s_w..e_w].chunks_exact(vector.elem_slots) {
                    let (size, cost) = measure(ctx, elem, child)?;
                    add(size, cost);
                }
            }
        }
        ValueShape::Vector(elem) | ValueShape::Array(elem, _) => {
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
                if vector.data.is_packed() || vector.elem_slots == 0 {
                    return None;
                }
                let need_w = vlen.checked_mul(vector.elem_slots)?;
                if need_w > vector.data.readable_cap() {
                    return None;
                }
                let raw = unsafe { std::slice::from_raw_parts(vector.data.as_ptr(), need_w) };
                for child in raw.chunks_exact(vector.elem_slots) {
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
                    let (size, work) = crate::eval::entry_copy_cost(&Value::Map((**entries).clone()), shape).ok()?;
                    add(size, work / 4);
                }
            }
        }
        ValueShape::Option(inner) => {
            if super::has_u64_max_niche(inner) {
                if slot != u64::MAX {
                    let (size, cost) = measure(ctx, inner, slots.get(..1)?)?;
                    add(size, cost);
                }
            } else if super::is_niche_bool_option_inner(inner) {
                if slot > 2 {
                    return None;
                }
            } else {
                match slot {
                    0 => {}
                    1 => {
                        let (size, cost) = measure(ctx, inner, slots.get(1..)?)?;
                        add(size, cost);
                    }
                    _ => return None,
                }
            }
        }
        ValueShape::Enum { variants, .. } => {
            if let Some(payload) = &variants.get(slot as usize)?.1 {
                if super::is_enum_cold_payload_in(variants, payload) {
                    let vec_h = usize::try_from(*slots.get(1)?).ok()?;
                    let w = super::slot_count(payload)?;
                    let v = ctx.vecs.get(vec_h)?;
                    let payload_slots = v.data.as_slice().get(..w)?;
                    let (size, cost) = measure(ctx, payload, payload_slots)?;
                    add(size, cost);
                } else {
                    let (size, cost) = measure(ctx, payload, slots.get(1..)?)?;
                    add(size, cost);
                }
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
        ValueBuiltin::BinaryEncodeFloat => {
            if let Err(status) = preflight(ctx, Some(*op), 8, 8) {
                return status;
            }
            let f = f64::from_bits(ctx.arg_slots[0]);
            let bits = ctx.arg_slots[1];
            let little = ctx.arg_slots[2] != 0;
            let handle = match bits {
                32 => {
                    let f32v = f as f32;
                    let b = if little { f32v.to_le_bytes() } else { f32v.to_be_bytes() };
                    super::binary::push_slice(ctx, &b)
                }
                64 => {
                    let b = if little { f.to_le_bytes() } else { f.to_be_bytes() };
                    super::binary::push_slice(ctx, &b)
                }
                _ => {
                    ctx.codec_error = Some("binary encode_float supports 32 or 64 bits".into());
                    return FAULT_CODEC as u8;
                }
            };
            let Some(handle) = handle else {
                return FAULT_MEMORY as u8;
            };
            ctx.ret_slots[0] = handle;
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::BinaryEncodeUtf8Char => {
            if let Err(status) = preflight(ctx, Some(*op), 4, 4) {
                return status;
            }
            let Some(ch) = u32::try_from(ctx.arg_slots[0]).ok().and_then(char::from_u32) else {
                ctx.codec_error = Some("invalid Unicode scalar value for utf8 segment".into());
                return FAULT_CODEC as u8;
            };
            let mut buf = [0u8; 4];
            let bytes = ch.encode_utf8(&mut buf).as_bytes();
            let Some(handle) = super::binary::push_slice(ctx, bytes) else {
                return FAULT_MEMORY as u8;
            };
            ctx.ret_slots[0] = handle;
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::BinaryEncodeUtf16Char => {
            if let Err(status) = preflight(ctx, Some(*op), 4, 4) {
                return status;
            }
            let Some(ch) = u32::try_from(ctx.arg_slots[0]).ok().and_then(char::from_u32) else {
                ctx.codec_error = Some("invalid Unicode scalar value for utf16 segment".into());
                return FAULT_CODEC as u8;
            };
            let little = ctx.arg_slots[1] != 0;
            let mut units = [0u16; 2];
            let enc = ch.encode_utf16(&mut units);
            let mut buf = [0u8; 4];
            let mut len = 0usize;
            for u in enc.iter().copied() {
                let b = if little { u.to_le_bytes() } else { u.to_be_bytes() };
                buf[len..len + 2].copy_from_slice(&b);
                len += 2;
            }
            let Some(handle) = super::binary::push_slice(ctx, &buf[..len]) else {
                return FAULT_MEMORY as u8;
            };
            ctx.ret_slots[0] = handle;
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::BinaryEncodeUtf32Char => {
            if let Err(status) = preflight(ctx, Some(*op), 4, 4) {
                return status;
            }
            let Some(ch) = u32::try_from(ctx.arg_slots[0]).ok().and_then(char::from_u32) else {
                ctx.codec_error = Some("invalid Unicode scalar value for utf32 segment".into());
                return FAULT_CODEC as u8;
            };
            let raw = ch as u32;
            let b = if ctx.arg_slots[1] != 0 { raw.to_le_bytes() } else { raw.to_be_bytes() };
            let Some(handle) = super::binary::push_slice(ctx, &b) else {
                return FAULT_MEMORY as u8;
            };
            ctx.ret_slots[0] = handle;
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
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
        ValueBuiltin::JsonNull => {
            let Some(jh) = ctx.jsons.push_handle(super::json_tape::JsonTapeDoc::from_null(), 0) else {
                return FAULT_MEMORY as u8;
            };
            ctx.ret_slots[0] = jh;
            ctx.slice_fuel -= 1;
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::JsonBoolean => {
            let Some(jh) = ctx.jsons.push_handle(super::json_tape::JsonTapeDoc::from_bool(ctx.arg_slots[0] != 0), 0) else {
                return FAULT_MEMORY as u8;
            };
            ctx.ret_slots[0] = jh;
            ctx.slice_fuel -= 1;
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::JsonInteger => {
            let doc = super::json_tape::JsonTapeDoc::from_i64(ctx.arg_slots[0] as i64);
            if !super::map::check_mem(ctx, 32) {
                return FAULT_MEMORY as u8;
            }
            let Some(jh) = ctx.jsons.push_handle(doc, 0) else {
                return FAULT_MEMORY as u8;
            };
            ctx.ret_slots[0] = jh;
            ctx.slice_fuel -= 1;
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::JsonUnsigned => {
            let doc = super::json_tape::JsonTapeDoc::from_u64(ctx.arg_slots[0]);
            if !super::map::check_mem(ctx, 32) {
                return FAULT_MEMORY as u8;
            }
            let Some(jh) = ctx.jsons.push_handle(doc, 0) else {
                return FAULT_MEMORY as u8;
            };
            ctx.ret_slots[0] = jh;
            ctx.slice_fuel -= 1;
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::JsonFloat => {
            match super::json_tape::JsonTapeDoc::from_f64(ctx.arg_slots[0]) {
                Ok(doc) => {
                    if !super::map::check_mem(ctx, 48) {
                        return FAULT_MEMORY as u8;
                    }
                    let Some(jh) = ctx.jsons.push_handle(doc, 0) else {
                        return FAULT_MEMORY as u8;
                    };
                    ctx.ret_slots[0] = 0;
                    ctx.ret_slots[1] = jh;
                }
                Err(err) => {
                    if !super::map::check_mem(ctx, err.len()) {
                        return FAULT_MEMORY as u8;
                    }
                    ctx.ret_slots[0] = 1;
                    ctx.ret_slots[1] = ctx.texts.push_str_slice(&err);
                }
            }
            ctx.slice_fuel -= 1;
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::JsonString => {
            let Some(slen) = text::resolve_str(ctx, ctx.arg_slots[0]).map(str::len) else {
                return FAULT_INVALID_VALUE as u8;
            };
            if let Err(status) = preflight(ctx, Some(*op), slen + 32, 1 + slen as u64) {
                return status;
            }
            let res = {
                let Some(s) = text::resolve_str(ctx, ctx.arg_slots[0]) else {
                    return FAULT_INVALID_VALUE as u8;
                };
                super::json_tape::JsonTapeDoc::from_str_val(s)
            };
            match res {
                Ok(doc) => {
                    if !super::map::check_mem(ctx, doc.approx_bytes()) {
                        return FAULT_MEMORY as u8;
                    }
                    let Some(jh) = ctx.jsons.push_handle(doc, 0) else {
                        return FAULT_MEMORY as u8;
                    };
                    ctx.ret_slots[0] = jh;
                }
                Err(msg) => {
                    ctx.codec_error = Some(msg);
                    return FAULT_CODEC as u8;
                }
            }
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::JsonArray => {
            let vec_idx = ctx.arg_slots[0] as usize;
            super::vec::sync_vec_len(ctx, vec_idx);
            let Some(vlen) = ctx.vecs.get(vec_idx).map(|v| {
                ctx.vec_headers.get(vec_idx).map_or(v.len(), |h| h.len as usize)
            }) else {
                return FAULT_INVALID_VALUE as u8;
            };
            let handles: Vec<u64> = ctx.vecs[vec_idx].data.as_slice().get(..vlen).map(<[u64]>::to_vec).unwrap_or_default();
            let doc = match super::json_tape::build_array_doc(ctx, &handles) {
                Ok(d) => d,
                Err(msg) => {
                    ctx.codec_error = Some(msg);
                    return FAULT_CODEC as u8;
                }
            };
            if let Err(status) = preflight(ctx, Some(*op), doc.raw.len() + 32, 1 + doc.raw.len() as u64) {
                return status;
            }
            if !super::map::check_mem(ctx, doc.approx_bytes()) {
                return FAULT_MEMORY as u8;
            }
            let Some(jh) = ctx.jsons.push_handle(doc, 0) else {
                return FAULT_MEMORY as u8;
            };
            ctx.ret_slots[0] = jh;
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::JsonObject => {
            let map_idx = ctx.arg_slots[0] as usize;
            if matches!(ctx.maps.get(map_idx), Some(JitMap::Host { .. })) {
                // Fallback to slow path which materializes or decodes Host maps.
            } else {
                let raw_pairs: Option<Vec<(u64, u64)>> = match ctx.maps.get(map_idx) {
                    Some(JitMap::Scalar { entries, .. }) => Some(entries.iter().map(|(&k, &v)| (k, v)).collect()),
                    Some(JitMap::ScalarPersistent { entries, .. }) => Some(entries.iter().copied().collect()),
                    _ => None,
                };
                if let Some(rp) = raw_pairs {
                    let doc_res = {
                        let mut borrowed: Vec<(&str, u64)> = Vec::with_capacity(rp.len());
                        let mut ok = true;
                        for &(kh, vh) in &rp {
                            if let Some(ks) = super::map::resolve_map_key_str(ctx, kh) {
                                borrowed.push((ks, vh));
                            } else {
                                ok = false;
                                break;
                            }
                        }
                        if !ok {
                            return FAULT_INVALID_VALUE as u8;
                        }
                        super::json_tape::build_object_doc(ctx, borrowed)
                    };
                    let doc = match doc_res {
                        Ok(d) => d,
                        Err(msg) => {
                            ctx.codec_error = Some(msg);
                            return FAULT_CODEC as u8;
                        }
                    };
                    if let Err(status) = preflight(ctx, Some(*op), doc.raw.len() + 32, 1 + doc.raw.len() as u64) {
                        return status;
                    }
                    if !super::map::check_mem(ctx, doc.approx_bytes()) {
                        return FAULT_MEMORY as u8;
                    }
                    let Some(jh) = ctx.jsons.push_handle(doc, 0) else {
                        return FAULT_MEMORY as u8;
                    };
                    ctx.ret_slots[0] = jh;
                    return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
                }
            }
        }
        ValueBuiltin::JsonStringify => {
            let jh = ctx.arg_slots[0];
            let Some(len) = super::json_tape::resolve_len(ctx, jh) else {
                return FAULT_INVALID_VALUE as u8;
            };
            if len > celc_mir::codecs::max_codec_bytes() {
                ctx.codec_error = Some("JSON exceeds codec byte budget".into());
                return FAULT_CODEC as u8;
            }
            if let Err(status) = preflight(ctx, Some(*op), size_of::<Value>() + len, 1 + len as u64) {
                return status;
            }
            if len > 23 && !super::map::check_mem(ctx, len) {
                return FAULT_MEMORY as u8;
            }
            let Some(out_owned) = super::json_tape::resolve_raw(ctx, jh).map(str::to_owned) else {
                return FAULT_INVALID_VALUE as u8;
            };
            ctx.ret_slots[0] = ctx.texts.push_owned_string(out_owned);
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::JsonGet => {
            let jh = ctx.arg_slots[0];
            let kh = ctx.arg_slots[1];
            let (Some(raw_len), Some(key_len)) = (
                super::json_tape::resolve_len(ctx, jh),
                text::resolve_str(ctx, kh).map(str::len),
            ) else {
                return FAULT_INVALID_VALUE as u8;
            };
            let max_b = celc_mir::codecs::max_codec_bytes();
            if raw_len > max_b || key_len > max_b {
                ctx.codec_error = Some("JSON exceeds codec byte budget".into());
                return FAULT_CODEC as u8;
            }
            if let Err(status) = preflight(ctx, Some(*op), 64 + key_len, 1 + key_len as u64) {
                return status;
            }
            let fast = {
                let Some(key) = text::resolve_str(ctx, kh) else {
                    return FAULT_INVALID_VALUE as u8;
                };
                super::json_tape::get_field(ctx, jh, key)
            };
            match fast {
                Some(Some(child_jh)) => {
                    ctx.ret_slots[0] = child_jh;
                    return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
                }
                Some(None) => {
                    ctx.ret_slots[0] = u64::MAX;
                    return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
                }
                None => {}
            }
        }
        ValueBuiltin::JsonAt => {
            let jh = ctx.arg_slots[0];
            let idx = ctx.arg_slots[1];
            if super::json_tape::resolve_len(ctx, jh).is_none() {
                return FAULT_INVALID_VALUE as u8;
            }
            if let Err(status) = preflight(ctx, Some(*op), 32, 1) {
                return status;
            }
            match super::json_tape::at_index(ctx, jh, idx) {
                Some(Some(child_jh)) => {
                    ctx.ret_slots[0] = child_jh;
                    return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
                }
                Some(None) => {
                    ctx.ret_slots[0] = u64::MAX;
                    return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
                }
                None => {}
            }
        }
        ValueBuiltin::JsonAsU64 => {
            let jh = ctx.arg_slots[0];
            let Some(len) = super::json_tape::resolve_len(ctx, jh) else {
                return FAULT_INVALID_VALUE as u8;
            };
            if let Err(status) = preflight(ctx, Some(*op), 32 + len, 1 + len as u64) {
                return status;
            }
            let Some(raw) = super::json_tape::resolve_raw(ctx, jh) else {
                return FAULT_INVALID_VALUE as u8;
            };
            match celc_mir::codecs::json_as_u64_raw(raw) {
                Some(v) => { ctx.ret_slots[0] = 1; ctx.ret_slots[1] = v; }
                None => { ctx.ret_slots[0] = 0; ctx.ret_slots[1] = 0; }
            }
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::JsonAsI64 => {
            let jh = ctx.arg_slots[0];
            let Some(len) = super::json_tape::resolve_len(ctx, jh) else {
                return FAULT_INVALID_VALUE as u8;
            };
            if let Err(status) = preflight(ctx, Some(*op), 32 + len, 1 + len as u64) {
                return status;
            }
            let Some(raw) = super::json_tape::resolve_raw(ctx, jh) else {
                return FAULT_INVALID_VALUE as u8;
            };
            match celc_mir::codecs::json_as_i64_raw(raw) {
                Some(v) => { ctx.ret_slots[0] = 1; ctx.ret_slots[1] = v as u64; }
                None => { ctx.ret_slots[0] = 0; ctx.ret_slots[1] = 0; }
            }
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::JsonAsF64 => {
            let jh = ctx.arg_slots[0];
            let Some((doc, node)) = ctx.jsons.get_node(jh) else {
                return FAULT_INVALID_VALUE as u8;
            };
            let len = (node.end - node.start) as usize;
            let val = if node.kind == super::json_tape::JsonNodeKind::Number {
                doc.raw[node.start as usize..node.end as usize]
                    .parse::<f64>()
                    .ok()
                    .filter(|x| x.is_finite())
            } else if node.kind == super::json_tape::JsonNodeKind::RawFallback {
                celc_mir::codecs::json_as_f64_raw(&doc.raw[node.start as usize..node.end as usize])
            } else {
                None
            };
            if let Err(status) = preflight(ctx, Some(*op), 32 + len, 1 + len as u64) {
                return status;
            }
            match val {
                Some(v) => { ctx.ret_slots[0] = 1; ctx.ret_slots[1] = v.to_bits(); }
                None => { ctx.ret_slots[0] = 0; ctx.ret_slots[1] = 0; }
            }
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::JsonAsBool => {
            let jh = ctx.arg_slots[0];
            let Some((_, node)) = ctx.jsons.get_node(jh) else {
                return FAULT_INVALID_VALUE as u8;
            };
            let kind = node.kind;
            if let Err(status) = preflight(ctx, Some(*op), 16, 1) {
                return status;
            }
            match kind {
                super::json_tape::JsonNodeKind::True => { ctx.ret_slots[0] = 1; }
                super::json_tape::JsonNodeKind::False => { ctx.ret_slots[0] = 0; }
                super::json_tape::JsonNodeKind::RawFallback => {
                    let raw = super::json_tape::resolve_raw(ctx, jh).unwrap_or("");
                    match celc_mir::codecs::json_as_bool_raw(raw) {
                        Some(v) => { ctx.ret_slots[0] = u64::from(v); }
                        None => { ctx.ret_slots[0] = 2; }
                    }
                }
                _ => { ctx.ret_slots[0] = 2; }
            }
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::JsonIsNull => {
            let jh = ctx.arg_slots[0];
            let Some((_, node)) = ctx.jsons.get_node(jh) else {
                return FAULT_INVALID_VALUE as u8;
            };
            let is_n = match node.kind {
                super::json_tape::JsonNodeKind::Null => true,
                super::json_tape::JsonNodeKind::RawFallback => {
                    super::json_tape::resolve_raw(ctx, jh).is_some_and(celc_mir::codecs::json_is_null_raw)
                }
                _ => false,
            };
            if let Err(status) = preflight(ctx, Some(*op), 16, 1) {
                return status;
            }
            ctx.ret_slots[0] = u64::from(is_n);
            return 0;
        }
        ValueBuiltin::JsonAsString => {
            let jh = ctx.arg_slots[0];
            let Some(len) = super::json_tape::resolve_len(ctx, jh) else {
                return FAULT_INVALID_VALUE as u8;
            };
            if let Err(status) = preflight(ctx, Some(*op), size_of::<Value>() + len, 1 + len as u64) {
                return status;
            }
            let val = {
                let Some((doc, node)) = ctx.jsons.get_node(jh) else {
                    return FAULT_INVALID_VALUE as u8;
                };
                let slice = &doc.raw[node.start as usize..node.end as usize];
                match node.kind {
                    super::json_tape::JsonNodeKind::StringNoEscape if slice.len() >= 2 => {
                        Some(slice[1..slice.len() - 1].to_owned())
                    }
                    super::json_tape::JsonNodeKind::StringHasEscape
                    | super::json_tape::JsonNodeKind::RawFallback => {
                        celc_mir::codecs::json_as_str_raw(slice).map(|c| c.into_owned())
                    }
                    _ => None,
                }
            };
            match val {
                Some(s) => {
                    if s.len() > 23 && !super::map::check_mem(ctx, s.capacity()) {
                        return FAULT_MEMORY as u8;
                    }
                    ctx.ret_slots[0] = ctx.texts.push_owned_string(s);
                }
                None => {
                    ctx.ret_slots[0] = u64::MAX;
                }
            }
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::JsonKeys => {
            let jh = ctx.arg_slots[0];
            let Some(len) = super::json_tape::resolve_len(ctx, jh) else {
                return FAULT_INVALID_VALUE as u8;
            };
            if len > celc_mir::codecs::max_codec_bytes() {
                ctx.codec_error = Some("JSON exceeds codec byte budget".into());
                return FAULT_CODEC as u8;
            }
            if let Err(status) = preflight(ctx, Some(*op), 64 + len, 1 + (len as u64 >> 2)) {
                return status;
            }
            let keys_opt: Option<Vec<String>> = {
                let Some((doc, node)) = ctx.jsons.get_node(jh) else {
                    return FAULT_INVALID_VALUE as u8;
                };
                match node.kind {
                    super::json_tape::JsonNodeKind::Object => {
                        let start = node.children_off as usize;
                        let entries = &doc.obj_entries[start..start + node.count as usize];
                        Some(entries.iter().map(|e| e.key.as_ref().to_owned()).collect())
                    }
                    super::json_tape::JsonNodeKind::RawFallback => {
                        celc_mir::codecs::json_keys_raw(&doc.raw[node.start as usize..node.end as usize])
                    }
                    _ => None,
                }
            };
            match keys_opt {
                Some(keys) => {
                    let count = keys.len();
                    let mut total_bytes = count.saturating_mul(size_of::<u64>());
                    for k in &keys {
                        if k.len() > 23 {
                            total_bytes = total_bytes.saturating_add(k.len());
                        }
                    }
                    if total_bytes > 0 && !super::map::check_mem(ctx, total_bytes) {
                        return FAULT_MEMORY as u8;
                    }
                    let mut data = super::arena::ArenaVec::with_capacity_in(count, super::arena::Arena);
                    for k in keys {
                        data.push(ctx.texts.push_owned_string(k));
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
                    ctx.ret_slots[0] = vec_id;
                }
                None => {
                    ctx.ret_slots[0] = u64::MAX;
                }
            }
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::JsonLen => {
            let jh = ctx.arg_slots[0];
            let Some((doc, node)) = ctx.jsons.get_node(jh) else {
                return FAULT_INVALID_VALUE as u8;
            };
            let n_opt = match node.kind {
                super::json_tape::JsonNodeKind::Array | super::json_tape::JsonNodeKind::Object => {
                    Some(u64::from(node.count))
                }
                super::json_tape::JsonNodeKind::RawFallback => {
                    celc_mir::codecs::json_len_raw(&doc.raw[node.start as usize..node.end as usize])
                }
                _ => None,
            };
            if let Err(status) = preflight(ctx, Some(*op), 16, 1) {
                return status;
            }
            match n_opt {
                Some(n) => { ctx.ret_slots[0] = 1; ctx.ret_slots[1] = n; }
                None => { ctx.ret_slots[0] = 0; ctx.ret_slots[1] = 0; }
            }
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::TextByteAt => {
            let Some(s) = text::resolve_str(ctx, ctx.arg_slots[0]) else {
                return FAULT_INVALID_VALUE as u8;
            };
            let idx = ctx.arg_slots[1];
            let Some(&b) = usize::try_from(idx).ok().and_then(|i| s.as_bytes().get(i)) else {
                ctx.codec_error = Some("string:byte_at index out of bounds".into());
                return FAULT_CODEC as u8;
            };
            ctx.ret_slots[0] = u64::from(b);
            ctx.slice_fuel -= 1;
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::TextJoin => {
            let vec_idx = ctx.arg_slots[0] as usize;
            let sep_handle = ctx.arg_slots[1];
            let Some(sep_len) = text::resolve_str(ctx, sep_handle).map(str::len) else {
                return FAULT_INVALID_VALUE as u8;
            };
            super::vec::sync_vec_len(ctx, vec_idx);
            let Some(handles) = ({
                let v = ctx.vecs.get(vec_idx);
                v.and_then(|v| {
                    if v.elem_slots != 1 || v.data.is_packed() {
                        return None;
                    }
                    let raw = v.data.as_slice();
                    let vlen = v.len();
                    (vlen <= raw.len()).then(|| raw[..vlen].to_vec())
                })
            }) else {
                return FAULT_INVALID_VALUE as u8;
            };
            let vlen = handles.len();
            if vlen == 0 {
                let id = ctx.texts.push_str_slice("");
                ctx.ret_slots[0] = id;
                ctx.slice_fuel -= 1;
                return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
            }
            if vlen == 1 {
                let cloned = text::jit_text_clone(ctx as *mut JitContext, handles[0]);
                if ctx.fault != super::FAULT_NONE {
                    return ctx.fault as u8;
                }
                ctx.ret_slots[0] = cloned;
                ctx.slice_fuel -= 1;
                return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
            }
            let mut total = 0usize;
            for (i, &h) in handles.iter().enumerate() {
                if i > 0 {
                    let Some(next) = total.checked_add(sep_len) else {
                        ctx.codec_error = Some("joined string overflows".into());
                        return FAULT_CODEC as u8;
                    };
                    total = next;
                }
                let Some(plen) = text::resolve_str(ctx, h).map(str::len) else {
                    return FAULT_INVALID_VALUE as u8;
                };
                let Some(next) = total.checked_add(plen) else {
                    ctx.codec_error = Some("joined string overflows".into());
                    return FAULT_CODEC as u8;
                };
                total = next;
            }
            let max_str = celc_mir::sum_layout::max_heap_bytes()
                .max(celc_mir::codecs::max_codec_bytes());
            if total > max_str {
                ctx.codec_error = Some("joined string exceeds limit".into());
                return FAULT_CODEC as u8;
            }
            if let Err(status) = preflight(ctx, Some(*op), total, 1 + (total as u64) / 4) {
                return status;
            }
            let mut out = String::with_capacity(total);
            {
                let Some(sep) = text::resolve_str(ctx, sep_handle) else {
                    return FAULT_INVALID_VALUE as u8;
                };
                let sep_owned = if sep_len > 0 { Some(sep.to_owned()) } else { None };
                for (i, &h) in handles.iter().enumerate() {
                    if i > 0 {
                        if let Some(ref s) = sep_owned {
                            out.push_str(s);
                        }
                    }
                    let Some(part) = text::resolve_str(ctx, h) else {
                        return FAULT_INVALID_VALUE as u8;
                    };
                    out.push_str(part);
                }
            }
            if !super::map::check_mem(ctx, out.capacity()) {
                return FAULT_MEMORY as u8;
            }
            let id = ctx.texts.push_str_slice(&out);
            ctx.ret_slots[0] = id;
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::TextSplit => {
            let subj_h = ctx.arg_slots[0];
            let pat_h = ctx.arg_slots[1];
            let Some(mode) = super::lookup_atom(ctx.arg_slots[2]) else {
                return FAULT_INVALID_VALUE as u8;
            };
            let (Some(s_len), Some(p_len)) = (
                text::resolve_str(ctx, subj_h).map(str::len),
                text::resolve_str(ctx, pat_h).map(str::len),
            ) else {
                return FAULT_INVALID_VALUE as u8;
            };
            if let Err(status) = preflight(ctx, Some(*op), s_len + p_len, 1 + (s_len as u64)) {
                return status;
            }
            let ranges = {
                let Some(s) = text::resolve_str(ctx, subj_h) else { return FAULT_INVALID_VALUE as u8; };
                let Some(p) = text::resolve_str(ctx, pat_h) else { return FAULT_INVALID_VALUE as u8; };
                match celc_mir::codecs::text_split_ranges(s, p, mode.as_str()) {
                    Ok(r) => r,
                    Err(msg) => {
                        ctx.codec_error = Some(msg);
                        return FAULT_CODEC as u8;
                    }
                }
            };
            let count = ranges.len();
            if !super::map::check_mem(ctx, count * size_of::<u64>()) {
                return FAULT_MEMORY as u8;
            }
            let mut data = super::arena::ArenaVec::with_capacity_in(count, super::arena::Arena);
            for (start, end) in ranges {
                let Some(sub_h) = text::slice_handle_checked(ctx, subj_h, start, end) else {
                    return FAULT_MEMORY as u8;
                };
                data.push(sub_h);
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
            ctx.ret_slots[0] = vec_id;
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::TextReplace => {
            let (sh, ph, rh) = (ctx.arg_slots[0], ctx.arg_slots[1], ctx.arg_slots[2]);
            let Some(mode) = super::lookup_atom(ctx.arg_slots[3]) else {
                return FAULT_INVALID_VALUE as u8;
            };
            let (Some(sl), Some(pl), Some(rl)) = (
                text::resolve_str(ctx, sh).map(str::len),
                text::resolve_str(ctx, ph).map(str::len),
                text::resolve_str(ctx, rh).map(str::len),
            ) else {
                return FAULT_INVALID_VALUE as u8;
            };
            if let Err(status) = preflight(ctx, Some(*op), sl + pl + rl, 1 + sl as u64) {
                return status;
            }
            let replaced = {
                let Some(s) = text::resolve_str(ctx, sh) else { return FAULT_INVALID_VALUE as u8; };
                let Some(p) = text::resolve_str(ctx, ph) else { return FAULT_INVALID_VALUE as u8; };
                let Some(r) = text::resolve_str(ctx, rh) else { return FAULT_INVALID_VALUE as u8; };
                match celc_mir::codecs::text_replace_str(s, p, r, mode.as_str()) {
                    Ok(out) => out,
                    Err(msg) => {
                        ctx.codec_error = Some(msg);
                        return FAULT_CODEC as u8;
                    }
                }
            };
            if !super::map::check_mem(ctx, replaced.capacity()) {
                return FAULT_MEMORY as u8;
            }
            { let __tid = ctx.texts.len() as u64; ctx.texts.push(replaced); ctx.ret_slots[0] = __tid; }
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::BinarySplit => {
            let subj_h = ctx.arg_slots[0];
            let pat_h = ctx.arg_slots[1];
            let global = ctx.arg_slots[2] != 0;
            super::binary::sync_binary_len(ctx, subj_h as usize);
            super::binary::sync_binary_len(ctx, pat_h as usize);
            let ranges = {
                let Some(subj) = super::binary::binary_slice(ctx, subj_h as usize) else {
                    return FAULT_INVALID_VALUE as u8;
                };
                let Some(pat) = super::binary::binary_slice(ctx, pat_h as usize) else {
                    return FAULT_INVALID_VALUE as u8;
                };
                let sl = subj.len();
                let pl = pat.len();
                match celc_mir::codecs::binary_split_ranges(subj, pat, global) {
                    Ok(r) => (r, sl, pl),
                    Err(msg) => {
                        ctx.codec_error = Some(msg);
                        return FAULT_CODEC as u8;
                    }
                }
            };
            let (ranges, sl, pl) = ranges;
            if let Err(status) = preflight(ctx, Some(*op), sl + pl, 1 + sl as u64) {
                return status;
            }
            let count = ranges.len();
            if !super::map::check_mem(ctx, count * size_of::<u64>()) {
                return FAULT_MEMORY as u8;
            }
            let mut data = super::arena::ArenaVec::with_capacity_in(count, super::arena::Arena);
            for (start, end) in ranges {
                let sub_h = super::binary::jit_binary_slice(
                    ctx as *mut JitContext,
                    subj_h,
                    start as u64,
                    0,
                    end as u64,
                    0,
                    0,
                );
                if ctx.fault != super::FAULT_NONE {
                    return ctx.fault as u8;
                }
                data.push(sub_h);
            }
            let max_len = celc_mir::sum_layout::max_container_items().max(count);
            let vec_id = super::vec::push_vec(
                ctx,
                super::vec::JitVec {
                    elem_slots: 1,
                    elem_shape_id: super::BINARY_SINGLE_PLAN_ID,
                    max_len,
                    capacity: count,
                    data: super::vec::VecStorage::Owned(data),
                },
            );
            ctx.ret_slots[0] = vec_id;
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::BinaryConcatParts => {
            let vec_idx = ctx.arg_slots[0] as usize;
            super::vec::sync_vec_len(ctx, vec_idx);
            let mut stack_h = [0u64; 16];
            let mut heap_h = Vec::new();
            let handles: &[u64] = {
                let Some(v) = ctx.vecs.get(vec_idx) else {
                    return FAULT_INVALID_VALUE as u8;
                };
                if v.elem_slots != 1 || v.data.is_packed() {
                    return FAULT_INVALID_VALUE as u8;
                }
                let raw = v.data.as_slice();
                let vlen = v.len();
                if vlen > raw.len() {
                    return FAULT_INVALID_VALUE as u8;
                }
                if vlen <= 16 {
                    stack_h[..vlen].copy_from_slice(&raw[..vlen]);
                    &stack_h[..vlen]
                } else {
                    heap_h.extend_from_slice(&raw[..vlen]);
                    &heap_h
                }
            };
            let max_b = celc_mir::codecs::max_codec_bytes();
            let mut total = 0usize;
            for &h in handles {
                super::binary::sync_binary_len(ctx, h as usize);
                let Some(b) = super::binary::binary_slice(ctx, h as usize) else {
                    return FAULT_INVALID_VALUE as u8;
                };
                let Some(next) = total.checked_add(b.len()) else {
                    ctx.codec_error = Some("concatenated binary overflows".into());
                    return FAULT_CODEC as u8;
                };
                if next > max_b {
                    ctx.codec_error = Some("concatenated binary exceeds codec byte limit".into());
                    return FAULT_CODEC as u8;
                }
                total = next;
            }
            if let Err(status) = preflight(ctx, Some(*op), total, 1 + (total as u64) / 8) {
                return status;
            }
            if total <= super::binary::INLINE_BIN_CAP {
                let mut inline_buf = [0u8; super::binary::INLINE_BIN_CAP];
                let mut pos = 0usize;
                for &h in handles {
                    let Some(b) = super::binary::binary_slice(ctx, h as usize) else {
                        return FAULT_INVALID_VALUE as u8;
                    };
                    inline_buf[pos..pos + b.len()].copy_from_slice(b);
                    pos += b.len();
                }
                let Some(handle) = super::binary::push_slice(ctx, &inline_buf[..total]) else {
                    return FAULT_MEMORY as u8;
                };
                ctx.ret_slots[0] = 0;
                ctx.ret_slots[1] = handle;
                return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
            }
            let mut out = Vec::with_capacity(total);
            for &h in handles {
                let Some(b) = super::binary::binary_slice(ctx, h as usize) else {
                    return FAULT_INVALID_VALUE as u8;
                };
                out.extend_from_slice(b);
            }
            if !super::map::check_mem(ctx, out.capacity()) {
                return FAULT_MEMORY as u8;
            }
            let Some(handle) = super::binary::push_buffer(ctx, out) else {
                return FAULT_MEMORY as u8;
            };
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = handle;
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::ReCompileId => {
            let Some(plen) = text::resolve_str(ctx, ctx.arg_slots[0]).map(str::len) else {
                return FAULT_INVALID_VALUE as u8;
            };
            if let Err(status) = preflight(ctx, Some(*op), plen, 1 + plen as u64) {
                return status;
            }
            let res = {
                let Some(pat) = text::resolve_str(ctx, ctx.arg_slots[0]) else {
                    return FAULT_INVALID_VALUE as u8;
                };
                celc_mir::codecs::re_compile_id(pat)
            };
            match res {
                Ok(id) => {
                    ctx.ret_slots[0] = 0;
                    ctx.ret_slots[1] = id;
                }
                Err(err) => {
                    if !super::map::check_mem(ctx, err.capacity()) {
                        return FAULT_MEMORY as u8;
                    }
                    ctx.ret_slots[0] = 1;
                    { let __tid = ctx.texts.len() as u64; ctx.texts.push(err); ctx.ret_slots[1] = __tid; }
                }
            }
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::ReRun => {
            let (sh, ph) = (ctx.arg_slots[0], ctx.arg_slots[1]);
            let (Some(sl), Some(pl)) = (
                text::resolve_str(ctx, sh).map(str::len),
                text::resolve_str(ctx, ph).map(str::len),
            ) else {
                return FAULT_INVALID_VALUE as u8;
            };
            if let Err(status) = preflight(ctx, Some(*op), sl + pl, 1 + sl as u64) {
                return status;
            }
            let res = {
                let Some(s) = text::resolve_str(ctx, sh) else { return FAULT_INVALID_VALUE as u8; };
                let Some(p) = text::resolve_str(ctx, ph) else { return FAULT_INVALID_VALUE as u8; };
                celc_mir::codecs::re_run_raw(s, p)
            };
            match res {
                Ok(Some((start, len))) => {
                    ctx.ret_slots[0] = 0;
                    ctx.ret_slots[1] = 1;
                    ctx.ret_slots[2] = start;
                    ctx.ret_slots[3] = len;
                }
                Ok(None) => {
                    ctx.ret_slots[0] = 0;
                    ctx.ret_slots[1] = 0;
                    ctx.ret_slots[2] = 0;
                    ctx.ret_slots[3] = 0;
                }
                Err(err) => {
                    if !super::map::check_mem(ctx, err.capacity()) {
                        return FAULT_MEMORY as u8;
                    }
                    ctx.ret_slots[0] = 1;
                    { let __tid = ctx.texts.len() as u64; ctx.texts.push(err); ctx.ret_slots[1] = __tid; }
                    ctx.ret_slots[2] = 0;
                    ctx.ret_slots[3] = 0;
                }
            }
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::ReFindAll | ValueBuiltin::ReSplit => {
            let (sh, ph) = (ctx.arg_slots[0], ctx.arg_slots[1]);
            let (Some(sl), Some(pl)) = (
                text::resolve_str(ctx, sh).map(str::len),
                text::resolve_str(ctx, ph).map(str::len),
            ) else {
                return FAULT_INVALID_VALUE as u8;
            };
            if let Err(status) = preflight(ctx, Some(*op), sl + pl, 1 + sl as u64) {
                return status;
            }
            let res = {
                let Some(s) = text::resolve_str(ctx, sh) else { return FAULT_INVALID_VALUE as u8; };
                let Some(p) = text::resolve_str(ctx, ph) else { return FAULT_INVALID_VALUE as u8; };
                if *op == ValueBuiltin::ReFindAll {
                    celc_mir::codecs::re_find_all_ranges(s, p)
                } else {
                    celc_mir::codecs::re_split_ranges(s, p)
                }
            };
            match res {
                Ok(ranges) => {
                    let count = ranges.len();
                    if !super::map::check_mem(ctx, count * size_of::<u64>()) {
                        return FAULT_MEMORY as u8;
                    }
                    let mut data = super::arena::ArenaVec::with_capacity_in(count, super::arena::Arena);
                    for (start, end) in ranges {
                        let Some(sub_h) = text::slice_handle_checked(ctx, sh, start, end) else {
                            return FAULT_MEMORY as u8;
                        };
                        data.push(sub_h);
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
                    ctx.ret_slots[0] = 0;
                    ctx.ret_slots[1] = vec_id;
                }
                Err(err) => {
                    if !super::map::check_mem(ctx, err.capacity()) {
                        return FAULT_MEMORY as u8;
                    }
                    ctx.ret_slots[0] = 1;
                    { let __tid = ctx.texts.len() as u64; ctx.texts.push(err); ctx.ret_slots[1] = __tid; }
                }
            }
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::ReReplace => {
            let (sh, ph, rh) = (ctx.arg_slots[0], ctx.arg_slots[1], ctx.arg_slots[2]);
            let global = ctx.arg_slots[3] != 0;
            let (Some(sl), Some(pl), Some(rl)) = (
                text::resolve_str(ctx, sh).map(str::len),
                text::resolve_str(ctx, ph).map(str::len),
                text::resolve_str(ctx, rh).map(str::len),
            ) else {
                return FAULT_INVALID_VALUE as u8;
            };
            if let Err(status) = preflight(ctx, Some(*op), sl + pl + rl, 1 + sl as u64) {
                return status;
            }
            let res = {
                let Some(s) = text::resolve_str(ctx, sh) else { return FAULT_INVALID_VALUE as u8; };
                let Some(p) = text::resolve_str(ctx, ph) else { return FAULT_INVALID_VALUE as u8; };
                let Some(r) = text::resolve_str(ctx, rh) else { return FAULT_INVALID_VALUE as u8; };
                celc_mir::codecs::re_replace_str(s, p, r, global)
            };
            match res {
                Ok(out) => {
                    if !super::map::check_mem(ctx, out.capacity()) {
                        return FAULT_MEMORY as u8;
                    }
                    ctx.ret_slots[0] = 0;
                    { let __tid = ctx.texts.len() as u64; ctx.texts.push(out); ctx.ret_slots[1] = __tid; }
                }
                Err(err) => {
                    if !super::map::check_mem(ctx, err.capacity()) {
                        return FAULT_MEMORY as u8;
                    }
                    ctx.ret_slots[0] = 1;
                    { let __tid = ctx.texts.len() as u64; ctx.texts.push(err); ctx.ret_slots[1] = __tid; }
                }
            }
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::ReCaptures | ValueBuiltin::ReCapturesId => {
            let (sh, cache_id, ph, offset) = if *op == ValueBuiltin::ReCapturesId {
                (ctx.arg_slots[0], ctx.arg_slots[1], ctx.arg_slots[2], ctx.arg_slots[3])
            } else {
                (ctx.arg_slots[0], 0, ctx.arg_slots[1], ctx.arg_slots[2])
            };
            let (Some(sl), Some(pl)) = (
                text::resolve_str(ctx, sh).map(str::len),
                text::resolve_str(ctx, ph).map(str::len),
            ) else {
                return FAULT_INVALID_VALUE as u8;
            };
            if let Err(status) = preflight(ctx, Some(*op), sl + pl, 1 + sl as u64) {
                return status;
            }
            let res = {
                let Some(s) = text::resolve_str(ctx, sh) else { return FAULT_INVALID_VALUE as u8; };
                let Some(p) = text::resolve_str(ctx, ph) else { return FAULT_INVALID_VALUE as u8; };
                celc_mir::codecs::re_captures_raw_id(s, cache_id, p, offset)
            };
            match res {
                Ok(Some(groups)) => {
                    let count = groups.len();
                    // Option<{u64, u64}> occupies 3 slots: [tag, start, len].
                    let words = count * 3;
                    if !super::map::check_mem(ctx, words * size_of::<u64>()) {
                        return FAULT_MEMORY as u8;
                    }
                    let mut data = super::arena::ArenaVec::with_capacity_in(words, super::arena::Arena);
                    for g in groups {
                        match g {
                            Some((s, l)) => {
                                data.push(1);
                                data.push(s);
                                data.push(l);
                            }
                            None => {
                                data.push(0);
                                data.push(0);
                                data.push(0);
                            }
                        }
                    }
                    let max_len = celc_mir::sum_layout::max_container_items().max(count);
                    let vec_id = super::vec::push_vec(
                        ctx,
                        super::vec::JitVec {
                            elem_slots: 3,
                            elem_shape_id: u32::MAX,
                            max_len,
                            capacity: count,
                            data: super::vec::VecStorage::Owned(data),
                        },
                    );
                    ctx.ret_slots[0] = 0;
                    ctx.ret_slots[1] = vec_id;
                }
                Ok(None) => {
                    ctx.ret_slots[0] = 0;
                    ctx.ret_slots[1] = u64::MAX;
                }
                Err(err) => {
                    if !super::map::check_mem(ctx, err.capacity()) {
                        return FAULT_MEMORY as u8;
                    }
                    ctx.ret_slots[0] = 1;
                    { let __tid = ctx.texts.len() as u64; ctx.texts.push(err); ctx.ret_slots[1] = __tid; }
                }
            }
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::BinaryCompilePatternId => {
            let vec_idx = ctx.arg_slots[0] as usize;
            super::vec::sync_vec_len(ctx, vec_idx);
            let Some(handles) = ctx.vecs.get(vec_idx).and_then(|v| {
                if v.elem_slots != 1 || v.data.is_packed() {
                    return None;
                }
                let raw = v.data.as_slice();
                let vlen = v.len();
                (vlen <= raw.len()).then(|| raw[..vlen].to_vec())
            }) else {
                return FAULT_INVALID_VALUE as u8;
            };
            let mut total_bytes = 0usize;
            for &h in &handles {
                super::binary::sync_binary_len(ctx, h as usize);
                let Some(b) = super::binary::binary_slice(ctx, h as usize) else {
                    return FAULT_INVALID_VALUE as u8;
                };
                total_bytes = total_bytes.saturating_add(b.len());
            }
            if let Err(status) = preflight(ctx, Some(*op), total_bytes, 1 + total_bytes as u64) {
                return status;
            }
            let res = {
                let mut slices: Vec<&[u8]> = Vec::with_capacity(handles.len());
                for &h in &handles {
                    let Some(b) = super::binary::binary_slice(ctx, h as usize) else {
                        return FAULT_INVALID_VALUE as u8;
                    };
                    slices.push(b);
                }
                celc_mir::codecs::bin_pattern::compile_id(&slices)
            };
            match res {
                Ok(id) => {
                    ctx.ret_slots[0] = 0;
                    ctx.ret_slots[1] = id;
                }
                Err(err) => {
                    if !super::map::check_mem(ctx, err.capacity()) {
                        return FAULT_MEMORY as u8;
                    }
                    ctx.ret_slots[0] = 1;
                    let tid = ctx.texts.len() as u64;
                    ctx.texts.push(err);
                    ctx.ret_slots[1] = tid;
                }
            }
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::BinaryMatchCp => {
            let subj_h = ctx.arg_slots[0] as usize;
            let cid = ctx.arg_slots[1];
            let pats_vec_idx = ctx.arg_slots[2] as usize;
            let spos = ctx.arg_slots[3];
            let slen = ctx.arg_slots[4];
            super::binary::sync_binary_len(ctx, subj_h);
            let Some(subj_total_len) = super::binary::binary_slice(ctx, subj_h).map(<[u8]>::len) else {
                return FAULT_INVALID_VALUE as u8;
            };
            if subj_total_len > celc_mir::codecs::max_codec_bytes() {
                ctx.codec_error = Some("binary exceeds codec byte limit".into());
                return FAULT_CODEC as u8;
            }
            let (Ok(p), Ok(l)) = (usize::try_from(spos), usize::try_from(slen)) else {
                ctx.ret_slots[0] = 0;
                ctx.ret_slots[1] = 0;
                ctx.ret_slots[2] = 0;
                return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
            };
            if p > subj_total_len || l > subj_total_len - p {
                ctx.ret_slots[0] = 0;
                ctx.ret_slots[1] = 0;
                ctx.ret_slots[2] = 0;
                return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
            }
            if let Err(status) = preflight(ctx, Some(*op), l, 1 + (l as u64) / 8) {
                return status;
            }
            let fast_hit = {
                let Some(subj) = super::binary::binary_slice(ctx, subj_h) else {
                    return FAULT_INVALID_VALUE as u8;
                };
                celc_mir::codecs::bin_pattern::try_with_cached_id(cid, |cp| {
                    cp.find_first(&subj[p..p + l])
                })
            };
            let found = if let Some(hit) = fast_hit {
                hit
            } else {
                super::vec::sync_vec_len(ctx, pats_vec_idx);
                let Some(handles) = ctx.vecs.get(pats_vec_idx).and_then(|v| {
                    if v.elem_slots != 1 || v.data.is_packed() {
                        return None;
                    }
                    let raw = v.data.as_slice();
                    let vlen = v.len();
                    (vlen <= raw.len()).then(|| raw[..vlen].to_vec())
                }) else {
                    return FAULT_INVALID_VALUE as u8;
                };
                for &h in &handles {
                    super::binary::sync_binary_len(ctx, h as usize);
                }
                let Some(subj) = super::binary::binary_slice(ctx, subj_h) else {
                    return FAULT_INVALID_VALUE as u8;
                };
                let mut pats: Vec<&[u8]> = Vec::with_capacity(handles.len());
                for &h in &handles {
                    let Some(b) = super::binary::binary_slice(ctx, h as usize) else {
                        return FAULT_INVALID_VALUE as u8;
                    };
                    pats.push(b);
                }
                match celc_mir::codecs::bin_pattern::with_compiled_or_fallback(cid, &pats, |cp| {
                    Ok(cp.find_first(&subj[p..p + l]))
                }) {
                    Ok(hit) => hit,
                    Err(msg) => {
                        ctx.codec_error = Some(msg);
                        return FAULT_CODEC as u8;
                    }
                }
            };
            match found {
                Some((rel, mlen)) => {
                    ctx.ret_slots[0] = 1;
                    ctx.ret_slots[1] = (p + rel) as u64;
                    ctx.ret_slots[2] = mlen as u64;
                }
                None => {
                    ctx.ret_slots[0] = 0;
                    ctx.ret_slots[1] = 0;
                    ctx.ret_slots[2] = 0;
                }
            }
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::BinaryMatchesCp => {
            let subj_h = ctx.arg_slots[0] as usize;
            let cid = ctx.arg_slots[1];
            let pats_vec_idx = ctx.arg_slots[2] as usize;
            let spos = ctx.arg_slots[3];
            let slen = ctx.arg_slots[4];
            super::binary::sync_binary_len(ctx, subj_h);
            let Some(subj_total_len) = super::binary::binary_slice(ctx, subj_h).map(<[u8]>::len) else {
                return FAULT_INVALID_VALUE as u8;
            };
            if subj_total_len > celc_mir::codecs::max_codec_bytes() {
                ctx.codec_error = Some("binary exceeds codec byte limit".into());
                return FAULT_CODEC as u8;
            }
            let max_items = celc_mir::sum_layout::max_container_items();
            let (Ok(p), Ok(l)) = (usize::try_from(spos), usize::try_from(slen)) else {
                let data = super::arena::ArenaVec::new_in(super::arena::Arena);
                let vec_id = super::vec::push_vec(
                    ctx,
                    super::vec::JitVec {
                        elem_slots: 2,
                        elem_shape_id: u32::MAX,
                        max_len: max_items,
                        capacity: 0,
                        data: super::vec::VecStorage::Owned(data),
                    },
                );
                ctx.ret_slots[0] = vec_id;
                return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
            };
            if p > subj_total_len || l > subj_total_len - p {
                let data = super::arena::ArenaVec::new_in(super::arena::Arena);
                let vec_id = super::vec::push_vec(
                    ctx,
                    super::vec::JitVec {
                        elem_slots: 2,
                        elem_shape_id: u32::MAX,
                        max_len: max_items,
                        capacity: 0,
                        data: super::vec::VecStorage::Owned(data),
                    },
                );
                ctx.ret_slots[0] = vec_id;
                return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
            }
            if let Err(status) = preflight(ctx, Some(*op), l, 1 + l as u64) {
                return status;
            }
            let fast_res = {
                let Some(subj) = super::binary::binary_slice(ctx, subj_h) else {
                    return FAULT_INVALID_VALUE as u8;
                };
                celc_mir::codecs::bin_pattern::try_with_cached_id(cid, |cp| {
                    cp.find_all_in_scope(subj, p, l, max_items)
                })
            };
            let hits = match fast_res {
                Some(Ok(v)) => v,
                Some(Err(msg)) => {
                    ctx.codec_error = Some(msg);
                    return FAULT_CODEC as u8;
                }
                None => {
                    super::vec::sync_vec_len(ctx, pats_vec_idx);
                    let Some(handles) = ctx.vecs.get(pats_vec_idx).and_then(|v| {
                        if v.elem_slots != 1 || v.data.is_packed() {
                            return None;
                        }
                        let raw = v.data.as_slice();
                        let vlen = v.len();
                        (vlen <= raw.len()).then(|| raw[..vlen].to_vec())
                    }) else {
                        return FAULT_INVALID_VALUE as u8;
                    };
                    for &h in &handles {
                        super::binary::sync_binary_len(ctx, h as usize);
                    }
                    let Some(subj) = super::binary::binary_slice(ctx, subj_h) else {
                        return FAULT_INVALID_VALUE as u8;
                    };
                    let mut pats: Vec<&[u8]> = Vec::with_capacity(handles.len());
                    for &h in &handles {
                        let Some(b) = super::binary::binary_slice(ctx, h as usize) else {
                            return FAULT_INVALID_VALUE as u8;
                        };
                        pats.push(b);
                    }
                    match celc_mir::codecs::bin_pattern::with_compiled_or_fallback(cid, &pats, |cp| {
                        cp.find_all_in_scope(subj, p, l, max_items)
                    }) {
                        Ok(v) => v,
                        Err(msg) => {
                            ctx.codec_error = Some(msg);
                            return FAULT_CODEC as u8;
                        }
                    }
                }
            };
            let count = hits.len();
            if !super::map::check_mem(ctx, count * 2 * size_of::<u64>()) {
                return FAULT_MEMORY as u8;
            }
            let mut data = super::arena::ArenaVec::with_capacity_in(count * 2, super::arena::Arena);
            for (a, m) in hits {
                data.push(a);
                data.push(m);
            }
            let vec_id = super::vec::push_vec(
                ctx,
                super::vec::JitVec {
                    elem_slots: 2,
                    elem_shape_id: u32::MAX,
                    max_len: max_items.max(count),
                    capacity: count,
                    data: super::vec::VecStorage::Owned(data),
                },
            );
            ctx.ret_slots[0] = vec_id;
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::BinarySplitCp => {
            let subj_h = ctx.arg_slots[0];
            let cid = ctx.arg_slots[1];
            let pats_vec_idx = ctx.arg_slots[2] as usize;
            let global = ctx.arg_slots[3] != 0;
            super::binary::sync_binary_len(ctx, subj_h as usize);
            let Some(sl) = super::binary::binary_slice(ctx, subj_h as usize).map(<[u8]>::len) else {
                return FAULT_INVALID_VALUE as u8;
            };
            if sl > celc_mir::codecs::max_codec_bytes() {
                ctx.codec_error = Some("binary exceeds codec byte limit".into());
                return FAULT_CODEC as u8;
            }
            if let Err(status) = preflight(ctx, Some(*op), sl, 1 + sl as u64) {
                return status;
            }
            let max_items = celc_mir::sum_layout::max_container_items();
            let fast_res = {
                let Some(subj) = super::binary::binary_slice(ctx, subj_h as usize) else {
                    return FAULT_INVALID_VALUE as u8;
                };
                celc_mir::codecs::bin_pattern::try_with_cached_id(cid, |cp| {
                    cp.split_ranges(subj, global, max_items)
                })
            };
            let ranges = match fast_res {
                Some(Ok(r)) => r,
                Some(Err(msg)) => {
                    ctx.codec_error = Some(msg);
                    return FAULT_CODEC as u8;
                }
                None => {
                    super::vec::sync_vec_len(ctx, pats_vec_idx);
                    let Some(handles) = ctx.vecs.get(pats_vec_idx).and_then(|v| {
                        if v.elem_slots != 1 || v.data.is_packed() {
                            return None;
                        }
                        let raw = v.data.as_slice();
                        let vlen = v.len();
                        (vlen <= raw.len()).then(|| raw[..vlen].to_vec())
                    }) else {
                        return FAULT_INVALID_VALUE as u8;
                    };
                    for &h in &handles {
                        super::binary::sync_binary_len(ctx, h as usize);
                    }
                    let Some(subj) = super::binary::binary_slice(ctx, subj_h as usize) else {
                        return FAULT_INVALID_VALUE as u8;
                    };
                    let mut pats: Vec<&[u8]> = Vec::with_capacity(handles.len());
                    for &h in &handles {
                        let Some(b) = super::binary::binary_slice(ctx, h as usize) else {
                            return FAULT_INVALID_VALUE as u8;
                        };
                        pats.push(b);
                    }
                    match celc_mir::codecs::bin_pattern::with_compiled_or_fallback(cid, &pats, |cp| {
                        cp.split_ranges(subj, global, max_items)
                    }) {
                        Ok(r) => r,
                        Err(msg) => {
                            ctx.codec_error = Some(msg);
                            return FAULT_CODEC as u8;
                        }
                    }
                }
            };
            let count = ranges.len();
            if !super::map::check_mem(ctx, count * size_of::<u64>()) {
                return FAULT_MEMORY as u8;
            }
            let mut data = super::arena::ArenaVec::with_capacity_in(count, super::arena::Arena);
            for (start, end) in ranges {
                let sub_h = super::binary::jit_binary_slice(
                    ctx as *mut JitContext,
                    subj_h,
                    start as u64,
                    0,
                    end as u64,
                    0,
                    0,
                );
                if ctx.fault != super::FAULT_NONE {
                    return ctx.fault as u8;
                }
                data.push(sub_h);
            }
            let vec_id = super::vec::push_vec(
                ctx,
                super::vec::JitVec {
                    elem_slots: 1,
                    elem_shape_id: super::BINARY_SINGLE_PLAN_ID,
                    max_len: max_items.max(count),
                    capacity: count,
                    data: super::vec::VecStorage::Owned(data),
                },
            );
            ctx.ret_slots[0] = vec_id;
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::BinaryReplaceCp => {
            let subj_h = ctx.arg_slots[0] as usize;
            let cid = ctx.arg_slots[1];
            let pats_vec_idx = ctx.arg_slots[2] as usize;
            let repl_h = ctx.arg_slots[3] as usize;
            let global = ctx.arg_slots[4] != 0;
            super::binary::sync_binary_len(ctx, subj_h);
            super::binary::sync_binary_len(ctx, repl_h);
            let (Some(sl), Some(rl)) = (
                super::binary::binary_slice(ctx, subj_h).map(<[u8]>::len),
                super::binary::binary_slice(ctx, repl_h).map(<[u8]>::len),
            ) else {
                return FAULT_INVALID_VALUE as u8;
            };
            let max_b = celc_mir::codecs::max_codec_bytes();
            if sl > max_b || rl > max_b {
                ctx.codec_error = Some("binary exceeds codec byte limit".into());
                return FAULT_CODEC as u8;
            }
            if let Err(status) = preflight(ctx, Some(*op), sl + rl, 1 + sl as u64) {
                return status;
            }
            let fast_res = {
                let Some(subj) = super::binary::binary_slice(ctx, subj_h) else {
                    return FAULT_INVALID_VALUE as u8;
                };
                let Some(repl) = super::binary::binary_slice(ctx, repl_h) else {
                    return FAULT_INVALID_VALUE as u8;
                };
                celc_mir::codecs::bin_pattern::try_with_cached_id(cid, |cp| {
                    cp.replace_bytes(subj, repl, global, max_b)
                })
            };
            let res = match fast_res {
                Some(r) => r,
                None => {
                    super::vec::sync_vec_len(ctx, pats_vec_idx);
                    let Some(handles) = ctx.vecs.get(pats_vec_idx).and_then(|v| {
                        if v.elem_slots != 1 || v.data.is_packed() {
                            return None;
                        }
                        let raw = v.data.as_slice();
                        let vlen = v.len();
                        (vlen <= raw.len()).then(|| raw[..vlen].to_vec())
                    }) else {
                        return FAULT_INVALID_VALUE as u8;
                    };
                    for &h in &handles {
                        super::binary::sync_binary_len(ctx, h as usize);
                    }
                    let Some(subj) = super::binary::binary_slice(ctx, subj_h) else {
                        return FAULT_INVALID_VALUE as u8;
                    };
                    let Some(repl) = super::binary::binary_slice(ctx, repl_h) else {
                        return FAULT_INVALID_VALUE as u8;
                    };
                    let mut pats: Vec<&[u8]> = Vec::with_capacity(handles.len());
                    for &h in &handles {
                        let Some(b) = super::binary::binary_slice(ctx, h as usize) else {
                            return FAULT_INVALID_VALUE as u8;
                        };
                        pats.push(b);
                    }
                    celc_mir::codecs::bin_pattern::with_compiled_or_fallback(cid, &pats, |cp| {
                        cp.replace_bytes(subj, repl, global, max_b)
                    })
                }
            };
            match res {
                Ok(out) => {
                    if !super::map::check_mem(ctx, out.capacity()) {
                        return FAULT_MEMORY as u8;
                    }
                    let Some(bh) = super::binary::push_buffer(ctx, out) else {
                        return FAULT_MEMORY as u8;
                    };
                    ctx.ret_slots[0] = 0;
                    ctx.ret_slots[1] = bh;
                }
                Err(err) => {
                    if !super::map::check_mem(ctx, err.capacity()) {
                        return FAULT_MEMORY as u8;
                    }
                    ctx.ret_slots[0] = 1;
                    let tid = ctx.texts.len() as u64;
                    ctx.texts.push(err);
                    ctx.ret_slots[1] = tid;
                }
            }
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::ZipExtractFile => {
            let arch_h = ctx.arg_slots[0] as usize;
            let name_h = ctx.arg_slots[1];
            super::binary::sync_binary_len(ctx, arch_h);
            let (Some(alen), Some(nlen)) = (
                super::binary::binary_slice(ctx, arch_h).map(<[u8]>::len),
                text::resolve_str(ctx, name_h).map(str::len),
            ) else {
                return FAULT_INVALID_VALUE as u8;
            };
            if let Err(status) = preflight(ctx, Some(*op), alen + nlen, 1 + alen as u64) {
                return status;
            }
            let res = {
                let Some(arch) = super::binary::binary_slice(ctx, arch_h) else {
                    return FAULT_INVALID_VALUE as u8;
                };
                let Some(name) = text::resolve_str(ctx, name_h) else {
                    return FAULT_INVALID_VALUE as u8;
                };
                celc_mir::codecs::zip_extract_file_bytes(arch, name)
            };
            match res {
                Ok(Some(body)) => {
                    if !super::map::check_mem(ctx, body.capacity()) {
                        return FAULT_MEMORY as u8;
                    }
                    let Some(bh) = super::binary::push_buffer(ctx, body) else {
                        return FAULT_MEMORY as u8;
                    };
                    ctx.ret_slots[0] = 0;
                    ctx.ret_slots[1] = bh;
                }
                Ok(None) => {
                    ctx.ret_slots[0] = 0;
                    ctx.ret_slots[1] = u64::MAX;
                }
                Err(err) => {
                    if !super::map::check_mem(ctx, err.capacity()) {
                        return FAULT_MEMORY as u8;
                    }
                    ctx.ret_slots[0] = 1;
                    { let __tid = ctx.texts.len() as u64; ctx.texts.push(err); ctx.ret_slots[1] = __tid; }
                }
            }
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::UriComposeQuery => {
            let vec_idx = ctx.arg_slots[0] as usize;
            super::vec::sync_vec_len(ctx, vec_idx);
            let Some(pairs) = ctx.vecs.get(vec_idx).and_then(|v| {
                if v.elem_slots != 2 || v.data.is_packed() {
                    return None;
                }
                let vlen = v.len();
                let need_w = vlen.checked_mul(2)?;
                let raw = v.data.as_slice();
                if need_w > raw.len() {
                    return None;
                }
                Some(
                    raw[..need_w]
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|&[k, val]| (k, val))
                        .collect::<Vec<(u64, u64)>>(),
                )
            }) else {
                return FAULT_INVALID_VALUE as u8;
            };
            let vlen = pairs.len();
            if vlen == 0 {
                ctx.ret_slots[0] = ctx.texts.push_str_slice("");
                ctx.slice_fuel -= 1;
                return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
            }
            let mut approx = vlen * 4;
            for &(kh, vh) in &pairs {
                let (Some(kl), Some(vl)) = (
                    text::resolve_str(ctx, kh).map(str::len),
                    text::resolve_str(ctx, vh).map(str::len),
                ) else {
                    return FAULT_INVALID_VALUE as u8;
                };
                approx = approx.saturating_add(kl + vl);
            }
            if let Err(status) = preflight(ctx, Some(*op), approx, 1 + approx as u64) {
                return status;
            }
            let mut out = String::with_capacity(approx);
            let max_b = celc_mir::codecs::max_codec_bytes();
            for (i, &(kh, vh)) in pairs.iter().enumerate() {
                if i > 0 {
                    if out.len() + 1 > max_b {
                        ctx.codec_error = Some("URI query exceeds codec byte limit".into());
                        return FAULT_CODEC as u8;
                    }
                    out.push('&');
                }
                let Some(k) = text::resolve_str(ctx, kh) else { return FAULT_INVALID_VALUE as u8; };
                if let Err(msg) = celc_mir::codecs::uri_percent_encode_into(k.as_bytes(), &mut out) {
                    ctx.codec_error = Some(msg);
                    return FAULT_CODEC as u8;
                }
                if out.len() + 1 > max_b {
                    ctx.codec_error = Some("URI query exceeds codec byte limit".into());
                    return FAULT_CODEC as u8;
                }
                out.push('=');
                let Some(v) = text::resolve_str(ctx, vh) else { return FAULT_INVALID_VALUE as u8; };
                if let Err(msg) = celc_mir::codecs::uri_percent_encode_into(v.as_bytes(), &mut out) {
                    ctx.codec_error = Some(msg);
                    return FAULT_CODEC as u8;
                }
            }
            if !super::map::check_mem(ctx, out.capacity()) {
                return FAULT_MEMORY as u8;
            }
            ctx.ret_slots[0] = ctx.texts.push_str_slice(&out);
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::UriDissectQuery => {
            let qh = ctx.arg_slots[0];
            let Some(qlen) = text::resolve_str(ctx, qh).map(str::len) else {
                return FAULT_INVALID_VALUE as u8;
            };
            if let Err(status) = preflight(ctx, Some(*op), qlen, 1 + qlen as u64) {
                return status;
            }
            let res = {
                let Some(q) = text::resolve_str(ctx, qh) else { return FAULT_INVALID_VALUE as u8; };
                celc_mir::codecs::uri_dissect_query_pairs(q)
            };
            match res {
                Ok(pairs) => {
                    let count = pairs.len();
                    let mut total_bytes = count * 2 * size_of::<u64>();
                    for (k, v) in &pairs {
                        total_bytes = total_bytes.saturating_add(k.len() + v.len());
                    }
                    if total_bytes > 0 && !super::map::check_mem(ctx, total_bytes) {
                        return FAULT_MEMORY as u8;
                    }
                    let mut data = super::arena::ArenaVec::with_capacity_in(count * 2, super::arena::Arena);
                    for (k, v) in pairs {
                        data.push(ctx.texts.push_str_slice(&k));
                        data.push(ctx.texts.push_str_slice(&v));
                    }
                    let pair_shape = ValueShape::Struct {
                        name: celc_parser::TUPLE_TYPE.into(),
                        fields: vec![
                            (celc_parser::tuple_field(2, 0), ValueShape::HeapText),
                            (celc_parser::tuple_field(2, 1), ValueShape::HeapText),
                        ],
                    };
                    let elem_shape_id = super::register_runtime_clone_plan(ctx, &pair_shape);
                    let max_len = celc_mir::sum_layout::max_container_items().max(count);
                    let vec_id = super::vec::push_vec(
                        ctx,
                        super::vec::JitVec {
                            elem_slots: 2,
                            elem_shape_id,
                            max_len,
                            capacity: count,
                            data: super::vec::VecStorage::Owned(data),
                        },
                    );
                    ctx.ret_slots[0] = 0;
                    ctx.ret_slots[1] = vec_id;
                }
                Err(err) => {
                    if !super::map::check_mem(ctx, err.capacity()) {
                        return FAULT_MEMORY as u8;
                    }
                    ctx.ret_slots[0] = 1;
                    { let __tid = ctx.texts.len() as u64; ctx.texts.push(err); ctx.ret_slots[1] = __tid; }
                }
            }
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::CryptoHash => {
            let (ah, dh) = (ctx.arg_slots[0], ctx.arg_slots[1]);
            let Some((al, acap)) = text::resolve_len_and_cap(ctx, ah) else {
                return FAULT_INVALID_VALUE as u8;
            };
            let Some(dl) = super::binary::binary_slice(ctx, dh as usize).map(<[u8]>::len) else {
                return FAULT_INVALID_VALUE as u8;
            };
            if let Err(status) = preflight(
                ctx,
                Some(*op),
                2 * size_of::<Value>() + acap + dl,
                2 + (al + dl) as u64,
            ) {
                return status;
            }
            let max_bytes = celc_mir::codecs::max_codec_bytes();
            if al > max_bytes {
                ctx.codec_error = Some("text exceeds codec byte limit".into());
                return FAULT_CODEC as u8;
            }
            if dl > max_bytes {
                ctx.codec_error = Some("binary exceeds codec byte limit".into());
                return FAULT_CODEC as u8;
            }
            let mut out = [0u8; 64];
            let res = {
                let Some(algo) = text::resolve_str(ctx, ah) else { return FAULT_INVALID_VALUE as u8; };
                let Some(data) = super::binary::binary_slice(ctx, dh as usize) else { return FAULT_INVALID_VALUE as u8; };
                celc_mir::codecs::crypto::hash_into(algo, data, &mut out)
            };
            match res {
                Ok(n) => {
                    let Some(bh) = super::binary::push_slice(ctx, &out[..n]) else {
                        return FAULT_MEMORY as u8;
                    };
                    ctx.ret_slots[0] = 0;
                    ctx.ret_slots[1] = bh;
                }
                Err(err) => {
                    if !super::map::check_mem(ctx, err.capacity()) {
                        return FAULT_MEMORY as u8;
                    }
                    ctx.ret_slots[0] = 1;
                    let tid = ctx.texts.len() as u64;
                    ctx.texts.push(err);
                    ctx.ret_slots[1] = tid;
                }
            }
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::BinaryStartsWith | ValueBuiltin::BinaryEndsWith => {
            let lh = ctx.arg_slots[0] as usize;
            let rh = ctx.arg_slots[1] as usize;
            super::binary::sync_binary_len(ctx, lh);
            super::binary::sync_binary_len(ctx, rh);
            let max_b = celc_mir::codecs::max_codec_bytes();
            let (matched, work) = {
                let Some(left) = super::binary::binary_slice(ctx, lh) else {
                    return FAULT_INVALID_VALUE as u8;
                };
                let Some(right) = super::binary::binary_slice(ctx, rh) else {
                    return FAULT_INVALID_VALUE as u8;
                };
                if left.len() > max_b || right.len() > max_b {
                    ctx.codec_error = Some("binary exceeds codec byte limit".into());
                    return FAULT_CODEC as u8;
                }
                let ok = if *op == ValueBuiltin::BinaryStartsWith {
                    left.starts_with(right)
                } else {
                    left.ends_with(right)
                };
                (ok, 1 + (right.len().min(left.len()) as u64) / 8)
            };
            ctx.ret_slots[0] = u64::from(matched);
            ctx.slice_fuel = ctx.slice_fuel.saturating_sub(work as i64);
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::BinaryFind => {
            let lh = ctx.arg_slots[0] as usize;
            let rh = ctx.arg_slots[1] as usize;
            super::binary::sync_binary_len(ctx, lh);
            super::binary::sync_binary_len(ctx, rh);
            let max_b = celc_mir::codecs::max_codec_bytes();
            let (found, work) = {
                let Some(left) = super::binary::binary_slice(ctx, lh) else {
                    return FAULT_INVALID_VALUE as u8;
                };
                let Some(right) = super::binary::binary_slice(ctx, rh) else {
                    return FAULT_INVALID_VALUE as u8;
                };
                if left.len() > max_b || right.len() > max_b {
                    ctx.codec_error = Some("binary exceeds codec byte limit".into());
                    return FAULT_CODEC as u8;
                }
                let hit = celc_mir::codecs::bin_fast::find_from(left, right, 0);
                let scanned = hit.map_or(left.len(), |p| (p as usize).saturating_add(right.len()));
                (hit, 1 + (scanned as u64) / 8)
            };
            match found {
                Some(pos) => {
                    ctx.ret_slots[0] = 1;
                    ctx.ret_slots[1] = pos;
                }
                None => {
                    ctx.ret_slots[0] = 0;
                    ctx.ret_slots[1] = 0;
                }
            }
            ctx.slice_fuel = ctx.slice_fuel.saturating_sub(work as i64);
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::BinaryFindFrom => {
            let lh = ctx.arg_slots[0] as usize;
            let rh = ctx.arg_slots[1] as usize;
            let start_raw = ctx.arg_slots[2];
            super::binary::sync_binary_len(ctx, lh);
            super::binary::sync_binary_len(ctx, rh);
            let max_b = celc_mir::codecs::max_codec_bytes();
            let (found, work) = {
                let Some(left) = super::binary::binary_slice(ctx, lh) else {
                    return FAULT_INVALID_VALUE as u8;
                };
                let Some(right) = super::binary::binary_slice(ctx, rh) else {
                    return FAULT_INVALID_VALUE as u8;
                };
                if left.len() > max_b || right.len() > max_b {
                    ctx.codec_error = Some("binary exceeds codec byte limit".into());
                    return FAULT_CODEC as u8;
                }
                let hit = usize::try_from(start_raw)
                    .ok()
                    .and_then(|st| celc_mir::codecs::bin_fast::find_from(left, right, st));
                let st_clamped = usize::try_from(start_raw).unwrap_or(left.len()).min(left.len());
                let scanned = hit.map_or(
                    left.len().saturating_sub(st_clamped),
                    |p| (p as usize).saturating_sub(st_clamped).saturating_add(right.len()),
                );
                (hit, 1 + (scanned as u64) / 8)
            };
            match found {
                Some(pos) => {
                    ctx.ret_slots[0] = 1;
                    ctx.ret_slots[1] = pos;
                }
                None => {
                    ctx.ret_slots[0] = 0;
                    ctx.ret_slots[1] = 0;
                }
            }
            ctx.slice_fuel = ctx.slice_fuel.saturating_sub(work as i64);
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::BinaryConcat => {
            let lh = ctx.arg_slots[0] as usize;
            let rh = ctx.arg_slots[1] as usize;
            super::binary::sync_binary_len(ctx, lh);
            super::binary::sync_binary_len(ctx, rh);
            let max_b = celc_mir::codecs::max_codec_bytes();
            let (ll, rl) = {
                let Some(left) = super::binary::binary_slice(ctx, lh) else {
                    return FAULT_INVALID_VALUE as u8;
                };
                let Some(right) = super::binary::binary_slice(ctx, rh) else {
                    return FAULT_INVALID_VALUE as u8;
                };
                if left.len() > max_b || right.len() > max_b {
                    ctx.codec_error = Some("binary exceeds codec byte limit".into());
                    return FAULT_CODEC as u8;
                }
                (left.len(), right.len())
            };
            let Some(total) = ll.checked_add(rl) else {
                ctx.codec_error = Some("concatenated binary overflows".into());
                return FAULT_CODEC as u8;
            };
            if total > max_b {
                ctx.codec_error = Some("concatenated binary exceeds codec byte limit".into());
                return FAULT_CODEC as u8;
            }
            if let Err(status) = preflight(ctx, Some(*op), total, 1 + (total as u64) / 8) {
                return status;
            }
            if total <= super::binary::INLINE_BIN_CAP {
                let mut inline_buf = [0u8; super::binary::INLINE_BIN_CAP];
                {
                    let Some(left) = super::binary::binary_slice(ctx, lh) else {
                        return FAULT_INVALID_VALUE as u8;
                    };
                    let Some(right) = super::binary::binary_slice(ctx, rh) else {
                        return FAULT_INVALID_VALUE as u8;
                    };
                    inline_buf[..ll].copy_from_slice(left);
                    inline_buf[ll..total].copy_from_slice(right);
                }
                let Some(handle) = super::binary::push_slice(ctx, &inline_buf[..total]) else {
                    return FAULT_MEMORY as u8;
                };
                ctx.ret_slots[0] = 0;
                ctx.ret_slots[1] = handle;
                return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
            }
            let out = {
                let Some(left) = super::binary::binary_slice(ctx, lh) else {
                    return FAULT_INVALID_VALUE as u8;
                };
                let Some(right) = super::binary::binary_slice(ctx, rh) else {
                    return FAULT_INVALID_VALUE as u8;
                };
                let mut v = Vec::with_capacity(total);
                v.extend_from_slice(left);
                v.extend_from_slice(right);
                v
            };
            if !super::map::check_mem(ctx, out.capacity()) {
                return FAULT_MEMORY as u8;
            }
            let Some(handle) = super::binary::push_buffer(ctx, out) else {
                return FAULT_MEMORY as u8;
            };
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = handle;
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::BinaryXorMask4 => {
            let bh = ctx.arg_slots[0] as usize;
            let mask_be32 = ctx.arg_slots[1];
            super::binary::sync_binary_len(ctx, bh);
            let Some(blen) = super::binary::binary_slice(ctx, bh).map(<[u8]>::len) else {
                return FAULT_INVALID_VALUE as u8;
            };
            let max_b = celc_mir::codecs::max_codec_bytes();
            if blen > max_b {
                ctx.codec_error = Some("binary exceeds codec byte limit".into());
                return FAULT_CODEC as u8;
            }
            if let Err(status) = preflight(ctx, Some(*op), blen, 1 + (blen as u64) / 16) {
                return status;
            }
            if blen == 0 || (mask_be32 & 0xFFFF_FFFF) == 0 {
                // Zero-copy slice when mask is zero or payload is empty
                let sub_h = super::binary::jit_binary_slice(
                    ctx as *mut JitContext,
                    bh as u64,
                    0,
                    0,
                    blen as u64,
                    0,
                    0,
                );
                if ctx.fault != super::FAULT_NONE {
                    return ctx.fault as u8;
                }
                ctx.ret_slots[0] = 0;
                ctx.ret_slots[1] = sub_h;
                return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
            }
            if blen <= super::binary::INLINE_BIN_CAP {
                let mut inline_buf = [0u8; super::binary::INLINE_BIN_CAP];
                {
                    let Some(src) = super::binary::binary_slice(ctx, bh) else {
                        return FAULT_INVALID_VALUE as u8;
                    };
                    celc_mir::codecs::bin_fast::xor_mask4_into(src, &mut inline_buf[..blen], mask_be32);
                }
                let Some(handle) = super::binary::push_slice(ctx, &inline_buf[..blen]) else {
                    return FAULT_MEMORY as u8;
                };
                ctx.ret_slots[0] = 0;
                ctx.ret_slots[1] = handle;
                return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
            }
            let out = {
                let Some(src) = super::binary::binary_slice(ctx, bh) else {
                    return FAULT_INVALID_VALUE as u8;
                };
                let mut v = vec![0u8; blen];
                celc_mir::codecs::bin_fast::xor_mask4_into(src, &mut v, mask_be32);
                v
            };
            if !super::map::check_mem(ctx, out.capacity()) {
                return FAULT_MEMORY as u8;
            }
            let Some(handle) = super::binary::push_buffer(ctx, out) else {
                return FAULT_MEMORY as u8;
            };
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = handle;
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::BinaryHpackHuffmanEncode | ValueBuiltin::BinaryHpackHuffmanDecode => {
            let bh = ctx.arg_slots[0] as usize;
            super::binary::sync_binary_len(ctx, bh);
            let Some(blen) = super::binary::binary_slice(ctx, bh).map(<[u8]>::len) else {
                return FAULT_INVALID_VALUE as u8;
            };
            let max_b = celc_mir::codecs::max_codec_bytes();
            let est_out = if *op == ValueBuiltin::BinaryHpackHuffmanDecode {
                blen.saturating_mul(8) / 5
            } else {
                blen
            };
            if let Err(status) = preflight(ctx, Some(*op), est_out, 1 + (blen as u64) / 2) {
                return status;
            }
            let res = {
                let Some(src) = super::binary::binary_slice(ctx, bh) else {
                    return FAULT_INVALID_VALUE as u8;
                };
                if *op == ValueBuiltin::BinaryHpackHuffmanEncode {
                    celc_mir::codecs::bin_fast::hpack_huffman_encode(src, max_b)
                } else {
                    celc_mir::codecs::bin_fast::hpack_huffman_decode(src, max_b)
                }
            };
            match res {
                Ok(out) => {
                    let handle = if out.len() <= super::binary::INLINE_BIN_CAP {
                        super::binary::push_slice(ctx, &out)
                    } else {
                        if !super::map::check_mem(ctx, out.capacity()) {
                            return FAULT_MEMORY as u8;
                        }
                        super::binary::push_buffer(ctx, out)
                    };
                    let Some(handle) = handle else {
                        return FAULT_MEMORY as u8;
                    };
                    ctx.ret_slots[0] = 0;
                    ctx.ret_slots[1] = handle;
                }
                Err(err) => {
                    if !super::map::check_mem(ctx, err.capacity()) {
                        return FAULT_MEMORY as u8;
                    }
                    ctx.ret_slots[0] = 1;
                    let tid = ctx.texts.len() as u64;
                    ctx.texts.push(err);
                    ctx.ret_slots[1] = tid;
                }
            }
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::CryptoMac => {
            let (ah, kh, dh) = (ctx.arg_slots[0], ctx.arg_slots[1], ctx.arg_slots[2]);
            let Some((al, acap)) = text::resolve_len_and_cap(ctx, ah) else {
                return FAULT_INVALID_VALUE as u8;
            };
            let Some(kl) = super::binary::binary_slice(ctx, kh as usize).map(<[u8]>::len) else {
                return FAULT_INVALID_VALUE as u8;
            };
            let Some(dl) = super::binary::binary_slice(ctx, dh as usize).map(<[u8]>::len) else {
                return FAULT_INVALID_VALUE as u8;
            };
            if let Err(status) = preflight(
                ctx,
                Some(*op),
                3 * size_of::<Value>() + acap + kl + dl,
                3 + (al + kl + dl) as u64,
            ) {
                return status;
            }
            let max_bytes = celc_mir::codecs::max_codec_bytes();
            if al > max_bytes {
                ctx.codec_error = Some("text exceeds codec byte limit".into());
                return FAULT_CODEC as u8;
            }
            if kl > max_bytes || dl > max_bytes {
                ctx.codec_error = Some("binary exceeds codec byte limit".into());
                return FAULT_CODEC as u8;
            }
            let mut out = [0u8; 64];
            let res = {
                let Some(algo) = text::resolve_str(ctx, ah) else { return FAULT_INVALID_VALUE as u8; };
                let Some(key) = super::binary::binary_slice(ctx, kh as usize) else { return FAULT_INVALID_VALUE as u8; };
                let Some(data) = super::binary::binary_slice(ctx, dh as usize) else { return FAULT_INVALID_VALUE as u8; };
                celc_mir::codecs::crypto::mac_into(algo, key, data, &mut out)
            };
            match res {
                Ok(n) => {
                    let Some(bh) = super::binary::push_slice(ctx, &out[..n]) else {
                        return FAULT_MEMORY as u8;
                    };
                    ctx.ret_slots[0] = 0;
                    ctx.ret_slots[1] = bh;
                }
                Err(err) => {
                    if !super::map::check_mem(ctx, err.capacity()) {
                        return FAULT_MEMORY as u8;
                    }
                    ctx.ret_slots[0] = 1;
                    let tid = ctx.texts.len() as u64;
                    ctx.texts.push(err);
                    ctx.ret_slots[1] = tid;
                }
            }
            return if ctx.slice_fuel <= 0 { jit_safepoint(ctx) } else { 0 };
        }
        ValueBuiltin::CryptoHashEquals => {
            let (ah, bh) = (ctx.arg_slots[0], ctx.arg_slots[1]);
            let Some(al) = super::binary::binary_slice(ctx, ah as usize).map(<[u8]>::len) else {
                return FAULT_INVALID_VALUE as u8;
            };
            let Some(bl) = super::binary::binary_slice(ctx, bh as usize).map(<[u8]>::len) else {
                return FAULT_INVALID_VALUE as u8;
            };
            if let Err(status) = preflight(
                ctx,
                Some(*op),
                2 * size_of::<Value>() + al + bl,
                2 + (al + bl) as u64,
            ) {
                return status;
            }
            let max_bytes = celc_mir::codecs::max_codec_bytes();
            if al > max_bytes || bl > max_bytes {
                ctx.codec_error = Some("binary exceeds codec byte limit".into());
                return FAULT_CODEC as u8;
            }
            let eq = {
                let Some(a) = super::binary::binary_slice(ctx, ah as usize) else { return FAULT_INVALID_VALUE as u8; };
                let Some(b) = super::binary::binary_slice(ctx, bh as usize) else { return FAULT_INVALID_VALUE as u8; };
                match celc_mir::codecs::crypto::hash_equals(a, b) {
                    Ok(eq) => eq,
                    Err(err) => {
                        ctx.codec_error = Some(err);
                        return FAULT_CODEC as u8;
                    }
                }
            };
            ctx.ret_slots[0] = u64::from(eq);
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
    celc_mir::perf_telemetry::record_jit_value_codec_slow("jit_value_codec_slow");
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
